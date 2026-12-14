//! 稀疏向量的 IP 倒排（[0030](../../../docs/decisions/0030-sparse-vectors.md)），对应 3.x `SparseIpIndex`；
//! BM25 输出字段的 tf 倒排与块统计（[0031](../../../docs/decisions/0031-bm25.md)），对应 3.x `SparseInvertedIndex`。
//!
//! 3.x 的打分：查询按维度的 dict 顺序遍历，每个维度按行号顺序遍历倒排，`scores[row] += q * w`（double）；
//! 同一数据源内 `heapq.nlargest` 按 double 分数取前 k，并列时保持插入 dict 的先后，即先比首个命中的
//! 查询维度序号、再比行号。这里保留 double 分数与首个命中的维度序号，交给检索的全序（见 `RankedRow`）。

use crate::data::sparse;
use crate::error::{EngineError, Result};
use crate::storage::visibility::SourceBits;

/// IEEE 754 float32 能精确表示的最大整数绝对值（2²⁴）。
const MAX_EXACT_F32_INT: f64 = (1_u64 << 24) as f64;
/// IEEE 754 float64 连续累加保持精确的最大整数绝对值之和（2⁵³）。
pub(crate) const MAX_EXACT_F64_INT: u64 = 1_u64 << 53;
/// MaxScore DAAT 与单词游标快路径的查询词数上限（`orig_idx < 64` 保证 `u8` / `u64` 位图与栈数组不越界）。
pub(crate) const MAX_DAAT_TERMS: usize = 64;
/// 保守上界比较的词项数上限（见 0049「上界公式与逐位等价证明」）。
const MAX_PRUNE_TERMS: usize = 4096;
/// 预解析倒排槽位未命中哨兵。
pub(crate) const ABSENT: u32 = u32::MAX;
/// 上界计算防溢出阈值（远小于 `f32::MAX`）。
const MAX_SAFE_F64: f64 = (f32::MAX as f64) * 0.25;
/// 最小正次正规 `f32`（`2^-149`），用于吸收次正规乘除的绝对舍入上界。
const SUBNORMAL_STEP: f64 = f32::from_bits(1) as f64;

/// 保守上界比较：仅当 `threshold` 为有限正数、`ub_sum` 有限、`term_count <= MAX_PRUNE_TERMS`，
/// 且覆盖全部 `f32` 正规/次正规舍入后真实得分仍严格小于 `threshold` 时返回 `true`。
#[inline(always)]
pub(crate) fn upper_bound_below(ub_sum: f64, threshold: f32, term_count: usize) -> bool {
    if !(threshold > 0.0
        && threshold.is_finite()
        && ub_sum.is_finite()
        && term_count <= MAX_PRUNE_TERMS)
    {
        return false;
    }
    let slack = 1.0 + 1e-5 + (term_count as f64) * 2e-7;
    ub_sum * slack + 1e-29 < f64::from(threshold)
}

/// 检查各 BM25 块是否全部满足逐位等价的整数条件，且收录行长度绝对值之和不超过 2⁵³。
pub(crate) fn bm25_exact_abs_within_limit(blocks: impl IntoIterator<Item = Option<u64>>) -> bool {
    blocks
        .into_iter()
        .try_fold(0_u64, |acc, abs| {
            let sum = acc.checked_add(abs?)?;
            (sum <= MAX_EXACT_F64_INT).then_some(sum)
        })
        .is_some()
}

/// 一个不可变数据块（或一次检索的 MemTable 行集）的倒排：维度升序，每个维度的行号升序。
#[derive(Debug, Default)]
pub(crate) struct Postings {
    dims: Vec<u32>,
    /// 长度为 `dims.len() + 1`。
    offsets: Vec<usize>,
    rows: Vec<u32>,
    weights: Vec<f32>,
    /// BM25 倒排的块统计；IP 倒排为 None。
    bm25: Option<Bm25Block>,
    /// MemTable 块缓存建立时收录的全局存活行位图；已提交块或原路线临时倒排为 None。
    included: Option<SourceBits>,
}

/// BM25 的块统计。倒排只含 tf、doc_len、行数与 df，不含 k1 / b：它们在打分时读当前的索引定义。
#[derive(Debug, Default)]
struct Bm25Block {
    /// 计入 N 的行数：已提交块是全部物理行，MemTable 缓存块是建立倒排时收录的行，原路线临时块是存活且通过过滤的行。
    count: usize,
    /// 3.x `doc_len = sum(sv.values())` 的累加（float64，未舍入），按行号顺序。
    total: f64,
    /// 每行的 doc_len，3.x 存在 float32 数组里；不计入 N 的行为 0。
    doc_len: Vec<f32>,
    /// 收录的每一行未舍入长度是否都是有限整数且绝对值不超过 2²⁴（保证缓存中 float32 的 `doc_len` 与之逐位相等）。
    exact_int_len: bool,
    /// `exact_int_len` 为真时，收录行长度绝对值之和（饱和累加，用于核对跨块总和不超过 2⁵³）。
    abs_total: u64,
    /// 与 `Postings::dims` 等长：每个唯一维度在本块倒排列表中的最大 `tf`。
    max_tf: Vec<f32>,
    /// 本块全部倒排权重是否均为正规正有限 `f32`（`>= f32::MIN_POSITIVE && is_finite()`）。
    /// 禁止次正规正 `tf` 进入剪枝路线，避免次正规分子除以同量级分母产生 O(1) 相对误差。
    all_normal_positive_tf: bool,
    /// 本块至少含一个倒排项的行的最小 `doc_len`（无非空行时为 0.0）。
    min_nonempty_doc_len: f32,
    /// 全部非空行的 `doc_len` 是否有限且 `>= 0.0`。
    doc_len_non_negative_finite: bool,
}

impl Postings {
    /// `rows` 按行号升序给出规范化后的 `(维度, 权重)`；被排除的行不给出。
    pub(crate) fn build<'a>(rows: impl IntoIterator<Item = (u32, &'a [(u32, f32)])>) -> Self {
        let mut triples: Vec<(u32, u32, f32)> = Vec::new();
        for (row, pairs) in rows {
            triples.extend(pairs.iter().map(|&(dim, weight)| (dim, row, weight)));
        }
        // 稳定排序：同一维度内保持行号升序。
        triples.sort_by_key(|&(dim, _, _)| dim);
        let mut out = Self {
            offsets: vec![0],
            ..Self::default()
        };
        // 3.x 的倒排列表按行号追加，维度内保持行号升序。
        for (dim, row, weight) in triples {
            if out.dims.last() != Some(&dim) {
                if !out.dims.is_empty() {
                    out.offsets.push(out.rows.len());
                }
                out.dims.push(dim);
            }
            out.rows.push(row);
            out.weights.push(weight);
        }
        if !out.dims.is_empty() {
            out.offsets.push(out.rows.len());
        }
        out
    }

    /// 预解析维度在本块 `dims` 中的槽位下标；不存在时返回 [`ABSENT`]。
    #[inline]
    pub(crate) fn find(&self, dim: u32) -> u32 {
        match self.dims.binary_search(&dim) {
            Ok(i) if i < ABSENT as usize => i as u32,
            _ => ABSENT,
        }
    }

    #[inline]
    fn list_by_index(&self, idx: u32) -> (&[u32], &[f32]) {
        if idx == ABSENT {
            return (&[], &[]);
        }
        let i = idx as usize;
        let range = self.offsets[i]..self.offsets[i + 1];
        (&self.rows[range.clone()], &self.weights[range])
    }

    /// 按预解析槽位读取倒排列表长度；未命中（[`ABSENT`]）返回 0。
    #[inline]
    pub(crate) fn list_len_by_index(&self, idx: u32) -> usize {
        if idx == ABSENT {
            return 0;
        }
        let i = idx as usize;
        self.offsets[i + 1] - self.offsets[i]
    }

    fn list(&self, dim: u32) -> (&[u32], &[f32]) {
        self.list_by_index(self.find(dim))
    }

    pub(crate) fn included(&self) -> Option<&SourceBits> {
        self.included.as_ref()
    }

    /// 本块为 BM25 且每行未舍入长度满足整数条件时返回收录行长度绝对值之和，否则返回 None。
    pub(crate) fn bm25_exact_abs_total(&self) -> Option<u64> {
        let block = self.bm25.as_ref()?;
        block.exact_int_len.then_some(block.abs_total)
    }

    /// 掩码内各行的 BM25 总长度：掩码等于收录行时取缓存总长度，否则累加掩码内各行 `doc_len`。
    /// 须在确认块满足整数条件且跨块绝对值之和不超过 2⁵³ 后调用，此时与按行位次累加未舍入值逐位等价。
    pub(crate) fn bm25_masked_total(&self, mask: &SourceBits) -> f64 {
        let Some(block) = &self.bm25 else {
            return 0.0;
        };
        if self.included.as_ref() == Some(mask) {
            block.total
        } else {
            mask.live_rows()
                .fold(0.0_f64, |acc, row| acc + f64::from(block.doc_len[row]))
        }
    }

    /// 按预解析槽位计算单个维度在掩码内的文档频次 df：掩码为 None（掩码等于收录行）时直接取列表长度，
    /// 否则统计列表中落在掩码内的行。
    pub(crate) fn term_df_by_index(&self, idx: u32, mask: Option<&SourceBits>) -> usize {
        let rows = self.list_by_index(idx).0;
        match mask {
            None => rows.len(),
            Some(mask) => rows.iter().filter(|&&row| mask.get(row as usize)).count(),
        }
    }

    /// 单个维度在掩码内的文档频次 df：掩码为 None（掩码等于收录行）时直接取倒排列表长度，
    /// 否则统计列表中落在掩码内的行。
    pub(crate) fn term_df(&self, dim: u32, mask: Option<&SourceBits>) -> usize {
        self.term_df_by_index(self.find(dim), mask)
    }

    /// 计算本块对 `query` 的精确 BM25 得分上界与命中倒排总条数。
    /// 若数据源、块或查询不满足安全剪枝前置条件，返回 `(None, total_postings)`。
    pub(crate) fn bm25_block_ub(
        &self,
        source: &Bm25Source,
        idf: &[Option<f32>],
        query: &[(u32, f32)],
        list_indices: &[u32],
    ) -> (Option<f64>, usize) {
        let Some(block) = &self.bm25 else {
            return (Some(0.0), 0);
        };
        let mut total_postings = 0usize;
        for (&idf_opt, &idx) in idf.iter().zip(list_indices) {
            if idf_opt.is_some() && idx != ABSENT {
                total_postings += self.list_len_by_index(idx);
            }
        }
        if total_postings == 0 {
            return (Some(0.0), 0);
        }
        if !source.prune_safe()
            || !block.all_normal_positive_tf
            || !block.doc_len_non_negative_finite
            || query.len() > MAX_PRUNE_TERMS
        {
            return (None, total_postings);
        }
        let x_min = bm25_doc_x(source, block.min_nonempty_doc_len);
        if !(x_min.is_finite() && x_min >= 0.0) {
            return (None, total_postings);
        }
        let k1_plus_1 = source.k1 + 1.0;
        let mut ub_sum = 0.0_f64;
        for ((&(_, qw), &idf_opt), &idx) in query.iter().zip(idf).zip(list_indices) {
            let Some(idf_v) = idf_opt else {
                continue;
            };
            if idx == ABSENT {
                continue;
            }
            let tf_max = block.max_tf[idx as usize];
            let Some(term_ub) = bm25_term_ub(k1_plus_1, x_min, tf_max, idf_v, qw) else {
                return (None, total_postings);
            };
            ub_sum += term_ub;
        }
        (ub_sum.is_finite().then_some(ub_sum), total_postings)
    }
}

/// 3.x 为每个 segment 建倒排：解码并规范化全部物理行（含已删除、旧版本与空值行），任何一行违反值规则都报错
/// （`ValueError`，code 1，文案不带字段名）。空值行（`valid` 为假）与空行不建倒排。
pub(crate) fn build_segment(
    data: &sparse::SparseData,
    valid: impl Fn(usize) -> bool,
) -> Result<Postings> {
    let mut normalized = Vec::with_capacity(data.len());
    for (row, bytes) in data.rows().enumerate() {
        if !valid(row) {
            normalized.push(Vec::new());
            continue;
        }
        let pairs = sparse::decode(bytes)?;
        normalized.push(sparse::normalize(&pairs, true).map_err(EngineError::InvalidArgument)?);
    }
    Ok(Postings::build(
        normalized
            .iter()
            .enumerate()
            .map(|(row, pairs)| (row as u32, pairs.as_slice())),
    ))
}

/// MemTable 块的稀疏 IP 倒排（0048）：只解码并规范化 `included` 中置位的行，并随倒排记下 `included`。
/// 任何收录行违反值规则或字节长度时返回错误（调用方不写入缓存，整体改走原路线）。
pub(crate) fn build_memtable(
    data: &sparse::SparseData,
    valid: impl Fn(usize) -> bool,
    included: SourceBits,
) -> Result<Postings> {
    let mut normalized = Vec::new();
    for row in included.live_rows() {
        if !valid(row) {
            continue;
        }
        let pairs = sparse::decode(data.row(row))?;
        let pairs = sparse::normalize(&pairs, true).map_err(EngineError::InvalidArgument)?;
        if !pairs.is_empty() {
            normalized.push((row as u32, pairs));
        }
    }
    let mut postings = Postings::build(
        normalized
            .iter()
            .map(|(row, pairs)| (*row, pairs.as_slice())),
    );
    postings.included = Some(included);
    Ok(postings)
}

/// 3.x `SparseInvertedIndex.build`：`rows` 按行号升序给出计入 N 的行（dict 语义解码后的原值，不规范化、
/// 不校验，空行也计入），`slots` 是行号的上界。doc_len 是 CPython 3.12 `sum()` 的结果，存为 float32；
/// 总长度累加未舍入的值。
pub(crate) fn build_bm25<'a>(
    rows: impl IntoIterator<Item = (u32, &'a [(u32, f32)])>,
    slots: usize,
) -> Postings {
    let mut block = Bm25Block {
        doc_len: vec![0.0; slots],
        exact_int_len: true,
        doc_len_non_negative_finite: true,
        ..Bm25Block::default()
    };
    let mut kept = Vec::new();
    let mut has_nonempty = false;
    let mut min_dl = f32::INFINITY;
    for (row, pairs) in rows {
        block.count += 1;
        let len = crate::rerank::pyval::python_sum(pairs.iter().map(|&(_, w)| f64::from(w)));
        if block.exact_int_len {
            let abs = len.abs();
            if len.is_finite() && len.fract() == 0.0 && abs <= MAX_EXACT_F32_INT {
                block.abs_total = block.abs_total.saturating_add(abs as u64);
            } else {
                block.exact_int_len = false;
            }
        }
        let dl = len as f32;
        block.doc_len[row as usize] = dl;
        if !pairs.is_empty() {
            if dl >= 0.0 && dl.is_finite() {
                if !has_nonempty || dl < min_dl {
                    min_dl = dl;
                }
                has_nonempty = true;
            } else {
                block.doc_len_non_negative_finite = false;
            }
        }
        block.total += len;
        kept.push((row, pairs));
    }
    block.min_nonempty_doc_len = if has_nonempty { min_dl } else { 0.0 };
    let mut postings = Postings::build(kept);
    let n_dims = postings.dims.len();
    let mut max_tf = Vec::with_capacity(n_dims);
    let mut all_normal_positive = true;
    for i in 0..n_dims {
        let start = postings.offsets[i];
        let end = postings.offsets[i + 1];
        let mut m = 0.0_f32;
        for &w in &postings.weights[start..end] {
            if w >= f32::MIN_POSITIVE && w.is_finite() {
                if w > m {
                    m = w;
                }
            } else {
                all_normal_positive = false;
            }
        }
        max_tf.push(m);
    }
    block.max_tf = max_tf;
    block.all_normal_positive_tf = all_normal_positive;
    postings.bm25 = Some(block);
    postings
}

/// MemTable 块的 BM25 倒排（0048）：只解码并收录 `included` 中置位的行（含空值行与空行），并随倒排记下
/// `included`。`doc_len` 按物理行号索引，未收录行为 0。
pub(crate) fn build_bm25_memtable(
    data: &sparse::SparseData,
    valid: impl Fn(usize) -> bool,
    included: SourceBits,
) -> Result<Postings> {
    let mut decoded = Vec::new();
    for row in included.live_rows() {
        let pairs = if valid(row) {
            sparse::decode(data.row(row))?
        } else {
            Vec::new()
        };
        decoded.push((row as u32, pairs));
    }
    let mut postings = build_bm25(
        decoded.iter().map(|(row, pairs)| (*row, pairs.as_slice())),
        data.len(),
    );
    postings.included = Some(included);
    Ok(postings)
}

/// 3.x 为 BM25 字段的每个 segment 建倒排：全部物理行（含已删除、旧版本与空值行）都计入 N，空值行是空 dict。
/// 只解码，字节长度错误照样报出。
pub(crate) fn build_bm25_segment(
    data: &sparse::SparseData,
    valid: impl Fn(usize) -> bool,
) -> Result<Postings> {
    let mut decoded = Vec::with_capacity(data.len());
    for (row, bytes) in data.rows().enumerate() {
        decoded.push(if valid(row) {
            sparse::decode(bytes)?
        } else {
            Vec::new()
        });
    }
    Ok(build_bm25(
        decoded
            .iter()
            .enumerate()
            .map(|(row, pairs)| (row as u32, pairs.as_slice())),
        decoded.len(),
    ))
}

/// 一个数据源（3.x 的一个 segment 或 MemTable）的 BM25 统计：由它的各块汇总。3.x 对一个 segment 只建一个
/// 倒排，本实现的一个 segment 可以有多个块。
pub(crate) struct Bm25Source {
    count: usize,
    k1: f64,
    /// 下面几项是 3.x 运算里转成 float32 的 Python 浮点（NumPy 2 / NEP 50）。
    k1_f32: f32,
    b_f32: f32,
    one_minus_b_f32: f32,
    avgdl_f32: f32,
}

impl Bm25Source {
    /// 由已知的 N 与总长度构造（0048 MemTable 按掩码统计）；N 为 0 时返回 None。
    pub(crate) fn from_totals(count: usize, total: f64, k1: f64, b: f64) -> Option<Self> {
        if count == 0 {
            return None;
        }
        let avgdl = total / count as f64;
        let avgdl = if avgdl > 0.0 { avgdl } else { 1.0 };
        Some(Self {
            count,
            k1,
            k1_f32: k1 as f32,
            b_f32: b as f32,
            one_minus_b_f32: (1.0 - b) as f32,
            avgdl_f32: avgdl as f32,
        })
    }

    /// `blocks` 是同一数据源的各块；没有计入 N 的行时返回 None（3.x `doc_count == 0` 时不打分）。
    /// 块的总长度按块序以 float64 相加：整数 tf（写入时生成的都是）的和是精确的，与 3.x 逐行相加相同。
    pub(crate) fn new(blocks: &[&Postings], k1: f64, b: f64) -> Option<Self> {
        let (count, total) = blocks
            .iter()
            .filter_map(|p| p.bm25.as_ref())
            .fold((0usize, 0.0f64), |(n, t), block| {
                (n + block.count, t + block.total)
            });
        Self::from_totals(count, total, k1, b)
    }

    /// 数据源参数是否满足精确上界剪枝的前置条件（0049 §3）。
    #[inline]
    fn prune_safe(&self) -> bool {
        self.k1 > 0.0
            && self.k1.is_finite()
            && self.k1 + 1.0 < MAX_SAFE_F64
            && self.k1_f32 > 0.0
            && self.k1_f32.is_finite()
            && self.b_f32 >= 0.0
            && self.b_f32 <= 1.0
            && self.one_minus_b_f32 >= 0.0
            && self.one_minus_b_f32.is_finite()
            && self.avgdl_f32 > 0.0
            && self.avgdl_f32.is_finite()
    }

    /// 单个词由 df 算出的 IDF（转成 float32 后参与运算）；df 为 0 时没有命中，为 None。
    /// 3.x：`math.log((N - df + 0.5) / (df + 0.5) + 1.0)`。
    pub(crate) fn idf_from_df(&self, df: usize) -> Option<f32> {
        (df > 0).then(|| (((self.count - df) as f64 + 0.5) / (df as f64 + 0.5) + 1.0).ln() as f32)
    }

    /// 一条查询每个查询词的 IDF（转成 float32 后参与运算）；df 为 0 的词没有命中，为 None。
    /// 3.x：`math.log((N - df + 0.5) / (df + 0.5) + 1.0)`，N 与 df 是整数，df 是各块倒排列表长度之和。
    #[cfg(test)]
    pub(crate) fn idf(&self, blocks: &[&Postings], query: &[(u32, f32)]) -> Vec<Option<f32>> {
        query
            .iter()
            .map(|&(dim, _)| {
                let df: usize = blocks.iter().map(|p| p.list(dim).0.len()).sum();
                self.idf_from_df(df)
            })
            .collect()
    }
}

/// 单行的 BM25 长度归一化项 `k1 * (1 - b + b * dl / avgdl)`（`f32`，与 3.x / NumPy 2 逐位一致）。
/// 块上界的 `x_min` 也共用此函数，确保 `b_f32 * dl / avgdl_f32` 下溢为 `0.0` 时同步下溢。
#[inline(always)]
fn bm25_doc_x(source: &Bm25Source, dl: f32) -> f32 {
    let x = source.b_f32 * dl / source.avgdl_f32;
    source.k1_f32 * (source.one_minus_b_f32 + x)
}

/// 单个查询词在行上的 BM25 贡献（NumPy 2 / NEP 50 逐步舍入规则）。
#[inline(always)]
fn bm25_term_score(k1_plus_1: f64, idf: f32, query_weight: f32, tf: f32, x: f32) -> f32 {
    let tf_norm = ((f64::from(tf) * k1_plus_1) as f32) / (tf + x);
    idf * tf_norm * query_weight
}

/// 单个查询词在块上的精确上界（`f64`，含次正规 `f32` 绝对舍入吸收项）。
#[inline]
fn bm25_term_ub(k1_plus_1: f64, x_min: f32, tf_max: f32, idf: f32, qw: f32) -> Option<f64> {
    if !(qw >= 0.0 && qw.is_finite() && idf >= 0.0 && idf.is_finite()) {
        return None;
    }
    if !((f64::from(tf_max) * k1_plus_1) as f32).is_finite() {
        return None;
    }
    if f64::from(idf) * k1_plus_1 >= MAX_SAFE_F64 {
        return None;
    }
    if idf == 0.0 || qw == 0.0 {
        return Some(0.0);
    }
    let denom = f64::from(tf_max) + f64::from(x_min);
    if !(denom > 0.0 && denom.is_finite()) {
        return None;
    }
    let tf_norm_ub = (f64::from(tf_max) * k1_plus_1) / denom;
    let qw64 = f64::from(qw);
    let ub = (tf_norm_ub + SUBNORMAL_STEP) * f64::from(idf) * qw64 + SUBNORMAL_STEP * (qw64 + 1.0);
    (ub.is_finite() && ub < MAX_SAFE_F64).then_some(ub)
}

/// 将升序切片 `rows` 的游标 `*pos` 指数跳读推进到首个 `>= target` 的位置；若命中返回 `true`。
#[inline(always)]
fn advance_to(rows: &[u32], pos: &mut usize, target: u32) -> bool {
    let mut p = *pos;
    let len = rows.len();
    if p >= len {
        return false;
    }
    let cur = rows[p];
    if cur >= target {
        return cur == target;
    }
    let mut step = 1usize;
    while let Some(&v) = rows.get(p.saturating_add(step)) {
        if v >= target {
            break;
        }
        p += step;
        step = step.saturating_mul(2);
    }
    let lo = p + 1;
    let hi = p.saturating_add(step).saturating_add(1).min(len);
    let idx = lo + rows[lo..hi].partition_point(|&r| r < target);
    *pos = idx;
    idx < len && rows[idx] == target
}

#[derive(Clone, Copy)]
struct Bm25Cursor<'a> {
    rows: &'a [u32],
    weights: &'a [f32],
    pos: usize,
    idf: f32,
    qw: f32,
    ub: f64,
    orig_idx: u8,
}

impl Bm25Cursor<'_> {
    const EMPTY: Self = Self {
        rows: &[],
        weights: &[],
        pos: 0,
        idf: 0.0,
        qw: 0.0,
        ub: 0.0,
        orig_idx: 0,
    };
}

/// BM25 块级快速打分（0049）：按预解析槽位 `list_indices` 执行；满足安全前置条件且 `query.len() <= 64` 时
/// 走单词快路径或精确 MaxScore DAAT，其余情况自动回退快速 `f32` TAAT。
/// `emit` 返回接受后更新的最新正阈值（未凑满 `take` 或阈值 `<= 0` 时返回 `0.0`）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn score_bm25_fast(
    postings: &Postings,
    source: &Bm25Source,
    idf: &[Option<f32>],
    query: &[(u32, f32)],
    list_indices: &[u32],
    all_live: bool,
    live: impl Fn(u32) -> bool,
    mut threshold: f32,
    scratch: &mut Scratch,
    mut emit: impl FnMut(u32, Score) -> f32,
) {
    let Some(block) = &postings.bm25 else {
        return;
    };
    let doc_len = &block.doc_len;
    let k1_plus_1 = source.k1 + 1.0;

    // 游标快路径准入：须同时满足 query.len() <= 64（保证 orig_idx < 64）、块/源安全前置条件、
    // x_min 有限非负且所有命中词项的 term_ub 有效。
    if query.len() <= MAX_DAAT_TERMS
        && doc_len.len() <= u32::MAX as usize
        && source.prune_safe()
        && block.all_normal_positive_tf
        && block.doc_len_non_negative_finite
    {
        let x_min = bm25_doc_x(source, block.min_nonempty_doc_len);
        if x_min.is_finite() && x_min >= 0.0 {
            let mut cursors = [Bm25Cursor::EMPTY; MAX_DAAT_TERMS];
            let mut m = 0usize;
            let mut all_safe = true;
            for (orig_idx, ((&(_, qw), &idf_opt), &idx)) in
                query.iter().zip(idf).zip(list_indices).enumerate()
            {
                let Some(idf_v) = idf_opt else {
                    continue;
                };
                if idx == ABSENT {
                    continue;
                }
                let (rows, weights) = postings.list_by_index(idx);
                if rows.is_empty() {
                    continue;
                }
                let tf_max = block.max_tf[idx as usize];
                let Some(ub) = bm25_term_ub(k1_plus_1, x_min, tf_max, idf_v, qw) else {
                    all_safe = false;
                    break;
                };
                cursors[m] = Bm25Cursor {
                    rows,
                    weights,
                    pos: 0,
                    idf: idf_v,
                    qw,
                    ub,
                    orig_idx: orig_idx as u8,
                };
                m += 1;
            }
            if all_safe {
                if m == 0 {
                    return;
                }
                if m == 1 {
                    let c = &cursors[0];
                    if upper_bound_below(c.ub, threshold, 1) {
                        return;
                    }
                    let first_hit = u32::from(c.orig_idx);
                    let idf_v = c.idf;
                    let qw = c.qw;
                    for (&row, &tf) in c.rows.iter().zip(c.weights) {
                        if !all_live && !live(row) {
                            continue;
                        }
                        let x = bm25_doc_x(source, doc_len[row as usize]);
                        let term = bm25_term_score(k1_plus_1, idf_v, qw, tf, x);
                        // 从 `0.0_f32 + term` 起算，保证 `-0.0` 归正为 `+0.0`。
                        let score = 0.0_f32 + term;
                        let next_t = emit(
                            row,
                            Score {
                                exact: f64::from(score),
                                first_hit,
                            },
                        );
                        if next_t > threshold {
                            threshold = next_t;
                            if upper_bound_below(c.ub, threshold, 1) {
                                return;
                            }
                        }
                    }
                    return;
                }
                if threshold > 0.0 && threshold.is_finite() {
                    let active = &mut cursors[..m];
                    // 上界升序、同上界按列表长度降序（高频低上界词排前作为非必需词）。
                    active.sort_unstable_by(|a, b| {
                        a.ub.total_cmp(&b.ub)
                            .then_with(|| b.rows.len().cmp(&a.rows.len()))
                    });
                    let mut prefix_ub = [0.0_f64; MAX_DAAT_TERMS + 1];
                    for i in 0..m {
                        prefix_ub[i + 1] = prefix_ub[i] + active[i].ub;
                    }
                    let mut split = 0usize;
                    while split < m && upper_bound_below(prefix_ub[split + 1], threshold, m) {
                        split += 1;
                    }
                    if split == m {
                        return;
                    }
                    if split > 0 {
                        let mut hit_terms = [0.0_f32; MAX_DAAT_TERMS];
                        let mut ess_tfs = [0.0_f32; MAX_DAAT_TERMS];
                        loop {
                            let mut min_doc = u32::MAX;
                            for c in &active[split..m] {
                                if c.pos < c.rows.len() {
                                    let d = c.rows[c.pos];
                                    if d < min_doc {
                                        min_doc = d;
                                    }
                                }
                            }
                            if min_doc == u32::MAX {
                                return;
                            }
                            if !all_live && !live(min_doc) {
                                for c in &mut active[split..m] {
                                    if c.pos < c.rows.len() && c.rows[c.pos] == min_doc {
                                        c.pos += 1;
                                    }
                                }
                                continue;
                            }
                            // 阶段 1：仅以命中必需词上界和 + prefix_ub[split] 粗判，免除法。
                            let mut ess_ub_sum = 0.0_f64;
                            let mut ess_mask = 0_u64;
                            for (offset, c) in active[split..m].iter_mut().enumerate() {
                                if c.pos < c.rows.len() && c.rows[c.pos] == min_doc {
                                    let k = split + offset;
                                    ess_ub_sum += c.ub;
                                    ess_mask |= 1_u64 << k;
                                    ess_tfs[k] = c.weights[c.pos];
                                    c.pos += 1;
                                }
                            }
                            if upper_bound_below(ess_ub_sum + prefix_ub[split], threshold, m) {
                                continue;
                            }
                            // 阶段 2：整行仅算一次 x，精确累加命中的必需词。
                            let x = bm25_doc_x(source, doc_len[min_doc as usize]);
                            let mut partial_score = 0.0_f64;
                            let mut hit_mask = 0_u64;
                            let mut rem_ess = ess_mask;
                            while rem_ess != 0 {
                                let k = rem_ess.trailing_zeros() as usize;
                                rem_ess &= rem_ess - 1;
                                let c = &active[k];
                                let term = bm25_term_score(k1_plus_1, c.idf, c.qw, ess_tfs[k], x);
                                partial_score += f64::from(term);
                                let orig = usize::from(c.orig_idx);
                                hit_terms[orig] = term;
                                hit_mask |= 1_u64 << orig;
                            }
                            if upper_bound_below(partial_score + prefix_ub[split], threshold, m) {
                                continue;
                            }
                            // 阶段 3：从大上界到小上界跳读非必需词，按 partial_score + prefix_ub[k] 早停；
                            // 未淘汰文档必须走完至 k = 0，保留 ub == 0.0 词的 first_hit。
                            let mut pruned = false;
                            for k in (0..split).rev() {
                                let c = &mut active[k];
                                if advance_to(c.rows, &mut c.pos, min_doc) {
                                    let tf = c.weights[c.pos];
                                    c.pos += 1;
                                    let term = bm25_term_score(k1_plus_1, c.idf, c.qw, tf, x);
                                    partial_score += f64::from(term);
                                    let orig = usize::from(c.orig_idx);
                                    hit_terms[orig] = term;
                                    hit_mask |= 1_u64 << orig;
                                }
                                if upper_bound_below(partial_score + prefix_ub[k], threshold, m) {
                                    pruned = true;
                                    break;
                                }
                            }
                            if pruned {
                                continue;
                            }
                            // 按原始查询词序（orig_idx 升序）从 0.0_f32 累加，与 TAAT 逐位一致。
                            let first_hit = hit_mask.trailing_zeros();
                            let mut score = 0.0_f32;
                            let mut rem = hit_mask;
                            while rem != 0 {
                                let orig = rem.trailing_zeros() as usize;
                                rem &= rem - 1;
                                score += hit_terms[orig];
                            }
                            let next_t = emit(
                                min_doc,
                                Score {
                                    exact: f64::from(score),
                                    first_hit,
                                },
                            );
                            if next_t > threshold {
                                threshold = next_t;
                                while split < m
                                    && upper_bound_below(prefix_ub[split + 1], threshold, m)
                                {
                                    split += 1;
                                }
                                if split == m {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 快速 `f32` TAAT 回退：首块无阈值、无非必需词、长查询或非安全边界数据均走这里。
    scratch.ensure_bm25(doc_len.len());
    for (index, ((&(_, query_weight), &idf_opt), &idx)) in
        query.iter().zip(idf).zip(list_indices).enumerate()
    {
        let Some(idf_v) = idf_opt else {
            continue;
        };
        if idx == ABSENT {
            continue;
        }
        let (rows, weights) = postings.list_by_index(idx);
        if all_live {
            for (&row, &tf) in rows.iter().zip(weights) {
                let slot = row as usize;
                let x = bm25_doc_x(source, doc_len[slot]);
                let term = bm25_term_score(k1_plus_1, idf_v, query_weight, tf, x);
                if scratch.first_hit[slot] == UNTOUCHED {
                    scratch.first_hit[slot] = index as u32;
                    scratch.bm25_scores[slot] = 0.0_f32 + term;
                    scratch.touched.push(row);
                } else {
                    scratch.bm25_scores[slot] += term;
                }
            }
        } else {
            for (&row, &tf) in rows.iter().zip(weights) {
                if !live(row) {
                    continue;
                }
                let slot = row as usize;
                let x = bm25_doc_x(source, doc_len[slot]);
                let term = bm25_term_score(k1_plus_1, idf_v, query_weight, tf, x);
                if scratch.first_hit[slot] == UNTOUCHED {
                    scratch.first_hit[slot] = index as u32;
                    scratch.bm25_scores[slot] = 0.0_f32 + term;
                    scratch.touched.push(row);
                } else {
                    scratch.bm25_scores[slot] += term;
                }
            }
        }
    }
    for row in scratch.touched.drain(..) {
        let slot = row as usize;
        let first_hit = std::mem::replace(&mut scratch.first_hit[slot], UNTOUCHED);
        emit(
            row,
            Score {
                exact: f64::from(scratch.bm25_scores[slot]),
                first_hit,
            },
        );
    }
}

/// 3.x `SparseInvertedIndex.search` 在一个块上的原路线参考累加（仅测试对拍基准使用）。
#[cfg(test)]
pub(crate) fn score_bm25(
    postings: &Postings,
    source: &Bm25Source,
    idf: &[Option<f32>],
    query: &[(u32, f32)],
    live: impl Fn(u32) -> bool,
    scratch: &mut Scratch,
    mut emit: impl FnMut(u32, Score),
) {
    let Some(block) = &postings.bm25 else {
        return;
    };
    scratch.ensure_ip(block.doc_len.len());
    let k1_plus_1 = source.k1 + 1.0;
    for (index, (&(dim, query_weight), idf)) in query.iter().zip(idf).enumerate() {
        let Some(idf) = *idf else {
            continue;
        };
        let (rows, weights) = postings.list(dim);
        for (&row, &tf) in rows.iter().zip(weights) {
            if !live(row) {
                continue;
            }
            let slot = row as usize;
            let dl = block.doc_len[slot];
            let x = source.b_f32 * dl / source.avgdl_f32;
            let x = source.k1_f32 * (source.one_minus_b_f32 + x);
            let tf_norm = ((f64::from(tf) * k1_plus_1) as f32) / (tf + x);
            let term = idf * tf_norm * query_weight;
            if scratch.first_hit[slot] == UNTOUCHED {
                scratch.first_hit[slot] = index as u32;
                scratch.exact[slot] = 0.0;
                scratch.touched.push(row);
            }
            scratch.exact[slot] = f64::from(scratch.exact[slot] as f32 + term);
        }
    }
    for row in scratch.touched.drain(..) {
        let slot = row as usize;
        let first_hit = std::mem::replace(&mut scratch.first_hit[slot], UNTOUCHED);
        emit(
            row,
            Score {
                exact: scratch.exact[slot],
                first_hit,
            },
        );
    }
}

/// 一行的打分：double 分数与首个命中的查询维度序号。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Score {
    pub(crate) exact: f64,
    pub(crate) first_hit: u32,
}

/// 按 3.x 的累加顺序为稀疏 IP `query` 打分，`all_live` 为真时免除逐行位图查找；
/// 首项从 `0.0 + prod` 起算以保持 `-0.0 → +0.0`。
pub(crate) fn score_ip(
    postings: &Postings,
    query: &[(u32, f32)],
    rows_len: usize,
    all_live: bool,
    live: impl Fn(u32) -> bool,
    scratch: &mut Scratch,
    mut emit: impl FnMut(u32, Score),
) {
    scratch.ensure_ip(rows_len);
    for (index, &(dim, query_weight)) in query.iter().enumerate() {
        let (rows, weights) = postings.list(dim);
        let qw = f64::from(query_weight);
        if all_live {
            for (&row, &weight) in rows.iter().zip(weights) {
                let slot = row as usize;
                let prod = qw * f64::from(weight);
                if scratch.first_hit[slot] == UNTOUCHED {
                    scratch.first_hit[slot] = index as u32;
                    scratch.exact[slot] = 0.0 + prod;
                    scratch.touched.push(row);
                } else {
                    scratch.exact[slot] += prod;
                }
            }
        } else {
            for (&row, &weight) in rows.iter().zip(weights) {
                if !live(row) {
                    continue;
                }
                let slot = row as usize;
                let prod = qw * f64::from(weight);
                if scratch.first_hit[slot] == UNTOUCHED {
                    scratch.first_hit[slot] = index as u32;
                    scratch.exact[slot] = 0.0 + prod;
                    scratch.touched.push(row);
                } else {
                    scratch.exact[slot] += prod;
                }
            }
        }
    }
    for row in scratch.touched.drain(..) {
        let slot = row as usize;
        let first_hit = std::mem::replace(&mut scratch.first_hit[slot], UNTOUCHED);
        emit(
            row,
            Score {
                exact: scratch.exact[slot],
                first_hit,
            },
        );
    }
}

/// 按 3.x 的累加顺序为 `query` 打分，只看 `live` 为真的行（测试对照基准）。
#[cfg(test)]
pub(crate) fn score(
    postings: &Postings,
    query: &[(u32, f32)],
    live: impl Fn(u32) -> bool,
    scratch: &mut Scratch,
    mut emit: impl FnMut(u32, Score),
) {
    for (index, &(dim, query_weight)) in query.iter().enumerate() {
        let (rows, weights) = postings.list(dim);
        for (&row, &weight) in rows.iter().zip(weights) {
            if !live(row) {
                continue;
            }
            let slot = row as usize;
            if scratch.first_hit[slot] == UNTOUCHED {
                scratch.first_hit[slot] = index as u32;
                scratch.exact[slot] = 0.0;
                scratch.touched.push(row);
            }
            scratch.exact[slot] += f64::from(query_weight) * f64::from(weight);
        }
    }
    for row in scratch.touched.drain(..) {
        let slot = row as usize;
        let first_hit = std::mem::replace(&mut scratch.first_hit[slot], UNTOUCHED);
        emit(
            row,
            Score {
                exact: scratch.exact[slot],
                first_hit,
            },
        );
    }
}

/// 未被当前查询触及的行。查询的维度数来自打包字节的长度，到不了 `u32::MAX`。
const UNTOUCHED: u32 = u32::MAX;

/// 打分的工作区：稀疏 IP 使用 `exact`（每行 8 字节），BM25 TAAT 使用 `bm25_scores`（每行 4 字节），
/// 与 `first_hit`（每行 4 字节）均按物理行数惰性扩容，避免走 MaxScore / 单词快路径的叶子白分配缓冲。
#[derive(Default)]
pub(crate) struct Scratch {
    exact: Vec<f64>,
    bm25_scores: Vec<f32>,
    first_hit: Vec<u32>,
    touched: Vec<u32>,
}

impl Scratch {
    pub(crate) fn with_rows(rows: usize) -> Self {
        Self {
            exact: vec![0.0; rows],
            bm25_scores: Vec::new(),
            first_hit: vec![UNTOUCHED; rows],
            touched: Vec::new(),
        }
    }

    #[inline]
    fn ensure_bm25(&mut self, rows: usize) {
        if self.bm25_scores.len() < rows {
            self.bm25_scores.resize(rows, 0.0);
        }
        if self.first_hit.len() < rows {
            self.first_hit.resize(rows, UNTOUCHED);
        }
    }

    #[inline]
    fn ensure_ip(&mut self, rows: usize) {
        if self.exact.len() < rows {
            self.exact.resize(rows, 0.0);
        }
        if self.first_hit.len() < rows {
            self.first_hit.resize(rows, UNTOUCHED);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(pairs: &[(u32, f32)]) -> Vec<u8> {
        pairs
            .iter()
            .flat_map(|(d, w)| d.to_le_bytes().into_iter().chain(w.to_le_bytes()))
            .collect()
    }

    fn scores(postings: &Postings, query: &[(u32, f32)], rows: usize) -> Vec<(u32, Score)> {
        let mut out = Vec::new();
        let mut scratch = Scratch::with_rows(rows);
        score(
            postings,
            query,
            |_| true,
            &mut scratch,
            |row, s| out.push((row, s)),
        );
        out.sort_by_key(|&(row, _)| row);
        out
    }

    #[test]
    fn scores_accumulate_in_query_order_and_record_first_hit() {
        let data = sparse::SparseData::from_rows([
            pack(&[(1, 1.0), (5, 2.0)]),
            pack(&[(5, 3.0)]),
            Vec::new(),
            pack(&[(9, 1.0)]),
        ]);
        let postings = build_segment(&data, |_| true).unwrap();
        let got = scores(&postings, &[(5, 1.0), (1, 0.5)], 4);
        assert_eq!(
            got,
            vec![
                (
                    0,
                    Score {
                        exact: 2.5,
                        first_hit: 0
                    }
                ),
                (
                    1,
                    Score {
                        exact: 3.0,
                        first_hit: 0
                    }
                ),
            ]
        );
        // 维度 1 先出现时，行 0 的首个命中维度序号为 0，行 1 为 1。
        let got = scores(&postings, &[(1, 1.0), (5, 1.0)], 4);
        assert_eq!(got[0].1.first_hit, 0);
        assert_eq!(got[1].1.first_hit, 1);
        // f32 下溢的乘积在 double 中仍为正，行照样返回。
        let tiny = sparse::SparseData::from_rows([pack(&[(0, 1e-30)])]);
        let got = scores(&build_segment(&tiny, |_| true).unwrap(), &[(0, 1e-30)], 1);
        assert!(got[0].1.exact > 0.0 && (got[0].1.exact as f32) == 0.0);
    }

    fn bm25_scores(
        blocks: &[&Postings],
        query: &[(u32, f32)],
        k1: f64,
        b: f64,
    ) -> Vec<Vec<(u32, Score)>> {
        let source = Bm25Source::new(blocks, k1, b).unwrap();
        let idf = source.idf(blocks, query);
        blocks
            .iter()
            .map(|block| {
                let mut out = Vec::new();
                let rows = block.bm25.as_ref().unwrap().doc_len.len();
                let mut scratch = Scratch::with_rows(rows);
                score_bm25(
                    block,
                    &source,
                    &idf,
                    query,
                    |_| true,
                    &mut scratch,
                    |row, s| out.push((row, s)),
                );
                out.sort_by_key(|&(row, _)| row);
                out
            })
            .collect()
    }

    /// 一个 segment 拆成多个块时，N、总长度与 df 按数据源汇总，分数与整块逐位相同（整数 tf）。
    #[test]
    fn bm25_blocks_of_one_source_score_like_a_single_block() {
        let rows: Vec<Vec<(u32, f32)>> = vec![
            vec![(1, 1.0), (2, 2.0)],
            vec![],
            vec![(2, 3.0), (7, 1.0)],
            vec![(1, 4.0)],
            vec![(7, 2.0), (1, 1.0), (9, 5.0)],
        ];
        let block = |range: std::ops::Range<usize>| {
            build_bm25(
                rows[range.clone()]
                    .iter()
                    .enumerate()
                    .map(|(row, pairs)| (row as u32, pairs.as_slice())),
                range.len(),
            )
        };
        let whole = block(0..5);
        let (left, right) = (block(0..2), block(2..5));
        let query = [(1, 1.0), (7, 2.0), (2, 1.0), (4, 1.0)];
        for (k1, b) in [(1.5, 0.75), (0.3, 0.0), (2.0, 1.0)] {
            let single = bm25_scores(&[&whole], &query, k1, b).remove(0);
            let split = bm25_scores(&[&left, &right], &query, k1, b);
            let shifted: Vec<(u32, Score)> = split[0]
                .iter()
                .copied()
                .chain(split[1].iter().map(|&(row, s)| (row + 2, s)))
                .collect();
            assert_eq!(single, shifted);
        }
        // 第 3 个查询词（维度 2）在行 0 与行 2 中，首个命中的序号来自查询词顺序。
        let single = bm25_scores(&[&whole], &query, 1.5, 0.75).remove(0);
        assert_eq!(
            single
                .iter()
                .map(|(row, s)| (*row, s.first_hit))
                .collect::<Vec<_>>(),
            vec![(0, 0), (2, 1), (3, 0), (4, 0)]
        );
        // 只有空行的数据源：N 不为 0，avgdl 取 1，没有命中；没有行时不打分。
        let empty = build_bm25([(0, [].as_slice())], 1);
        assert!(bm25_scores(&[&empty], &query, 1.5, 0.75)[0].is_empty());
        assert!(Bm25Source::new(&[&build_bm25([], 0)], 1.5, 0.75).is_none());
    }

    /// 块与数据源的总长度以 float64 逐行累加，avgdl 在 float64 中算出后才转 float32（3.x 的 `total_length` 是
    /// Python 浮点）；非整数 tf 时用 float32 累加会得到不同的 avgdl。
    #[test]
    fn bm25_total_length_accumulates_in_f64() {
        let rows: Vec<Vec<(u32, f32)>> = (0..1000).map(|_| vec![(1, 0.1)]).collect();
        let block = build_bm25(
            rows.iter()
                .enumerate()
                .map(|(row, pairs)| (row as u32, pairs.as_slice())),
            rows.len(),
        );
        let total = (0..1000).fold(0.0f64, |t, _| t + f64::from(0.1f32));
        let source = Bm25Source::new(&[&block], 1.5, 0.75).unwrap();
        assert_eq!(source.avgdl_f32, (total / 1000.0) as f32);
        assert_ne!(
            source.avgdl_f32,
            (0..1000).fold(0.0f32, |t, _| t + 0.1) / 1000.0,
            "数据须能区分 float32 累加"
        );
    }

    /// doc_len 是 CPython 3.12 `sum()`（Neumaier 补偿）的结果，再存为 float32。
    #[test]
    fn bm25_doc_len_uses_python_sum() {
        // 逐项相加得 0（1 被 1e30 吞掉），CPython 3.12 的 sum() 得 1。
        let pairs = [(1, 1e30_f32), (2, 1.0), (3, -1e30)];
        let block = build_bm25([(0, pairs.as_slice())], 1);
        let stats = block.bm25.as_ref().unwrap();
        assert_eq!(stats.doc_len, vec![1.0]);
        assert_eq!(stats.total, 1.0);
    }

    #[test]
    fn segment_build_rejects_bad_rows_like_3x_but_skips_nulls() {
        let bad = sparse::SparseData::from_rows([pack(&[(1, 1.0)]), pack(&[(1, -1.0)])]);
        let error = build_segment(&bad, |_| true).unwrap_err();
        assert!(matches!(error, EngineError::InvalidArgument(_)));
        assert_eq!(
            error.to_string(),
            "sparse weight at dimension 1 must be finite, non-negative float32"
        );
        assert!(build_segment(&bad, |row| row == 0).is_ok());
        let short = sparse::SparseData::from_rows([vec![0; 7]]);
        assert_eq!(
            build_segment(&short, |_| true).unwrap_err().to_string(),
            "sparse vector bytes length 7 is not a multiple of 8"
        );
        // 零权重与乱序、重复维度按 dict 语义规范化，不报错。
        let odd = sparse::SparseData::from_rows([pack(&[(5, 1.0), (1, 0.0), (5, 3.0)])]);
        let postings = build_segment(&odd, |_| true).unwrap();
        assert_eq!(scores(&postings, &[(5, 1.0)], 1)[0].1.exact, 3.0);
        assert!(scores(&postings, &[(1, 1.0)], 1).is_empty());
    }

    #[test]
    fn bm25_memtable_exact_int_condition_and_masked_stats() {
        let data = sparse::SparseData::from_rows([
            pack(&[(1, 2.0), (2, 3.0)]),
            pack(&[(1, 4.0)]),
            Vec::new(),
            pack(&[(2, 1.0), (7, 5.0)]),
        ]);
        let included = SourceBits::from_live(&[true, false, true, true]);
        let postings = build_bm25_memtable(&data, |row| row != 2, included.clone()).unwrap();
        assert_eq!(postings.included(), Some(&included));
        // 收录行长度分别为 5、0（空值行）、6，绝对值之和 11。
        assert_eq!(postings.bm25_exact_abs_total(), Some(11));
        assert_eq!(postings.bm25_masked_total(&included), 11.0);
        assert_eq!(postings.term_df(1, None), 1);
        assert_eq!(postings.term_df(2, None), 2);
        // 部分失效掩码：只留行 2（空值行）和行 3。
        let partial = SourceBits::from_live(&[false, false, true, true]);
        assert_eq!(postings.bm25_masked_total(&partial), 6.0);
        assert_eq!(postings.term_df(1, Some(&partial)), 0);
        assert_eq!(postings.term_df(2, Some(&partial)), 1);
        assert_eq!(postings.term_df(7, Some(&partial)), 1);
        // 过滤后为空。
        let empty = SourceBits::from_live(&[false, false, false, false]);
        assert_eq!(postings.bm25_masked_total(&empty), 0.0);
        assert_eq!(postings.term_df(2, Some(&empty)), 0);
        assert!(Bm25Source::from_totals(0, 0.0, 1.5, 0.75).is_none());

        // 边界：恰好 ±2^24 满足整数条件，±(2^24 + 1)、非整数与 NaN 不满足；负词频计入绝对值之和。
        let exact_bound = build_bm25(
            [
                (0, [(1, 16_777_216.0_f32)].as_slice()),
                (1, [(1, -16_777_216.0_f32)].as_slice()),
            ],
            2,
        );
        assert_eq!(exact_bound.bm25_exact_abs_total(), Some(2 * (1_u64 << 24)));
        let over_bound = build_bm25([(0, [(1, 16_777_216.0_f32), (2, 1.0_f32)].as_slice())], 1);
        assert_eq!(over_bound.bm25_exact_abs_total(), None);
        let neg_over = build_bm25([(0, [(1, -16_777_216.0_f32), (2, -1.0_f32)].as_slice())], 1);
        assert_eq!(neg_over.bm25_exact_abs_total(), None);
        let fractional = build_bm25([(0, [(1, 0.5_f32)].as_slice())], 1);
        assert_eq!(fractional.bm25_exact_abs_total(), None);
        let nan_row = build_bm25([(0, [(1, f32::NAN)].as_slice())], 1);
        assert_eq!(nan_row.bm25_exact_abs_total(), None);
        // 含负词频且为小整数时计入绝对值之和，而非相互抵消后的净和。
        let neg_cancel = build_bm25(
            [
                (0, [(1, 100.0_f32)].as_slice()),
                (1, [(1, -100.0_f32)].as_slice()),
            ],
            2,
        );
        assert_eq!(neg_cancel.bm25_exact_abs_total(), Some(200));

        // 跨块绝对值之和边界：恰好 2^53 通过，2^53 + 1、u64 溢出、含 None 均拒绝。
        assert!(bm25_exact_abs_within_limit([
            Some(MAX_EXACT_F64_INT - 10),
            Some(10),
        ]));
        assert!(!bm25_exact_abs_within_limit([
            Some(MAX_EXACT_F64_INT),
            Some(1),
        ]));
        assert!(!bm25_exact_abs_within_limit([Some(u64::MAX), Some(1)]));
        assert!(!bm25_exact_abs_within_limit([Some(10), None, Some(20)]));
    }

    #[test]
    fn memtable_build_skips_inactive_bad_rows_and_rejects_active_bad_rows() {
        let data = sparse::SparseData::from_rows([
            pack(&[(1, 2.0)]),
            pack(&[(1, -1.0)]), // 坏行（负权重）
            vec![0; 5],         // 坏行（字节长度不是 8 的倍数）
            pack(&[(3, 4.0)]),
        ]);
        // 坏行不在 included 内时正常构建。
        let ok_bits = SourceBits::from_live(&[true, false, false, true]);
        let postings = build_memtable(&data, |_| true, ok_bits.clone()).unwrap();
        assert_eq!(postings.included(), Some(&ok_bits));
        assert_eq!(scores(&postings, &[(1, 1.0), (3, 1.0)], 4).len(), 2);
        // 坏行在 included 内时返回错误。
        let bad_weight = SourceBits::from_live(&[true, true, false, false]);
        assert!(build_memtable(&data, |_| true, bad_weight).is_err());
        let bad_bytes = SourceBits::from_live(&[true, false, true, false]);
        assert!(build_memtable(&data, |_| true, bad_bytes).is_err());
        assert!(
            build_bm25_memtable(
                &data,
                |_| true,
                SourceBits::from_live(&[true, false, true, false])
            )
            .is_err()
        );
        // 空值坏行不解码。
        let null_bad = SourceBits::from_live(&[true, true, true, false]);
        assert!(build_memtable(&data, |row| row == 0, null_bad).is_ok());
    }

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
            self.0
        }
        fn range(&mut self, n: usize) -> usize {
            ((self.next() >> 16) as usize) % n
        }
    }

    /// 精确全序键：按 BM25 分数降序（NaN 排最后），并列按 first_hit、块序号、行号升序。
    fn bm25_rank_key(score: Score, block_idx: usize, row: u32) -> (bool, u32, u32, usize, u32) {
        let s = score.exact as f32;
        if s.is_nan() {
            return (true, 0, score.first_hit, block_idx, row);
        }
        let bits = s.to_bits();
        let asc = if bits >> 31 == 1 {
            !bits
        } else {
            bits | (1 << 31)
        };
        (false, !asc, score.first_hit, block_idx, row)
    }

    /// 以 unpruned `score_bm25` 为参考，在多块上计算精确 top-k（分数位模式、first_hit、块、行）。
    fn run_taat_topk(
        blocks: &[&Postings],
        masks: &[Option<&SourceBits>],
        source: &Bm25Source,
        idf: &[Option<f32>],
        query: &[(u32, f32)],
        take: usize,
    ) -> Vec<(u64, u32, usize, u32)> {
        let mut all = Vec::new();
        for (bi, (&block, &mask)) in blocks.iter().zip(masks).enumerate() {
            let rows = block.bm25.as_ref().unwrap().doc_len.len();
            let mut scratch = Scratch::with_rows(rows);
            score_bm25(
                block,
                source,
                idf,
                query,
                |r| mask.is_none_or(|m| m.get(r as usize)),
                &mut scratch,
                |row, s| all.push((s, bi, row)),
            );
        }
        all.sort_by_key(|&(s, bi, row)| bm25_rank_key(s, bi, row));
        all.truncate(take);
        all.into_iter()
            .map(|(s, bi, row)| (s.exact.to_bits(), s.first_hit, bi, row))
            .collect()
    }

    /// 用 `bm25_block_ub` + `score_bm25_fast`（含实时抬高阈值与初始阈值）跑多块 top-k。
    #[allow(clippy::too_many_arguments)]
    fn run_fast_topk(
        blocks: &[&Postings],
        masks: &[Option<&SourceBits>],
        source: &Bm25Source,
        idf: &[Option<f32>],
        query: &[(u32, f32)],
        take: usize,
        initial_threshold: f32,
        scratch: &mut Scratch,
    ) -> Vec<(u64, u32, usize, u32)> {
        let mut ord: Vec<(usize, Option<f64>, Vec<u32>)> = blocks
            .iter()
            .enumerate()
            .filter_map(|(bi, b)| {
                let idxs: Vec<u32> = query.iter().map(|&(d, _)| b.find(d)).collect();
                let (ub, cnt) = b.bm25_block_ub(source, idf, query, &idxs);
                (cnt > 0).then_some((bi, ub, idxs))
            })
            .collect();
        let all_known = ord.iter().all(|x| x.1.is_some());
        if all_known && ord.len() > 1 {
            ord.sort_unstable_by(|a, b| {
                b.1.unwrap_or(0.0)
                    .total_cmp(&a.1.unwrap_or(0.0))
                    .then_with(|| a.0.cmp(&b.0))
            });
        }
        let mut top: Vec<(Score, usize, u32)> = Vec::new();
        let mut threshold = initial_threshold;
        for (bi, ub_opt, idxs) in ord {
            if let Some(ub) = ub_opt
                && upper_bound_below(ub, threshold, query.len())
            {
                if all_known {
                    break;
                }
                continue;
            }
            let mask = masks[bi];
            let all_live = mask.is_none_or(SourceBits::all_live);
            score_bm25_fast(
                blocks[bi],
                source,
                idf,
                query,
                &idxs,
                all_live,
                |r| mask.is_none_or(|m| m.get(r as usize)),
                threshold,
                scratch,
                |row, s| {
                    top.push((s, bi, row));
                    if take > 0 && top.len() >= take {
                        top.sort_by_key(|&(sc, b, r)| bm25_rank_key(sc, b, r));
                        top.truncate(take);
                        let kth = top[take - 1].0.exact as f32;
                        if kth > threshold && kth.is_finite() {
                            threshold = kth;
                        }
                    }
                    threshold
                },
            );
        }
        top.sort_by_key(|&(sc, bi, row)| bm25_rank_key(sc, bi, row));
        top.truncate(take);
        top.into_iter()
            .map(|(s, bi, row)| (s.exact.to_bits(), s.first_hit, bi, row))
            .collect()
    }

    #[test]
    fn bm25_fast_random_fuzz_matches_taat_bitwise() {
        let mut rng = Lcg(0x0049_5eed_cafe_babe);
        let block_lens = [1usize, 7, 64, 129, 257, 513];
        let mut blocks = Vec::new();
        for &len in &block_lens {
            let mut rows_data: Vec<Vec<(u32, f32)>> = Vec::with_capacity(len);
            for _ in 0..len {
                if rng.range(10) == 0 {
                    rows_data.push(Vec::new()); // 空行 / 空值行
                    continue;
                }
                let mut pairs = Vec::new();
                // 幂律分布：高频词 0..4 几乎覆满全部行，尾词 5..80 稀疏，触发 MaxScore 非必需词剪枝。
                if rng.range(100) < 92 {
                    pairs.push((0, (1 + rng.range(3)) as f32));
                }
                if rng.range(100) < 80 {
                    pairs.push((1, (1 + rng.range(3)) as f32));
                }
                if rng.range(100) < 60 {
                    pairs.push((2, (1 + rng.range(4)) as f32));
                }
                let extra = rng.range(6);
                for _ in 0..extra {
                    let dim = 3 + rng.range(77) as u32;
                    if !pairs.iter().any(|&(d, _)| d == dim) {
                        pairs.push((dim, (1 + rng.range(5)) as f32));
                    }
                }
                rows_data.push(pairs);
            }
            blocks.push(build_bm25(
                rows_data
                    .iter()
                    .enumerate()
                    .map(|(r, p)| (r as u32, p.as_slice())),
                len,
            ));
        }
        let block_refs: Vec<&Postings> = blocks.iter().collect();
        let mut scratch = Scratch::default();

        for (k1, b) in [(1.5, 0.75), (1.2, 0.0), (2.0, 1.0), (0.3, 0.5)] {
            let source = Bm25Source::new(&block_refs, k1, b).unwrap();
            for trial in 0..60 {
                // 构造全活、半活、含全死块的掩码。
                let mask_storage: Vec<Option<SourceBits>> = block_lens
                    .iter()
                    .enumerate()
                    .map(|(bi, &len)| match (trial + bi) % 4 {
                        0 => None,
                        1 => Some(SourceBits::from_live(&vec![true; len])),
                        2 => Some(SourceBits::from_live(
                            &(0..len).map(|_| rng.range(3) != 0).collect::<Vec<_>>(),
                        )),
                        _ => Some(SourceBits::new(len)), // 全死块
                    })
                    .collect();
                let masks: Vec<Option<&SourceBits>> =
                    mask_storage.iter().map(|m| m.as_ref()).collect();

                let q_len = 1 + rng.range(8);
                let mut query = Vec::with_capacity(q_len);
                for _ in 0..q_len {
                    let dim = match rng.range(5) {
                        0 => rng.range(3) as u32,        // 高频头词
                        1 => 999,                        // OOV
                        _ => (3 + rng.range(77)) as u32, // 尾词
                    };
                    let qw = if rng.range(12) == 0 {
                        0.0
                    } else {
                        (1 + rng.range(4)) as f32
                    };
                    query.push((dim, qw));
                }
                let idf = source.idf(&block_refs, &query);
                for take in [1, 3, 10, 30] {
                    let expected = run_taat_topk(&block_refs, &masks, &source, &idf, &query, take);
                    let got = run_fast_topk(
                        &block_refs,
                        &masks,
                        &source,
                        &idf,
                        &query,
                        take,
                        0.0,
                        &mut scratch,
                    );
                    assert_eq!(
                        got, expected,
                        "trial={trial}, k1={k1}, b={b}, take={take}, query={query:?}"
                    );
                    // 临界初始阈值：恰好取第 take 名得分（及减 1 ULP），核对并列与边界不误剪。
                    if expected.len() == take {
                        let kth = f64::from_bits(expected[take - 1].0) as f32;
                        if kth > 0.0 && kth.is_finite() {
                            for init_t in [kth, f32::from_bits(kth.to_bits() - 1)] {
                                let got_t = run_fast_topk(
                                    &block_refs,
                                    &masks,
                                    &source,
                                    &idf,
                                    &query,
                                    take,
                                    init_t,
                                    &mut scratch,
                                );
                                assert_eq!(
                                    got_t, expected,
                                    "near-threshold trial={trial}, init_t={init_t}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn bm25_subnormal_tf_and_min_positive_bounds_never_overprune() {
        // 反例 A 与 B：次正规正 tf = dl = 3 * 2^-149，在 b=1.0 时次正规除法实得相对误差高达 +33.3%。
        // 必须由 all_normal_positive_tf=false 拒绝进入剪枝路线，避免在多块阈值竞争中被误剪。
        let sub_tf = f32::from_bits(3);
        assert!(sub_tf > 0.0 && sub_tf < f32::MIN_POSITIVE);
        let sub_block = build_bm25([(0, [(1, sub_tf)].as_slice())], 1);
        assert!(!sub_block.bm25.as_ref().unwrap().all_normal_positive_tf);

        for avgdl in [100.0_f64, 1.0_f64] {
            let source = Bm25Source::from_totals(10, avgdl * 10.0, 1.5, 1.0).unwrap();
            let query = [(1, 1.0_f32)];
            let idf = [source.idf_from_df(1)];
            let idxs = [sub_block.find(1)];
            assert_eq!(
                sub_block.bm25_block_ub(&source, &idf, &query, &idxs).0,
                None,
                "次正规 tf 块必须返回 None 上界以退回 TAAT"
            );

            // 计算参考得分与“若错把次正规放行”的虚假上界，确认阈值落在两者之间时不会误剪。
            let mut ref_out = Vec::new();
            let mut ref_scratch = Scratch::with_rows(1);
            score_bm25(
                &sub_block,
                &source,
                &idf,
                &query,
                |_| true,
                &mut ref_scratch,
                |r, s| ref_out.push((r, s)),
            );
            let actual = ref_out[0].1.exact as f32;
            let x_min = bm25_doc_x(&source, sub_tf);
            let naive_ub =
                bm25_term_ub(source.k1 + 1.0, x_min, sub_tf, idf[0].unwrap(), 1.0).unwrap();
            assert!(
                f64::from(actual) > naive_ub * 1.05,
                "反例须满足实得分显著高于未守卫的次正规上界: actual={actual}, naive_ub={naive_ub}"
            );
            // 取严格高于 naive_ub、严格低于 actual 的竞争阈值。
            let mid_threshold = ((naive_ub * 1.02 + f64::from(actual)) * 0.5) as f32;
            assert!(upper_bound_below(naive_ub, mid_threshold, 1));
            assert!(mid_threshold < actual);

            let mut fast_out = Vec::new();
            let mut fast_scratch = Scratch::default();
            score_bm25_fast(
                &sub_block,
                &source,
                &idf,
                &query,
                &idxs,
                true,
                |_| true,
                mid_threshold,
                &mut fast_scratch,
                |r, s| {
                    fast_out.push((r, s));
                    mid_threshold
                },
            );
            assert_eq!(fast_out, ref_out, "avgdl={avgdl} 次正规块绝不可被误剪");
        }

        // 反例 D：正规极小 tf = f32::MIN_POSITIVE，大 dl 使 tf_norm 恰好落入非零次正规区（约 2^-149），
        // 再乘大 qw。验证 term_ub 的 SUBNORMAL_STEP 吸收项覆盖全部次正规绝对舍入误差，绝不误剪。
        let min_norm_tf = f32::MIN_POSITIVE;
        let filler_tf = 2.0e7_f32;
        let block = build_bm25([(0, [(1, min_norm_tf), (2, filler_tf)].as_slice())], 1);
        assert!(block.bm25.as_ref().unwrap().all_normal_positive_tf);
        let source = Bm25Source::from_totals(100, 100.0, 1.5, 1.0).unwrap();
        let x0 = bm25_doc_x(&source, filler_tf);
        let tf_norm_actual = ((f64::from(min_norm_tf) * 2.5) as f32) / (min_norm_tf + x0);
        assert!(
            tf_norm_actual > 0.0 && tf_norm_actual < f32::MIN_POSITIVE,
            "反例 D 须使 tf_norm 落入非零次正规区: tf_norm={tf_norm_actual:e}"
        );
        let query = [(1, 1e30_f32)];
        let idf = [source.idf_from_df(1)];
        let idxs = [block.find(1)];
        let (ub_opt, _) = block.bm25_block_ub(&source, &idf, &query, &idxs);
        let ub = ub_opt.expect("正规极小 tf 块应产出有效上界");
        let mut ref_out = Vec::new();
        score_bm25(
            &block,
            &source,
            &idf,
            &query,
            |_| true,
            &mut Scratch::with_rows(1),
            |r, s| ref_out.push((r, s)),
        );
        let actual = ref_out[0].1.exact as f32;
        assert!(actual > 0.0);
        assert!(
            !upper_bound_below(ub, actual, 1),
            "SUBNORMAL_STEP 必须防止正规极小 tf × 大 qw 误剪: ub={ub}, actual={actual}"
        );
        let mut fast_out = Vec::new();
        score_bm25_fast(
            &block,
            &source,
            &idf,
            &query,
            &idxs,
            true,
            |_| true,
            actual,
            &mut Scratch::default(),
            |r, s| {
                fast_out.push((r, s));
                actual
            },
        );
        assert_eq!(fast_out, ref_out);
    }

    #[test]
    fn bm25_extreme_float_boundaries_tf_max_overflow_and_x_min_underflow() {
        // 1. tf_max = 3.1e38、k1 = 0.09（分子 3.379e38 有限）、b = 1.0、dl_min = 3.1e38、avgdl = 0.92：
        //    x_min ≈ 3.03e37 使 f32 的 tf_max + x_min 溢出为 +inf；在 f64 中计算 tf_norm_ub 保持正上界。
        let block_overflow = build_bm25(
            [
                (0, [(1, 3.1e38_f32)].as_slice()),
                (1, [(1, 1.0e37_f32), (2, 3.0e38_f32)].as_slice()),
            ],
            2,
        );
        let source_ov = Bm25Source::from_totals(10, 10.0 * 0.92, 0.09, 1.0).unwrap();
        let x_min = bm25_doc_x(
            &source_ov,
            block_overflow.bm25.as_ref().unwrap().min_nonempty_doc_len,
        );
        assert!(x_min.is_finite() && x_min > 3.0e37);
        assert!(
            (3.1e38_f32 + x_min).is_infinite(),
            "验证用例确实触发 f32 分母溢出"
        );
        let query = [(1, 1.0_f32)];
        let idf = [source_ov.idf_from_df(2)];
        let idxs = [block_overflow.find(1)];
        let (ub_opt, _) = block_overflow.bm25_block_ub(&source_ov, &idf, &query, &idxs);
        let ub = ub_opt.expect("f64 分母不得溢出归零");
        assert!(ub > 0.5, "ub={ub} 必须保持严格正上界");
        let expected = run_taat_topk(&[&block_overflow], &[None], &source_ov, &idf, &query, 2);
        let got = run_fast_topk(
            &[&block_overflow],
            &[None],
            &source_ov,
            &idf,
            &query,
            2,
            0.01,
            &mut Scratch::default(),
        );
        assert_eq!(got, expected);

        // k1 = 1.5 时 3.1e38 * 2.5 溢出 f32 分子，bm25_block_ub 必须返回 None 并退回 TAAT。
        let source_num_ov = Bm25Source::from_totals(10, 10.0, 1.5, 0.75).unwrap();
        assert_eq!(
            block_overflow
                .bm25_block_ub(&source_num_ov, &idf, &query, &idxs)
                .0,
            None
        );

        // 2. b_f32 * dl / avgdl_f32 在 f32 下溢为 0.0：x_min 与 bm25_doc_x 同步下溢，不误剪。
        let tiny_dl_block = build_bm25([(0, [(1, f32::MIN_POSITIVE)].as_slice())], 1);
        let source_underflow = Bm25Source::from_totals(10, 10.0 * 1e10, 1.5, 1.0).unwrap();
        assert_eq!(bm25_doc_x(&source_underflow, f32::MIN_POSITIVE), 0.0_f32);
        let idf_u = [source_underflow.idf_from_df(1)];
        let idxs_u = [tiny_dl_block.find(1)];
        let (ub_u, _) = tiny_dl_block.bm25_block_ub(&source_underflow, &idf_u, &query, &idxs_u);
        let ub_u = ub_u.unwrap();
        let expected_u = run_taat_topk(
            &[&tiny_dl_block],
            &[None],
            &source_underflow,
            &idf_u,
            &query,
            1,
        );
        let actual_u = f64::from_bits(expected_u[0].0) as f32;
        assert!(
            !upper_bound_below(ub_u, actual_u, 1),
            "x_min 同步下溢后不得低于真实得分: ub={ub_u}, actual={actual_u}"
        );
        let got_u = run_fast_topk(
            &[&tiny_dl_block],
            &[None],
            &source_underflow,
            &idf_u,
            &query,
            1,
            actual_u,
            &mut Scratch::default(),
        );
        assert_eq!(got_u, expected_u);
    }

    #[test]
    fn bm25_long_query_over_64_and_300_sparse_tail_hits() {
        for q_len in [70usize, 300usize] {
            let query: Vec<(u32, f32)> = (0..q_len)
                .map(|i| (1000 + i as u32, 1.0 + (i % 3) as f32 * 0.5))
                .collect();
            // 块 0 只命中尾部 1 个词（orig_idx = q_len - 1 >= 64 / >= 256），
            // 块 1 只命中尾部 3 个词（orig_idx = q_len - 5, q_len - 3, q_len - 1），
            // 块 2 命中首尾词，确保在各种 m 下均不越界、不截断 u8、first_hit 逐位一致。
            let b0 = build_bm25([(0, [(1000 + (q_len - 1) as u32, 2.0)].as_slice())], 1);
            let b1 = build_bm25(
                [
                    (
                        0,
                        [
                            (1000 + (q_len - 5) as u32, 1.0),
                            (1000 + (q_len - 3) as u32, 2.0),
                            (1000 + (q_len - 1) as u32, 3.0),
                        ]
                        .as_slice(),
                    ),
                    (1, [(1000 + (q_len - 2) as u32, 4.0)].as_slice()),
                ],
                2,
            );
            let b2 = build_bm25(
                [(
                    0,
                    [(1000, 1.0), (1000 + (q_len - 1) as u32, 1.0)].as_slice(),
                )],
                1,
            );
            let blocks = [&b0, &b1, &b2];
            let source = Bm25Source::new(&blocks, 1.5, 0.75).unwrap();
            let idf = source.idf(&blocks, &query);
            let expected = run_taat_topk(&blocks, &[None, None, None], &source, &idf, &query, 10);
            let got = run_fast_topk(
                &blocks,
                &[None, None, None],
                &source,
                &idf,
                &query,
                10,
                0.0,
                &mut Scratch::default(),
            );
            assert_eq!(got, expected, "q_len={q_len}");
            // 显式核验尾部命中的 first_hit 未被截断为 u8。
            assert!(
                got.iter().any(|&(_, fh, _, _)| fh == (q_len - 1) as u32),
                "q_len={q_len} 应保留 orig_idx={} 的 first_hit",
                q_len - 1
            );
            assert!(
                got.iter().any(|&(_, fh, _, _)| fh == (q_len - 5) as u32),
                "q_len={q_len} 应保留 orig_idx={} 的 first_hit",
                q_len - 5
            );
        }
    }

    #[test]
    fn bm25_single_term_zero_ub_split_eq_m_order_and_first_hit_invariants() {
        // 1. m == 1 快路径：orig_idx > 0 保留原始序号，且 -0.0 归正为 +0.0。
        let b_single = build_bm25(
            [(0, [(30, 2.0)].as_slice()), (1, [(30, 1.0)].as_slice())],
            2,
        );
        let source_s = Bm25Source::new(&[&b_single], 1.5, 0.75).unwrap();
        let q_single = [(10, 1.0_f32), (20, 1.0), (30, 1.0)];
        let idf_s = source_s.idf(&[&b_single], &q_single);
        let expected_s = run_taat_topk(&[&b_single], &[None], &source_s, &idf_s, &q_single, 2);
        let got_s = run_fast_topk(
            &[&b_single],
            &[None],
            &source_s,
            &idf_s,
            &q_single,
            2,
            0.0,
            &mut Scratch::default(),
        );
        assert_eq!(got_s, expected_s);
        assert_eq!(got_s[0].1, 2, "m==1 必须记录 orig_idx=2 而非 0");

        // m == 1 且 term == -0.0（qw = -0.0 仍满足 >= 0.0 && is_finite()）：分数位模式必须为 +0.0。
        let q_neg_zero = [(30, -0.0_f32)];
        let idf_nz = [Some(1.0_f32)];
        let mut out_nz = Vec::new();
        score_bm25_fast(
            &b_single,
            &source_s,
            &idf_nz,
            &q_neg_zero,
            &[b_single.find(30)],
            true,
            |_| true,
            0.0,
            &mut Scratch::default(),
            |r, s| {
                out_nz.push((r, s));
                0.0
            },
        );
        assert_eq!(out_nz.len(), 2);
        for (_, s) in &out_nz {
            assert_eq!(
                s.exact.to_bits(),
                0.0_f64.to_bits(),
                "m==1 必须经 0.0_f32 + term 将 -0.0 归正为 +0.0"
            );
        }

        // 2. idf == Some(0.0) / qw == 0.0 在 orig_idx = 0，与高阈值触发 MaxScore DAAT 时的平局次序。
        //    行 0 命中 orig_idx=0 (ub=0) 与 orig_idx=2 (必需词)；行 1 仅命中 orig_idx=2 (同分)。
        //    若跳过了 ub==0 游标或阶段 3 未走完至 k=0，行 0 的 first_hit 会错成 2，平局输给或错位。
        let b_zero = build_bm25(
            [
                (0, [(1, 1.0), (2, 1.0), (3, 1.0)].as_slice()), // 命中 orig 0, 1, 2
                (1, [(2, 1.0), (3, 1.0), (9, 1.0)].as_slice()), // 同 dl=3，仅命中 orig 1, 2
                (2, [(1, 1.0), (9, 1.0), (10, 1.0)].as_slice()),
                (3, [(2, 1.0), (9, 1.0), (10, 1.0)].as_slice()),
            ],
            4,
        );
        let source_z = Bm25Source::from_totals(100, 300.0, 1.5, 0.75).unwrap();
        for (q_zero, idf_z) in [
            // Case A: qw == 0.0 at orig_idx 0
            (
                [(1, 0.0_f32), (2, 0.01), (3, 5.0)],
                [Some(1.0_f32), Some(0.2), Some(2.0)],
            ),
            // Case B: idf == Some(0.0) at orig_idx 0
            (
                [(1, 1.0_f32), (2, 0.01), (3, 5.0)],
                [Some(0.0_f32), Some(0.2), Some(2.0)],
            ),
        ] {
            let expected_z = run_taat_topk(&[&b_zero], &[None], &source_z, &idf_z, &q_zero, 4);
            // 阈值设在 orig 0+1 上界之上、行 0/1 得分之下，强制触发 split=2 的 MaxScore DAAT。
            let threshold_z = 5.0_f32;
            let got_z = run_fast_topk(
                &[&b_zero],
                &[None],
                &source_z,
                &idf_z,
                &q_zero,
                2,
                threshold_z,
                &mut Scratch::default(),
            );
            assert_eq!(got_z, expected_z[..2], "q={q_zero:?}, idf={idf_z:?}");
            assert_eq!(
                got_z[0].3, 0,
                "行 0 须靠 orig_idx=0 的 first_hit 排在行 1 之前"
            );
            assert_eq!(got_z[0].1, 0, "行 0 的 first_hit 必须为 0");
            assert_eq!(got_z[1].3, 1);
            assert_eq!(got_z[1].1, 1, "行 1 的 first_hit 必须为 1");
        }

        // 3. 非必需词 orig_idx=0 与必需词 orig_idx=1 同时命中时，first_hit 必须为 0（而非必需词的 1），
        //    且累加顺序必须严格按 orig_idx 升序（而非按 ub 排序后的游标顺序）。
        let b_ord = build_bm25(
            [
                (0, [(1, 1.0), (2, 1.0), (3, 1.0)].as_slice()),
                (1, [(1, 1.0), (4, 2.0)].as_slice()),
            ],
            2,
        );
        let source_o = Bm25Source::from_totals(100, 300.0, 1.5, 0.75).unwrap();
        // orig 0 (dim 1) 与 orig 2 (dim 3) 各贡献约 0.4 ULP（相对 orig 1 的 ~16.0）：
        // 原始顺序 ((0 + t0) + t1) + t2 两次都被 t1 吸收为 t1；
        // 按 ub 排序顺序 ((0 + t2) + t0) + t1 先把 t2+t0 凑成 ~0.8 ULP，再加 t1 会进位 1 ULP。
        let q_ord = [(1, 6.0e-7_f32), (2, 10.0_f32), (3, 5.0e-7_f32)];
        let idf_o = [Some(1.0_f32), Some(1.6_f32), Some(1.0_f32)];
        // 验证两种累加顺序在 f32 下确实相差至少 1 ULP，确保变异 4 必然触发失败。
        let x0 = bm25_doc_x(&source_o, 3.0);
        let t0 = bm25_term_score(source_o.k1 + 1.0, idf_o[0].unwrap(), q_ord[0].1, 1.0, x0);
        let t1 = bm25_term_score(source_o.k1 + 1.0, idf_o[1].unwrap(), q_ord[1].1, 1.0, x0);
        let t2 = bm25_term_score(source_o.k1 + 1.0, idf_o[2].unwrap(), q_ord[2].1, 1.0, x0);
        let sum_orig = ((0.0_f32 + t0) + t1) + t2;
        let sum_sorted = ((0.0_f32 + t2) + t0) + t1;
        assert_ne!(
            sum_orig.to_bits(),
            sum_sorted.to_bits(),
            "测试语料须能区分原始顺序与排序顺序的 f32 累加"
        );
        let expected_o = run_taat_topk(&[&b_ord], &[None], &source_o, &idf_o, &q_ord, 1);
        let got_o = run_fast_topk(
            &[&b_ord],
            &[None],
            &source_o,
            &idf_o,
            &q_ord,
            1,
            5.0,
            &mut Scratch::default(),
        );
        assert_eq!(got_o, expected_o);
        assert_eq!(got_o[0].1, 0, "first_hit 必须来自非必需词 orig_idx=0");
        assert_eq!(f64::from_bits(got_o[0].0) as f32, sum_orig);

        // 4. 重复查询词（orig_idx 0 为非必需，orig_idx 2 为同维必需词）：不合并、保持各自权重与 first_hit=0。
        let q_dup = [(1, 0.01_f32), (2, 0.01), (1, 10.0)];
        let idf_d = [Some(1.0_f32), Some(1.0), Some(1.0)];
        let expected_d = run_taat_topk(&[&b_ord], &[None], &source_o, &idf_d, &q_dup, 2);
        let got_d = run_fast_topk(
            &[&b_ord],
            &[None],
            &source_o,
            &idf_d,
            &q_dup,
            2,
            2.0,
            &mut Scratch::default(),
        );
        assert_eq!(got_d, expected_d);
        assert_eq!(got_d[0].1, 0);

        // 5. split == m 临界态：外层按 query.len()=60 放行，块内按 m=2 算出 split==m，须干净提前返回。
        let mut q_split = vec![(9999, 1.0_f32); 60];
        q_split[0] = (1, 1.0);
        q_split[1] = (2, 1.0);
        let mut idf_sp = vec![None; 60];
        idf_sp[0] = Some(1.0);
        idf_sp[1] = Some(1.0);
        let idxs_sp: Vec<u32> = q_split.iter().map(|&(d, _)| b_ord.find(d)).collect();
        let (ub_sp, _) = b_ord.bm25_block_ub(&source_o, &idf_sp, &q_split, &idxs_sp);
        let ub_sp = ub_sp.unwrap();
        // 挑一个落在 (ub*(1+1e-5+4e-7), ub*(1+1e-5+1.2e-5)) 之间的阈值。
        let boundary_t = (ub_sp * (1.0 + 1e-5 + 6e-6)) as f32;
        assert!(!upper_bound_below(ub_sp, boundary_t, 60));
        assert!(upper_bound_below(ub_sp, boundary_t, 2));
        let mut split_out = Vec::new();
        score_bm25_fast(
            &b_ord,
            &source_o,
            &idf_sp,
            &q_split,
            &idxs_sp,
            true,
            |_| true,
            boundary_t,
            &mut Scratch::default(),
            |r, s| {
                split_out.push((r, s));
                boundary_t
            },
        );
        assert!(split_out.is_empty(), "split == m 临界态应直接返回空");

        // 6. upper_bound_below 守卫：threshold == 0.0 / -0.0 / 负 / NaN / +inf 均不可剪枝；
        //    以及上界刚好略低于实得分的舍入余量保护（检出“去掉舍入余量”变异）。
        assert!(!upper_bound_below(0.0, 0.0, 1));
        assert!(!upper_bound_below(0.0, -0.0, 1));
        assert!(!upper_bound_below(-1.0, 0.0, 1));
        assert!(!upper_bound_below(1.0, f32::NAN, 1));
        assert!(!upper_bound_below(1.0, f32::INFINITY, 1));
        assert!(!upper_bound_below(1.0, 10.0, MAX_PRUNE_TERMS + 1));
        // 找一组在 f32 向上舍入使真实得分略大于 f64 ub_sum 的单/多词样例（确认 slack 防止误剪）。
        let mut found_rounded_up = false;
        for tf_i in 1..=200 {
            let tf = tf_i as f32;
            let b_r = build_bm25([(0, [(1, tf)].as_slice())], 1);
            let src_r = Bm25Source::from_totals(17, 53.0, 1.5, 0.75).unwrap();
            let idf_r = [src_r.idf_from_df(3)];
            let q_r = [(1, 1.3_f32)];
            let x = bm25_doc_x(&src_r, tf);
            let actual = bm25_term_score(src_r.k1 + 1.0, idf_r[0].unwrap(), q_r[0].1, tf, x);
            let (ub_r, _) = b_r.bm25_block_ub(&src_r, &idf_r, &q_r, &[b_r.find(1)]);
            let ub_r = ub_r.unwrap();
            if f64::from(actual) > ub_r {
                found_rounded_up = true;
                assert!(
                    !upper_bound_below(ub_r, actual, 1),
                    "舍入余量必须保护实际得分向上舍入超过 f64 上界的情形"
                );
                let mut out_r = Vec::new();
                score_bm25_fast(
                    &b_r,
                    &src_r,
                    &idf_r,
                    &q_r,
                    &[b_r.find(1)],
                    true,
                    |_| true,
                    actual,
                    &mut Scratch::default(),
                    |r, s| {
                        out_r.push((r, s));
                        actual
                    },
                );
                assert_eq!(out_r.len(), 1);
                assert_eq!(out_r[0].1.exact as f32, actual);
                break;
            }
        }
        assert!(
            found_rounded_up,
            "应构造出 f32 向上舍入超 f64 理论值的测试点"
        );
    }

    #[test]
    fn bm25_bad_inputs_fallback_and_scratch_multi_row_len_reuse() {
        // 覆盖负 tf、0 权重、NaN、Inf、k1=1e308、k1=0.0、空块、OOV、以及跨多种物理行长复用 Scratch。
        let bad_neg = build_bm25([(0, [(1, -2.0), (2, 5.0)].as_slice())], 1);
        let bad_zero = build_bm25([(0, [(1, 0.0), (2, 1.0)].as_slice())], 1);
        let bad_nan = build_bm25([(0, [(1, f32::NAN), (2, 1.0)].as_slice())], 1);
        let bad_inf = build_bm25([(0, [(1, f32::INFINITY), (2, 1.0)].as_slice())], 1);
        let empty_blk = build_bm25([(0, [].as_slice()), (1, [].as_slice())], 2);

        let good_small = build_bm25([(2, [(1, 2.0), (2, 1.0)].as_slice())], 5);
        let good_large = build_bm25(
            [
                (0, [(1, 1.0), (2, 3.0)].as_slice()),
                (9999, [(1, 4.0), (2, 2.0)].as_slice()),
            ],
            10_000,
        );
        let good_mid = build_bm25([(150, [(1, 3.0)].as_slice())], 200);

        let all_blocks = [
            &bad_neg,
            &bad_zero,
            &bad_nan,
            &bad_inf,
            &empty_blk,
            &good_small,
            &good_large,
            &good_mid,
        ];
        let mut scratch = Scratch::default();
        for (k1, b) in [(1.5, 0.75), (1e308, 0.75), (0.0, 0.75)] {
            let source = Bm25Source::from_totals(100, 300.0, k1, b).unwrap();
            for query in [
                vec![(1, 1.0_f32), (2, 2.0)],
                vec![(1, 1.0_f32)],
                vec![(999, 1.0_f32)],
                vec![],
            ] {
                let idf = source.idf(&all_blocks, &query);
                for &blk in &all_blocks {
                    let idxs: Vec<u32> = query.iter().map(|&(d, _)| blk.find(d)).collect();
                    let mut ref_out = Vec::new();
                    let rows = blk.bm25.as_ref().unwrap().doc_len.len();
                    score_bm25(
                        blk,
                        &source,
                        &idf,
                        &query,
                        |_| true,
                        &mut Scratch::with_rows(rows),
                        |r, s| ref_out.push((r, s)),
                    );
                    ref_out.sort_by_key(|&(r, _)| r);

                    let mut fast_out = Vec::new();
                    for init_t in [0.0_f32, 100.0_f32] {
                        // 正阈值下坏块（负 tf / 0 / NaN / Inf / k1=1e308 / k1=0）亦不可早停，结果须同 TAAT。
                        if init_t > 0.0
                            && blk.bm25_block_ub(&source, &idf, &query, &idxs).0.is_some()
                        {
                            continue;
                        }
                        fast_out.clear();
                        score_bm25_fast(
                            blk,
                            &source,
                            &idf,
                            &query,
                            &idxs,
                            true,
                            |_| true,
                            init_t,
                            &mut scratch,
                            |r, s| {
                                fast_out.push((r, s));
                                init_t
                            },
                        );
                        fast_out.sort_by_key(|&(r, _)| r);
                        assert_eq!(fast_out.len(), ref_out.len(), "init_t={init_t}");
                        for ((rr, rs), (fr, fs)) in ref_out.iter().zip(&fast_out) {
                            assert_eq!(rr, fr);
                            assert_eq!(rs.first_hit, fs.first_hit);
                            if rs.exact.is_nan() {
                                assert!(fs.exact.is_nan());
                            } else {
                                assert_eq!(rs.exact.to_bits(), fs.exact.to_bits());
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn score_ip_all_live_and_negative_zero_matches_reference() {
        let data = sparse::SparseData::from_rows([
            pack(&[(1, 1.5), (5, 2.0)]),
            pack(&[(5, 3.0)]),
            Vec::new(),
            pack(&[(1, 0.5), (9, 4.0)]),
        ]);
        let postings = build_segment(&data, |_| true).unwrap();
        let query = [(5, 2.0_f32), (1, 0.5), (9, -0.0)];
        let masks = [
            (true, SourceBits::from_live(&[true, true, true, true])),
            (false, SourceBits::from_live(&[true, false, true, true])),
        ];
        for (all_live, mask) in masks {
            let mut ref_out = Vec::new();
            score(
                &postings,
                &query,
                |r| mask.get(r as usize),
                &mut Scratch::with_rows(4),
                |r, s| ref_out.push((r, s)),
            );
            ref_out.sort_by_key(|&(r, _)| r);

            let mut ip_out = Vec::new();
            score_ip(
                &postings,
                &query,
                4,
                all_live,
                |r| mask.get(r as usize),
                &mut Scratch::default(),
                |r, s| ip_out.push((r, s)),
            );
            ip_out.sort_by_key(|&(r, _)| r);
            assert_eq!(ip_out.len(), ref_out.len());
            for ((rr, rs), (ir, is)) in ref_out.iter().zip(&ip_out) {
                assert_eq!(rr, ir);
                assert_eq!(rs.first_hit, is.first_hit);
                assert_eq!(rs.exact.to_bits(), is.exact.to_bits());
            }
        }

        // 单项 -0.0 乘积须经 `0.0 + prod` 归正为 +0.0。
        let q_nz = [(9, -0.0_f32)];
        let mut nz_out = Vec::new();
        score_ip(
            &postings,
            &q_nz,
            4,
            true,
            |_| true,
            &mut Scratch::default(),
            |r, s| nz_out.push((r, s)),
        );
        assert_eq!(nz_out.len(), 1);
        assert_eq!(nz_out[0].1.exact.to_bits(), 0.0_f64.to_bits());
    }
}
