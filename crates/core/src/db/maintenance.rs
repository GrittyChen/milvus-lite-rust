//! 后台维护、compaction、空间回收与 HNSW 后台建图发布的数据库侧协调逻辑。

use super::*;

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

/// 测试用：发布图的暂停点。
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum GraphPausePoint {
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
pub(super) static GRAPH_PAUSE: std::sync::Mutex<Vec<GraphPause>> =
    std::sync::Mutex::new(Vec::new());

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
pub(super) static GRAPH_PANIC: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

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

impl Db {
    /// 上次回收检查被门闩挡住、现在门闩已解除时补一次检查。调用方持 flush 锁、不持状态锁。
    pub(super) fn settle_owed_reclaim(&self, handle: &CollectionHandle) {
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

    pub(super) fn schedule_maintenance(&self, handle: &CollectionHandle) {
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

    pub(super) fn cleanup_compaction_files(&self, handle: &CollectionHandle) -> Result<()> {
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
    pub fn trace_next_maintenance(&self, trace: std::sync::mpsc::Sender<Vec<fs_commit::FsEvent>>) {
        *self.maintenance.trace.lock() = Some(trace);
    }
}
