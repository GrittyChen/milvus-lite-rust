//! 暴力检索的距离计算，口径与 3.x `search/distance.py` 及对外换算一致：
//! COSINE 返回相似度（上限 1，零向量为 0），IP 返回点积，L2 返回平方距离。
//!
//! 求和分 16 路累加，再两两归约，最后按顺序加上不足 16 个的尾部元素。求和顺序只由源码决定：
//! Rust 不会把乘加合并成 FMA，也不会重排浮点运算，所以同一输入在各平台、各指令集上结果逐位相同。
//! NaN 结果除外：Rust 不保证 NaN 的符号与 payload，传播哪个输入 NaN、还是产生平台默认 NaN，
//! 随平台与代码生成而变（x86_64 与 aarch64 的 release 构建上均可观察到）。因此同一查询单独打分
//! 与按 [`BATCH`] 条一组打分，可能得到位模式不同的 NaN，对外返回的 NaN 分数的符号与 payload
//! 不作保证。排序（[`rank`]）把所有 NaN 视为相同，结果顺序不受影响。
//! 顺序累加的误差在 dim 32768 时超出 0004「决策」的允许误差，分路累加后回到界内。
//! L2 必须逐元素相减再平方（0004「决策」），不能展开成 ‖q‖² + ‖v‖² − 2q·v。
//!
//! 累加函数单独成函数、不内联：与归约和尾部写在一起时，LLVM 在 aarch64 上只生成 2 路的向量代码，
//! 慢近一倍。x86_64 的 AVX2 副本例外：按段打分（[`score_tile`]）时累加、归约与换算内联在同一个
//! 函数中，热循环不跨函数（服务器实测四种代码布局下速度一致）。改动这里的写法时要在两种架构上用基准确认没有退化。
//!
//! x86_64 的编译基线只有 SSE2。CPU 支持 AVX2 时，累加函数改走以 AVX2 编译的副本（[`avx2`]），
//! 与基线副本是同一份源码，只放宽向量宽度；不启用 FMA，求和顺序仍只由源码决定，结果逐位相同
//! （NaN 同上）。aarch64 的基线已有 NEON，不分派。

use std::cmp::Ordering;

use crate::data::ColumnData;
use crate::index::Metric;

const LANES: usize = 16;
type Lanes = [f32; LANES];

/// 稠密字段的度量只来自 `Metric::parse`，它不接纳 BM25；BM25 只在稀疏分支按字段取得（0031）。
const DENSE_ONLY: &str = "BM25 is never a dense metric";

/// 同时打分的查询条数：候选向量读入一次，供这几条查询共用。
pub(crate) const BATCH: usize = 4;

pub(crate) struct Query<'a> {
    metric: Metric,
    vector: &'a [f32],
    /// COSINE 用：查询向量的范数倒数，零向量为 0。
    inv_norm: f32,
}

impl<'a> Query<'a> {
    pub(crate) fn new(metric: Metric, vector: &'a [f32]) -> Self {
        // 范数只有 COSINE 使用；HNSW 建图时每个候选都要建一次 Query，其余度量省掉这一遍。
        let inv_norm = if metric == Metric::Cosine {
            let norm = norm(vector);
            if norm == 0.0 { 0.0 } else { 1.0 / norm }
        } else {
            0.0
        };
        Self {
            metric,
            vector,
            inv_norm,
        }
    }

    /// `candidate_norm` 是候选向量的范数（[`norm`]），只有 COSINE 使用。
    pub(crate) fn score(&self, candidate: &[f32], candidate_norm: f32) -> f32 {
        let raw = match self.metric {
            Metric::L2 => finish(
                diff_sq_lanes(self.vector, candidate),
                self.vector,
                candidate,
                diff_sq,
            ),
            Metric::Ip | Metric::Cosine => finish(
                product_lanes(self.vector, candidate),
                self.vector,
                candidate,
                product,
            ),
            Metric::Bm25 => unreachable!("{DENSE_ONLY}"),
        };
        self.to_score(raw, candidate_norm)
    }

    /// L2 与 IP 原样返回；COSINE 由点积换算成相似度。与 [`finish`] 同理强制内联。
    #[inline(always)]
    fn to_score(&self, raw: f32, candidate_norm: f32) -> f32 {
        if self.metric != Metric::Cosine {
            return raw;
        }
        let sim = if candidate_norm == 0.0 {
            0.0
        } else {
            raw * self.inv_norm / candidate_norm
        };
        // 3.x：内部距离 np.maximum(1 - sim, 0)，对外 1 - 距离。np.maximum 传播 NaN，
        // 而 f32::max 会丢掉 NaN，因此单独处理。
        if sim.is_nan() {
            sim
        } else {
            1.0 - (1.0 - sim).max(0.0)
        }
    }
}

/// 排序：越相似越靠前，NaN 一律排在最后（与 3.x 相同）。是全序，可用于 sort_by。
pub(crate) fn rank(metric: Metric, a: f32, b: f32) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            // 两者都不是 NaN，partial_cmp 必有结果。
            let ord = a.partial_cmp(&b).unwrap_or(Ordering::Equal);
            if metric.higher_is_better() {
                ord.reverse()
            } else {
                ord
            }
        }
    }
}

/// 交给 [`score_tile`] 的一个候选：向量与它的范数（[`norm`]，只有 COSINE 使用）。
#[derive(Clone, Copy)]
pub(crate) struct Candidate<'a> {
    pub(crate) vector: &'a [f32],
    pub(crate) norm: f32,
}

/// [`BATCH`] 条同一度量的查询对一段候选逐个打分，`out[r]` 是第 `r` 个候选的分数。结果与逐条调用
/// [`Query::score`] 逐位相同（NaN 只保证仍是 NaN，见模块说明）：每条查询的每一路做同样顺序的
/// 运算，只是共用读入的候选向量。
///
/// 按段而不是按单个候选调用：x86_64 上整段的行循环、累加、归约与换算在同一个函数内，热循环的
/// 指令相对位置由这个函数自身决定。逐行调用时热循环跨越调用方、打分与累加几个函数，它们在
/// 二进制中的相对位置随无关代码变化；在 Zen2 上曾因此使常规检索慢 10%–27%
/// （docs/testing/large-limit-search-performance.md「代码布局」）。
pub(crate) fn score_tile(queries: &[Query; BATCH], rows: &[Candidate], out: &mut [[f32; BATCH]]) {
    debug_assert_eq!(rows.len(), out.len());
    match queries[0].metric {
        Metric::L2 => diff_sq_tile(queries, rows, out),
        Metric::Ip | Metric::Cosine => product_tile(queries, rows, out),
        Metric::Bm25 => unreachable!("{DENSE_ONLY}"),
    }
}

/// [`score_tile`] 的函数体。`lanes` 是本度量的批量累加函数：AVX2 副本中传入内联的函数体，
/// 其余情形传入单独成函数的累加函数（aarch64 上与归约写在一起会退化，见模块说明）。
#[inline(always)]
fn tile_body(
    queries: &[Query; BATCH],
    rows: &[Candidate],
    out: &mut [[f32; BATCH]],
    lanes: impl Fn(&[&[f32]; BATCH], &[f32]) -> [Lanes; BATCH],
    op: fn(f32, f32) -> f32,
) {
    let vectors = queries.each_ref().map(|q| q.vector);
    for (row, scores) in rows.iter().zip(out.iter_mut()) {
        let lanes = lanes(&vectors, row.vector);
        *scores = std::array::from_fn(|i| {
            let raw = finish(lanes[i], vectors[i], row.vector, op);
            queries[i].to_score(raw, row.norm)
        });
    }
}

/// 转置打分时并排的候选数。
pub(crate) const PACK: usize = 8;

/// 转置后的一段候选：`values[g * dim + j][r]` 是第 `g` 组第 `r` 个候选的第 `j` 维，末组不足
/// [`PACK`] 个时补零。一段只转置一次，供一片查询共用。
#[derive(Default)]
pub(crate) struct PackedTile {
    dim: usize,
    values: Vec<[f32; PACK]>,
    norms: Vec<[f32; PACK]>,
}

impl PackedTile {
    /// 转置是否划算：一片查询足够多、维度足够低时，转置的开销小于省下的逐对归约。界限由两种架构上的
    /// 微基准定（docs/testing/low-dim-batch-search-performance.md）；没有 AVX2 时收益只剩更低的维度。
    pub(crate) fn pays_off(dim: usize, queries: usize) -> bool {
        #[cfg(target_arch = "x86_64")]
        if avx2::available() {
            return dim <= 128 && dim <= 4 * queries + 8;
        }
        dim <= 24 && queries >= 8
    }

    pub(crate) fn pack(&mut self, dim: usize, rows: &[Candidate]) {
        let groups = rows.len().div_ceil(PACK);
        self.dim = dim;
        self.values.resize(groups * dim, [0.0; PACK]);
        self.norms.clear();
        self.norms.extend(
            rows.chunks(PACK)
                .map(|g| std::array::from_fn(|r| g.get(r).map_or(0.0, |c| c.norm))),
        );
        pack_rows(rows, dim, &mut self.values);
    }
}

/// 一条查询对转置后的一段候选打分，`out[g][r]` 对应第 `g * PACK + r` 个候选，补零的位置无意义。
/// 每个候选的 16 路累加、两两归约与尾部次序都与 [`Query::score`] 相同，结果逐位相同（NaN 只保证仍是
/// NaN）；不同的只是同时对 [`PACK`] 个候选做同一步，逐对的归约因而摊薄为几分之一。
pub(crate) fn score_packed(query: &Query<'_>, tile: &PackedTile, out: &mut [[f32; PACK]]) {
    debug_assert_eq!(tile.norms.len(), out.len());
    match query.metric {
        Metric::L2 => diff_sq_packed(query, tile, out),
        Metric::Ip | Metric::Cosine => product_packed(query, tile, out),
        Metric::Bm25 => unreachable!("{DENSE_ONLY}"),
    }
}

/// 整组候选按 8×8 的小块转置；写成三级洗牌，LLVM 能直接生成向量指令。
#[inline(always)]
fn pack_rows_body(rows: &[Candidate], dim: usize, out: &mut [[f32; PACK]]) {
    for (group, out) in rows.chunks(PACK).zip(out.chunks_exact_mut(dim)) {
        let mut done = 0;
        if let Ok(group) = <&[Candidate; PACK]>::try_from(group) {
            let rows = group.map(|c| c.vector.as_chunks::<PACK>().0);
            for (k, out) in out.as_chunks_mut::<PACK>().0.iter_mut().enumerate() {
                *out = transpose(rows.map(|r| r[k]));
                done += PACK;
            }
        }
        for (j, out) in out.iter_mut().enumerate().skip(done) {
            *out = std::array::from_fn(|r| group.get(r).map_or(0.0, |c| c.vector[j]));
        }
    }
}

#[inline(always)]
fn transpose(a: [[f32; PACK]; PACK]) -> [[f32; PACK]; PACK] {
    let lo2 = |x: [f32; PACK], y: [f32; PACK]| [x[0], y[0], x[1], y[1], x[4], y[4], x[5], y[5]];
    let hi2 = |x: [f32; PACK], y: [f32; PACK]| [x[2], y[2], x[3], y[3], x[6], y[6], x[7], y[7]];
    let lo4 = |x: [f32; PACK], y: [f32; PACK]| [x[0], x[1], y[0], y[1], x[4], x[5], y[4], y[5]];
    let hi4 = |x: [f32; PACK], y: [f32; PACK]| [x[2], x[3], y[2], y[3], x[6], x[7], y[6], y[7]];
    let lo8 = |x: [f32; PACK], y: [f32; PACK]| [x[0], x[1], x[2], x[3], y[0], y[1], y[2], y[3]];
    let hi8 = |x: [f32; PACK], y: [f32; PACK]| [x[4], x[5], x[6], x[7], y[4], y[5], y[6], y[7]];
    let half = |a: [[f32; PACK]; 4]| {
        let (b0, b1) = (lo2(a[0], a[1]), hi2(a[0], a[1]));
        let (b2, b3) = (lo2(a[2], a[3]), hi2(a[2], a[3]));
        [lo4(b0, b2), hi4(b0, b2), lo4(b1, b3), hi4(b1, b3)]
    };
    let x = half([a[0], a[1], a[2], a[3]]);
    let y = half([a[4], a[5], a[6], a[7]]);
    [
        lo8(x[0], y[0]),
        lo8(x[1], y[1]),
        lo8(x[2], y[2]),
        lo8(x[3], y[3]),
        hi8(x[0], y[0]),
        hi8(x[1], y[1]),
        hi8(x[2], y[2]),
        hi8(x[3], y[3]),
    ]
}

/// [`score_packed`] 的函数体。16 路按每 4 路一轮累加：4 个累加器恰好填满加法的延迟，又都留在寄存器里。
#[inline(always)]
fn packed_body(
    query: &Query<'_>,
    tile: &PackedTile,
    out: &mut [[f32; PACK]],
    op: impl Fn(f32, f32) -> f32 + Copy,
) {
    let (q, q_tail) = query.vector.as_chunks::<LANES>();
    for ((group, norms), out) in tile.values.chunks_exact(tile.dim).zip(&tile.norms).zip(out) {
        let (c, c_tail) = group.as_chunks::<LANES>();
        let mut lanes = [[0.0f32; PACK]; LANES];
        for (b, lanes) in lanes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let mut acc = [[0.0f32; PACK]; 4];
            for (x, y) in q.iter().zip(c) {
                for (l, acc) in acc.iter_mut().enumerate() {
                    let (x, y) = (x[b * 4 + l], &y[b * 4 + l]);
                    for r in 0..PACK {
                        acc[r] += op(x, y[r]);
                    }
                }
            }
            *lanes = acc;
        }
        let mut width = LANES;
        while width > 1 {
            width /= 2;
            for i in 0..width {
                let high = lanes[i + width];
                for r in 0..PACK {
                    lanes[i][r] += high[r];
                }
            }
        }
        let mut sum = lanes[0];
        for (x, y) in q_tail.iter().zip(c_tail) {
            for r in 0..PACK {
                sum[r] += op(*x, y[r]);
            }
        }
        *out = if query.metric == Metric::Cosine {
            std::array::from_fn(|r| query.to_score(sum[r], norms[r]))
        } else {
            sum
        };
    }
}

/// 单条查询对一段候选逐个打分，`out[r]` 是第 `r` 个候选的分数（0052 支柱 2.1，供 HNSW 束搜索与
/// 建图热路径复用）。按 4 个候选一组复用查询向量，结果与逐个调用 [`Query::score`] 逐位相同
/// （NaN 只保证仍是 NaN，见模块说明）：不启用 FMA，16 路累加、两两归约与尾部顺序完全一致。
pub(crate) fn score_candidates(query: &Query<'_>, rows: &[Candidate<'_>], out: &mut [f32]) {
    debug_assert_eq!(rows.len(), out.len());
    match query.metric {
        Metric::L2 => diff_sq_candidates(query, rows, out),
        Metric::Ip | Metric::Cosine => product_candidates(query, rows, out),
        Metric::Bm25 => unreachable!("{DENSE_ONLY}"),
    }
}

/// [`score_candidates`] 的函数体：4 候选一组展开，尾部逐个完成。
#[inline(always)]
fn candidates_body(
    query: &Query<'_>,
    rows: &[Candidate<'_>],
    out: &mut [f32],
    lanes4: impl Fn(&[f32], &[&[f32]; BATCH]) -> [Lanes; BATCH],
    lanes1: impl Fn(&[f32], &[f32]) -> Lanes,
    op: fn(f32, f32) -> f32,
) {
    let q = query.vector;
    let mut i = 0;
    while i + BATCH <= rows.len() {
        let bs = [
            rows[i].vector,
            rows[i + 1].vector,
            rows[i + 2].vector,
            rows[i + 3].vector,
        ];
        let lanes = lanes4(q, &bs);
        for j in 0..BATCH {
            let raw = finish(lanes[j], q, bs[j], op);
            out[i + j] = query.to_score(raw, rows[i + j].norm);
        }
        i += BATCH;
    }
    while i < rows.len() {
        let b = rows[i].vector;
        let raw = finish(lanes1(q, b), q, b, op);
        out[i] = query.to_score(raw, rows[i].norm);
        i += 1;
    }
}

/// 向量的范数，与 COSINE 打分中的点积同一算法。
pub(crate) fn norm(v: &[f32]) -> f32 {
    finish(product_lanes(v, v), v, v, product).sqrt()
}

/// 每行每个 FLOAT_VECTOR 列一个范数，按行展开：下标是 `行号 * 向量列数 + 向量列序号`。
/// nullable 列的空行值槽为零，范数为 0；检索跳过空行，这个值不会被用到（0038）。
pub(crate) fn row_norms(columns: &[ColumnData]) -> Vec<f32> {
    let vectors: Vec<(usize, &[f32])> = columns
        .iter()
        .filter_map(|column| match column.values() {
            ColumnData::FloatVector { dim, values } => Some((*dim, values.as_slice())),
            _ => None,
        })
        .collect();
    let rows = vectors.first().map_or(0, |&(dim, values)| {
        values.len().checked_div(dim).unwrap_or(0)
    });
    interleaved_norms(&vectors, rows)
}

/// 各向量字段（维度与前 `rows` 行的值）的范数，按 [`row_norms`] 的交错布局展开。
pub(crate) fn interleaved_norms(vectors: &[(usize, &[f32])], rows: usize) -> Vec<f32> {
    let mut norms = Vec::with_capacity(rows * vectors.len());
    for row in 0..rows {
        for (dim, values) in vectors {
            norms.push(norm(&values[row * dim..(row + 1) * dim]));
        }
    }
    norms
}

fn diff_sq(a: f32, b: f32) -> f32 {
    (a - b) * (a - b)
}

fn product(a: f32, b: f32) -> f32 {
    a * b
}

/// 把 16 路两两归约，再按顺序加上尾部元素。
///
/// 强制内联：[`score_tile`] 的 AVX2 副本中它在每个候选、每条查询上执行一次，LLVM 有时不内联，
/// 调用与按内存传递 16 路累加值使常规检索慢约四成（服务器实测）。
#[inline(always)]
fn finish(lanes: Lanes, a: &[f32], b: &[f32], op: fn(f32, f32) -> f32) -> f32 {
    let mut width = LANES;
    let mut l = lanes;
    while width > 1 {
        width /= 2;
        for i in 0..width {
            l[i] += l[i + width];
        }
    }
    let body = a.len() / LANES * LANES;
    a[body..]
        .iter()
        .zip(&b[body..])
        .fold(l[0], |s, (x, y)| s + op(*x, *y))
}

#[inline(always)]
fn diff_sq_lanes_body(a: &[f32], b: &[f32]) -> Lanes {
    let mut acc = [0.0; LANES];
    for (x, y) in a
        .as_chunks::<LANES>()
        .0
        .iter()
        .zip(b.as_chunks::<LANES>().0)
    {
        for i in 0..LANES {
            let d = x[i] - y[i];
            acc[i] += d * d;
        }
    }
    acc
}

#[inline(always)]
fn product_lanes_body(a: &[f32], b: &[f32]) -> Lanes {
    let mut acc = [0.0; LANES];
    for (x, y) in a
        .as_chunks::<LANES>()
        .0
        .iter()
        .zip(b.as_chunks::<LANES>().0)
    {
        for i in 0..LANES {
            acc[i] += x[i] * y[i];
        }
    }
    acc
}

// 显式复用同一候选元素；每条查询的 16 路累加顺序和原归约保持不变。
#[inline(always)]
fn diff_sq_lanes_batch_body(qs: &[&[f32]; BATCH], b: &[f32]) -> [Lanes; BATCH] {
    let [q0, q1, q2, q3] = qs.map(|q| q.as_chunks::<LANES>().0);
    let (mut a0, mut a1, mut a2, mut a3) = ([0.0; LANES], [0.0; LANES], [0.0; LANES], [0.0; LANES]);
    for (k, y) in b.as_chunks::<LANES>().0.iter().enumerate() {
        let (x0, x1, x2, x3) = (&q0[k], &q1[k], &q2[k], &q3[k]);
        for i in 0..LANES {
            let d0 = x0[i] - y[i];
            let d1 = x1[i] - y[i];
            let d2 = x2[i] - y[i];
            let d3 = x3[i] - y[i];
            a0[i] += d0 * d0;
            a1[i] += d1 * d1;
            a2[i] += d2 * d2;
            a3[i] += d3 * d3;
        }
    }
    [a0, a1, a2, a3]
}

#[inline(always)]
fn product_lanes_batch_body(qs: &[&[f32]; BATCH], b: &[f32]) -> [Lanes; BATCH] {
    let [q0, q1, q2, q3] = qs.map(|q| q.as_chunks::<LANES>().0);
    let (mut a0, mut a1, mut a2, mut a3) = ([0.0; LANES], [0.0; LANES], [0.0; LANES], [0.0; LANES]);
    for (k, y) in b.as_chunks::<LANES>().0.iter().enumerate() {
        let (x0, x1, x2, x3) = (&q0[k], &q1[k], &q2[k], &q3[k]);
        for i in 0..LANES {
            a0[i] += x0[i] * y[i];
            a1[i] += x1[i] * y[i];
            a2[i] += x2[i] * y[i];
            a3[i] += x3[i] * y[i];
        }
    }
    [a0, a1, a2, a3]
}

// 1 查询 × 4 候选：复用查询向量，查询在左、候选在右，每路累加与原归约逐位一致。
#[inline(always)]
fn diff_sq_lanes_4_body(q: &[f32], bs: &[&[f32]; BATCH]) -> [Lanes; BATCH] {
    let [b0, b1, b2, b3] = bs.map(|b| b.as_chunks::<LANES>().0);
    let (mut a0, mut a1, mut a2, mut a3) = ([0.0; LANES], [0.0; LANES], [0.0; LANES], [0.0; LANES]);
    for (k, x) in q.as_chunks::<LANES>().0.iter().enumerate() {
        let (y0, y1, y2, y3) = (&b0[k], &b1[k], &b2[k], &b3[k]);
        for i in 0..LANES {
            let d0 = x[i] - y0[i];
            let d1 = x[i] - y1[i];
            let d2 = x[i] - y2[i];
            let d3 = x[i] - y3[i];
            a0[i] += d0 * d0;
            a1[i] += d1 * d1;
            a2[i] += d2 * d2;
            a3[i] += d3 * d3;
        }
    }
    [a0, a1, a2, a3]
}

#[inline(always)]
fn product_lanes_4_body(q: &[f32], bs: &[&[f32]; BATCH]) -> [Lanes; BATCH] {
    let [b0, b1, b2, b3] = bs.map(|b| b.as_chunks::<LANES>().0);
    let (mut a0, mut a1, mut a2, mut a3) = ([0.0; LANES], [0.0; LANES], [0.0; LANES], [0.0; LANES]);
    for (k, x) in q.as_chunks::<LANES>().0.iter().enumerate() {
        let (y0, y1, y2, y3) = (&b0[k], &b1[k], &b2[k], &b3[k]);
        for i in 0..LANES {
            a0[i] += x[i] * y0[i];
            a1[i] += x[i] * y1[i];
            a2[i] += x[i] * y2[i];
            a3[i] += x[i] * y3[i];
        }
    }
    [a0, a1, a2, a3]
}

/// 以 AVX2 编译的累加函数副本，函数体与基线副本相同。只在 [`avx2::available`] 为真时调用。
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::{BATCH, Candidate, Lanes, PACK, PackedTile, Query};

    /// 标准库缓存检测结果，每次调用只是一次原子读取。
    #[inline(always)]
    pub(super) fn available() -> bool {
        std::arch::is_x86_feature_detected!("avx2")
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn diff_sq_lanes(a: &[f32], b: &[f32]) -> Lanes {
        super::diff_sq_lanes_body(a, b)
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn product_lanes(a: &[f32], b: &[f32]) -> Lanes {
        super::product_lanes_body(a, b)
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn diff_sq_lanes_batch(qs: &[&[f32]; BATCH], b: &[f32]) -> [Lanes; BATCH] {
        super::diff_sq_lanes_batch_body(qs, b)
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn product_lanes_batch(qs: &[&[f32]; BATCH], b: &[f32]) -> [Lanes; BATCH] {
        super::product_lanes_batch_body(qs, b)
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn diff_sq_tile(
        queries: &[Query; BATCH],
        rows: &[Candidate],
        out: &mut [[f32; BATCH]],
    ) {
        super::tile_body(
            queries,
            rows,
            out,
            super::diff_sq_lanes_batch_body,
            super::diff_sq,
        )
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn product_tile(
        queries: &[Query; BATCH],
        rows: &[Candidate],
        out: &mut [[f32; BATCH]],
    ) {
        super::tile_body(
            queries,
            rows,
            out,
            super::product_lanes_batch_body,
            super::product,
        )
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn pack_rows(rows: &[Candidate], dim: usize, out: &mut [[f32; PACK]]) {
        super::pack_rows_body(rows, dim, out)
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn diff_sq_packed(q: &Query<'_>, tile: &PackedTile, out: &mut [[f32; PACK]]) {
        super::packed_body(q, tile, out, super::diff_sq)
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn product_packed(q: &Query<'_>, tile: &PackedTile, out: &mut [[f32; PACK]]) {
        super::packed_body(q, tile, out, super::product)
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn diff_sq_candidates(query: &Query<'_>, rows: &[Candidate<'_>], out: &mut [f32]) {
        super::candidates_body(
            query,
            rows,
            out,
            super::diff_sq_lanes_4_body,
            super::diff_sq_lanes_body,
            super::diff_sq,
        )
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn product_candidates(query: &Query<'_>, rows: &[Candidate<'_>], out: &mut [f32]) {
        super::candidates_body(
            query,
            rows,
            out,
            super::product_lanes_4_body,
            super::product_lanes_body,
            super::product,
        )
    }
}

/// 按 CPU 选择累加函数的副本。`$avx2` 是 [`avx2`] 中同名的函数。
macro_rules! dispatch {
    ($avx2:ident, $body:ident, $($arg:expr),+) => {{
        #[cfg(target_arch = "x86_64")]
        if avx2::available() {
            // SAFETY: avx2 副本只要求 CPU 支持 AVX2（target_feature），available() 刚在运行时确认过。
            #[allow(unsafe_code)]
            return unsafe { avx2::$avx2($($arg),+) };
        }
        $body($($arg),+)
    }};
}

#[inline(never)]
fn diff_sq_lanes(a: &[f32], b: &[f32]) -> Lanes {
    dispatch!(diff_sq_lanes, diff_sq_lanes_body, a, b)
}

#[inline(never)]
fn product_lanes(a: &[f32], b: &[f32]) -> Lanes {
    dispatch!(product_lanes, product_lanes_body, a, b)
}

#[inline(never)]
fn diff_sq_lanes_batch(qs: &[&[f32]; BATCH], b: &[f32]) -> [Lanes; BATCH] {
    dispatch!(diff_sq_lanes_batch, diff_sq_lanes_batch_body, qs, b)
}

#[inline(never)]
fn product_lanes_batch(qs: &[&[f32]; BATCH], b: &[f32]) -> [Lanes; BATCH] {
    dispatch!(product_lanes_batch, product_lanes_batch_body, qs, b)
}

fn diff_sq_tile_portable(queries: &[Query; BATCH], rows: &[Candidate], out: &mut [[f32; BATCH]]) {
    tile_body(queries, rows, out, diff_sq_lanes_batch, diff_sq)
}

fn product_tile_portable(queries: &[Query; BATCH], rows: &[Candidate], out: &mut [[f32; BATCH]]) {
    tile_body(queries, rows, out, product_lanes_batch, product)
}

#[inline(never)]
fn diff_sq_tile(queries: &[Query; BATCH], rows: &[Candidate], out: &mut [[f32; BATCH]]) {
    dispatch!(diff_sq_tile, diff_sq_tile_portable, queries, rows, out)
}

#[inline(never)]
fn product_tile(queries: &[Query; BATCH], rows: &[Candidate], out: &mut [[f32; BATCH]]) {
    dispatch!(product_tile, product_tile_portable, queries, rows, out)
}

#[inline(never)]
fn pack_rows(rows: &[Candidate], dim: usize, out: &mut [[f32; PACK]]) {
    dispatch!(pack_rows, pack_rows_body, rows, dim, out)
}

fn diff_sq_packed_portable(query: &Query<'_>, tile: &PackedTile, out: &mut [[f32; PACK]]) {
    packed_body(query, tile, out, diff_sq)
}

fn product_packed_portable(query: &Query<'_>, tile: &PackedTile, out: &mut [[f32; PACK]]) {
    packed_body(query, tile, out, product)
}

#[inline(never)]
fn diff_sq_packed(query: &Query<'_>, tile: &PackedTile, out: &mut [[f32; PACK]]) {
    dispatch!(diff_sq_packed, diff_sq_packed_portable, query, tile, out)
}

#[inline(never)]
fn product_packed(query: &Query<'_>, tile: &PackedTile, out: &mut [[f32; PACK]]) {
    dispatch!(product_packed, product_packed_portable, query, tile, out)
}

#[inline(never)]
fn diff_sq_lanes_4(q: &[f32], bs: &[&[f32]; BATCH]) -> [Lanes; BATCH] {
    diff_sq_lanes_4_body(q, bs)
}

#[inline(never)]
fn product_lanes_4(q: &[f32], bs: &[&[f32]; BATCH]) -> [Lanes; BATCH] {
    product_lanes_4_body(q, bs)
}

fn diff_sq_candidates_portable(query: &Query<'_>, rows: &[Candidate<'_>], out: &mut [f32]) {
    candidates_body(query, rows, out, diff_sq_lanes_4, diff_sq_lanes, diff_sq)
}

fn product_candidates_portable(query: &Query<'_>, rows: &[Candidate<'_>], out: &mut [f32]) {
    candidates_body(query, rows, out, product_lanes_4, product_lanes, product)
}

#[inline(never)]
fn diff_sq_candidates(query: &Query<'_>, rows: &[Candidate<'_>], out: &mut [f32]) {
    dispatch!(
        diff_sq_candidates,
        diff_sq_candidates_portable,
        query,
        rows,
        out
    )
}

#[inline(never)]
fn product_candidates(query: &Query<'_>, rows: &[Candidate<'_>], out: &mut [f32]) {
    dispatch!(
        product_candidates,
        product_candidates_portable,
        query,
        rows,
        out
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 单个候选的批量打分，经 [`score_tile`]。
    fn score_batch(queries: &[Query; BATCH], c: &[f32], c_norm: f32) -> [f32; BATCH] {
        let mut out = [[0.0; BATCH]; 1];
        let rows = [Candidate {
            vector: c,
            norm: c_norm,
        }];
        score_tile(queries, &rows, &mut out);
        out[0]
    }

    /// 一段多个候选（含空段与 64 行满段）与逐条 [`Query::score`] 逐位相同（NaN 只要求同为 NaN）。
    #[test]
    fn tile_scores_match_single_scores() {
        let mut x = 0x7a11_e5ed_u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x as f32 / u32::MAX as f32) * 2.0 - 1.0
        };
        for dim in [1, 16, 17, 128, 257] {
            // 最后一条查询为零向量：COSINE 的范数倒数为 0。
            let qs: Vec<Vec<f32>> = (0..BATCH)
                .map(|i| {
                    (0..dim)
                        .map(|_| if i + 1 == BATCH { 0.0 } else { next() })
                        .collect()
                })
                .collect();
            for len in [0, 1, 3, 64] {
                let mut cs: Vec<Vec<f32>> = (0..len)
                    .map(|_| (0..dim).map(|_| next()).collect())
                    .collect();
                if let Some(c) = cs.get_mut(1) {
                    c[0] = f32::from_bits(0x7fc0_0123);
                }
                if let Some(c) = cs.get_mut(2) {
                    c.iter_mut().for_each(|v| *v = 0.0);
                }
                let rows: Vec<Candidate> = cs
                    .iter()
                    .map(|c| Candidate {
                        vector: c,
                        norm: norm(c),
                    })
                    .collect();
                for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
                    let queries: [Query; BATCH] =
                        std::array::from_fn(|i| Query::new(metric, &qs[i]));
                    let mut out = vec![[f32::NAN; BATCH]; len];
                    score_tile(&queries, &rows, &mut out);
                    for (r, c) in cs.iter().enumerate() {
                        for i in 0..BATCH {
                            let want = queries[i].score(c, norm(c));
                            let case = format!("dim={dim} len={len} {metric:?} row={r} q={i}");
                            if want.is_nan() {
                                assert!(out[r][i].is_nan(), "{case}");
                            } else {
                                assert_eq!(out[r][i].to_bits(), want.to_bits(), "{case}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// 0052 支柱 2.1：`score_candidates`（1 查询 × N 候选，覆盖 4 路主体与 0..3 尾部）
    /// 与逐个调用 `Query::score` 逐位相同（NaN 只要求同为 NaN）。
    #[test]
    fn candidate_scores_match_single_scores() {
        let mut x = 0x5c0e_ca11_u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x as f32 / u32::MAX as f32) * 2.0 - 1.0
        };
        for dim in [1, 4, 15, 16, 17, 128, 257] {
            let q_nonzero: Vec<f32> = (0..dim).map(|_| next()).collect();
            let q_zero = vec![0.0f32; dim];
            for len in [0, 1, 2, 3, 4, 5, 7, 8, 13, 64] {
                let mut cs: Vec<Vec<f32>> = (0..len)
                    .map(|_| (0..dim).map(|_| next()).collect())
                    .collect();
                if let Some(c) = cs.get_mut(1) {
                    c[0] = f32::from_bits(0x7fc0_0123);
                }
                if let Some(c) = cs.get_mut(2) {
                    c.fill(0.0);
                }
                let rows: Vec<Candidate> = cs
                    .iter()
                    .map(|c| Candidate {
                        vector: c,
                        norm: norm(c),
                    })
                    .collect();
                for q in [&q_nonzero, &q_zero] {
                    for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
                        let query = Query::new(metric, q);
                        let mut out = vec![f32::NAN; len];
                        score_candidates(&query, &rows, &mut out);
                        for (r, c) in cs.iter().enumerate() {
                            let want = query.score(c, norm(c));
                            let case = format!("dim={dim} len={len} {metric:?} row={r}");
                            if want.is_nan() {
                                assert!(out[r].is_nan(), "{case}");
                            } else {
                                assert_eq!(out[r].to_bits(), want.to_bits(), "{case}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// boost 由分数还原内部距离（`Metric::internal`）。这里证明还原结果与引擎的内部距离逐位相同：
    /// 3.x 的内部距离 COSINE 是 `max(1 - sim, 0)`、L2 是平方和开方、IP 是负点积。
    #[test]
    fn internal_distance_is_recovered_bit_exactly_from_the_score() {
        let q = Query::new(Metric::Cosine, &[1.0]);
        // 按步长抽样约 100 万个 f32 位模式（含非规格化数、极大值、无穷与 NaN）。
        for bits in (0..=u32::MAX).step_by(4099) {
            let sim = f32::from_bits(bits);
            let internal = if sim.is_nan() {
                sim
            } else {
                (1.0 - sim).max(0.0)
            };
            let score = if sim.is_nan() { sim } else { 1.0 - internal };
            let recovered = Metric::Cosine.internal(score);
            if sim.is_nan() {
                assert!(recovered.is_nan());
            } else {
                assert_eq!(
                    recovered.to_bits(),
                    internal.to_bits(),
                    "sim bits {bits:#x}"
                );
            }
            let dot = sim;
            if !dot.is_nan() {
                assert_eq!(Metric::Ip.internal(dot).to_bits(), (-dot).to_bits());
            }
            if sim >= 0.0 {
                assert_eq!(Metric::L2.internal(sim).to_bits(), sim.sqrt().to_bits());
            }
        }
        // 真实打分路径：分数里的 sim 由 to_score 得到，与上面的公式一致。
        assert_eq!(q.score(&[1.0], 1.0), 1.0);
        assert_eq!(Metric::Cosine.internal(q.score(&[1.0], 1.0)), 0.0);
    }

    fn score(metric: Metric, q: &[f32], c: &[f32]) -> f32 {
        Query::new(metric, q).score(c, norm(c))
    }

    #[test]
    fn scores_match_3x_conventions() {
        let q = [1.0, 2.0];
        let c = [3.0, -1.0];
        assert_eq!(score(Metric::Ip, &q, &c), 1.0);
        assert_eq!(score(Metric::L2, &q, &c), 13.0);
        let cos = score(Metric::Cosine, &q, &c);
        assert!((cos - 1.0 / (5.0f32.sqrt() * 10.0f32.sqrt())).abs() < 1e-6);
    }

    #[test]
    fn cosine_edge_cases() {
        let q = [1.0, 0.0];
        assert_eq!(score(Metric::Cosine, &q, &[0.0, 0.0]), 0.0);
        assert!(score(Metric::Cosine, &q, &[2.0, 0.0]) <= 1.0);
        assert_eq!(score(Metric::Cosine, &[0.0, 0.0], &[1.0, 0.0]), 0.0);
        assert!((score(Metric::Cosine, &q, &[-1.0, 0.0]) + 1.0).abs() < 1e-6);
    }

    #[test]
    fn ordering_direction_and_nan_last() {
        assert_eq!(rank(Metric::L2, 1.0, 2.0), Ordering::Less);
        assert_eq!(rank(Metric::Ip, 2.0, 1.0), Ordering::Less);
        assert_eq!(rank(Metric::Ip, 1.0, 1.0), Ordering::Equal);
        for m in [Metric::L2, Metric::Ip] {
            assert_eq!(rank(m, f32::NAN, f32::INFINITY), Ordering::Greater);
            assert_eq!(rank(m, f32::NEG_INFINITY, -f32::NAN), Ordering::Less);
            assert_eq!(rank(m, f32::NAN, -f32::NAN), Ordering::Equal);
        }
        assert!(score(Metric::Cosine, &[1.0, 0.0], &[f32::NAN, 0.0]).is_nan());
    }

    /// 求和顺序决定结果的末位，是对外可观察的：第 i 个元素累加到第 i % 16 路，
    /// 16 路按 l[i] += l[i + w]（w = 8, 4, 2, 1）两两归约，最后按顺序加上尾部。
    #[test]
    fn summation_order_is_fixed() {
        fn reference(v: &[f32]) -> f32 {
            let body = v.len() / 16 * 16;
            let mut l = [0.0f32; 16];
            for (k, x) in v[..body].iter().enumerate() {
                l[k % 16] += x;
            }
            for w in [8, 4, 2, 1] {
                for i in 0..w {
                    l[i] += l[i + w];
                }
            }
            v[body..].iter().fold(l[0], |s, x| s + x)
        }
        // 第 0 路与第 8 路的大数先相互抵消，第 1 路的 1 才保得住：相邻两两配对或顺序累加时，
        // 1e8 + 1 先被舍入掉，结果是 0.875 而不是 1.875。
        let mut c = vec![0.0f32; 19];
        c[0] = 1e8;
        c[1] = 1.0;
        c[8] = -1e8;
        c[16..].copy_from_slice(&[0.5, 0.25, 0.125]);
        assert_eq!(score(Metric::Ip, &[1.0; 19], &c), 1.875);
        // 大数与小数交错的一般情形。
        let mixed: Vec<f32> = (0..70)
            .map(|i| {
                if i % 3 == 0 {
                    1e7 + i as f32
                } else {
                    0.37 * i as f32
                }
            })
            .collect();
        for v in [&c, &mixed] {
            let got = score(Metric::Ip, &vec![1.0; v.len()], v);
            assert_eq!(got.to_bits(), reference(v).to_bits());
            let sequential: f32 = v.iter().sum();
            assert_ne!(got.to_bits(), sequential.to_bits());
        }
    }

    #[test]
    fn batch_scores_are_bit_identical_to_single_scores() {
        let mut x = 0x2545_f491_u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x as f32 / u32::MAX as f32) * 2.0 - 1.0
        };
        for dim in [1, 15, 16, 17, 33, 128, 257] {
            let qs: Vec<Vec<f32>> = (0..BATCH)
                .map(|_| (0..dim).map(|_| next()).collect())
                .collect();
            let c: Vec<f32> = (0..dim).map(|_| next()).collect();
            for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
                let queries: [Query; BATCH] = std::array::from_fn(|i| Query::new(metric, &qs[i]));
                let batch = score_batch(&queries, &c, norm(&c));
                for i in 0..BATCH {
                    assert_eq!(batch[i].to_bits(), queries[i].score(&c, norm(&c)).to_bits());
                }
            }
        }
    }

    #[test]
    fn expanded_batch_kernel_matches_original_loops_including_special_values_and_tails() {
        let mut seed = 0x1a93_7d81_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed as f32 / u32::MAX as f32 - 0.5) * 2000.0
        };
        for dim in [1, 15, 16, 17, 33, 128, 257, 1024, 32768] {
            let mut vectors: [Vec<f32>; BATCH] =
                std::array::from_fn(|_| (0..dim).map(|_| next()).collect());
            let mut candidate: Vec<f32> = (0..dim).map(|_| next()).collect();
            for special in [false, true] {
                if special {
                    let values = [
                        0.0,
                        -0.0,
                        f32::INFINITY,
                        f32::NEG_INFINITY,
                        f32::from_bits(0x7fc0_0123),
                        1e8,
                        -1e8,
                    ];
                    for (i, value) in candidate.iter_mut().enumerate() {
                        *value = values[i % values.len()];
                    }
                    for (qi, vector) in vectors.iter_mut().enumerate() {
                        for (i, value) in vector.iter_mut().enumerate() {
                            *value = values[(i + qi) % values.len()];
                        }
                    }
                }
                for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
                    let queries = std::array::from_fn(|i| Query::new(metric, &vectors[i]));
                    let mut old = [[0.0; LANES]; BATCH];
                    for (k, row) in candidate.as_chunks::<LANES>().0.iter().enumerate() {
                        for qi in 0..BATCH {
                            let query = &vectors[qi].as_chunks::<LANES>().0[k];
                            for i in 0..LANES {
                                old[qi][i] += if metric == Metric::L2 {
                                    let d = query[i] - row[i];
                                    d * d
                                } else {
                                    query[i] * row[i]
                                };
                            }
                        }
                    }
                    let op = if metric == Metric::L2 {
                        diff_sq
                    } else {
                        product
                    };
                    let expected: [f32; BATCH] = std::array::from_fn(|i| {
                        queries[i].to_score(
                            finish(old[i], &vectors[i], &candidate, op),
                            norm(&candidate),
                        )
                    });
                    let got = score_batch(&queries, &candidate, norm(&candidate));
                    for i in 0..BATCH {
                        let case =
                            format!("dim={dim}, metric={metric:?}, special={special}, query={i}");
                        // NaN 的符号与 payload 随平台与代码生成而变（见模块说明），只要求两边都是 NaN。
                        if expected[i].is_nan() {
                            assert!(got[i].is_nan(), "{case}: got {}", got[i]);
                        } else {
                            assert_eq!(got[i].to_bits(), expected[i].to_bits(), "{case}");
                        }
                    }
                }
            }
        }
    }

    /// 转置打分与逐条 [`Query::score`] 逐位相同（NaN 只要求同为 NaN），分派后的副本与基线副本都核对：
    /// 各维度与尾部、不足一组的候选、特殊值；同一缓冲区换维度与行数重用。
    #[test]
    fn packed_scores_match_single_scores() {
        let mut x = 0x00c0_ffee_u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x as f32 / u32::MAX as f32 - 0.5) * 2000.0
        };
        let specials = [
            0.0,
            -0.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            1e30,
            -1e30,
            f32::MIN_POSITIVE / 4.0,
        ];
        let mut tile = PackedTile::default();
        for dim in [1, 2, 7, 8, 9, 15, 16, 17, 24, 31, 32, 33, 64, 100, 128, 257] {
            for count in [0, 1, 7, 8, 9, 63, 64] {
                for special in [false, true] {
                    let mut vector = |salt: usize| -> Vec<f32> {
                        (0..dim)
                            .map(|j| {
                                if special && (j + salt).is_multiple_of(5) {
                                    specials[(j / 5 + salt) % specials.len()]
                                } else {
                                    next()
                                }
                            })
                            .collect()
                    };
                    let query = vector(1);
                    let mut data: Vec<Vec<f32>> = (0..count).map(|r| vector(r + 2)).collect();
                    if let Some(v) = data.get_mut(3) {
                        v.fill(0.0);
                    }
                    let rows: Vec<Candidate> = data
                        .iter()
                        .map(|v| Candidate {
                            vector: v,
                            norm: norm(v),
                        })
                        .collect();
                    tile.pack(dim, &rows);
                    for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
                        let query = Query::new(metric, &query);
                        let mut got = vec![[0.0; PACK]; count.div_ceil(PACK)];
                        let mut portable = got.clone();
                        score_packed(&query, &tile, &mut got);
                        if metric == Metric::L2 {
                            diff_sq_packed_portable(&query, &tile, &mut portable);
                        } else {
                            product_packed_portable(&query, &tile, &mut portable);
                        }
                        for (r, row) in rows.iter().enumerate() {
                            let want = query.score(row.vector, row.norm);
                            for (kind, got) in [("分派", &got), ("基线", &portable)] {
                                let got = got[r / PACK][r % PACK];
                                let case = format!("{kind} {metric:?} dim={dim} n={count} r={r}");
                                if want.is_nan() {
                                    assert!(got.is_nan(), "{case}");
                                } else {
                                    assert_eq!(got.to_bits(), want.to_bits(), "{case}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// AVX2 副本与基线副本逐位相同（NaN 只要求同为 NaN）：随机值、特殊值、各种维度与尾部。
    /// x86_64 的测试机必须支持 AVX2，否则这条用例无法核对分派后的路径，直接失败而不是跳过。
    #[cfg(target_arch = "x86_64")]
    #[allow(unsafe_code)]
    #[test]
    fn avx2_kernels_are_bit_identical_to_the_baseline_kernels() {
        assert!(avx2::available(), "x86_64 测试机须支持 AVX2");
        let mut seed = 0x51f1_5eed_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed as f32 / u32::MAX as f32 - 0.5) * 2000.0
        };
        let specials = [
            0.0,
            -0.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::from_bits(0x7fc0_0123),
            1e30,
            -1e30,
            f32::MIN_POSITIVE / 4.0,
        ];
        let same = |x: Lanes, y: Lanes, case: &str| {
            for i in 0..LANES {
                if x[i].is_nan() {
                    assert!(y[i].is_nan(), "{case} lane {i}");
                } else {
                    assert_eq!(x[i].to_bits(), y[i].to_bits(), "{case} lane {i}");
                }
            }
        };
        for dim in [1, 15, 16, 17, 33, 128, 257, 1024, 32768] {
            for special in [false, true] {
                let mut vectors: [Vec<f32>; BATCH] =
                    std::array::from_fn(|_| (0..dim).map(|_| next()).collect());
                let mut b: Vec<f32> = (0..dim).map(|_| next()).collect();
                if special {
                    for (i, v) in b.iter_mut().enumerate() {
                        *v = specials[i % specials.len()];
                    }
                    for (qi, q) in vectors.iter_mut().enumerate() {
                        for (i, v) in q.iter_mut().enumerate() {
                            if (i + qi) % 3 == 0 {
                                *v = specials[(i + qi) % specials.len()];
                            }
                        }
                    }
                }
                let qs = vectors.each_ref().map(|v| v.as_slice());
                let case = format!("dim={dim} special={special}");
                // SAFETY: 用例开头已确认 CPU 支持 AVX2。
                let (l2, ip, l2_batch, ip_batch) = unsafe {
                    (
                        avx2::diff_sq_lanes(qs[0], &b),
                        avx2::product_lanes(qs[0], &b),
                        avx2::diff_sq_lanes_batch(&qs, &b),
                        avx2::product_lanes_batch(&qs, &b),
                    )
                };
                same(l2, diff_sq_lanes_body(qs[0], &b), &case);
                same(ip, product_lanes_body(qs[0], &b), &case);
                let (base_l2, base_ip) = (
                    diff_sq_lanes_batch_body(&qs, &b),
                    product_lanes_batch_body(&qs, &b),
                );
                for i in 0..BATCH {
                    same(l2_batch[i], base_l2[i], &case);
                    same(ip_batch[i], base_ip[i], &case);
                }
                // 按段打分的 AVX2 副本与基线副本：同一段中放入候选 b 与各条查询本身。
                let rows: Vec<Candidate> = std::iter::once(b.as_slice())
                    .chain(qs)
                    .map(|v| Candidate {
                        vector: v,
                        norm: norm(v),
                    })
                    .collect();
                for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
                    let queries: [Query; BATCH] =
                        std::array::from_fn(|i| Query::new(metric, qs[i]));
                    let mut got = vec![[0.0; BATCH]; rows.len()];
                    let mut want = vec![[0.0; BATCH]; rows.len()];
                    // SAFETY: 用例开头已确认 CPU 支持 AVX2。
                    unsafe {
                        if metric == Metric::L2 {
                            avx2::diff_sq_tile(&queries, &rows, &mut got);
                        } else {
                            avx2::product_tile(&queries, &rows, &mut got);
                        }
                    }
                    // 基线副本：累加函数体以 SSE2 编译（不经分派）。
                    if metric == Metric::L2 {
                        tile_body(
                            &queries,
                            &rows,
                            &mut want,
                            diff_sq_lanes_batch_body,
                            diff_sq,
                        );
                    } else {
                        tile_body(
                            &queries,
                            &rows,
                            &mut want,
                            product_lanes_batch_body,
                            product,
                        );
                    }
                    for (r, (g, w)) in got.iter().zip(&want).enumerate() {
                        for i in 0..BATCH {
                            let case = format!("{case} {metric:?} row={r} q={i}");
                            if w[i].is_nan() {
                                assert!(g[i].is_nan(), "{case}");
                            } else {
                                assert_eq!(g[i].to_bits(), w[i].to_bits(), "{case}");
                            }
                        }
                    }
                    // 1 查询 × N 候选（5 行覆盖 4 路主体 + 1 行尾部）：AVX2 副本与 SSE2 基线逐位对照。
                    let mut got_c = vec![0.0f32; rows.len()];
                    let mut want_c = vec![0.0f32; rows.len()];
                    // SAFETY: 用例开头已确认 CPU 支持 AVX2。
                    unsafe {
                        if metric == Metric::L2 {
                            avx2::diff_sq_candidates(&queries[0], &rows, &mut got_c);
                        } else {
                            avx2::product_candidates(&queries[0], &rows, &mut got_c);
                        }
                    }
                    if metric == Metric::L2 {
                        candidates_body(
                            &queries[0],
                            &rows,
                            &mut want_c,
                            diff_sq_lanes_4_body,
                            diff_sq_lanes_body,
                            diff_sq,
                        );
                    } else {
                        candidates_body(
                            &queries[0],
                            &rows,
                            &mut want_c,
                            product_lanes_4_body,
                            product_lanes_body,
                            product,
                        );
                    }
                    for (r, (&g, &w)) in got_c.iter().zip(&want_c).enumerate() {
                        let case = format!("{case} {metric:?} cand row={r}");
                        if w.is_nan() {
                            assert!(g.is_nan(), "{case}");
                        } else {
                            assert_eq!(g.to_bits(), w.to_bits(), "{case}");
                        }
                    }
                }
            }
        }
    }
}
