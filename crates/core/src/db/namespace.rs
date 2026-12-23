//! 集合命名空间与属性变更：集合属性、清空（truncate）、改名（rename）的意图提交协议，以及别名管理（0023）。

use super::*;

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

pub(super) fn truncate_cleanup_fault(step: truncate_intent::Step) -> std::io::Result<()> {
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
pub(super) enum RenameFailure {
    /// 文件替换之前失败或无法判定：改名未完成，可重试。
    Pending(String),
    /// 文件已替换、所在目录同步未确认。
    Unconfirmed(String),
}

impl RenameFailure {
    pub(super) fn reason(self) -> String {
        match self {
            Self::Pending(reason) | Self::Unconfirmed(reason) => reason,
        }
    }
}

pub(super) fn truncate_cleanup_pending(handle: &CollectionHandle) -> bool {
    handle
        .read()
        .persistent()
        .is_some_and(|p| p.truncate_cleanup.is_some())
}

impl Db {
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
    pub(super) fn retry_truncate_cleanup_exclusive(&self, key: &CollectionKey) -> Result<()> {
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
    pub(super) fn retry_truncate_cleanup_locked(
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
    pub(super) fn settle_rename(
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
    pub(super) fn settle_pending_rename(
        &self,
        state: &DatabaseState,
        blocked: &mut bool,
    ) -> Result<()> {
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

    /// 别名目标与 HasCollection 按精确名字且带 `schema.json` 判定（0023 名字与文件系统）；非法名字视为不存在。
    pub(super) fn alias_target_exists(&self, state: &DatabaseState, name: &str) -> Result<bool> {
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
