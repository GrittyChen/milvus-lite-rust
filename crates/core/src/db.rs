//! 数据库与 collection 的生命周期：数据库注册表（0023 B）、写入许可、显式分区 Create/Drop 的独占许可、
//! 按名字懒打开与失败判定缓存，以及引擎的关闭闸门（0003「进程退出」）。锁序见 0007「取锁顺序」。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use crate::lock_order::{Mutex as OrderedMutex, RwLock};
use parking_lot::{Condvar, Mutex};
type NameMutex = OrderedMutex<(), 3>;

use crate::alias::{self, Aliases};
use crate::collection::{Collection, LoadState};
use crate::compute::Compute;
use crate::data::{InsertBatch, Pk};
use crate::data_dir::DataDir;
use crate::database_properties::{self, Properties};
use crate::error::{EngineError, Result, py_repr};
use crate::filter::ParsedFilter;
use crate::index::IndexRequest;
use crate::maintenance::{Reclaimed, Stop};
use crate::schema::CollectionSchema;
use crate::storage::fs_commit::{self, guarded_io};
use crate::storage::rename_intent::{self, RenameIntent};
use crate::storage::truncate_intent::{self, TruncateIntent};
use crate::storage::{recovery, runtime, schema_file::SchemaFile};

#[cfg(feature = "fault-injection")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionPausePoint {
    Checked,
    Flushed,
    BeforeReplace,
    Published,
}
#[cfg(feature = "fault-injection")]
type PartitionPause = (
    PartitionPausePoint,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

/// 每个 collection 一把读写锁：写入互斥、读取并发，仍是「单 collection 单写者」（不变量 7）。
pub type CollectionHandle = Arc<RwLock<Collection, 5>>;

#[cfg(feature = "fault-injection")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatePanicPoint {
    Mutation,
    Freeze,
    Publish,
    Index,
    Recommit,
}
#[cfg(feature = "fault-injection")]
thread_local! {
    static STATE_PANIC: std::cell::Cell<Option<StatePanicPoint>> = const { std::cell::Cell::new(None) };
    static CLOSE_PANIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(feature = "fault-injection")]
pub fn inject_close_finish_panic_once() {
    CLOSE_PANIC.with(|slot| slot.set(true));
}
#[cfg(feature = "fault-injection")]
pub fn inject_state_panic_once(point: StatePanicPoint) {
    STATE_PANIC.with(|slot| slot.set(Some(point)));
}
#[cfg(feature = "fault-injection")]
pub(crate) fn state_panic(point: StatePanicPoint) {
    if STATE_PANIC.with(|slot| {
        if slot.get() == Some(point) {
            slot.set(None);
            true
        } else {
            false
        }
    }) {
        panic!("injected collection state panic: {point:?}");
    }
}

#[cfg(test)]
thread_local! {
    static AFTER_DELETE_QUERY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[derive(Debug, Clone)]
enum OpenFailure {
    Storage(String),
    Unsupported {
        feature: &'static str,
        reason: String,
    },
    SchemaValidation(String),
    InvalidArgument(String),
}

impl OpenFailure {
    fn from_error(error: &EngineError) -> Option<Self> {
        match error {
            EngineError::Storage(reason) => Some(Self::Storage(reason.clone())),
            EngineError::Unsupported { feature, reason } => Some(Self::Unsupported {
                feature,
                reason: reason.clone(),
            }),
            EngineError::SchemaValidation(reason) => Some(Self::SchemaValidation(reason.clone())),
            EngineError::InvalidArgument(reason) => Some(Self::InvalidArgument(reason.clone())),
            _ => None,
        }
    }

    fn error(&self) -> EngineError {
        match self {
            Self::Storage(reason) => EngineError::Storage(reason.clone()),
            Self::Unsupported { feature, reason } => EngineError::Unsupported {
                feature,
                reason: reason.clone(),
            },
            Self::SchemaValidation(reason) => EngineError::SchemaValidation(reason.clone()),
            Self::InvalidArgument(reason) => EngineError::InvalidArgument(reason.clone()),
        }
    }
}

/// 数据库作用域内的 collection 身份。`database` 已在入口归一化（空串即 `default`）；
/// 按（数据库，名字）排序，同一数据库内的顺序与 3.x 的 `sorted(names)`（码点序）一致。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CollectionKey {
    pub(crate) database: String,
    pub(crate) name: String,
}

/// 一个数据库的共享状态（0023 B 实施设计「模块与数据结构」）。
#[derive(Debug)]
struct DatabaseState {
    /// 数据库根目录，含 `collections/` 与 `aliases.json`；只由 [`DatabaseState::new`] 从数据根推导。
    root: PathBuf,
    /// `aliases.json` 的缓存；叶子锁，覆盖完整的读改写（0023 A「别名」）。
    aliases: OrderedMutex<Option<Aliases>, 6>,
    /// 改名未完成（0023 A「改名」）：`Some` 为最近一次收尾失败的原因。此时 create、drop、改名与别名写入
    /// 先按磁盘上的意图重试收尾，仍失败则拒绝；数据读写照常。只在独占许可下修改，唯一例外是
    /// `Db::new` 在服务开始前单线程设置启动收尾的结果。
    rename_pending: OrderedMutex<Option<String>, 6>,
    /// `database_properties.json` 的缓存；叶子锁，读改写全程持有（0023 B「锁」）。
    properties: OrderedMutex<Option<Properties>, 6>,
}

impl DatabaseState {
    /// 路径的唯一来源是数据根：默认数据库即数据根目录，其他为 `databases/<name>`。
    fn new(data_root: &Path, name: &str) -> Self {
        let root = if name == DEFAULT_DATABASE {
            data_root.to_path_buf()
        } else {
            data_root.join(DATABASES_DIR).join(name)
        };
        Self {
            root,
            aliases: OrderedMutex::new(None),
            rename_pending: OrderedMutex::new(None),
            properties: OrderedMutex::new(None),
        }
    }

    fn collections_dir(&self) -> PathBuf {
        self.root.join("collections")
    }

    fn collection_path(&self, name: &str) -> PathBuf {
        self.collections_dir().join(name)
    }
}

/// 打开时枚举 `databases/`（0023 B）：默认库来自数据根，枚举只增加非默认库。前提：已持 LOCK、
/// 服务尚未开始，因此没有任何写者，可以清扫各库根的 `replace_file` 崩溃残留（0007「文件替换的残留」）。
/// `databases/` 本身无法枚举使打开失败（3.x 启动时 `makedirs(databases)`）；单个条目无法判定按「不是数据库」
/// 跳过，与 3.x 的 `isdir` 吞错一致。
fn open_databases(data_root: &Path) -> Result<BTreeMap<String, Arc<DatabaseState>>> {
    let mut databases = BTreeMap::from([(
        DEFAULT_DATABASE.to_owned(),
        Arc::new(DatabaseState::new(data_root, DEFAULT_DATABASE)),
    )]);
    let dir = data_root.join(DATABASES_DIR);
    // 「不存在」只指路径本身不存在；悬空符号链接与循环链接都是存在但不是目录（3.x 的 `makedirs` 同样失败）。
    match fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(databases),
        Err(error) => return Err(storage(error)),
    }
    let entries = match fs::metadata(&dir) {
        Ok(meta) if meta.is_dir() => fs::read_dir(&dir).map_err(storage)?,
        Ok(_) => {
            return Err(storage(format!(
                "databases path {dir:?} is not a directory"
            )));
        }
        Err(error) => return Err(storage(error)),
    };
    for entry in entries {
        let entry = entry.map_err(storage)?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            eprintln!("ignoring database directory with a non-UTF-8 name: {path:?}");
            continue;
        };
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                eprintln!("ignoring database entry {path:?}: {error}");
                continue;
            }
        }
        if name == DEFAULT_DATABASE {
            eprintln!("ignoring {path:?}: the default database lives in the data root");
            continue;
        }
        let state = DatabaseState::new(data_root, &name);
        for warning in fs_commit::cleanup_replace_temps(
            &state.root,
            crate::data_dir::DATABASE_ROOT_REPLACE_FILES,
        )
        .map_err(storage)?
        {
            eprintln!("{warning}");
        }
        databases.insert(name, Arc::new(state));
    }
    Ok(databases)
}

// 等待者也持强引用；只有最后一个使用者退出后才移除名字，不能在 drop 时换一把锁。
struct NameLease<'a> {
    registry: &'a OrderedMutex<BTreeMap<CollectionKey, Weak<NameMutex>>, 6>,
    key: CollectionKey,
    lock: Option<Arc<NameMutex>>,
}

impl<'a> NameLease<'a> {
    #[allow(clippy::expect_used)] // 名字锁守卫的借用先结束，析构才能独占租约并取走强引用。
    fn mutex(&self) -> &Arc<NameMutex> {
        self.lock.as_ref().expect("name lease is live")
    }

    /// 同时持有两个名字锁（改名的新旧名字）：按（数据库，名字）的字节序先后取得，同层只允许这一种嵌套。
    fn lock_pair<'g>(
        a: &'g NameLease<'a>,
        b: &'g NameLease<'a>,
    ) -> [crate::lock_order::MutexGuard<'g, ()>; 2] {
        let (first, second) = if a.key < b.key { (a, b) } else { (b, a) };
        debug_assert!(first.key < second.key, "a name lock pair needs two names");
        let held = first.mutex().lock();
        let next = second.mutex().lock_after(&held);
        [held, next]
    }
}

#[cfg(test)]
struct NameLeaseTestSync {
    sent: std::sync::mpsc::Sender<()>,
    ready: std::sync::mpsc::Receiver<()>,
    timeout: std::time::Duration,
}

#[cfg(test)]
impl NameLeaseTestSync {
    fn wait(&self) -> std::result::Result<(), std::sync::mpsc::RecvTimeoutError> {
        self.sent
            .send(())
            .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)?;
        self.ready.recv_timeout(self.timeout)
    }
}

#[cfg(test)]
thread_local! {
    static NAME_LEASE_DROP_SYNC: std::cell::RefCell<Option<(NameLeaseTestSync, Option<std::sync::mpsc::RecvTimeoutError>)>> = const { std::cell::RefCell::new(None) };
}

impl Drop for NameLease<'_> {
    fn drop(&mut self) {
        let mut registry = self.registry.lock();
        // 减计数必须与回收判定同处表锁内，不能等 Drop 返回后才自动析构字段。
        drop(self.lock.take());
        if registry
            .get(&self.key)
            .is_some_and(|lock| lock.strong_count() == 0)
        {
            registry.remove(&self.key);
        }
        drop(registry);
        #[cfg(test)]
        if !std::thread::panicking() {
            // 同步故障留给析构之外的断言，不能在栈展开时等待同伴或引发二次 panic。
            NAME_LEASE_DROP_SYNC.with(|slot| {
                if let Some((sync, failure)) = slot.borrow_mut().as_mut()
                    && failure.is_none()
                    && let Err(error) = sync.wait()
                {
                    *failure = Some(error);
                }
            });
        }
    }
}

pub struct InsertOutcome {
    pub pks: Vec<Pk>,
    pub varchar: bool,
}

pub const DEFAULT_DATABASE: &str = "default";
const DATABASES_DIR: &str = "databases";
use crate::data_dir::STAGING_DIR;
static STAGING_NUMBER: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "fault-injection")]
thread_local! {
    static FAIL_NEXT_CLOSE_WORKER_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_NEXT_CREATE_NAME_VERIFICATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(feature = "fault-injection")]
pub fn inject_close_worker_spawn_failure_once() {
    FAIL_NEXT_CLOSE_WORKER_SPAWN.with(|flag| flag.set(true));
}

#[cfg(feature = "fault-injection")]
pub fn inject_create_name_verification_failure_once() {
    FAIL_NEXT_CREATE_NAME_VERIFICATION.with(|flag| flag.set(true));
}

#[cfg(feature = "fault-injection")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectoryOperation {
    Create,
    Drop,
    /// 别名 RPC 的 `aliases.json` 写入，只用 `Aliases` 与 `AliasesAfterRename` 两点。
    Alias,
    /// AlterCollection 的 `schema.json` 替换，只用 `BeforeRename` 与 `AfterRename`（目录同步之前）两点。
    Alter,
    /// AlterDatabase 的 `database_properties.json` 替换，点同 `Alter`。
    DatabaseProperties,
    /// CreateDatabase：点同 `Create`（`BeforeRename` 为改名进 `databases/` 之前，`AfterRename` / `CollectionsSync`
    /// / `StagingSync` 为发布之后的目录同步），另有 `NameVerification` 与 `Rollback`（含义同改名）。
    CreateDatabase,
    /// DropDatabase：点同 `Drop`（`BeforeRename` 为改名进 staging 之前，`AfterRename` / `CollectionsSync` /
    /// `StagingSync` 为提交点之后的目录同步）。
    DropDatabase,
    /// 改名：`BeforeRename` 为目录改名之前，`CollectionsSync` 为退役旧名后（及重开收尾时）同步 `collections/`，
    /// `Aliases` / `AliasesAfterRename` 为别名改指，其余为改名专用的点。
    Rename,
    /// 清空：`Intent` / `IntentAfterRename`、`Schema` / `SchemaAfterRename`、`IntentRemove` / `IntentRemoveAfter`
    /// 与改名同义，其余为清空专用的点。
    Truncate,
}
#[cfg(feature = "fault-injection")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectoryPoint {
    BeforeRename,
    AfterRename,
    CollectionsSync,
    StagingSync,
    Aliases,
    AliasesAfterRename,
    /// 改名意图写入的替换之前 / 之后。
    Intent,
    IntentAfterRename,
    /// 改名后的精确名字核对：`Error` 按核对不通过处理。
    NameVerification,
    /// 核对不通过后改回旧名之前。
    Rollback,
    /// 新目录 `schema.json` 的替换之前 / 之后。
    Schema,
    SchemaAfterRename,
    /// 删除改名意图之前 / 之后（同步数据库根目录之前）。
    IntentRemove,
    IntentRemoveAfter,
    /// 清空：`wal/` 移入 staging 之前 / 之后同步集合目录与 staging 之前。
    Wal,
    WalSync,
    /// 清空：准备候选 manifest 之前（替换本身用 fs_commit 的 manifest 故障点）。
    Manifest,
    /// 清空：manifest 替换之后按重开路径重建读视图之前。
    Rebuild,
    /// 清空清理：删除 snapshot 之前、删除每个待删文件之前、`manifest.json.prev` 替换之前 / 之后。
    Snapshots,
    Files,
    Prev,
    PrevAfterRename,
    /// 清空的重开处理：确认 `manifest.json` 与集合目录落盘之前。
    ManifestSync,
    /// 清空：删除移入 staging 的 `wal/` 之前。
    StagingCleanup,
}

/// 改名过程中可暂停的位置，供测试在锁内观察其他请求。
#[cfg(feature = "fault-injection")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenamePausePoint {
    /// 旧名已退役、`collections/` 已同步，元数据尚未改写。
    Retired,
    /// `schema.json` 已改写，别名尚未改指。
    SchemaReplaced,
}
#[cfg(feature = "fault-injection")]
type RenamePauseSlot = (
    RenamePausePoint,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);
#[cfg(feature = "fault-injection")]
#[derive(Clone, Copy, Debug)]
pub enum DirectoryFault {
    Error,
    Panic,
    Exit,
}

#[cfg(feature = "fault-injection")]
thread_local! {
    static DIRECTORY_FAULT: std::cell::RefCell<Vec<(DirectoryOperation, DirectoryPoint, DirectoryFault)>> = const { std::cell::RefCell::new(Vec::new()) };
    static OPEN_CLEANUP_PAUSE: std::cell::RefCell<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>> = const { std::cell::RefCell::new(None) };
    static RENAME_PAUSE: std::cell::RefCell<Option<RenamePauseSlot>> = const { std::cell::RefCell::new(None) };
    static TRUNCATE_PAUSE: std::cell::RefCell<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>> = const { std::cell::RefCell::new(None) };
    static TRUNCATE_STAGING_NAME: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// 清空第 5 步发布新读视图、放开状态写锁之后，第 6 步清理之前暂停一次。
#[cfg(feature = "fault-injection")]
pub fn pause_truncate_after_publish_once(
    entered: std::sync::mpsc::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
) {
    TRUNCATE_PAUSE.with(|slot| *slot.borrow_mut() = Some((entered, resume)));
}

/// 下一次清空把 `wal/` 移入 `.database-staging/<name>`，供测试预先占用该目标。
#[cfg(feature = "fault-injection")]
pub fn use_truncate_staging_name_once(name: &str) {
    TRUNCATE_STAGING_NAME.with(|slot| *slot.borrow_mut() = Some(name.to_owned()));
}

#[cfg(feature = "fault-injection")]
pub fn pause_rename_once(
    point: RenamePausePoint,
    entered: std::sync::mpsc::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
) {
    RENAME_PAUSE.with(|slot| *slot.borrow_mut() = Some((point, entered, resume)));
}

#[cfg(feature = "fault-injection")]
pub fn inject_directory_fault_once(
    op: DirectoryOperation,
    point: DirectoryPoint,
    fault: DirectoryFault,
) {
    DIRECTORY_FAULT.with(|slot| slot.borrow_mut().push((op, point, fault)));
}

#[cfg(feature = "fault-injection")]
pub fn pause_open_cleanup_once(
    entered: std::sync::mpsc::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
) {
    OPEN_CLEANUP_PAUSE.with(|slot| *slot.borrow_mut() = Some((entered, resume)));
}

#[cfg(feature = "fault-injection")]
fn directory_fault(op: DirectoryOperation, point: DirectoryPoint) -> std::io::Result<()> {
    // 可同时登记多个不同的点，各自只触发一次（例如改名失败之后的意图删除也失败）。
    let fault = DIRECTORY_FAULT.with(|slot| {
        let mut slot = slot.borrow_mut();
        let index = slot
            .iter()
            .position(|(wanted_op, wanted_point, _)| op == *wanted_op && point == *wanted_point)?;
        Some(slot.remove(index).2)
    });
    match fault {
        Some(DirectoryFault::Error) => Err(std::io::Error::other(
            "injected directory lifecycle failure",
        )),
        Some(DirectoryFault::Panic) => panic!("injected directory lifecycle panic"),
        Some(DirectoryFault::Exit) => std::process::exit(88),
        None => Ok(()),
    }
}

/// 改名各步骤的故障点；非故障注入构建中不做任何事。
#[derive(Clone, Copy, Debug)]
enum RenameStep {
    Intent,
    IntentAfterRename,
    Directory,
    NameVerification,
    Rollback,
    CollectionsSync,
    Schema,
    SchemaAfterRename,
    Aliases,
    AliasesAfterRename,
    IntentRemove,
    IntentRemoveAfter,
}

fn rename_fault(step: RenameStep) -> std::io::Result<()> {
    #[cfg(feature = "fault-injection")]
    {
        let point = match step {
            RenameStep::Intent => DirectoryPoint::Intent,
            RenameStep::IntentAfterRename => DirectoryPoint::IntentAfterRename,
            RenameStep::Directory => DirectoryPoint::BeforeRename,
            RenameStep::NameVerification => DirectoryPoint::NameVerification,
            RenameStep::Rollback => DirectoryPoint::Rollback,
            RenameStep::CollectionsSync => DirectoryPoint::CollectionsSync,
            RenameStep::Schema => DirectoryPoint::Schema,
            RenameStep::SchemaAfterRename => DirectoryPoint::SchemaAfterRename,
            RenameStep::Aliases => DirectoryPoint::Aliases,
            RenameStep::AliasesAfterRename => DirectoryPoint::AliasesAfterRename,
            RenameStep::IntentRemove => DirectoryPoint::IntentRemove,
            RenameStep::IntentRemoveAfter => DirectoryPoint::IntentRemoveAfter,
        };
        directory_fault(DirectoryOperation::Rename, point)
    }
    #[cfg(not(feature = "fault-injection"))]
    {
        let _step = step;
        Ok(())
    }
}

/// 清空各步骤的故障点；非故障注入构建中不做任何事。
#[derive(Clone, Copy, Debug)]
enum TruncateStep {
    Wal,
    WalSync,
    Intent,
    IntentAfterRename,
    Manifest,
    Rebuild,
    IntentRemove,
    IntentRemoveAfter,
    StagingCleanup,
}

fn truncate_fault(step: TruncateStep) -> std::io::Result<()> {
    #[cfg(feature = "fault-injection")]
    {
        let point = match step {
            TruncateStep::Wal => DirectoryPoint::Wal,
            TruncateStep::WalSync => DirectoryPoint::WalSync,
            TruncateStep::Intent => DirectoryPoint::Intent,
            TruncateStep::IntentAfterRename => DirectoryPoint::IntentAfterRename,
            TruncateStep::Manifest => DirectoryPoint::Manifest,
            TruncateStep::Rebuild => DirectoryPoint::Rebuild,
            TruncateStep::IntentRemove => DirectoryPoint::IntentRemove,
            TruncateStep::IntentRemoveAfter => DirectoryPoint::IntentRemoveAfter,
            TruncateStep::StagingCleanup => DirectoryPoint::StagingCleanup,
        };
        directory_fault(DirectoryOperation::Truncate, point)
    }
    #[cfg(not(feature = "fault-injection"))]
    {
        let _step = step;
        Ok(())
    }
}

fn truncate_replace_fault(
    before: TruncateStep,
    after: TruncateStep,
) -> impl Fn(fs_commit::ReplacePoint) -> std::io::Result<()> {
    move |point| {
        truncate_fault(match point {
            fs_commit::ReplacePoint::BeforeRename => before,
            fs_commit::ReplacePoint::AfterRename => after,
        })
    }
}

fn truncate_cleanup_fault(step: truncate_intent::Step) -> std::io::Result<()> {
    #[cfg(feature = "fault-injection")]
    {
        use truncate_intent::Step;
        let point = match step {
            Step::Schema => DirectoryPoint::Schema,
            Step::SchemaAfterRename => DirectoryPoint::SchemaAfterRename,
            Step::Snapshots => DirectoryPoint::Snapshots,
            Step::Files => DirectoryPoint::Files,
            Step::Prev => DirectoryPoint::Prev,
            Step::PrevAfterRename => DirectoryPoint::PrevAfterRename,
            Step::IntentRemove => DirectoryPoint::IntentRemove,
            Step::IntentRemoveAfter => DirectoryPoint::IntentRemoveAfter,
            Step::ManifestSync => DirectoryPoint::ManifestSync,
        };
        directory_fault(DirectoryOperation::Truncate, point)
    }
    #[cfg(not(feature = "fault-injection"))]
    {
        let _step = step;
        Ok(())
    }
}

fn truncate_pause() -> Result<()> {
    #[cfg(feature = "fault-injection")]
    {
        let pause = TRUNCATE_PAUSE.with(|slot| slot.borrow_mut().take());
        if let Some((entered, resume)) = pause {
            entered.send(()).map_err(storage)?;
            resume.recv().map_err(storage)?;
        }
    }
    Ok(())
}

fn truncate_staging_name() -> String {
    #[cfg(feature = "fault-injection")]
    if let Some(name) = TRUNCATE_STAGING_NAME.with(|slot| slot.borrow_mut().take()) {
        return name;
    }
    format!(
        "truncate-wal-{}-{}",
        std::process::id(),
        STAGING_NUMBER.fetch_add(1, Ordering::Relaxed)
    )
}

/// 尽力删除清空第 3 步移入 staging 的 `wal/`；失败留待下次打开时的 staging 清理。
fn discard_truncated_wal(path: Option<&std::path::Path>) {
    let Some(path) = path else { return };
    let removed = guarded_io(|| {
        truncate_fault(TruncateStep::StagingCleanup)?;
        fs::remove_dir_all(path)?;
        match path.parent() {
            Some(staging) => fs_commit::sync_dir(staging),
            None => Ok(()),
        }
    });
    if let Err(error) = removed {
        eprintln!("truncated WAL cleanup deferred for {path:?}: {error}");
    }
}

/// 文件替换类步骤的两个故障点。
fn rename_replace_fault(
    before: RenameStep,
    after: RenameStep,
) -> impl Fn(fs_commit::ReplacePoint) -> std::io::Result<()> {
    move |point| {
        rename_fault(match point {
            fs_commit::ReplacePoint::BeforeRename => before,
            fs_commit::ReplacePoint::AfterRename => after,
        })
    }
}

#[derive(Clone, Copy)]
enum RenamePause {
    Retired,
    SchemaReplaced,
}

fn rename_pause(at: RenamePause) -> Result<()> {
    #[cfg(feature = "fault-injection")]
    {
        let point = match at {
            RenamePause::Retired => RenamePausePoint::Retired,
            RenamePause::SchemaReplaced => RenamePausePoint::SchemaReplaced,
        };
        let pause = RENAME_PAUSE.with(|slot| {
            let mut slot = slot.borrow_mut();
            match slot.take() {
                Some((wanted, entered, resume)) if wanted == point => Some((entered, resume)),
                other => {
                    *slot = other;
                    None
                }
            }
        });
        if let Some((entered, resume)) = pause {
            entered.send(()).map_err(storage)?;
            resume.recv().map_err(storage)?;
        }
    }
    #[cfg(not(feature = "fault-injection"))]
    let _at = at;
    Ok(())
}

/// 改名收尾（P3、P4）失败的两类结果。
enum RenameFailure {
    /// 文件替换之前失败或无法判定：改名未完成，可重试。
    Pending(String),
    /// 文件已替换、所在目录同步未确认。
    Unconfirmed(String),
}

impl RenameFailure {
    fn reason(self) -> String {
        match self {
            Self::Pending(reason) | Self::Unconfirmed(reason) => reason,
        }
    }
}

// 改名后的同步 panic 与 I/O 错误必须走同一封锁协议，不能越过内存收尾。
fn sync_directory_change(
    root: &std::path::Path,
    staging: &std::path::Path,
    creating: bool,
    database: bool,
) -> std::io::Result<()> {
    std::panic::catch_unwind(|| {
        #[cfg(not(feature = "fault-injection"))]
        let _database = database;
        #[cfg(feature = "fault-injection")]
        {
            let op = match (database, creating) {
                (false, true) => DirectoryOperation::Create,
                (false, false) => DirectoryOperation::Drop,
                (true, true) => DirectoryOperation::CreateDatabase,
                (true, false) => DirectoryOperation::DropDatabase,
            };
            directory_fault(op, DirectoryPoint::AfterRename)?;
            directory_fault(op, DirectoryPoint::CollectionsSync)?;
        }
        #[cfg(not(feature = "fault-injection"))]
        let _creating = creating;
        fs_commit::sync_dir(root)?;
        #[cfg(feature = "fault-injection")]
        directory_fault(
            match (database, creating) {
                (false, true) => DirectoryOperation::Create,
                (false, false) => DirectoryOperation::Drop,
                (true, true) => DirectoryOperation::CreateDatabase,
                (true, false) => DirectoryOperation::DropDatabase,
            },
            DirectoryPoint::StagingSync,
        )?;
        fs_commit::sync_dir(staging)
    })
    .unwrap_or_else(|_| Err(std::io::Error::other("directory sync panicked")))
}

#[derive(Debug)]
pub struct Db {
    collections: RwLock<BTreeMap<CollectionKey, CollectionHandle>, 6>,
    gate: Mutex<Gate>,
    idle: Condvar,
    /// 服务的计算池（0005）。服务的运行状态与每个在途的 RPC 都持有 `Arc<Db>`，
    /// 所以它在最后一个在途任务结束之后才析构。
    compute: Compute,
    /// 数据根目录；各数据库的根、staging 根与 `databases/` 都由它推导。
    data_root: PathBuf,
    flush_budgets: crate::flush_budget::FlushBudgets,
    namespace: OrderedMutex<(), 2>,
    /// 注册表：打开时枚举 `databases/` 建立，运行期只由数据库的 Create / Drop 在独占许可下增删。
    /// 叶子锁，取出 `Arc` 即放。
    databases: RwLock<BTreeMap<String, Arc<DatabaseState>>, 6>,
    name_locks: OrderedMutex<BTreeMap<CollectionKey, Weak<NameMutex>>, 6>,
    open_failures: RwLock<BTreeMap<CollectionKey, OpenFailure>, 6>,
    /// create/drop 与 collection 的写入/flush 互斥；目录提交点后失败时封锁后续写入。
    write_gate: RwLock<bool, 1>,
    maintenance: Arc<crate::maintenance::Maintenance>,
    /// HNSW 后台构建（0041 第 3 步）；关闭时与维护线程在同一位置停止。
    graphs: Arc<crate::graph_build::GraphBuilder>,
    namespace_waiters: AtomicUsize,
    /// 与 `Gate::closed` 在同一把锁下置位；回收在准备途中不取闸门锁，靠它放弃（0056）。
    closing: AtomicBool,
    shutdown_failed: AtomicBool,
    #[cfg(feature = "fault-injection")]
    partition_pause: Mutex<Option<PartitionPause>>,
}

/// 关闭闸门（0003「进程退出」第 2、3 步）：关闭后不再接受新任务，在途任务全部结束后才释放 LOCK，
/// 保证 LOCK 释放时没有任何线程还在读写引擎状态。
#[derive(Debug)]
struct Gate {
    closed: bool,
    in_flight: usize,
    cleanup_started: bool,
    /// 持有期间独占数据目录的 LOCK。
    data_dir: Option<DataDir>,
}

/// 一个在途任务。析构递减计数并唤醒收尾等待者；LOCK 仍由最终 close 完成后释放。
#[must_use]
pub struct InFlight<'a> {
    db: &'a Db,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut gate = self.db.gate.lock();
        gate.in_flight -= 1;
        if gate.in_flight == 0 && gate.closed {
            self.db.idle.notify_all();
        }
    }
}

/// [`Db::commit_prepared`] 的固定输入。
struct CommitInput<'a> {
    dir: &'a std::path::Path,
    pins: &'a crate::storage::snapshot::PinnedFiles,
    manifest: &'a crate::storage::manifest::Manifest,
    /// 为假时保留全部删除记录与 delta 文件。
    gc: bool,
    phase: &'a std::cell::Cell<fs_commit::CommitPhase>,
    cleanup: &'a std::cell::Cell<bool>,
    #[cfg(feature = "fault-injection")]
    fault: Option<crate::CompactionFault>,
}

/// 门闩不满足，回收检查延后：由之后解除门闩的前台操作补上。调用方持 flush 锁。
fn owe_reclaim(collection: &Collection) {
    if let Some(p) = collection.persistent() {
        p.maintenance_status
            .reclaim_owed
            .store(true, Ordering::Release);
    }
}

struct NamespaceIntent<'a>(&'a AtomicUsize);
impl<'a> NamespaceIntent<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}
impl Drop for NamespaceIntent<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
/// 测试用：发布图的暂停点。
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GraphPausePoint {
    /// 取写入闸门许可与 flush 锁之前。
    Prepare,
    /// 锁内复核之后、锁外写临时文件之前。
    Write,
    /// 写完临时文件、再取 flush 锁之前。
    Publish,
}

/// 测试用：构建线程在发布的给定暂停点暂停（只对 `indexes_dir` 位于给定目录之下的任务生效，并行运行的其他
/// 测试不受影响）。暂停时发一条消息，收到恢复消息后继续。
#[cfg(test)]
type GraphPause = (
    std::path::PathBuf,
    GraphPausePoint,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);
#[cfg(test)]
static GRAPH_PAUSE: std::sync::Mutex<Vec<GraphPause>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn graph_pause(task: &crate::graph_build::GraphTask, point: GraphPausePoint) {
    let hook = {
        let mut hooks = GRAPH_PAUSE.lock().unwrap_or_else(|e| e.into_inner());
        hooks
            .iter()
            .position(|(root, at, _, _)| *at == point && task.indexes_dir.starts_with(root))
            .map(|i| hooks.remove(i))
    };
    if let Some((_, _, paused, resume)) = hook {
        let _ = paused.send(());
        let _ = resume.recv_timeout(std::time::Duration::from_secs(60));
    }
}

/// 测试用：`indexes_dir` 位于给定目录之下的下一次构建在建图中途 panic 一次（并行运行的其他测试不受影响）。
#[cfg(test)]
static GRAPH_PANIC: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn graph_panic(task: &crate::graph_build::GraphTask) {
    let hit = {
        let mut hooks = GRAPH_PANIC.lock().unwrap_or_else(|e| e.into_inner());
        hooks
            .iter()
            .position(|root| task.indexes_dir.starts_with(root))
            .map(|i| hooks.remove(i))
    };
    if hit.is_some() {
        panic!("injected graph build panic");
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        self.graphs.stop();
        self.maintenance.stop(false);
        if self.gate.get_mut().data_dir.is_some() {
            self.finish_storage(false);
        }
        let data_dir = self.gate.get_mut().data_dir.take();
        self.release_data_dir(data_dir);
    }
}

impl Db {
    pub fn new(data_dir: DataDir, compute: Compute) -> Result<Arc<Self>> {
        Self::with_flush_budgets(data_dir, compute, crate::flush_budget::process())
    }

    pub fn with_flush_budgets(
        data_dir: DataDir,
        compute: Compute,
        flush_budgets: crate::flush_budget::FlushBudgets,
    ) -> Result<Arc<Self>> {
        let data_root = data_dir.path().to_path_buf();
        let databases = open_databases(&data_root)?;
        let db = Arc::new(Self {
            collections: RwLock::new(BTreeMap::new()),
            gate: Mutex::new(Gate {
                closed: false,
                in_flight: 0,
                cleanup_started: false,
                data_dir: Some(data_dir),
            }),
            idle: Condvar::new(),
            compute,
            data_root,
            namespace: OrderedMutex::new(()),
            databases: RwLock::new(databases),
            name_locks: OrderedMutex::new(BTreeMap::new()),
            open_failures: RwLock::new(BTreeMap::new()),
            write_gate: RwLock::new(false),
            maintenance: crate::maintenance::Maintenance::new(),
            graphs: crate::graph_build::GraphBuilder::new(),
            closing: AtomicBool::new(false),
            namespace_waiters: AtomicUsize::new(0),
            shutdown_failed: AtomicBool::new(false),
            flush_budgets,
            #[cfg(feature = "fault-injection")]
            partition_pause: Mutex::new(None),
        });
        // 0023 A「改名 / 启动处理」：LOCK 与 staging 清理之后、开始服务之前；失败不让启动失败。
        // 对包括默认库在内的每个数据库只执行一次。
        let states: Vec<_> = db.databases.read().values().cloned().collect();
        for state in states {
            if let Err(failure) = db.settle_rename(&state, false) {
                let reason = failure.reason();
                eprintln!(
                    "collection rename in {:?} is unfinished: {reason}",
                    state.root
                );
                *state.rename_pending.lock() = Some(reason);
            }
        }
        db.maintenance.start(Arc::downgrade(&db))?;
        db.graphs.start(Arc::downgrade(&db))?;
        Ok(db)
    }

    pub fn compute(&self) -> &Compute {
        &self.compute
    }

    /// 开始一个任务；引擎已关闭时报错（3.x 关闭后的调用同样报 `MilvusLite is closed`）。
    pub fn enter(&self) -> Result<InFlight<'_>> {
        let mut gate = self.gate.lock();
        if gate.closed {
            return Err(EngineError::Closed);
        }
        gate.in_flight += 1;
        Ok(InFlight { db: self })
    }

    /// 宽限结束后只封住公开入场；在途任务、维护和 LOCK 仍由最终 close 收尾。
    pub fn begin_shutdown(&self) {
        self.seal(&mut self.gate.lock());
    }

    fn seal(&self, gate: &mut Gate) {
        gate.closed = true;
        self.closing.store(true, Ordering::Release);
    }

    pub fn shutdown_failed(&self) -> bool {
        self.shutdown_failed.load(Ordering::Acquire)
    }

    fn report_shutdown_failure(&self, reason: impl std::fmt::Display) {
        self.shutdown_failed.store(true, Ordering::Release);
        eprintln!("{reason}");
    }

    fn release_data_dir(&self, data_dir: Option<DataDir>) {
        if let Some(data_dir) = data_dir
            && let Err(error) = data_dir.unlock()
        {
            self.report_shutdown_failure(format!(
                "cannot unlock data directory {:?}: {error}",
                data_dir.path()
            ));
        }
    }

    pub(crate) fn record_maintenance_shutdown_failure(&self) {
        if self.gate.lock().cleanup_started {
            self.shutdown_failed.store(true, Ordering::Release);
        }
    }

    /// 关闭引擎：拒绝新任务，等在途任务全部结束（任务有界，不设超时），然后释放 LOCK。可重复调用。
    pub fn close(&self) {
        let mut gate = self.gate.lock();
        self.seal(&mut gate);
        if gate.cleanup_started {
            while gate.data_dir.is_some() {
                self.idle.wait(&mut gate);
            }
            return;
        }
        gate.cleanup_started = true;
        while gate.in_flight > 0 {
            self.idle.wait(&mut gate);
        }
        drop(gate);
        self.graphs.stop();
        self.finish_storage(true);
        if !self.maintenance.stop(true) {
            self.report_shutdown_failure("maintenance shutdown failed");
        }
        self.finish_storage(false);
        let mut gate = self.gate.lock();
        self.release_data_dir(gate.data_dir.take());
        self.idle.notify_all();
    }

    /// 拒绝新任务并由收尾线程等待在途/维护结束、同步保留 WAL 后释放 LOCK。
    pub fn close_nowait(self: &Arc<Self>) {
        self.maintenance.abort.store(true, Ordering::Release);
        let mut gate = self.gate.lock();
        self.seal(&mut gate);
        if gate.cleanup_started {
            return;
        }
        gate.cleanup_started = true;
        let db = Arc::clone(self);
        drop(gate);
        #[cfg(feature = "fault-injection")]
        let injected_failure = FAIL_NEXT_CLOSE_WORKER_SPAWN.with(|flag| flag.replace(false));
        #[cfg(not(feature = "fault-injection"))]
        let injected_failure = false;
        let spawned = if injected_failure {
            Err(std::io::Error::other("injected close worker spawn failure"))
        } else {
            std::thread::Builder::new()
                .name("milvus-lite-storage-close".to_owned())
                .spawn(move || {
                    let mut gate = db.gate.lock();
                    while gate.in_flight > 0 {
                        db.idle.wait(&mut gate);
                    }
                    drop(gate);
                    db.graphs.stop();
                    db.maintenance.stop(false);
                    db.finish_storage(false);
                    let mut gate = db.gate.lock();
                    db.release_data_dir(gate.data_dir.take());
                    db.idle.notify_all();
                })
        };
        if let Err(error) = spawned {
            eprintln!("cannot start storage close worker; synchronously syncing WAL: {error}");
            let mut gate = self.gate.lock();
            while gate.in_flight > 0 {
                self.idle.wait(&mut gate);
            }
            drop(gate);
            self.graphs.stop();
            self.maintenance.stop(false);
            self.finish_storage(false);
            let mut gate = self.gate.lock();
            self.release_data_dir(gate.data_dir.take());
            self.idle.notify_all();
        }
    }

    fn finish_storage(&self, flush: bool) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(feature = "fault-injection")]
            if CLOSE_PANIC.with(|slot| slot.replace(false)) {
                panic!("injected storage close panic");
            }
            self.finish_storage_inner(flush);
        }));
        if let Err(payload) = result {
            self.report_shutdown_failure(format!(
                "storage close panicked: {}",
                crate::error::panic_description(payload.as_ref())
            ));
            // 关闭已经不可逆；停止 manifest 提交，只同步原 WAL，再让关闭闸门完成并释放 LOCK。
            let handles: Vec<_> = self.collections.read().values().cloned().collect();
            for handle in handles {
                let result = state_change(&mut handle.write(), |collection| {
                    if let Some(persistent) = collection.persistent_mut() {
                        persistent.poison();
                        persistent.sync_retained_wal().map_err(storage)?;
                    }
                    Ok(())
                });
                if let Err(error) = result {
                    self.report_shutdown_failure(format!(
                        "cannot sync WAL after close panic: {error}"
                    ));
                }
            }
        }
    }

    fn finish_storage_inner(&self, flush: bool) {
        // 目录改名的持久化未确认时，任何 manifest 提交都可能固定错误的目录状态。
        let flush = if flush && *self.write_gate.read() {
            self.report_shutdown_failure(
                "storage close flush skipped: database directory durability is unconfirmed",
            );
            false
        } else {
            flush
        };
        let handles: Vec<_> = self.collections.read().values().cloned().collect();
        for handle in handles {
            if flush {
                match self.flush_handle(&handle, true) {
                    Ok(()) => {
                        let extra_wal = handle
                            .read()
                            .persistent()
                            .ok_or_else(|| storage("persistent state missing"))
                            .and_then(|p| p.has_wal().map_err(storage));
                        match extra_wal {
                            Ok(true) => {
                                let frozen = handle
                                    .write()
                                    .persistent_mut()
                                    .ok_or_else(|| storage("persistent state missing"))
                                    .and_then(|p| p.freeze_active(true).map_err(storage));
                                if let Err(error) =
                                    frozen.and_then(|()| self.flush_handle(&handle, false))
                                {
                                    self.report_shutdown_failure(format!(
                                        "collection close WAL cleanup failed: {error}"
                                    ));
                                }
                            }
                            Ok(false) => {}
                            Err(error) => self.report_shutdown_failure(format!(
                                "collection close WAL scan failed: {error}"
                            )),
                        }
                    }
                    Err(error) => self
                        .report_shutdown_failure(format!("collection close flush failed: {error}")),
                }
            }
            let result = handle
                .write()
                .persistent_mut()
                .map(|p| p.sync_retained_wal());
            if let Some(Err(error)) = result {
                self.report_shutdown_failure(format!("collection close WAL sync failed: {error}"));
            }
        }
    }

    /// 检查顺序与 3.x 相同：数据库、名字合法性、schema 校验、是否重名。
    pub fn create_collection(
        &self,
        database: &str,
        name: &str,
        schema: CollectionSchema,
    ) -> Result<()> {
        let key = self.key(database, name)?;
        self.create_collection_inner(&key, schema)?;
        let handle = self.collections.read().get(&key).cloned();
        if let Some(handle) = handle {
            self.schedule_maintenance(&handle);
        }
        Ok(())
    }

    fn create_collection_inner(&self, key: &CollectionKey, schema: CollectionSchema) -> Result<()> {
        let name = key.name.as_str();
        validate_filesystem_name(name, "collection")?;
        let database_timezone = || self.database_timezone_of(&key.database);
        let mut collection = Collection::new_in(name, schema, &database_timezone)?;
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(EngineError::Storage(
                "database writes are blocked after an unconfirmed directory change".to_owned(),
            ));
        }
        self.settle_pending_rename(&*self.database(&key.database)?, &mut blocked)?;
        let _namespace = self.namespace.lock();
        let lease = self.name_lease(key);
        let _name = lease.mutex().lock();
        let database = self.database(&key.database)?;
        let target = database.collection_path(name);
        if self.collections.read().contains_key(key) || fs::symlink_metadata(&target).is_ok() {
            return Err(EngineError::CollectionAlreadyExists(name.to_owned()));
        }
        let root = database.collections_dir();
        let staging_root = self.staging_root();
        for dir in [&root, &staging_root] {
            match fs::symlink_metadata(dir) {
                Ok(meta) if meta.file_type().is_dir() => {}
                Ok(_) => return Err(storage(format!("directory path {dir:?} is occupied"))),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage(error)),
            }
        }
        {
            let mut cache = database.aliases.lock();
            let aliases = alias::load(&mut cache, &database.root)?;
            let mut live = aliases.clone();
            retain_live_aliases(&database, &mut live).map_err(storage)?;
            if live.len() != aliases.len() {
                save_lifecycle_aliases(&database, aliases, live, true)?;
            }
            if aliases.contains_key(name) {
                return Err(EngineError::CollectionAlreadyExists(name.to_owned()));
            }
        }
        let bytes = SchemaFile::from_core(name, collection.schema())
            .to_bytes()
            .map_err(storage)?;
        fs_commit::create_dir_synced(&root).map_err(storage)?;
        fs_commit::create_dir_synced(&staging_root).map_err(storage)?;
        let staging = staging_root.join(format!(
            "create-{}-{}",
            std::process::id(),
            STAGING_NUMBER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&staging).map_err(storage)?;
        if let Err(error) = fs_commit::sync_dir(&staging_root) {
            cleanup_failed_staging(&staging);
            return Err(storage(error));
        }
        if let Err(error) = fs_commit::write_new_schema(&staging.join("schema.json"), &bytes) {
            cleanup_failed_staging(&staging);
            return Err(storage(error));
        }
        let mut initial_manifest = crate::storage::manifest::Manifest::default();
        crate::partition_key::register(collection.schema(), &mut initial_manifest);
        if collection.schema().partition_key().is_some() {
            let result = initial_manifest
                .to_bytes()
                .map_err(storage)
                .and_then(|bytes| {
                    fs_commit::write_new_schema(&staging.join("manifest.json"), &bytes)
                        .map_err(storage)
                });
            if let Err(error) = result {
                cleanup_failed_staging(&staging);
                return Err(error);
            }
        }
        let rename = guarded_io(|| {
            #[cfg(feature = "fault-injection")]
            directory_fault(DirectoryOperation::Create, DirectoryPoint::BeforeRename)?;
            fs::rename(&staging, &target)
        });
        if let Err(error) = rename {
            cleanup_failed_staging(&staging);
            return Err(storage(error));
        }
        #[cfg(feature = "fault-injection")]
        let simulated_mismatch =
            FAIL_NEXT_CREATE_NAME_VERIFICATION.with(|flag| flag.replace(false));
        #[cfg(not(feature = "fault-injection"))]
        let simulated_mismatch = false;
        let exact_name = if simulated_mismatch {
            Ok(false)
        } else {
            self.exact_collection_name(key)
        };
        match exact_name {
            Ok(true) => {}
            verdict => {
                let reason = match verdict {
                    Ok(false) => {
                        format!("created collection name {name:?} was normalized by the filesystem")
                    }
                    Err(error) => error.to_string(),
                    Ok(true) => unreachable!(),
                };
                if let Err(error) = fs::rename(&target, &staging)
                    .and_then(|()| fs_commit::sync_dir(&root))
                    .and_then(|()| fs_commit::sync_dir(&staging_root))
                {
                    *blocked = true;
                    return Err(storage(format!(
                        "collection name verification failed ({reason}); rollback durability is unconfirmed: {error}"
                    )));
                }
                cleanup_failed_staging(&staging);
                return Err(storage(reason));
            }
        }
        *blocked = true;
        self.open_failures.write().remove(key);
        collection.attach_persistence(
            runtime::PersistentCollection::with_manifest(target.clone(), initial_manifest)
                .map_err(EngineError::Storage)?,
        );
        self.collections
            .write()
            .insert(key.clone(), Arc::new(RwLock::new(collection)));
        if let Err(error) = sync_directory_change(&root, &staging_root, true, false) {
            return Err(EngineError::Storage(format!(
                "collection was created, but directory durability is unconfirmed: {error}"
            )));
        }
        *blocked = false;
        Ok(())
    }

    /// drop 的提交点是把目录改名移入 staging；之后才清别名与 staging。
    pub fn drop_collection(&self, database: &str, name: &str) -> Result<()> {
        let key = self.key(database, name)?;
        if name.is_empty() {
            return Ok(());
        }
        validate_filesystem_name(name, "collection")?;
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        self.settle_pending_rename(&*self.database(&key.database)?, &mut blocked)?;
        let _namespace = self.namespace.lock();
        // 经别名删除目标集合及指向它的全部别名（3.x 相同）。独占许可下解析，别名不会在此之后改指。
        let key = self.resolve(key)?;
        let name = key.name.as_str();
        validate_filesystem_name(name, "collection")?;
        let lease = self.name_lease(&key);
        let _name = lease.mutex().lock();
        let database = self.database(&key.database)?;
        let target = database.collection_path(name);
        let exists = match fs::symlink_metadata(&target) {
            Ok(meta) => meta.file_type().is_dir() && target.join("schema.json").is_file(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(storage(error)),
        };
        if !exists || !self.exact_collection_name(&key)? {
            let handle = self.collections.read().get(&key).cloned();
            let flush_lock = handle
                .as_ref()
                .and_then(|h| h.read().persistent().map(|p| p.flush_lock()));
            let _flush = flush_lock.as_ref().map(|lock| lock.lock());
            if let Some(handle) = &handle {
                let mut collection = handle.write();
                state_change(&mut collection, |collection| {
                    if let Some(persistent) = collection.persistent_mut() {
                        // 只有整个原目录不在时才退役原 File；schema 缺失等残留仍用通常同步协议。
                        match fs::symlink_metadata(&target) {
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                persistent.sync_displaced_wal().map_err(storage)?
                            }
                            Err(error) => return Err(storage(error)),
                            Ok(_) => persistent.sync_retained_wal().map_err(storage)?,
                        }
                    }
                    collection.mark_deleted(true);
                    Ok(())
                })?;
                // collection 表是叶子锁：所有读者先释放表锁再取句柄锁；此处保持 deleted 与撤表同一临界区。
                self.collections.write().remove(&key);
            }
            self.open_failures.write().remove(&key);
            remove_aliases_for(&database, name)?;
            return Ok(());
        }
        let root = database.collections_dir();
        let staging_root = self.staging_root();
        fs_commit::create_dir_synced(&staging_root).map_err(storage)?;
        let handle = self.collections.read().get(&key).cloned();
        let flush_lock = handle
            .as_ref()
            .and_then(|h| h.read().persistent().map(|p| p.flush_lock()));
        let _flush = flush_lock.as_ref().map(|lock| lock.lock());
        if let Some(handle) = &handle {
            let mut collection = handle.write();
            state_change(&mut collection, |collection| {
                collection.mark_deleted(true);
                if let Some(persistent) = collection.persistent_mut()
                    && let Err(error) = persistent.sync_retained_wal()
                {
                    collection.mark_deleted(false);
                    return Err(storage(error));
                }
                Ok(())
            })?;
        }
        let staging = staging_root.join(format!(
            "drop-{}-{}",
            std::process::id(),
            STAGING_NUMBER.fetch_add(1, Ordering::Relaxed)
        ));
        let rename = || {
            #[cfg(feature = "fault-injection")]
            directory_fault(DirectoryOperation::Drop, DirectoryPoint::BeforeRename)?;
            fs::rename(&target, &staging)
        };
        if let Err(error) = guarded_io(rename) {
            if let Some(handle) = &handle {
                let mut collection = handle.write();
                state_change(&mut collection, |collection| {
                    collection.mark_deleted(false);
                    if let Some(persistent) = collection.persistent_mut() {
                        persistent.freeze_active(true).map_err(storage)?;
                    }
                    Ok(())
                })?;
            }
            return Err(storage(error));
        }
        self.collections.write().remove(&key);
        self.open_failures.write().remove(&key);
        *blocked = true;
        if let Err(error) = sync_directory_change(&root, &staging_root, false, false) {
            return Err(storage(format!(
                "collection was removed, but directory durability is unconfirmed: {error}"
            )));
        }
        *blocked = false;
        remove_aliases_for(&database, name).map_err(|error| {
            storage(format!(
                "collection was removed, but aliases cleanup is pending: {error}"
            ))
        })?;
        if let Err(error) =
            fs::remove_dir_all(&staging).and_then(|()| fs_commit::sync_dir(&staging_root))
        {
            eprintln!("drop staging cleanup deferred for {staging:?}: {error}");
        }
        Ok(())
    }

    /// 3.x `create_database`：名字只取请求体（空串即 `default`），校验名字 → 已存在 → 属性。持独占许可与目录变更锁，
    /// 沿用集合 create 的 staging 与封锁做法（0023 B「生命周期协议」）：在 `.database-staging/` 建好 `collections/` 与
    /// `database_properties.json`，改名移入 `databases/` 并核对精确名字，发布到注册表后同步 `databases/` 与 staging。
    pub fn create_database(&self, name: &str, properties: &[(String, String)]) -> Result<()> {
        let name = if name.is_empty() {
            DEFAULT_DATABASE
        } else {
            name
        };
        validate_filesystem_name(name, "database")?;
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        let _namespace = self.namespace.lock();
        let databases_dir = self.databases_dir();
        let target = databases_dir.join(name);
        // 路径被任何东西占用（含普通文件、悬空链接、只差大小写的名字）都是已存在，不覆盖。
        if name == DEFAULT_DATABASE
            || self.databases.read().contains_key(name)
            || path_exists(&target)?
        {
            return Err(EngineError::DatabaseAlreadyExists(name.to_owned()));
        }
        if let Some((_, value)) = properties.iter().find(|(key, _)| key == "timezone") {
            crate::timezone::validate_property(value)?;
        }
        let bytes = database_properties::to_bytes(&properties.to_vec());
        self.ensure_databases_dir()?;
        let staging_root = self.staging_root();
        fs_commit::create_dir_synced(&staging_root).map_err(storage)?;
        let staging = staging_root.join(format!(
            "create-db-{}-{}",
            std::process::id(),
            STAGING_NUMBER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&staging).map_err(storage)?;
        if let Err(error) = fs_commit::sync_dir(&staging_root) {
            cleanup_failed_staging(&staging);
            return Err(storage(error));
        }
        // `write_new_schema` 在文件落盘后同步其父目录，也就同步了 `collections/` 的目录项。
        let built = fs::create_dir(staging.join("collections"))
            .map_err(storage)
            .and_then(|()| {
                fs_commit::write_new_schema(&staging.join("database_properties.json"), &bytes)
                    .map_err(storage)
            });
        if let Err(error) = built {
            cleanup_failed_staging(&staging);
            return Err(error);
        }
        let renamed = guarded_io(|| {
            #[cfg(feature = "fault-injection")]
            directory_fault(
                DirectoryOperation::CreateDatabase,
                DirectoryPoint::BeforeRename,
            )?;
            fs::rename(&staging, &target)
        });
        if let Err(error) = renamed {
            cleanup_failed_staging(&staging);
            return Err(storage(error));
        }
        let verification = guarded_io(|| {
            #[cfg(feature = "fault-injection")]
            directory_fault(
                DirectoryOperation::CreateDatabase,
                DirectoryPoint::NameVerification,
            )?;
            Ok(())
        });
        let mismatch = match verification {
            Err(_) => Some(format!(
                "created database name {name:?} was normalized by the filesystem"
            )),
            Ok(()) => match self.exact_database_name(name) {
                Ok(true) => None,
                Ok(false) => Some(format!(
                    "created database name {name:?} was normalized by the filesystem"
                )),
                Err(error) => Some(error.to_string()),
            },
        };
        if let Some(reason) = mismatch {
            let rollback = guarded_io(|| {
                #[cfg(feature = "fault-injection")]
                directory_fault(DirectoryOperation::CreateDatabase, DirectoryPoint::Rollback)?;
                fs::rename(&target, &staging)?;
                fs_commit::sync_dir(&databases_dir)?;
                fs_commit::sync_dir(&staging_root)
            });
            if let Err(error) = rollback {
                *blocked = true;
                return Err(storage(format!(
                    "database name verification failed ({reason}); rollback durability is unconfirmed: {error}"
                )));
            }
            cleanup_failed_staging(&staging);
            return Err(storage(reason));
        }
        *blocked = true;
        let state = DatabaseState::new(&self.data_root, name);
        *state.properties.lock() = Some(properties.to_vec());
        self.databases
            .write()
            .insert(name.to_owned(), Arc::new(state));
        self.open_failures
            .write()
            .retain(|key, _| key.database != name);
        if let Err(error) = sync_directory_change(&databases_dir, &staging_root, true, true) {
            return Err(EngineError::Storage(format!(
                "database was created, but directory durability is unconfirmed: {error}"
            )));
        }
        *blocked = false;
        Ok(())
    }

    /// 3.x `drop_database`：名字只取请求体，空串即 `default`；`default` 为 ValueError（1/0），其后不存在 6/6、
    /// 非空 6/6。持独占许可与目录变更锁，提交点是把 `databases/<name>` 整个改名移入 `.database-staging/`
    /// （0023 B「生命周期协议」，同集合 drop）；之后才清注册表与删除 staging 子目录。库内只有残留、悬空别名或
    /// 损坏的元数据文件时不阻止删除。
    pub fn drop_database(&self, name: &str) -> Result<()> {
        let name = if name.is_empty() {
            DEFAULT_DATABASE
        } else {
            name
        };
        validate_filesystem_name(name, "database")?;
        if name == DEFAULT_DATABASE {
            return Err(EngineError::invalid("cannot drop default database"));
        }
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        let _namespace = self.namespace.lock();
        let state = self.database(name)?;
        if database_has_collections(&state)? {
            return Err(EngineError::DatabaseNotEmpty(name.to_owned()));
        }
        let databases_dir = self.databases_dir();
        let target = databases_dir.join(name);
        // 符号链接形式的库不跟随删除（3.x 的 `rmtree` 同样拒绝），链接与目标都保留。
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(storage(format!(
                    "database path {target:?} is not a directory"
                )));
            }
            Err(error) => return Err(storage(error)),
        }
        let staging_root = self.staging_root();
        fs_commit::create_dir_synced(&staging_root).map_err(storage)?;
        let staging = staging_root.join(format!(
            "drop-db-{}-{}",
            std::process::id(),
            STAGING_NUMBER.fetch_add(1, Ordering::Relaxed)
        ));
        let renamed = guarded_io(|| {
            #[cfg(feature = "fault-injection")]
            directory_fault(
                DirectoryOperation::DropDatabase,
                DirectoryPoint::BeforeRename,
            )?;
            fs::rename(&target, &staging)
        });
        if let Err(error) = renamed {
            return Err(storage(error));
        }
        // 提交点已过：库已不存在，之后的同步失败只封锁写入。
        *blocked = true;
        self.databases.write().remove(name);
        self.open_failures
            .write()
            .retain(|key, _| key.database != name);
        if let Err(error) = sync_directory_change(&databases_dir, &staging_root, false, true) {
            return Err(EngineError::Storage(format!(
                "database was dropped, but directory durability is unconfirmed: {error}"
            )));
        }
        *blocked = false;
        if let Err(error) = fs::remove_dir_all(&staging) {
            eprintln!("drop staging cleanup deferred for {staging:?}: {error}");
        }
        Ok(())
    }

    /// `databases/` 是目录（跟随符号链接，同 3.x 的 `makedirs`）；不存在才创建并同步数据根。
    fn ensure_databases_dir(&self) -> Result<()> {
        let dir = self.databases_dir();
        match fs::symlink_metadata(&dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs_commit::create_dir_synced(&dir).map_err(storage)
            }
            Err(error) => Err(storage(error)),
            Ok(_) => match fs::metadata(&dir) {
                Ok(meta) if meta.is_dir() => Ok(()),
                Ok(_) => Err(storage(format!(
                    "databases path {dir:?} is not a directory"
                ))),
                Err(error) => Err(storage(error)),
            },
        }
    }

    /// 创建之后以 `databases/` 的目录列表核对精确名字（文件系统可能规范化了名字）。
    fn exact_database_name(&self, name: &str) -> Result<bool> {
        for entry in fs::read_dir(self.databases_dir()).map_err(storage)? {
            if entry.map_err(storage)?.file_name() == name {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// 3.x 的 `_require_database`：空名即 `default`；其余先校验名字（1/0），再按精确名字查注册表
    /// （只差大小写的名字报不存在，0023 名字与文件系统）。
    fn require_database(&self, name: &str) -> Result<()> {
        if name.is_empty() || name == DEFAULT_DATABASE {
            return Ok(());
        }
        validate_filesystem_name(name, "database")?;
        self.database(name).map(|_| ())
    }

    /// 归一化数据库名并确认它可用；集合名在各入口按原有顺序另行校验。
    fn key(&self, database: &str, name: &str) -> Result<CollectionKey> {
        self.require_database(database)?;
        Ok(CollectionKey {
            database: if database.is_empty() {
                DEFAULT_DATABASE.to_owned()
            } else {
                database.to_owned()
            },
            name: name.to_owned(),
        })
    }

    fn database(&self, name: &str) -> Result<Arc<DatabaseState>> {
        self.databases
            .read()
            .get(name)
            .cloned()
            .ok_or_else(|| EngineError::DatabaseNotFound(name.to_owned()))
    }

    fn staging_root(&self) -> PathBuf {
        self.data_root.join(STAGING_DIR)
    }

    fn databases_dir(&self) -> PathBuf {
        self.data_root.join(DATABASES_DIR)
    }

    /// 0023 必须保留的行为 1：每个集合入口先解析别名，命中即换成目标名。只解析一层，别名指向的总是真实集合名。
    /// 写入口在许可之后调用，解析结果在许可期间不会被别名写入（独占许可）改变。
    fn resolve(&self, key: CollectionKey) -> Result<CollectionKey> {
        let database = self.database(&key.database)?;
        let mut cache = database.aliases.lock();
        let target = alias::load(&mut cache, &database.root)?
            .get(&key.name)
            .cloned();
        Ok(match target {
            Some(name) => CollectionKey { name, ..key },
            None => key,
        })
    }

    fn exact_collection_name(&self, key: &CollectionKey) -> Result<bool> {
        self.exact_name_in(&*self.database(&key.database)?, &key.name)
    }

    fn exact_name_in(&self, database: &DatabaseState, name: &str) -> Result<bool> {
        let root = database.collections_dir();
        match fs::symlink_metadata(&root) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Err(storage("collections path is not a directory")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(storage(error)),
        }
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(storage(error)),
        };
        for entry in entries {
            if entry.map_err(storage)?.file_name() == name {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// 读请求：别名叶子锁内取一次解析结果，再按目标名查找或懒打开。
    pub fn collection(&self, database: &str, name: &str) -> Result<CollectionHandle> {
        let key = self.resolve(self.key(database, name)?)?;
        let cached = self.collections.read().get(&key).cloned();
        if let Some(handle) = cached {
            return checked_read_handle(handle);
        }
        let blocked = self.write_gate.read();
        if *blocked {
            let cached = self.collections.read().get(&key).cloned();
            if let Some(handle) = cached {
                return checked_read_handle(handle);
            }
            return Err(EngineError::Storage(
                "database writes are blocked after an unconfirmed directory change".to_owned(),
            ));
        }
        checked_read_handle(self.collection_inner(&key)?)
    }

    /// 写入从数据库入口取得许可；自动 flush 的磁盘阶段不持 collection 状态锁。
    pub fn insert(&self, database: &str, name: &str, batch: InsertBatch) -> Result<Vec<Pk>> {
        self.insert_with_pk_type(database, name, batch)
            .map(|outcome| outcome.pks)
    }

    #[cfg(feature = "fault-injection")]
    pub fn pause_partition_once(
        &self,
        point: PartitionPausePoint,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self.partition_pause.lock() = Some((point, entered, resume));
    }

    #[cfg(feature = "fault-injection")]
    fn partition_pause(&self, point: PartitionPausePoint) -> Result<()> {
        let pause = {
            let mut slot = self.partition_pause.lock();
            if slot.as_ref().is_some_and(|(wanted, _, _)| *wanted == point) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, entered, resume)) = pause {
            entered.send(()).map_err(storage)?;
            resume
                .recv_timeout(std::time::Duration::from_secs(30))
                .map_err(storage)?;
        }
        Ok(())
    }

    pub fn create_partition(&self, database: &str, name: &str, partition: &str) -> Result<()> {
        let key = self.key(database, name)?;
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        let _namespace = self.namespace.lock();
        let key = self.resolve(key)?;
        let handle = checked_read_handle(self.collection_inner(&key)?)?;
        self.retry_truncate_cleanup_locked(&handle, &mut blocked)?;
        {
            let collection = handle.read();
            if let Some(key) = collection.schema().partition_key() {
                return Err(EngineError::schema(format!(
                    "cannot create manual partitions when partition key is set (partition_key field: {})",
                    crate::error::py_repr(&key.name)
                )));
            }
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            if p.manifest.partitions.contains_key(partition) {
                return Err(EngineError::PartitionAlreadyExists(partition.to_owned()));
            }
        }
        if !crate::storage::partition_paths::valid_name(partition) {
            return Err(EngineError::schema(format!(
                "invalid partition name: {}",
                crate::error::py_repr(partition)
            )));
        }
        #[cfg(feature = "fault-injection")]
        self.partition_pause(PartitionPausePoint::Checked)?;
        if handle.read().persistent().is_some_and(|p| p.needs_retry()) {
            self.flush_handle(&handle, false)?;
        }
        #[cfg(feature = "fault-injection")]
        self.partition_pause(PartitionPausePoint::Flushed)?;
        let lock = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .flush_lock();
        let _flush = lock.lock();
        self.check_partition_index_intent(&handle)?;
        self.cleanup_partition_files(&handle)?;
        let (dir, candidate, registry, pins, inherited) = {
            let mut collection = handle.write();
            state_change(&mut collection, |collection| {
                collection.enable_partition_visibility()
            })?;
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            let mut candidate = p.manifest.clone();
            candidate
                .partitions
                .insert(partition.to_owned(), Default::default());
            candidate.partition_order.push(partition.to_owned());
            candidate.version = candidate
                .version
                .checked_add(1)
                .ok_or_else(|| storage("manifest version space exhausted"))?;
            let mut registry = p.partitions.clone();
            registry.add(partition).map_err(storage)?;
            (
                p.dir.clone(),
                candidate,
                registry,
                p.pinned_files.clone(),
                p.inherited_synced(),
            )
        };
        let original = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .manifest
            .clone();
        crate::storage::partition_paths::prepare(&dir, &original, &pins, partition)
            .map_err(storage)?;
        if !inherited {
            crate::storage::flush::sync_inherited(&dir, &original).map_err(storage)?;
            handle
                .write()
                .persistent_mut()
                .ok_or_else(|| storage("persistent state missing"))?
                .mark_inherited_synced();
        }
        let mut prepared = fs_commit::prepare_manifest(&dir, &candidate).map_err(storage)?;
        #[cfg(feature = "fault-injection")]
        self.partition_pause(PartitionPausePoint::BeforeReplace)?;
        handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .validate_partition_commit()
            .map_err(storage)?;
        // 独占许可及 flush 锁覆盖提交；磁盘 rename/fsync 不挡住读取旧快照。
        let committed = prepared.replace();
        let mut collection = handle.write();
        let result = state_change(&mut collection, |collection| {
            collection
                .persistent_mut()
                .ok_or_else(|| storage("persistent state missing"))?
                .publish_partition_manifest(candidate, registry, committed)
                .map_err(storage)
        });
        drop(collection);
        #[cfg(feature = "fault-injection")]
        self.partition_pause(PartitionPausePoint::Published)?;
        result
    }

    pub fn drop_partition(&self, database: &str, name: &str, partition: &str) -> Result<()> {
        let key = self.key(database, name)?;
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        let _namespace = self.namespace.lock();
        let key = self.resolve(key)?;
        let handle = checked_read_handle(self.collection_inner(&key)?)?;
        self.retry_truncate_cleanup_locked(&handle, &mut blocked)?;
        if let Some(key) = handle.read().schema().partition_key() {
            return Err(EngineError::schema(format!(
                "cannot drop partitions when partition key is set (partition_key field: {})",
                crate::error::py_repr(&key.name)
            )));
        }
        if !handle
            .read()
            .persistent()
            .is_some_and(|p| p.manifest.partitions.contains_key(partition))
        {
            return Err(EngineError::PartitionNotFound(partition.into()));
        }
        #[cfg(feature = "fault-injection")]
        self.partition_pause(PartitionPausePoint::Checked)?;
        // 参照在拒绝默认分区删除之前也会 Flush 待写数据。
        self.flush_handle(&handle, true)?;
        if partition == "_default" {
            return Err(EngineError::schema(
                "cannot remove default partition '_default'",
            ));
        }
        let recovered_wal = {
            let mut collection = handle.write();
            let retained = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?
                .retained_old_wal();
            if retained {
                // 恢复可滤掉全部已提交行；移除分区前仍须发布空恢复代并排空旧 WAL。
                state_change(&mut collection, |collection| {
                    collection
                        .persistent_mut()
                        .ok_or_else(|| storage("persistent state missing"))?
                        .freeze_active(true)
                        .map_err(storage)
                })?;
            }
            retained
        };
        if recovered_wal {
            self.flush_handle(&handle, false)?;
        }
        #[cfg(feature = "fault-injection")]
        self.partition_pause(PartitionPausePoint::Flushed)?;
        let lock = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .flush_lock();
        let _flush = lock.lock();
        self.check_partition_index_intent(&handle)?;
        let (dir, old, pins, mut registry, id, inherited) = {
            let c = handle.read();
            let p = c
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            (
                p.dir.clone(),
                p.manifest.clone(),
                p.pinned_files.clone(),
                p.partitions.clone(),
                p.partitions
                    .id(partition)
                    .ok_or_else(|| storage("partition identifier missing"))?,
                p.inherited_synced(),
            )
        };
        crate::storage::partition_paths::validate(&dir, &old, &pins, None).map_err(storage)?;
        if !inherited {
            crate::storage::flush::sync_inherited(&dir, &old).map_err(storage)?;
        }
        let candidate = crate::storage::partition_drop::prepare(&dir, &old, &pins, partition)
            .map_err(storage)?;
        registry.remove(partition).map_err(storage)?;
        let mut prepared = fs_commit::prepare_manifest(&dir, &candidate).map_err(storage)?;
        #[cfg(feature = "fault-injection")]
        self.partition_pause(PartitionPausePoint::BeforeReplace)?;
        handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .validate_partition_commit()
            .map_err(storage)?;
        // 独占许可及 flush 锁覆盖提交；磁盘 rename/fsync 不挡住读取旧快照。
        let committed = prepared.replace();
        let mut c = handle.write();
        let publication = state_change(&mut c, |c| {
            let p = c
                .persistent_mut()
                .ok_or_else(|| storage("persistent state missing"))?;
            let result = p
                .publish_partition_manifest(candidate, registry, committed)
                .map_err(storage);
            // replace 后的 fsync 错误已发布新 manifest，必须同步内存而非保留旧分区。
            if !p.manifest.partitions.contains_key(partition)
                && let Err(error) = c.publish_partition_drop(partition, id)
            {
                c.persistent_mut()
                    .ok_or_else(|| storage("persistent state missing"))?
                    .poison();
                return Err(error);
            }
            result
        });
        drop(c);
        #[cfg(feature = "fault-injection")]
        self.partition_pause(PartitionPausePoint::Published)?;

        publication?;
        self.cleanup_partition_files(&handle)?;
        Ok(())
    }

    fn cleanup_partition_files(&self, handle: &CollectionHandle) -> Result<()> {
        let state = {
            let c = handle.read();
            let p = c
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            if !p.partition_cleanup || p.retry_manifest() || p.poisoned() {
                return Ok(());
            }
            (p.dir.clone(), p.manifest.clone(), p.pinned_files.clone())
        };
        let warnings = recovery::cleanup_unreferenced(
            &state.0,
            &state.1,
            &state.2,
            recovery::CleanupScope::Running,
        )
        .map_err(recovery_error)?;
        let complete = warnings.is_empty();
        for warning in warnings {
            eprintln!("{warning}");
        }
        handle
            .write()
            .persistent_mut()
            .ok_or_else(|| storage("persistent state missing"))?
            .partition_cleanup = !complete;
        Ok(())
    }

    // 调用者持有命名空间许可及 flush 锁；索引删除意图必须先完成或封锁后续文件清理。
    fn check_partition_index_intent(&self, handle: &CollectionHandle) -> Result<()> {
        let (dir, mut intent) = {
            let c = handle.read();
            let p = c
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            (p.dir.clone(), p.index_intent.clone())
        };
        let result = intent.check(&dir).map_err(EngineError::invalid);
        handle
            .write()
            .persistent_mut()
            .ok_or_else(|| storage("persistent state missing"))?
            .index_intent = intent;
        result
    }

    pub fn has_partition(&self, database: &str, name: &str, partition: &str) -> Result<bool> {
        let handle = self.collection(database, name)?;
        let collection = handle.read();
        Ok(collection
            .persistent()
            .map_or(partition == "_default", |p| {
                p.manifest.partitions.contains_key(partition)
            }))
    }

    pub fn list_partitions(&self, database: &str, name: &str) -> Result<(Vec<String>, LoadState)> {
        let handle = self.collection(database, name)?;
        let collection = handle.read();
        let names = collection.persistent().map_or_else(
            || vec!["_default".into()],
            |p| p.manifest.partitions.keys().cloned().collect(),
        );
        Ok((names, collection.load_state()))
    }

    pub fn insert_with_pk_type(
        &self,
        database: &str,
        name: &str,
        batch: InsertBatch,
    ) -> Result<InsertOutcome> {
        self.insert_partition_with_pk_type(database, name, batch, "_default")
    }

    pub fn insert_partition_with_pk_type(
        &self,
        database: &str,
        name: &str,
        batch: InsertBatch,
        partition: &str,
    ) -> Result<InsertOutcome> {
        self.mutate(database, name, |collection| {
            let varchar = collection.schema().fields.iter().any(|field| {
                field.is_primary && field.data_type == crate::schema::DataType::VarChar
            });
            let pks = if matches!(partition, "" | "_default") {
                collection.insert_from_db(batch)?
            } else {
                collection.insert_partition_from_db(batch, partition)?
            };
            Ok(InsertOutcome { pks, varchar })
        })
    }

    pub fn delete(&self, database: &str, name: &str, pks: &[Pk]) -> Result<usize> {
        self.mutate(database, name, |collection| collection.delete_from_db(pks))
    }

    pub fn upsert_with_pk_type(
        &self,
        database: &str,
        name: &str,
        batch: InsertBatch,
    ) -> Result<InsertOutcome> {
        self.upsert_partition_with_pk_type(database, name, batch, "_default")
    }

    pub fn upsert_partition_with_pk_type(
        &self,
        database: &str,
        name: &str,
        batch: InsertBatch,
        partition: &str,
    ) -> Result<InsertOutcome> {
        self.mutate(database, name, |collection| {
            let varchar = collection.schema().fields.iter().any(|field| {
                field.is_primary && field.data_type == crate::schema::DataType::VarChar
            });
            let pks = collection.upsert_partition_from_db(batch, partition)?;
            Ok(InsertOutcome { pks, varchar })
        })
    }

    pub fn delete_expr(
        &self,
        database: &str,
        name: &str,
        expr: &str,
        partition: &str,
    ) -> Result<(Vec<Pk>, bool)> {
        let key = self.key(database, name)?;
        let (_blocked, key, handle) = self.write_target(&key)?;
        let name = key.name.as_str();
        let snapshot = loop {
            let collection = handle.read();
            if collection.is_deleted() {
                return Err(EngineError::CollectionNotFound(name.to_owned()));
            }
            if collection.persistent().is_some_and(|p| p.poisoned()) {
                return Err(storage(
                    "collection state is unusable after a storage failure",
                ));
            }
            if collection.persistent().is_some_and(|p| p.needs_retry()) {
                drop(collection);
                self.flush_handle(&handle, false)?;
                continue;
            }
            // 分区不存在先于表达式的一切错误，没有行可删时也报告（0055）。
            collection.resolve_delete_partition(partition)?;
            break if partition.is_empty() {
                collection.read_snapshot()
            } else {
                collection.read_named_snapshot(&[partition.into()])?
            };
        };
        let pk = snapshot
            .schema()
            .fields
            .iter()
            .find(|field| field.is_primary)
            .ok_or_else(|| EngineError::schema("schema has no primary key field"))?;
        let varchar = pk.data_type == crate::schema::DataType::VarChar;
        // 3.x 的 Delete 不带请求时区，无偏移的 ISO 字面量只按集合、数据库的时区解释；数据库属性按需读取。
        let database_timezone = || self.database_timezone_of(&key.database);
        let collection_timezone = snapshot
            .schema()
            .properties
            .iter()
            .find(|(k, _)| k == "timezone")
            .map(|(_, v)| v.clone());
        let parsed = ParsedFilter::parse_with(
            expr,
            &crate::timezone::TimezoneSource::new(None, collection_timezone, &database_timezone),
        )?;
        let literals = parsed.primary_keys(&pk.name);
        if let Some(literals) = literals {
            return self.mutate_handle(&handle, name, |collection| {
                Ok((
                    collection.delete_partition_literals_from_db(&literals, partition)?,
                    varchar,
                ))
            });
        }
        let pks = snapshot.query_for_delete(&parsed, &self.compute)?;
        #[cfg(test)]
        AFTER_DELETE_QUERY.with(|hook| {
            if let Some(pause) = hook.borrow_mut().take() {
                pause();
            }
        });
        // 与 3.x 的 query → delete 相同：之后写入的同主键新版本也会被删除；不升级共享许可。
        self.mutate_handle(&handle, name, |collection| {
            collection.delete_partition_from_db(&pks, partition)?;
            Ok((pks, varchar))
        })
    }

    fn mutate<T>(
        &self,
        database: &str,
        name: &str,
        apply: impl FnOnce(&mut Collection) -> Result<T>,
    ) -> Result<T> {
        let key = self.key(database, name)?;
        let (_blocked, key, handle) = self.write_target(&key)?;
        self.mutate_handle(&handle, &key.name, apply)
    }

    /// 集合数据写入的入口：共享许可下解析别名并取得集合。上一次清空的清理未完成时，先放开共享许可、在独占
    /// 许可下重试清理，成功后从头再来（0023 A「锁 / 清理重试重新入闸」）；不把共享许可升级为独占许可。
    fn write_target(
        &self,
        key: &CollectionKey,
    ) -> Result<(
        crate::lock_order::ReadGuard<'_, bool>,
        CollectionKey,
        CollectionHandle,
    )> {
        loop {
            let blocked = self.write_gate.read();
            if *blocked {
                return Err(storage(
                    "database writes are blocked after an unconfirmed directory change",
                ));
            }
            let target = self.resolve(key.clone())?;
            let handle = self.collection_inner(&target)?;
            if !truncate_cleanup_pending(&handle) {
                return Ok((blocked, target, handle));
            }
            drop(blocked);
            self.retry_truncate_cleanup_exclusive(&target)?;
        }
    }

    fn mutate_handle<T>(
        &self,
        handle: &CollectionHandle,
        name: &str,
        apply: impl FnOnce(&mut Collection) -> Result<T>,
    ) -> Result<T> {
        let mut collection = loop {
            let collection = handle.write();
            if collection.persistent().is_some_and(|p| p.poisoned()) {
                return Err(storage(
                    "collection state is unusable after a storage failure",
                ));
            }
            if collection.persistent().is_some_and(|p| p.needs_retry()) {
                drop(collection);
                self.flush_handle(handle, false)?;
                continue;
            }
            break collection;
        };
        let outcome = match state_change(&mut collection, |collection| {
            let result = apply(collection)?;
            #[cfg(feature = "fault-injection")]
            state_panic(StatePanicPoint::Mutation);
            Ok(result)
        }) {
            Ok(outcome) => outcome,
            Err(error) => {
                let pending = collection
                    .persistent()
                    .is_some_and(|p| p.has_pending_generation());
                drop(collection);
                if pending && let Err(flush_error) = self.flush_handle(handle, false) {
                    eprintln!("WAL failure recovery flush of {name:?} failed: {flush_error}");
                }
                return Err(error);
            }
        };
        let auto_flush = collection
            .persistent()
            .is_some_and(|p| p.should_auto_flush(self.flush_budgets));
        if auto_flush
            && let Err(error) = state_change(&mut collection, |collection| {
                // 超预算的可能只是 WAL（例如只有 delta），活跃表为空时同样要提交一代才能回收。
                collection
                    .persistent_mut()
                    .ok_or_else(|| storage("persistent state missing"))?
                    .freeze_active(true)
                    .map_err(storage)?;
                Ok(())
            })
        {
            if let Some(persistent) = collection.persistent_mut() {
                persistent.poison();
            }
            // 本次追加与内存应用已完成；后续冻结失败不能撤销已经生效的写入。
            eprintln!("automatic freeze of {name:?} failed after accepted mutation: {error}");
            return Ok(outcome);
        }
        drop(collection);
        if auto_flush {
            // 写入已经落 WAL 并在内存中可见；之后的提交故障由下一次写入先重试。
            if let Err(error) = self.flush_handle(handle, false) {
                eprintln!("automatic flush of {name:?} failed after accepted mutation: {error}");
            }
        }
        Ok(outcome)
    }

    pub fn flush_collection(&self, database: &str, name: &str) -> Result<()> {
        let key = self.key(database, name)?;
        let (_blocked, _, handle) = self.write_target(&key)?;
        self.flush_handle(&handle, true)
    }

    pub fn create_index(
        &self,
        database: &str,
        name: &str,
        field: &str,
        request: IndexRequest,
    ) -> Result<()> {
        self.change_index(database, name, |c| {
            c.prepare_create_index(field, request)
                .map(crate::index::IndexChange::Create)
        })?;
        // 3.x 在 loaded 状态下同步为现有 segment 建索引；这里改为后台构建（0041「已确认的取舍」第 3 项）。
        if let Ok(handle) = self.collection(database, name) {
            self.schedule_graphs(&handle);
        }
        Ok(())
    }

    pub fn drop_index(
        &self,
        database: &str,
        name: &str,
        field: &str,
        index_name: &str,
    ) -> Result<()> {
        self.change_index(database, name, |c| {
            c.prepare_drop_index(field, index_name)
                .map(crate::index::IndexChange::Drop)
        })
    }

    fn change_index(
        &self,
        database: &str,
        name: &str,
        make_change: impl FnOnce(&Collection) -> Result<crate::index::IndexChange>,
    ) -> Result<()> {
        #[cfg(feature = "fault-injection")]
        use crate::storage::index_intent;
        use crate::storage::{flush, index_files, index_platform};
        let key = self.key(database, name)?;
        let (_blocked, _, handle) = self.write_target(&key)?;
        self.flush_handle(&handle, true)?;
        let lock = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .flush_lock();
        let _flush = lock.lock();
        let (change, dir, candidate, inherited, mut intent) = {
            let collection = handle.read();
            let change = make_change(&collection)?;
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            (
                change.clone(),
                p.dir.clone(),
                p.index_manifest(&change).map_err(storage)?,
                p.inherited_synced(),
                p.index_intent.clone(),
            )
        };
        let mut prepared = None;
        let mut cleanup_needed = false;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
            index_files::check_root(&dir).map_err(EngineError::invalid)?;
            intent.check(&dir).map_err(EngineError::invalid)?;
            let original = handle
                .read()
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?
                .manifest
                .clone();
            let files =
                index_files::preflight(&dir, &original, &change).map_err(EngineError::invalid)?;
            if !inherited {
                #[cfg(feature = "fault-injection")]
                index_intent::fault(index_intent::IndexPoint::InheritedSync).map_err(storage)?;
                flush::sync_inherited(&dir, &original).map_err(storage)?;
                handle
                    .write()
                    .persistent_mut()
                    .ok_or_else(|| storage("persistent state missing"))?
                    .mark_inherited_synced();
            }
            prepared = Some(fs_commit::prepare_manifest(&dir, &candidate).map_err(storage)?);
            let tmp = prepared
                .as_ref()
                .ok_or_else(|| storage("manifest preparation missing"))?
                .tmp_path();
            if !files.is_empty() {
                // 此预检保护后续不可回滚的侧车删除；无删除时沿用实际 manifest 替换的错误协议。
                index_platform::check_replace(&dir, &tmp, &dir.join("manifest.json"))
                    .map_err(EngineError::invalid)?;
                cleanup_needed = true;
                intent
                    .persist(
                        &dir,
                        change.operation(),
                        change
                            .specs()
                            .iter()
                            .map(|s| s.field_name.clone())
                            .collect(),
                        &files,
                    )
                    .map_err(storage)?;
                intent.delete(&dir, &files).map_err(storage)?;
            }
            #[cfg(feature = "fault-injection")]
            index_intent::before_commit().map_err(storage)?;
            state_change(&mut handle.write(), |c| {
                c.validate_index_change(&change)?;
                c.persistent_mut()
                    .ok_or_else(|| storage("persistent state missing"))?
                    .commit_index_manifest(
                        candidate.clone(),
                        prepared
                            .as_mut()
                            .ok_or_else(|| storage("manifest preparation missing"))?,
                    )
                    .map_err(storage)?;
                c.publish_index_change(change.clone());
                #[cfg(feature = "fault-injection")]
                state_panic(StatePanicPoint::Index);
                Ok(())
            })
        }));
        let mut result = match result {
            Ok(result) => result,
            Err(payload) => Err(storage(format!(
                "index operation panicked: {}",
                crate::error::panic_description(payload.as_ref())
            ))),
        };
        if let Some(prepared) = prepared.as_mut()
            && let Err(error) = prepared.cleanup()
        {
            result = match result {
                Err(original) => Err(index_cleanup_error(
                    original,
                    format!("manifest tmp cleanup failed: {error}"),
                )),
                Ok(()) => {
                    eprintln!("manifest tmp cleanup failed at {dir:?}: {error}");
                    Ok(())
                }
            };
        }
        if cleanup_needed && let Err(error) = intent.cleanup(&dir) {
            result = match result {
                Err(original) => Err(index_cleanup_error(original, error)),
                Ok(()) => {
                    eprintln!("{error}");
                    Ok(())
                }
            };
        }
        handle
            .write()
            .persistent_mut()
            .ok_or_else(|| storage("persistent state missing"))?
            .index_intent = intent;
        result
    }

    fn flush_handle(&self, handle: &CollectionHandle, include_active: bool) -> Result<()> {
        self.flush_handle_with(handle, include_active, true)
    }

    /// `schedule` 为假用于尚未注册的句柄：打开失败时这个句柄被丢弃，重试会建出新实例；
    /// 若它留在维护队列里，后台合并会拿旧 manifest 覆盖新实例的提交。
    fn flush_handle_with(
        &self,
        handle: &CollectionHandle,
        include_active: bool,
        schedule: bool,
    ) -> Result<()> {
        let lock = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .flush_lock();
        let _flush = lock.lock();
        let result = self.flush_generations(handle, include_active, schedule);
        // 各种错误返回也要经过：重新提交成功而后续步骤失败时，门闩同样已解除（0056）。
        if schedule {
            self.settle_owed_reclaim(handle);
        }
        result
    }

    /// 上次回收检查被门闩挡住、现在门闩已解除时补一次检查。调用方持 flush 锁、不持状态锁。
    fn settle_owed_reclaim(&self, handle: &CollectionHandle) {
        let owed = {
            let collection = handle.read();
            let Some(p) = collection.persistent() else {
                return;
            };
            if !p.maintenance_status.reclaim_owed.load(Ordering::Acquire)
                || !matches!(p.can_compact(), Ok(true))
            {
                return;
            }
            Arc::clone(&p.maintenance_status)
        };
        owed.reclaim_owed.store(false, Ordering::Release);
        self.maintenance.mark_reclaim(handle);
    }

    /// 调用方持 flush 锁。
    fn flush_generations(
        &self,
        handle: &CollectionHandle,
        include_active: bool,
        schedule: bool,
    ) -> Result<()> {
        {
            let mut collection = handle.write();
            if collection.is_deleted() {
                return Err(EngineError::CollectionNotFound(
                    collection.name().to_owned(),
                ));
            }
            let persistent = collection
                .persistent_mut()
                .ok_or_else(|| storage("persistent state missing"))?;
            if persistent.poisoned() {
                return Err(storage(
                    "collection state is unusable after a storage failure",
                ));
            }
            if !include_active
                && persistent.needs_retry()
                && let Some(reason) = persistent.throttled_failure()
            {
                return Err(storage(format!(
                    "flush retry is throttled after failure: {reason}"
                )));
            }
            if persistent.retry_manifest() {
                state_change(&mut collection, |collection| {
                    collection
                        .persistent_mut()
                        .ok_or_else(|| storage("persistent state missing"))?
                        .recommit()
                        .map_err(storage)?;
                    Ok(())
                })?;
            }
            if include_active {
                let budgets = self.flush_budgets;
                state_change(&mut collection, |collection| {
                    let persistent = collection
                        .persistent_mut()
                        .ok_or_else(|| storage("persistent state missing"))?;
                    let over_budget = persistent.should_auto_flush(budgets);
                    persistent.freeze_active(over_budget).map_err(storage)?;
                    Ok(())
                })?;
            }
        }
        self.cleanup_partition_files(handle)?;
        loop {
            let (work, manifest, dir, schema, sync_inherited_files) = {
                let collection = handle.read();
                if collection.is_deleted() {
                    return Err(EngineError::CollectionNotFound(
                        collection.name().to_owned(),
                    ));
                }
                let persistent = collection
                    .persistent()
                    .ok_or_else(|| storage("persistent state missing"))?;
                let Some(work) = persistent.front() else {
                    if include_active {
                        persistent.cleanup_committed_wal().map_err(storage)?;
                    }
                    return Ok(());
                };
                (
                    work,
                    persistent.manifest.clone(),
                    persistent.dir.clone(),
                    collection.schema().clone(),
                    !persistent.inherited_synced(),
                )
            };
            match runtime::flush_one(&dir, &manifest, &work, &schema, sync_inherited_files) {
                Ok(outcome) => {
                    let mut collection = handle.write();
                    let post_commit = publish_flushed(&mut collection, &work, outcome)?;
                    drop(collection);
                    let flushed_count = work.table.size();
                    let flushed_rows = flushed_count > 0;
                    // 先放掉冻结代并按阈值交还 glibc 空闲页（0052 支柱 1.2），避免维护线程紧随启动
                    // compaction 时叠加在未归还的冻结代堆页之上。
                    drop(work);
                    if flushed_count >= crate::storage::flush::FLUSH_WRITE_ROWS {
                        crate::allocator::release_free_memory();
                    }
                    if schedule && flushed_rows {
                        self.schedule_maintenance(handle);
                    }
                    if let Some(error) = post_commit {
                        return Err(post_commit_error(error));
                    }
                }
                Err(error) => {
                    handle
                        .write()
                        .persistent_mut()
                        .ok_or_else(|| storage("persistent state missing"))?
                        .failed_before_replace(error.to_string());
                    return Err(storage(error));
                }
            }
        }
    }

    fn schedule_maintenance(&self, handle: &CollectionHandle) {
        if let Err(error) = self.maintenance.enqueue(handle)
            && !matches!(error, EngineError::Closed)
        {
            eprintln!("cannot schedule maintenance: {error}");
        }
    }

    fn maintenance_cancelled(&self) -> bool {
        self.maintenance.abort.load(Ordering::Acquire)
            || self.namespace_waiters.load(Ordering::Acquire) != 0
    }

    /// 准备途中的取消检查报 `Closed`，原因在这里区分。等待者要到拿到独占许可之后才减去计数，而维护全程持
    /// 共享许可，所以没有关闭时一定是目录变更。
    fn cancel_reason(&self) -> Stop {
        if self.is_closing() {
            Stop::Closing
        } else {
            Stop::Namespace
        }
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.maintenance.abort.load(Ordering::Acquire) || self.closing.load(Ordering::Acquire)
    }

    fn reclaim_cancelled(&self) -> bool {
        self.maintenance_cancelled() || self.closing.load(Ordering::Acquire)
    }

    /// 为已 load 的 collection 中尚无图的已提交段排队构建 HNSW 图（0041 第 3 步）。没有 HNSW 定义或未 load
    /// 时什么也不做。flush、compaction 与打开之后由维护线程调用，create_index 与 load 之后由入口调用。
    pub(crate) fn schedule_graphs(&self, handle: &CollectionHandle) {
        let tasks = handle.read().graph_tasks(&Arc::downgrade(handle));
        self.graphs.enqueue(tasks);
    }

    /// LoadCollection：先按 3.x 判定并切换 load 状态；然后在锁外读入已有、有效的图文件写入槽位，缺失或
    /// 无效的段排队后台构建（0041「已确认的取舍」第 3 项：不等待缺失图的构建）。
    pub fn load_collection(&self, handle: &CollectionHandle) -> Result<()> {
        handle.write().load()?;
        let tasks = handle.read().graph_tasks(&Arc::downgrade(handle));
        let mut missing = Vec::new();
        for task in tasks {
            let Some(chunks) = task.upgrade() else {
                continue;
            };
            if !crate::graph_build::attach_file(handle, &task, &chunks) {
                missing.push(task);
            }
        }
        self.graphs.enqueue(missing);
        Ok(())
    }

    /// 等待后台图构建全部结束（队列排空、无在途构建），供测试与基准使用。
    pub fn wait_graph_builds(&self, timeout: std::time::Duration) -> Result<()> {
        self.graphs.wait_idle(timeout)
    }

    /// 构建线程的发布（0041 第 3 步设计第 4 条）：在途计数 → 写入闸门共享许可 → flush 锁内复核并准备 →
    /// 锁外编码、写临时文件 → flush 锁内再复核 → 改名与写槽位。取不到许可（整库写入封锁）时不写文件，只把图
    /// 写入槽位。
    ///
    /// 建图全程不持锁，段随时可能被合并、回收或删分区替换，旧段文件随之删除。读段文件长度与建 `indexes/`
    /// 都以段仍是当前段为前提，只能在 flush 锁内复核之后做：锁外读到的 ENOENT 区分不了段已被替换与真实的
    /// 文件丢失；建目录同理，不能给已删的分区建回目录。复核之后段再被替换只删段文件与旧图文件、不删
    /// `indexes/` 目录，此后写临时文件失败是真实的 I/O 故障，照常报告并重试。
    pub(crate) fn publish_graph(
        &self,
        handle: &CollectionHandle,
        chunks: &[(usize, Arc<crate::collection::ChunkData>)],
        task: &crate::graph_build::GraphTask,
        graph: crate::hnsw::Graph,
    ) -> Result<()> {
        let Some((_, first)) = chunks.first() else {
            return Ok(());
        };
        static TMP: AtomicUsize = AtomicUsize::new(0);
        let _task = {
            let mut gate = self.gate.lock();
            if gate.closed || gate.data_dir.is_none() {
                return Err(EngineError::Closed);
            }
            gate.in_flight += 1;
            InFlight { db: self }
        };
        #[cfg(test)]
        graph_pause(task, GraphPausePoint::Prepare);
        let blocked = self.write_gate.read();
        let Some(lock) = handle.read().persistent().map(|p| p.flush_lock()) else {
            return Ok(());
        };
        // 已有图（同一段被重复排队）时不覆盖文件，也不换图。
        let current = |c: &Collection| {
            c.graph_publishable(chunks, task.seen) && first.graphs.get(task.field_pos).is_none()
        };
        let final_path = task.graph_path()?;
        let key = if *blocked {
            None
        } else {
            // 摘要要遍历段内全部 `_seq`，大段上不放进 flush 锁。
            let digest = crate::graph_build::GraphTask::seq_digest(chunks)?;
            let _flush = lock.lock();
            if !current(&handle.read()) {
                return Ok(());
            }
            let key = task.file_key_from(digest)?;
            std::fs::create_dir_all(&task.indexes_dir).map_err(storage)?;
            Some(key)
        };
        #[cfg(test)]
        graph_pause(task, GraphPausePoint::Write);
        let remove_tmp = |tmp: &std::path::Path| {
            if let Err(error) = std::fs::remove_file(tmp)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cannot remove graph temp file {tmp:?}: {error}");
            }
        };
        let tmp = key
            .map(|key| -> Result<PathBuf> {
                let name = final_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| storage("graph file name is not UTF-8"))?;
                let tmp = task.indexes_dir.join(format!(
                    "{}{}{}",
                    name.trim_end_matches(crate::graph_build::GRAPH_SUFFIX),
                    crate::graph_build::GRAPH_TMP_MARKER,
                    TMP.fetch_add(1, Ordering::Relaxed)
                ));
                // 写了一半的临时文件当场删除：失败按退避重试，不清理的话磁盘满时每次重试都留下一个。
                std::fs::write(&tmp, graph.encode(&key)).map_err(|error| {
                    remove_tmp(&tmp);
                    storage(format!("cannot write graph file {tmp:?}: {error}"))
                })?;
                Ok(tmp)
            })
            .transpose()?;
        #[cfg(test)]
        graph_pause(task, GraphPausePoint::Publish);
        let _flush = lock.lock();
        if !current(&handle.read()) {
            if let Some(tmp) = &tmp {
                remove_tmp(tmp);
            }
            return Ok(());
        }
        if let Some(tmp) = tmp
            && let Err(error) = std::fs::rename(&tmp, &final_path)
        {
            remove_tmp(&tmp);
            return Err(storage(format!(
                "cannot publish graph file {final_path:?}: {error}"
            )));
        }
        first
            .graphs
            .publish(task.field_pos, Arc::new(graph), &task.epoch, task.seen);
        Ok(())
    }

    pub(crate) fn compact_handle(
        &self,
        handle: &CollectionHandle,
    ) -> std::result::Result<usize, Stop> {
        let phase = std::cell::Cell::new(fs_commit::CommitPhase::BeforeReplace);
        let cleanup = std::cell::Cell::new(false);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.compact_transaction(handle, &phase, &cleanup)
        }))
        .unwrap_or_else(|payload| {
            Err(Stop::Failed(storage(format!(
                "compaction panicked ({:?}, cleanup={}): {}",
                phase.get(),
                cleanup.get(),
                crate::error::panic_description(payload.as_ref())
            ))))
        })
    }

    /// 普通合并或一个文件的回收之后，粗看还有没有候选（失效行数是可回收行数的上界）；确切判定由回收轮做。
    /// 门闩不满足时记下欠一次检查。关闭期间不再开始回收。
    pub(crate) fn reclaim_probe(&self, handle: &CollectionHandle) -> Result<bool> {
        if self.closing.load(Ordering::Acquire) {
            return Ok(false);
        }
        let policy = *self.maintenance.policy.lock();
        let lock = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .flush_lock();
        let _flush = lock.lock();
        let collection = handle.read();
        if collection.is_deleted() {
            return Ok(false);
        }
        let found = collection.reclaim_probe(policy)?;
        if found.is_none() {
            owe_reclaim(&collection);
        }
        Ok(found.unwrap_or(false))
    }

    /// 回收一个大量删除的文件（0056）。
    pub(crate) fn reclaim_handle(
        &self,
        handle: &CollectionHandle,
    ) -> std::result::Result<Reclaimed, Stop> {
        let phase = std::cell::Cell::new(fs_commit::CommitPhase::BeforeReplace);
        let cleanup = std::cell::Cell::new(false);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.reclaim_transaction(handle, &phase, &cleanup)
        }))
        .unwrap_or_else(|payload| {
            Err(Stop::Failed(storage(format!(
                "reclaim panicked ({:?}, cleanup={}): {}",
                phase.get(),
                cleanup.get(),
                crate::error::panic_description(payload.as_ref())
            ))))
        })
    }

    fn reclaim_transaction(
        &self,
        handle: &CollectionHandle,
        phase: &std::cell::Cell<fs_commit::CommitPhase>,
        cleanup: &std::cell::Cell<bool>,
    ) -> std::result::Result<Reclaimed, Stop> {
        use crate::storage::{flush, reclaim};
        let _task = {
            let mut gate = self.gate.lock();
            if gate.data_dir.is_none()
                || gate.closed
                || self.maintenance.abort.load(Ordering::Acquire)
            {
                return Err(Stop::Closing);
            }
            gate.in_flight += 1;
            InFlight { db: self }
        };
        // 先取共享许可再检查取消：被目录变更取消的一轮重新排队后在这里等它做完，不会空转。
        let blocked = self.write_gate.read();
        if *blocked {
            return Err(storage("database directory durability is unconfirmed").into());
        }
        if self.reclaim_cancelled() {
            return Err(self.cancel_reason());
        }
        let lock = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .flush_lock();
        let (view, status) = {
            let _flush = lock.lock();
            let ready = self.prepare_maintenance_boundary(handle, false)?;
            let collection = handle.read();
            let view = if ready {
                collection.reclaim_view()?
            } else {
                None
            };
            let Some(view) = view else {
                owe_reclaim(&collection);
                return Ok(Reclaimed::Nothing);
            };
            let status = collection
                .persistent()
                .map(|p| Arc::clone(&p.maintenance_status))
                .ok_or_else(|| storage("persistent state missing"))?;
            (view, status)
        };
        let pk_pos = view
            .schema
            .primary_position()
            .ok_or_else(|| storage("reclaim schema has no primary key"))?;
        let policy = *self.maintenance.policy.lock();
        let cancelled = || self.reclaim_cancelled();
        let mut held = std::time::Duration::ZERO;
        let mut found = None;
        for input in &view.inputs {
            let dropped = reclaim::reclaimable(input, pk_pos, policy, cancelled, |rows| {
                let collection = handle.read();
                let start = std::time::Instant::now();
                let deleted = collection.committed_deleted(rows);
                held = held.max(start.elapsed());
                deleted
            })
            .map_err(|error| self.cancelled_or(error))?;
            let Some(dropped) = dropped else {
                continue;
            };
            if !reclaim::name_covers(input) {
                let key = (input.partition.clone(), input.relative.clone());
                if status.reclaim_skipped.lock().insert(key) {
                    eprintln!(
                        "cannot reclaim deleted rows of {}/{}: filename does not cover its content",
                        input.partition, input.relative
                    );
                }
                continue;
            }
            found = Some((input.clone(), dropped));
            break;
        }
        self.reclaim_diagnostic("selection", held);
        let Some((input, dropped)) = found else {
            return Ok(Reclaimed::Nothing);
        };
        // 删除记录的 GC 以文件名下界代替内容。存量目录里有文件的下界高于内容时，重写别的文件会抬高阈值，
        // 使它已删除的行失去删除记录而复活，所以这时不动删除记录。准备期间新 flush 的文件由本实现命名，总是覆盖内容。
        let gc = view.inputs.iter().all(reclaim::name_covers);
        {
            let _flush = lock.lock();
            if !self.prepare_maintenance_boundary(handle, true)? {
                owe_reclaim(&handle.read());
                return Ok(Reclaimed::Nothing);
            }
        }
        #[cfg(feature = "fault-injection")]
        self.compaction_pause(crate::CompactionPausePoint::BeforePrepare)?;
        #[cfg(feature = "fault-injection")]
        let fault = self.arm_compaction_fault();
        if view.sync_inherited {
            flush::sync_inherited(&view.dir, &view.manifest).map_err(storage)?;
        }
        let (mut prepared, mapping) =
            reclaim::prepare(&view.dir, &view.schema, input, &dropped, cancelled)
                .map_err(|error| self.cancelled_or(error))?;
        #[cfg(feature = "fault-injection")]
        self.compaction_pause(crate::CompactionPausePoint::BeforeCommit)?;
        if self.reclaim_cancelled() {
            return Err(self.cancel_reason());
        }
        let _flush = lock.lock();
        let ready = self.prepare_maintenance_boundary(handle, true)?;
        let manifest = {
            let collection = handle.read();
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            if !ready || !p.can_compact().map_err(storage)? {
                owe_reclaim(&collection);
                return Ok(Reclaimed::Nothing);
            }
            p.manifest.clone()
        };
        // flush 锁期间来源块与已提交删除不变，前台写入同时改存活位与主键引用，所以分批取锁仍逐批成立。
        let mut held = std::time::Duration::ZERO;
        let rows = mapping.target.len();
        for start in (0..rows).step_by(reclaim::CHECK_ROWS) {
            let collection = handle.read();
            let begin = std::time::Instant::now();
            collection.check_reclaim(
                &prepared.inputs[0],
                &mapping,
                start..rows.min(start + reclaim::CHECK_ROWS),
            )?;
            held = held.max(begin.elapsed());
        }
        self.reclaim_diagnostic("recheck", held);
        if self.reclaim_cancelled() {
            return Err(self.cancel_reason());
        }
        let input_rows = self.commit_prepared(
            handle,
            CommitInput {
                dir: &view.dir,
                pins: &view.pins,
                manifest: &manifest,
                gc,
                phase,
                cleanup,
                #[cfg(feature = "fault-injection")]
                fault,
            },
            &mut prepared,
            Some(&mapping),
        )?;
        Ok(Reclaimed::File { input_rows })
    }

    fn cancelled_or(&self, error: EngineError) -> Stop {
        match error {
            EngineError::Closed => self.cancel_reason(),
            error => Stop::Failed(error),
        }
    }

    fn reclaim_diagnostic(&self, stage: &str, held: std::time::Duration) {
        if self.maintenance.diagnostics {
            eprintln!(
                "reclaim {stage}: max_read_lock_seconds={:.6}",
                held.as_secs_f64()
            );
        }
    }

    fn compact_transaction(
        &self,
        handle: &CollectionHandle,
        phase: &std::cell::Cell<fs_commit::CommitPhase>,
        cleanup: &std::cell::Cell<bool>,
    ) -> std::result::Result<usize, Stop> {
        use crate::storage::{compaction, flush};
        if self.maintenance_cancelled() {
            return Err(self.compact_cancel_reason());
        }
        let _task = {
            let mut gate = self.gate.lock();
            if gate.data_dir.is_none() || self.maintenance.abort.load(Ordering::Acquire) {
                return Err(Stop::Closing);
            }
            gate.in_flight += 1;
            InFlight { db: self }
        };
        let blocked = self.write_gate.read();
        if *blocked {
            return Err(storage("database directory durability is unconfirmed").into());
        }
        if self.maintenance_cancelled() {
            return Err(self.compact_cancel_reason());
        }
        let lock = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .flush_lock();
        let view = {
            let _flush = lock.lock();
            if !self.prepare_maintenance_boundary(handle, false)? {
                return Ok(0);
            }
            handle.read().compaction_view()?
        };
        let Some(view) = view else {
            return Ok(0);
        };
        let inputs = compaction::select(&view.dir, view.inputs.clone())?;
        if inputs.is_empty() {
            return Ok(0);
        }
        compaction::reject_external_sequence_ties(
            &view.inputs,
            &inputs,
            view.schema
                .primary_position()
                .ok_or_else(|| storage("compaction schema has no primary key"))?,
        )?;
        {
            let _flush = lock.lock();
            if !self.prepare_maintenance_boundary(handle, true)? {
                return Ok(0);
            }
        }
        #[cfg(feature = "fault-injection")]
        self.compaction_pause(crate::CompactionPausePoint::BeforePrepare)?;
        #[cfg(feature = "fault-injection")]
        let fault = self.arm_compaction_fault();
        let deletes = handle.read().compaction_deletes(&inputs)?;
        if view.sync_inherited {
            flush::sync_inherited(&view.dir, &view.manifest).map_err(storage)?;
        }
        let mut prepared = compaction::prepare(&view.dir, &view.schema, inputs, &deletes, || {
            self.maintenance_cancelled()
        })
        .map_err(|error| match error {
            EngineError::Closed => self.compact_cancel_reason(),
            error => Stop::Failed(error),
        })?;
        #[cfg(feature = "fault-injection")]
        self.compaction_pause(crate::CompactionPausePoint::BeforeCommit)?;
        if self.maintenance_cancelled() {
            return Err(self.compact_cancel_reason());
        }
        let _flush = lock.lock();
        if !self.prepare_maintenance_boundary(handle, true)? {
            return Err(storage("compaction deferred until foreground flush retry").into());
        }
        let manifest = {
            let collection = handle.read();
            if collection.is_deleted() {
                return Err(Stop::Deleted);
            }
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            if !p.can_compact().map_err(storage)? {
                return Err(storage("compaction state changed before commit").into());
            }
            collection.validate_compaction(&prepared)?;
            p.compaction_sources(prepared.outputs.len())
                .map_err(storage)?;
            p.manifest.clone()
        };
        if self.maintenance_cancelled() {
            return Err(self.compact_cancel_reason());
        }
        self.commit_prepared(
            handle,
            CommitInput {
                dir: &view.dir,
                pins: &view.pins,
                manifest: &manifest,
                gc: true,
                phase,
                cleanup,
                #[cfg(feature = "fault-injection")]
                fault,
            },
            &mut prepared,
            None,
        )
        .map_err(Stop::Failed)
    }

    /// 普通合并沿用原有语义：关闭期间照常做完，只有 `abort` 才算关闭。
    fn compact_cancel_reason(&self) -> Stop {
        if self.maintenance.abort.load(Ordering::Acquire) {
            Stop::Closing
        } else {
            Stop::Namespace
        }
    }

    #[cfg(feature = "fault-injection")]
    fn arm_compaction_fault(&self) -> Option<crate::CompactionFault> {
        let fault = self.maintenance.fault.lock().take();
        match fault {
            Some(crate::CompactionFault::PreparePanic) => {
                panic!("injected compaction preparation panic")
            }
            Some(crate::CompactionFault::BeforeReplacePanic) => {
                fs_commit::inject_manifest_panic_once(fs_commit::CommitPhase::BeforeReplace)
            }
            Some(crate::CompactionFault::AfterReplacePanic) => {
                fs_commit::inject_manifest_panic_once(fs_commit::CommitPhase::AfterReplace)
            }
            Some(crate::CompactionFault::DirectorySyncIo) => {
                fs_commit::inject_manifest_dir_sync_failure_once()
            }
            Some(crate::CompactionFault::ExitBeforeReplace) => {
                fs_commit::inject_manifest_process_exit_once(fs_commit::CommitPhase::BeforeReplace)
            }
            Some(crate::CompactionFault::ExitAfterReplace) => {
                fs_commit::inject_manifest_process_exit_once(fs_commit::CommitPhase::AfterReplace)
            }
            _ => {}
        }
        fault
    }

    /// 提交已准备好的输出：改名、替换 manifest、在状态写锁内发布、清理旧文件。调用方持共享许可与 flush 锁，
    /// 已完成提交前的检查。`reclaim` 给出映射时是单个文件的原位回收（0056），否则是普通合并（0010）。
    fn commit_prepared(
        &self,
        handle: &CollectionHandle,
        input: CommitInput<'_>,
        prepared: &mut crate::storage::compaction::Prepared,
        reclaim: Option<&crate::storage::reclaim::Mapping>,
    ) -> Result<usize> {
        use crate::storage::compaction;
        let CommitInput {
            dir,
            pins,
            manifest,
            gc,
            phase,
            cleanup,
            ..
        } = input;
        #[cfg(feature = "fault-injection")]
        let fault = input.fault;
        let submission = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            compaction::promote(dir, prepared, pins)?;
            let (candidate, threshold, obsolete) =
                compaction::candidate(manifest, prepared, pins, gc)?;
            // 写锁外能做的在替换 manifest 之前做完：替换之后只剩发布，这里失败仍是提交前失败。
            let staged = reclaim.map(|mapping| {
                let placeholder = prepared.inputs[0].source;
                let pieces = crate::collection::reclaim_pieces(prepared, placeholder);
                (mapping, pieces)
            });
            let durability_error = match fs_commit::commit_manifest(dir, &candidate) {
                Ok(_) => {
                    phase.set(fs_commit::CommitPhase::AfterReplace);
                    None
                }
                Err(error) if error.phase == fs_commit::CommitPhase::AfterReplace => {
                    phase.set(fs_commit::CommitPhase::AfterReplace);
                    Some(error.to_string())
                }
                Err(error) => return Err(storage(error)),
            };
            Ok((candidate, threshold, obsolete, durability_error, staged))
        }))
        .unwrap_or_else(|payload| {
            Err(storage(format!(
                "compaction submission panicked ({:?}): {}",
                phase.get(),
                crate::error::panic_description(payload.as_ref())
            )))
        });
        if submission.is_err() && phase.get() == fs_commit::CommitPhase::BeforeReplace {
            // 保留到下一次持 flush 锁的清理；最终名可能被前台 flush 复用，不能在 Drop 中删除。
            handle
                .write()
                .persistent_mut()
                .ok_or_else(|| storage("persistent state missing"))?
                .compaction_cleanup
                .extend(prepared.outputs.iter().filter_map(|output| {
                    output
                        .relative
                        .as_ref()
                        .map(|name| PathBuf::from(&prepared.partition).join(name))
                }));
        }
        let (candidate, threshold, obsolete, durability_error, staged) = submission?;
        #[cfg(feature = "fault-injection")]
        if let Err(error) = self.compaction_pause(crate::CompactionPausePoint::AfterReplace) {
            if let Some(p) = handle.write().persistent_mut() {
                p.poison();
            }
            return Err(storage(format!(
                "compaction pause failed after replace: {error}"
            )));
        }
        let requested = self.maintenance.diagnostics.then(std::time::Instant::now);
        let mut collection = handle.write();
        let acquired = requested.map(|_| std::time::Instant::now());
        let publication = state_change(&mut collection, |c| {
            #[cfg(feature = "fault-injection")]
            if matches!(fault, Some(crate::CompactionFault::PublishPanic)) {
                panic!("injected compaction publication panic");
            }
            match staged {
                Some((mapping, pieces)) => c.publish_reclaim(
                    prepared,
                    mapping,
                    pieces,
                    candidate,
                    durability_error.clone(),
                ),
                None => {
                    c.publish_compaction(prepared, candidate, threshold, durability_error.clone())
                }
            }
        });
        if let Err(error) = publication {
            if let Some(p) = collection.persistent_mut() {
                p.poison();
            }
            return Err(error);
        }
        collection
            .persistent_mut()
            .ok_or_else(|| storage("persistent state missing"))?
            .compaction_cleanup
            .extend(obsolete);
        let held = acquired.map(|start| start.elapsed());
        drop(collection);
        let input_rows = prepared.input_rows;
        if let (Some(requested), Some(acquired), Some(held)) = (requested, acquired, held) {
            eprintln!(
                "compaction publication: input_rows={} wait_seconds={:.6} lock_seconds={:.6}",
                input_rows,
                acquired.duration_since(requested).as_secs_f64(),
                held.as_secs_f64(),
            );
        }
        if let Some(reason) = durability_error {
            return Err(storage(format!(
                "compaction manifest replaced but durability unconfirmed: {reason}"
            )));
        }
        if reclaim.is_some() {
            self.forget_stale_deletes(handle, threshold)?;
        }
        cleanup.set(true);
        #[cfg(feature = "fault-injection")]
        if matches!(fault, Some(crate::CompactionFault::CleanupPanic)) {
            panic!("injected compaction cleanup panic");
        }
        self.cleanup_compaction_files(handle)?;
        Ok(input_rows)
    }

    /// 回收提交之后移除低于 GC 阈值的删除记录。它们已没有可作用的行，晚一点移除不改变任何结果，所以分批取
    /// 状态写锁：大文件被整个删光时记录有几十万条，放在发布里会让读写长时间等待。
    ///
    /// 已提交删除表归可见性所有，写入路径要读它，不能整个取出；在锁内遍历整张表又会远超读锁关口。所以短暂取
    /// 读锁复制表的 `Arc`，在锁外挑选，放掉这份引用之后再分批移除（0057）。调用方持 flush 锁，已提交删除表只在
    /// 这把锁下修改，挑出的就是移除时的内容；移除时仍按序号比对，这一前提被打破也不会误删。
    fn forget_stale_deletes(
        &self,
        handle: &CollectionHandle,
        threshold: Option<u64>,
    ) -> Result<()> {
        let missing = || storage("persistent state missing");
        let clock = self.maintenance.diagnostics.then(std::time::Instant::now);
        let collection = handle.read();
        let read_lock = clock.map(|_| std::time::Instant::now());
        let committed = Arc::clone(
            collection
                .persistent()
                .ok_or_else(missing)?
                .visibility
                .committed_deletes(),
        );
        let read_lock = read_lock.map(|at| at.elapsed());
        drop(collection);
        let selecting = clock.map(|_| std::time::Instant::now());
        let stale = committed.select(|seq| threshold.is_none_or(|t| *seq < t));
        let selecting = selecting.map(|at| at.elapsed());
        drop(committed);
        if stale.is_empty() {
            return Ok(());
        }
        let mut max_batch = std::time::Duration::ZERO;
        for batch in stale.batches(crate::storage::reclaim::CHECK_ROWS) {
            // 剩下的记录只占内存，重开后不再出现。
            if self.is_closing() {
                return Ok(());
            }
            let mut collection = handle.write();
            let held = clock.map(|_| std::time::Instant::now());
            let result = state_change(&mut collection, |c| {
                c.persistent_mut()
                    .ok_or_else(missing)?
                    .visibility
                    .forget_deletes(batch)
                    .map_err(storage)
            });
            if let Err(error) = result {
                if let Some(p) = collection.persistent_mut() {
                    p.poison();
                }
                return Err(error);
            }
            max_batch = max_batch.max(held.map_or(max_batch, |at| at.elapsed()));
            drop(collection);
            #[cfg(feature = "fault-injection")]
            self.compaction_pause(crate::CompactionPausePoint::BetweenForgetBatches)?;
        }
        let entries = stale.len();
        let staged_bytes = stale.staged_bytes();
        drop(stale);
        // 删除重负载后不能让已过期表长期保留峰值桶容量；已清空的表在锁外释放，避免分配器回收阻塞前台。
        let mut collection = handle.write();
        let held = clock.map(|_| std::time::Instant::now());
        let visibility = &mut collection.persistent_mut().ok_or_else(missing)?.visibility;
        let retired = visibility.shrink_committed_deletes();
        let shrink = held.map(|at| at.elapsed());
        let remaining = visibility.committed_deletes().len();
        drop(collection);
        drop(retired);
        if let (Some(read_lock), Some(selecting), Some(shrink)) = (read_lock, selecting, shrink) {
            eprintln!(
                "forget deletes: entries={entries} remaining={remaining} staged_bytes={staged_bytes} \
                 read_lock_seconds={:.6} select_seconds={:.6} max_batch_lock_seconds={:.6} \
                 shrink_lock_seconds={:.6}",
                read_lock.as_secs_f64(),
                selecting.as_secs_f64(),
                max_batch.as_secs_f64(),
                shrink.as_secs_f64(),
            );
        }
        Ok(())
    }

    fn prepare_maintenance_boundary(
        &self,
        handle: &CollectionHandle,
        cleanup_wal: bool,
    ) -> Result<bool> {
        let (dir, limit) = {
            let collection = handle.read();
            if collection.is_deleted() {
                return Err(EngineError::Closed);
            }
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            if p.poisoned() {
                return Err(storage(
                    "collection state is unusable after a storage failure",
                ));
            }
            // 后台维护不能绕过前台重试节流，也不能抢先消耗前台故障注入/重新提交边界；清空的清理未完成时暂停。
            if p.needs_retry() || p.truncate_cleanup.is_some() {
                return Ok(false);
            }
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            (p.dir.clone(), p.committed_wal_limit())
        };
        if cleanup_wal && let Some(limit) = limit {
            crate::storage::flush::cleanup_wal(&dir.join("wal"), limit).map_err(storage)?;
        }
        self.cleanup_compaction_files(handle)?;
        self.cleanup_partition_files(handle)?;
        Ok(true)
    }

    fn cleanup_compaction_files(&self, handle: &CollectionHandle) -> Result<()> {
        let (dir, pins, obsolete) = {
            let c = handle.read();
            let p = c
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            if p.retry_manifest() || p.poisoned() {
                return Ok(());
            }
            let obsolete: Vec<_> = p
                .compaction_cleanup
                .iter()
                .filter(|path| {
                    let mut parts = path.components();
                    let Some(std::path::Component::Normal(name)) = parts.next() else {
                        return true;
                    };
                    let relative = parts.as_path().to_str();
                    !name
                        .to_str()
                        .and_then(|name| p.manifest.partitions.get(name))
                        .is_some_and(|files| {
                            files
                                .data_files
                                .iter()
                                .chain(&files.delta_files)
                                .any(|f| Some(f.as_str()) == relative)
                        })
                })
                .cloned()
                .collect();
            (p.dir.clone(), p.pinned_files.clone(), obsolete)
        };
        if obsolete.is_empty() {
            handle
                .write()
                .persistent_mut()
                .ok_or_else(|| storage("persistent state missing"))?
                .compaction_cleanup
                .clear();
            return Ok(());
        }
        let finished = crate::storage::compaction::cleanup(&dir, &obsolete, &pins, || {
            self.maintenance_cancelled() || handle.read().persistent().is_some_and(|p| p.poisoned())
        })?;
        if finished {
            handle
                .write()
                .persistent_mut()
                .ok_or_else(|| storage("persistent state missing"))?
                .compaction_cleanup
                .clear();
        }
        Ok(())
    }

    #[cfg(feature = "fault-injection")]
    pub fn wait_for_maintenance(
        &self,
        database: &str,
        name: &str,
        timeout: std::time::Duration,
    ) -> Result<crate::MaintenanceReport> {
        let key = self.key(database, name)?;
        validate_filesystem_name(name, "collection")?;
        let cached = self.collections.read().get(&key).cloned();
        let handle = match cached {
            Some(handle) => handle,
            None => self.collection(database, name)?,
        };
        let status = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .maintenance_status
            .clone();
        status.wait(timeout)
    }

    /// 等到该集合的维护与回收都做完（队列中没有它，也不在执行），返回累计统计。
    #[cfg(feature = "fault-injection")]
    pub fn wait_for_reclaim(
        &self,
        database: &str,
        name: &str,
        timeout: std::time::Duration,
    ) -> Result<crate::MaintenanceReport> {
        let handle = self.collection(database, name)?;
        self.maintenance.wait_idle(&handle, timeout)?;
        let status = handle
            .read()
            .persistent()
            .map(|p| Arc::clone(&p.maintenance_status))
            .ok_or_else(|| storage("persistent state missing"))?;
        Ok(status.report())
    }

    #[cfg(feature = "fault-injection")]
    pub fn set_reclaim_policy(&self, percent: usize, min_rows: usize) {
        *self.maintenance.policy.lock() = crate::storage::reclaim::Policy { percent, min_rows };
    }

    #[cfg(feature = "fault-injection")]
    pub fn pause_compaction_before_commit_once(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        self.pause_compaction_once(crate::CompactionPausePoint::BeforeCommit, entered, resume);
    }

    #[cfg(feature = "fault-injection")]
    pub fn pause_compaction_once(
        &self,
        point: crate::CompactionPausePoint,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self.maintenance.pause.lock() = Some((point, entered, resume));
    }

    #[cfg(feature = "fault-injection")]
    fn compaction_pause(&self, point: crate::CompactionPausePoint) -> Result<()> {
        let pause = {
            let mut slot = self.maintenance.pause.lock();
            if slot.as_ref().is_some_and(|(wanted, _, _)| *wanted == point) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, entered, resume)) = pause {
            entered.send(()).map_err(storage)?;
            resume
                .recv_timeout(std::time::Duration::from_secs(30))
                .map_err(storage)?;
        }
        Ok(())
    }

    #[cfg(feature = "fault-injection")]
    pub fn inject_compaction_fault_once(&self, fault: crate::CompactionFault) {
        *self.maintenance.fault.lock() = Some(fault);
    }

    #[cfg(feature = "fault-injection")]
    pub fn pending_namespace_changes(&self) -> usize {
        self.namespace_waiters.load(Ordering::Acquire)
    }

    #[cfg(feature = "fault-injection")]
    pub fn trace_next_maintenance(&self, trace: std::sync::mpsc::Sender<Vec<fs_commit::FsEvent>>) {
        *self.maintenance.trace.lock() = Some(trace);
    }

    fn name_lease(&self, key: &CollectionKey) -> NameLease<'_> {
        let mut registry = self.name_locks.lock();
        let lock = match registry.get(key).and_then(Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(NameMutex::new(()));
                registry.insert(key.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        NameLease {
            registry: &self.name_locks,
            key: key.clone(),
            lock: Some(lock),
        }
    }

    fn remember_open_failure(&self, key: &CollectionKey, error: EngineError) -> EngineError {
        if let Some(failure) = OpenFailure::from_error(&error) {
            self.open_failures.write().insert(key.clone(), failure);
        }
        error
    }

    fn opening_error(&self, key: &CollectionKey, error: recovery::RecoveryError) -> EngineError {
        let cache = cacheable_recovery_error(&error);
        let error = recovery_error(error);
        if cache {
            self.remember_open_failure(key, error)
        } else {
            error
        }
    }

    fn collection_inner(&self, key: &CollectionKey) -> Result<CollectionHandle> {
        let name = key.name.as_str();
        validate_filesystem_name(name, "collection")?;
        if let Some(handle) = self.collections.read().get(key) {
            return Ok(Arc::clone(handle));
        }
        let lease = self.name_lease(key);
        let _name = lease.mutex().lock();
        if let Some(handle) = self.collections.read().get(key) {
            return Ok(Arc::clone(handle));
        }
        if !self.exact_collection_name(key)? {
            return Err(EngineError::CollectionNotFound(name.to_owned()));
        }
        let path = self.database(&key.database)?.collection_path(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(EngineError::CollectionNotFound(name.to_owned()));
            }
            Err(error) => return Err(storage(error)),
        };
        if !metadata.file_type().is_dir() || !path.join("schema.json").is_file() {
            return Err(EngineError::CollectionNotFound(name.to_owned()));
        }
        if let Some(failure) = self.open_failures.read().get(key) {
            return Err(failure.error());
        }
        // 0023 A「清空 / 重开处理」：在读取 WAL 与孤儿清理之前；失败不缓存，下次访问重试。
        truncate_intent::settle(&path, name, truncate_cleanup_fault).map_err(storage)?;
        // 不区分大小写的文件系统上只接受目录项的实际名字。
        let recovered =
            recovery::load_committed(&path).map_err(|error| self.opening_error(key, error))?;
        for warning in &recovered.wal_warnings {
            eprintln!("collection {name:?} recovered only a validated WAL prefix: {warning}");
        }
        let manifest = recovered.manifest.clone();
        let pinned_files = recovered.pinned_files.clone();
        let collection = Collection::from_recovered(name, recovered, path.clone())
            .map_err(|error| self.remember_open_failure(key, error))?;
        #[cfg(feature = "fault-injection")]
        OPEN_CLEANUP_PAUSE.with(|slot| -> Result<()> {
            if let Some((entered, resume)) = slot.borrow_mut().take() {
                entered.send(()).map_err(storage)?;
                resume.recv().map_err(storage)?;
            }
            Ok(())
        })?;
        for warning in recovery::cleanup_unreferenced(
            &path,
            &manifest,
            &pinned_files,
            recovery::CleanupScope::Opening,
        )
        .map_err(|error| self.opening_error(key, error))?
        {
            eprintln!("collection {name:?} orphan cleanup deferred: {warning}");
        }
        let handle = Arc::new(RwLock::new(collection));
        // 旧版本留下的积压在提供服务之前修复，只读使用也能回收；失败不缓存，下次访问重试（3.x 同样让打开失败）。
        let over_budget = handle
            .read()
            .persistent()
            .is_some_and(|p| p.should_auto_flush(self.flush_budgets));
        if over_budget {
            self.flush_handle_with(&handle, true, false)?;
        }
        self.collections
            .write()
            .insert(key.clone(), Arc::clone(&handle));
        drop(_name);
        drop(lease);
        self.schedule_maintenance(&handle);
        Ok(handle)
    }

    /// 3.x 的 `has_collection`：先确认数据库、再解析别名，之后只看目录与 `schema.json`，不打开集合，
    /// 因此打不开或含范围外内容的集合也算存在。目录的判定与别名目标、[`Db::collection`] 相同：名字含路径分隔符、
    /// 只差大小写、符号链接目录或 `schema.json` 不是文件时不存在（3.x 按拼出的路径判断，见 0006 差异表）。
    pub fn has_collection(&self, database: &str, name: &str) -> Result<bool> {
        let key = self.resolve(self.key(database, name)?)?;
        self.alias_target_exists(&*self.database(&key.database)?, &key.name)
    }

    /// 全部 collection 的名字与 load 状态。先在表读锁内取出句柄，放开表锁后再读各自的状态：
    /// 等待 collection 锁时若仍持有表锁，排队的写者会让所有 RPC 都停在表锁上。
    /// 取出之后被并发 drop 的 collection 仍会列出，不会报错。
    pub fn list_collections(&self, database: &str) -> Result<Vec<(String, LoadState)>> {
        let scope = self.key(database, "")?;
        let root = self.database(&scope.database)?.collections_dir();
        match fs::symlink_metadata(&root) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Err(storage("collections path is not a directory")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(storage(error)),
        }
        let entries = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(storage(error)),
        };
        let mut result = Vec::new();
        for entry in entries {
            let entry = entry.map_err(storage)?;
            if !entry.file_type().map_err(storage)?.is_dir()
                || !entry.path().join("schema.json").is_file()
            {
                continue;
            }
            let key = CollectionKey {
                name: entry.file_name().to_string_lossy().into_owned(),
                ..scope.clone()
            };
            let cached = self.collections.read().get(&key).cloned();
            let state = if let Some(handle) = cached {
                let collection = handle.read();
                if collection.is_deleted() || collection.persistent().is_some_and(|p| p.poisoned())
                {
                    LoadState::Released
                } else {
                    collection.load_state()
                }
            } else {
                let failed = self.open_failures.read().contains_key(&key);
                if failed {
                    LoadState::Released
                } else {
                    unopened_load_state(&entry.path())
                }
            };
            result.push((key.name, state));
        }
        result.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(result)
    }

    /// 3.x `alter_collection_properties`：先删 `delete_keys` 再设 `properties`（新键追加、已有键原位替换），
    /// 值为字符串。持独占许可（0023 A「对合同方向的细化」）；集合须能按本实现打开，范围外 schema 返回
    /// Unsupported。请求中的 `timezone` 由 schema 校验（非空且能解析），因而先判集合存在、坏值零写入。
    pub fn alter_collection(
        &self,
        database: &str,
        name: &str,
        properties: &[(String, String)],
        delete_keys: &[String],
    ) -> Result<()> {
        let key = self.key(database, name)?;
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        let key = self.resolve(key)?;
        let handle = checked_read_handle(self.collection_inner(&key)?)?;
        let lock = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .flush_lock();
        let _flush = lock.lock();
        let (dir, mut schema) = {
            let collection = handle.read();
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            (p.dir.clone(), collection.schema().clone())
        };
        schema
            .properties
            .retain(|(key, _)| !delete_keys.contains(key));
        for (key, value) in properties {
            match schema.properties.iter_mut().find(|(k, _)| k == key) {
                Some(entry) => entry.1.clone_from(value),
                None => schema.properties.push((key.clone(), value.clone())),
            }
        }
        let database_timezone = || self.database_timezone_of(&key.database);
        schema.validate_with(&database_timezone)?;
        let current = fs::read(dir.join("schema.json")).map_err(storage)?;
        let bytes = SchemaFile::with_properties(&current, &key.name, &schema.properties)
            .map_err(storage)?;
        // 已是规范字节时不写；只差键序（0.3.0rc3 写出的文件）或名字时照常重写。
        if bytes != current {
            let fault = |point| {
                #[cfg(feature = "fault-injection")]
                directory_fault(
                    DirectoryOperation::Alter,
                    match point {
                        fs_commit::ReplacePoint::BeforeRename => DirectoryPoint::BeforeRename,
                        fs_commit::ReplacePoint::AfterRename => DirectoryPoint::AfterRename,
                    },
                )?;
                #[cfg(not(feature = "fault-injection"))]
                let _point: fs_commit::ReplacePoint = point;
                Ok(())
            };
            match fs_commit::replace_file(&dir, "schema.json", &bytes, fault) {
                Ok(()) => {}
                Err(fs_commit::ReplaceError::Unchanged(error)) => return Err(storage(error)),
                Err(fs_commit::ReplaceError::Unconfirmed(error)) => {
                    handle.write().set_properties(schema.properties);
                    *blocked = true;
                    return Err(storage(format!(
                        "collection properties were changed, but schema.json durability is unconfirmed: {error}"
                    )));
                }
            }
        }
        handle.write().set_properties(schema.properties);
        Ok(())
    }

    /// 0023 A「清空」：独占许可下 flush 全部数据、把 `wal/` 整体移入 staging、写清空意图，以一次 manifest 替换为
    /// 提交点，按重开的路径重建读视图后清理旧文件。判定顺序同 3.x：解析别名 → 集合存在（非法名字视为不存在）。
    /// 集合须能按本实现打开，范围外 schema 返回 Unsupported、零写入。
    pub fn truncate_collection(&self, database: &str, name: &str) -> Result<()> {
        let key = self.key(database, name)?;
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        let key = self.resolve(key)?;
        if !self.alias_target_exists(&*self.database(&key.database)?, &key.name)? {
            return Err(EngineError::CollectionNotFound(key.name));
        }
        let handle = checked_read_handle(self.collection_inner(&key)?)?;
        let lease = self.name_lease(&key);
        let _name = lease.mutex().lock();
        let lock = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .flush_lock();
        let _flush = lock.lock();
        let replaced = std::cell::Cell::new(false);
        let result = self.truncate_handle(&key, &handle, &mut blocked, &replaced);
        if result.is_err() && !replaced.get() {
            // 数据仍在，而内部的 flush 可能已解除门闩或提交了新的删除，这条路径又不排维护（0056）。
            // 状态锁已随内层返回放开：入队要读集合状态，持写锁时会自死锁。
            self.maintenance.mark_reclaim(&handle);
        }
        result
    }

    /// 清空的第 1–7 步，调用方持独占许可、名字锁与 flush 锁；`replaced` 在 manifest 替换后置真。
    fn truncate_handle(
        &self,
        key: &CollectionKey,
        handle: &CollectionHandle,
        blocked: &mut bool,
        replaced: &std::cell::Cell<bool>,
    ) -> Result<()> {
        self.check_partition_index_intent(handle)?;
        if truncate_cleanup_pending(handle) {
            self.cleanup_truncated(handle, blocked)?;
        }

        let mut collection = handle.write();
        // 第 2 步：flush 并确认 manifest 提交与目录同步都已完成。
        self.flush_locked(&mut collection)?;
        let dir = {
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            if p.needs_retry() {
                return Err(storage("a failed flush must complete before truncation"));
            }
            p.dir.clone()
        };
        // 第 4 步的意图只读取 flush 之后的磁盘状态，先构造并校验，使 snapshot 等不合格时在任何变更之前拒绝。
        let old_manifest = match fs::read(dir.join("manifest.json")) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(storage(error)),
        };
        let (intent, candidate) = TruncateIntent::prepare(&dir, old_manifest)
            .map_err(|reason| storage(format!("cannot prepare truncation: {reason}")))?;
        // 第 3 步
        let staging_wal = self.move_truncated_wal(&mut collection, &dir, blocked)?;
        // 第 4 步：替换之前的任何失败都使集合保持操作前状态；已迁移的 WAL 全是已提交行，尽力删除。
        let abandon = |reason: String, intent_written: bool| {
            let mut reason = reason;
            if intent_written
                && let Err(error) = truncate_intent::remove(
                    &dir,
                    truncate_replace_fault(
                        TruncateStep::IntentRemove,
                        TruncateStep::IntentRemoveAfter,
                    ),
                )
            {
                // 重开时 manifest 不等于候选，照样删除意图。
                reason = format!("{reason}; truncate intent cleanup deferred: {error}");
            }
            discard_truncated_wal(staging_wal.as_deref());
            storage(reason)
        };
        match truncate_intent::write(
            &dir,
            &intent,
            truncate_replace_fault(TruncateStep::Intent, TruncateStep::IntentAfterRename),
        ) {
            Ok(()) => {}
            Err(fs_commit::ReplaceError::Unchanged(error)) => {
                return Err(abandon(
                    format!("cannot write truncate intent: {error}"),
                    false,
                ));
            }
            Err(fs_commit::ReplaceError::Unconfirmed(error)) => {
                return Err(abandon(
                    format!("cannot write truncate intent: {error}"),
                    true,
                ));
            }
        }
        // 第 5 步：manifest 替换是提交点。
        let outcome = guarded_io(|| truncate_fault(TruncateStep::Manifest))
            .map_err(|error| error.to_string())
            .and_then(|()| {
                let mut prepared =
                    fs_commit::prepare_manifest(&dir, &candidate).map_err(|e| e.to_string())?;
                match prepared.replace() {
                    Ok(report) => {
                        if let Some(error) = report.prev_copy_error {
                            eprintln!("truncate manifest prev copy failed for {dir:?}: {error}");
                        }
                        Ok(None)
                    }
                    Err(error) if error.phase == fs_commit::CommitPhase::AfterReplace => {
                        Ok(Some(error.to_string()))
                    }
                    Err(error) => Err(error.to_string()),
                }
            });
        let durability = outcome.map_err(|reason| abandon(reason, true))?;
        replaced.set(true);
        let rebuilt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<_> {
            truncate_fault(TruncateStep::Rebuild).map_err(storage)?;
            // 此时 `schema.json` 仍是清空开始时的磁盘内容，同一进程内的属性顺序因此与 3.x 相同。
            let recovered = recovery::load_committed(&dir).map_err(recovery_error)?;
            let mut rebuilt = Collection::from_recovered(&key.name, recovered, dir.clone())?;
            rebuilt.continue_after_truncate(&collection)?;
            Ok(rebuilt)
        }))
        .unwrap_or_else(|payload| {
            Err(storage(format!(
                "rebuild panicked: {}",
                crate::error::panic_description(payload.as_ref())
            )))
        });
        let mut rebuilt = match rebuilt {
            Ok(rebuilt) => rebuilt,
            Err(error) => {
                // 下次访问按重开的路径处理意图；迁移的 WAL 已不会再被回放。
                if let Some(p) = collection.persistent_mut() {
                    p.poison();
                }
                self.collections.write().remove(key);
                discard_truncated_wal(staging_wal.as_deref());
                return Err(storage(format!(
                    "collection was truncated, but its read view cannot be rebuilt: {error}"
                )));
            }
        };
        let p = rebuilt
            .persistent_mut()
            .ok_or_else(|| storage("persistent state missing"))?;
        p.truncate_cleanup = Some(truncate_intent::Pending {
            intent,
            staging_wal,
        });
        if let Some(reason) = &durability {
            p.mark_manifest_unconfirmed(reason.clone());
        }
        // 句柄身份不变；进行中的读请求仍使用其已取得的不可变快照。
        collection.cancel_graph_builds();
        *collection = rebuilt;
        drop(collection);
        if let Some(reason) = durability {
            return Err(storage(format!(
                "collection was truncated, but manifest durability is unconfirmed: {reason}"
            )));
        }
        truncate_pause().map_err(|error| {
            storage(format!(
                "collection was truncated, but cleanup is pending: {error}"
            ))
        })?;
        // 第 6、7 步
        self.cleanup_truncated(handle, blocked)
    }

    /// 清空第 2 步：调用方持 flush 锁与状态写锁。与 `flush_handle` 相同地重新提交、冻结并逐代提交，只是磁盘阶段
    /// 不放开状态锁；提交之后的 WAL 清理失败只记日志（第 3 步迁移整个 `wal/`）。
    fn flush_locked(&self, collection: &mut Collection) -> Result<()> {
        let p = collection
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?;
        if p.poisoned() {
            return Err(storage(
                "collection state is unusable after a storage failure",
            ));
        }
        if p.retry_manifest() {
            state_change(collection, |collection| {
                collection
                    .persistent_mut()
                    .ok_or_else(|| storage("persistent state missing"))?
                    .recommit()
                    .map_err(storage)
            })?;
        }
        state_change(collection, |collection| {
            collection
                .persistent_mut()
                .ok_or_else(|| storage("persistent state missing"))?
                .freeze_active(false)
                .map_err(storage)
        })?;
        let partition_cleanup = {
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            (p.partition_cleanup && !p.retry_manifest())
                .then(|| (p.dir.clone(), p.manifest.clone(), p.pinned_files.clone()))
        };
        if let Some((dir, manifest, pins)) = partition_cleanup {
            let warnings = recovery::cleanup_unreferenced(
                &dir,
                &manifest,
                &pins,
                recovery::CleanupScope::Running,
            )
            .map_err(recovery_error)?;
            let complete = warnings.is_empty();
            for warning in warnings {
                eprintln!("{warning}");
            }
            collection
                .persistent_mut()
                .ok_or_else(|| storage("persistent state missing"))?
                .partition_cleanup = !complete;
        }
        loop {
            let p = collection
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            let Some(work) = p.front() else {
                return Ok(());
            };
            let (manifest, dir, sync_inherited_files) =
                (p.manifest.clone(), p.dir.clone(), !p.inherited_synced());
            let schema = collection.schema().clone();
            match runtime::flush_one(&dir, &manifest, &work, &schema, sync_inherited_files) {
                Ok(outcome) => match publish_flushed(collection, &work, outcome)? {
                    Some(runtime::PostCommitError::WalCleanup(reason)) => {
                        eprintln!("WAL cleanup before truncating {dir:?} failed: {reason}");
                    }
                    Some(error) => return Err(post_commit_error(error)),
                    None => {}
                },
                Err(error) => {
                    collection
                        .persistent_mut()
                        .ok_or_else(|| storage("persistent state missing"))?
                        .failed_before_replace(error.to_string());
                    return Err(storage(error));
                }
            }
        }
    }

    /// 清空第 3 步：把已全部提交的 `wal/` 整个改名移入 staging，返回移入后的路径（没有 `wal/` 时为 None）。
    /// 不能逐个删除：中途失败留下的已提交后缀会被 3.x 重复回放。目录改名只有「仍在原处」与「已移入 staging」
    /// 两种状态，两边打开时都会清空 staging。
    fn move_truncated_wal(
        &self,
        collection: &mut Collection,
        dir: &std::path::Path,
        blocked: &mut bool,
    ) -> Result<Option<PathBuf>> {
        let wal = dir.join("wal");
        match fs::symlink_metadata(&wal) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Err(storage(format!("WAL path {wal:?} is not a directory"))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(storage(error)),
        }
        collection
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .truncate_wal_ready()
            .map_err(storage)?;
        let staging_root = self.staging_root();
        fs_commit::create_dir_synced(&staging_root).map_err(storage)?;
        let target = staging_root.join(truncate_staging_name());
        match fs::symlink_metadata(&target) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err(storage(format!("staging path {target:?} already exists"))),
            Err(error) => return Err(storage(error)),
        }
        // 之后的写入须进入编号严格更大的新代；WAL 写者在 flush 之后已全部关闭。
        let next_generation = |collection: &mut Collection| {
            state_change(collection, |collection| {
                collection
                    .persistent_mut()
                    .ok_or_else(|| storage("persistent state missing"))?
                    .freeze_active(true)
                    .map_err(storage)
            })
        };
        let moved = guarded_io(|| {
            truncate_fault(TruncateStep::Wal)?;
            fs::rename(&wal, &target)
        });
        if let Err(error) = moved {
            let reason = format!("cannot move WAL out of the truncated collection: {error}");
            return Err(match next_generation(collection) {
                Ok(()) => storage(reason),
                Err(frozen) => storage(format!("{reason}; {frozen}")),
            });
        }
        let synced = guarded_io(|| {
            truncate_fault(TruncateStep::WalSync)?;
            fs_commit::sync_dir(dir)?;
            fs_commit::sync_dir(&staging_root)
        });
        if let Err(error) = synced {
            *blocked = true;
            let reason = format!(
                "WAL was moved out of the collection, but directory durability is unconfirmed: {error}"
            );
            return Err(match next_generation(collection) {
                Ok(()) => storage(reason),
                Err(frozen) => storage(format!("{reason}; {frozen}")),
            });
        }
        Ok(Some(target))
    }

    /// 清空第 6、7 步：调用方持独占许可与 flush 锁、不持状态锁。manifest 待重新提交时先完成重新提交。
    fn cleanup_truncated(&self, handle: &CollectionHandle, blocked: &mut bool) -> Result<()> {
        let (dir, name, pending, retry_manifest) = {
            let c = handle.read();
            if c.is_deleted() {
                return Ok(());
            }
            let p = c
                .persistent()
                .ok_or_else(|| storage("persistent state missing"))?;
            if p.poisoned() {
                return Err(storage(
                    "collection state is unusable after a storage failure",
                ));
            }
            let Some(pending) = p.truncate_cleanup.clone() else {
                return Ok(());
            };
            (
                p.dir.clone(),
                c.name().to_owned(),
                pending,
                p.retry_manifest(),
            )
        };
        if retry_manifest {
            state_change(&mut handle.write(), |collection| {
                collection
                    .persistent_mut()
                    .ok_or_else(|| storage("persistent state missing"))?
                    .recommit()
                    .map_err(storage)
            })?;
        }
        match truncate_intent::cleanup(&dir, &name, &pending.intent, truncate_cleanup_fault) {
            Ok(()) => {}
            Err(truncate_intent::CleanupError::SchemaUnconfirmed(reason)) => {
                *blocked = true;
                return Err(storage(format!(
                    "collection was truncated, but schema.json durability is unconfirmed: {reason}"
                )));
            }
            Err(truncate_intent::CleanupError::Pending(reason)) => {
                return Err(storage(format!(
                    "collection was truncated, but cleanup is pending: {reason}"
                )));
            }
        }
        let pins = crate::storage::snapshot::load_pins(&dir).map_err(|error| {
            storage(format!(
                "collection was truncated, but cleanup is pending: {error}"
            ))
        })?;
        {
            let mut c = handle.write();
            let p = c
                .persistent_mut()
                .ok_or_else(|| storage("persistent state missing"))?;
            p.pinned_files = pins;
            p.truncate_cleanup = None;
        }
        discard_truncated_wal(pending.staging_wal.as_deref());
        Ok(())
    }

    /// 写请求发现清空的清理未完成、放开共享许可之后：重新取得独占许可、名字锁与 flush 锁，重新确认后清理。
    /// 集合已不在表中（之后被删除或改名）时直接返回，由原请求从头重新判定。
    fn retry_truncate_cleanup_exclusive(&self, key: &CollectionKey) -> Result<()> {
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        let lease = self.name_lease(key);
        let _name = lease.mutex().lock();
        let handle = self.collections.read().get(key).cloned();
        match handle {
            Some(handle) => self.retry_truncate_cleanup_locked(&handle, &mut blocked),
            None => Ok(()),
        }
    }

    /// 已持独占许可的操作（分区变更）在改写 manifest 之前补做清空的清理。
    fn retry_truncate_cleanup_locked(
        &self,
        handle: &CollectionHandle,
        blocked: &mut bool,
    ) -> Result<()> {
        if !truncate_cleanup_pending(handle) {
            return Ok(());
        }
        let lock = handle
            .read()
            .persistent()
            .ok_or_else(|| storage("persistent state missing"))?
            .flush_lock();
        let _flush = lock.lock();
        self.cleanup_truncated(handle, blocked)
    }

    /// 0023 A「改名」：P0 检查 → P1a 同步旧句柄的 WAL → P1b 意图与目录改名 → P2 退役旧名 → P3 改写
    /// `schema.json` 的名字与别名 → P4 删除意图。判定顺序同 3.x：解析旧名（可以是别名）→ 旧名存在 → 新名合法 →
    /// 新名冲突；`new_db` 按取舍 4 在旧名判定之前拒绝。持独占许可，因而与 create、drop 及别名写入不交错。
    pub fn rename_collection(
        &self,
        database: &str,
        old: &str,
        new: &str,
        new_db: &str,
    ) -> Result<()> {
        let key = self.key(database, old)?;
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        let state_arc = self.database(&key.database)?;
        let state = &*state_arc;
        self.settle_pending_rename(state, &mut blocked)?;
        if !new_db.is_empty() && new_db != key.database {
            return Err(EngineError::unsupported(
                "cross-database rename",
                format!(
                    "renaming a collection into database {} is not supported",
                    py_repr(new_db)
                ),
            ));
        }
        let _namespace = self.namespace.lock();
        let old_key = self.resolve(key)?;
        // 与 3.x 的 `has_collection` 相同，非法名字视为不存在。
        if !self.alias_target_exists(state, &old_key.name)? {
            return Err(EngineError::CollectionNotFound(old_key.name));
        }
        validate_filesystem_name(new, "collection")?;
        let old_dir = state.collection_path(&old_key.name);
        let new_dir = state.collection_path(new);
        // 新名路径存在即「已存在」：含没有 `schema.json` 的残留目录与只差大小写的名字（0023 有意的差异），不覆盖任何目录。
        let alias_taken = {
            let mut cache = state.aliases.lock();
            alias::load(&mut cache, &state.root)?.contains_key(new)
        };
        if alias_taken || path_exists(&new_dir)? {
            return Err(EngineError::CollectionAlreadyExists(new.to_owned()));
        }
        let new_key = CollectionKey {
            database: old_key.database.clone(),
            name: new.to_owned(),
        };
        let leases = [self.name_lease(&old_key), self.name_lease(&new_key)];
        let _names = NameLease::lock_pair(&leases[0], &leases[1]);
        let current = fs::read(old_dir.join("schema.json")).map_err(storage)?;
        SchemaFile::with_name(&current, new).map_err(storage)?;

        // P1a：同 drop，标记已移除后同步全部 WAL；之后的维护在提交边界看到标记即放弃。
        let handle = self.collections.read().get(&old_key).cloned();
        let flush_lock = handle
            .as_ref()
            .and_then(|h| h.read().persistent().map(|p| p.flush_lock()));
        let _flush = flush_lock.as_ref().map(|lock| lock.lock());
        if let Some(handle) = &handle {
            state_change(&mut handle.write(), |collection| {
                collection.mark_deleted(true);
                if let Some(persistent) = collection.persistent_mut()
                    && let Err(error) = persistent.sync_retained_wal()
                {
                    collection.mark_deleted(false);
                    return Err(storage(error));
                }
                Ok(())
            })?;
        }

        // P1b
        let intent = RenameIntent {
            old: old_key.name.clone(),
            new: new.to_owned(),
        };
        let written = rename_intent::write(
            &state.root,
            &intent,
            rename_replace_fault(RenameStep::Intent, RenameStep::IntentAfterRename),
        );
        if let Err(
            fs_commit::ReplaceError::Unchanged(error) | fs_commit::ReplaceError::Unconfirmed(error),
        ) = written
        {
            return Err(self.abort_rename(
                state,
                handle.as_ref(),
                format!("cannot write rename intent: {error}"),
            ));
        }
        let moved = guarded_io(|| {
            rename_fault(RenameStep::Directory)?;
            fs::rename(&old_dir, &new_dir)
        });
        if let Err(error) = moved {
            return Err(self.abort_rename(state, handle.as_ref(), error.to_string()));
        }
        let mismatch = match guarded_io(|| rename_fault(RenameStep::NameVerification)) {
            Err(_) => Some(format!(
                "renamed collection name {new:?} was normalized by the filesystem"
            )),
            Ok(()) => match self.exact_name_in(state, new) {
                Ok(true) => None,
                Ok(false) => Some(format!(
                    "renamed collection name {new:?} was normalized by the filesystem"
                )),
                Err(error) => Some(error.to_string()),
            },
        };
        let collections = state.collections_dir();
        if let Some(reason) = mismatch {
            let rollback = guarded_io(|| {
                rename_fault(RenameStep::Rollback)?;
                fs::rename(&new_dir, &old_dir)?;
                fs_commit::sync_dir(&collections)
            });
            if let Err(error) = rollback {
                *blocked = true;
                return Err(storage(format!(
                    "collection name verification failed ({reason}); rollback durability is unconfirmed: {error}"
                )));
            }
            return Err(self.abort_rename(state, handle.as_ref(), reason));
        }

        // P2：核对通过后立即退役旧名，新名在第一次访问时按目录重新打开（有索引定义即 released，同 3.x）。
        {
            let mut table = self.collections.write();
            table.remove(&old_key);
            table.remove(&new_key);
        }
        {
            let mut failures = self.open_failures.write();
            failures.remove(&old_key);
            failures.remove(&new_key);
        }
        let synced = guarded_io(|| {
            rename_fault(RenameStep::CollectionsSync)?;
            fs_commit::sync_dir(&collections)
        });
        if let Err(error) = synced {
            *blocked = true;
            return Err(storage(format!(
                "collection was renamed, but directory durability is unconfirmed: {error}"
            )));
        }
        // 暂停点只在测试钩子里会失败；此时目录已改名，必须按未完成收尾，不能带着半截状态返回。
        let finished = match rename_pause(RenamePause::Retired) {
            Ok(()) => self.finish_rename(state, &intent),
            Err(error) => Err(RenameFailure::Pending(error.to_string())),
        };
        // P3、P4
        match finished {
            Ok(()) => Ok(()),
            Err(RenameFailure::Pending(reason)) => {
                *state.rename_pending.lock() = Some(reason.clone());
                Err(storage(format!(
                    "collection was renamed, but metadata maintenance is pending: {reason}"
                )))
            }
            Err(RenameFailure::Unconfirmed(reason)) => {
                *blocked = true;
                Err(storage(format!(
                    "collection was renamed, but metadata durability is unconfirmed: {reason}"
                )))
            }
        }
    }

    /// P1b 失败：删除意图（不存在也同步根目录），撤销已移除标记并让旧句柄进入编号更大的新代、恢复可写
    /// （WAL 写者已在 P1a 关闭，同 drop 目录改名失败）。只有删除意图失败时进入改名未完成状态。
    fn abort_rename(
        &self,
        state: &DatabaseState,
        handle: Option<&CollectionHandle>,
        reason: String,
    ) -> EngineError {
        let mut reason = reason;
        if let Err(error) = rename_intent::remove(
            &state.root,
            rename_replace_fault(RenameStep::IntentRemove, RenameStep::IntentRemoveAfter),
        ) {
            *state.rename_pending.lock() = Some(format!("cannot remove rename intent: {error}"));
            reason = format!("{reason}; rename intent cleanup is pending: {error}");
        }
        if let Some(handle) = handle {
            let reopened = state_change(&mut handle.write(), |collection| {
                collection.mark_deleted(false);
                if let Some(persistent) = collection.persistent_mut() {
                    persistent.freeze_active(true).map_err(storage)?;
                }
                Ok(())
            });
            if let Err(error) = reopened {
                reason = format!("{reason}; {error}");
            }
        }
        storage(reason)
    }

    /// P3、P4：把新目录 `schema.json` 的 `collection_name` 改为新名、把指向旧名的别名改指新名并写出
    /// `aliases.json`（3.x 改名总会写出它，没有别名时为 `{}`）、删除意图。每一步先比较规范字节，已完成则只
    /// 同步所在目录，确认上一次未确认的替换；因此当前实例的重试与重开时的收尾都可重入。
    fn finish_rename(
        &self,
        state: &DatabaseState,
        intent: &RenameIntent,
    ) -> std::result::Result<(), RenameFailure> {
        let pending = |error: &dyn std::fmt::Display| RenameFailure::Pending(error.to_string());
        let replaced = |result: std::result::Result<(), fs_commit::ReplaceError>| match result {
            Ok(()) => Ok(()),
            Err(fs_commit::ReplaceError::Unchanged(error)) => Err(pending(&error)),
            Err(fs_commit::ReplaceError::Unconfirmed(error)) => {
                Err(RenameFailure::Unconfirmed(error.to_string()))
            }
        };
        let dir = state.collection_path(&intent.new);
        let current = fs::read(dir.join("schema.json")).map_err(|e| pending(&e))?;
        let bytes = SchemaFile::with_name(&current, &intent.new).map_err(|e| pending(&e))?;
        if bytes == current {
            fs_commit::sync_dir(&dir).map_err(|e| pending(&e))?;
        } else {
            replaced(fs_commit::replace_file(
                &dir,
                "schema.json",
                &bytes,
                rename_replace_fault(RenameStep::Schema, RenameStep::SchemaAfterRename),
            ))?;
        }
        rename_pause(RenamePause::SchemaReplaced).map_err(|e| pending(&e))?;
        {
            let mut cache = state.aliases.lock();
            let aliases = alias::load(&mut cache, &state.root).map_err(|e| pending(&e))?;
            let mut next = aliases.clone();
            for target in next.values_mut() {
                if *target == intent.old {
                    intent.new.clone_into(target);
                }
            }
            let on_disk = match fs::read(state.root.join("aliases.json")) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(pending(&error)),
            };
            if on_disk.as_deref() != Some(alias::to_bytes(&next).as_slice()) {
                let result = alias::write(
                    &state.root,
                    &next,
                    rename_replace_fault(RenameStep::Aliases, RenameStep::AliasesAfterRename),
                );
                if !matches!(result, Err(fs_commit::ReplaceError::Unchanged(_))) {
                    *aliases = next;
                }
                replaced(result)?;
            }
        }
        rename_intent::remove(
            &state.root,
            rename_replace_fault(RenameStep::IntentRemove, RenameStep::IntentRemoveAfter),
        )
        .map_err(|e| pending(&e))
    }

    /// 重开时与「改名未完成」状态下按磁盘上的意图收尾（0023 A「改名」的重开判定）：先同步 `collections/`，
    /// 再按精确名字且带 `schema.json` 判定新旧名字。`retry` 时意图已不存在也走一次删除（同步数据库根目录），
    /// 确认上一次未确认的删除。
    fn settle_rename(
        &self,
        state: &DatabaseState,
        retry: bool,
    ) -> std::result::Result<(), RenameFailure> {
        let pending = |error: &dyn std::fmt::Display| RenameFailure::Pending(error.to_string());
        let manual = |reason: &dyn std::fmt::Display| {
            RenameFailure::Pending(format!(
                "{reason}; stop the service, check the collections directory and aliases.json, then remove {:?} and reopen",
                state.root.join(rename_intent::INTENT_FILE)
            ))
        };
        let intent = match rename_intent::read(&state.root) {
            Ok(Some(intent)) => intent,
            Ok(None) if retry => {
                return rename_intent::remove(
                    &state.root,
                    rename_replace_fault(RenameStep::IntentRemove, RenameStep::IntentRemoveAfter),
                )
                .map_err(|e| pending(&e));
            }
            Ok(None) => return Ok(()),
            Err(error @ rename_intent::ReadError::Io(_)) => return Err(pending(&error)),
            Err(error @ rename_intent::ReadError::Invalid(_)) => return Err(manual(&error)),
        };
        let collections = state.collections_dir();
        let present = match fs::symlink_metadata(&collections) {
            Ok(meta) if meta.file_type().is_dir() => true,
            Ok(_) => return Err(pending(&"collections path is not a directory")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(pending(&error)),
        };
        if present {
            guarded_io(|| {
                rename_fault(RenameStep::CollectionsSync)?;
                fs_commit::sync_dir(&collections)
            })
            .map_err(|e| pending(&e))?;
        }
        let exists = |name: &str| {
            self.alias_target_exists(state, name)
                .map_err(|e| pending(&e))
        };
        match (exists(&intent.old)?, exists(&intent.new)?) {
            (false, true) => return self.finish_rename(state, &intent),
            (false, false) => {
                let old_path =
                    path_exists(&state.collection_path(&intent.old)).map_err(|e| pending(&e))?;
                let new_path =
                    path_exists(&state.collection_path(&intent.new)).map_err(|e| pending(&e))?;
                if old_path || new_path {
                    return Err(manual(&format!(
                        "neither {} nor {} exists with that exact name, but a matching path does",
                        py_repr(&intent.old),
                        py_repr(&intent.new)
                    )));
                }
            }
            // 目录改名之前退出，或之后又被其他写入者改动：不改别名与 schema。
            (true, _) => {}
        }
        rename_intent::remove(
            &state.root,
            rename_replace_fault(RenameStep::IntentRemove, RenameStep::IntentRemoveAfter),
        )
        .map_err(|e| pending(&e))
    }

    /// 受限操作（create、drop、改名、别名写入）在独占许可下调用：改名未完成时先重试收尾，仍失败则拒绝。
    fn settle_pending_rename(&self, state: &DatabaseState, blocked: &mut bool) -> Result<()> {
        if state.rename_pending.lock().is_none() {
            return Ok(());
        }
        match self.settle_rename(state, true) {
            Ok(()) => {
                *state.rename_pending.lock() = None;
                Ok(())
            }
            Err(failure) => {
                if matches!(failure, RenameFailure::Unconfirmed(_)) {
                    *blocked = true;
                }
                let reason = failure.reason();
                *state.rename_pending.lock() = Some(reason.clone());
                Err(storage(format!(
                    "a collection rename is unfinished: {reason}"
                )))
            }
        }
    }

    /// 3.x 的判定顺序：解析目标（可以是别名）→ 别名名字 → 目标存在 → 与集合冲突 → 别名已存在。
    pub fn create_alias(&self, database: &str, collection: &str, alias: &str) -> Result<()> {
        self.change_aliases(database, |state, aliases| {
            let target = aliases.get(collection).map_or(collection, String::as_str);
            validate_filesystem_name(alias, "collection")?;
            if !self.alias_target_exists(state, target)? {
                return Err(EngineError::CollectionNotFound(target.to_owned()));
            }
            // 与 3.x 相同按路径判定：只差大小写的已有集合构成冲突，没有 schema.json 的残留目录不构成冲突。
            if state
                .collection_path(alias)
                .join("schema.json")
                .try_exists()
                .map_err(storage)?
            {
                return Err(EngineError::AliasConflictsWithCollection(alias.to_owned()));
            }
            if aliases.contains_key(alias) {
                return Err(EngineError::AliasAlreadyExists(alias.to_owned()));
            }
            let mut next = aliases.clone();
            next.insert(alias.to_owned(), target.to_owned());
            Ok(Some(next))
        })
    }

    /// 3.x 先判别名存在、再判目标存在，不校验别名名字；目标可以是别名。
    pub fn alter_alias(&self, database: &str, collection: &str, alias: &str) -> Result<()> {
        self.change_aliases(database, |state, aliases| {
            let target = aliases.get(collection).map_or(collection, String::as_str);
            if !aliases.contains_key(alias) {
                return Err(EngineError::AliasNotFound(alias.to_owned()));
            }
            if !self.alias_target_exists(state, target)? {
                return Err(EngineError::CollectionNotFound(target.to_owned()));
            }
            let mut next = aliases.clone();
            next.insert(alias.to_owned(), target.to_owned());
            Ok(Some(next))
        })
    }

    /// 不校验名字；不存在时成功且不写文件（3.x 相同）。
    pub fn drop_alias(&self, database: &str, alias: &str) -> Result<()> {
        self.change_aliases(database, |_, aliases| {
            if !aliases.contains_key(alias) {
                return Ok(None);
            }
            let mut next = aliases.clone();
            next.remove(alias);
            Ok(Some(next))
        })
    }

    /// 3.x 的 ShowCollections 对筛选后的每个集合调用 `get_collection`，因而 `aliases.json` 无法解析时失败；
    /// 列表为空时不读取别名。
    pub fn check_aliases(&self, database: &str) -> Result<()> {
        let scope = self.key(database, "")?;
        let state_arc = self.database(&scope.database)?;
        let state = &*state_arc;
        let mut cache = state.aliases.lock();
        alias::load(&mut cache, &state.root).map(|_| ())
    }

    /// 返回别名指向的集合名；悬空别名照常返回。
    pub fn describe_alias(&self, database: &str, alias: &str) -> Result<String> {
        let scope = self.key(database, "")?;
        let state_arc = self.database(&scope.database)?;
        let state = &*state_arc;
        let mut cache = state.aliases.lock();
        alias::load(&mut cache, &state.root)?
            .get(alias)
            .cloned()
            .ok_or_else(|| EngineError::AliasNotFound(alias.to_owned()))
    }

    /// 全部别名，或指向 `collection`（先解析）的别名，按码点排序；同时返回解析后的集合名，
    /// `collection` 为空时为空串。集合不存在时返回空列表（3.x 相同）。
    pub fn list_aliases(&self, database: &str, collection: &str) -> Result<(String, Vec<String>)> {
        let scope = self.key(database, "")?;
        let state_arc = self.database(&scope.database)?;
        let state = &*state_arc;
        let mut cache = state.aliases.lock();
        let aliases = alias::load(&mut cache, &state.root)?;
        if collection.is_empty() {
            return Ok((String::new(), aliases.keys().cloned().collect()));
        }
        let target = aliases.get(collection).map_or(collection, String::as_str);
        let names = aliases
            .iter()
            .filter(|(_, to)| to.as_str() == target)
            .map(|(alias, _)| alias.clone())
            .collect();
        Ok((target.to_owned(), names))
    }

    /// 别名写入持数据库写入闸门的独占许可，读改写全程持别名叶子锁（0023 A「锁」）。文件替换之后
    /// 目录同步失败时缓存仍随磁盘更新，并按 0007 封锁本服务实例的写入。
    fn change_aliases(
        &self,
        database: &str,
        change: impl FnOnce(&DatabaseState, &Aliases) -> Result<Option<Aliases>>,
    ) -> Result<()> {
        let scope = self.key(database, "")?;
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        let state_arc = self.database(&scope.database)?;
        let state = &*state_arc;
        self.settle_pending_rename(state, &mut blocked)?;
        let mut cache = state.aliases.lock();
        let aliases = alias::load(&mut cache, &state.root)?;
        let Some(next) = change(state, aliases)? else {
            return Ok(());
        };
        let fault = |point| {
            #[cfg(feature = "fault-injection")]
            directory_fault(DirectoryOperation::Alias, alias_fault_point(point))?;
            #[cfg(not(feature = "fault-injection"))]
            let _point: fs_commit::ReplacePoint = point;
            Ok(())
        };
        match alias::write(&state.root, &next, fault) {
            Ok(()) => {
                *aliases = next;
                Ok(())
            }
            Err(fs_commit::ReplaceError::Unchanged(error)) => Err(storage(error)),
            Err(fs_commit::ReplaceError::Unconfirmed(error)) => {
                *aliases = next;
                *blocked = true;
                Err(storage(format!(
                    "aliases were changed, but aliases.json durability is unconfirmed: {error}"
                )))
            }
        }
    }

    /// 全部数据库的名字（含 `default`），按码点排序；注册表即存在判定的来源（0023 B）。
    pub fn list_databases(&self) -> Vec<String> {
        self.databases.read().keys().cloned().collect()
    }

    /// 数据库的 `timezone` 属性。只给需要时区的操作按需调用：取注册表叶子拿到状态后立即释放，
    /// 再取该库的属性叶子；调用者不得持有集合锁。属性文件不可读或取值校验不过（含空串、未知名字）时与 3.x 加载
    /// 属性一致地报错，且不缓存失败，文件修正后下次调用重新读取（0025）。
    pub fn database_timezone(&self, database: &str) -> Result<Option<String>> {
        let scope = self.key(database, "")?;
        self.database_timezone_of(&scope.database)
    }

    /// 3.x 加载数据库属性时就校验 `timezone`，校验不过的加载不缓存：这里同样清掉刚加载的缓存，
    /// 文件被修正后下一次调用会重新读取。
    fn load_validated<'a>(
        cache: &'a mut Option<database_properties::Properties>,
        root: &Path,
    ) -> Result<&'a mut database_properties::Properties> {
        let checked =
            database_properties::load(cache, root).and_then(|properties| {
                match properties.iter().find(|(key, _)| key == "timezone") {
                    Some((_, value)) => crate::timezone::validate_property(value),
                    None => Ok(()),
                }
            });
        if let Err(error) = checked {
            *cache = None;
            return Err(error);
        }
        database_properties::load(cache, root)
    }

    fn database_timezone_of(&self, database: &str) -> Result<Option<String>> {
        let state = self.database(database)?;
        let mut cache = state.properties.lock();
        let properties = Self::load_validated(&mut cache, &state.root)?;
        Ok(properties
            .iter()
            .find(|(key, _)| key == "timezone")
            .map(|(_, value)| value.clone()))
    }

    /// 3.x `describe_database`：返回归一化后的名字与属性（进程内按插入顺序）。读取失败不缓存。
    pub fn describe_database(&self, database: &str) -> Result<(String, Properties)> {
        let scope = self.key(database, "")?;
        let state = self.database(&scope.database)?;
        let mut cache = state.properties.lock();
        let properties = Self::load_validated(&mut cache, &state.root)?;
        Ok((scope.database, properties.clone()))
    }

    /// 3.x `alter_database_properties`：先判数据库存在，再校验合并后的 `timezone`（坏值零写入），先删 `delete_keys`
    /// 再设 `properties`，没有变化时不写。持独占许可（文件替换之后目录同步失败时只能在独占许可下封锁写入），
    /// 读改写全程持属性叶子锁；写入失败不改变缓存，同步未确认时缓存随磁盘更新（同别名写入）。
    pub fn alter_database(
        &self,
        database: &str,
        properties: &[(String, String)],
        delete_keys: &[String],
    ) -> Result<()> {
        let scope = self.key(database, "")?;
        let _intent = NamespaceIntent::new(&self.namespace_waiters);
        let mut blocked = self.write_gate.write();
        if *blocked {
            return Err(storage(
                "database writes are blocked after an unconfirmed directory change",
            ));
        }
        let state = self.database(&scope.database)?;
        let mut cache = state.properties.lock();
        // 先校验已保存的 timezone（取值未知的文件让 Alter 永远报 6，连删除或改成合法值的请求也一样），
        // 再校验合并后的结果，没有变化的请求也会经过这两步。
        let current = Self::load_validated(&mut cache, &state.root)?;
        let next = database_properties::merge(current, properties, delete_keys);
        if let Some((_, value)) = next
            .as_ref()
            .unwrap_or(current)
            .iter()
            .find(|(key, _)| key == "timezone")
        {
            crate::timezone::validate_property(value)?;
        }
        let Some(next) = next else {
            return Ok(());
        };
        let fault = |point| {
            #[cfg(feature = "fault-injection")]
            directory_fault(
                DirectoryOperation::DatabaseProperties,
                match point {
                    fs_commit::ReplacePoint::BeforeRename => DirectoryPoint::BeforeRename,
                    fs_commit::ReplacePoint::AfterRename => DirectoryPoint::AfterRename,
                },
            )?;
            #[cfg(not(feature = "fault-injection"))]
            let _point: fs_commit::ReplacePoint = point;
            Ok(())
        };
        match database_properties::write(&state.root, &next, fault) {
            Ok(()) => {
                *current = next;
                Ok(())
            }
            Err(fs_commit::ReplaceError::Unchanged(error)) => Err(storage(error)),
            Err(fs_commit::ReplaceError::Unconfirmed(error)) => {
                *current = next;
                *blocked = true;
                Err(storage(format!(
                    "database properties were changed, but database_properties.json durability is unconfirmed: {error}"
                )))
            }
        }
    }

    /// 别名目标与 HasCollection 按精确名字且带 `schema.json` 判定（0023 名字与文件系统）；非法名字视为不存在。
    fn alias_target_exists(&self, state: &DatabaseState, name: &str) -> Result<bool> {
        if validate_filesystem_name(name, "collection").is_err() {
            return Ok(false);
        }
        let path = state.collection_path(name);
        let shaped = match fs::symlink_metadata(&path) {
            Ok(meta) => meta.file_type().is_dir() && path.join("schema.json").is_file(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(storage(error)),
        };
        Ok(shaped && self.exact_name_in(state, name)?)
    }
}

/// 3.x `_database_has_collections`：`collections/` 下带 `schema.json` 的目录（`isdir` 与 `exists` 都跟随符号链接）
/// 即非空。`collections/` 不存在为无；列目录与 metadata 的 NotFound 以外的错误向上报（3.x 的 `exists` 吞错）。
fn database_has_collections(state: &DatabaseState) -> Result<bool> {
    let entries = match fs::read_dir(state.collections_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(storage(error)),
    };
    for entry in entries {
        let path = entry.map_err(storage)?.path();
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(storage(error)),
        }
        match fs::metadata(path.join("schema.json")) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(storage(error)),
        }
    }
    Ok(false)
}

/// create / drop 沿用 0007 的悬空别名剔除：目标路径不存在即悬空，按路径而非精确名字判定，
/// 大小写不敏感文件系统上指向只差大小写名字的 3.x 别名不受影响。别名 RPC 不剔除。
fn retain_live_aliases(database: &DatabaseState, aliases: &mut Aliases) -> std::io::Result<()> {
    let mut dangling = Vec::new();
    for (alias, target) in aliases.iter() {
        if validate_filesystem_name(target, "collection").is_err() {
            dangling.push(alias.clone());
            continue;
        }
        match fs::metadata(database.collection_path(target)) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                dangling.push(alias.clone());
            }
            Err(error) => return Err(error),
        }
    }
    for alias in dangling {
        aliases.remove(&alias);
    }
    Ok(())
}

/// drop 提交后删除指向 `name` 的别名；上一次 drop 可能已改名却未能写别名，任何一次写入都同时剔除悬空目标。
fn remove_aliases_for(database: &DatabaseState, name: &str) -> Result<()> {
    let mut cache = database.aliases.lock();
    let aliases = alias::load(&mut cache, &database.root)?;
    if !aliases.values().any(|target| target == name) {
        return Ok(());
    }
    let mut next = aliases.clone();
    next.retain(|_, target| target != name);
    retain_live_aliases(database, &mut next).map_err(storage)?;
    save_lifecycle_aliases(database, aliases, next, false)
}

/// create / drop 的别名写入失败只报错、不封锁（0007）：剔除的都是悬空别名，替换未落盘时至多重新出现。
/// 文件已替换时缓存随之更新，与磁盘一致。
fn save_lifecycle_aliases(
    database: &DatabaseState,
    cache: &mut Aliases,
    next: Aliases,
    creating: bool,
) -> Result<()> {
    database.aliases.assert_held();
    let fault = |point| {
        #[cfg(feature = "fault-injection")]
        directory_fault(
            if creating {
                DirectoryOperation::Create
            } else {
                DirectoryOperation::Drop
            },
            alias_fault_point(point),
        )?;
        #[cfg(not(feature = "fault-injection"))]
        let _point: fs_commit::ReplacePoint = point;
        Ok(())
    };
    #[cfg(not(feature = "fault-injection"))]
    let _creating = creating;
    match alias::write(&database.root, &next, fault) {
        Ok(()) => {
            *cache = next;
            Ok(())
        }
        Err(fs_commit::ReplaceError::Unchanged(error)) => Err(storage(error)),
        Err(fs_commit::ReplaceError::Unconfirmed(error)) => {
            *cache = next;
            Err(storage(error))
        }
    }
}

#[cfg(feature = "fault-injection")]
fn alias_fault_point(point: fs_commit::ReplacePoint) -> DirectoryPoint {
    match point {
        fs_commit::ReplacePoint::BeforeRename => DirectoryPoint::Aliases,
        fs_commit::ReplacePoint::AfterRename => DirectoryPoint::AliasesAfterRename,
    }
}

/// 路径（任意类型，含悬空符号链接）是否存在；NotFound 以外的错误上报。
fn path_exists(path: &std::path::Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(storage(error)),
    }
}

/// flush 一代的锁内发布；提交之后的故障交给调用方决定如何上报。
fn publish_flushed(
    collection: &mut Collection,
    work: &Arc<runtime::FrozenGeneration>,
    outcome: runtime::FlushOutcome,
) -> Result<Option<runtime::PostCommitError>> {
    let retry_manifest = matches!(
        &outcome.post_commit_error,
        Some(runtime::PostCommitError::Durability(_))
    );
    state_change(collection, |collection| {
        if let Some(partitioned) = outcome.partitioned {
            collection.publish_partitioned_generation(
                work,
                outcome.manifest,
                partitioned,
                retry_manifest,
            )?;
        } else {
            collection.publish_generation(
                work,
                outcome.manifest,
                &outcome.mapping,
                outcome.pieces,
                retry_manifest,
            )?;
        }
        #[cfg(feature = "fault-injection")]
        state_panic(StatePanicPoint::Publish);
        Ok(())
    })?;
    let persistent = collection
        .persistent_mut()
        .ok_or_else(|| storage("persistent state missing"))?;
    if let Some(runtime::PostCommitError::Durability(reason)) = &outcome.post_commit_error {
        persistent.record_failure(reason.clone());
    }
    Ok(outcome.post_commit_error)
}

fn post_commit_error(error: runtime::PostCommitError) -> EngineError {
    storage(match error {
        runtime::PostCommitError::Durability(reason) => {
            format!("manifest was replaced, but directory durability is unconfirmed: {reason}")
        }
        runtime::PostCommitError::WalCleanup(reason) => {
            format!("manifest committed, but WAL cleanup failed: {reason}")
        }
    })
}

fn truncate_cleanup_pending(handle: &CollectionHandle) -> bool {
    handle
        .read()
        .persistent()
        .is_some_and(|p| p.truncate_cleanup.is_some())
}

fn checked_read_handle(handle: CollectionHandle) -> Result<CollectionHandle> {
    let poisoned = handle.read().persistent().is_some_and(|p| p.poisoned());
    if poisoned {
        Err(storage(
            "collection state is unusable after a storage failure",
        ))
    } else {
        Ok(handle)
    }
}

fn storage(error: impl std::fmt::Display) -> EngineError {
    EngineError::Storage(error.to_string())
}

// parking_lot 不会中毒；必须在状态锁放开之前封锁可能已被部分更新的 collection。
fn state_change<T>(
    collection: &mut Collection,
    apply: impl FnOnce(&mut Collection) -> Result<T>,
) -> Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| apply(collection))) {
        Ok(result) => result,
        Err(payload) => {
            if let Some(persistent) = collection.persistent_mut() {
                persistent.poison();
            }
            let reason = crate::error::panic_description(payload.as_ref());
            Err(storage(format!("collection state panicked: {reason}")))
        }
    }
}

fn unopened_load_state(dir: &std::path::Path) -> LoadState {
    use crate::storage::manifest::Manifest;

    let schema = dir.join("schema.json");
    if !fs::symlink_metadata(&schema).is_ok_and(|meta| meta.file_type().is_file()) {
        return LoadState::Released;
    }
    let schema_file = match SchemaFile::read(&schema) {
        Ok(file) => file,
        Err(_) => return LoadState::Released,
    };
    if schema_file.to_core().is_err() {
        return LoadState::Released;
    }
    let manifest_path = dir.join("manifest.json");
    match fs::symlink_metadata(&manifest_path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return LoadState::Released,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return if fs::symlink_metadata(dir.join("manifest.json.prev")).is_ok() {
                LoadState::Released
            } else {
                LoadState::Loaded
            };
        }
        Err(_) => return LoadState::Released,
    }
    let manifest = match Manifest::read(&manifest_path) {
        Ok(manifest) => manifest,
        Err(_) => return LoadState::Released,
    };
    if manifest.index_specs.is_empty() {
        LoadState::Loaded
    } else {
        LoadState::Released
    }
}

fn recovery_error(error: recovery::RecoveryError) -> EngineError {
    use crate::storage::manifest::ManifestError;
    use crate::storage::schema_file::SchemaFileError;

    match &error {
        recovery::RecoveryError::Schema(SchemaFileError::Unsupported(reason)) => {
            EngineError::unsupported("collection content", reason)
        }
        recovery::RecoveryError::Schema(SchemaFileError::Invalid(reason))
            if reason.starts_with("unknown field")
                || reason.starts_with("unknown dtype")
                || reason.starts_with("unknown function_type")
                || reason.starts_with("unsupported schema_format_version") =>
        {
            EngineError::unsupported("collection content", reason)
        }
        recovery::RecoveryError::Manifest(ManifestError::Invalid(reason))
            if reason.starts_with("unknown field")
                || reason.starts_with("unsupported manifest_format_version") =>
        {
            EngineError::unsupported("collection content", reason)
        }
        recovery::RecoveryError::Unsupported(reason) if reason == "non-default partitions" => {
            EngineError::unsupported("collection content", reason)
        }
        _ => storage(error),
    }
}

fn cacheable_recovery_error(error: &recovery::RecoveryError) -> bool {
    use std::error::Error;
    // 扫描失败、WAL 真 I/O 故障与内存不足可随环境恢复；引用文件缺失属于确定的目录损坏，WAL 中的 null 同样不会自愈。
    match error {
        recovery::RecoveryError::Cleanup { .. } => return false,
        recovery::RecoveryError::Wal(crate::storage::wal::WalError::NullInRequiredColumn {
            ..
        }) => return true,
        recovery::RecoveryError::Wal(_) => return false,
        _ => {}
    }
    let mut cause: &(dyn Error + 'static) = error;
    loop {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return io.kind() == std::io::ErrorKind::NotFound;
        }
        if cause.is::<std::collections::TryReserveError>() {
            return false;
        }
        match cause.source() {
            Some(source) => cause = source,
            None => return true,
        }
    }
}

fn cleanup_failed_staging(path: &std::path::Path) {
    if let Err(error) = fs::remove_dir_all(path) {
        eprintln!("cannot clean failed create staging {path:?}: {error}");
    }
}

/// 3.x 的 `_validate_filesystem_name`：以 ValueError 抛出，因此是 InvalidArgument。
/// 名字按原样区分大小写（0004「决策」）。
pub(crate) fn validate_filesystem_name(name: &str, kind: &str) -> Result<()> {
    if name.is_empty() {
        return Err(EngineError::invalid(format!(
            "{kind} name must not be empty"
        )));
    }
    if name.contains(['/', '\\', '\0']) || name == "." || name == ".." {
        return Err(EngineError::invalid(format!(
            "invalid {kind} name: {}",
            py_repr(name)
        )));
    }
    if name.len() > 255 {
        return Err(EngineError::invalid(format!(
            "{kind} name too long ({} bytes, max 255)",
            name.len()
        )));
    }
    Ok(())
}

// 清理失败不改变原业务错误的类别，尤其不能把并发 load 的 code 6 改为存储 code 1。
fn index_cleanup_error(original: EngineError, cleanup: String) -> EngineError {
    match original {
        EngineError::SchemaValidation(reason) => {
            EngineError::SchemaValidation(format!("{reason}; {cleanup}"))
        }
        EngineError::InvalidArgument(reason) => {
            EngineError::InvalidArgument(format!("{reason}; {cleanup}"))
        }
        EngineError::IndexNotFound(reason) => {
            EngineError::IndexNotFound(format!("{reason}; {cleanup}"))
        }
        EngineError::Storage(reason) => EngineError::Storage(format!("{reason}; {cleanup}")),
        other => {
            eprintln!("index cleanup failed after {other}: {cleanup}");
            other
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::InputValues;
    use crate::schema::{DataType, FieldSchema};

    #[test]
    fn named_partition_writes_flush_and_reopen_preserve_both_reinsert_delete_branches() {
        for committed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            db.create_collection("", "c", basic_schema()).unwrap();
            for name in ["p1", "p2"] {
                db.create_partition("", "c", name).unwrap();
            }
            let batch = |value| InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![value, 0.],
                        },
                    ),
                ],
            };
            let insert = |part: &str, value| {
                db.insert_partition_with_pk_type("", "c", batch(value), part)
                    .unwrap()
            };
            insert("p1", 1.);
            insert("p2", 2.);
            let handle = db.collection("", "c").unwrap();
            let count = |part: &str| {
                let c = handle.read();
                let ids = c.resolve_partitions(&[part.into()]).unwrap();
                c.read_partition_snapshot(ids.as_deref())
                    .unwrap()
                    .count_filtered("")
                    .unwrap()
            };
            assert_eq!(count("p1"), 0);
            db.flush_collection("", "c").unwrap();
            insert("p1", 3.);
            db.flush_collection("", "c").unwrap();
            assert_eq!(count("p1"), 1);
            assert_eq!(count("p2"), 1);
            assert_eq!(handle.read().count(), 1);
            db.delete("", "c", &[Pk::Int64(1)]).unwrap();
            if committed {
                db.flush_collection("", "c").unwrap();
            }
            insert("p2", 4.);
            assert_eq!(count("p1"), usize::from(!committed));
            db.close();
            drop(handle);
            drop(db);
            let reopened = test_db(root.path());
            let handle = reopened.collection("", "c").unwrap();
            let c = handle.read();
            let ids = c.resolve_partitions(&["p1".into()]).unwrap();
            assert_eq!(
                c.read_partition_snapshot(ids.as_deref())
                    .unwrap()
                    .count_filtered("")
                    .unwrap(),
                usize::from(!committed)
            );
            assert_eq!(
                c.get(&[Pk::Int64(1)], &["v".into()]).unwrap().rows.fields[0].1,
                crate::ColumnData::FloatVector {
                    dim: 2,
                    values: vec![4., 0.].into()
                }
            );
            drop(c);
            reopened.close();
        }
    }

    #[test]
    fn partition_namespace_waits_for_an_existing_shared_write_permit() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        for drop_partition in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            db.create_collection("", "c", basic_schema()).unwrap();
            db.create_partition("", "c", "p").unwrap();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let writer_db = Arc::clone(&db);
            let writer = std::thread::spawn(move || {
                let _task = writer_db.enter().unwrap();
                writer_db
                    .mutate("", "c", |_| {
                        entered_tx.send(()).unwrap();
                        resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                        Ok(())
                    })
                    .unwrap();
            });
            entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let worker_db = Arc::clone(&db);
            let (done_tx, done_rx) = mpsc::channel();
            let namespace = std::thread::spawn(move || {
                let _task = worker_db.enter().unwrap();
                let result = if drop_partition {
                    worker_db.drop_partition("", "c", "p")
                } else {
                    worker_db.create_partition("", "c", "q")
                };
                done_tx.send(result).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while db.namespace_waiters.load(Ordering::Acquire) == 0 {
                assert!(
                    Instant::now() < deadline,
                    "namespace operation did not enter"
                );
                std::thread::yield_now();
            }
            // 已观测到命名空间请求，旧写者仍持共享许可，不能在其退出前完成变更。
            assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
            resume_tx.send(()).unwrap();
            writer.join().unwrap();
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            namespace.join().unwrap();
            db.close();
        }
    }

    #[test]
    fn first_partition_activation_keeps_preexisting_frozen_default_generations_correct() {
        let put = |db: &Db, part: &str, id, value| {
            db.insert_partition_with_pk_type(
                "",
                "c",
                InsertBatch {
                    num_rows: 1,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![id])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![value, 0.],
                            },
                        ),
                    ],
                },
                part,
            )
            .unwrap();
        };
        let count = |db: &Db, part: &str| {
            db.collection("", "c")
                .unwrap()
                .read()
                .count_partition(part)
                .unwrap()
        };
        for frozen_delete in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            db.create_collection("", "c", basic_schema()).unwrap();
            put(&db, "_default", 1, 1.);
            let handle = db.collection("", "c").unwrap();
            handle
                .write()
                .persistent_mut()
                .unwrap()
                .freeze_active(false)
                .unwrap();
            if frozen_delete {
                db.delete("", "c", &[Pk::Int64(1)]).unwrap();
                handle
                    .write()
                    .persistent_mut()
                    .unwrap()
                    .freeze_active(false)
                    .unwrap();
            }
            let old = handle.read().read_snapshot();
            db.create_partition("", "c", "p").unwrap();
            put(&db, "p", 1, 2.);
            db.flush_collection("", "c").unwrap();
            assert_eq!(count(&db, "_default"), usize::from(!frozen_delete));
            assert_eq!(count(&db, "p"), 1);
            assert_eq!(old.count_filtered("").unwrap(), usize::from(!frozen_delete));
            db.close();
            std::mem::drop(handle);
            std::mem::drop(db);
            let db = test_db(root.path());
            assert_eq!(count(&db, "_default"), usize::from(!frozen_delete));
            assert_eq!(count(&db, "p"), 1);
            db.close();
        }
    }

    #[test]
    fn partition_drop_unknown_has_no_flush_and_default_flushes_before_rejection() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1., 0.],
                        },
                    ),
                ],
            },
        )
        .unwrap();
        let collection = root.path().join("collections/c");
        let wal_bytes = || {
            fs::read_dir(collection.join("wal"))
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    (
                        path.file_name().unwrap().to_os_string(),
                        fs::read(path).unwrap(),
                    )
                })
                .collect::<BTreeMap<_, _>>()
        };
        let manifest_bytes = || match fs::read(collection.join("manifest.json")) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("cannot inspect manifest: {error}"),
        };
        let before = manifest_bytes();
        let wal_before = wal_bytes();
        assert!(matches!(
            db.drop_partition("", "c", "missing"),
            Err(EngineError::PartitionNotFound(_))
        ));
        assert_eq!(manifest_bytes(), before);
        assert_eq!(wal_bytes(), wal_before);
        assert!(
            matches!(db.drop_partition("","c","_default"),Err(EngineError::SchemaValidation(reason)) if reason=="cannot remove default partition '_default'")
        );
        let manifest =
            crate::storage::manifest::Manifest::read(&collection.join("manifest.json")).unwrap();
        assert_eq!(manifest.current_seq, 1);
        assert_eq!(manifest.partitions["_default"].data_files.len(), 1);
        assert!(wal_bytes().is_empty());
        db.close();
        drop(db);
        let db = test_db(root.path());
        assert_eq!(db.collection("", "c").unwrap().read().count(), 1);
        db.close();
    }

    #[test]
    fn partition_creation_registers_only_safe_prepared_directories_and_rejects_unowned_files() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        db.create_partition("", "c", "p1").unwrap();
        assert!(db.has_partition("", "c", "p1").unwrap());
        assert_eq!(db.list_partitions("", "c").unwrap().0, ["_default", "p1"]);
        assert!(matches!(
            db.create_partition("", "c", "p1"),
            Err(EngineError::PartitionAlreadyExists(_))
        ));
        for name in ["", ".", "..", "_all", "../escape", "a/b", "a\\b", "a\0b"] {
            assert!(matches!(
                db.create_partition("", "c", name),
                Err(EngineError::SchemaValidation(_))
            ));
            assert!(!db.has_partition("", "c", name).unwrap());
        }
        let occupied = root.path().join("collections/c/partitions/occupied");
        fs::create_dir_all(&occupied).unwrap();
        fs::write(occupied.join("canary"), b"owned").unwrap();
        assert!(db.create_partition("", "c", "occupied").is_err());
        assert!(!db.has_partition("", "c", "occupied").unwrap());
        assert_eq!(fs::read(occupied.join("canary")).unwrap(), b"owned");
        db.close();
    }

    #[test]
    fn partition_visibility_activation_keeps_real_columns_writes_flush_and_reopen_consistent() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        let batch = |id, value| InsertBatch {
            num_rows: 1,
            columns: vec![
                ("id".into(), InputValues::Int(vec![id])),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: vec![value, 0.],
                    },
                ),
            ],
        };
        db.insert("", "c", batch(1, 1.)).unwrap();
        db.flush_collection("", "c").unwrap();
        db.delete("", "c", &[Pk::Int64(1)]).unwrap();
        db.insert("", "c", batch(1, 3.)).unwrap();
        let handle = db.collection("", "c").unwrap();
        handle.write().enable_partition_visibility().unwrap();
        let old = handle.read().read_partition_snapshot(Some(&[0])).unwrap();
        assert_eq!(
            old.query("", &["v".into()], None, 0).unwrap().rows.fields[0].1,
            crate::ColumnData::FloatVector {
                dim: 2,
                values: vec![3., 0.].into()
            }
        );
        assert_eq!(
            handle
                .read()
                .read_partition_snapshot(Some(&[1]))
                .unwrap()
                .count_filtered("")
                .unwrap(),
            0
        );
        db.insert("", "c", batch(2, 2.)).unwrap();
        assert_eq!(old.count_filtered("").unwrap(), 1);
        db.flush_collection("", "c").unwrap();
        assert_eq!(
            handle
                .read()
                .read_partition_snapshot(None)
                .unwrap()
                .count_filtered("")
                .unwrap(),
            2
        );
        db.delete("", "c", &[Pk::Int64(1)]).unwrap();
        db.flush_collection("", "c").unwrap();
        db.insert("", "c", batch(1, 5.)).unwrap();
        db.flush_collection("", "c").unwrap();
        assert_eq!(handle.read().count(), 2);
        db.close();
        drop(handle);
        drop(db);
        let reopened = test_db(root.path());
        let handle = reopened.collection("", "c").unwrap();
        assert_eq!(handle.read().count(), 2);
        assert_eq!(
            handle
                .read()
                .get(&[Pk::Int64(1)], &["v".into()])
                .unwrap()
                .rows
                .fields[0]
                .1,
            crate::ColumnData::FloatVector {
                dim: 2,
                values: vec![5., 0.].into()
            }
        );
        reopened.close();
    }

    #[test]
    fn failed_or_panicking_partition_index_transfer_blocks_service_and_preserves_wal() {
        for panic in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            db.create_collection("", "c", basic_schema()).unwrap();
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: 1,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![1])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1., 0.],
                            },
                        ),
                    ],
                },
            )
            .unwrap();
            let handle = db.collection("", "c").unwrap();
            let mut collection = handle.write();
            let persistent = collection.persistent_mut().unwrap();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                persistent.rebuild_partition_visibility(|_, _| {
                    if panic {
                        panic!("controlled partition index transfer panic");
                    }
                    Err("controlled partition index transfer error".into())
                })
            }));
            if panic {
                assert!(outcome.is_err());
            } else {
                assert!(outcome.unwrap().is_err());
            }
            assert!(persistent.poisoned());
            drop(collection);
            assert!(db.collection("", "c").is_err());
            db.close();
            drop(handle);
            drop(db);
            let reopened = test_db(root.path());
            assert_eq!(reopened.collection("", "c").unwrap().read().count(), 1);
            reopened.close();
        }
    }

    #[test]
    fn compaction_cleanup_does_not_delete_a_path_now_referenced_by_flush() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0, 0.0],
                        },
                    ),
                ],
            },
        )
        .unwrap();
        db.flush_collection("", "c").unwrap();
        let handle = db.collection("", "c").unwrap();
        let lock = handle.read().persistent().unwrap().flush_lock();
        let held = lock.lock();
        let path = {
            let mut collection = handle.write();
            let persistent = collection.persistent_mut().unwrap();
            let relative = persistent.manifest.partitions["_default"].data_files[0].clone();
            persistent
                .compaction_cleanup
                .push(PathBuf::from("_default").join(&relative));
            persistent.dir.join("partitions/_default").join(relative)
        };
        let before = fs::read(&path).unwrap();
        db.cleanup_compaction_files(&handle).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(handle.read().count(), 1);
        assert!(
            handle
                .read()
                .persistent()
                .unwrap()
                .compaction_cleanup
                .is_empty()
        );
        drop(held);
        db.close();
    }

    #[test]
    fn aliases_leaf_lock_covers_real_read_modify_replace_transactions() {
        use std::sync::mpsc;
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(test_db(root.path()));
        for name in ["a", "b", "live"] {
            db.create_collection("", name, basic_schema()).unwrap();
        }
        for (target, alias) in [("a", "aa"), ("b", "bb"), ("live", "keep")] {
            db.create_alias("", target, alias).unwrap();
        }
        let path = root.path().join("aliases.json");
        let bytes = std::fs::read(&path).unwrap();
        let state = db.database(DEFAULT_DATABASE).unwrap();
        let held = state.aliases.lock();
        let (tx, rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let mut workers = vec![];
        for name in ["a", "b"] {
            let db = Arc::clone(&db);
            let tx = tx.clone();
            let done = done_tx.clone();
            workers.push(std::thread::spawn(move || {
                tx.send(()).unwrap();
                remove_aliases_for(&db.database(DEFAULT_DATABASE).unwrap(), name).unwrap();
                done.send(()).unwrap();
            }));
        }
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        assert!(matches!(
            done_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        drop(held);
        for worker in workers {
            worker.join().unwrap();
        }
        let aliases: serde_json::Value =
            crate::json_text::value(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(aliases, serde_json::json!({"keep":"live"}));
        db.close();
    }

    #[test]
    fn maintenance_rounds_release_free_memory() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let before = crate::allocator::RELEASES.load(Ordering::Relaxed);
        db.create_collection("", "c", basic_schema()).unwrap();
        // 关闭排空时不交还，所以在关闭之前等建表排入的那一轮结束。
        let deadline = Instant::now() + Duration::from_secs(10);
        while crate::allocator::RELEASES.load(Ordering::Relaxed) == before {
            assert!(
                std::time::Instant::now() < deadline,
                "maintenance round did not release"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        db.close();
    }

    fn basic_schema() -> CollectionSchema {
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut vector = FieldSchema::new("v", DataType::FloatVector);
        vector.dim = Some(2);
        CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, vector],
            enable_dynamic_field: false,
            properties: Vec::new(),
        }
    }

    fn key(name: &str) -> CollectionKey {
        CollectionKey {
            database: DEFAULT_DATABASE.to_owned(),
            name: name.to_owned(),
        }
    }

    fn test_db(path: &std::path::Path) -> Arc<Db> {
        Db::new(
            DataDir::open(path).unwrap(),
            Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
        )
        .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn all_close_paths_unlock_while_a_duplicated_descriptor_remains_open() {
        #[cfg(not(feature = "fault-injection"))]
        let modes = ["close", "nowait", "drop"];
        #[cfg(feature = "fault-injection")]
        let modes = ["close", "nowait", "drop", "spawn-failure"];
        for mode in modes {
            let root = tempfile::tempdir().unwrap();
            let dir = DataDir::open(root.path()).unwrap();
            // dup 与 fork 共享打开文件描述，保留这个引用能识别仅 close fd 的旧实现。
            let inherited = dir.duplicate_lock_for_test().unwrap();
            let db = Db::new(dir, Compute::new(std::num::NonZeroUsize::MIN).unwrap()).unwrap();
            assert!(matches!(
                DataDir::open(root.path()),
                Err(crate::data_dir::DataDirError::Locked { .. })
            ));
            match mode {
                "close" => db.close(),
                "nowait" => {
                    db.close_nowait();
                    db.close();
                }
                "drop" => drop(db),
                #[cfg(feature = "fault-injection")]
                "spawn-failure" => {
                    inject_close_worker_spawn_failure_once();
                    db.close_nowait();
                    db.close();
                }
                _ => unreachable!(),
            }
            let reopened = DataDir::open(root.path()).unwrap_or_else(|e| panic!("{mode}: {e}"));
            assert!(inherited.metadata().is_ok());
            drop(reopened);
            drop(inherited);
        }
    }

    #[cfg(unix)]
    #[test]
    fn unlock_failure_is_reported_by_synchronous_and_asynchronous_close() {
        #[cfg(not(feature = "fault-injection"))]
        let modes = ["close", "nowait"];
        #[cfg(feature = "fault-injection")]
        let modes = ["close", "nowait", "spawn-failure"];
        for mode in modes {
            // 解锁失败后只能靠关闭全部描述符释放锁，与库内派生子进程互斥。
            let _spawn = crate::data_dir::SUBPROCESS_SPAWN.read();
            let root = tempfile::tempdir().unwrap();
            crate::data_dir::inject_unlock_failure_for_next_open();
            let dir = DataDir::open(root.path()).unwrap();
            let inherited = dir.duplicate_lock_for_test().unwrap();
            let db = Db::new(dir, Compute::new(std::num::NonZeroUsize::MIN).unwrap()).unwrap();
            match mode {
                "close" => db.close(),
                "nowait" => db.close_nowait(),
                #[cfg(feature = "fault-injection")]
                "spawn-failure" => {
                    inject_close_worker_spawn_failure_once();
                    db.close_nowait();
                }
                _ => unreachable!(),
            }
            db.close();
            assert!(db.shutdown_failed(), "{mode}");
            assert!(matches!(db.enter(), Err(EngineError::Closed)));
            assert!(matches!(
                DataDir::open(root.path()),
                Err(crate::data_dir::DataDirError::Locked { .. })
            ));
            drop(inherited);
            DataDir::open(root.path()).unwrap();
        }
    }

    #[test]
    fn filter_delete_uses_one_handle_and_deletes_the_snapshot_keys_after_concurrent_overwrite() {
        use std::sync::mpsc;
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(test_db(root.path()));
        db.create_collection("", "c", basic_schema()).unwrap();
        db.create_index(
            "",
            "c",
            "v",
            IndexRequest {
                index_type: "FLAT".into(),
                metric_type: Some("L2".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let batch = |ids: Vec<i64>| InsertBatch {
            num_rows: ids.len(),
            columns: vec![
                ("id".into(), InputValues::Int(ids.clone())),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: [1.0, 0.0].repeat(ids.len()),
                    },
                ),
            ],
        };
        db.insert("", "c", batch(vec![1])).unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let reader = Arc::clone(&db);
        let worker = std::thread::spawn(move || {
            AFTER_DELETE_QUERY.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    ready_tx.send(()).unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                }))
            });
            reader.delete_expr("", "c", "id>=0", "").unwrap()
        });
        ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        db.upsert_with_pk_type("", "c", batch(vec![1, 2])).unwrap();
        db.collection("", "c").unwrap().write().release();
        resume_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap().0, [Pk::Int64(1)]);
        let handle = db.collection("", "c").unwrap();
        assert_eq!(handle.read().load_state(), LoadState::Released);
        handle.write().load().unwrap();
        assert_eq!(
            handle
                .read()
                .get(&[Pk::Int64(1), Pk::Int64(2)], &[])
                .unwrap()
                .rows
                .pks,
            [Pk::Int64(2)]
        );
        db.close();
    }

    fn seed_lazy_collections(path: &std::path::Path) {
        let db = test_db(path);
        for name in ["c", "other"] {
            db.create_collection("", name, basic_schema()).unwrap();
            db.insert(
                "",
                name,
                InsertBatch {
                    num_rows: 1,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![1])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1.0, 0.0],
                            },
                        ),
                    ],
                },
            )
            .unwrap();
        }
        db.close();
    }

    #[test]
    fn empty_and_default_database_names_share_one_collection_identity() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("default", "c", basic_schema())
            .unwrap();
        let by_empty = db.collection("", "c").unwrap();
        let by_default = db.collection("default", "c").unwrap();
        assert!(Arc::ptr_eq(&by_empty, &by_default));
        assert_eq!(
            db.collections.read().keys().cloned().collect::<Vec<_>>(),
            [key("c")]
        );
        assert!(Arc::ptr_eq(
            db.name_lease(&db.key("", "c").unwrap()).mutex(),
            db.name_lease(&db.key("default", "c").unwrap()).mutex()
        ));
        drop((by_empty, by_default));
        db.drop_collection("", "c").unwrap();
        assert!(db.collections.read().is_empty());
        assert!(matches!(
            db.collection("default", "c"),
            Err(EngineError::CollectionNotFound(_))
        ));
        db.close();
    }

    #[test]
    fn name_lock_identity_survives_waiters_and_reclaims_unused_names() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let first = db.name_lease(&key("c"));
        let second = db.name_lease(&key("c"));
        assert!(Arc::ptr_eq(first.mutex(), second.mutex()));
        drop(first);
        let third = db.name_lease(&key("c"));
        assert!(Arc::ptr_eq(second.mutex(), third.mutex()));
        let other = db.name_lease(&key("other"));
        assert!(!Arc::ptr_eq(other.mutex(), third.mutex()));
        drop((second, third, other));
        assert!(db.name_locks.lock().is_empty());
        for n in 0..100 {
            assert!(matches!(
                db.collection("", &format!("missing-{n}")),
                Err(EngineError::CollectionNotFound(_))
            ));
        }
        assert!(db.name_locks.lock().is_empty());
        assert!(db.open_failures.read().is_empty());
        db.close();
    }

    #[test]
    fn name_lock_pairs_take_names_in_byte_order_from_either_side() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let (b, a) = (db.name_lease(&key("b")), db.name_lease(&key("a")));
        for (x, y) in [(&a, &b), (&b, &a)] {
            let guards = NameLease::lock_pair(x, y);
            assert!(a.mutex().try_lock().is_none() && b.mutex().try_lock().is_none());
            drop(guards);
        }
        #[cfg(debug_assertions)]
        {
            let c = db.name_lease(&key("c"));
            let guards = NameLease::lock_pair(&a, &b);
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(c.mutex().lock())))
                    .is_err()
            );
            drop(guards);
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    drop(NameLease::lock_pair(&a, &a))
                }))
                .is_err()
            );
        }
        drop((a, b));
        assert!(db.name_locks.lock().is_empty());
        db.close();
    }

    #[test]
    fn concurrent_name_lease_release_reclaims_the_last_weak_entry() {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(test_db(root.path()));
        let (acquired_a, acquired_b) = name_lease_sync_pair(std::time::Duration::from_secs(5));
        let (releasing_a, releasing_b) = name_lease_sync_pair(std::time::Duration::from_secs(5));
        let mut threads = Vec::new();
        for (acquired, releasing) in [(acquired_a, releasing_a), (acquired_b, releasing_b)] {
            let db = Arc::clone(&db);
            threads.push(std::thread::spawn(move || {
                NAME_LEASE_DROP_SYNC.with(|slot| *slot.borrow_mut() = Some((releasing, None)));
                for _ in 0..20_000 {
                    let lease = db.name_lease(&key("same-name"));
                    {
                        let _name = lease.mutex().lock();
                    }
                    acquired.wait().unwrap();
                    // 钉住两份引用，再强制两个析构体均返回到字段自动析构前的窗口。
                    drop(lease);
                    let failure = NAME_LEASE_DROP_SYNC
                        .with(|slot| slot.borrow_mut().as_mut().unwrap().1.take());
                    assert!(
                        failure.is_none(),
                        "name lease drop synchronization failed: {failure:?}"
                    );
                }
                NAME_LEASE_DROP_SYNC.with(|slot| *slot.borrow_mut() = None);
            }));
        }
        // 先收齐两个结果，避免第一个 panic 使另一线程留在后台继续持有数据库。
        let results: Vec<_> = threads.into_iter().map(|thread| thread.join()).collect();
        for result in results {
            result.unwrap();
        }
        assert!(db.name_locks.lock().is_empty());
        db.close();
    }

    fn name_lease_sync_pair(
        timeout: std::time::Duration,
    ) -> (NameLeaseTestSync, NameLeaseTestSync) {
        let (sent_a, ready_b) = std::sync::mpsc::channel();
        let (sent_b, ready_a) = std::sync::mpsc::channel();
        (
            NameLeaseTestSync {
                sent: sent_a,
                ready: ready_a,
                timeout,
            },
            NameLeaseTestSync {
                sent: sent_b,
                ready: ready_b,
                timeout,
            },
        )
    }

    #[test]
    fn name_lease_drop_sync_reports_timeout_and_disconnect_outside_destructor() {
        use std::sync::mpsc::RecvTimeoutError;
        for disconnect in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let (sync, peer) = name_lease_sync_pair(std::time::Duration::from_millis(20));
            let peer = if disconnect {
                drop(peer);
                None
            } else {
                Some(peer)
            };
            NAME_LEASE_DROP_SYNC.with(|slot| *slot.borrow_mut() = Some((sync, None)));
            drop(db.name_lease(&key("c")));
            let failure = NAME_LEASE_DROP_SYNC.with(|slot| slot.borrow_mut().take().unwrap().1);
            assert_eq!(
                failure,
                Some(if disconnect {
                    RecvTimeoutError::Disconnected
                } else {
                    RecvTimeoutError::Timeout
                })
            );
            assert!(db.name_locks.lock().is_empty());
            drop(peer);
            db.close();
        }
    }

    #[test]
    fn name_lease_unwind_skips_peer_wait_and_preserves_original_panic() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let (sync, peer) = name_lease_sync_pair(std::time::Duration::from_millis(20));
        NAME_LEASE_DROP_SYNC.with(|slot| *slot.borrow_mut() = Some((sync, None)));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _lease = db.name_lease(&key("c"));
            panic!("original name lease test panic");
        }));
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"original name lease test panic")
        );
        assert!(matches!(
            peer.ready.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        let failure = NAME_LEASE_DROP_SYNC.with(|slot| slot.borrow_mut().take().unwrap().1);
        assert!(failure.is_none());
        assert!(db.name_locks.lock().is_empty());
        db.close();
    }

    #[test]
    fn deterministic_open_failures_keep_original_errors_until_drop_or_service_rebuild() {
        for kind in ["schema", "manifest", "snapshot", "missing-data", "parquet"] {
            let root = tempfile::tempdir().unwrap();
            seed_lazy_collections(root.path());
            let dir = root.path().join("collections/c");
            let manifest: serde_json::Value =
                crate::json_text::value(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
            let data = dir.join("partitions/_default").join(
                manifest["partitions"]["_default"]["data_files"][0]
                    .as_str()
                    .unwrap(),
            );
            let damaged = match kind {
                "schema" => dir.join("schema.json"),
                "manifest" => dir.join("manifest.json"),
                "snapshot" => {
                    let path = dir.join("snapshots/metadata/bad.json");
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::write(&path, b"{").unwrap();
                    path
                }
                _ => data,
            };
            let original = fs::read(&damaged).unwrap();
            if kind == "missing-data" {
                fs::remove_file(&damaged).unwrap();
            } else if kind == "schema" {
                let mut json: serde_json::Value = crate::json_text::value(&original).unwrap();
                json["future_key"] = true.into();
                fs::write(&damaged, serde_json::to_vec(&json).unwrap()).unwrap();
            } else {
                fs::write(&damaged, b"{").unwrap();
            }
            let orphan = dir.join("partitions/_default/data/orphan");
            fs::write(&orphan, b"keep").unwrap();
            let db = test_db(root.path());
            let first = db.collection("", "c").unwrap_err();
            assert!(
                db.open_failures.read().contains_key(&key("c")),
                "{kind}: {first}"
            );
            if kind == "snapshot" {
                fs::remove_file(&damaged).unwrap();
            } else {
                fs::write(&damaged, &original).unwrap();
            }
            let repeated = db.collection("", "c").unwrap_err();
            assert_eq!(
                std::mem::discriminant(&first),
                std::mem::discriminant(&repeated)
            );
            assert_eq!(first.to_string(), repeated.to_string());
            assert!(orphan.exists());
            assert_eq!(
                db.list_collections("").unwrap(),
                vec![
                    ("c".into(), LoadState::Released),
                    ("other".into(), LoadState::Loaded)
                ]
            );
            assert_eq!(db.collection("", "other").unwrap().read().count(), 1);
            if kind == "manifest" {
                db.close();
                let db = test_db(root.path());
                assert_eq!(db.collection("", "c").unwrap().read().count(), 1);
                assert!(!orphan.exists());
                db.close();
            } else {
                db.drop_collection("", "c").unwrap();
                assert!(!db.open_failures.read().contains_key(&key("c")));
                db.create_collection("", "c", basic_schema()).unwrap();
                assert_eq!(db.collection("", "c").unwrap().read().count(), 0);
                db.close();
            }
        }
    }

    #[test]
    fn recovery_failure_cache_distinguishes_io_from_directory_damage() {
        use crate::storage::{
            manifest::ManifestError, parquet_file::ParquetFileError, schema_file::SchemaFileError,
            snapshot::SnapshotError, wal::WalError,
        };
        use recovery::RecoveryError;
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::Other,
            std::io::ErrorKind::NotFound,
        ] {
            let io = || std::io::Error::from(kind);
            let path = || PathBuf::from("referenced");
            let failures = [
                RecoveryError::Io {
                    path: path(),
                    source: io(),
                },
                RecoveryError::Schema(SchemaFileError::Io {
                    path: path(),
                    source: io(),
                }),
                RecoveryError::Manifest(ManifestError::Io {
                    path: path(),
                    source: io(),
                }),
                RecoveryError::Snapshot(SnapshotError::Io {
                    path: path(),
                    source: io(),
                }),
                RecoveryError::Parquet(ParquetFileError::Io {
                    path: path(),
                    source: io(),
                }),
                RecoveryError::Parquet(ParquetFileError::Format {
                    path: path(),
                    source: parquet::errors::ParquetError::from(io()),
                }),
            ];
            for failure in failures {
                assert_eq!(
                    cacheable_recovery_error(&failure),
                    kind == std::io::ErrorKind::NotFound,
                    "{failure}"
                );
            }
            assert!(!cacheable_recovery_error(&RecoveryError::Cleanup {
                path: path(),
                source: io()
            }));
            assert!(!cacheable_recovery_error(&RecoveryError::Wal(
                WalError::Io {
                    path: path(),
                    source: io()
                }
            )));
            assert!(cacheable_recovery_error(&RecoveryError::Wal(
                WalError::NullInRequiredColumn {
                    path: path(),
                    source: arrow_schema::ArrowError::InvalidArgumentError("null".to_owned()),
                }
            )));
        }
        use crate::storage::{
            arrow_data::ArrowDataError,
            memtable::MemTableError,
            visibility::{SourceId, VisibilityError},
        };
        let deterministic = [
            RecoveryError::Arrow(ArrowDataError::ColumnCount),
            RecoveryError::Arrow(ArrowDataError::VectorBuffer("broken layout".into())),
            RecoveryError::Visibility(VisibilityError::UnknownSource(SourceId(1))),
            RecoveryError::MemTable(MemTableError::PositionExhausted),
            RecoveryError::Unsupported("future content".into()),
            RecoveryError::EmptyReferencedFile {
                path: PathBuf::from("empty.parquet"),
                kind: "data",
            },
            RecoveryError::MemTable(MemTableError::Arrow(ArrowDataError::TypeMismatch {
                name: "id".into(),
            })),
        ];
        for failure in deterministic {
            assert!(cacheable_recovery_error(&failure), "{failure}");
        }
        let wrapped_io =
            RecoveryError::Arrow(ArrowDataError::Arrow(arrow_schema::ArrowError::IoError(
                "wrapped I/O".into(),
                std::io::ErrorKind::PermissionDenied.into(),
            )));
        assert!(!cacheable_recovery_error(&wrapped_io));
        let nested_io = RecoveryError::MemTable(MemTableError::Arrow(ArrowDataError::Arrow(
            arrow_schema::ArrowError::IoError(
                "nested I/O".into(),
                std::io::ErrorKind::Other.into(),
            ),
        )));
        assert!(!cacheable_recovery_error(&nested_io));
        let out_of_memory = || ArrowDataError::VectorAllocation {
            values: usize::MAX,
            source: Vec::<f32>::new().try_reserve_exact(usize::MAX).unwrap_err(),
        };
        assert!(!cacheable_recovery_error(&RecoveryError::Arrow(
            out_of_memory()
        )));
        assert!(!cacheable_recovery_error(&RecoveryError::MemTable(
            MemTableError::Arrow(out_of_memory())
        )));
    }

    #[test]
    fn cached_failure_does_not_hide_absent_or_moved_collection_directory() {
        for missing in ["moved", "deleted", "no-schema"] {
            let root = tempfile::tempdir().unwrap();
            seed_lazy_collections(root.path());
            let dir = root.path().join("collections/c");
            let manifest = dir.join("manifest.json");
            let healthy = fs::read(&manifest).unwrap();
            fs::write(&manifest, b"{").unwrap();
            let db = test_db(root.path());
            let original = db.collection("", "c").unwrap_err().to_string();
            let schema = fs::read(dir.join("schema.json")).unwrap();
            match missing {
                "moved" => fs::rename(&dir, root.path().join("saved")).unwrap(),
                "deleted" => fs::remove_dir_all(&dir).unwrap(),
                _ => fs::remove_file(dir.join("schema.json")).unwrap(),
            }
            assert!(matches!(
                db.collection("", "c"),
                Err(EngineError::CollectionNotFound(_))
            ));
            assert!(db.open_failures.read().contains_key(&key("c")));
            assert_eq!(
                db.list_collections("").unwrap(),
                vec![("other".into(), LoadState::Loaded)]
            );
            if missing == "moved" {
                fs::rename(root.path().join("saved"), &dir).unwrap();
                fs::write(&manifest, healthy).unwrap();
                assert_eq!(db.collection("", "c").unwrap_err().to_string(), original);
            } else if missing == "no-schema" {
                fs::write(dir.join("schema.json"), schema).unwrap();
                assert_eq!(db.collection("", "c").unwrap_err().to_string(), original);
            }
            assert_eq!(db.collection("", "other").unwrap().read().count(), 1);
            db.drop_collection("", "c").unwrap();
            assert!(!db.open_failures.read().contains_key(&key("c")));
            db.create_collection("", "c", basic_schema()).unwrap();
            assert_eq!(db.collection("", "c").unwrap().read().count(), 0);
            db.close();
        }
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn lazy_open_is_shared_by_same_name_and_parallel_across_names() {
        use std::sync::mpsc;
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        seed_lazy_collections(root.path());
        let db = Arc::new(test_db(root.path()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let opener = Arc::clone(&db);
        let opening = std::thread::spawn(move || {
            let _flight = opener.enter().unwrap();
            pause_open_cleanup_once(entered_tx, resume_rx);
            opener.collection("", "c").unwrap()
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let sibling = Arc::clone(&db);
        let (other_tx, other_rx) = mpsc::channel();
        let independent = std::thread::spawn(move || {
            let _flight = sibling.enter().unwrap();
            other_tx
                .send(sibling.collection("", "other").unwrap())
                .unwrap();
        });
        assert_eq!(
            other_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .read()
                .count(),
            1
        );
        independent.join().unwrap();
        let sibling = Arc::clone(&db);
        let (same_tx, same_rx) = mpsc::channel();
        let waiting = std::thread::spawn(move || {
            let _flight = sibling.enter().unwrap();
            same_tx.send(sibling.collection("", "c").unwrap()).unwrap();
        });
        assert!(matches!(
            same_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        resume_tx.send(()).unwrap();
        let first = opening.join().unwrap();
        let same = same_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        waiting.join().unwrap();
        assert!(Arc::ptr_eq(&first, &same));
        assert!(db.name_locks.lock().is_empty());
        // 若重复恢复并清理，同名第二次访问会误删这份新放入的孤儿。
        let orphan = root
            .path()
            .join("collections/c/partitions/_default/data/late-orphan");
        fs::write(&orphan, b"keep").unwrap();
        assert!(Arc::ptr_eq(&first, &db.collection("", "c").unwrap()));
        assert!(orphan.exists());
        db.close();
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn interrupted_cleanup_is_not_cached_and_name_lock_is_released() {
        use std::sync::mpsc;
        let root = tempfile::tempdir().unwrap();
        seed_lazy_collections(root.path());
        let db = test_db(root.path());
        let (entered_tx, _entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        drop(resume_tx);
        pause_open_cleanup_once(entered_tx, resume_rx);
        assert!(db.collection("", "c").is_err());
        assert!(db.open_failures.read().is_empty());
        assert!(db.name_locks.lock().is_empty());
        assert_eq!(db.collection("", "c").unwrap().read().count(), 1);
        db.close();
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn lazy_open_close_waits_for_registration_before_releasing_lock() {
        use std::sync::mpsc;
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        seed_lazy_collections(root.path());
        let db = Arc::new(test_db(root.path()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let opener = Arc::clone(&db);
        let opening = std::thread::spawn(move || {
            let _flight = opener.enter().unwrap();
            pause_open_cleanup_once(entered_tx, resume_rx);
            opener.collection("", "c").unwrap()
        });
        entered_rx
            .recv_timeout(crate::data_dir::CLOSE_HANG_LIMIT)
            .unwrap();
        let closer = Arc::clone(&db);
        let (closed_tx, closed_rx) = mpsc::channel();
        let closing = std::thread::spawn(move || {
            closer.close();
            closed_tx.send(()).unwrap();
        });
        let waiting = matches!(
            closed_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        let locked = matches!(
            DataDir::open(root.path()),
            Err(crate::data_dir::DataDirError::Locked { .. })
        );
        resume_tx.send(()).unwrap();
        opening.join().unwrap();
        closed_rx
            .recv_timeout(crate::data_dir::CLOSE_HANG_LIMIT)
            .unwrap();
        closing.join().unwrap();
        assert!(waiting);
        assert!(locked);
        assert!(matches!(db.enter(), Err(EngineError::Closed)));
        assert_eq!(
            test_db(root.path())
                .collection("", "c")
                .unwrap()
                .read()
                .count(),
            1
        );
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn lazy_open_and_same_name_drop_recreate_do_not_share_old_handle() {
        use std::sync::mpsc;
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        seed_lazy_collections(root.path());
        let db = Arc::new(test_db(root.path()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let opener = Arc::clone(&db);
        let opening = std::thread::spawn(move || {
            let _flight = opener.enter().unwrap();
            pause_open_cleanup_once(entered_tx, resume_rx);
            opener.collection("", "c").unwrap()
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let changer = Arc::clone(&db);
        let (done_tx, done_rx) = mpsc::channel();
        let changing = std::thread::spawn(move || {
            let _flight = changer.enter().unwrap();
            changer.drop_collection("", "c").unwrap();
            changer.create_collection("", "c", basic_schema()).unwrap();
            done_tx.send(changer.collection("", "c").unwrap()).unwrap();
        });
        let waiting = matches!(
            done_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        resume_tx.send(()).unwrap();
        let old = opening.join().unwrap();
        let new = done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        changing.join().unwrap();
        assert!(waiting);
        assert!(old.read().is_deleted());
        assert!(!Arc::ptr_eq(&old, &new));
        assert_eq!(new.read().count(), 0);
        assert!(matches!(
            db.flush_handle(&old, true),
            Err(EngineError::CollectionNotFound(_))
        ));
        assert_eq!(db.collection("", "other").unwrap().read().count(), 1);
        db.close();
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn failure_cache_changes_at_directory_commit_even_when_sync_fails() {
        for creating in [true, false] {
            for point in [
                DirectoryPoint::BeforeRename,
                DirectoryPoint::CollectionsSync,
            ] {
                let root = tempfile::tempdir().unwrap();
                seed_lazy_collections(root.path());
                let manifest = root.path().join("collections/c/manifest.json");
                let healthy_manifest = fs::read(&manifest).unwrap();
                fs::write(&manifest, b"{").unwrap();
                let db = test_db(root.path());
                let original = db.collection("", "c").unwrap_err().to_string();
                if creating {
                    // 外部移走目录后直接 create，专门检查成功提交是否清除旧判定。
                    fs::rename(root.path().join("collections/c"), root.path().join("saved"))
                        .unwrap();
                }
                inject_directory_fault_once(
                    if creating {
                        DirectoryOperation::Create
                    } else {
                        DirectoryOperation::Drop
                    },
                    point,
                    DirectoryFault::Error,
                );
                let error = if creating {
                    db.create_collection("", "c", basic_schema())
                } else {
                    db.drop_collection("", "c")
                }
                .unwrap_err();
                if point == DirectoryPoint::BeforeRename {
                    assert!(
                        error
                            .to_string()
                            .contains("injected directory lifecycle failure")
                    );
                    // 再次读取损坏文件会重新缓存，掩盖提交点之前提前清除判定的错误。
                    assert!(db.open_failures.read().contains_key(&key("c")));
                    if !creating {
                        fs::write(&manifest, &healthy_manifest).unwrap();
                    }
                    if creating {
                        assert!(matches!(
                            db.collection("", "c"),
                            Err(EngineError::CollectionNotFound(_))
                        ));
                        db.create_collection("", "c", basic_schema()).unwrap();
                    } else {
                        assert_eq!(db.collection("", "c").unwrap_err().to_string(), original);
                        db.drop_collection("", "c").unwrap();
                    }
                } else {
                    assert!(error.to_string().contains("durability is unconfirmed"));
                    assert!(*db.write_gate.read());
                    if creating {
                        assert_eq!(db.collection("", "c").unwrap().read().count(), 0);
                    } else {
                        assert!(!db.collections.read().contains_key(&key("c")));
                    }
                }
                assert!(!db.open_failures.read().contains_key(&key("c")));
                assert!(db.name_locks.lock().is_empty());
                db.close();
            }
        }
        let root = tempfile::tempdir().unwrap();
        seed_lazy_collections(root.path());
        fs::write(root.path().join("collections/c/manifest.json"), b"{").unwrap();
        let db = test_db(root.path());
        db.collection("", "c").unwrap_err();
        fs::remove_dir_all(root.path().join("collections/c")).unwrap();
        db.drop_collection("", "c").unwrap();
        assert!(!db.open_failures.read().contains_key(&key("c")));
        db.create_collection("", "c", basic_schema()).unwrap();
        assert_eq!(db.collection("", "c").unwrap().read().count(), 0);
        db.close();
    }

    #[test]
    fn blocked_close_only_syncs_wal_and_leaves_manifest_untouched() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("blocked.db");
        let compute = || Compute::new(std::num::NonZeroUsize::MIN).unwrap();
        let db = Db::new(DataDir::open(&path).unwrap(), compute()).unwrap();
        db.create_collection("", "c", basic_schema()).unwrap();
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".to_owned(), InputValues::Int(vec![1])),
                    (
                        "v".to_owned(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0, 0.0],
                        },
                    ),
                ],
            },
        )
        .unwrap();
        *db.write_gate.write() = true;
        db.close();
        assert!(db.shutdown_failed());
        assert!(!path.join("collections/c/manifest.json").exists());
        assert!(
            path.join("collections/c/wal/wal_data_000001.arrow")
                .exists()
        );
        let reopened = Db::new(DataDir::open(&path).unwrap(), compute()).unwrap();
        assert_eq!(reopened.collection("", "c").unwrap().read().count(), 1);
        reopened.close();
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn blocked_close_reports_failure_with_or_without_pending_maintenance() {
        use std::time::{Duration, Instant};

        for pending in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            db.create_collection("", "c", basic_schema()).unwrap();
            let before = db
                .wait_for_maintenance("", "c", Duration::from_secs(10))
                .unwrap();
            assert_eq!(before.accepted, before.completed);
            assert_eq!(before.failed, 0);
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: 1,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![1])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1.0, 0.0],
                            },
                        ),
                    ],
                },
            )
            .unwrap();
            let wal = root.path().join("collections/c/wal/wal_data_000001.arrow");
            let wal_before = fs::read(&wal).unwrap();
            let handle = db.collection("", "c").unwrap();
            // 维护不能越过闸门；关闭开始后才放行，固定积压任务的失败时机。
            let mut blocked = db.write_gate.write();
            *blocked = true;
            if pending {
                db.maintenance.enqueue(&handle).unwrap();
            }
            let closing = Arc::clone(&db);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                closing.close();
                done_tx.send(()).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while !db.gate.lock().cleanup_started {
                assert!(Instant::now() < deadline, "close did not start");
                std::thread::yield_now();
            }
            drop(blocked);
            done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            worker.join().unwrap();
            assert!(db.shutdown_failed(), "pending={pending}");
            let after = db
                .wait_for_maintenance("", "c", Duration::from_secs(10))
                .unwrap();
            assert_eq!(after.accepted, before.accepted + u64::from(pending));
            assert_eq!(after.completed, after.accepted);
            assert_eq!(after.failed, u64::from(pending));
            assert!(!root.path().join("collections/c/manifest.json").exists());
            assert_eq!(fs::read(&wal).unwrap(), wal_before);
            let reopened = test_db(root.path());
            assert_eq!(reopened.collection("", "c").unwrap().read().count(), 1);
            reopened.close();
            assert!(!reopened.shutdown_failed());
        }
    }

    #[test]
    fn stale_handle_cannot_flush_after_drop_moved_its_directory() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("stale.db");
        let compute = Compute::new(std::num::NonZeroUsize::MIN).unwrap();
        let db = Db::new(DataDir::open(&path).unwrap(), compute).unwrap();
        db.create_collection("", "c", basic_schema()).unwrap();
        let stale = db.collection("", "c").unwrap();
        db.drop_collection("", "c").unwrap();
        assert!(matches!(
            db.flush_handle(&stale, true),
            Err(EngineError::CollectionNotFound(_))
        ));
        assert!(!path.join("collections/c").exists());
        db.close();
    }
    #[cfg(feature = "fault-injection")]
    #[test]
    fn lazy_cleanup_holds_shared_write_permission_before_name_lock() {
        use std::sync::mpsc;
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
        )
        .unwrap();
        db.create_collection("", "c", basic_schema()).unwrap();
        db.close();
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
        )
        .unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let opener = Arc::clone(&db);
        let opening = std::thread::spawn(move || {
            pause_open_cleanup_once(entered_tx, resume_rx);
            opener.collection("", "c").unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!db.write_gate.available());
        assert!(db.namespace.available());
        let lease = db.name_lease(&key("c"));
        assert!(lease.mutex().try_lock().is_none());
        resume_tx.send(()).unwrap();
        opening.join().unwrap();
        db.close();
    }
    #[cfg(feature = "fault-injection")]
    #[test]
    fn directory_changes_wait_for_an_unrelated_writer_before_taking_namespace() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        for creating in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let db = Db::new(
                DataDir::open(root.path()).unwrap(),
                Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
            )
            .unwrap();
            db.create_collection("", "writer", basic_schema()).unwrap();
            db.create_collection("", "victim", basic_schema()).unwrap();
            // 建表会排入后台维护，维护轮次也短暂持有写入许可；先等它们结束，下面观察到的
            // 许可占用才能归因于插入线程。
            let statuses = ["writer", "victim"].map(|name| {
                db.wait_for_maintenance("", name, Duration::from_secs(5))
                    .unwrap();
                let handle = db.collection("", name).unwrap();
                Arc::clone(&handle.read().persistent().unwrap().maintenance_status)
            });
            let handle = db.collection("", "writer").unwrap();
            let state = handle.write();
            let writer = Arc::clone(&db);
            let writing = std::thread::spawn(move || {
                writer.insert(
                    "",
                    "writer",
                    InsertBatch {
                        num_rows: 1,
                        columns: vec![
                            ("id".into(), InputValues::Int(vec![1])),
                            (
                                "v".into(),
                                InputValues::FloatVector {
                                    dim: 2,
                                    values: vec![1.0, 0.0],
                                },
                            ),
                        ],
                    },
                )
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while db.write_gate.available() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            // 主线程持有 writer 的状态写锁，不能再经 Db 取读锁；用事先取得的维护状态核对。
            for status in &statuses {
                assert!(
                    status.wait(Duration::ZERO).is_ok(),
                    "a maintenance round may hold the write permission"
                );
            }
            let changer = Arc::clone(&db);
            let (started_tx, started_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let changing = std::thread::spawn(move || {
                inject_directory_fault_once(
                    if creating {
                        DirectoryOperation::Create
                    } else {
                        DirectoryOperation::Drop
                    },
                    DirectoryPoint::CollectionsSync,
                    DirectoryFault::Error,
                );
                started_tx.send(()).unwrap();
                let result = if creating {
                    changer.create_collection("", "new", basic_schema())
                } else {
                    changer.drop_collection("", "victim")
                };
                done_tx.send(result).unwrap();
            });
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(matches!(
                done_rx.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            assert!(db.namespace.available());
            drop(state);
            writing.join().unwrap().unwrap();
            assert!(
                done_rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains("durability is unconfirmed")
            );
            changing.join().unwrap();
            assert_eq!(handle.read().count(), 1);
            assert!(
                db.flush_collection("", "writer")
                    .unwrap_err()
                    .to_string()
                    .contains("blocked")
            );
            db.close();
        }
    }
    #[cfg(feature = "fault-injection")]
    #[test]
    fn metadata_writes_wait_for_an_in_flight_writer_and_hold_the_exclusive_permit() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        type Change = fn(&Db) -> Result<()>;
        let changes: [(Change, Change); 2] = [
            (
                |db| db.create_alias("", "writer", "a"),
                |db| {
                    assert_eq!(db.describe_alias("", "a").unwrap(), "writer");
                    assert_eq!(db.collection("", "a").unwrap().read().count(), 1);
                    Ok(())
                },
            ),
            (
                |db| db.alter_collection("", "writer", &[("k".into(), "v".into())], &[]),
                |db| {
                    let handle = db.collection("", "writer").unwrap();
                    let collection = handle.read();
                    assert_eq!(collection.schema().properties, [("k".into(), "v".into())]);
                    assert_eq!(collection.count(), 1);
                    Ok(())
                },
            ),
        ];
        for (change, check) in changes {
            let root = tempfile::tempdir().unwrap();
            let db = Db::new(
                DataDir::open(root.path()).unwrap(),
                Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
            )
            .unwrap();
            db.create_collection("", "writer", basic_schema()).unwrap();
            db.wait_for_maintenance("", "writer", Duration::from_secs(5))
                .unwrap();
            let handle = db.collection("", "writer").unwrap();
            let state = handle.write();
            let writer = Arc::clone(&db);
            let writing = std::thread::spawn(move || {
                writer.insert(
                    "",
                    "writer",
                    InsertBatch {
                        num_rows: 1,
                        columns: vec![
                            ("id".into(), InputValues::Int(vec![1])),
                            (
                                "v".into(),
                                InputValues::FloatVector {
                                    dim: 2,
                                    values: vec![1.0, 0.0],
                                },
                            ),
                        ],
                    },
                )
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while db.write_gate.available() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            let changer = Arc::clone(&db);
            let (done_tx, done_rx) = mpsc::channel();
            let changing = std::thread::spawn(move || {
                done_tx.send(change(&changer)).unwrap();
            });
            // 写入者持共享许可期间元数据写入不能开始，叶子锁也未被占住，读请求照常解析。
            assert!(matches!(
                done_rx.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            assert!(db.database(DEFAULT_DATABASE).unwrap().aliases.available());
            drop(state);
            writing.join().unwrap().unwrap();
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            changing.join().unwrap();
            check(&db).unwrap();
            db.close();
        }
    }

    /// 提交前重验独立于选取：映射去掉仍可见的行、没有更大序号的已提交删除的行，或输入块已被换掉时都拒绝，
    /// 这时 manifest 还没有替换。
    #[test]
    fn the_recheck_rejects_rows_without_a_newer_committed_delete() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        let batch = |ids: Vec<i64>| InsertBatch {
            num_rows: ids.len(),
            columns: vec![
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: vec![1.0; ids.len() * 2],
                    },
                ),
                ("id".into(), InputValues::Int(ids)),
            ],
        };
        db.insert("", "c", batch((0..6).collect())).unwrap();
        db.flush_collection("", "c").unwrap();
        db.delete("", "c", &[Pk::Int64(0), Pk::Int64(1)]).unwrap();
        db.flush_collection("", "c").unwrap();
        // 行 2 只被 upsert 覆盖，行 3 只有未提交的删除：都不可回收。
        db.insert("", "c", batch(vec![2])).unwrap();
        db.delete("", "c", &[Pk::Int64(3)]).unwrap();
        let handle = db.collection("", "c").unwrap();
        let view = handle.read().reclaim_view().unwrap().unwrap();
        let input = view.inputs[0].clone();
        let check = |gone: &[usize]| {
            let dropped: Vec<bool> = (0..6).map(|row| gone.contains(&row)).collect();
            let (prepared, mapping) = crate::storage::reclaim::prepare(
                &view.dir,
                &view.schema,
                input.clone(),
                &dropped,
                || false,
            )
            .unwrap();
            handle
                .read()
                .check_reclaim(&prepared.inputs[0], &mapping, 0..6)
                .map_err(|error| error.to_string())
        };
        assert_eq!(check(&[0, 1]), Ok(()));
        assert_eq!(check(&[0]), Ok(()));
        for row in [2, 3, 4] {
            assert!(
                check(&[0, row]).unwrap_err().contains("committed delete"),
                "row {row}"
            );
        }
        // 同一来源号下的块已不是准备时的那些：块数不同，或块数与行数相同但不是同一份数据。
        db.create_collection("", "d", basic_schema()).unwrap();
        db.insert("", "d", batch((0..6).collect())).unwrap();
        db.flush_collection("", "d").unwrap();
        let other = db.collection("", "d").unwrap();
        let other = other.read().reclaim_view().unwrap().unwrap();
        let (_, mapping) = crate::storage::reclaim::prepare(
            &view.dir,
            &view.schema,
            input.clone(),
            &[true, true, false, false, false, false],
            || false,
        )
        .unwrap();
        for chunks in [Vec::new(), other.inputs[0].chunks.clone()] {
            let replaced = crate::storage::compaction::Input {
                chunks,
                ..input.clone()
            };
            let error = handle.read().check_reclaim(&replaced, &mapping, 0..6);
            assert!(error.unwrap_err().to_string().contains("blocks changed"));
        }
        db.close();
    }

    /// 最后一个候选回收之后，主键表不再按删除前的行数占用空间；之后的写入照常。
    #[cfg(feature = "fault-injection")]
    #[test]
    fn reclaiming_releases_the_spare_capacity_of_the_primary_key_tables() {
        for partitioned in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            db.set_reclaim_policy(30, 100);
            db.create_collection("", "c", basic_schema()).unwrap();
            if partitioned {
                db.create_partition("", "c", "p").unwrap();
            }
            let insert = |ids: std::ops::Range<i64>| {
                let n = ids.clone().count();
                let batch = InsertBatch {
                    num_rows: n,
                    columns: vec![
                        ("id".into(), InputValues::Int(ids.collect())),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1.0; n * 2],
                            },
                        ),
                    ],
                };
                db.insert("", "c", batch).unwrap();
            };
            insert(0..8000);
            db.flush_collection("", "c").unwrap();
            // 另一个文件只有 upsert 的旧版本：粗查一直当它是候选，最后一轮因此没有重写任何文件。
            insert(8000..8400);
            db.flush_collection("", "c").unwrap();
            insert(8000..8300);
            let handle = db.collection("", "c").unwrap();
            assert!(handle.read().index_capacities().iter().all(|c| *c >= 8000));
            let pks: Vec<_> = (0..7500).map(Pk::Int64).collect();
            db.delete("", "c", &pks).unwrap();
            db.flush_collection("", "c").unwrap();
            let report = db
                .wait_for_reclaim("", "c", std::time::Duration::from_secs(60))
                .unwrap();
            assert_eq!(report.reclaimed, 1);
            let capacities = handle.read().index_capacities();
            assert!(capacities.iter().all(|c| *c < 2000), "{capacities:?}");
            insert(7000..7600);
            assert_eq!(handle.read().count(), 1400);
            db.close();
        }
    }

    /// 删除记录分批移除，批次之间前台照常写入；重新插入的行与更新的删除不受影响，关闭时提前结束也不改变结果。
    #[cfg(feature = "fault-injection")]
    #[test]
    fn delete_records_are_forgotten_in_batches_that_let_writes_through() {
        const WAIT: std::time::Duration = std::time::Duration::from_secs(60);
        const ROWS: i64 = 20_000;
        let batch = |ids: &[i64]| InsertBatch {
            num_rows: ids.len(),
            columns: vec![
                ("id".into(), InputValues::Int(ids.to_vec())),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: vec![1.0; ids.len() * 2],
                    },
                ),
            ],
        };
        let keys = |ids: &[i64]| ids.iter().copied().map(Pk::Int64).collect::<Vec<_>>();
        // 哈希次序决定哪些主键在第一批，取遍整个范围才能同时覆盖已移除与未移除的记录。
        let again: Vec<_> = (0..ROWS).step_by(100).collect();
        let (gone, kept) = again.split_at(50);
        for (partitioned, closing) in [(false, false), (true, false), (false, true), (true, true)] {
            let root = tempfile::tempdir().unwrap();
            let db = Arc::new(test_db(root.path()));
            db.set_reclaim_policy(30, 100);
            db.create_collection("", "c", basic_schema()).unwrap();
            if partitioned {
                db.create_partition("", "c", "p").unwrap();
            }
            let all: Vec<_> = (0..ROWS).collect();
            db.insert("", "c", batch(&all)).unwrap();
            db.flush_collection("", "c").unwrap();
            let (entered, arrived) = std::sync::mpsc::channel();
            let (resume, continued) = std::sync::mpsc::channel();
            db.pause_compaction_once(
                crate::CompactionPausePoint::BetweenForgetBatches,
                entered,
                continued,
            );
            db.delete("", "c", &keys(&all)).unwrap();
            db.flush_collection("", "c").unwrap();
            arrived.recv_timeout(WAIT).unwrap();
            let handle = db.collection("", "c").unwrap();
            // （已提交删除的条数，`again` 中仍有已提交删除的个数，`again` 中仍有任一删除的个数）。
            let records = || {
                let collection = handle.read();
                let visibility = &collection.persistent().unwrap().visibility;
                // 锁外挑选时的那份引用已经放掉，批次之间的修改不会复制整张表（0057）。
                assert_eq!(Arc::strong_count(visibility.committed_deletes()), 1);
                let count = |deleted: &dyn Fn(&Pk) -> bool| {
                    again.iter().filter(|id| deleted(&Pk::Int64(**id))).count()
                };
                (
                    visibility.committed_deletes().len(),
                    count(&|pk| visibility.committed_delete_seq(pk).is_some()),
                    count(&|pk| visibility.latest_delete(pk).is_some()),
                )
            };
            let (committed, present, _) = records();
            assert_eq!(
                committed,
                ROWS as usize - crate::storage::reclaim::CHECK_ROWS
            );
            assert!(present > 0 && present < again.len());
            db.insert("", "c", batch(&again)).unwrap();
            db.delete("", "c", &keys(gone)).unwrap();
            assert_eq!(handle.read().count(), kept.len());
            if closing {
                let target = Arc::clone(&db);
                let closer = std::thread::spawn(move || target.close());
                let until = std::time::Instant::now() + WAIT;
                while !db.is_closing() {
                    assert!(std::time::Instant::now() < until);
                    std::thread::yield_now();
                }
                resume.send(()).unwrap();
                closer.join().unwrap();
                assert!(!db.shutdown_failed());
                // 剩下的批次被放弃，关闭不等它们做完。
                assert!(records().0 > crate::storage::reclaim::CHECK_ROWS);
            } else {
                resume.send(()).unwrap();
                let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
                assert_eq!((report.reclaimed, report.reclaim_failed), (1, 0));
                // 只剩前台新写的那些删除。
                let (committed, _, deleted) = records();
                assert_eq!((committed, deleted), (0, gone.len()));
                // 移除结束后收缩，已提交表不保留峰值容量。
                assert_eq!(
                    handle
                        .read()
                        .persistent()
                        .unwrap()
                        .visibility
                        .delete_table_stats()
                        .committed_bytes,
                    0
                );
                assert_eq!(handle.read().count(), kept.len());
                db.close();
            }
            drop(handle);
            drop(db);
            let db = test_db(root.path());
            let handle = db.collection("", "c").unwrap();
            assert_eq!(handle.read().count(), kept.len());
            drop(handle);
            db.close();
        }
    }

    /// 0057：已提交删除表与可见结果逐步对照一个独立的参照模型。模型不取自实现：已提交删除取自每次 flush 时这一代
    /// 留下的 tombstone（同一代内被后来的插入覆盖的删除不留），与 delta 文件同源；可见判定取所有删除的最大序号。
    /// 合并与回收的 GC 只会让表变小，有害的移除由逐键的可见判定（包括重开之后）发现。
    #[cfg(feature = "fault-injection")]
    #[test]
    fn committed_deletes_follow_a_reference_model() {
        use std::collections::HashMap;
        const WAIT: std::time::Duration = std::time::Duration::from_secs(60);
        const KEYS: i64 = 64;
        const STEPS: usize = 220;
        let mut reclaimed = 0;
        let mut compacted = 0;
        // （初始即有分区，主键为 VARCHAR）的四种组合；不带初始分区的两种在中途首次启用分区。
        for (partitioned, varchar) in [(false, false), (true, false), (false, true), (true, true)] {
            let root = tempfile::tempdir().unwrap();
            let schema = {
                let mut schema = basic_schema();
                if varchar {
                    schema.fields[0] = FieldSchema::new("id", DataType::VarChar);
                    schema.fields[0].is_primary = true;
                    schema.fields[0].max_length = Some(32);
                }
                schema
            };
            let pk = |id: i64| {
                if varchar {
                    Pk::VarChar(format!("doc-{id:04}"))
                } else {
                    Pk::Int64(id)
                }
            };
            let batch = |ids: &[i64]| InsertBatch {
                num_rows: ids.len(),
                columns: vec![
                    (
                        "id".into(),
                        if varchar {
                            InputValues::Str(ids.iter().map(|id| format!("doc-{id:04}")).collect())
                        } else {
                            InputValues::Int(ids.to_vec())
                        },
                    ),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0; ids.len() * 2],
                        },
                    ),
                ],
            };
            let mut db = test_db(root.path());
            db.set_reclaim_policy(30, 4);
            db.create_collection("", "c", schema).unwrap();
            // 后一半主键只写进分区 p，前一半只写进 _default：同一主键不跨分区，模型无需分区语义。
            let mut has_partition = partitioned;
            if partitioned {
                db.create_partition("", "c", "p").unwrap();
            }
            let mut rng = 0x5eed_u64 ^ u64::from(partitioned) << 1 ^ u64::from(varchar);
            let mut next = |bound: u64| {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (rng >> 33) % bound
            };
            // 模型：主键 → 最后一次插入的序号；所有删除的最大序号；这一代的 tombstone；已提交删除。
            let mut inserted: HashMap<i64, u64> = HashMap::new();
            let mut deleted: HashMap<i64, u64> = HashMap::new();
            let mut generation: HashMap<i64, u64> = HashMap::new();
            let mut committed: HashMap<i64, u64> = HashMap::new();
            let mut handle = db.collection("", "c").unwrap();
            for step in 0..STEPS {
                let choice = next(100);
                let ids: Vec<i64> = {
                    let n = 1 + next(8) as usize;
                    let mut ids: Vec<i64> = (0..n).map(|_| next(KEYS as u64) as i64).collect();
                    ids.sort_unstable();
                    ids.dedup();
                    ids
                };
                let latest = |handle: &CollectionHandle, id: i64| {
                    handle
                        .read()
                        .persistent()
                        .unwrap()
                        .visibility
                        .latest_delete(&pk(id))
                };
                if choice < 40 {
                    let (low, high): (Vec<_>, Vec<_>) =
                        ids.into_iter().partition(|id| *id < KEYS / 2);
                    let high: Vec<_> = if has_partition { high } else { Vec::new() };
                    for (ids, partition) in [(low, "_default"), (high, "p")] {
                        if ids.is_empty() {
                            continue;
                        }
                        db.insert_partition_with_pk_type("", "c", batch(&ids), partition)
                            .unwrap();
                        let seq = handle.read().persistent().unwrap().active.max_seq();
                        for id in ids {
                            inserted.insert(id, seq);
                            generation.remove(&id);
                        }
                    }
                } else if choice < 75 {
                    let pks: Vec<_> = ids.iter().map(|id| pk(*id)).collect();
                    db.delete("", "c", &pks).unwrap();
                    for id in ids {
                        // 插入与删除都在同一代、序号更大时 tombstone 才会出现；从实现读出这次删除的序号。
                        let seq = latest(&handle, id).unwrap();
                        if inserted.get(&id).is_none_or(|at| *at < seq) {
                            deleted.insert(id, seq);
                            generation.insert(id, seq);
                        }
                    }
                } else if choice < 90 {
                    db.flush_collection("", "c").unwrap();
                    for (id, seq) in generation.drain() {
                        let at = committed.entry(id).or_insert(seq);
                        *at = (*at).max(seq);
                    }
                    let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
                    assert_eq!((report.failed, report.reclaim_failed), (0, 0));
                } else if choice < 96 {
                    let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
                    reclaimed += report.reclaimed;
                    compacted += report.completed;
                    drop(handle);
                    // 正常关闭先 flush，这一代的 tombstone 同样成为已提交删除；关闭时崩溃则只同步 WAL，重开时回放，
                    // 这一代的删除仍未提交。
                    let crash = next(2) == 0;
                    if crash {
                        inject_close_finish_panic_once();
                    }
                    db.close();
                    if !crash {
                        for (id, seq) in generation.drain() {
                            let at = committed.entry(id).or_insert(seq);
                            *at = (*at).max(seq);
                        }
                    }
                    drop(db);
                    db = test_db(root.path());
                    db.set_reclaim_policy(30, 4);
                    handle = db.collection("", "c").unwrap();
                    // 打开会调度维护；等它做完，下面才能断言没有别的已提交表引用。
                    db.wait_for_reclaim("", "c", WAIT).unwrap();
                } else if !has_partition {
                    // 首次启用分区：已提交、冻结代与活跃代的删除都要原样移交。
                    db.create_partition("", "c", "p").unwrap();
                    has_partition = true;
                }
                let collection = handle.read();
                let p = collection.persistent().unwrap();
                let table = p.visibility.committed_deletes();
                assert_eq!(Arc::strong_count(table), 1, "step {step}");
                for id in 0..KEYS {
                    let key = pk(id);
                    let live = inserted
                        .get(&id)
                        .is_some_and(|at| deleted.get(&id).is_none_or(|d| d < at));
                    assert_eq!(
                        p.visibility.visible_data(&key, None).is_some(),
                        live,
                        "step {step} key {id}"
                    );
                    // 实现的已提交表是模型的子集，序号相同；缺的只能是 GC 移除的。
                    if let Some(seq) = p.visibility.committed_delete_seq(&key) {
                        assert_eq!(committed.get(&id), Some(&seq), "step {step} key {id}");
                    }
                }
                let expected = (0..KEYS)
                    .filter(|id| {
                        inserted
                            .get(id)
                            .is_some_and(|at| deleted.get(id).is_none_or(|d| d < at))
                    })
                    .count();
                assert_eq!(p.visibility.live_count(), expected, "step {step}");
                assert_eq!(
                    collection.count(),
                    (0..KEYS)
                        .filter(|id| inserted
                            .get(id)
                            .is_some_and(|at| deleted.get(id).is_none_or(|d| d < at)))
                        .count(),
                    "step {step}"
                );
            }
            let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
            reclaimed += report.reclaimed;
            compacted += report.completed;
            drop(handle);
            db.close();
        }
        // 随机序列确实走到了合并与回收（以及它们的 GC 与分批移除）。
        assert!(reclaimed > 0 && compacted > 0, "{reclaimed} {compacted}");
    }

    /// 0041 第 3 步：HNSW 图的后台构建、落盘、重开读入、损坏重建与清理。
    mod graphs {
        use super::*;
        use std::time::Duration;

        const ROWS: usize = crate::graph_build::MIN_GRAPH_ROWS;
        /// 等后台建图的上限只用来发现挂起，不是性能断言。debug 构建的建图很慢：4 核机器上只有 1 个建图线程，
        /// 又与其他用例并行，依次建出的 2 万至 4 万行合并段加上被合并段上白做的构建，一次等待可达两分钟以上。
        /// 小于 CI `rust` job 的 20 分钟时限，真挂起时先在这里报出诊断信息。
        const BUILD_WAIT: Duration = Duration::from_secs(600);

        fn hnsw_collection(db: &Db) -> CollectionHandle {
            hnsw_rows(db, ROWS)
        }

        fn hnsw_rows(db: &Db, rows: usize) -> CollectionHandle {
            db.create_collection("", "c", basic_schema()).unwrap();
            db.create_index(
                "",
                "c",
                "v",
                IndexRequest {
                    index_type: "HNSW".into(),
                    metric_type: Some("L2".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let ids: Vec<i64> = (0..rows as i64).collect();
            let values: Vec<f32> = (0..rows)
                .flat_map(|i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
                .collect();
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: rows,
                    columns: vec![
                        ("id".into(), InputValues::Int(ids)),
                        ("v".into(), InputValues::FloatVector { dim: 2, values }),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", "c").unwrap();
            let handle = db.collection("", "c").unwrap();
            db.schedule_graphs(&handle);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            handle
        }

        fn indexes(root: &std::path::Path) -> Vec<String> {
            let dir = root.join("collections/c/partitions/_default/indexes");
            let mut names: Vec<String> = match std::fs::read_dir(dir) {
                Ok(entries) => entries
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect(),
                Err(_) => Vec::new(),
            };
            names.sort();
            names
        }

        fn graph_file(root: &std::path::Path) -> std::path::PathBuf {
            let names = indexes(root);
            let name = names
                .iter()
                .find(|n| n.ends_with(".v.hnsw.mlrs"))
                .unwrap_or_else(|| panic!("no graph file in {names:?}"));
            root.join("collections/c/partitions/_default/indexes")
                .join(name)
        }

        #[test]
        fn a_flushed_segment_gets_a_graph_file_and_reopen_reads_it_without_rebuilding() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            assert_eq!(handle.read().graph_count(), 1);
            let path = graph_file(root.path());
            let bytes = std::fs::read(&path).unwrap();
            drop(handle);
            db.close();
            drop(db);

            let db = test_db(root.path());
            let handle = db.collection("", "c").unwrap();
            handle.write().release();
            db.load_collection(&handle).unwrap();
            // 读入在 load 内同步完成，不等后台构建。
            assert_eq!(handle.read().graph_count(), 1);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "not rebuilt");
            db.close();
        }

        /// 打开集合排的维护轮在 compaction 之后无条件 `schedule_graphs`；它可能落在 `load_collection` 已置为
        /// loaded、还没把读入的图挂上之间。这时排出的任务不能把磁盘上有效的图从头再建一遍。重建出的图与原文件
        /// 逐字节相同，只能从文件被换掉（inode 变化）看出来。
        #[cfg(unix)]
        #[test]
        fn a_graph_task_queued_while_load_reads_files_reuses_the_valid_file() {
            use std::os::unix::fs::MetadataExt;
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            drop(hnsw_collection(&db));
            let path = graph_file(root.path());
            let inode = std::fs::metadata(&path).unwrap().ino();
            db.close();
            drop(db);

            let db = test_db(root.path());
            // 打开排的维护轮落在 load 之前时不排任务（未 loaded），落在之后时与下面手动排的一样。
            let handle = db.collection("", "c").unwrap();
            // `load_collection` 的第一步：已 loaded，图还没读入。此刻维护轮排任务。
            handle.write().load().unwrap();
            db.schedule_graphs(&handle);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 1);
            assert_eq!(
                std::fs::metadata(&path).unwrap().ino(),
                inode,
                "valid graph file was rebuilt and replaced"
            );
            db.close();
        }

        /// 索引定义变更清空全部字段的图槽位（0041 第 3 步设计第 1 条）。DropIndex 只能在 release 之后执行，
        /// 再次 load 时其余 HNSW 字段读入自己仍然有效的图文件；loaded 状态下的 CreateIndex 清空后重新排队，
        /// 其余字段同样读入原文件。两种情形都不从头重建（文件不被换掉）。
        #[cfg(unix)]
        #[test]
        fn index_changes_keep_the_other_hnsw_fields_graph_files() {
            use std::os::unix::fs::MetadataExt;
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let mut schema = basic_schema();
            let mut second = FieldSchema::new("w", DataType::FloatVector);
            second.dim = Some(2);
            schema.fields.push(second);
            db.create_collection("", "c", schema).unwrap();
            let hnsw = || IndexRequest {
                index_type: "HNSW".into(),
                metric_type: Some("L2".into()),
                ..Default::default()
            };
            db.create_index("", "c", "v", hnsw()).unwrap();
            db.create_index("", "c", "w", hnsw()).unwrap();
            let ids: Vec<i64> = (0..ROWS as i64).collect();
            let values: Vec<f32> = (0..ROWS)
                .flat_map(|i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
                .collect();
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: ROWS,
                    columns: vec![
                        ("id".into(), InputValues::Int(ids)),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: values.clone(),
                            },
                        ),
                        ("w".into(), InputValues::FloatVector { dim: 2, values }),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", "c").unwrap();
            let handle = db.collection("", "c").unwrap();
            db.schedule_graphs(&handle);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 2);
            let graph = |field: &str| {
                let names: Vec<_> = indexes(root.path())
                    .into_iter()
                    .filter(|name| name.ends_with(&format!(".{field}.hnsw.mlrs")))
                    .collect();
                assert!(names.len() <= 1, "{names:?}");
                names.first().map(|name| {
                    root.path()
                        .join("collections/c/partitions/_default/indexes")
                        .join(name)
                })
            };
            let kept = graph("w").expect("graph file for w");
            let inode = std::fs::metadata(&kept).unwrap().ino();

            assert!(
                db.drop_index("", "c", "v", "").is_err(),
                "loaded collection"
            );
            handle.write().release();
            db.drop_index("", "c", "v", "").unwrap();
            db.load_collection(&handle).unwrap();
            assert_eq!(handle.read().graph_count(), 1, "w lost its graph");
            assert!(graph("v").is_none(), "{:?}", indexes(root.path()));
            assert_eq!(
                std::fs::metadata(&kept).unwrap().ino(),
                inode,
                "w was rebuilt"
            );

            // loaded 状态下重新建 v：v 从头建图，w 仍读入原文件。
            db.create_index("", "c", "v", hnsw()).unwrap();
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 2);
            assert!(graph("v").is_some());
            assert_eq!(
                std::fs::metadata(&kept).unwrap().ino(),
                inode,
                "w was rebuilt"
            );
            db.close();
        }

        /// 回收重写出的文件自动排队建图，旧文件的图文件随旧文件删除；过滤与检索走新图。
        #[cfg(feature = "fault-injection")]
        #[test]
        fn a_reclaimed_file_gets_its_own_graph_and_the_old_graph_file_is_removed() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_rows(&db, ROWS + ROWS / 2);
            let old = graph_file(root.path());
            db.set_reclaim_policy(30, ROWS / 2);
            let pks: Vec<_> = (0..ROWS as i64 / 2).map(Pk::Int64).collect();
            db.delete("", "c", &pks).unwrap();
            db.flush_collection("", "c").unwrap();
            let report = db.wait_for_reclaim("", "c", BUILD_WAIT).unwrap();
            assert_eq!(report.reclaimed, 1);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 1);
            let new = graph_file(root.path());
            assert_ne!(new, old);
            assert!(!old.exists());
            assert_eq!(handle.read().count(), ROWS);
            db.close();
        }

        #[test]
        fn a_corrupt_graph_file_is_rebuilt_without_an_error() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let path = graph_file(root.path());
            let good = std::fs::read(&path).unwrap();
            drop(handle);
            db.close();
            drop(db);
            let mut bad = good.clone();
            let mid = bad.len() / 2;
            bad[mid] ^= 0x55;
            std::fs::write(&path, &bad).unwrap();

            let db = test_db(root.path());
            let handle = db.collection("", "c").unwrap();
            handle.write().release();
            db.load_collection(&handle).unwrap();
            assert_eq!(handle.read().graph_count(), 0, "invalid file is not used");
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 1);
            // 同一段、同一种子：重建结果与原文件逐字节相同。
            assert_eq!(std::fs::read(&path).unwrap(), good);
            db.close();
        }

        #[test]
        fn release_drops_graphs_and_drop_index_deletes_the_file() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            handle.write().release();
            assert_eq!(handle.read().graph_count(), 0);
            db.load_collection(&handle).unwrap();
            assert_eq!(handle.read().graph_count(), 1);
            handle.write().release();
            db.drop_index("", "c", "v", "").unwrap();
            assert!(
                !indexes(root.path()).iter().any(|n| n.contains(".mlrs")),
                "{:?}",
                indexes(root.path())
            );
            db.close();
        }

        #[test]
        fn opening_removes_temp_files_and_graphs_of_unknown_segments() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let dir = graph_file(root.path()).parent().unwrap().to_path_buf();
            drop(handle);
            db.close();
            drop(db);
            std::fs::write(dir.join("data_9.v.hnsw.mlrs.tmp-3"), b"partial").unwrap();
            std::fs::write(dir.join("data_999999.v.hnsw.mlrs"), b"orphan").unwrap();

            let db = test_db(root.path());
            db.collection("", "c").unwrap();
            let names = indexes(root.path());
            assert_eq!(
                names.iter().filter(|n| n.contains(".mlrs")).count(),
                1,
                "{names:?}"
            );
            db.close();
        }

        #[test]
        fn segments_below_the_threshold_get_no_graph() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            db.create_collection("", "c", basic_schema()).unwrap();
            db.create_index(
                "",
                "c",
                "v",
                IndexRequest {
                    index_type: "HNSW".into(),
                    metric_type: Some("L2".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: 2,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![1, 2])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![0.0, 1.0, 1.0, 0.0],
                            },
                        ),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", "c").unwrap();
            let handle = db.collection("", "c").unwrap();
            db.schedule_graphs(&handle);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 0);
            db.close();
        }

        fn search(
            handle: &CollectionHandle,
            db: &Db,
            q: [f32; 2],
            limit: usize,
            ef: Option<&str>,
        ) -> Vec<(i64, u32)> {
            let mut params = serde_json::Map::new();
            if let Some(ef) = ef {
                params.insert("ef".into(), serde_json::Value::String(ef.into()));
            }
            let req = crate::collection::SearchRequest {
                anns_field: None,
                vectors: crate::collection::QueryVectors::Dense(vec![q.to_vec()]),
                metric_type: Some("L2".into()),
                limit,
                offset: 0,
                output_fields: vec![],
                params,
                negative_top_k: false,
            };
            let hits = handle
                .read()
                .search(req, db.compute())
                .unwrap()
                .hits
                .remove(0);
            hits.rows
                .pks
                .iter()
                .zip(&hits.scores)
                .map(|(pk, s)| match pk {
                    Pk::Int64(i) => (*i, s.to_bits()),
                    _ => unreachable!(),
                })
                .collect()
        }

        fn queries() -> Vec<[f32; 2]> {
            (0..40)
                .map(|i| [(i as f32 * 0.71) % 7.0, (i as f32 * 0.29) % 5.0])
                .collect()
        }

        /// 有图时检索走图：返回的每个分数与 FLAT 对同一主键逐位相同，召回达标。
        #[test]
        fn search_uses_the_graph_and_scores_match_flat() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let before = crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed);
            let mut hit = 0;
            for q in queries() {
                let graph = search(&handle, &db, q, 10, Some("10"));
                // ef 无法解析时不用图，等同 FLAT。
                let flat = search(&handle, &db, q, 10, Some("not a number"));
                assert_eq!(graph.len(), 10);
                for (pk, bits) in &graph {
                    if let Some((_, want)) = flat.iter().find(|(p, _)| p == pk) {
                        assert_eq!(bits, want);
                    }
                }
                hit += graph
                    .iter()
                    .filter(|g| flat.iter().any(|f| f.0 == g.0))
                    .count();
            }
            assert!(crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed) >= before + 40);
            assert!(hit as f64 / 400.0 >= 0.95, "recall {}", hit as f64 / 400.0);
            db.close();
        }

        #[test]
        fn deleted_rows_are_never_returned_by_the_graph() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            // 留下的有效行仍多于 GRAPH_FLAT_FACTOR × 10，检索走图。
            let gone: Vec<Pk> = (0..1000).map(Pk::Int64).collect();
            db.delete("", "c", &gone).unwrap();
            let before = crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed);
            for q in queries() {
                let graph = search(&handle, &db, q, 10, Some("10"));
                let flat = search(&handle, &db, q, 10, Some("x"));
                assert_eq!(graph.len(), 10);
                assert!(graph.iter().all(|(pk, _)| *pk >= 1000), "{graph:?}");
                for (pk, bits) in &graph {
                    if let Some((_, want)) = flat.iter().find(|(p, _)| p == pk) {
                        assert_eq!(bits, want);
                    }
                }
            }
            assert!(crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed) >= before + 40);
            db.close();
        }

        /// 窗口使有效行不足实际 ef 的 GRAPH_FLAT_FACTOR 倍时走 FLAT，结果与 FLAT 完全相同。
        #[test]
        fn a_large_window_falls_back_to_exact_flat() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            for q in queries().into_iter().take(5) {
                assert_eq!(
                    search(&handle, &db, q, 500, None),
                    search(&handle, &db, q, 500, Some("x"))
                );
            }
            db.close();
        }

        /// 图返回不足前 take 名（这里让入口不可达）时该段改为扫描，结果与 FLAT 完全相同。
        #[test]
        fn a_graph_that_finds_too_few_rows_falls_back_to_flat() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            handle.read().make_graphs_unreachable();
            for q in queries().into_iter().take(5) {
                let got = search(&handle, &db, q, 10, Some("10"));
                assert_eq!(got.len(), 10);
                assert_eq!(got, search(&handle, &db, q, 10, Some("x")));
            }
            db.close();
        }

        /// 查询多于一波（单段、take 10 时每波 8192 条）时分波提交，每条的结果与单独检索逐位相同。
        #[test]
        fn many_queries_are_searched_in_waves() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let qs: Vec<[f32; 2]> = (0..20_000)
                .map(|i| [(i as f32 * 0.0039) % 7.0, (i as f32 * 0.0021) % 5.0])
                .collect();
            let before = crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed);
            let req = crate::collection::SearchRequest {
                anns_field: None,
                vectors: crate::collection::QueryVectors::Dense(
                    qs.iter().map(|q| q.to_vec()).collect(),
                ),
                metric_type: Some("L2".into()),
                limit: 10,
                offset: 0,
                output_fields: vec![],
                params: serde_json::Map::from_iter([("ef".into(), "10".into())]),
                negative_top_k: false,
            };
            let all = handle.read().search(req, db.compute()).unwrap().hits;
            assert!(crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed) >= before + 19_000);
            assert_eq!(all.len(), qs.len());
            for i in (0..qs.len()).step_by(997) {
                let got: Vec<(i64, u32)> = all[i]
                    .rows
                    .pks
                    .iter()
                    .zip(&all[i].scores)
                    .map(|(pk, s)| match pk {
                        Pk::Int64(id) => (*id, s.to_bits()),
                        _ => unreachable!(),
                    })
                    .collect();
                assert_eq!(got.len(), 10);
                assert_eq!(
                    got,
                    search(&handle, &db, qs[i], 10, Some("10")),
                    "query {i}"
                );
            }
            db.close();
        }

        /// 建图中途 panic：构建线程捕获后按退避重排，重建成功；关闭不挂住（0041 第 6 步「取消、关闭与失败」）。
        #[test]
        fn a_panicking_build_is_retried_and_close_does_not_hang() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let path = graph_file(root.path());
            handle.write().release();
            std::fs::remove_file(&path).unwrap();
            GRAPH_PANIC.lock().unwrap().push(root.path().to_path_buf());
            db.load_collection(&handle).unwrap();
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert!(GRAPH_PANIC.lock().unwrap().is_empty(), "the hook fired");
            assert_eq!(handle.read().graph_count(), 1);
            assert!(path.exists());
            db.close();
        }

        /// 让下一次构建停在发布的给定暂停点，返回（已暂停的通知，恢复发送端）。
        fn pause_next_publish_at(
            root: &std::path::Path,
            point: GraphPausePoint,
        ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
            let (paused_tx, paused_rx) = std::sync::mpsc::channel();
            let (resume_tx, resume_rx) = std::sync::mpsc::channel();
            GRAPH_PAUSE
                .lock()
                .unwrap()
                .push((root.to_path_buf(), point, paused_tx, resume_rx));
            (paused_rx, resume_tx)
        }

        /// 删除图文件后 release + load，使构建重新排队，停在发布的给定暂停点。
        fn rebuild_paused_at(
            db: &Arc<Db>,
            root: &std::path::Path,
            handle: &CollectionHandle,
            point: GraphPausePoint,
        ) -> std::sync::mpsc::Sender<()> {
            handle.write().release();
            std::fs::remove_file(graph_file(root)).unwrap();
            let (paused, resume) = pause_next_publish_at(root, point);
            db.load_collection(handle).unwrap();
            paused.recv_timeout(BUILD_WAIT).unwrap();
            resume
        }

        /// 停在写完临时文件、取 flush 锁之前。
        fn rebuild_paused(
            db: &Arc<Db>,
            root: &std::path::Path,
            handle: &CollectionHandle,
        ) -> std::sync::mpsc::Sender<()> {
            rebuild_paused_at(db, root, handle, GraphPausePoint::Publish)
        }

        /// 报告失败并排队重试的、属于本用例目录的构建数。
        fn failed_builds(root: &std::path::Path) -> usize {
            crate::graph_build::FAILED_BUILDS
                .lock()
                .unwrap()
                .iter()
                .filter(|dir| dir.starts_with(root))
                .count()
        }

        /// 构建停在发布的给定暂停点时，再写三批同样大小的段并合并，直到暂停中的段被合并掉、文件已删除；然后
        /// 放行。这一轮作废，不报失败、不重试，不留临时文件，合并出的新段另建图。
        fn replaced_while_paused_at(point: GraphPausePoint) {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let resume = rebuild_paused_at(&db, root.path(), &handle, point);
            let data_dir = root.path().join("collections/c/partitions/_default/data");
            let before: Vec<_> = std::fs::read_dir(&data_dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(before.len(), 1);
            for round in 1..4 {
                let start = (round * ROWS) as i64;
                let ids: Vec<i64> = (start..start + ROWS as i64).collect();
                let values: Vec<f32> = ids
                    .iter()
                    .flat_map(|&i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
                    .collect();
                db.insert(
                    "",
                    "c",
                    InsertBatch {
                        num_rows: ROWS,
                        columns: vec![
                            ("id".into(), InputValues::Int(ids)),
                            ("v".into(), InputValues::FloatVector { dim: 2, values }),
                        ],
                    },
                )
                .unwrap();
                db.flush_collection("", "c").unwrap();
            }
            // 合并由维护线程在 flush 后发起，这里同时直接调用；两者都在 flush 锁内提交，谁先做都一样。
            let deadline = std::time::Instant::now() + BUILD_WAIT;
            while before[0].exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the paused build's segment was never merged"
                );
                let _ = db.compact_handle(&handle);
                std::thread::sleep(Duration::from_millis(50));
            }
            resume.send(()).unwrap();
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(failed_builds(root.path()), 0, "{point:?}");
            db.schedule_graphs(&handle);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            let names = indexes(root.path());
            assert!(!names.iter().any(|n| n.contains(".tmp-")), "{names:?}");
            assert_eq!(handle.read().graph_count(), 1);
            db.close();
        }

        /// 发布前在锁外读旧段文件长度会读到 ENOENT，曾被当作失败打印并按退避重排。
        #[test]
        fn a_segment_replaced_before_publish_is_dropped_without_a_failure() {
            replaced_while_paused_at(GraphPausePoint::Prepare);
        }

        /// 第一次复核之后才被替换：目录还在，临时文件照常写出，第二次复核时丢弃并删除。
        #[test]
        fn a_segment_replaced_after_the_first_check_is_dropped_without_a_failure() {
            replaced_while_paused_at(GraphPausePoint::Write);
        }

        /// 孤儿清理有告警没做完时，由持共享许可的前台 flush 或后台维护重试（这里直接调用，不取独占许可）；
        /// 重试可能落在构建线程写完临时文件、还没取 flush 锁改名之间：它不把在途发布的临时文件当作孤儿删掉，
        /// 发布照常改名成功，不报失败。
        #[test]
        fn pending_partition_cleanup_keeps_the_temp_file_of_a_publish_in_flight() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let resume = rebuild_paused(&db, root.path(), &handle);
            assert!(indexes(root.path()).iter().any(|n| n.contains(".tmp-")));
            handle.write().persistent_mut().unwrap().partition_cleanup = true;
            db.cleanup_partition_files(&handle).unwrap();
            assert!(!handle.read().persistent().unwrap().partition_cleanup);
            assert!(indexes(root.path()).iter().any(|n| n.contains(".tmp-")));
            resume.send(()).unwrap();
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(failed_builds(root.path()), 0);
            assert_eq!(handle.read().graph_count(), 1);
            assert!(graph_file(root.path()).exists());
            assert!(!indexes(root.path()).iter().any(|n| n.contains(".tmp-")));
            db.close();
        }

        /// 段仍是当前段时写临时文件失败是真故障：照常报告并按退避重试，恢复后重建成功。
        #[test]
        fn a_write_failure_of_a_current_segment_is_reported_and_retried() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let resume = rebuild_paused_at(&db, root.path(), &handle, GraphPausePoint::Write);
            let dir = root
                .path()
                .join("collections/c/partitions/_default/indexes");
            let aside = root.path().join("indexes-aside");
            std::fs::rename(&dir, &aside).unwrap();
            std::fs::write(&dir, b"not a directory").unwrap();
            let (paused, again) = pause_next_publish_at(root.path(), GraphPausePoint::Prepare);
            resume.send(()).unwrap();
            paused.recv_timeout(BUILD_WAIT).unwrap();
            assert_eq!(failed_builds(root.path()), 1);
            std::fs::remove_file(&dir).unwrap();
            std::fs::rename(&aside, &dir).unwrap();
            again.send(()).unwrap();
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 1);
            assert!(graph_file(root.path()).exists());
            db.close();
        }

        #[test]
        fn drop_index_while_a_build_waits_to_publish_leaves_no_graph() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let resume = rebuild_paused(&db, root.path(), &handle);
            handle.write().release();
            db.drop_index("", "c", "v", "").unwrap();
            resume.send(()).unwrap();
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 0);
            assert!(
                !indexes(root.path()).iter().any(|n| n.contains(".mlrs")),
                "{:?}",
                indexes(root.path())
            );
            db.close();
        }

        #[test]
        fn release_while_a_build_waits_to_publish_discards_it() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let resume = rebuild_paused(&db, root.path(), &handle);
            handle.write().release();
            resume.send(()).unwrap();
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 0);
            assert!(
                !indexes(root.path()).iter().any(|n| n.contains(".mlrs")),
                "{:?}",
                indexes(root.path())
            );
            db.close();
        }

        /// drop、清空与改名要取独占许可，等发布结束才执行；之后旧图不会出现在新目录里。
        #[test]
        fn namespace_changes_wait_for_the_publish_and_never_resurrect_a_graph() {
            for op in ["drop", "truncate", "rename"] {
                let root = tempfile::tempdir().unwrap();
                let db = test_db(root.path());
                let handle = hnsw_collection(&db);
                let resume = rebuild_paused(&db, root.path(), &handle);
                // 停在发布前的段槽位为空，这里拿到的是同一轮的任务；操作完成后它们都应已取消。
                let tasks = handle.read().graph_tasks(&Arc::downgrade(&handle));
                assert!(!tasks.is_empty() && !tasks.iter().any(|t| t.cancelled()));
                drop(handle);
                let worker = {
                    let db = Arc::clone(&db);
                    std::thread::spawn(move || match op {
                        "drop" => db.drop_collection("", "c"),
                        "truncate" => db.truncate_collection("", "c"),
                        _ => db.rename_collection("", "c", "d", ""),
                    })
                };
                std::thread::sleep(Duration::from_millis(200));
                assert!(
                    !worker.is_finished(),
                    "{op} must wait for the shared permit"
                );
                resume.send(()).unwrap();
                worker.join().unwrap().unwrap();
                assert!(tasks.iter().all(|t| t.cancelled()), "{op}");
                db.wait_graph_builds(BUILD_WAIT).unwrap();
                match op {
                    "drop" => assert!(!root.path().join("collections/c").exists()),
                    "truncate" => {
                        assert!(
                            !indexes(root.path()).iter().any(|n| n.contains(".mlrs")),
                            "{op}"
                        )
                    }
                    _ => {
                        let dir = root
                            .path()
                            .join("collections/d/partitions/_default/indexes");
                        let names: Vec<_> = std::fs::read_dir(&dir)
                            .unwrap()
                            .map(|e| e.unwrap().file_name().into_string().unwrap())
                            .collect();
                        assert!(!names.iter().any(|n| n.contains(".tmp-")), "{names:?}");
                        assert!(!root.path().join("collections/c").exists());
                    }
                }
                db.close();
            }
        }

        #[test]
        fn blocked_database_writes_keep_the_graph_in_memory_only() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            handle.write().release();
            std::fs::remove_file(graph_file(root.path())).unwrap();
            *db.write_gate.write() = true;
            db.load_collection(&handle).unwrap();
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 1);
            assert!(!indexes(root.path()).iter().any(|n| n.contains(".mlrs")));
            *db.write_gate.write() = false;
            db.close();
        }

        #[test]
        fn compaction_replaces_the_graphs_of_merged_segments() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            for round in 1..4 {
                let start = (round * ROWS) as i64;
                let ids: Vec<i64> = (start..start + ROWS as i64).collect();
                let values: Vec<f32> = ids
                    .iter()
                    .flat_map(|&i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
                    .collect();
                db.insert(
                    "",
                    "c",
                    InsertBatch {
                        num_rows: ROWS,
                        columns: vec![
                            ("id".into(), InputValues::Int(ids)),
                            ("v".into(), InputValues::FloatVector { dim: 2, values }),
                        ],
                    },
                )
                .unwrap();
                db.flush_collection("", "c").unwrap();
            }
            let data_dir = root.path().join("collections/c/partitions/_default/data");
            let deadline = std::time::Instant::now() + BUILD_WAIT;
            loop {
                db.schedule_graphs(&handle);
                db.wait_graph_builds(BUILD_WAIT).unwrap();
                let data: Vec<String> = std::fs::read_dir(&data_dir)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect();
                let graphs: Vec<String> = indexes(root.path())
                    .into_iter()
                    .filter(|n| n.ends_with(".mlrs"))
                    .collect();
                if data.len() == 1 && graphs.len() == 1 {
                    let stem = data[0].trim_end_matches(".parquet");
                    assert!(
                        graphs[0].starts_with(&format!("{stem}.")),
                        "{graphs:?} vs {data:?}"
                    );
                    assert_eq!(handle.read().graph_count(), 1);
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "data {data:?} graphs {graphs:?}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            db.close();
        }

        #[test]
        fn close_waits_for_the_builders_before_unlocking() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            handle.write().release();
            // 删掉图文件，load 后排队重建；不等它完成就关闭。
            std::fs::remove_file(graph_file(root.path())).unwrap();
            db.load_collection(&handle).unwrap();
            drop(handle);
            db.close();
            drop(db);
            // LOCK 已释放，且没有残留的临时文件。
            let reopened = DataDir::open(root.path()).unwrap();
            drop(reopened);
            assert!(!indexes(root.path()).iter().any(|n| n.contains(".tmp-")));
        }

        fn high_dim_schema(dim: usize) -> CollectionSchema {
            let mut id = FieldSchema::new("id", DataType::Int64);
            id.is_primary = true;
            let mut v = FieldSchema::new("v", DataType::FloatVector);
            v.dim = Some(dim as i64);
            CollectionSchema {
                functions: Vec::new(),
                fields: vec![id, v],
                enable_dynamic_field: false,
                properties: vec![],
            }
        }

        fn prng_vectors(rows: usize, dim: usize, mut seed: u64) -> Vec<f32> {
            let mut out = Vec::with_capacity(rows * dim);
            for _ in 0..(rows * dim) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                out.push(((seed >> 40) as f32) / ((1u64 << 24) as f32));
            }
            out
        }

        fn search_vec(
            handle: &CollectionHandle,
            db: &Db,
            q: Vec<f32>,
            limit: usize,
            ef: Option<&str>,
        ) -> Vec<(i64, u32)> {
            let mut params = serde_json::Map::new();
            if let Some(ef) = ef {
                params.insert("ef".into(), serde_json::Value::String(ef.into()));
            }
            let req = crate::collection::SearchRequest {
                anns_field: None,
                vectors: crate::collection::QueryVectors::Dense(vec![q]),
                metric_type: Some("L2".into()),
                limit,
                offset: 0,
                output_fields: vec![],
                params,
                negative_top_k: false,
            };
            let hits = handle
                .read()
                .search(req, db.compute())
                .unwrap()
                .hits
                .remove(0);
            hits.rows
                .pks
                .iter()
                .zip(&hits.scores)
                .map(|(pk, s)| match pk {
                    Pk::Int64(i) => (*i, s.to_bits()),
                    _ => unreachable!(),
                })
                .collect()
        }

        /// 0053：AUTOINDEX 与显式 HNSW 产出逐字节相同的图文件、重开同步读入不重建、走图检索与 HNSW 逐条一致，
        /// 且在 16 维小 ef 下与 FLAT 存在确定性近似差异（免疫全局计数器并发干扰）。
        #[test]
        fn autoindex_builds_reopens_and_searches_with_graph_matching_hnsw() {
            const DIM: usize = 16;
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let values = prng_vectors(ROWS, DIM, 0x9e37_79b9_7f4a_7c15);
            let ids: Vec<i64> = (0..ROWS as i64).collect();
            for (name, kind) in [
                ("auto_c", "AUTOINDEX"),
                ("hnsw_c", "HNSW"),
                ("flat_c", "FLAT"),
            ] {
                db.create_collection("", name, high_dim_schema(DIM))
                    .unwrap();
                db.create_index(
                    "",
                    name,
                    "v",
                    IndexRequest {
                        index_type: kind.into(),
                        metric_type: Some("L2".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
                db.insert(
                    "",
                    name,
                    InsertBatch {
                        num_rows: ROWS,
                        columns: vec![
                            ("id".into(), InputValues::Int(ids.clone())),
                            (
                                "v".into(),
                                InputValues::FloatVector {
                                    dim: DIM,
                                    values: values.clone(),
                                },
                            ),
                        ],
                    },
                )
                .unwrap();
                db.flush_collection("", name).unwrap();
                let handle = db.collection("", name).unwrap();
                db.schedule_graphs(&handle);
            }
            db.wait_graph_builds(BUILD_WAIT).unwrap();

            let auto_h = db.collection("", "auto_c").unwrap();
            let hnsw_h = db.collection("", "hnsw_c").unwrap();
            let flat_h = db.collection("", "flat_c").unwrap();
            assert_eq!(auto_h.read().graph_count(), 1);
            assert_eq!(hnsw_h.read().graph_count(), 1);
            assert_eq!(flat_h.read().graph_count(), 0);

            let read_mlrs = |col: &str| {
                let dir = root
                    .path()
                    .join(format!("collections/{col}/partitions/_default/indexes"));
                let mut found: Vec<_> = std::fs::read_dir(&dir)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|n| n.ends_with(".v.hnsw.mlrs"))
                    })
                    .collect();
                found.sort();
                assert_eq!(found.len(), 1, "{col}: {found:?}");
                (found[0].clone(), std::fs::read(&found[0]).unwrap())
            };
            let (auto_path, auto_bytes) = read_mlrs("auto_c");
            let (_, hnsw_bytes) = read_mlrs("hnsw_c");
            assert_eq!(auto_bytes, hnsw_bytes);

            // 10,000 行 > 800 * ef (ef=4 → 3,200)，检索走图。
            let query_vals = prng_vectors(40, DIM, 0xbf58_476d_1ce4_e5b9);
            let mut differed_from_flat = 0usize;
            for q in query_vals.as_chunks::<DIM>().0 {
                let auto_hits = search_vec(&auto_h, &db, q.to_vec(), 4, Some("4"));
                let hnsw_hits = search_vec(&hnsw_h, &db, q.to_vec(), 4, Some("4"));
                let flat_hits = search_vec(&flat_h, &db, q.to_vec(), 4, None);
                assert_eq!(auto_hits, hnsw_hits);
                for (pk, bits) in &auto_hits {
                    if let Some((_, want)) = flat_hits.iter().find(|(p, _)| p == pk) {
                        assert_eq!(bits, want);
                    }
                }
                if auto_hits != flat_hits {
                    differed_from_flat += 1;
                }
            }
            assert!(
                differed_from_flat > 0,
                "16-dim ef=4 HNSW search must exhibit approximate difference from FLAT"
            );

            drop((auto_h, hnsw_h, flat_h));
            db.close();
            drop(db);

            // 重开后 load 同步读入已有 .hnsw.mlrs，不重写。
            let db = test_db(root.path());
            let auto_h = db.collection("", "auto_c").unwrap();
            auto_h.write().release();
            db.load_collection(&auto_h).unwrap();
            assert_eq!(auto_h.read().graph_count(), 1);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(std::fs::read(&auto_path).unwrap(), auto_bytes);
            db.close();
        }

        /// 0053：AUTOINDEX 透传 M / efConstruction 参数；非法参数时跳过建图回退 FLAT 且不报错。
        #[test]
        fn autoindex_forwards_params_and_falls_back_on_invalid_params() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let ids: Vec<i64> = (0..ROWS as i64).collect();
            let values: Vec<f32> = (0..ROWS)
                .flat_map(|i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
                .collect();
            let make =
                |name: &str, kind: &str, params: serde_json::Map<String, serde_json::Value>| {
                    db.create_collection("", name, basic_schema()).unwrap();
                    db.create_index(
                        "",
                        name,
                        "v",
                        IndexRequest {
                            index_type: kind.into(),
                            metric_type: Some("L2".into()),
                            params,
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    db.insert(
                        "",
                        name,
                        InsertBatch {
                            num_rows: ROWS,
                            columns: vec![
                                ("id".into(), InputValues::Int(ids.clone())),
                                (
                                    "v".into(),
                                    InputValues::FloatVector {
                                        dim: 2,
                                        values: values.clone(),
                                    },
                                ),
                            ],
                        },
                    )
                    .unwrap();
                    db.flush_collection("", name).unwrap();
                    let handle = db.collection("", name).unwrap();
                    db.schedule_graphs(&handle);
                    handle
                };
            let custom: serde_json::Map<_, _> = [
                ("M".to_owned(), serde_json::json!(8)),
                ("efConstruction".to_owned(), serde_json::json!(40)),
            ]
            .into_iter()
            .collect();
            let invalid: serde_json::Map<_, _> = [("M".to_owned(), serde_json::json!("abc"))]
                .into_iter()
                .collect();

            let default_auto = make("default_auto", "AUTOINDEX", serde_json::Map::new());
            let custom_auto = make("custom_auto", "AUTOINDEX", custom.clone());
            let custom_hnsw = make("custom_hnsw", "HNSW", custom);
            let bad_auto = make("bad_auto", "AUTOINDEX", invalid);
            db.wait_graph_builds(BUILD_WAIT).unwrap();

            assert_eq!(default_auto.read().graph_count(), 1);
            assert_eq!(custom_auto.read().graph_count(), 1);
            assert_eq!(custom_hnsw.read().graph_count(), 1);
            assert_eq!(bad_auto.read().graph_count(), 0);

            let read_mlrs = |col: &str| {
                let dir = root
                    .path()
                    .join(format!("collections/{col}/partitions/_default/indexes"));
                let mut found: Vec<_> = match std::fs::read_dir(&dir) {
                    Ok(entries) => entries
                        .map(|e| e.unwrap().path())
                        .filter(|p| {
                            p.file_name()
                                .and_then(|s| s.to_str())
                                .is_some_and(|n| n.ends_with(".v.hnsw.mlrs"))
                        })
                        .collect(),
                    Err(_) => Vec::new(),
                };
                found.sort();
                found
            };
            assert!(read_mlrs("bad_auto").is_empty());
            let default_bytes = std::fs::read(&read_mlrs("default_auto")[0]).unwrap();
            let custom_auto_bytes = std::fs::read(&read_mlrs("custom_auto")[0]).unwrap();
            let custom_hnsw_bytes = std::fs::read(&read_mlrs("custom_hnsw")[0]).unwrap();
            assert_eq!(custom_auto_bytes, custom_hnsw_bytes);
            assert_ne!(custom_auto_bytes, default_bytes);

            // 非法参数集合仍可正常按 FLAT 检索。
            let hits = search(&bad_auto, &db, [1.0, 2.0], 5, None);
            assert_eq!(hits.len(), 5);
            db.close();
        }

        /// 0053：DropIndex(AUTOINDEX) 同时删除 3.x `.autoindex.idx` 与本实现 `.hnsw.mlrs`，
        /// 且多向量字段定向删除不误删其他 HNSW 字段的图。
        #[test]
        fn drop_index_on_autoindex_deletes_both_reference_sidecar_and_mlrs_and_isolates_fields() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let mut id = FieldSchema::new("id", DataType::Int64);
            id.is_primary = true;
            let mut v1 = FieldSchema::new("v1", DataType::FloatVector);
            v1.dim = Some(2);
            let mut v2 = FieldSchema::new("v2", DataType::FloatVector);
            v2.dim = Some(2);
            let schema = CollectionSchema {
                functions: Vec::new(),
                fields: vec![id, v1, v2],
                enable_dynamic_field: false,
                properties: vec![],
            };
            db.create_collection("", "c", schema).unwrap();
            db.create_index(
                "",
                "c",
                "v1",
                IndexRequest {
                    index_type: "AUTOINDEX".into(),
                    metric_type: Some("L2".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            db.create_index(
                "",
                "c",
                "v2",
                IndexRequest {
                    index_type: "HNSW".into(),
                    metric_type: Some("L2".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let ids: Vec<i64> = (0..ROWS as i64).collect();
            let values: Vec<f32> = (0..ROWS)
                .flat_map(|i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
                .collect();
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: ROWS,
                    columns: vec![
                        ("id".into(), InputValues::Int(ids)),
                        (
                            "v1".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: values.clone(),
                            },
                        ),
                        ("v2".into(), InputValues::FloatVector { dim: 2, values }),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", "c").unwrap();
            let handle = db.collection("", "c").unwrap();
            db.schedule_graphs(&handle);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(handle.read().graph_count(), 2);

            let idx_dir = root
                .path()
                .join("collections/c/partitions/_default/indexes");
            let v1_mlrs = idx_dir.join(
                indexes(root.path())
                    .into_iter()
                    .find(|n| n.ends_with(".v1.hnsw.mlrs"))
                    .unwrap(),
            );
            let v2_mlrs = idx_dir.join(
                indexes(root.path())
                    .into_iter()
                    .find(|n| n.ends_with(".v2.hnsw.mlrs"))
                    .unwrap(),
            );
            let stem = v1_mlrs
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .trim_end_matches(".v1.hnsw.mlrs");
            let v1_ref = idx_dir.join(format!("{stem}.v1.autoindex.idx"));
            let v2_ref = idx_dir.join(format!("{stem}.v2.hnsw.idx"));
            std::fs::write(&v1_ref, b"3x autoindex").unwrap();
            std::fs::write(&v2_ref, b"3x hnsw").unwrap();
            let v2_bytes = std::fs::read(&v2_mlrs).unwrap();

            handle.write().release();
            db.drop_index("", "c", "v1", "").unwrap();
            assert!(!v1_mlrs.exists(), "AUTOINDEX .hnsw.mlrs must be deleted");
            assert!(!v1_ref.exists(), "3.x .autoindex.idx must be deleted");
            assert!(v2_mlrs.exists(), "other field HNSW .hnsw.mlrs must survive");
            assert!(v2_ref.exists(), "other field .hnsw.idx must survive");

            // 重开后 v2 照常复用原图，不重建。
            db.load_collection(&handle).unwrap();
            assert_eq!(handle.read().graph_count(), 1);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            assert_eq!(std::fs::read(&v2_mlrs).unwrap(), v2_bytes);
            db.close();
        }

        /// 0053：磁盘残留该字段的旧 `.hnsw.mlrs`（如降级或 3.x DropIndex 后残留）时，
        /// CreateIndex(AUTOINDEX) 在提交前将其清理。
        #[test]
        fn create_index_autoindex_cleans_stale_mlrs_left_on_disk() {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            db.create_collection("", "c", basic_schema()).unwrap();
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: 2,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![1, 2])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![0.0, 1.0, 1.0, 0.0],
                            },
                        ),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", "c").unwrap();
            let handle = db.collection("", "c").unwrap();
            handle.write().release();

            let data_dir = root.path().join("collections/c/partitions/_default/data");
            let data_file = std::fs::read_dir(&data_dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .file_name()
                .into_string()
                .unwrap();
            let stem = data_file.trim_end_matches(".parquet");
            let idx_dir = root
                .path()
                .join("collections/c/partitions/_default/indexes");
            std::fs::create_dir_all(&idx_dir).unwrap();
            let stale = idx_dir.join(format!("{stem}.v.hnsw.mlrs"));
            std::fs::write(&stale, b"stale graph left after downgrade").unwrap();

            db.create_index(
                "",
                "c",
                "v",
                IndexRequest {
                    index_type: "AUTOINDEX".into(),
                    metric_type: Some("L2".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(
                !stale.exists(),
                "CreateIndex(AUTOINDEX) must delete stale .hnsw.mlrs before commit"
            );
            db.close();
        }
    }
}
