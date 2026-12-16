//! HNSW 图（0041）：单个 segment 一张图，只存邻接表，向量读 segment 的列。
//!
//! 打分全部经 [`flat::Query::score`]，返回的分数与 FLAT 对同一行算出的值逐位相同；图内的比较用
//! [`order_key`]，与 [`flat::rank`] 的顺序一致（NaN 最差，平局按行号）。构建按行号分批插入，批内并行
//! （0041 第 6 步），批的划分只由已插入行数决定；层级由调用方给的种子决定。由于打分逐位确定（flat.rs
//! 模块说明），同一输入在任意线程数、各平台上建出的图相同。
//!
//! 选邻居用 hnswlib 的启发式（`getNeighborsByHeuristic2`）；第 0 层每点至多 2M 个邻居，上层至多 M 个。
//! 检索时遍历不受过滤限制，只有允许的行进入结果（与 faiss `IDSelector` 同义），因此过滤下也能返回
//! 足 k 条；代价是通过率低时会遍历大半张图，调用方用距离计算预算截断并改走 FLAT（0041「据此确定的取值」）。

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Condvar, Mutex, PoisonError, RwLock};

use crate::flat::{Candidate, Query};
use crate::index::Metric;

/// 3.x（faiss）的构建参数默认值。
pub(crate) const DEFAULT_M: usize = 16;
pub(crate) const DEFAULT_EF_CONSTRUCTION: usize = 200;

/// 层数上限：层级服从几何分布，M=2 时 2^16 个点才期望出现一次第 16 层，再高没有意义。
const MAX_LEVEL: u8 = 16;

/// 批的划分（0041 第 6 步）。`divisor` 与 `max` 决定图：批大小为 `clamp(已插入 / divisor, 1, max)`，
/// 改动它们等于改变构建算法，须更新固定摘要。`min_plans` 与 `min_groups` 只决定任务数少于多少时
/// 不起线程，不影响结果。
#[derive(Debug, Clone, Copy)]
struct Batching {
    divisor: usize,
    max: usize,
    min_plans: usize,
    min_groups: usize,
}

const BATCHING: Batching = Batching {
    divisor: 16,
    max: 256,
    min_plans: 2,
    min_groups: 64,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Params {
    pub m: usize,
    pub ef_construction: usize,
}

/// 构建参数的上限：超出时不建图、走 FLAT，避免离谱的参数分配巨量内存。
const MAX_M: usize = 512;
const MAX_EF_CONSTRUCTION: usize = 100_000;

impl Params {
    /// 对应 3.x 的 `int(params.get("M", 16))` / `int(params.get("efConstruction", 200))`，但只接受常见
    /// 写法：整数、截断的有限浮点数、首尾可带空白的 ASCII 十进制整数字符串与布尔；Python `int()` 另外接受的
    /// 下划线分隔、非 ASCII 数字等写法，以及超出 [`MAX_M`] / [`MAX_EF_CONSTRUCTION`] 的值，都返回 None，调用方
    /// 不建图、走 FLAT。这只影响本实现是否建图，不改变定义的保存与报错（0014）。M 至少按 2 构建。
    pub(crate) fn from_spec(params: &serde_json::Map<String, serde_json::Value>) -> Option<Self> {
        let m = int_param(params.get("M"), DEFAULT_M)?;
        let ef_construction = int_param(params.get("efConstruction"), DEFAULT_EF_CONSTRUCTION)?;
        ((1..=MAX_M).contains(&m) && (1..=MAX_EF_CONSTRUCTION).contains(&ef_construction))
            .then_some(Self {
                m: m.max(2),
                ef_construction,
            })
    }
}

/// 检索参数中的 `ef`（3.x `int(params.get("ef", 64))`，接受的写法同 [`Params::from_spec`]）。无法解析时
/// 返回 None，调用方不用图、走 FLAT：这只影响本实现是否用图，不新增报错。
pub(crate) fn search_ef(params: &serde_json::Map<String, serde_json::Value>) -> Option<usize> {
    int_param(params.get("ef"), DEFAULT_EF).map(|ef| ef.max(1))
}

/// 3.x（faiss）检索参数 ef 的默认值。
pub(crate) const DEFAULT_EF: usize = 64;

thread_local! {
    static SCRATCH: std::cell::RefCell<Scratch> = std::cell::RefCell::new(Scratch::new());
}

/// 计算池线程各自复用一份访问标记，避免每个叶子任务分配与段行数等长的数组。
pub(crate) fn with_scratch<R>(f: impl FnOnce(&mut Scratch) -> R) -> R {
    SCRATCH.with(|s| f(&mut s.borrow_mut()))
}

fn int_param(value: Option<&serde_json::Value>, default: usize) -> Option<usize> {
    use serde_json::Value;
    let n: i64 = match value {
        None => return Some(default),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => i,
            None => {
                let f = n.as_f64()?;
                if !f.is_finite() || f.abs() >= 1e18 {
                    return None;
                }
                f.trunc() as i64
            }
        },
        Some(Value::String(s)) => s.trim().parse().ok()?,
        Some(_) => return None,
    };
    usize::try_from(n).ok()
}

/// 一个 segment 的向量列：源的整段连续向量（按行展开）与整段范数。已提交段按 `CHUNK_ROWS` 分成多块，
/// 各块只持有源缓冲区上的一段视图（0047「同源向量连续存放」）；图的行号是段内行号，按 `行号 × 维度`
/// 直接定位，与块的边界无关。束搜索按邻居随机读取向量，整源一段连续内存时页表项最少。范数（[`flat::norm`]，
/// 只有 COSINE 使用）沿用 `行号 * 向量列数 + 向量列序号` 的交错布局（[`flat::row_norms`]）。
#[derive(Clone, Copy)]
pub(crate) struct Vectors<'a> {
    values: &'a [f32],
    norms: &'a [f32],
    dim: usize,
    norm_stride: usize,
    norm_offset: usize,
    rows: usize,
}

impl<'a> Vectors<'a> {
    /// `values` 恰为整行、`norms` 恰为每行 `norm_stride` 个；不满足时返回 None。
    pub(crate) fn new(
        values: &'a [f32],
        norms: &'a [f32],
        dim: usize,
        norm_stride: usize,
        norm_offset: usize,
    ) -> Option<Self> {
        if dim == 0
            || norm_stride == 0
            || norm_offset >= norm_stride
            || !values.len().is_multiple_of(dim)
        {
            return None;
        }
        let rows = values.len() / dim;
        if Some(norms.len()) != rows.checked_mul(norm_stride) {
            return None;
        }
        Some(Self {
            values,
            norms,
            dim,
            norm_stride,
            norm_offset,
            rows,
        })
    }

    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    fn row(&self, i: u32) -> &'a [f32] {
        let i = i as usize;
        &self.values[i * self.dim..(i + 1) * self.dim]
    }

    fn norm(&self, i: u32) -> f32 {
        self.norms[i as usize * self.norm_stride + self.norm_offset]
    }

    /// 提示 CPU 预取一行向量。图上的邻居在内存中随机分布，束搜索的时间大半花在等候选向量读入
    /// （0041 建图提速的采样），先发出整批邻居的预取再逐个打分，读入就能重叠。只是提示，不改变
    /// 任何计算与结果。
    #[inline]
    fn prefetch(&self, i: u32) {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
            let row = self.row(i);
            let start = row.as_ptr().cast::<i8>();
            let (offset, lines) = cache_lines(start as usize, std::mem::size_of_val(row));
            let first = start.wrapping_sub(offset);
            for k in 0..lines {
                // SAFETY: SSE 是 x86_64 的基线指令集，任何 x86_64 CPU 都有；预取只是提示，
                // 不解引用地址、对任何地址都不会出错，这里的地址又都落在 row 所在的缓存行内。
                #[allow(unsafe_code)]
                unsafe {
                    _mm_prefetch::<_MM_HINT_T0>(first.wrapping_add(k * 64));
                }
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = i;
    }
}

/// 从地址 `addr` 起 `bytes` 个字节：返回 `addr` 在所在 64 字节缓存行内的偏移，以及覆盖到末尾所需的行数。
/// 行首不一定对齐到缓存行，从行首所在的缓存行起按行步进，才能覆盖到行尾。
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
fn cache_lines(addr: usize, bytes: usize) -> (usize, usize) {
    let offset = addr % 64;
    (offset, (offset + bytes).div_ceil(64))
}

/// 与 [`flat::rank`] 一致的升序键：越相似越小，NaN 最大，-0 与 +0 相同。
fn order_key(metric: Metric, score: f32) -> f32 {
    if score.is_nan() {
        return f32::NAN;
    }
    let key = if metric.higher_is_better() {
        -score
    } else {
        score
    };
    // rank 用 partial_cmp，-0 与 +0 相等、按行号定先后；total_cmp 会区分二者，因此归一。
    if key == 0.0 { 0.0 } else { key }
}

/// 图内的候选：排序键、对外分数、行号。按（键，行号）全序比较。
#[derive(Clone, Copy, Debug)]
struct Cand {
    key: f32,
    score: f32,
    row: u32,
}

impl PartialEq for Cand {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Cand {}
impl PartialOrd for Cand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Cand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key
            .total_cmp(&other.key)
            .then(self.row.cmp(&other.row))
    }
}

/// SplitMix64：只用于层级，输出由种子唯一决定。
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// (0, 1] 上的均匀分布，取 53 位。
    fn unit(&mut self) -> f64 {
        ((self.next() >> 11) as f64 + 1.0) / (1u64 << 53) as f64
    }
}

/// 检索与构建共用的访问标记与工作缓冲，按轮次复用，避免每次清零与堆分配（0052 支柱 2.2）。
/// `tags` 使用 `u8`（25 万行段仅约 250 KiB，完整驻留 CPU L2 缓存），`epoch` 每 255 轮绕回时整数组清零一次。
pub(crate) struct Scratch {
    tags: Vec<u8>,
    epoch: u8,
    /// 束搜索中当前节点尚未访问的邻居。
    fresh: Vec<u32>,
    /// 束搜索复用的前沿最小堆与候选最大堆。
    frontier: BinaryHeap<Reverse<Cand>>,
    best: BinaryHeap<Cand>,
}

impl Scratch {
    pub(crate) fn new() -> Self {
        Self {
            tags: Vec::new(),
            epoch: 0,
            fresh: Vec::new(),
            frontier: BinaryHeap::new(),
            best: BinaryHeap::new(),
        }
    }

    fn reset(&mut self, rows: usize) {
        if self.tags.len() < rows {
            self.tags.resize(rows, 0);
        }
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.tags.fill(0);
            self.epoch = 1;
        }
    }
}

/// 邻接只读接口：[`BuilderGraph`]（建图期定长布局）与 [`Graph`]（检索期紧凑 CSR）共用同一套
/// 贪心下降与束搜索实现，编译期单态化零虚调用开销。
trait Adjacency {
    fn metric(&self) -> Metric;
    fn rows(&self) -> u32;
    fn neighbors(&self, row: u32, layer: u8) -> &[u32];
}

#[inline]
fn cand_of(metric: Metric, query: &Query<'_>, vectors: Vectors<'_>, row: u32) -> Cand {
    let score = query.score(vectors.row(row), vectors.norm(row));
    Cand {
        key: order_key(metric, score),
        score,
        row,
    }
}

fn greedy_on<G: Adjacency>(
    graph: &G,
    query: &Query<'_>,
    vectors: Vectors<'_>,
    mut nearest: Cand,
    layer: u8,
    evals: &mut u64,
) -> Cand {
    let metric = graph.metric();
    loop {
        let mut moved = false;
        for &next in graph.neighbors(nearest.row, layer) {
            let cand = cand_of(metric, query, vectors, next);
            *evals += 1;
            if cand < nearest {
                nearest = cand;
                moved = true;
            }
        }
        if !moved {
            return nearest;
        }
    }
}

/// 束搜索，返回升序候选。`allowed` 为 None 时所有行都可进入结果；否则只限制结果，不限制遍历，
/// 并且结果未满 ef 时不提前停止（hnswlib 带过滤时的停止条件）。距离计算累计（`evals`）超过 `limit`
/// 时立即停止并返回 None：低通过率时遍历可能覆盖大半张图，必须在途中截断才能给出代价上界。
///
/// 0052 支柱 2.2：L2 常驻 `u8` 访问表、复用堆、滚动预取窗口 4 + 4 路 `flat::score_candidates` 批量打分，
/// 以及随 `best` 变更即时刷新的 `worst` 缓存；预算接近或已耗尽时回退原逐个评分循环。结果与逐个打分逐边一致。
#[allow(clippy::too_many_arguments)]
fn search_layer_on<G: Adjacency>(
    graph: &G,
    query: &Query<'_>,
    vectors: Vectors<'_>,
    entries: &[Cand],
    ef: usize,
    layer: u8,
    allowed: Option<&dyn Fn(u32) -> bool>,
    scratch: &mut Scratch,
    evals: &mut u64,
    limit: u64,
) -> Option<Vec<Cand>> {
    scratch.reset(graph.rows() as usize);
    let Scratch {
        tags,
        epoch,
        fresh,
        frontier,
        best,
    } = scratch;
    let epoch = *epoch;
    frontier.clear();
    best.clear();
    let admit = |row: u32| allowed.is_none_or(|f| f(row));
    for &entry in entries {
        let tag = &mut tags[entry.row as usize];
        if *tag == epoch {
            continue;
        }
        *tag = epoch;
        frontier.push(Reverse(entry));
        if admit(entry.row) {
            best.push(entry);
            if best.len() > ef {
                best.pop();
            }
        }
    }
    let metric = graph.metric();
    let mut worst: Option<Cand> = (best.len() >= ef).then(|| best.peek().copied()).flatten();
    #[inline(always)]
    fn push_cand(
        frontier: &mut BinaryHeap<Reverse<Cand>>,
        best: &mut BinaryHeap<Cand>,
        worst: &mut Option<Cand>,
        ef: usize,
        allowed: Option<&dyn Fn(u32) -> bool>,
        cand: Cand,
    ) {
        let accept = best.len() < ef || worst.is_some_and(|w| cand < w);
        if accept {
            frontier.push(Reverse(cand));
            if allowed.is_none_or(|f| f(cand.row)) {
                best.push(cand);
                if best.len() > ef {
                    best.pop();
                }
                if best.len() >= ef {
                    *worst = best.peek().copied();
                }
            }
        }
    }
    while let Some(Reverse(current)) = frontier.pop() {
        if let Some(w) = best.peek()
            && current > *w
            && (best.len() >= ef || allowed.is_none())
        {
            break;
        }
        fresh.clear();
        for &next in graph.neighbors(current.row, layer) {
            let tag = &mut tags[next as usize];
            if *tag != epoch {
                *tag = epoch;
                fresh.push(next);
            }
        }
        if fresh.is_empty() {
            continue;
        }
        // 预算临近或已被上层 greedy 耗尽时回退原逐个评分循环（防 limit - *evals 下溢与 +1 上溢）。
        if limit.saturating_sub(*evals) < fresh.len() as u64 {
            for &next in fresh.iter() {
                vectors.prefetch(next);
            }
            for &next in fresh.iter() {
                let cand = cand_of(metric, query, vectors, next);
                *evals += 1;
                if *evals > limit {
                    return None;
                }
                push_cand(frontier, best, &mut worst, ef, allowed, cand);
            }
            continue;
        }
        // 预算充裕：先预取前 4 个邻居，随后每组 4 路批量打分前滚动预取后 4 个。
        let n = fresh.len();
        for &next in fresh.iter().take(4) {
            vectors.prefetch(next);
        }
        let mut k = 0;
        while k + 4 <= n {
            for &next in &fresh[k + 4..(k + 8).min(n)] {
                vectors.prefetch(next);
            }
            let r0 = fresh[k];
            let r1 = fresh[k + 1];
            let r2 = fresh[k + 2];
            let r3 = fresh[k + 3];
            let rows = [
                Candidate {
                    vector: vectors.row(r0),
                    norm: vectors.norm(r0),
                },
                Candidate {
                    vector: vectors.row(r1),
                    norm: vectors.norm(r1),
                },
                Candidate {
                    vector: vectors.row(r2),
                    norm: vectors.norm(r2),
                },
                Candidate {
                    vector: vectors.row(r3),
                    norm: vectors.norm(r3),
                },
            ];
            let mut scores = [0.0f32; 4];
            crate::flat::score_candidates(query, &rows, &mut scores);
            *evals += 4;
            for j in 0..4 {
                let row = fresh[k + j];
                let score = scores[j];
                push_cand(
                    frontier,
                    best,
                    &mut worst,
                    ef,
                    allowed,
                    Cand {
                        key: order_key(metric, score),
                        score,
                        row,
                    },
                );
            }
            k += 4;
        }
        if k < n {
            let rem = n - k;
            let mut rows = [Candidate {
                vector: &[],
                norm: 0.0,
            }; 4];
            for j in 0..rem {
                let row = fresh[k + j];
                rows[j] = Candidate {
                    vector: vectors.row(row),
                    norm: vectors.norm(row),
                };
            }
            let mut scores = [0.0f32; 4];
            crate::flat::score_candidates(query, &rows[..rem], &mut scores[..rem]);
            *evals += rem as u64;
            for j in 0..rem {
                let row = fresh[k + j];
                let score = scores[j];
                push_cand(
                    frontier,
                    best,
                    &mut worst,
                    ef,
                    allowed,
                    Cand {
                        key: order_key(metric, score),
                        score,
                        row,
                    },
                );
            }
        }
    }
    let mut found: Vec<Cand> = best.drain().collect();
    found.sort();
    Some(found)
}

/// 按原子下标领取 `0..n` 任务；`aborted` 为真时提前停止领取（由工作线程 panic 触发）。
fn claim_loop<T>(
    next: &AtomicUsize,
    aborted: &AtomicBool,
    n: usize,
    mut f: impl FnMut(usize) -> T,
) -> Vec<(usize, T)> {
    let mut out = Vec::new();
    loop {
        if aborted.load(AtomicOrdering::Acquire) {
            return out;
        }
        let i = next.fetch_add(1, AtomicOrdering::Relaxed);
        if i >= n {
            return out;
        }
        out.push((i, f(i)));
    }
}

struct PoolCoord {
    generation: u64,
    active_helpers: usize,
    remaining: usize,
    shutdown: bool,
}

type PoolPanic = Box<dyn std::any::Any + Send>;

/// 仅用标准库同步原语（严禁 `parking_lot` 停放线程，守住 0003 fork 安全）的作用域共享状态。
struct PoolShared<In, Out> {
    coord: Mutex<PoolCoord>,
    worker_cv: Condvar,
    done_cv: Condvar,
    next: AtomicUsize,
    aborted: AtomicBool,
    job: RwLock<Option<(In, usize)>>,
    out: Mutex<(Vec<Option<Out>>, Option<PoolPanic>)>,
}

/// 全路径 RAII 守卫：覆盖正常结束、取消提前返回与主线程 panic 展开，确保在 `std::thread::scope`
/// 隐式 join 之前无条件置 `shutdown = true` 并唤醒全部辅助线程，彻底消除死锁。
struct PoolShutdown<'a, In, Out>(&'a PoolShared<In, Out>);

impl<In, Out> Drop for PoolShutdown<'_, In, Out> {
    fn drop(&mut self) {
        self.0.aborted.store(true, AtomicOrdering::Release);
        let mut c = self.0.coord.lock().unwrap_or_else(PoisonError::into_inner);
        c.shutdown = true;
        self.0.worker_cv.notify_all();
    }
}

type PoolWorkFn<'env, In, Out> =
    dyn Fn(&In, &AtomicUsize, &AtomicBool, usize, &mut Scratch) -> Vec<(usize, Out)> + Sync + 'env;

struct PoolHandle<'scope, 'env, In, Out> {
    scope: &'scope std::thread::Scope<'scope, 'env>,
    shared: &'env PoolShared<In, Out>,
    work_batch: &'env PoolWorkFn<'env, In, Out>,
    spawned: usize,
    scratch: Scratch,
}

fn pool_worker<In: Send + Sync, Out: Send>(
    id: usize,
    shared: &PoolShared<In, Out>,
    work_batch: &PoolWorkFn<'_, In, Out>,
) {
    let mut scratch = Scratch::new();
    let mut seen_gen = 0u64;
    loop {
        {
            let mut c = shared.coord.lock().unwrap_or_else(PoisonError::into_inner);
            while !c.shutdown && (c.generation == seen_gen || id >= c.active_helpers) {
                c = shared
                    .worker_cv
                    .wait(c)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if c.shutdown {
                return;
            }
            seen_gen = c.generation;
        }
        // 工作线程不置 `c.shutdown`：仅由主线程的 `PoolShutdown::drop` 关闭，确保同一代中尚未醒来的
        // 同伴一定先观察本代并递减 `c.remaining` 归零，唤醒主线程传播 panic 后再统一退出。
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let job = shared.job.read().unwrap_or_else(PoisonError::into_inner);
            let Some((input, len)) = &*job else {
                return;
            };
            let local = work_batch(input, &shared.next, &shared.aborted, *len, &mut scratch);
            drop(job);
            let mut out = shared.out.lock().unwrap_or_else(PoisonError::into_inner);
            for (i, v) in local {
                out.0[i] = Some(v);
            }
        }));
        if let Err(payload) = res {
            {
                let mut out = shared.out.lock().unwrap_or_else(PoisonError::into_inner);
                if out.1.is_none() {
                    out.1 = Some(payload);
                }
            }
            shared.aborted.store(true, AtomicOrdering::Release);
        }
        let mut c = shared.coord.lock().unwrap_or_else(PoisonError::into_inner);
        c.remaining -= 1;
        if c.remaining == 0 {
            shared.done_cv.notify_all();
        }
    }
}

impl<'scope, 'env, In: Send + Sync + 'env, Out: Send + 'env> PoolHandle<'scope, 'env, In, Out> {
    /// 把 `0..n` 的任务分给至多 `workers` 条线程（含主线程），按下标归位，与调度无关。
    /// 先按 `workers` 懒补创建辅助线程（失败记录一次并降级），再按实际存活辅助线程数设定 `remaining`
    /// 并派发阶段任务。
    fn run(&mut self, workers: usize, n: usize, min: usize, input: In) -> Vec<Out> {
        let workers = workers.clamp(1, n.max(1));
        if workers == 1 || n < min {
            let next = AtomicUsize::new(0);
            let aborted = AtomicBool::new(false);
            let mut slots: Vec<Option<Out>> = (0..n).map(|_| None).collect();
            for (i, v) in (self.work_batch)(&input, &next, &aborted, n, &mut self.scratch) {
                slots[i] = Some(v);
            }
            return slots
                .into_iter()
                .collect::<Option<Vec<Out>>>()
                .unwrap_or_else(|| unreachable!("every index is claimed by exactly one worker"));
        }
        let want_helpers = workers - 1;
        while self.spawned < want_helpers {
            let id = self.spawned;
            let shared = self.shared;
            let work_batch = self.work_batch;
            match spawn_worker(self.scope, move || pool_worker(id, shared, work_batch)) {
                Ok(_) => self.spawned += 1,
                Err(error) => {
                    // 只记一次：否则每批都会重复；降级不改变结果。
                    if !SPAWN_FAILURE_LOGGED.swap(true, AtomicOrdering::Relaxed) {
                        eprintln!(
                            "HNSW graph build: cannot start a worker thread ({error}); continuing with {} threads",
                            self.spawned + 1
                        );
                    }
                    break;
                }
            }
        }
        let active_helpers = want_helpers.min(self.spawned);
        if active_helpers == 0 {
            let next = AtomicUsize::new(0);
            let aborted = AtomicBool::new(false);
            let mut slots: Vec<Option<Out>> = (0..n).map(|_| None).collect();
            for (i, v) in (self.work_batch)(&input, &next, &aborted, n, &mut self.scratch) {
                slots[i] = Some(v);
            }
            return slots
                .into_iter()
                .collect::<Option<Vec<Out>>>()
                .unwrap_or_else(|| unreachable!("every index is claimed by exactly one worker"));
        }
        {
            let mut out = self
                .shared
                .out
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            out.0.clear();
            out.0.resize_with(n, || None);
            out.1 = None;
        }
        {
            let mut job = self
                .shared
                .job
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *job = Some((input, n));
        }
        self.shared.next.store(0, AtomicOrdering::Release);
        {
            let mut c = self
                .shared
                .coord
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            c.active_helpers = active_helpers;
            c.remaining = active_helpers;
            c.generation += 1;
            self.shared.worker_cv.notify_all();
        }
        let own = {
            let job = self
                .shared
                .job
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            match &*job {
                Some((input, len)) => (self.work_batch)(
                    input,
                    &self.shared.next,
                    &self.shared.aborted,
                    *len,
                    &mut self.scratch,
                ),
                None => Vec::new(),
            }
        };
        {
            let mut out = self
                .shared
                .out
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (i, v) in own {
                out.0[i] = Some(v);
            }
        }
        {
            let mut c = self
                .shared
                .coord
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while c.remaining > 0 {
                c = self
                    .shared
                    .done_cv
                    .wait(c)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        // 所有辅助线程已退出本阶段并释放 job 读锁：先清空阶段任务句柄，防止后续写图期虚假唤醒读图。
        {
            let mut job = self
                .shared
                .job
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *job = None;
        }
        let (slots, panicked) = {
            let mut out = self
                .shared
                .out
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (std::mem::take(&mut out.0), out.1.take())
        };
        if let Some(payload) = panicked {
            std::panic::resume_unwind(payload);
        }
        slots
            .into_iter()
            .collect::<Option<Vec<Out>>>()
            .unwrap_or_else(|| unreachable!("every index is claimed by exactly one worker"))
    }
}

/// 单段常驻作用域线程池入口（0052 支柱 2.3）：零 `unsafe`，不建图时零残留线程。
fn with_scoped_pool<In, Out, R>(
    work_batch: &PoolWorkFn<'_, In, Out>,
    body: impl FnOnce(&mut PoolHandle<'_, '_, In, Out>) -> R,
) -> R
where
    In: Send + Sync,
    Out: Send,
{
    let shared = PoolShared::<In, Out> {
        coord: Mutex::new(PoolCoord {
            generation: 0,
            active_helpers: 0,
            remaining: 0,
            shutdown: false,
        }),
        worker_cv: Condvar::new(),
        done_cv: Condvar::new(),
        next: AtomicUsize::new(0),
        aborted: AtomicBool::new(false),
        job: RwLock::new(None),
        out: Mutex::new((Vec::new(), None)),
    };
    let shared_ref = &shared;
    std::thread::scope(|scope| {
        let _guard = PoolShutdown(shared_ref);
        let mut handle = PoolHandle {
            scope,
            shared: shared_ref,
            work_batch,
            spawned: 0,
            scratch: Scratch::new(),
        };
        body(&mut handle)
    })
}

static SPAWN_FAILURE_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    /// 测试用：令本线程发起的建图工作线程创建失败，验证降级执行。
    static REFUSE_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn spawn_worker<'scope, T: Send + 'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    f: impl FnOnce() -> T + Send + 'scope,
) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>> {
    #[cfg(test)]
    if REFUSE_SPAWN.with(std::cell::Cell::get) {
        return Err(std::io::Error::other("refused by test"));
    }
    std::thread::Builder::new()
        .name("milvus-lite-graph-worker".into())
        .spawn_scoped(scope, f)
}

/// 检索结果：按 [`flat::rank`] 的顺序（平局按行号）排列的（对外分数，行号）。
#[derive(Debug, PartialEq)]
pub(crate) enum Search {
    Hits(Vec<(f32, u32)>),
    /// 距离计算次数超过预算，调用方改走 FLAT。
    OverBudget,
}

/// 构建态可变图（沿用 0041 定长邻接槽，便于原地回连）；建图结束由 [`BuilderGraph::into_graph`]
/// 压缩为不可变 CSR [`Graph`] 后立即释放（0052 支柱 3）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct BuilderGraph {
    metric: Metric,
    params: Params,
    rows: u32,
    /// 每行的层级；不在图中的行（空向量）为 `u8::MAX`。
    levels: Vec<u8>,
    entry: Option<u32>,
    max_level: u8,
    /// 第 0 层：每行 `2M + 1` 个槽，首槽为邻居数。
    layer0: Vec<u32>,
    /// 每行在 `upper` 中的起始块号，层级为 0 或不在图中时为 `u32::MAX`。
    upper_start: Vec<u32>,
    /// 上层：每行每层一块 `M + 1` 个槽，首槽为邻居数。
    upper: Vec<u32>,
}

/// 检索态不可变紧凑 CSR 图（0052 支柱 3，`FORMAT_VERSION = 2`）：去掉定长零填充与 `levels` /
/// `upper_start` 哨兵表，百万行 M=16 节省约 46 MB 常驻内存与等量 `.hnsw.mlrs` 文件体积。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Graph {
    metric: Metric,
    params: Params,
    rows: u32,
    entry: Option<u32>,
    max_level: u8,
    /// 第 0 层 CSR 偏移：长度 `rows + 1`，单调不降，首为 0，末为 `layer0_edges.len()`。
    layer0_offsets: Vec<u32>,
    layer0_edges: Vec<u32>,
    /// 拥有上层（`level >= 1`）的行号，严格升序（M=16 时约占 6.25%）。
    upper_nodes: Vec<u32>,
    /// 长度 `upper_nodes.len() + 1`，严格递增；第 `i` 个节点的上层层数为 `offsets[i+1] - offsets[i]`。
    upper_layer_offsets: Vec<u32>,
    /// 长度 `*upper_layer_offsets.last() + 1`，单调不降；槽位 `upper_layer_offsets[i] + (layer - 1)`
    /// 对应第 `layer` 层在 `upper_edges` 中的切片区间。
    upper_edge_offsets: Vec<u32>,
    upper_edges: Vec<u32>,
}

const ABSENT: u8 = u8::MAX;

enum PhaseInput {
    Plan {
        entry: u32,
        batch: Vec<u32>,
    },
    Relink {
        groups: Vec<(u8, u32, std::ops::Range<usize>)>,
        news: Vec<u32>,
    },
}

enum PhaseOut {
    Plan(Vec<(u8, Vec<u32>)>),
    Relink(Vec<u32>),
}

impl Adjacency for BuilderGraph {
    fn metric(&self) -> Metric {
        self.metric
    }

    fn rows(&self) -> u32 {
        self.rows
    }

    fn neighbors(&self, row: u32, layer: u8) -> &[u32] {
        let start = self.slot(row, layer);
        let list = if layer == 0 {
            &self.layer0
        } else {
            &self.upper
        };
        let count = list[start] as usize;
        &list[start + 1..start + 1 + count]
    }
}

impl Adjacency for Graph {
    fn metric(&self) -> Metric {
        self.metric
    }

    fn rows(&self) -> u32 {
        self.rows
    }

    fn neighbors(&self, row: u32, layer: u8) -> &[u32] {
        if layer == 0 {
            let i = row as usize;
            let start = self.layer0_offsets[i] as usize;
            let end = self.layer0_offsets[i + 1] as usize;
            &self.layer0_edges[start..end]
        } else {
            let Ok(idx) = self.upper_nodes.binary_search(&row) else {
                return &[];
            };
            let layer_start = self.upper_layer_offsets[idx] as usize;
            let layer_end = self.upper_layer_offsets[idx + 1] as usize;
            let slot = layer_start + (layer as usize - 1);
            if slot >= layer_end {
                return &[];
            }
            let start = self.upper_edge_offsets[slot] as usize;
            let end = self.upper_edge_offsets[slot + 1] as usize;
            &self.upper_edges[start..end]
        }
    }
}

impl BuilderGraph {
    #[allow(clippy::too_many_arguments)]
    fn build_with(
        metric: Metric,
        vectors: Vectors<'_>,
        params: Params,
        seed: u64,
        present: &dyn Fn(u32) -> bool,
        cancelled: &dyn Fn() -> bool,
        workers: &dyn Fn() -> usize,
        batching: Batching,
    ) -> Option<BuilderGraph> {
        let graph = Self::empty(metric, vectors, params, seed, present)?;
        let order: Vec<u32> = (0..graph.rows)
            .filter(|&row| graph.levels[row as usize] != ABSENT)
            .collect();
        let graph_lock = RwLock::new(graph);
        let work_batch = |input: &PhaseInput,
                          next: &AtomicUsize,
                          aborted: &AtomicBool,
                          n: usize,
                          scratch: &mut Scratch| {
            let g = graph_lock.read().unwrap_or_else(PoisonError::into_inner);
            match input {
                PhaseInput::Plan { entry, batch } => claim_loop(next, aborted, n, |i| {
                    PhaseOut::Plan(g.plan(vectors, *entry, batch[i], &batch[..i], scratch))
                }),
                PhaseInput::Relink { groups, news } => claim_loop(next, aborted, n, |k| {
                    let (layer, target, ref range) = groups[k];
                    PhaseOut::Relink(g.relinked(vectors, target, layer, &news[range.clone()]))
                }),
            }
        };
        let completed = with_scoped_pool(&work_batch, |pool| {
            let mut done = 0;
            loop {
                if cancelled() {
                    return false;
                }
                if done == order.len() {
                    return true;
                }
                let entry = {
                    let mut g = graph_lock.write().unwrap_or_else(PoisonError::into_inner);
                    match g.entry {
                        Some(entry) => entry,
                        None => {
                            let first = order[0];
                            g.entry = Some(first);
                            g.max_level = g.levels[first as usize];
                            done = 1;
                            continue;
                        }
                    }
                };
                let size = (done / batching.divisor).clamp(1, batching.max);
                let batch = &order[done..(done + size).min(order.len())];
                done += batch.len();
                let w = workers();
                // 阶段 1：在冻结的图上并行规划批内每行各层邻居。
                let plan_outs = pool.run(
                    w,
                    batch.len(),
                    batching.min_plans,
                    PhaseInput::Plan {
                        entry,
                        batch: batch.to_vec(),
                    },
                );
                // 阶段 2：全部辅助线程已退回等待并释放图读锁，主线程独占写回批内行并收集回连请求。
                let mut requests: Vec<(u8, u32, u32)> = Vec::new();
                {
                    let mut g = graph_lock.write().unwrap_or_else(PoisonError::into_inner);
                    for (&row, out) in batch.iter().zip(plan_outs) {
                        let PhaseOut::Plan(plan) = out else {
                            unreachable!("plan phase produces Plan outputs");
                        };
                        for (layer, ids) in &plan {
                            g.set_neighbors(row, *layer, ids);
                            requests.extend(ids.iter().map(|&target| (*layer, target, row)));
                        }
                        let level = g.levels[row as usize];
                        if level > g.max_level {
                            g.max_level = level;
                            g.entry = Some(row);
                        }
                    }
                }
                // 同一新行在同一层对同一目标至多一条请求，键无重复，不稳定排序的结果也唯一。
                requests.sort_unstable();
                let news: Vec<u32> = requests.iter().map(|r| r.2).collect();
                let mut groups: Vec<(u8, u32, std::ops::Range<usize>)> = Vec::new();
                let mut start = 0;
                while start < requests.len() {
                    let (layer, target, _) = requests[start];
                    let end = start
                        + requests[start..]
                            .iter()
                            .take_while(|r| r.0 == layer && r.1 == target)
                            .count();
                    groups.push((layer, target, start..end));
                    start = end;
                }
                // 阶段 3：按（层，目标）分组并行回连。
                let group_targets: Vec<(u8, u32)> =
                    groups.iter().map(|&(l, t, _)| (l, t)).collect();
                let list_outs = pool.run(
                    w,
                    groups.len(),
                    batching.min_groups,
                    PhaseInput::Relink { groups, news },
                );
                // 阶段 4：按组序写回目标邻居表。
                {
                    let mut g = graph_lock.write().unwrap_or_else(PoisonError::into_inner);
                    for ((layer, target), out) in group_targets.into_iter().zip(list_outs) {
                        let PhaseOut::Relink(ids) = out else {
                            unreachable!("relink phase produces Relink outputs");
                        };
                        g.set_neighbors(target, layer, &ids);
                    }
                }
            }
        });
        completed.then(|| {
            graph_lock
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner)
        })
    }

    /// 定好每行层级、尚无边的图。
    fn empty(
        metric: Metric,
        vectors: Vectors<'_>,
        params: Params,
        seed: u64,
        present: &dyn Fn(u32) -> bool,
    ) -> Option<BuilderGraph> {
        let m = params.m.max(2);
        let params = Params {
            m,
            ef_construction: params.ef_construction.max(1),
        };
        let rows = u32::try_from(vectors.rows()).ok()?;
        let level_scale = 1.0 / (m as f64).ln();
        let mut rng = SplitMix(seed);
        let mut levels = Vec::with_capacity(rows as usize);
        let mut upper_start = Vec::with_capacity(rows as usize);
        let mut blocks = 0usize;
        for row in 0..rows {
            // 不在图中的行也消耗一次随机数，层级只由行号与种子决定。
            let level =
                ((-rng.unit().ln() * level_scale).floor() as u64).min(MAX_LEVEL as u64) as u8;
            if !present(row) {
                levels.push(ABSENT);
                upper_start.push(u32::MAX);
                continue;
            }
            levels.push(level);
            if level > 0 {
                upper_start.push(u32::try_from(blocks).ok()?);
                blocks += level as usize;
            } else {
                upper_start.push(u32::MAX);
            }
        }
        Some(BuilderGraph {
            metric,
            params,
            rows,
            levels,
            entry: None,
            max_level: 0,
            layer0: vec![0; rows as usize * (2 * m + 1)],
            upper_start,
            upper: vec![0; blocks * (m + 1)],
        })
    }

    /// 将定长构建态图压缩为不可变 CSR [`Graph`]（0052 支柱 3）。
    /// 对第 0 层边数、总上层层数与上层边数均做 `u32` 溢出校验，任一项溢出返回 `None`。
    fn into_graph(self) -> Option<Graph> {
        let rows = self.rows as usize;
        let mut layer0_offsets = Vec::with_capacity(rows.checked_add(1)?);
        let stride0 = 2 * self.params.m + 1;
        let mut total_l0 = 0usize;
        for r in 0..rows {
            total_l0 = total_l0.checked_add(self.layer0[r * stride0] as usize)?;
        }
        let _ = u32::try_from(total_l0).ok()?;
        let mut layer0_edges = Vec::with_capacity(total_l0);
        layer0_offsets.push(0u32);
        for r in 0..rows {
            let edges = self.neighbors(r as u32, 0);
            layer0_edges.extend_from_slice(edges);
            layer0_offsets.push(layer0_edges.len() as u32);
        }

        let mut upper_node_count = 0usize;
        let mut total_upper_layers = 0usize;
        let mut total_upper_edges = 0usize;
        for r in 0..rows {
            let level = self.levels[r];
            if level != ABSENT && level > 0 {
                upper_node_count += 1;
                total_upper_layers = total_upper_layers.checked_add(level as usize)?;
                for layer in 1..=level {
                    total_upper_edges =
                        total_upper_edges.checked_add(self.neighbors(r as u32, layer).len())?;
                }
            }
        }
        let _ = u32::try_from(total_upper_layers).ok()?;
        let _ = u32::try_from(total_upper_edges).ok()?;

        let mut upper_nodes = Vec::with_capacity(upper_node_count);
        let mut upper_layer_offsets = Vec::with_capacity(upper_node_count.checked_add(1)?);
        let mut upper_edge_offsets = Vec::with_capacity(total_upper_layers.checked_add(1)?);
        let mut upper_edges = Vec::with_capacity(total_upper_edges);
        upper_layer_offsets.push(0u32);
        upper_edge_offsets.push(0u32);
        for r in 0..rows {
            let level = self.levels[r];
            if level != ABSENT && level > 0 {
                upper_nodes.push(r as u32);
                for layer in 1..=level {
                    upper_edges.extend_from_slice(self.neighbors(r as u32, layer));
                    upper_edge_offsets.push(upper_edges.len() as u32);
                }
                upper_layer_offsets.push((upper_edge_offsets.len() - 1) as u32);
            }
        }
        Some(Graph {
            metric: self.metric,
            params: self.params,
            rows: self.rows,
            entry: self.entry,
            max_level: self.max_level,
            layer0_offsets,
            layer0_edges,
            upper_nodes,
            upper_layer_offsets,
            upper_edge_offsets,
            upper_edges,
        })
    }

    fn cap(&self, layer: u8) -> usize {
        if layer == 0 {
            2 * self.params.m
        } else {
            self.params.m
        }
    }

    fn slot(&self, row: u32, layer: u8) -> usize {
        if layer == 0 {
            row as usize * (2 * self.params.m + 1)
        } else {
            (self.upper_start[row as usize] as usize + layer as usize - 1) * (self.params.m + 1)
        }
    }

    fn set_neighbors(&mut self, row: u32, layer: u8, ids: &[u32]) {
        let start = self.slot(row, layer);
        let list = if layer == 0 {
            &mut self.layer0
        } else {
            &mut self.upper
        };
        list[start] = ids.len() as u32;
        list[start + 1..start + 1 + ids.len()].copy_from_slice(ids);
    }

    fn cand(&self, query: &Query<'_>, vectors: Vectors<'_>, row: u32) -> Cand {
        cand_of(self.metric, query, vectors, row)
    }

    /// 只读冻结的图，为 `row` 规划各层邻居：与逐行插入相同的下降与束搜索，束搜索结果再并入 `mates`
    /// （本批中行号更小、层级不低于该层的行），按同一排序截到 efConstruction 后启发式选邻居。不并入时，
    /// 批内相邻、彼此是真近邻的行（按簇连续写入的数据）互相连不上，召回大幅下降。`mates` 还没有边，
    /// 不能作为下一层的入口。高于冻结图最高层的层没有束搜索结果，只从 `mates` 中选。
    fn plan(
        &self,
        vectors: Vectors<'_>,
        entry: u32,
        row: u32,
        mates: &[u32],
        scratch: &mut Scratch,
    ) -> Vec<(u8, Vec<u32>)> {
        let level = self.levels[row as usize];
        let query = Query::new(self.metric, vectors.row(row));
        let mut nearest = self.cand(&query, vectors, entry);
        let mut layer = self.max_level;
        while layer > level {
            nearest = greedy_on(self, &query, vectors, nearest, layer, &mut 0);
            layer -= 1;
        }
        let mut entries = vec![nearest];
        let mut plan = Vec::with_capacity(level as usize + 1);
        for layer in (0..=level).rev() {
            let found = if layer > self.max_level {
                Vec::new()
            } else {
                let Some(found) = search_layer_on(
                    self,
                    &query,
                    vectors,
                    &entries,
                    self.params.ef_construction,
                    layer,
                    None,
                    scratch,
                    &mut 0,
                    u64::MAX,
                ) else {
                    unreachable!("construction has no distance budget");
                };
                found
            };
            let mut candidates = found.clone();
            let mut batch_ids = [0u32; 4];
            let mut batch_rows = [Candidate {
                vector: &[],
                norm: 0.0,
            }; 4];
            let mut batch_len = 0usize;
            for &mate in mates {
                if self.levels[mate as usize] >= layer {
                    batch_ids[batch_len] = mate;
                    batch_rows[batch_len] = Candidate {
                        vector: vectors.row(mate),
                        norm: vectors.norm(mate),
                    };
                    batch_len += 1;
                    if batch_len == 4 {
                        let mut scores = [0.0f32; 4];
                        crate::flat::score_candidates(&query, &batch_rows, &mut scores);
                        for j in 0..4 {
                            let score = scores[j];
                            candidates.push(Cand {
                                key: order_key(self.metric, score),
                                score,
                                row: batch_ids[j],
                            });
                        }
                        batch_len = 0;
                    }
                }
            }
            if batch_len > 0 {
                let mut scores = [0.0f32; 4];
                crate::flat::score_candidates(
                    &query,
                    &batch_rows[..batch_len],
                    &mut scores[..batch_len],
                );
                for j in 0..batch_len {
                    let score = scores[j];
                    candidates.push(Cand {
                        key: order_key(self.metric, score),
                        score,
                        row: batch_ids[j],
                    });
                }
            }
            if candidates.len() > found.len() {
                candidates.sort();
                candidates.truncate(self.params.ef_construction);
            }
            let selected = self.select(vectors, &candidates, self.params.m);
            plan.push((layer, selected.iter().map(|c| c.row).collect()));
            if !found.is_empty() {
                entries = found;
            }
        }
        plan
    }

    /// `row` 在 `layer` 的邻居表依次加入 `news` 后的结果：未满则追加，满则按启发式重选。距离都从 `row` 一侧
    /// 计算：COSINE 的两个方向不逐位对称。
    ///
    /// 0052 支柱 2.2：进入重选后缓存已有邻居的 `Vec<Cand>` 避免 `news.len() > 1` 时反复重算旧邻居距离；
    /// 若上一次 `select` 返回不足 `cap` 个邻居，下一条 `new` 仍按原顺序仅尾部追加（不排序、不重选），
    /// 满 `cap` 后再重选，与原实现逐边逐序等价。
    fn relinked(&self, vectors: Vectors<'_>, row: u32, layer: u8, news: &[u32]) -> Vec<u32> {
        let cap = self.cap(layer);
        let existing = self.neighbors(row, layer);
        if existing.len() + news.len() <= cap {
            let mut ids = Vec::with_capacity(existing.len() + news.len());
            ids.extend_from_slice(existing);
            ids.extend_from_slice(news);
            return ids;
        }
        let mut ids = Vec::with_capacity(cap);
        ids.extend_from_slice(existing);
        let query = Query::new(self.metric, vectors.row(row));
        let mut cached: Option<Vec<Cand>> = None;
        for &new in news {
            if let Some(cands) = cached.as_mut() {
                let new_cand = self.cand(&query, vectors, new);
                if cands.len() < cap {
                    cands.push(new_cand);
                } else {
                    cands.push(new_cand);
                    cands.sort();
                    *cands = self.select(vectors, cands, cap);
                }
            } else if ids.len() < cap {
                ids.push(new);
            } else {
                let mut cands = Vec::with_capacity(ids.len() + 1);
                let mut k = 0;
                while k + 4 <= ids.len() {
                    let rows = [
                        Candidate {
                            vector: vectors.row(ids[k]),
                            norm: vectors.norm(ids[k]),
                        },
                        Candidate {
                            vector: vectors.row(ids[k + 1]),
                            norm: vectors.norm(ids[k + 1]),
                        },
                        Candidate {
                            vector: vectors.row(ids[k + 2]),
                            norm: vectors.norm(ids[k + 2]),
                        },
                        Candidate {
                            vector: vectors.row(ids[k + 3]),
                            norm: vectors.norm(ids[k + 3]),
                        },
                    ];
                    let mut scores = [0.0f32; 4];
                    crate::flat::score_candidates(&query, &rows, &mut scores);
                    for j in 0..4 {
                        let score = scores[j];
                        cands.push(Cand {
                            key: order_key(self.metric, score),
                            score,
                            row: ids[k + j],
                        });
                    }
                    k += 4;
                }
                for &id in &ids[k..] {
                    cands.push(self.cand(&query, vectors, id));
                }
                cands.push(self.cand(&query, vectors, new));
                cands.sort();
                cached = Some(self.select(vectors, &cands, cap));
            }
        }
        match cached {
            Some(cands) => cands.into_iter().map(|c| c.row).collect(),
            None => ids,
        }
    }

    /// hnswlib 的启发式：按与目标的距离升序考察，候选比任何已选邻居更接近目标时才保留。输入须已升序。
    fn select(&self, vectors: Vectors<'_>, sorted: &[Cand], limit: usize) -> Vec<Cand> {
        if sorted.len() <= limit {
            return sorted.to_vec();
        }
        let mut kept: Vec<Cand> = Vec::with_capacity(limit);
        for &cand in sorted {
            if kept.len() >= limit {
                break;
            }
            let query = Query::new(self.metric, vectors.row(cand.row));
            let diverse = kept.iter().all(|s| {
                let between = self.cand(&query, vectors, s.row);
                between.key.total_cmp(&cand.key) != Ordering::Less
            });
            if diverse {
                kept.push(cand);
            }
        }
        kept
    }
}

impl Graph {
    /// 按行号顺序分批插入 `present` 为真的行（0041 第 6 步，0052 支柱 2/3）。每批开始前检查 `cancelled`，
    /// 返回 true 时放弃构建、返回 None；行数或 CSR 偏移超出 u32 时同样返回 None，调用方走 FLAT。
    /// `workers` 在每批开始时给出可用的线程数（含调用线程），只决定工作怎么分，不进入结果：任意线程数建出同一张图。
    pub(crate) fn build(
        metric: Metric,
        vectors: Vectors<'_>,
        params: Params,
        seed: u64,
        present: &dyn Fn(u32) -> bool,
        cancelled: &dyn Fn() -> bool,
        workers: &dyn Fn() -> usize,
    ) -> Option<Graph> {
        Self::build_with(
            metric, vectors, params, seed, present, cancelled, workers, BATCHING,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_with(
        metric: Metric,
        vectors: Vectors<'_>,
        params: Params,
        seed: u64,
        present: &dyn Fn(u32) -> bool,
        cancelled: &dyn Fn() -> bool,
        workers: &dyn Fn() -> usize,
        batching: Batching,
    ) -> Option<Graph> {
        BuilderGraph::build_with(
            metric, vectors, params, seed, present, cancelled, workers, batching,
        )?
        .into_graph()
    }

    pub(crate) fn metric(&self) -> Metric {
        self.metric
    }

    pub(crate) fn rows(&self) -> u32 {
        self.rows
    }

    /// 取前 k 个允许的行。实际束宽为 `max(ef, k)`（0041「已确认的取舍」第 7 项，上界由调用方截到有效行数）。
    /// `budget` 为距离计算次数上限，超过时返回 [`Search::OverBudget`]。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn search(
        &self,
        query: &Query<'_>,
        vectors: Vectors<'_>,
        k: usize,
        ef: usize,
        allowed: Option<&dyn Fn(u32) -> bool>,
        budget: Option<u64>,
        scratch: &mut Scratch,
    ) -> Search {
        let Some(entry) = self.entry else {
            return Search::Hits(Vec::new());
        };
        if k == 0 {
            return Search::Hits(Vec::new());
        }
        let mut evals = 0u64;
        let mut nearest = cand_of(self.metric, query, vectors, entry);
        let mut layer = self.max_level;
        while layer > 0 {
            nearest = greedy_on(self, query, vectors, nearest, layer, &mut evals);
            layer -= 1;
        }
        let Some(found) = search_layer_on(
            self,
            query,
            vectors,
            &[nearest],
            ef.max(k),
            0,
            allowed,
            scratch,
            &mut evals,
            budget.unwrap_or(u64::MAX),
        ) else {
            return Search::OverBudget;
        };
        Search::Hits(
            found
                .into_iter()
                .take(k)
                .map(|c| (c.score, c.row))
                .collect(),
        )
    }
}

/// 图文件（`indexes/<stem>.<字段>.hnsw.mlrs`，0041 第 3 步）的身份：读入时任何一项与当前段不符，
/// 文件就作废、重建。图文件是缓存，不是真值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileKey {
    pub metric: Metric,
    pub dim: u32,
    pub params: Params,
    pub rows: u32,
    /// 段数据文件名（不含目录）与字节数：段文件被替换时图随之作废。
    pub segment: String,
    pub segment_len: u64,
    /// 段内 `_seq` 按行序的摘要。3.x 的 compaction 只避开磁盘上仍存在的文件名，旧段被回收后同名可以
    /// 再次出现；`_seq` 逐行分配，同一序列意味着同样的行与行序，文件名与字节数相同也能区分内容。
    pub seqs: u64,
}

const MAGIC: &[u8; 8] = b"MLRSHNSW";
/// 图文件格式版本（规则 8，登记在 0002；0052 支柱 3 由定长 v1 升至紧凑 CSR v2）。
/// 改动编码或图的含义时递增；旧版本文件读入时作废、重建。
const FORMAT_VERSION: u32 = 2;

fn metric_code(metric: Metric) -> u8 {
    match metric {
        Metric::L2 => 0,
        Metric::Ip => 1,
        Metric::Cosine => 2,
        Metric::Bm25 => 3,
    }
}

/// 非密码学校验和：按 8 字节一组乘法混合，尾部补零。只用来发现截断与损坏。
fn checksum(bytes: &[u8]) -> u64 {
    let mut h = 0x243F_6A88_85A3_08D3u64 ^ bytes.len() as u64;
    let (words, tail) = bytes.as_chunks::<8>();
    for w in words {
        h = (h ^ u64::from_le_bytes(*w))
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(29);
    }
    let mut last = [0u8; 8];
    last[..tail.len()].copy_from_slice(tail);
    h = (h ^ u64::from_le_bytes(last)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^ (h >> 32)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let out = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(out)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)?.try_into().ok().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8)?.try_into().ok().map(u64::from_le_bytes)
    }
    fn words(&mut self) -> Option<Vec<u32>> {
        let len = usize::try_from(self.u64()?).ok()?;
        let raw = self.take(len.checked_mul(4)?)?;
        Some(
            raw.as_chunks::<4>()
                .0
                .iter()
                .map(|w| u32::from_le_bytes(*w))
                .collect(),
        )
    }
}

impl Graph {
    /// 测试用：入口不可达的同一张图，检索返回空结果。
    #[cfg(test)]
    pub(crate) fn unreachable(&self) -> Graph {
        Graph {
            entry: None,
            ..self.clone()
        }
    }

    pub(crate) fn encode(&self, key: &FileKey) -> Vec<u8> {
        let words_total = self.layer0_offsets.len()
            + self.layer0_edges.len()
            + self.upper_nodes.len()
            + self.upper_layer_offsets.len()
            + self.upper_edge_offsets.len()
            + self.upper_edges.len();
        let mut out = Vec::with_capacity(4 * words_total + 160);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        Self::encode_key(&mut out, key);
        out.extend_from_slice(&self.entry.unwrap_or(u32::MAX).to_le_bytes());
        out.push(self.max_level);
        for words in [
            &self.layer0_offsets,
            &self.layer0_edges,
            &self.upper_nodes,
            &self.upper_layer_offsets,
            &self.upper_edge_offsets,
            &self.upper_edges,
        ] {
            out.extend_from_slice(&(words.len() as u64).to_le_bytes());
            for w in words.iter() {
                out.extend_from_slice(&w.to_le_bytes());
            }
        }
        let sum = checksum(&out);
        out.extend_from_slice(&sum.to_le_bytes());
        out
    }

    fn encode_key(out: &mut Vec<u8>, key: &FileKey) {
        out.push(metric_code(key.metric));
        for v in [
            key.dim,
            key.params.m as u32,
            key.params.ef_construction as u32,
            key.rows,
            key.segment.len() as u32,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(key.segment.as_bytes());
        out.extend_from_slice(&key.segment_len.to_le_bytes());
        out.extend_from_slice(&key.seqs.to_le_bytes());
    }

    /// 校验和、身份与结构全部无误时返回图；否则 None（调用方重建）。结构检查保证解码出的 CSR 图在
    /// 检索时绝不越界、绝不 panic：偏移单调性、邻居数上限、邻居行号范围、上层节点严格升序及层级一致。
    pub(crate) fn decode(bytes: &[u8], key: &FileKey) -> Option<Graph> {
        let (body, sum) = bytes.split_at_checked(bytes.len().checked_sub(8)?)?;
        if checksum(body) != u64::from_le_bytes(sum.try_into().ok()?) {
            return None;
        }
        let mut r = Reader { bytes: body, at: 0 };
        if r.take(8)? != MAGIC || r.u32()? != FORMAT_VERSION {
            return None;
        }
        let mut expected = Vec::new();
        Self::encode_key(&mut expected, key);
        if r.take(expected.len())? != expected.as_slice() {
            return None;
        }
        let m = key.params.m;
        if m < 2 || key.params.ef_construction == 0 {
            return None;
        }
        let rows = key.rows;
        let entry = match r.u32()? {
            u32::MAX => None,
            e => Some(e),
        };
        let max_level = r.u8()?;
        let layer0_offsets = r.words()?;
        let layer0_edges = r.words()?;
        let upper_nodes = r.words()?;
        let upper_layer_offsets = r.words()?;
        let upper_edge_offsets = r.words()?;
        let upper_edges = r.words()?;
        if r.at != body.len() {
            return None;
        }
        let graph = Graph {
            metric: key.metric,
            params: key.params,
            rows,
            entry,
            max_level,
            layer0_offsets,
            layer0_edges,
            upper_nodes,
            upper_layer_offsets,
            upper_edge_offsets,
            upper_edges,
        };
        graph.is_well_formed().then_some(graph)
    }

    fn is_well_formed(&self) -> bool {
        let m = self.params.m;
        let rows = self.rows as usize;
        // 规则 1：参数与最大层级上限。
        if m < 2 || self.params.ef_construction == 0 || self.max_level > MAX_LEVEL {
            return false;
        }
        // 规则 2：第 0 层 CSR 偏移长度、首尾、单调不降、度上限 <= 2M、边行号 < rows。
        if Some(self.layer0_offsets.len()) != rows.checked_add(1)
            || self.layer0_offsets[0] != 0
            || self.layer0_offsets.last().copied().map(|n| n as usize)
                != Some(self.layer0_edges.len())
        {
            return false;
        }
        let cap0 = 2 * m;
        for w in self.layer0_offsets.windows(2) {
            if w[0] > w[1] || (w[1] - w[0]) as usize > cap0 {
                return false;
            }
        }
        if self.layer0_edges.iter().any(|&n| (n as usize) >= rows) {
            return false;
        }
        // 规则 3：upper_nodes 严格升序且全 < rows。
        if self.upper_nodes.iter().any(|&n| (n as usize) >= rows)
            || self.upper_nodes.windows(2).any(|w| w[0] >= w[1])
        {
            return false;
        }
        // 规则 4：upper_layer_offsets 长度、首为 0、严格递增且每节点层数 1 <= level <= max_level。
        if Some(self.upper_layer_offsets.len()) != self.upper_nodes.len().checked_add(1)
            || self.upper_layer_offsets[0] != 0
        {
            return false;
        }
        let max_level_u32 = u32::from(self.max_level);
        for w in self.upper_layer_offsets.windows(2) {
            if w[0] >= w[1] || (w[1] - w[0]) > max_level_u32 {
                return false;
            }
        }
        // 规则 5：upper_edge_offsets 长度、首尾、单调不降、度上限 <= M。
        let Some(total_upper_layers) = self.upper_layer_offsets.last().copied().map(|n| n as usize)
        else {
            return false;
        };
        if Some(self.upper_edge_offsets.len()) != total_upper_layers.checked_add(1)
            || self.upper_edge_offsets[0] != 0
            || self.upper_edge_offsets.last().copied().map(|n| n as usize)
                != Some(self.upper_edges.len())
        {
            return false;
        }
        for w in self.upper_edge_offsets.windows(2) {
            if w[0] > w[1] || (w[1] - w[0]) as usize > m {
                return false;
            }
        }
        // 规则 6：上层每条邻居边必须指向 upper_nodes 中且层级 >= 当前层的节点。
        let upper_level = |row: u32| -> Option<u8> {
            let idx = self.upper_nodes.binary_search(&row).ok()?;
            let diff = self.upper_layer_offsets[idx + 1] - self.upper_layer_offsets[idx];
            u8::try_from(diff).ok()
        };
        for idx in 0..self.upper_nodes.len() {
            let lstart = self.upper_layer_offsets[idx] as usize;
            let lend = self.upper_layer_offsets[idx + 1] as usize;
            for offset in 0..(lend - lstart) {
                let layer = (offset + 1) as u8;
                let slot = lstart + offset;
                let estart = self.upper_edge_offsets[slot] as usize;
                let eend = self.upper_edge_offsets[slot + 1] as usize;
                for &n in &self.upper_edges[estart..eend] {
                    if !upper_level(n).is_some_and(|lvl| lvl >= layer) {
                        return false;
                    }
                }
            }
        }
        // 规则 7：entry 与 max_level / 空图 / 上层节点一致性。
        match self.entry {
            None => {
                self.max_level == 0 && self.layer0_edges.is_empty() && self.upper_nodes.is_empty()
            }
            Some(e) => {
                if (e as usize) >= rows {
                    return false;
                }
                if self.max_level == 0 {
                    self.upper_nodes.is_empty()
                } else {
                    upper_level(e) == Some(self.max_level)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flat;

    const DIM: usize = 16;

    fn data(rows: usize, seed: u64) -> Vec<f32> {
        let mut rng = SplitMix(seed);
        (0..rows * DIM)
            .map(|_| (rng.unit() as f32) * 2.0 - 1.0)
            .collect()
    }

    fn norms(values: &[f32], dim: usize) -> Vec<f32> {
        values.chunks(dim).map(flat::norm).collect()
    }

    fn vecs<'a>(values: &'a [f32], norms: &'a [f32]) -> Vectors<'a> {
        Vectors::new(values, norms, DIM, 1, 0).expect("valid layout")
    }

    fn params() -> Params {
        Params {
            m: DEFAULT_M,
            ef_construction: DEFAULT_EF_CONSTRUCTION,
        }
    }

    fn build(metric: Metric, values: &[f32], norms: &[f32]) -> Graph {
        let v = vecs(values, norms);
        Graph::build(metric, v, params(), 7, &|_| true, &|| false, &|| 3).expect("not cancelled")
    }

    /// FLAT 真值：对 `allowed` 的行打分，按 rank 排序、平局按行号，取前 k。
    fn exact(
        metric: Metric,
        values: &[f32],
        norms: &[f32],
        q: &[f32],
        k: usize,
        allowed: &dyn Fn(u32) -> bool,
    ) -> Vec<(f32, u32)> {
        let query = Query::new(metric, q);
        let mut all: Vec<(f32, u32)> = (0..(values.len() / DIM) as u32)
            .filter(|&r| allowed(r))
            .map(|r| {
                let i = r as usize;
                (query.score(&values[i * DIM..(i + 1) * DIM], norms[i]), r)
            })
            .collect();
        all.sort_by(|a, b| flat::rank(metric, a.0, b.0).then(a.1.cmp(&b.1)));
        all.truncate(k);
        all
    }

    fn hits(s: Search) -> Vec<(f32, u32)> {
        match s {
            Search::Hits(h) => h,
            Search::OverBudget => panic!("over budget"),
        }
    }

    fn bits(v: &[(f32, u32)]) -> Vec<(u32, u32)> {
        v.iter().map(|(s, r)| (s.to_bits(), *r)).collect()
    }

    #[test]
    fn beam_covering_every_row_matches_flat_bit_for_bit() {
        let values = data(300, 1);
        let n = norms(&values, DIM);
        let queries = data(20, 2);
        for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
            let g = build(metric, &values, &n);
            let v = vecs(&values, &n);
            let mut scratch = Scratch::new();
            for q in queries.chunks(DIM) {
                let query = Query::new(metric, q);
                let got = hits(g.search(&query, v, 10, 300, None, None, &mut scratch));
                let want = exact(metric, &values, &n, q, 10, &|_| true);
                assert_eq!(bits(&got), bits(&want), "{metric:?}");
            }
        }
    }

    #[test]
    fn every_returned_score_is_the_flat_score_and_order_follows_rank() {
        let values = data(2000, 3);
        let n = norms(&values, DIM);
        let queries = data(30, 4);
        for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
            let g = build(metric, &values, &n);
            let v = vecs(&values, &n);
            let mut scratch = Scratch::new();
            for q in queries.chunks(DIM) {
                let query = Query::new(metric, q);
                let got = hits(g.search(&query, v, 10, 64, None, None, &mut scratch));
                assert_eq!(got.len(), 10);
                for (score, row) in &got {
                    let i = *row as usize;
                    let want = query.score(&values[i * DIM..(i + 1) * DIM], n[i]);
                    assert_eq!(score.to_bits(), want.to_bits());
                }
                assert!(got.windows(2).all(|w| {
                    flat::rank(metric, w[0].0, w[1].0).then(w[0].1.cmp(&w[1].1)) == Ordering::Less
                }));
            }
        }
    }

    #[test]
    fn recall_is_high_with_default_parameters() {
        let values = data(5000, 5);
        let n = norms(&values, DIM);
        let queries = data(50, 6);
        let g = build(Metric::L2, &values, &n);
        let v = vecs(&values, &n);
        let mut scratch = Scratch::new();
        let mut hit = 0;
        for q in queries.chunks(DIM) {
            let query = Query::new(Metric::L2, q);
            let got = hits(g.search(&query, v, 10, 64, None, None, &mut scratch));
            let want = exact(Metric::L2, &values, &n, q, 10, &|_| true);
            hit += got
                .iter()
                .filter(|h| want.iter().any(|w| w.1 == h.1))
                .count();
        }
        let recall = hit as f64 / 500.0;
        assert!(recall >= 0.95, "recall {recall}");
    }

    #[test]
    fn building_twice_gives_the_same_graph_and_the_seed_matters() {
        let values = data(1500, 7);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let a = Graph::build(Metric::L2, v, params(), 11, &|_| true, &|| false, &|| 3);
        let b = Graph::build(Metric::L2, v, params(), 11, &|_| true, &|| false, &|| 3);
        let c = Graph::build(Metric::L2, v, params(), 12, &|_| true, &|| false, &|| 3);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    fn assert_csr_matches_builder(b: &BuilderGraph, g: &Graph) {
        assert!(g.is_well_formed());
        assert_eq!(g.metric, b.metric);
        assert_eq!(g.params, b.params);
        assert_eq!(g.rows, b.rows);
        assert_eq!(g.entry, b.entry);
        assert_eq!(g.max_level, b.max_level);
        for row in 0..b.rows {
            let level = b.levels[row as usize];
            if level == ABSENT {
                assert!(g.neighbors(row, 0).is_empty());
                assert!(g.upper_nodes.binary_search(&row).is_err());
                continue;
            }
            assert_eq!(
                g.neighbors(row, 0),
                b.neighbors(row, 0),
                "row={row} layer=0"
            );
            for layer in 1..=level {
                assert_eq!(
                    g.neighbors(row, layer),
                    b.neighbors(row, layer),
                    "row={row} layer={layer}"
                );
            }
            if level < MAX_LEVEL {
                assert!(g.neighbors(row, level + 1).is_empty());
            }
        }
    }

    /// 图结构的固定摘要：x86_64 与 aarch64 上必须相同（0041 第 2 节「构建可重复」）。
    /// 0052 支柱 2/3：在 `BuilderGraph` 上复核与 0041 第 6 步逐位一致的固定摘要，证明优化零算法漂移，
    /// 再逐节点逐层校验压缩后的 CSR [`Graph`] 邻接完全一致。
    #[test]
    fn graph_is_identical_across_platforms() {
        let values = data(800, 9);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let mut digest = 0xcbf2_9ce4_8422_2325u64;
        for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
            let b = BuilderGraph::build_with(
                metric,
                v,
                params(),
                7,
                &|_| true,
                &|| false,
                &|| 3,
                BATCHING,
            )
            .expect("built");
            fold_builder(&mut digest, &b);
            let g = b.clone().into_graph().expect("csr");
            assert_csr_matches_builder(&b, &g);
        }
        assert_eq!(
            digest, 0x39e74349c62af0a4,
            "update the pinned digest only after checking both architectures"
        );
    }

    /// 同上，规模足以走到批上限 256、M=3 使层数多、批内常有行高于冻结图的最高层，并含不在图中的行。
    #[test]
    fn large_graph_is_identical_across_platforms() {
        let values = data(6000, 51);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let mut digest = 0xcbf2_9ce4_8422_2325u64;
        for metric in [Metric::L2, Metric::Cosine] {
            let b = BuilderGraph::build_with(
                metric,
                v,
                small(),
                5,
                &|r| r % 11 != 4,
                &|| false,
                &|| 4,
                BATCHING,
            )
            .expect("built");
            assert!(b.max_level >= 5, "{}", b.max_level);
            fold_builder(&mut digest, &b);
            let g = b.clone().into_graph().expect("csr");
            assert_csr_matches_builder(&b, &g);
        }
        assert_eq!(
            digest, 0x9466f9d67fbee1e7,
            "update the pinned digest only after checking both architectures"
        );
    }

    fn fold_builder(digest: &mut u64, g: &BuilderGraph) {
        let mut words: Vec<u32> = vec![g.entry.unwrap_or(u32::MAX), g.max_level.into()];
        words.extend(g.levels.iter().map(|&l| u32::from(l)));
        words.extend(&g.layer0);
        words.extend(&g.upper_start);
        words.extend(&g.upper);
        for w in words {
            for b in w.to_le_bytes() {
                *digest ^= u64::from(b);
                *digest = digest.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }

    /// 层数多、建得快的参数。
    fn small() -> Params {
        Params {
            m: 3,
            ef_construction: 40,
        }
    }

    /// 任务再少也起线程，让小批也走并行分支。
    const EAGER: Batching = Batching {
        min_plans: 1,
        min_groups: 1,
        ..BATCHING
    };

    impl BuilderGraph {
        /// 第 6 步之前的逐行插入（每行搜索后立即回连），作为批并行的对照。
        fn insert_one(&mut self, vectors: Vectors<'_>, row: u32, scratch: &mut Scratch) {
            let level = self.levels[row as usize];
            let Some(entry) = self.entry else {
                self.entry = Some(row);
                self.max_level = level;
                return;
            };
            let query = Query::new(self.metric, vectors.row(row));
            let mut nearest = self.cand(&query, vectors, entry);
            let mut layer = self.max_level;
            while layer > level {
                nearest = greedy_on(self, &query, vectors, nearest, layer, &mut 0);
                layer -= 1;
            }
            let mut entries = vec![nearest];
            for layer in (0..=level.min(self.max_level)).rev() {
                let found = search_layer_on(
                    self,
                    &query,
                    vectors,
                    &entries,
                    self.params.ef_construction,
                    layer,
                    None,
                    scratch,
                    &mut 0,
                    u64::MAX,
                )
                .expect("no budget");
                let selected = self.select(vectors, &found, self.params.m);
                let ids: Vec<u32> = selected.iter().map(|c| c.row).collect();
                self.set_neighbors(row, layer, &ids);
                for neighbor in &selected {
                    let linked = self.relinked(vectors, neighbor.row, layer, &[row]);
                    self.set_neighbors(neighbor.row, layer, &linked);
                }
                entries = found;
            }
            if level > self.max_level {
                self.max_level = level;
                self.entry = Some(row);
            }
        }
    }

    fn row_by_row_builder(
        metric: Metric,
        v: Vectors<'_>,
        params: Params,
        seed: u64,
        present: &dyn Fn(u32) -> bool,
    ) -> BuilderGraph {
        let mut g = BuilderGraph::empty(metric, v, params, seed, present).expect("fits");
        let mut scratch = Scratch::new();
        for row in 0..g.rows {
            if g.levels[row as usize] != ABSENT {
                g.insert_one(v, row, &mut scratch);
            }
        }
        g
    }

    fn row_by_row(
        metric: Metric,
        v: Vectors<'_>,
        params: Params,
        seed: u64,
        present: &dyn Fn(u32) -> bool,
    ) -> Graph {
        row_by_row_builder(metric, v, params, seed, present)
            .into_graph()
            .expect("csr")
    }

    /// 批大小恒为 1 时，三个阶段合起来与逐行插入逐步相同（0041 第 6 步「确定性」）：建出的图逐字节相同，
    /// 含不在图中的行与新最高层频繁出现的小 M；第 6 步之前的固定摘要也由此复现。
    #[test]
    fn batches_of_one_reproduce_row_by_row_insertion() {
        let one = Batching { max: 1, ..EAGER };
        let values = data(3000, 41);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let present = |r: u32| r % 5 != 2;
        for (metric, params) in [
            (Metric::L2, params()),
            (Metric::Ip, small()),
            (
                Metric::Cosine,
                Params {
                    m: 2,
                    ef_construction: 16,
                },
            ),
        ] {
            let batched =
                BuilderGraph::build_with(metric, v, params, 9, &present, &|| false, &|| 3, one)
                    .expect("built");
            assert_eq!(
                batched,
                row_by_row_builder(metric, v, params, 9, &present),
                "{metric:?}"
            );
            assert_eq!(
                batched.into_graph().expect("csr"),
                row_by_row(metric, v, params, 9, &present),
                "{metric:?}"
            );
        }
        let values = data(800, 9);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let mut digest = 0xcbf2_9ce4_8422_2325u64;
        for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
            let b =
                BuilderGraph::build_with(metric, v, params(), 7, &|_| true, &|| false, &|| 2, one)
                    .expect("built");
            fold_builder(&mut digest, &b);
        }
        assert_eq!(
            digest, 0x235724962902a104,
            "the pinned digest before batching"
        );
    }

    /// 线程数只决定工作怎么分：1、2、3、8 条线程建出同一张图。规模走到批上限，含不在图中的行、
    /// 三种度量与多层。
    #[test]
    fn any_worker_count_builds_the_same_graph() {
        let values = data(6000, 43);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let present = |r: u32| r % 9 != 1;
        for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
            let build = |workers: usize| {
                Graph::build_with(
                    metric,
                    v,
                    small(),
                    3,
                    &present,
                    &|| false,
                    &|| workers,
                    EAGER,
                )
                .expect("built")
            };
            let one = build(1);
            assert!(one.is_well_formed());
            assert!(one.max_level >= 5, "{}", one.max_level);
            let counts: &[usize] = if metric == Metric::L2 {
                &[2, 3, 8]
            } else {
                &[3]
            };
            for &workers in counts {
                assert_eq!(build(workers), one, "{metric:?} {workers}");
            }
        }
    }

    fn gauss(rng: &mut SplitMix) -> f32 {
        let (u1, u2) = (rng.unit(), rng.unit());
        ((-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()) as f32
    }

    /// 按簇连续写入（每簇 100 行，远小于批上限）：批内行彼此是真近邻。批并行若不并入本批行号更小的行，
    /// recall@10 从 1.0 降到约 0.66（0041 第 6 步「算法」），这里要求不低于逐行插入减 0.02。
    #[test]
    fn clustered_rows_written_in_order_keep_recall() {
        let (rows, clusters) = (8000, 80);
        let mut rng = SplitMix(61);
        let centers: Vec<f32> = (0..clusters * DIM).map(|_| gauss(&mut rng) * 3.0).collect();
        let mut values = Vec::with_capacity(rows * DIM);
        for i in 0..rows {
            let c = i * clusters / rows;
            values.extend((0..DIM).map(|d| centers[c * DIM + d] + gauss(&mut rng) * 0.7));
        }
        let mut queries = Vec::new();
        for _ in 0..100 {
            let c = (rng.next() as usize) % clusters;
            queries.extend((0..DIM).map(|d| centers[c * DIM + d] + gauss(&mut rng) * 0.7));
        }
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let params = Params {
            m: 16,
            ef_construction: 100,
        };
        let recall = |g: &Graph| {
            let mut scratch = Scratch::new();
            let mut hit = 0;
            for q in queries.chunks(DIM) {
                let query = Query::new(Metric::L2, q);
                let got = hits(g.search(&query, v, 10, 64, None, None, &mut scratch));
                let want = exact(Metric::L2, &values, &n, q, 10, &|_| true);
                hit += got
                    .iter()
                    .filter(|h| want.iter().any(|w| w.1 == h.1))
                    .count();
            }
            hit as f64 / 1000.0
        };
        let batched =
            Graph::build(Metric::L2, v, params, 1, &|_| true, &|| false, &|| 3).expect("built");
        let base = recall(&row_by_row(Metric::L2, v, params, 1, &|_| true));
        let got = recall(&batched);
        assert!(got >= base - 0.02, "batched {got} row by row {base}");
    }

    /// 每批可用的线程数在批之间变化（在建的图数变化时），图不变；第一个在图中的行不是 0 号、只有一两行、
    /// 全不在图中，都与逐行插入相同。
    #[test]
    fn varying_workers_and_leading_absent_rows_do_not_change_the_graph() {
        let values = data(3000, 53);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let present = |r: u32| r >= 3 && r % 7 != 5;
        let turns = std::cell::Cell::new(0usize);
        let varying = || {
            turns.set(turns.get() + 1);
            [1, 8, 2, 5, 3][turns.get() % 5]
        };
        let a = Graph::build_with(
            Metric::Ip,
            v,
            small(),
            6,
            &present,
            &|| false,
            &varying,
            EAGER,
        )
        .expect("built");
        let b = Graph::build_with(Metric::Ip, v, small(), 6, &present, &|| false, &|| 1, EAGER)
            .expect("built");
        assert!(turns.get() > 5);
        assert_eq!(a, b);
        let one = Batching { max: 1, ..EAGER };
        for present in [
            &present as &dyn Fn(u32) -> bool,
            &|r: u32| r == 17 || r == 2900,
            &|r: u32| r == 1234,
            &|_: u32| false,
        ] {
            let g = Graph::build_with(Metric::L2, v, small(), 6, present, &|| false, &|| 3, one)
                .expect("built");
            assert_eq!(g, row_by_row(Metric::L2, v, small(), 6, present));
        }
    }

    /// 全不在图中时也先检查取消，与此前逐行插入一致。
    #[test]
    fn cancellation_is_checked_even_without_rows() {
        let values = data(10, 55);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        assert!(Graph::build(Metric::L2, v, params(), 1, &|_| false, &|| true, &|| 2).is_none());
        assert!(Graph::build(Metric::L2, v, params(), 1, &|_| false, &|| false, &|| 2).is_some());
    }

    #[test]
    fn prefetch_covers_every_cache_line_of_the_row() {
        assert_eq!(cache_lines(0, 512), (0, 8));
        assert_eq!(cache_lines(4, 512), (4, 9));
        assert_eq!(cache_lines(60, 4), (60, 1));
        assert_eq!(cache_lines(60, 8), (60, 2));
        assert_eq!(cache_lines(128, 64), (0, 1));
        assert_eq!(cache_lines(65, 0), (1, 1));
    }

    fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !cond() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    /// 调用线程自己 panic 时，常驻作用域线程池经 PoolShutdown 唤醒活跃与休眠辅助线程并等全部汇合后再传播。
    #[test]
    fn a_panicking_caller_waits_for_the_helpers() {
        // 覆盖全员活跃（4/4）与部分辅助线程休眠在 worker_cv（先 4 后 2）两条唤醒路径。
        for &(warmup_workers, active_workers) in &[(0usize, 4usize), (4usize, 2usize)] {
            let active_helpers = active_workers - 1;
            for _ in 0..10 {
                let entered = AtomicUsize::new(0);
                let finished = AtomicUsize::new(0);
                let timed_out = AtomicBool::new(false);
                let phase = AtomicUsize::new(0);
                let caller = std::thread::current().id();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let work = |_: &(),
                                next: &AtomicUsize,
                                aborted: &AtomicBool,
                                n: usize,
                                _: &mut Scratch| {
                        if phase.load(AtomicOrdering::Acquire) == 0 {
                            return claim_loop(next, aborted, n, |_| ());
                        }
                        if std::thread::current().id() == caller {
                            if !wait_until(|| {
                                entered.load(AtomicOrdering::SeqCst) >= active_helpers
                            }) {
                                timed_out.store(true, AtomicOrdering::SeqCst);
                            }
                            panic!("injected caller panic");
                        }
                        claim_loop(next, aborted, n, |_| {
                            entered.fetch_add(1, AtomicOrdering::SeqCst);
                            if !wait_until(|| {
                                aborted.load(AtomicOrdering::Acquire)
                                    || timed_out.load(AtomicOrdering::Acquire)
                            }) {
                                timed_out.store(true, AtomicOrdering::SeqCst);
                            }
                            std::thread::sleep(std::time::Duration::from_millis(1));
                            finished.fetch_add(1, AtomicOrdering::SeqCst);
                        })
                    };
                    with_scoped_pool(&work, |pool| {
                        if warmup_workers > 0 {
                            let _ = pool.run(warmup_workers, 16, 1, ());
                        }
                        phase.store(1, AtomicOrdering::Release);
                        pool.run(active_workers, 64, 1, ())
                    })
                }));
                assert!(outcome.is_err());
                assert!(!timed_out.load(AtomicOrdering::SeqCst));
                assert_eq!(finished.load(AtomicOrdering::SeqCst), active_helpers);
                std::thread::sleep(std::time::Duration::from_millis(2));
                assert_eq!(finished.load(AtomicOrdering::SeqCst), active_helpers);
            }
        }
    }

    /// 工作线程 panic：其余线程汇合后在调用线程继续传播，不挂住。
    #[test]
    fn a_panicking_worker_propagates_after_the_others_join() {
        for bad in [0, 37, 99] {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let work = |_: &(),
                            next: &AtomicUsize,
                            aborted: &AtomicBool,
                            n: usize,
                            _: &mut Scratch| {
                    claim_loop(next, aborted, n, |i| {
                        assert_ne!(i, bad, "injected worker panic");
                        i
                    })
                };
                with_scoped_pool(&work, |pool| pool.run(4, 100, 1, ()))
            }));
            assert!(outcome.is_err(), "{bad}");
        }
        // 确定性强制由非调用线程（辅助工作线程）触发 panic，验证 pool_worker 捕获、唤醒同伴并经主线程传播。
        for _ in 0..10 {
            let caller = std::thread::current().id();
            let fired = AtomicBool::new(false);
            let other_entered = AtomicUsize::new(0);
            let other_finished = AtomicUsize::new(0);
            let timed_out = AtomicBool::new(false);
            let worker_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let work = |_: &(),
                            next: &AtomicUsize,
                            aborted: &AtomicBool,
                            n: usize,
                            _: &mut Scratch| {
                    if std::thread::current().id() == caller {
                        if !wait_until(|| aborted.load(AtomicOrdering::Acquire)) {
                            timed_out.store(true, AtomicOrdering::SeqCst);
                        }
                        return Vec::new();
                    }
                    claim_loop(next, aborted, n, |i| {
                        if !fired.swap(true, AtomicOrdering::AcqRel) {
                            if !wait_until(|| other_entered.load(AtomicOrdering::SeqCst) >= 2) {
                                timed_out.store(true, AtomicOrdering::SeqCst);
                            }
                            panic!("forced helper worker panic at {i}");
                        }
                        other_entered.fetch_add(1, AtomicOrdering::SeqCst);
                        if !wait_until(|| {
                            aborted.load(AtomicOrdering::Acquire)
                                || timed_out.load(AtomicOrdering::Acquire)
                        }) {
                            timed_out.store(true, AtomicOrdering::SeqCst);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        other_finished.fetch_add(1, AtomicOrdering::SeqCst);
                        i
                    })
                };
                with_scoped_pool(&work, |pool| pool.run(4, 64, 1, ()))
            }));
            assert!(fired.load(AtomicOrdering::Acquire));
            assert!(!timed_out.load(AtomicOrdering::SeqCst));
            assert!(worker_outcome.is_err());
            assert_eq!(other_finished.load(AtomicOrdering::SeqCst), 2);
            std::thread::sleep(std::time::Duration::from_millis(2));
            assert_eq!(other_finished.load(AtomicOrdering::SeqCst), 2);
        }
        let work = |_: &(), next: &AtomicUsize, aborted: &AtomicBool, n: usize, _: &mut Scratch| {
            claim_loop(next, aborted, n, |i| i * i)
        };
        let squares = with_scoped_pool(&work, |pool| pool.run(4, 100, 1, ()));
        assert_eq!(squares, (0..100).map(|i| i * i).collect::<Vec<_>>());
    }

    /// 创建线程失败时由调用线程独自完成，建出的图不变。
    #[test]
    fn refused_worker_threads_fall_back_without_changing_the_graph() {
        let values = data(2000, 47);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let build = || {
            Graph::build_with(
                Metric::L2,
                v,
                small(),
                2,
                &|_| true,
                &|| false,
                &|| 8,
                EAGER,
            )
            .expect("built")
        };
        let normal = build();
        REFUSE_SPAWN.with(|r| r.set(true));
        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(build));
        REFUSE_SPAWN.with(|r| r.set(false));
        assert_eq!(refused.expect("no panic"), normal);
    }

    #[test]
    fn filter_restricts_results_but_not_traversal() {
        let values = data(3000, 13);
        let n = norms(&values, DIM);
        let g = build(Metric::L2, &values, &n);
        let v = vecs(&values, &n);
        let mut scratch = Scratch::new();
        let q = &data(1, 14)[..];
        let query = Query::new(Metric::L2, q);
        let every_seventh = |r: u32| r.is_multiple_of(7);
        let got = hits(g.search(&query, v, 10, 64, Some(&every_seventh), None, &mut scratch));
        assert_eq!(got.len(), 10);
        assert!(got.iter().all(|(_, r)| r.is_multiple_of(7)));
        let want = exact(Metric::L2, &values, &n, q, 10, &every_seventh);
        assert_eq!(bits(&got), bits(&want));
        // 只允许一行：整张图都可能被遍历，但仍找得到它。
        let only = |r: u32| r == 2999;
        let got = hits(g.search(&query, v, 10, 64, Some(&only), None, &mut scratch));
        assert_eq!(got.iter().map(|h| h.1).collect::<Vec<_>>(), vec![2999]);
        let none = |_: u32| false;
        assert!(hits(g.search(&query, v, 10, 64, Some(&none), None, &mut scratch)).is_empty());
    }

    #[test]
    fn exceeding_the_distance_budget_reports_over_budget() {
        let values = data(3000, 15);
        let n = norms(&values, DIM);
        let g = build(Metric::L2, &values, &n);
        let v = vecs(&values, &n);
        let mut scratch = Scratch::new();
        let q = &data(1, 16)[..];
        let query = Query::new(Metric::L2, q);
        let rare = |r: u32| r == 5;
        assert_eq!(
            g.search(&query, v, 10, 64, Some(&rare), Some(100), &mut scratch),
            Search::OverBudget
        );
        assert!(matches!(
            g.search(&query, v, 10, 64, None, Some(1_000_000), &mut scratch),
            Search::Hits(h) if h.len() == 10
        ));
    }

    #[test]
    fn the_budget_stops_the_traversal_midway() {
        let values = data(3000, 25);
        let n = norms(&values, DIM);
        let g = build(Metric::L2, &values, &n);
        let v = vecs(&values, &n);
        let mut scratch = Scratch::new();
        let q = &data(1, 26)[..];
        let query = Query::new(Metric::L2, q);
        let entry = cand_of(g.metric, &query, v, g.entry.expect("non-empty"));
        let none = |_: u32| false;
        let mut unbounded = 0;
        let found = search_layer_on(
            &g,
            &query,
            v,
            &[entry],
            64,
            0,
            Some(&none),
            &mut scratch,
            &mut unbounded,
            u64::MAX,
        );
        assert_eq!(found, Some(vec![]));
        assert!(
            unbounded > 2000,
            "no admitted row: the whole component is traversed"
        );
        let mut bounded = 0;
        let found = search_layer_on(
            &g,
            &query,
            v,
            &[entry],
            64,
            0,
            Some(&none),
            &mut scratch,
            &mut bounded,
            200,
        );
        assert_eq!(found, None);
        assert_eq!(bounded, 201);
    }

    /// 0052 支柱 2.2（变异检查 3）：`Scratch.epoch: u8` 连续跨过 255 -> 0 -> 1 绕回后必须整表清零，
    /// 否则第 256 次检索会把首轮残留的 `tag == 1` 节点误判为已访问而丢结果。
    #[test]
    fn scratch_epoch_wraparound_clears_tags_without_false_hits() {
        let values = data(600, 71);
        let n = norms(&values, DIM);
        let g = build(Metric::L2, &values, &n);
        let v = vecs(&values, &n);
        let q_a = &data(1, 72)[..];
        let q_b = &data(1, 99)[..];
        let query_a = Query::new(Metric::L2, q_a);
        let query_b = Query::new(Metric::L2, q_b);
        let mut scratch = Scratch::new();
        // 第 1 次（epoch = 1）：大 ef 探索 query_a 附近大量节点，置 tag == 1。
        let expected = bits(&hits(g.search(
            &query_a,
            v,
            10,
            64,
            None,
            None,
            &mut scratch,
        )));
        // 第 2..=255 次（epoch = 2..=255）：换另一查询并用极小 ef=1，保留大量首轮残留的 tag == 1。
        for _ in 0..254 {
            let _ = g.search(&query_b, v, 1, 1, None, None, &mut scratch);
        }
        assert_eq!(scratch.epoch, u8::MAX);
        assert!(
            scratch.tags.contains(&1),
            "stale epoch=1 tags must survive until wraparound to guard M3"
        );
        // 第 256 次（epoch 绕回 0 -> 1）：若未执行 tags.fill(0)，query_a 附近残留的 tag == 1 会被跳过。
        for round in 0..45 {
            let got = bits(&hits(g.search(
                &query_a,
                v,
                10,
                64,
                None,
                None,
                &mut scratch,
            )));
            assert_eq!(got, expected, "mismatch after wraparound round {round}");
        }
    }

    /// 0052 支柱 2.2：多层 `greedy` 在进入 `search_layer_on` 前即已耗尽预算（`*evals > limit`）
    /// 以及 `limit == u64::MAX` 边界下，不得发生无符号下溢或上溢 panic。
    #[test]
    fn greedy_exhausting_budget_and_u64_max_limit_do_not_overflow() {
        let values = data(3000, 73);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let g =
            Graph::build(Metric::L2, v, small(), 11, &|_| true, &|| false, &|| 2).expect("built");
        assert!(g.max_level >= 4, "need multi-layer graph");
        let q = &data(1, 74)[..];
        let query = Query::new(Metric::L2, q);
        let mut scratch = Scratch::new();
        // budget = 1 在上层 greedy 阶段即被耗尽，进入第 0 层时 *evals > limit。
        assert_eq!(
            g.search(&query, v, 10, 64, None, Some(1), &mut scratch),
            Search::OverBudget
        );
        assert!(matches!(
            g.search(&query, v, 10, 64, None, Some(u64::MAX), &mut scratch),
            Search::Hits(h) if h.len() == 10
        ));
    }

    #[test]
    fn rows_outside_the_graph_are_never_returned() {
        let values = data(500, 17);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let odd = |r: u32| !r.is_multiple_of(2);
        let g = Graph::build(Metric::L2, v, params(), 3, &odd, &|| false, &|| 3).expect("built");
        let mut scratch = Scratch::new();
        for q in data(10, 18).chunks(DIM) {
            let query = Query::new(Metric::L2, q);
            let got = hits(g.search(&query, v, 20, 500, None, None, &mut scratch));
            assert!(got.iter().all(|(_, r)| !r.is_multiple_of(2)));
            assert_eq!(
                bits(&got),
                bits(&exact(Metric::L2, &values, &n, q, 20, &odd))
            );
        }
    }

    #[test]
    fn empty_single_row_and_k_beyond_rows() {
        let mut scratch = Scratch::new();
        let q = [0.5f32; DIM];
        let query = Query::new(Metric::L2, &q);
        let empty = vecs(&[], &[]);
        let g = Graph::build(Metric::L2, empty, params(), 1, &|_| true, &|| false, &|| 3)
            .expect("built");
        assert_eq!(
            g.search(&query, empty, 10, 64, None, None, &mut scratch),
            Search::Hits(vec![])
        );
        let one = data(1, 19);
        let n = norms(&one, DIM);
        let g = build(Metric::L2, &one, &n);
        let v = vecs(&one, &n);
        assert_eq!(
            hits(g.search(&query, v, 10, 64, None, None, &mut scratch)).len(),
            1
        );
        assert!(hits(g.search(&query, v, 0, 64, None, None, &mut scratch)).is_empty());
    }

    #[test]
    fn nan_and_zero_vectors_do_not_break_build_or_order() {
        let mut values = data(400, 21);
        values[3 * DIM] = f32::NAN;
        values[10 * DIM..11 * DIM].fill(0.0);
        let n = norms(&values, DIM);
        for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
            let g = build(metric, &values, &n);
            let v = vecs(&values, &n);
            let mut scratch = Scratch::new();
            let q = &data(1, 22)[..];
            let query = Query::new(metric, q);
            let got = hits(g.search(&query, v, 400, 400, None, None, &mut scratch));
            assert_eq!(
                bits(&got),
                bits(&exact(metric, &values, &n, q, 400, &|_| true)),
                "{metric:?}"
            );
            assert!(got.last().is_some_and(|h| h.0.is_nan()));
        }
    }

    fn key(rows: u32) -> FileKey {
        FileKey {
            metric: Metric::Cosine,
            dim: DIM as u32,
            params: params(),
            rows,
            segment: "data_000001.parquet".into(),
            segment_len: 12345,
            seqs: 0x0123_4567_89ab_cdef,
        }
    }

    #[test]
    fn file_round_trip_and_every_mismatch_invalidates() {
        let mut values = data(700, 31);
        values[5 * DIM..6 * DIM].fill(0.0);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let g = Graph::build(
            Metric::Cosine,
            v,
            params(),
            4,
            &|r| r != 9,
            &|| false,
            &|| 3,
        )
        .expect("built");
        let k = key(700);
        let bytes = g.encode(&k);
        assert_eq!(Graph::decode(&bytes, &k).as_ref(), Some(&g));
        let mut keys = vec![
            FileKey {
                metric: Metric::Ip,
                ..k.clone()
            },
            FileKey {
                dim: 8,
                ..k.clone()
            },
            FileKey {
                rows: 699,
                ..k.clone()
            },
            FileKey {
                segment: "data_000002.parquet".into(),
                ..k.clone()
            },
            FileKey {
                segment_len: 12346,
                ..k.clone()
            },
            FileKey {
                seqs: 0x0123_4567_89ab_cdee,
                ..k.clone()
            },
        ];
        keys.push(FileKey {
            params: Params { m: 8, ..params() },
            ..k.clone()
        });
        keys.push(FileKey {
            params: Params {
                ef_construction: 100,
                ..params()
            },
            ..k.clone()
        });
        for other in &keys {
            assert_eq!(Graph::decode(&bytes, other), None, "{other:?}");
        }
        assert_eq!(Graph::decode(&bytes[..bytes.len() - 1], &k), None);
        assert_eq!(Graph::decode(&[], &k), None);
        for at in [0, 9, 20, bytes.len() / 2, bytes.len() - 1] {
            let mut bad = bytes.clone();
            bad[at] ^= 0x40;
            assert_eq!(Graph::decode(&bad, &k), None, "flip at {at}");
        }
        for bad_ver in [0u32, 1u32, 3u32] {
            let mut old = bytes.clone();
            old[8..12].copy_from_slice(&bad_ver.to_le_bytes());
            let body = old.len() - 8;
            let sum = checksum(&old[..body]);
            old[body..].copy_from_slice(&sum.to_le_bytes());
            assert_eq!(Graph::decode(&old, &k), None, "format version {bad_ver}");
        }
    }

    /// 校验和正确但结构错误的文件（例如另一实现写出的）也只作废，不 panic（0052 支柱 3，变异检查 4）。
    #[test]
    fn structurally_invalid_files_with_valid_checksums_are_rejected() {
        let values = data(600, 33);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let g =
            Graph::build(Metric::L2, v, small(), 7, &|_| true, &|| false, &|| 2).expect("built");
        assert!(g.max_level >= 3 && g.upper_nodes.len() >= 10);
        let k = FileKey {
            metric: Metric::L2,
            params: small(),
            ..key(600)
        };
        // encode 只序列化、不校验，正好用来写出结构错误但校验和正确的文件。
        let reseal = |g: Graph| g.encode(&k);
        type Mutation = Box<dyn Fn(&mut Graph)>;
        let mutations: Vec<Mutation> = vec![
            // 第 0 层边越界
            Box::new(|g| g.layer0_edges[0] = 600),
            // 第 0 层偏移长度不对
            Box::new(|g| {
                g.layer0_offsets.pop();
            }),
            // 第 0 层偏移首非 0
            Box::new(|g| g.layer0_offsets[0] = 1),
            // 第 0 层偏移非单调（跳过下标 0，保持首项为 0 与末项匹配，直击 w[0] > w[1] 检查）
            Box::new(|g| {
                let i = (1..g.layer0_offsets.len() - 1)
                    .find(|&i| {
                        g.layer0_offsets[i] > 0 && g.layer0_offsets[i + 1] > g.layer0_offsets[i]
                    })
                    .unwrap();
                g.layer0_offsets[i] = g.layer0_offsets[i + 1] + 1;
            }),
            // 第 0 层单节点度超过 2M
            Box::new(|g| {
                let over = (2 * g.params.m + 1) as u32;
                g.layer0_offsets[1] = over;
                for o in &mut g.layer0_offsets[2..] {
                    *o = (*o).max(over);
                }
                let need = *g.layer0_offsets.last().unwrap() as usize;
                g.layer0_edges.resize(need, 0);
            }),
            // 第 0 层偏移末项与边数不符
            Box::new(|g| g.layer0_edges.push(0)),
            // upper_nodes 非严格升序（交换前两个上层节点）
            Box::new(|g| g.upper_nodes.swap(0, 1)),
            // upper_nodes 非严格升序且无上层边、entry 仍能被 binary_search 命中（仅规则 3 能捕获）
            Box::new(|g| {
                g.entry = Some(5);
                g.max_level = 1;
                g.upper_nodes = vec![10, 5];
                g.upper_layer_offsets = vec![0, 1, 2];
                g.upper_edge_offsets = vec![0, 0, 0];
                g.upper_edges.clear();
            }),
            // upper_nodes 含重复节点且无上层边（仅规则 3 严格升序检查能捕获）
            Box::new(|g| {
                g.entry = Some(5);
                g.max_level = 1;
                g.upper_nodes = vec![5, 5];
                g.upper_layer_offsets = vec![0, 1, 2];
                g.upper_edge_offsets = vec![0, 0, 0];
                g.upper_edges.clear();
            }),
            // upper_nodes 含越界行
            Box::new(|g| {
                let last = g.upper_nodes.len() - 1;
                g.upper_nodes[last] = 600;
            }),
            // upper_layer_offsets 首非 0
            Box::new(|g| g.upper_layer_offsets[0] = 1),
            // upper_layer_offsets 非严格递增（相邻相等，层数为 0）
            Box::new(|g| g.upper_layer_offsets[1] = g.upper_layer_offsets[0]),
            // upper_layer_offsets 差值超过 max_level
            Box::new(|g| {
                let extra = u32::from(g.max_level) + 1;
                for o in &mut g.upper_layer_offsets[1..] {
                    *o += extra;
                }
                let last_e = *g.upper_edge_offsets.last().unwrap();
                g.upper_edge_offsets
                    .resize(*g.upper_layer_offsets.last().unwrap() as usize + 1, last_e);
            }),
            // upper_edge_offsets 首非 0
            Box::new(|g| g.upper_edge_offsets[0] = 1),
            // upper_edge_offsets 非单调（跳过下标 0，保持首项为 0 与末项匹配，直击 w[0] > w[1] 检查）
            Box::new(|g| {
                let i = (1..g.upper_edge_offsets.len() - 1)
                    .find(|&i| g.upper_edge_offsets[i + 1] > g.upper_edge_offsets[i])
                    .unwrap();
                g.upper_edge_offsets[i] = g.upper_edge_offsets[i + 1] + 1;
            }),
            // upper_edge_offsets 末项与 upper_edges 长度不符
            Box::new(|g| g.upper_edges.push(g.upper_nodes[0])),
            // upper_edge_offsets 单层度超过 M
            Box::new(|g| {
                let over = (g.params.m + 1) as u32;
                let delta = over.saturating_sub(g.upper_edge_offsets[1] - g.upper_edge_offsets[0]);
                for o in &mut g.upper_edge_offsets[1..] {
                    *o += delta;
                }
                let need = *g.upper_edge_offsets.last().unwrap() as usize;
                let fill = g.upper_nodes[0];
                g.upper_edges.resize(need, fill);
            }),
            // upper_layer_offsets 长度与 upper_nodes + 1 不符
            Box::new(|g| {
                g.upper_layer_offsets.pop();
            }),
            // 上层边指向不在 upper_nodes 中的第 0 层节点
            Box::new(|g| {
                let non_upper = (0..g.rows)
                    .find(|r| g.upper_nodes.binary_search(r).is_err())
                    .unwrap();
                let pos = g.upper_edges.iter().position(|&e| e != non_upper).unwrap();
                g.upper_edges[pos] = non_upper;
            }),
            // 上层第 layer>=2 的边指向层级严格低于 layer 的上层节点
            Box::new(|g| {
                let lvl1_node = (0..g.upper_nodes.len())
                    .find(|&i| g.upper_layer_offsets[i + 1] - g.upper_layer_offsets[i] == 1)
                    .map(|i| g.upper_nodes[i])
                    .unwrap();
                // 找一条位于第 2 层及以上的边替换为 lvl1_node。
                for idx in 0..g.upper_nodes.len() {
                    let lstart = g.upper_layer_offsets[idx] as usize;
                    let lend = g.upper_layer_offsets[idx + 1] as usize;
                    if lend - lstart >= 2 {
                        let slot = lstart + 1; // layer = 2
                        let s = g.upper_edge_offsets[slot] as usize;
                        let e = g.upper_edge_offsets[slot + 1] as usize;
                        if e > s {
                            g.upper_edges[s] = lvl1_node;
                            return;
                        }
                    }
                }
            }),
            // entry 越界 / max_level 越界 / entry 与 max_level 不一致
            Box::new(|g| g.entry = Some(299_999)),
            Box::new(|g| g.max_level = 40),
            Box::new(|g| {
                let lvl1_node = (0..g.upper_nodes.len())
                    .find(|&i| g.upper_layer_offsets[i + 1] - g.upper_layer_offsets[i] == 1)
                    .map(|i| g.upper_nodes[i])
                    .unwrap();
                g.entry = Some(lvl1_node);
            }),
            // 空图（entry=None, max_level=0, 无上层节点）却保留非空 layer0_edges（直击规则 7）
            Box::new(|g| {
                g.entry = None;
                g.max_level = 0;
                g.upper_nodes.clear();
                g.upper_layer_offsets = vec![0];
                g.upper_edge_offsets = vec![0];
                g.upper_edges.clear();
            }),
        ];
        for (i, mutate) in mutations.iter().enumerate() {
            let mut bad = g.clone();
            mutate(&mut bad);
            assert_ne!(bad, g, "mutation {i} changed nothing");
            let bytes = reseal(bad);
            assert_eq!(Graph::decode(&bytes, &k), None, "mutation {i}");
        }
    }

    #[test]
    fn interleaved_norms_select_the_right_column() {
        let values = data(400, 35);
        let n = norms(&values, DIM);
        let interleaved: Vec<f32> = n.iter().flat_map(|&x| [f32::NAN, x]).collect();
        let a = build(Metric::Cosine, &values, &n);
        let v = Vectors::new(&values, &interleaved, DIM, 2, 1).expect("valid layout");
        let b = Graph::build(Metric::Cosine, v, params(), 7, &|_| true, &|| false, &|| 3)
            .expect("built");
        assert_eq!(a, b);
    }

    /// 向量不是整行、范数与行数不符时不构造。
    #[test]
    fn vectors_require_whole_rows_and_matching_norms() {
        let values = data(3, 37);
        let n = norms(&values, DIM);
        assert!(Vectors::new(&values, &n, DIM, 1, 0).is_some());
        assert!(Vectors::new(&values[..DIM * 2 + 1], &n, DIM, 1, 0).is_none());
        assert!(Vectors::new(&values, &n[..2], DIM, 1, 0).is_none());
        assert!(Vectors::new(&values, &n, DIM, 2, 1).is_none());
        assert!(Vectors::new(&values, &n, DIM, 1, 1).is_none());
        assert!(Vectors::new(&values, &n, 0, 1, 0).is_none());
    }

    #[test]
    fn cancellation_stops_the_build() {
        let values = data(2000, 23);
        let n = norms(&values, DIM);
        let v = vecs(&values, &n);
        let calls = std::cell::Cell::new(0);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() > 2
        };
        assert!(Graph::build(Metric::L2, v, params(), 1, &|_| true, &cancel, &|| 3).is_none());
        assert_eq!(calls.get(), 3);
    }
}
