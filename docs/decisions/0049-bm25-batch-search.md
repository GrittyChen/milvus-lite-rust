# 0049：BM25 批量与单条检索的精确上界剪枝与调度优化

状态：**已实施并验收通过**（2026-12-14），见[性能对照与验收](../testing/0049-bm25-batch-search-performance.md)。参照版本 `1320d26`。

## 问题

[0047](0047-chunk-granularity.md) 与 [0048](0048-memtable-sparse-cache.md) 落地后，稀疏与 BM25 在已提交数据与未 flush 数据上的 `nq1` 均已快于或持平 2.5.1，但 BM25 批量检索 `nq32`（及 `nq64`）仍是检索延迟上落后于 2.5.1 的主要短板：

- 50 万行已提交恢复布局（[过滤表达式性能「块粒度统一（0047）」](../testing/filter-performance.md#块粒度统一0047)）：BM25 `nq1` 为 1.62–1.78 对 2.78–3.19 ms，但 `nq32` 为 **23.4–27.1 对 13.4–16.0 ms**；
- 30 万行未 flush（[0048 性能对照](../testing/0048-memtable-sparse-cache-performance.md#1-主矩阵10-万与-30-万行未-flush-对-flush-后关口-12)）：BM25 `nq1` 为 2.19 对 2.12 ms，但 `nq32` 为 **17.52 对 11.88 ms**。

### 定位与测量

在 x86_64 服务器容器（绑定 16 核，计算池 16 线程，Python 3.12、pymilvus 3.0.2）上，使用 `d703587` 的正式构建与仓库外诊断构建（阶段计时与 `perf` 采样，原始输出由负责人本地留存），对 50 万行已提交恢复布局（2 个 segment、62 个 8192 行块）与 30 万行未 flush（30 个 1 万行块）定位：

1. **阶段时间拆解**（50 万行已提交 BM25 `nq32`，端到端 p50 约 23.8 ms，客户端与 gRPC 编码仅占 ~1.1 ms，服务端引擎 `engine_us` 约 22.8 ms）：
   - 查询分词：`0.036 ms`（可忽略）；
   - `Bm25Source` 与 IDF 准备：**`1.34–1.87 ms`**（串行）：32 条查询共 108 个词项（实际仅 70 个唯一词），逐查询逐块做 `108 × 62 = 6696` 次串行二分查找，未去重、未并行，且打分时每个块再次二分查找；
   - 打分阶段（`compute.for_each`）：**`19.0–20.6 ms`**（占引擎 85%），16 核累计 CPU 约 `285–310 ms`，拆成 `62 × 16 = 992` 个 `ScoreLeaf`（每叶仅算 2 条查询，却各分配一份 96 KiB 的 `Scratch`）；
   - 串行合并（`TopK::absorb`）：**`0.90–1.20 ms`**（串行合并 992 个叶子的局部候选）。
2. **`perf` 采样与指令级热点**（50 万行 BM25 `nq32`，28.5 万次 `cycles:u` 采样，98.9% 落在计算池）：
   - `sparse_index::score_bm25` 自身占 **87.8%**，`TopK::shrink` 的分区排序占 **2.4%**，`Postings::list` 二分查找占 **1.4%**，内存分配与拷贝占 **2.0%**；
   - `score_bm25` 内层热循环存在三类叠加开销：
     - 两条连续单精度除法（`b * dl / avgdl` 与 `tf_num / (tf + x)`）串在同一数据依赖链上，单条 `mulss` 等除法结果停顿占 16.4%；
     - 按 `Scratch` 的 8 字节 `f64` 读写并往返 `cvtsd2ss` / `cvtss2sd`（BM25 在 NumPy 2 语义下本身是 `f32` 累加），加上随机命中的 `first_hit == UNTOUCHED` 分支与 `touched.push`，合计占约 30%；
     - 即使整个块全存活（无删除、无过滤），仍逐条查 `SourceBits` 位图（占 2.8%），且 1200 万次 `emit` 全部经过含 NaN 分支的 `flat::rank`。
3. **倒排扫描量分析**（50 万行文本集，32 条 2–5 词查询，幂律词表 20000 词）：
   - 全量 TAAT 需扫描 **14,671,168 条**倒排项（均值 45.8 万/查询，最重达 114.1 万），高频词 `w0` 覆盖 95.4% 文档，但 IDF 仅 `0.047`，最大贡献约 `0.10`，远低于真实 top-10 阈值（约 `5.0–11.3`）；
   - 仅利用每词精确上界（或块级 `max_tf` 与 `min_doc_len` 上界）划分必需词与非必需词，**97.4%–97.8%** 的倒排项（1428 万条以上）在数学上绝不可能进入 top-10；
   - 同批查询负载极度不均：剪枝后多数查询仅剩百余至数千条必需项，而少数全高频词查询（如 `w2 w1` 或 `w13 w7 w1`）仍剩数万至数十万项。单查询单线程原型实测证实：总 CPU 周期已降 **8.1 倍**，但单条重查询独占单核拖尾 15–19 ms，使 `nq16` 与 `nq64` 反而变慢；改为块组切分加共享阈值后，50 万行 BM25 `nq32` 降至约 **5.0 ms**（较改前快约 4.5 倍，较 2.5.1 的 15.3 ms 快约 3 倍），且 25 组用例摘要与改前逐位一致。

普通稀疏 IP（30000 维、每行 32 维）对照同样在同机原型上核实：稀疏查询通常有 32 个维度、大量中频词共同贡献得分，DAAT 跳读 20 余条非必需列表反而慢于顺序 TAAT；原 `(unit, query_slice)` 叶子布局让每个块在多条查询间保持 L2/L3 局部性，因此普通稀疏 IP 不切到 MaxScore，仅受益于全存活快路径与 `TopK::push` 非 NaN 快速过滤，避免退化与额外内存。

## 决策

**对 BM25 检索引入基于块级上界的精确剪枝（块跳过 + MaxScore DAAT）与自适应分片调度，同时保留 3.x（NumPy 2）逐位等价的全部语义与回退边界；普通稀疏 IP 保持 TAAT 与原叶子局部性，仅接入全存活快路径与 `TopK::push` 非 NaN 快检。**

整体由四个协同部分组成：

### 1. BM25 块级上界元数据（仅存 `Bm25Block`，不影响普通稀疏 IP）

在 [sparse_index.rs](../../crates/core/src/sparse_index.rs) 的 `Bm25Block` 中增加四项随倒排构建一次算出的只读元数据：

- `max_tf: Vec<f32>`：与 `Postings::dims` 等长，记录每个唯一维度在本块倒排列表中的最大 `tf`（每唯一维 4 字节，50 万行 BM25 约多占 2.5–3 MiB）；
- `all_normal_positive_tf: bool`：本块全部倒排权重是否均为**正规正有限 `f32`**（`tf >= f32::MIN_POSITIVE && tf.is_finite()`）。禁止次正规正 `tf` 进入剪枝路线，避免次正规分子舍入除以同量级次正规分母产生 O(1) 相对误差；正常分词产生的词频均为 `>= 1.0` 整数，始终满足；
- `min_nonempty_doc_len: f32`：本块至少含一个倒排项的行的最小 `doc_len`（无非空行时为 `0.0`；空行与空值行不会出现在任何倒排列表中，不拉低上界）；
- `doc_len_non_negative_finite: bool`：全部非空行的 `doc_len` 是否有限且 `>= 0.0`。

普通稀疏 IP（`Postings.bm25 == None`）不增加任何字段与构建扫描。

### 2. BM25 唯一维度预解析与去重并行 IDF

在 [collection.rs](../../crates/core/src/collection.rs) 的 BM25 路径中：

1. 将本次请求全部查询的词项去重为 `unique_dims: Vec<u32>`，每条查询记录唯一维度下标；
2. 对所有待打分单元（已提交存活块、MemTable 缓存块或原路线回退块）一次性查找 `unique_dims` 的倒排槽位 `unit_lists`；当 `units.len() * unique_dims.len() >= 256` 时在 `compute.for_each` 上按单元并行查找；
3. 各 BM25 数据源的 IDF 直接复用 `unit_lists` 汇总各词 `df`（零重复二分查找）：
   - 已提交 segment：存活块直接读 `list_len_by_index`，仅当过滤或删除导致该 segment 存在全死块时，对全死块按唯一词增量补查 `df`（`unique_dims.len() * dead_blocks.len() >= 256` 时并行），严格保持 3.x「segment 统计包含全部物理行」的语义；
   - MemTable 缓存块：复用 `unit_lists` 经 `term_df_by_index` 按唯一词并行计算掩码内 `df`；
   - MemTable 原路线：单块直接读 `list_len_by_index`。
4. 打分阶段直接按预解析下标访问倒排切片，消除打分中的 `Postings::list` 二分查找。

### 3. 精确块级剪枝、MaxScore DAAT 与快速 `f32` TAAT 回退

#### 上界公式与逐位等价证明

定义保守上界比较 `upper_bound_below(ub_sum, threshold, term_count)`：仅当 `threshold > 0.0 && threshold.is_finite() && ub_sum.is_finite() && term_count <= 4096` 且

$$
\text{ub\_sum} \cdot (1 + 10^{-5} + 2 \times 10^{-7} \cdot \text{term\_count}) + 10^{-29} < \text{f64::from}(\text{threshold})
$$

时返回 `true`（允许剪枝）。

安全性论证（满足全部前置条件时）：

1. **数据源前置条件（`Bm25Source::prune_safe`）**：`k1 > 0` 有限、`k1 + 1 < f32::MAX * 0.25`、`k1_f32 > 0` 有限、`0 <= b_f32 <= 1`、`one_minus_b_f32 >= 0` 有限、`avgdl_f32 > 0` 有限。
2. **块与查询前置条件及精确计算类型**：
   - `block.all_normal_positive_tf`（每条倒排满足 `f32::MIN_POSITIVE <= tf <= tf_max` 且有限）、`block.doc_len_non_negative_finite`（非空行 `dl >= 0` 有限）；
   - **`x_min` 必须与打分共用同一 `f32` 函数 `bm25_doc_x(source, block.min_nonempty_doc_len)` 计算**（确保 `f32` 下 `(b_f32 * dl) / avgdl_f32` 若下溢为 `0.0` 时 `x_min` 同步下溢，避免 `f64` 算出偏大的 `x_min`），且满足 `x_min.is_finite() && x_min >= 0.0`；
   - 查询中每个 `idf = Some(idf_v)` 的有效词项满足 `qw >= 0`、`idf_v >= 0` 有限，且 `(f64::from(tf_max) * (k1 + 1.0)) as f32` 有限、`f64::from(idf_v) * (k1 + 1.0) < f32::MAX * 0.25`；
   - **`tf_norm_ub` 与 `term_ub` 必须在 `f64` 中计算**（避免 `tf_max + x_min` 在 `f32` 下溢出为 `+inf` 导致 `tf_norm_ub` 误归零）：
     - `tf_norm_ub = (f64::from(tf_max) * (k1 + 1.0)) / (f64::from(tf_max) + f64::from(x_min))`；
     - `idf_v == 0.0 || qw == 0.0` 时 `term_ub = 0.0`；否则令 `s = f64::from(f32::from_bits(1))`（`2^-149`，最小正次正规 `f32`），取 `term_ub = (tf_norm_ub + s) * f64::from(idf_v) * f64::from(qw) + s * (f64::from(qw) + 1.0)`，以吸收 `tf_norm`、`idf * tf_norm`、`* qw` 三次 `f32` 乘除可能落入次正规区的绝对舍入上界（后续非负 `f32` 加法在次正规区精确无舍入），并要求 `term_ub.is_finite() && term_ub < f32::MAX * 0.25`。
3. **无除零、无次正规除法放大、无 NaN/Inf**：
   - 因 `tf >= f32::MIN_POSITIVE` 且 `k1 > 0`，分子 `f64::from(tf) * (k1 + 1.0) > f32::MIN_POSITIVE` 与分母 `tf + x >= f32::MIN_POSITIVE` 均处于正规区，不存在次正规分子除以同量级分母的 O(1) 相对误差放大，也不存在除零；
   - `0 <= b_f32 <= 1` 且 `dl` 有限时 `b_f32 * dl` 不会溢出；若极大 `dl` 使 `(b_f32 * dl) / avgdl_f32`、`k1_f32 * (one_minus_b_f32 + x)` 或 `tf + x` 溢出为 `+inf`，则 `tf + x = +inf`、分子有限，实得 `tf_norm = 0.0 <= tf_norm_ub`，绝不产生 `NaN`；
   - 由 `bm25_doc_x` 全部采用单调的 IEEE-754 `f32` 运算，对任意非空行必有 `x_f32(dl) >= x_min >= 0`（精确成立，无 ULP 反转）；又 `tf_norm <= k1 + 1`，连同上条有限性约束，整个 `tf_norm` 与 `idf * tf_norm * qw` 永不溢出且永不为 `NaN`。
4. **单调上界与舍入余量**：在 `x >= x_min >= 0` 与 `f32::MIN_POSITIVE <= tf <= tf_max` 上，`tf * (k1 + 1) / (tf + x)` 随 `tf` 单调不减、随 `x` 单调不增，正规区舍入使单次 `term` 相对误差 `< 6 u`（`u = 2^-24 ≈ 5.96e-8`），次正规区绝对舍入已被 `term_ub` 中的 `s` 项显式吸收；`m <= 4096` 项连续 `f32` 累加的相对误差满足 `(1 + u)^m - 1 < 2e-7 * m`（非负 `f32` 加法在次正规区无舍入）。因此 `1e-5 + 2e-7 * m` 相对余量与 `1e-29` 绝对余量严格覆盖全部可能舍入方向。
5. **不破坏并列与 `0.0` 得分**：只有当 `TopK` 已持有 `take` 个存活行且第 `take` 名的正分数 `threshold > 0.0` 有限时才剪枝；被剪掉的行真实分数必严格小于 `threshold`（因此 `-score > -threshold = bound.0` 严格成立），即使考虑 `RankedRow` 全序（数据源名次、精确分、`first_hit`、行位次）也绝不可能进入前 `take` 名；`threshold == 0.0` 时永不剪枝，保留 `idf == 0.0` 或下溢为 `0.0` 的命中。
6. **异常边界回退**：任一前置条件不满足（手工改写的负 `tf` / `0` 权重 / 次正规 `tf` / `NaN` / `Inf`、`k1 = 1e308`、或 `query.len() > MAX_DAAT_TERMS`）时，该块跳过游标路线直接走精确 `f32` TAAT，语义不变。

#### 块内执行路径（`score_bm25_fast`）

- **块跳过（外层与块内）**：外层按 `bm25_block_ub` 降序遍历时，调用 `upper_bound_below(ub, cur_t, query.len())` **必须统一传固定 `query.len()`**（不传各块不同的活跃词数 `m`，保持截断单调性）；块内 `prefix_ub` 传 `m <= query.len()` 可能在临界态下出现外层未跳过而块内初始即 `split == m`，进入主循环前须先检查 `if split == m { return; }`。
- **游标构建与准入边界**：仅当 **`query.len() <= MAX_DAAT_TERMS`（64）** 且全部块/源/查询安全前置条件均满足时才进入游标快路径（从而保证 `orig_idx < query.len() <= 64`，`orig_idx: u8`、`hit_mask: u64` 与 `[f32; 64]` 永不越界、永不截断）。只跳过 `idf == None`（含 MemTable 掩码全失效导致 `df == 0` 的词）或 `rows.is_empty()`；**不得跳过 `idf == Some(0.0)` 或 `qw == 0.0`（`ub == 0.0`）的游标**，重复查询词亦按原始查询项逐条保留 `orig_idx`、不合并，以严格保持 `first_hit` 与累加次序。
- **单词快路径（`query.len() <= 64 && m == 1` 且安全前置条件通过）**：
  - 不分配 `Scratch`，直接顺序扫单一倒排列表；
  - 必须计算 `let score = 0.0_f32 + term;` 保证 `-0.0 → +0.0`（与 `descending_key` 及 3.x 一致）；
  - `first_hit` 必须取该游标的原始查询序号 `u32::from(c.orig_idx)`（多词查询中非第 0 词）；
  - 阈值抬高到满足 `upper_bound_below(c.ub, threshold, 1)` 时立即提前返回；不满足安全前置条件的坏块不进入本分支，改走 TAAT。
- **精确 MaxScore DAAT（`query.len() <= 64 && 2 <= m <= 64`、`threshold > 0`、安全前置条件通过且 `0 < split < m`）**：
  - 全部游标放在固定栈数组（`[Bm25Cursor; 64]`，零堆分配），按 `ub` 升序、同 `ub` 按列表长度降序排序，在 `f64` 中预计算 `prefix_ub[0..=m]`，求出最大前缀 `split` 使 `upper_bound_below(prefix_ub[split], threshold, m)` 为真；`if split == m { return; }`；`0..split` 为非必需词，`split..m` 为必需词；
  - 仅在必需词中取最小行号 `doc`；若 `!all_live && !live(doc)` 则直接推进跳过；
  - 两阶段早停（全部中间上界在 `f64` 中运算）：
    1. 先用命中必需词的 `ub` 之和加 `prefix_ub[split]` 粗判，未通过直接跳过（免除浮点除法）；
    2. 通过后再仅算一次整行的归一化分母 `x = bm25_doc_x(source, doc_len[doc])`，计算各命中必需词的 `term`，以 `partial_score: f64` 累加 `f64::from(term)` 并写入 `hit_mask` / `hit_terms[orig_idx]`；若 `upper_bound_below(partial_score + prefix_ub[split], threshold, m)` 为真则跳过；
    3. 按 `k = (0..split).rev()` 从大 `ub` 到小 `ub` 指数跳读（galloping `advance_to`）非必需词：命中则算 `term`、`partial_score += f64::from(term)` 并记入 `hit_mask` / `hit_terms[orig_idx]`；随后直接以 **`partial_score + prefix_ub[k]`**（剩余未查词恰为 `0..k`，零浮点减法误差）判定早停，未淘汰的文档**必须**走完至 `k = 0`（含 `ub == 0.0` 的词），保证不漏 `first_hit`；
  - **原始查询词序累加**：通过全部检查后，以 `hit_mask.trailing_zeros()` 得到精确的 `first_hit`，按 `orig_idx` 升序从 `0.0_f32` 累加 `hit_terms[idx]`，与 TAAT 逐位一致；
  - 每次 `emit` 接受新候选并更新阈值后，尝试前移 `split`，若 `split == m` 则立即结束本块。
- **快速 `f32` TAAT 回退**：首块无阈值、无非必需词（`split == 0`）、长查询（`query.len() > 64`）或非安全边界数据均走 TAAT。相比原实现：
  - `Scratch` 为 BM25 使用 `Vec<f32>`（8192 行占 32 KiB，省去每行 `f64 ↔ f32` 转换并减半带宽），首项写 `0.0_f32 + term` 保持 `-0.0 → +0.0`；多块复用时按每块物理行数惰性扩容（`bm25_scores.resize(rows, 0.0)`、`first_hit.resize(rows, UNTOUCHED)`），兼容尾块 `< 8192`、大批量 MemTable 块 `> 8192` 与 `MemoryFallback`；
  - 对全存活块免位图查找分支；
  - 直接按预解析下标访问倒排，不做二分查找。

### 4. 自适应分片调度、组 0 热阈值与共享单调原子阈值

1. **全存活快路径判定**：已提交块用 `chunk.live.all_live()`；MemTable 缓存块用 `chunk.live.all_live() || built.included() == Some(&chunk.live)`（建缓存前已有删除、建后未再删时，倒排中收录的行全部存活，同样可免逐行查位图）。BM25 与普通稀疏 IP 共用此判定。
2. **单遍块上界规划**：对每条查询一次性算出各块的 `bm25_block_ub` 与倒排项数估计 `est`；当全部块上界已知且块数 `> 1` 时按上界降序排列，后续叶子直接沿用排好序的 `(unit_idx, ub)`，遇到 `upper_bound_below(ub, cur_t, query.len())` 时直接 `break` 截断尾段剩余全部块。
3. **防长尾工作量切分（无 panic / 除零守卫）**：
   - `threads == 1` 或该查询可用块数 `<= 1` 时直接 `g_cnt = 1`；`max_groups_per_q` 为 `nq == 1` 时取 `(threads * 2).min(ord.len())`，否则取 `threads.min(ord.len())`；
   - 按 `total_est` 与目标叶子数 `target_leaves = (threads * 8).max(nq)` 分配每条查询的组数：`total_est > 0` 时 `prop = (est * target_leaves).div_ceil(total_est)`，否则 `prop = 1`；
   - 仅当 `nq <= threads * 4`、`max_groups_per_q >= 2`、`est >= 16384` 且 `ord.len() >= 8` 时，设置保底 `min_g = (threads / 2).clamp(2, max_groups_per_q)`（防止中等批量内少数全高频词查询独占单核拖尾；超大批量 `nq > threads * 4` 时不做保底切分，避免叶子数与 `absorb` 膨胀），`nq == 1` 时取 `min_g = max_groups_per_q`；最终 `g_cnt = prop.max(min_g).clamp(1, max_groups_per_q)`；
   - 每条查询拥有一个共享的 `AtomicU32`（`shared_thresholds[q]`，存放有限正阈值 `f32::to_bits()`，初始 `0`）。对非负有限 `f32`，位模式序与数值序严格一致，`fetch_max(Relaxed)` 保证共享阈值单调不降。由于 `units` 中各块的存活行两两不相交，任一叶子已凑齐 `take` 条存活行并达到有限正下界 `t` 时，全局必然存在至少 `take` 条互不相同的存活行分数 `>= t`（且 `flat::rank` 固定将 `NaN` 排在最后），因此跨线程传播 `t` 在任何并发交错下（甚至混有坏块时）均 100% 保持精确结果与确定性。
4. **组 0 热阈值种子**：
   - 仅当 `g_cnt >= 2` 且 `ord.len() > g_cnt` 时，组 0 单独放 1 个最高上界块，其余块交错分入组 `1..g_cnt`；
   - `nq <= 2`、`n_units >= 4` 且 `threads > 1` 时，对 `groups.len() >= 2 && groups[0].len() == 1` 的查询先于调用线程跑完组 0（单块仅数十微秒）并标记 `seed_done[q] = true`（确保组 0 绝不重复提交进 `compute.for_each`），使后续并行全核一开始即拿到接近全局真实值的阈值；
   - 其余情形下，叶子按「组号外层、查询号内层」入队（先排全部查询的组 0，再排组 `1..max_g`），多线程并行迅速抬高全部查询的共享阈值，其余 97% 以上的块进入时立即全速剪枝，同时将 `absorb` 合并量较原 992 叶子压低数倍。
5. **`TopK` 配合改动**：
   - `TopK::push` 增加非 NaN 严格更差的快路径比较（`score > b_dist` 或 `score < b_dist`，对 `NaN` 为 `false` 并落入 `flat::rank`，语义不变），返回是否接受；保持既有 `take.saturating_mul(2).max(64)` 缩容频率不变（不影响稠密检索候选预算合同）；
   - 新增 `TopK::current_prune_threshold` 与 `TopK::tighten_prune_threshold`：显式守卫 `self.take == 0`（返回 `0.0`），在 `candidates.len() == take` 且 `bound.is_none()` 时尽早确定 `bound`，并在小 `take` 下按 `self.take.saturating_add((self.take / 4).max(1))` 安全收紧阈值（避免 `group_window` / `search_boost` 传入极大 `take` 如 `usize::MAX` 时整数溢出）。
6. **普通稀疏 IP 路径**：保持原 `(unit, query_slice)` 叶子切分以保留块级 L2/L3 局部性，不构建 `max_tf`、不走预解析第二道屏障，仅接入上述全存活快路径（免位图分支）与 `TopK::push` 非 NaN 快检；`score_ip` 首项写 `0.0 + qw * f64::from(weight)` 保持 `-0.0 → +0.0` 语义不变。

## 不选的做法

- **对普通稀疏 IP 同样启用 MaxScore 或改按查询分组**：实测 50 万行 32 维幂律稀疏向量上，32 维中必需列表占近半，DAAT 跳读 20 余条非必需列表慢于连续扫描的 TAAT；改按查询遍历多个块也会破坏单块在多查询间的缓存局部性，导致 `sp nq1`–`nq16` 变慢 6%–37%。稀疏 IP 当前已快于 2.5.1 达 2.4–16 倍，无须引入该代价。
- **近似 WAND / `drop_ratio_search` 提前丢词**：违背本项目「BM25 分数与次序与官方 3.x 逐位一致」的契约（[0031](0031-bm25.md)）。精确 MaxScore 在不丢任何 1 ULP 的前提下已经切掉 97% 以上无效扫描并反超 2.5.1 达 3 倍。
- **按单查询单线程直跑（`nq >= threads` 时每查询 1 叶）**：原型 1 实测虽将总 CPU 降 8.1 倍，但批内只要混入 1 条全高频词查询，该查询就会在单核跑 15–19 ms 而其余 15 核空闲，导致 `nq16` 与 `nq64` 退化。
- **按块为每个唯一词另存 `min_doc_len`**：与按块共享一个 `min_nonempty_doc_len` 相比，在 50 万行语料上剪枝率差不足 0.4 个百分点，却要使每个 BM25 块的额外内存翻倍（再多约 2.5–3 MiB），性价比不高。
- **在 `Bm25Block` 上缓存每行归一化分母 `x[row]`**：`avgdl` 属于 segment（或带过滤的 MemTable），建块时未知且带过滤时随查询变化；MaxScore 命中后每块仅评估数十至数百行，按需计算每行 `x` 一次的开销极低。

## 影响

- **对外行为**：结果、排序、分数、错误码、错误文案与报错先后全部不变，不新增与 3.x 的差异。
- **持久化**：不涉及任何磁盘文件格式变化。
- **内存**：BM25 倒排每唯一维度增加 4 字节 `max_tf`（50 万行约 +2.5–3 MiB），普通稀疏 IP 零增加；由于 MaxScore 多数块不再触及 96 KiB `Scratch` 且大幅减少叶子数，50 万行检索后的进程常驻内存（Linux glibc）在原型实测中反而降低约 150 MiB。
- **首次检索（建倒排）**：BM25 建倒排多一次对 `weights` 的线性扫描以填充 `max_tf`，原型实测 50 万行 BM25 首次检索（含首条查询）反而略快（受首条查询加速抵消）；普通稀疏 IP 零变化。

## 测试

1. **逐位随机对拍**（[sparse_index.rs](../../crates/core/src/sparse_index.rs) 与 [collection](../../crates/core/src/collection/) 单测）：
   - 以全量 TAAT（禁用剪枝与共享阈值）为参考，随机生成文档、多块、多 segment、活跃代与冻结代并存的 MemTable、删除与覆盖、指定分区、过滤（含部分块全死与部分行过滤）、不同 `k1`/`b`（含 `b = 0.0`、`b = 1.0`）、`take = 0/1/5/10/100`、`nq = 1/2/4/16/32`，断言每条查询返回的前 `take` 个 `(f32 距离位模式, RankedRow)` 逐位一致；
   - 覆盖全部数值与边界语料：
     - 次正规 `tf` 多块阈值竞争（如 `tf = dl = f32::from_bits(3)`、`b = 1.0`、`avgdl = 100.0` 与 `avgdl = 1.0`，`threshold` 落在 `(ub_sum, score_actual)` 内），确认退回 TAAT、不误剪；
     - 正规极小 `tf = f32::MIN_POSITIVE` 与大 `dl` 产生次正规 `tf_norm` 并配大 `qw` 的上界不误剪；
     - `tf_max = 3e38, x_min = 1e38`（检验 `tf_norm_ub` 在 `f64` 中不溢出）及 `b_f32 * dl / avgdl_f32` 下溢为 `0.0`（检验 `x_min` 与 `bm25_doc_x` 同步下溢）；
     - 长查询 `query.len() = 70` 与 `300`（含单块仅命中 2–5 个尾部词且 `orig_idx >= 64` / `>= 256` 的稀疏命中块，验证零 panic 且 `first_hit` 逐位一致）；
     - `m == 1` 快路径（`orig_idx > 0`、`-0.0` 归正为 `+0.0`、坏块不早停）、`idf == Some(0.0)` / `qw == 0.0` 在 `orig_idx = 0` 处的平局次序、`split == m` 临界态、重复查询词、含空文档/null 文档的块、OOV 词、全空/全 OOV 批查询、手工写入的负 `tf` / `0.0` 权重 / `NaN` / `Inf`、`k1 = 1e308`、得分极近阈值（差 1 ULP 与恰好相等并列）；
     - 调度与容量边界：`Compute::new(1)`（单线程计算池）、`take = usize::MAX` 下的 `TopK::tighten_prune_threshold`、同叶跨多种物理行长块（尾块 `< 8192`、MemTable 大块 `> 8192`、`MemoryFallback`）复用 `Scratch`。
2. **并行与共享阈值专项**：
   - 验证 `shared_thresholds` 在多线程并行与混入坏块（负 `tf` / `NaN`）时仍与串行全量 TAAT 逐位一致，并按 [0044 第 2 条](0044-release-and-iteration-process.md) 对并发对拍用例执行 200 轮定向重复、将结果写入提交说明；
   - 验证普通稀疏 IP `all_live = true/false`（含 MemTable `built.included() == Some(&chunk.live)`）与 `-0.0` 合成权重同原 `score` 逐位一致；
   - 验证 `SourceBits::all_live()` 在空位图、非 64 倍数长度、单比特清零（首/中/尾）上的正确性。
3. **测试构建与全套回归**：
   - 默认构建与 `--features milvus-lite-py/filter-parallel-test`（`CHUNK_ROWS = 8`）的 `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check`；
   - 远端 CI 与 Compare（含 pymilvus 2.6 / 3.0 差分全套与 Arrow 互通）。
4. **变异验证**（实施时逐项注入确认单测抓出后复原）：
   - `all_normal_positive_tf` 放宽为 `tf > 0.0`（由次正规 `tf` 阈值竞争用例检出）；
   - `upper_bound_below` 去掉 `threshold > 0.0` 守卫或去掉舍入余量；
   - `m == 1` 去掉 `0.0_f32 + term` 或 `first_hit` 写死为 `0`；
   - MaxScore 累加顺序改按游标排序后的顺序而非 `orig_idx` 升序；
   - `first_hit` 取必需词序号而非 `hit_mask.trailing_zeros()`；
   - 游标构建跳过 `ub == 0.0` 项或阶段 3 提前忽略 `ub == 0.0` 项；
   - 已提交 segment 的 IDF 漏计 `dead_blocks`；
   - `SourceBits::all_live()` 忽略尾部非 64 倍数位。

## 验收

在 x86_64 服务器容器（16 核）上对改前（`d703587`）、改后与 2.5.1 同机交替 10 轮对照（3.x 测 1 轮作参照），「不差于改前」按 10 轮区间不重叠且中位数差超 5% 判定，全部结果摘要改前改后必须逐位一致：

| 项目 | 关口 |
| --- | --- |
| 50 万行已提交恢复布局，BM25 `nq32`（top10） | 显著快于改前且快于同机 2.5.1（目标 ≤ 8 ms，2.5.1 约 15 ms） |
| 50 万行已提交恢复布局，BM25 `nq1`、`nq4`、`nq8`、`nq16`、`nq64`、`nq32` 带过滤、`nq32` `limit=100/1000` | 全部快于或不差于改前，且均快于同机 2.5.1 |
| 50 万行已提交同进程 Flush 布局，BM25 `nq1`、`nq32`、`nq1` 带过滤 | 快于或不差于改前 |
| 30 万行未 flush，BM25 `nq1`、`nq32`、`nq32` 带过滤 | `nq32` 显著快于改前且快于 2.5.1（目标 ≤ 9 ms），其余不差于改前 |
| 50 万行已提交恢复布局，普通稀疏 IP（首次、`nq1`、`nq4`、`nq8`、`nq16`、`nq32`、`nq64`、带过滤、`limit=100/1000`） | 无退化（不差于改前） |
| 50 万行已提交 BM25 首次检索（含建倒排） | 不差于改前 |
| 并发检索（50 万行 BM25，1 / 4 / 16 客户端，`nq1` 与 `nq32`） | 吞吐与 p99 不差于改前 |
| 内存（`VmRSS` 与 `VmHWM`） | 记录改前与改后对照，不出现异常增长 |
| 稠密向量检索回归（100 万行 FLAT，1 轮对照） | 验证 `TopK::push` 快检无退化且摘要一致 |

## 实施步骤

1. **核心实现与测试**：落地 `SourceBits::all_live`、`Bm25Block` 上界元数据、`score_bm25_fast` / `score_ip`、`TopK` 阈值接口、`rank_sparse_impl` 的 BM25 预解析与自适应分片调度，补齐随机对拍、边界单测、200 轮并发定向重复与变异验证。
2. **服务器 10 轮验收、CI/Compare 与文档同步**：跑完服务器 10 轮同机对照并核验全部关口与远端 CI/Compare；撰写验收记录，同步 [0031](0031-bm25.md)、[0048](0048-memtable-sparse-cache.md)、[兼容性说明](../compatibility.md)、[使用说明](../usage.md) 与 [docs/README.md](../README.md)。

## 残余风险

1. **全高频词稠密查询**：若查询仅含极少数超高频词（如 `w2 w1`）且 `limit` 很大，所有词均为必需词（`split == 0`），自动回退 `f32` TAAT，提速主要来自去重 IDF、块级切分与 `f32` 累加而非上界跳过。
2. **超 64 词的长文本查询**：`query.len() > 64` 时跳过游标路线，直接走 `f32` TAAT 回退（仍享有块跳过、去重 IDF、预解析与 `f32` 累加）。
3. **块内混入极短非空文档**：单块中若存在 1 词文档与千词文档混存，`min_nonempty_doc_len` 会取 1，使块上界相对保守，只影响剪枝率、不影响正确性。
