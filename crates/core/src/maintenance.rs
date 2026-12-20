//! 每个 Db 的维护队列：单线程、按句柄计数，正常关闭时排空（0010）；一次触发消费一轮，线程不持有常驻 Db 强引用。
//! 另有不计数的回收标记：一轮只重写一个大量删除的文件，直到没有候选（0056）。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::db::{CollectionHandle, Db};
use crate::error::{EngineError, Result};
use crate::lock_order::Mutex as OrderedMutex;

#[cfg(feature = "fault-injection")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionPausePoint {
    BeforePrepare,
    BeforeCommit,
    AfterReplace,
    /// 回收发布之后、移除完一批删除记录且已放开状态写锁时。
    BetweenForgetBatches,
}

#[cfg(feature = "fault-injection")]
#[derive(Debug, Clone, Copy)]
pub enum CompactionFault {
    PreparePanic,
    BeforeReplacePanic,
    AfterReplacePanic,
    DirectorySyncIo,
    PublishPanic,
    CleanupPanic,
    ExitBeforeReplace,
    ExitAfterReplace,
}

#[cfg(feature = "fault-injection")]
thread_local! { static FAIL_START: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
#[cfg(feature = "fault-injection")]
pub fn inject_start_failure_once() {
    FAIL_START.with(|v| v.set(true));
}

#[cfg(feature = "fault-injection")]
type PauseHook = (
    CompactionPausePoint,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

#[derive(Debug, Clone, Default)]
pub struct MaintenanceReport {
    #[cfg(feature = "fault-injection")]
    pub accepted: u64,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub last_input_rows: usize,
    pub max_round_seconds: f64,
    pub last_failure: Option<String>,
    /// 回收（0056）重写的文件数与失败的轮数，不计入上面的触发计数。
    pub reclaimed: u64,
    pub reclaim_failed: u64,
}

#[derive(Debug, Default)]
struct Progress {
    report: MaintenanceReport,
    #[cfg(feature = "fault-injection")]
    waiters: std::collections::BTreeMap<u64, (u64, Option<MaintenanceReport>)>,
    #[cfg(feature = "fault-injection")]
    next_waiter: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Status {
    accepted: AtomicU64,
    report: Mutex<Progress>,
    finished: Condvar,
    /// 「欠一次回收检查」：上次检查时门闩不满足，由解除门闩的前台操作补上（0056）。只在 flush 锁内读写。
    pub(crate) reclaim_owed: AtomicBool,
    /// 已报告过文件名不覆盖内容的文件，每次打开只报一次。
    pub(crate) reclaim_skipped: Mutex<std::collections::HashSet<(String, String)>>,
}

/// 一轮维护没有正常做完的原因。现有错误对关闭、删除与目录变更都给出 `Closed`，回收的重新排队要区分它们。
#[derive(Debug)]
pub(crate) enum Stop {
    Closing,
    Deleted,
    /// 为等待独占许可的目录变更让路。
    Namespace,
    Failed(EngineError),
}

impl From<EngineError> for Stop {
    fn from(error: EngineError) -> Self {
        match error {
            // 取消都在判定处直接给出原因；经 `?` 传来的 `Closed` 只来自集合已删除的检查。
            EngineError::Closed => Self::Deleted,
            error => Self::Failed(error),
        }
    }
}

impl Stop {
    fn into_error(self) -> EngineError {
        match self {
            Self::Failed(error) => error,
            _ => EngineError::Closed,
        }
    }
}

/// 一轮回收的结果。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reclaimed {
    /// 没有候选，或门闩不满足（已记下欠一次检查）。
    Nothing,
    File {
        input_rows: usize,
    },
}

impl Status {
    fn reclaim_complete(&self, result: &std::result::Result<Reclaimed, Stop>) {
        let mut progress = self.report.lock();
        match result {
            Ok(Reclaimed::File { .. }) => progress.report.reclaimed += 1,
            Err(Stop::Failed(error)) => {
                progress.report.reclaim_failed += 1;
                progress.report.last_failure = Some(error.to_string());
            }
            _ => {}
        }
    }

    #[cfg(feature = "fault-injection")]
    pub(crate) fn report(&self) -> MaintenanceReport {
        self.report.lock().report.clone()
    }

    fn complete(&self, result: Result<usize>, elapsed: Duration) {
        let mut progress = self.report.lock();
        let report = &mut progress.report;
        report.completed += 1;
        match result {
            Ok(rows) if rows > 0 => {
                report.last_input_rows = rows;
                report.max_round_seconds = report.max_round_seconds.max(elapsed.as_secs_f64());
            }
            Ok(_) => {}
            Err(EngineError::Closed) => report.cancelled += 1,
            Err(error) => {
                report.failed += 1;
                report.last_failure = Some(error.to_string());
            }
        }
        #[cfg(feature = "fault-injection")]
        if !progress.waiters.is_empty() {
            let snapshot = progress.report.clone();
            for (boundary, done) in progress.waiters.values_mut() {
                if *boundary == snapshot.completed {
                    let mut at_boundary = snapshot.clone();
                    at_boundary.accepted = *boundary;
                    *done = Some(at_boundary);
                }
            }
        }
        self.finished.notify_all();
    }

    #[cfg(feature = "fault-injection")]
    pub(crate) fn wait(&self, timeout: Duration) -> Result<MaintenanceReport> {
        let start = Instant::now();
        let mut progress = self.report.lock();
        let target = self.accepted.load(Ordering::Acquire);
        if progress.report.completed >= target {
            let mut result = progress.report.clone();
            result.accepted = target;
            return Ok(result);
        }
        let id = progress.next_waiter;
        progress.next_waiter = id
            .checked_add(1)
            .ok_or_else(|| EngineError::Storage("maintenance waiter count exhausted".into()))?;
        progress.waiters.insert(id, (target, None));
        loop {
            if let Some((_, Some(result))) = progress.waiters.get(&id) {
                let result = result.clone();
                progress.waiters.remove(&id);
                return Ok(result);
            }
            let Some(remaining) = timeout.checked_sub(start.elapsed()) else {
                progress.waiters.remove(&id);
                return Err(EngineError::Storage("maintenance wait timed out".into()));
            };
            self.finished.wait_for(&mut progress, remaining);
        }
    }
}

#[derive(Debug, Default)]
struct Queue {
    order: VecDeque<usize>,
    entries: HashMap<usize, Entry>,
    stopped: bool,
    #[cfg(feature = "fault-injection")]
    running: Option<usize>,
}

/// 排队的集合。`order` 中的键与表项一一对应，每个集合至多排一次。
#[derive(Debug)]
struct Entry {
    handle: CollectionHandle,
    /// 未消费的触发数，每个触发做一轮普通合并。
    triggers: u64,
    /// 需要检查有没有回收候选。
    reclaim: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Round {
    Compact,
    Reclaim,
}

impl Queue {
    /// 取出下一轮；同一集合先消耗触发，再做回收。还有剩余的集合放回队尾。
    #[allow(clippy::expect_used)] // order 与 entries 在同一叶子锁内一起插入/回收。
    fn next(&mut self) -> Option<(CollectionHandle, Round)> {
        let key = self.order.pop_front()?;
        let entry = self
            .entries
            .get_mut(&key)
            .expect("queued maintenance entry exists");
        let round = if entry.triggers > 0 {
            entry.triggers -= 1;
            Round::Compact
        } else {
            entry.reclaim = false;
            Round::Reclaim
        };
        let handle = Arc::clone(&entry.handle);
        if entry.triggers > 0 || entry.reclaim {
            self.order.push_back(key);
        } else {
            self.entries.remove(&key);
        }
        #[cfg(feature = "fault-injection")]
        {
            self.running = Some(key);
        }
        Some((handle, round))
    }

    fn entry(&mut self, handle: &CollectionHandle) -> &mut Entry {
        let key = Arc::as_ptr(handle) as usize;
        let order = &mut self.order;
        self.entries.entry(key).or_insert_with(|| {
            order.push_back(key);
            Entry {
                handle: Arc::clone(handle),
                triggers: 0,
                reclaim: false,
            }
        })
    }
}

#[derive(Debug)]
pub(crate) struct Maintenance {
    queue: OrderedMutex<Queue, 6>,
    thread: OnceLock<Thread>,
    join: Mutex<Option<JoinHandle<()>>>,
    pub abort: AtomicBool,
    pub diagnostics: bool,
    pub policy: Mutex<crate::storage::reclaim::Policy>,
    #[cfg(feature = "fault-injection")]
    pub pause: Mutex<Option<PauseHook>>,
    #[cfg(feature = "fault-injection")]
    pub fault: Mutex<Option<CompactionFault>>,
    #[cfg(feature = "fault-injection")]
    pub trace: Mutex<Option<std::sync::mpsc::Sender<Vec<crate::storage::fs_commit::FsEvent>>>>,
}

impl Maintenance {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: OrderedMutex::new(Queue::default()),
            thread: OnceLock::new(),
            join: Mutex::new(None),
            abort: AtomicBool::new(false),
            diagnostics: std::env::var_os("MILVUS_LITE_COMPACTION_DIAGNOSTICS")
                .is_some_and(|value| value == "1"),
            policy: Mutex::default(),
            #[cfg(feature = "fault-injection")]
            pause: Mutex::new(None),
            #[cfg(feature = "fault-injection")]
            fault: Mutex::new(None),
            #[cfg(feature = "fault-injection")]
            trace: Mutex::new(None),
        })
    }

    pub fn start(self: &Arc<Self>, owner: Weak<Db>) -> Result<()> {
        #[cfg(feature = "fault-injection")]
        if FAIL_START.with(|v| v.replace(false)) {
            return Err(EngineError::Storage(
                "injected maintenance start failure".into(),
            ));
        }
        let maintenance = Arc::clone(self);
        // 不用 std 通道：macOS 上它的等待复用调用线程的 libdispatch parker，fork 子进程可能继承失效对象。
        // 也不用 parking_lot：它的等待者登记在进程级停车表里，fork 后留下残留节点（见 graph_build 的说明）。
        let ready = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let started = Arc::clone(&ready);
        let worker = std::thread::Builder::new()
            .name("milvus-lite-maintenance".into())
            .spawn(move || {
                *ready
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                ready.1.notify_all();
                loop {
                    let next = {
                        let mut queue = maintenance.queue.lock();
                        #[cfg(feature = "fault-injection")]
                        {
                            queue.running = None;
                        }
                        let next = queue.next();
                        if next.is_none() && queue.stopped {
                            break;
                        }
                        next
                    };
                    let Some((handle, round)) = next else {
                        std::thread::park();
                        continue;
                    };
                    let status = handle
                        .read()
                        .persistent()
                        .map(|p| Arc::clone(&p.maintenance_status));
                    let start = Instant::now();
                    #[cfg(feature = "fault-injection")]
                    let trace = maintenance.trace.lock().take();
                    #[cfg(feature = "fault-injection")]
                    if trace.is_some() {
                        crate::storage::fs_commit::begin_fs_trace();
                    }
                    let mut reclaimed = false;
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let db = owner.upgrade().ok_or(Stop::Closing)?;
                        if maintenance.abort.load(Ordering::Acquire) {
                            return Err(Stop::Closing);
                        }
                        let (result, again) = match round {
                            Round::Compact => {
                                let result = db.compact_handle(&handle);
                                let again = match &result {
                                    Ok(_) => db.reclaim_probe(&handle),
                                    // 普通合并不补做，只补回收检查：否则打开时恰好与建集合并发的集合
                                    // 会一直不回收。
                                    Err(Stop::Namespace) => Ok(true),
                                    Err(_) => Ok(false),
                                };
                                (result, again)
                            }
                            Round::Reclaim => {
                                let result = db.reclaim_handle(&handle);
                                if let Some(status) = &status {
                                    status.reclaim_complete(&result);
                                }
                                reclaimed = matches!(result, Ok(Reclaimed::File { .. }));
                                let again = match &result {
                                    Ok(Reclaimed::File { .. }) => db.reclaim_probe(&handle),
                                    Err(Stop::Namespace) => Ok(true),
                                    _ => Ok(false),
                                };
                                // 全部候选处理完才收缩，避免逐个文件反复重排；最后一轮没有重写文件时也要，粗查会把
                                // upsert 的旧版本算作候选。与发布分开取锁，不拉长发布写锁；只改内存表的容量，
                                // 不需要写入闸门。
                                if matches!(again, Ok(false))
                                    && !db.is_closing()
                                    && handle.read().has_sparse_indexes()
                                {
                                    let mut collection = handle.write();
                                    let held = Instant::now();
                                    collection.shrink_sparse_indexes();
                                    drop(collection);
                                    if maintenance.diagnostics {
                                        eprintln!(
                                            "reclaim shrink: write_lock_seconds={:.6}",
                                            held.elapsed().as_secs_f64()
                                        );
                                    }
                                }
                                let rows = result.map(|outcome| match outcome {
                                    Reclaimed::File { input_rows } => input_rows,
                                    Reclaimed::Nothing => 0,
                                });
                                (rows, again)
                            }
                        };
                        // 还要回收时先不建图：马上会被替换的文件不值得建；其余结局都排建图，不因回收失败而漏掉。
                        // flush、打开与 compaction 都会排一轮维护，新的已提交段在这之后排队建图（0041）。
                        // compaction 失败时 flush 已提交的段照样排队：错误照常上报，不让新段等到下一次 flush。
                        if !(*again.as_ref().unwrap_or(&false) && maintenance.mark_reclaim(&handle))
                        {
                            db.schedule_graphs(&handle);
                        }
                        match again {
                            Err(error) if result.is_ok() => Err(Stop::from(error)),
                            _ => result,
                        }
                    }))
                    .unwrap_or_else(|payload| {
                        Err(Stop::Failed(EngineError::Storage(format!(
                            "maintenance worker panicked: {}",
                            crate::error::panic_description(payload.as_ref())
                        ))))
                    })
                    .map_err(Stop::into_error);
                    let release = !matches!(result, Err(EngineError::Closed));
                    if let Err(error) = &result
                        && !matches!(error, EngineError::Closed)
                    {
                        eprintln!("background maintenance failed: {error}");
                        if let Some(db) = owner.upgrade() {
                            db.record_maintenance_shutdown_failure();
                        }
                    }
                    let elapsed = start.elapsed();
                    #[cfg(feature = "fault-injection")]
                    if let Some(trace) = trace
                        && trace
                            .send(crate::storage::fs_commit::finish_fs_trace())
                            .is_err()
                    {
                        eprintln!("maintenance trace receiver disconnected");
                    }
                    if maintenance.diagnostics
                        && let Ok(rows) = &result
                        && *rows > 0
                    {
                        let kind = match round {
                            Round::Compact => "compaction",
                            Round::Reclaim => "reclaim",
                        };
                        eprintln!(
                            "{kind} completed: input_rows={rows} elapsed_seconds={:.6}",
                            elapsed.as_secs_f64()
                        );
                    }
                    if round == Round::Compact
                        && let Some(status) = status
                    {
                        status.complete(result, elapsed);
                    }
                    // flush 与打开集合都会排一轮维护，这里是它们释放临时内存之后唯一的后台时机。
                    // 队列排空后才交还一次：多个集合同时打开时不逐个重复，关闭排空时进程即将释放全部内存。
                    // 回收例外：连续回收期间队列一直不空，旧文件的内存会累积到最后，所以每重写一个文件交还一次。
                    let due = {
                        let queue = maintenance.queue.lock();
                        (queue.order.is_empty() || reclaimed) && !queue.stopped
                    };
                    if release && due {
                        crate::allocator::release_free_memory();
                    }
                }
            })
            .map_err(|e| EngineError::Storage(format!("cannot start maintenance worker: {e}")))?;
        self.thread
            .set(worker.thread().clone())
            .map_err(|_| EngineError::Storage("maintenance worker already started".into()))?;
        *self.join.lock() = Some(worker);
        // 持锁区段只是读写一个 bool，锁中毒时取回内部值继续使用。
        let mut awake = started
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !*awake {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| {
                    EngineError::Storage("maintenance worker readiness timed out".into())
                })?;
            awake = started
                .1
                .wait_timeout(awake, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        Ok(())
    }

    pub fn enqueue(&self, handle: &CollectionHandle) -> Result<()> {
        let status = handle
            .read()
            .persistent()
            .map(|p| Arc::clone(&p.maintenance_status))
            .ok_or_else(|| EngineError::Storage("persistent state missing".into()))?;
        let mut queue = self.queue.lock();
        if queue.stopped {
            return Err(EngineError::Closed);
        }
        status
            .accepted
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
            .map_err(|_| EngineError::Storage("maintenance trigger count exhausted".into()))?;
        // 每个集合的触发数不超过刚才校验过的累计数。
        queue.entry(handle).triggers += 1;
        drop(queue);
        self.wake();
        Ok(())
    }

    /// 置回收标记并排队，不增加触发计数。队列已停止或已要求放弃时不置，返回假：否则标记会被反复放回，
    /// 队列排不空，等待维护线程退出的一方一直卡住。
    pub fn mark_reclaim(&self, handle: &CollectionHandle) -> bool {
        let mut queue = self.queue.lock();
        if queue.stopped || self.abort.load(Ordering::Acquire) {
            return false;
        }
        queue.entry(handle).reclaim = true;
        drop(queue);
        self.wake();
        true
    }

    fn wake(&self) {
        if let Some(thread) = self.thread.get() {
            thread.unpark();
        }
    }

    /// 等到这个集合既不在队列中、也不在执行。
    #[cfg(feature = "fault-injection")]
    pub(crate) fn wait_idle(&self, handle: &CollectionHandle, timeout: Duration) -> Result<()> {
        let key = Arc::as_ptr(handle) as usize;
        let deadline = Instant::now() + timeout;
        loop {
            {
                let queue = self.queue.lock();
                if !queue.entries.contains_key(&key) && queue.running != Some(key) {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                return Err(EngineError::Storage("reclaim wait timed out".into()));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn stop(&self, drain: bool) -> bool {
        if !drain {
            self.abort.store(true, Ordering::Release);
        }
        self.queue.lock().stopped = true;
        if let Some(thread) = self.thread.get() {
            thread.unpark();
        }
        let worker = self.join.lock().take();
        if let Some(worker) = worker
            && worker.thread().id() != std::thread::current().id()
            && let Err(payload) = worker.join()
        {
            eprintln!(
                "maintenance thread terminated: {}",
                crate::error::panic_description(payload.as_ref())
            );
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 触发与回收标记共用一个队列位置：先消耗触发，标记最后取出，取空后表项与排队位置一起消失。
    #[test]
    fn triggers_and_the_reclaim_mark_share_one_queue_slot() {
        let handle = |name: &str| {
            let schema = crate::schema::CollectionSchema {
                functions: Vec::new(),
                fields: vec![
                    crate::schema::FieldSchema {
                        is_primary: true,
                        ..crate::schema::FieldSchema::new("id", crate::schema::DataType::Int64)
                    },
                    crate::schema::FieldSchema {
                        dim: Some(2),
                        ..crate::schema::FieldSchema::new("v", crate::schema::DataType::FloatVector)
                    },
                ],
                enable_dynamic_field: false,
                properties: Vec::new(),
            };
            Arc::new(crate::lock_order::RwLock::new(
                crate::collection::Collection::new(name, schema).unwrap(),
            ))
        };
        let (a, b) = (handle("a"), handle("b"));
        let mut queue = Queue::default();
        queue.entry(&a).reclaim = true;
        queue.entry(&b).triggers += 1;
        queue.entry(&a).triggers += 2;
        queue.entry(&a).reclaim = true;
        assert_eq!(queue.order.len(), 2);
        let mut rounds = Vec::new();
        while let Some((handle, round)) = queue.next() {
            rounds.push((Arc::ptr_eq(&handle, &a), round));
            assert_eq!(queue.order.len(), queue.entries.len());
        }
        assert_eq!(
            rounds,
            [
                (true, Round::Compact),
                (false, Round::Compact),
                (true, Round::Compact),
                (true, Round::Reclaim),
            ]
        );
        assert!(queue.entries.is_empty());

        // 停止或放弃之后不再置标记，否则队列永远排不空。
        let maintenance = Maintenance::new();
        assert!(maintenance.mark_reclaim(&a));
        maintenance.abort.store(true, Ordering::Release);
        assert!(!maintenance.mark_reclaim(&b));
        maintenance.abort.store(false, Ordering::Release);
        maintenance.stop(true);
        assert!(!maintenance.mark_reclaim(&b));
        assert_eq!(maintenance.queue.lock().entries.len(), 1);
    }

    #[test]
    fn joining_a_failed_worker_reports_failure_to_storage_close() {
        let maintenance = Maintenance::new();
        *maintenance.join.lock() = Some(std::thread::spawn(|| panic!("failed worker")));
        assert!(!maintenance.stop(true));
        assert!(maintenance.stop(true));
    }
}
