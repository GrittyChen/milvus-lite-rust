//! 每个 Db 的 HNSW 后台构建（0041 第 3、6 步）：独立线程，段内建图另起作用域线程，都不占维护线程与计算池；
//! 任务只持弱引用，构建全程不持锁，发布交给 [`Db::publish_graph`]（许可 → flush 锁 → 状态读锁，与 compaction
//! 相同）。失败按退避重新排队。

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::collection::{CHUNK_ROWS, ChunkData, Collection};
use crate::data::ColumnData;
use crate::db::Db;
use crate::error::{EngineError, Result};
use crate::hnsw::{Graph, Params, Vectors};
use crate::index::Metric;
use crate::lock_order::RwLock;

/// 行数低于此值的段不建图，走 FLAT（0041「据此确定的取值」：1 万行 FLAT 约 0.3 ms，建图约 1 s）。
pub(crate) const MIN_GRAPH_ROWS: usize = 10_000;

const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(60);

/// 为一个已提交段的一个 HNSW 字段建图所需的全部信息。块与 collection 都只持弱引用：排队期间段被 compaction
/// 替换或 collection 被释放时，内存随之释放，任务开始时发现取不到就跳过。
pub(crate) struct GraphTask {
    pub collection: Weak<RwLock<Collection, 5>>,
    /// 段内各块（段内起始行号，块数据），按起点升序；图挂在第一块上。
    pub chunks: Vec<(usize, Weak<ChunkData>)>,
    pub epoch: Arc<AtomicU64>,
    pub seen: u64,
    pub field_pos: usize,
    pub field_name: String,
    pub metric: Metric,
    pub dim: usize,
    pub norm_stride: usize,
    pub norm_offset: usize,
    pub params: Params,
    /// 段所在分区的 `indexes/` 目录与段数据文件。
    pub indexes_dir: PathBuf,
    pub segment_path: PathBuf,
    pub(crate) attempts: u32,
    pub(crate) not_before: Option<Instant>,
}

/// 队列的去重键：（collection 实例的代号计数器地址，段数据文件，字段，代号）。计数器随任务存活，地址不会被
/// 另一个 collection 实例复用；含代号，release 之后 load 排的新一轮任务不会被上一轮仍在排队的任务挡掉。
type TaskKey = (usize, PathBuf, usize, u64);

impl GraphTask {
    fn key(&self) -> TaskKey {
        (
            Arc::as_ptr(&self.epoch) as usize,
            self.segment_path.clone(),
            self.field_pos,
            self.seen,
        )
    }

    /// 段内全部块都还在时返回它们；任何一块已释放（段被替换）返回 None。
    pub(crate) fn upgrade(&self) -> Option<Vec<(usize, Arc<ChunkData>)>> {
        self.chunks
            .iter()
            .map(|(start, chunk)| chunk.upgrade().map(|c| (*start, c)))
            .collect()
    }

    pub(crate) fn rows(chunks: &[(usize, Arc<ChunkData>)]) -> Result<u32> {
        let rows = chunks.last().map_or(0, |(start, c)| start + c.seqs.len());
        u32::try_from(rows).map_err(|_| EngineError::Storage("segment rows exceed u32".into()))
    }

    pub(crate) fn segment_name(&self) -> Result<&str> {
        self.segment_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| EngineError::Storage("segment file name is not UTF-8".into()))
    }

    /// `indexes/<stem>.<字段>.hnsw.mlrs`。
    pub(crate) fn graph_path(&self) -> Result<PathBuf> {
        let stem = self
            .segment_path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| EngineError::Storage("segment file stem is not UTF-8".into()))?;
        Ok(self
            .indexes_dir
            .join(format!("{stem}.{}{GRAPH_SUFFIX}", self.field_name)))
    }

    /// 层级种子由段文件名决定，同一段重开、重建得到同一张图。
    pub(crate) fn seed(&self) -> Result<u64> {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for b in self.segment_name()?.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        Ok(h)
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.epoch.load(Ordering::SeqCst) != self.seen
    }

    pub(crate) fn file_key(
        &self,
        chunks: &[(usize, Arc<ChunkData>)],
    ) -> Result<crate::hnsw::FileKey> {
        self.file_key_from(Self::seq_digest(chunks)?)
    }

    /// 段的行数与按行序的 `_seq` 摘要：只依赖内存中的块，可以在锁外计算。
    pub(crate) fn seq_digest(chunks: &[(usize, Arc<ChunkData>)]) -> Result<(u32, u64)> {
        let rows = Self::rows(chunks)?;
        let mut seqs = 0xcbf2_9ce4_8422_2325u64;
        for (_, chunk) in chunks {
            for &seq in &chunk.seqs {
                seqs = (seqs.rotate_left(5) ^ seq).wrapping_mul(0x517c_c1b7_2722_0a95);
            }
        }
        Ok((rows, seqs))
    }

    /// 由摘要与段文件当前的长度组成图文件的校验键。读段文件，调用方须确认段仍是当前段。
    pub(crate) fn file_key_from(&self, (rows, seqs): (u32, u64)) -> Result<crate::hnsw::FileKey> {
        let segment_len = std::fs::metadata(&self.segment_path)
            .map_err(|e| EngineError::Storage(format!("segment {:?}: {e}", self.segment_path)))?
            .len();
        Ok(crate::hnsw::FileKey {
            metric: self.metric,
            dim: u32::try_from(self.dim)
                .map_err(|_| EngineError::Storage("vector dim exceeds u32".into()))?,
            params: self.params,
            rows,
            segment: self.segment_name()?.to_owned(),
            segment_len,
            seqs,
        })
    }
}

/// 测试用：报告失败并排队重试的构建，记下任务的 `indexes_dir`，各用例按自己的目录过滤。
#[cfg(test)]
pub(crate) static FAILED_BUILDS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// 本实现的图文件后缀。不以 `.idx` / `.sidx` 结尾，3.x 会跳过它（0002 约束 5）。
pub(crate) const GRAPH_SUFFIX: &str = ".hnsw.mlrs";
/// 构建线程写出的临时文件：`<正式名>.tmp-<序号>`。
pub(crate) const GRAPH_TMP_MARKER: &str = ".hnsw.mlrs.tmp-";

/// 文件名是否属于本实现的图（含临时文件）。
pub(crate) fn is_graph_file(name: &str) -> bool {
    name.ends_with(GRAPH_SUFFIX) || name.contains(GRAPH_TMP_MARKER)
}

/// 在段的各块上建图，读源的整段向量与范数（0047「同源向量连续存放」）。空向量的行（nullable，0038）不进图。
/// 被取消返回 Ok(None)。`workers` 每批给出可用的线程数，不影响建出的图。
pub(crate) fn build(
    task: &GraphTask,
    chunks: &[(usize, Arc<ChunkData>)],
    stop: &AtomicBool,
    workers: &dyn Fn() -> usize,
) -> Result<Option<Graph>> {
    let mut columns = Vec::with_capacity(chunks.len());
    for (_, chunk) in chunks {
        let column = chunk
            .columns
            .get(task.field_pos)
            .ok_or_else(|| EngineError::Storage("graph field column missing".into()))?;
        let ColumnData::FloatVector { dim, .. } = column.values() else {
            return Err(EngineError::Storage(
                "graph field is not a float vector".into(),
            ));
        };
        if *dim != task.dim {
            return Err(EngineError::Storage("graph field dim changed".into()));
        }
        columns.push(column);
    }
    let not_contiguous =
        || EngineError::Storage("segment blocks do not share one contiguous vector buffer".into());
    let view = crate::collection::source_view(
        chunks.iter().map(|(start, chunk)| (*start, &**chunk)),
        task.field_pos,
        task.norm_stride,
    )
    .ok_or_else(not_contiguous)?;
    let vectors = Vectors::new(
        &view.values,
        &view.norms,
        task.dim,
        task.norm_stride,
        task.norm_offset,
    )
    .ok_or_else(not_contiguous)?;
    // source_view 已核对第 i 块从段内第 i × CHUNK_ROWS 行起。
    let present = |row: u32| {
        let row = row as usize;
        !columns[row / CHUNK_ROWS].is_null(row % CHUNK_ROWS)
    };
    let cancelled = || stop.load(Ordering::Acquire) || task.cancelled();
    #[cfg(test)]
    let workers = &|| {
        crate::db::graph_panic(task);
        workers()
    };
    let graph = Graph::build(
        task.metric,
        vectors,
        task.params,
        task.seed()?,
        &present,
        &cancelled,
        workers,
    );
    if graph.is_none() && !cancelled() {
        return Err(EngineError::Storage(
            "segment too large for an HNSW graph".into(),
        ));
    }
    Ok(graph)
}

/// 读入段已有的图文件。文件缺失、读不出或与段不匹配（[`Graph::decode`] 按段名、长度、行序号等校验）时
/// 返回 false，由调用方排队或构建；读到有效的图返回 true，并在 collection 仍可发布且槽位为空时挂到第一块上。
/// 不可发布（代号已变、块已替换、已 release）时什么也不挂：那些变化各自会排新一轮任务，此时构建出的图也会在
/// 发布时被拒。
pub(crate) fn attach_file(
    collection: &RwLock<Collection, 5>,
    task: &GraphTask,
    chunks: &[(usize, Arc<ChunkData>)],
) -> bool {
    let graph = (|| -> Option<Graph> {
        // 先读文件：新段通常还没有图文件，不必先算整段的行序号摘要。
        let bytes = std::fs::read(task.graph_path().ok()?).ok()?;
        Graph::decode(&bytes, &task.file_key(chunks).ok()?)
    })();
    let Some(graph) = graph else {
        return false;
    };
    let c = collection.read();
    if c.graph_publishable(chunks, task.seen)
        && let Some((_, first)) = chunks.first()
        && first.graphs.get(task.field_pos).is_none()
    {
        first
            .graphs
            .publish(task.field_pos, Arc::new(graph), &task.epoch, task.seen);
    }
    true
}

/// 建图期间只持有块与 collection，不持有 Db；发布时才短暂升级 Db 的弱引用。
/// `did_build` 标记本次是否实际进入过 `build(...)`（已跳过、`attach_file` 命中或提前取消时为 false）。
fn run_task(
    owner: &Weak<Db>,
    task: &GraphTask,
    stop: &AtomicBool,
    workers: &dyn Fn() -> usize,
    did_build: &mut bool,
) -> Result<()> {
    let (Some(chunks), Some(collection)) = (task.upgrade(), task.collection.upgrade()) else {
        return Ok(());
    };
    // 同一段可能被维护与 load / create_index 各排一次：已有图就不再重复构建。
    let filled = chunks
        .first()
        .is_some_and(|(_, first)| first.graphs.get(task.field_pos).is_some());
    if filled || task.cancelled() || stop.load(Ordering::Acquire) {
        return Ok(());
    }
    // 打开排的维护轮可能落在 load 置为 loaded 与读入图文件之间，此时槽位为空而磁盘上的图有效：先读文件，
    // 不把整段重建一遍。
    if attach_file(&collection, task, &chunks) {
        return Ok(());
    }
    *did_build = true;
    let Some(graph) = build(task, &chunks, stop, workers)? else {
        return Ok(());
    };
    let db = owner.upgrade().ok_or(EngineError::Closed)?;
    db.publish_graph(&collection, &chunks, task, graph)
}

#[derive(Default)]
struct State {
    queue: VecDeque<GraphTask>,
    keys: HashSet<TaskKey>,
    running: usize,
    stopped: bool,
}

/// 锁与条件变量用 std 而不用 parking_lot：建图线程大部分时间停在条件变量上，parking_lot 的等待者登记在
/// 进程级的全局停车表里，节点放在等待线程自己的线程局部存储中。进程 fork 时（0003 允许子进程为新路径启动
/// 服务），父进程停放线程的节点留在子进程的表里，而那些线程在子进程中并不存在；子进程新建的线程可能复用其栈
/// 与 TLS，队列随之损坏，子进程自己的建图线程收不到唤醒（停服时 join 挂起）或 notify 时 SIGSEGV。std 的实现
/// 把等待状态放在对象自身，不经进程级的表，子进程只用自己新建的对象。见 0003「fork」。
pub(crate) struct GraphBuilder {
    state: Mutex<State>,
    wake: Condvar,
    idle: Condvar,
    stop: AtomicBool,
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// 段内建图的线程总预算 P：可用核数的一半，限制在 1 到 16，由在建的图平分（0041 第 6 步）。
    budget: usize,
}

impl std::fmt::Debug for GraphBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GraphBuilder")
    }
}

impl GraphBuilder {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            idle: Condvar::new(),
            stop: AtomicBool::new(false),
            threads: Mutex::new(Vec::new()),
            budget: (std::thread::available_parallelism().map_or(1, usize::from) / 2).clamp(1, 16),
        })
    }

    /// 持锁区段只做队列与计数的增删、不会 panic，锁中毒时状态仍然一致，取回内部值继续使用。
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn threads(&self) -> MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.threads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 固定启动 1 条构建线程，每段独享全部段内线程预算 [`GraphBuilder::budget`]（0052 支柱 2.4，
    /// 修订 0041 第 3 步设计第 2 条）：总墙钟与跨段并发持平，首段就绪快一倍且瞬时建图内存减半。
    pub(crate) fn start(self: &Arc<Self>, owner: Weak<Db>) -> Result<()> {
        let count = 1;
        let mut threads = self.threads();
        for i in 0..count {
            let builder = Arc::clone(self);
            let owner = owner.clone();
            let handle = std::thread::Builder::new()
                .name(format!("milvus-lite-graph-{i}"))
                .spawn(move || builder.run(&owner))
                .map_err(|e| EngineError::Storage(format!("cannot start graph builder: {e}")))?;
            threads.push(handle);
        }
        Ok(())
    }

    /// 已在队列中的（块、字段）不重复排队。停止后不再接受。
    pub(crate) fn enqueue(&self, tasks: Vec<GraphTask>) {
        if tasks.is_empty() {
            return;
        }
        let mut state = self.state();
        if state.stopped {
            return;
        }
        for task in tasks {
            if state.keys.insert(task.key()) {
                state.queue.push_back(task);
            }
        }
        self.wake.notify_all();
    }

    /// 等队列排空、在途构建结束；超时报错。供测试与基准使用（0041 第 3 步设计第 10 条）。
    pub(crate) fn wait_idle(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state();
        while !(state.queue.is_empty() && state.running == 0) {
            let now = Instant::now();
            if now >= deadline {
                return Err(EngineError::Storage(
                    "graph builds did not finish in time".into(),
                ));
            }
            state = self
                .idle
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        Ok(())
    }

    /// 置取消标志并等构建线程退出。由 Db 关闭在释放 LOCK 之前调用；可重复调用。
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        {
            let mut state = self.state();
            state.stopped = true;
            state.queue.clear();
            state.keys.clear();
        }
        self.wake.notify_all();
        self.idle.notify_all();
        let threads = std::mem::take(&mut *self.threads());
        let me = std::thread::current().id();
        for thread in threads {
            // Db 的最后一个强引用可能恰好在构建线程上释放，析构在本线程调用 stop：不能 join 自己。
            if thread.thread().id() == me {
                continue;
            }
            if thread.join().is_err() {
                eprintln!("graph builder thread panicked");
            }
        }
    }

    fn next(&self) -> Option<GraphTask> {
        let mut state = self.state();
        loop {
            if state.stopped {
                return None;
            }
            let now = Instant::now();
            if let Some(i) = state
                .queue
                .iter()
                .position(|t| t.not_before.is_none_or(|at| at <= now))
            {
                let task = state.queue.remove(i)?;
                state.keys.remove(&task.key());
                state.running += 1;
                return Some(task);
            }
            match state.queue.iter().filter_map(|t| t.not_before).min() {
                Some(at) => {
                    state = self
                        .wake
                        .wait_timeout(state, at.saturating_duration_since(now))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                None => {
                    state = self
                        .wake
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }

    fn finish(&self, retry: Option<GraphTask>) {
        let mut state = self.state();
        state.running -= 1;
        if let Some(task) = retry
            && !state.stopped
            && state.keys.insert(task.key())
        {
            state.queue.push_back(task);
            self.wake.notify_all();
        }
        if state.queue.is_empty() && state.running == 0 {
            self.idle.notify_all();
        }
    }

    /// 一张图每批可用的线程数（含构建线程自己）：预算由当前在建的图平分，只积压一个段时它独用全部预算。
    fn workers(&self) -> usize {
        (self.budget / self.state().running.max(1)).max(1)
    }

    fn run(&self, owner: &Weak<Db>) {
        while let Some(mut task) = self.next() {
            let mut did_build = false;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_task(owner, &task, &self.stop, &|| self.workers(), &mut did_build)
            }))
            .unwrap_or_else(|payload| {
                Err(EngineError::Storage(format!(
                    "graph builder panicked: {}",
                    crate::error::panic_description(payload.as_ref())
                )))
            });
            if did_build && !self.stop.load(Ordering::Acquire) {
                // 临时 BuilderGraph 与编码字节均已释放且不持任何引擎锁：归还建图期残留堆页（0052 支柱 2.4）。
                crate::allocator::release_free_memory();
            }
            let retry = match outcome {
                Ok(()) | Err(EngineError::Closed) => None,
                Err(_) if self.stop.load(Ordering::Acquire) || task.cancelled() => None,
                Err(error) => {
                    #[cfg(test)]
                    FAILED_BUILDS
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(task.indexes_dir.clone());
                    eprintln!(
                        "HNSW graph build for {:?} failed, falling back to FLAT until retry: {error}",
                        task.segment_path
                    );
                    let delay = FIRST_RETRY
                        .saturating_mul(1u32 << task.attempts.min(6))
                        .min(MAX_RETRY);
                    task.attempts += 1;
                    task.not_before = Some(Instant::now() + delay);
                    Some(task)
                }
            };
            self.finish(retry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(epoch: &Arc<AtomicU64>, seen: u64, segment: &str) -> GraphTask {
        GraphTask {
            collection: Weak::new(),
            chunks: Vec::new(),
            epoch: Arc::clone(epoch),
            seen,
            field_pos: 1,
            field_name: "v".into(),
            metric: Metric::L2,
            dim: 2,
            norm_stride: 1,
            norm_offset: 0,
            params: Params {
                m: 16,
                ef_construction: 200,
            },
            indexes_dir: PathBuf::from("indexes"),
            segment_path: PathBuf::from(segment),
            attempts: 0,
            not_before: None,
        }
    }

    /// 同一轮的同一段只排一次；release 之后 load 排的新一轮、以及另一个 collection 实例的同名段都要排上，
    /// 不能被上一轮还在排队的任务挡掉。
    #[test]
    fn a_new_round_or_another_collection_is_not_deduplicated_away() {
        let builder = GraphBuilder::new();
        let epoch = Arc::new(AtomicU64::new(0));
        builder.enqueue(vec![
            task(&epoch, 0, "a"),
            task(&epoch, 0, "a"),
            task(&epoch, 0, "b"),
        ]);
        assert_eq!(builder.state().queue.len(), 2);
        epoch.store(2, Ordering::SeqCst);
        builder.enqueue(vec![task(&epoch, 2, "a"), task(&epoch, 2, "b")]);
        assert_eq!(builder.state().queue.len(), 4);
        let other = Arc::new(AtomicU64::new(2));
        builder.enqueue(vec![task(&other, 2, "a")]);
        assert_eq!(builder.state().queue.len(), 5);
        builder.stop();
    }
}
