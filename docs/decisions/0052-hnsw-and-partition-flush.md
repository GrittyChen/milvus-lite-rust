# 0052：多桶分区 Flush 峰值收敛、HNSW 建图检索加速与紧凑 CSR 图格式

- 状态：已实现并完成同机多轮验收（验收记录：[0052 性能对照与验收](../testing/0052-hnsw-and-partition-flush-performance.md)；参照实现 `dc96228`）。
- 日期：2026-12-15。
- 依据：[0001 重构基线选择](0001-refactor-baseline.md)、[0002 数据目录互通](0002-data-dir-compat.md)、[0003 进程内服务生命周期](0003-in-process-server-lifecycle.md)、[0005 检索线程模型](0005-search-thread-model.md)、[0007 M2 存储引擎](0007-m2-storage-engine.md)、[0010 Compaction 与 tombstone GC](0010-compaction-and-tombstone-gc.md)、[0017 分区](0017-partitions.md)、[0041 HNSW 向量索引](0041-hnsw.md)、[0043 版本与兼容承诺](0043-version-and-compatibility-commitments.md)、[0047 块粒度统一与同源向量连续存放](0047-chunk-granularity.md)、[0051 消除活跃代双份存储与 Flush 整代物化峰值](0051-flush-peak-memory.md)、[分配器保留内存](../testing/allocator-retention.md)。

## 问题与实测定位

[0051](0051-flush-peak-memory.md) 已将默认集合百万行写入+自动 flush 峰值 `VmHWM` 收敛至 911.3 MiB（低于同机官方 2.5.1 的 936.8 MiB），使全项目基础指标只剩三处集中在[兼容性说明](../compatibility.md#已知限制)中的已知短板与待解口径：

1. **多桶 partition key 百万行写入峰值偏高（1101.5 MiB 对默认集合 911.3 MiB，+190.2 MiB）**：
   - 在原生 x86_64 服务器容器（16 核 AMD EPYC 7702，glibc 2.28）上以独立服务进程逐子阶段追踪 16 桶 partition key 百万行写入（4 次自动 flush，每代约 24.6 万行），定位出两段完全叠加的峰值来源：
     - **发布阶段瞬时尖峰（每次分区 flush 固定冲高 +131.7 MiB）**：第 4 次 flush 结束阶段 B2（`Vec<Piece>` 已构建完毕）时，`VmHWM` 仅 **891.2 MiB**（已低于默认集合的 911.3 MiB）；但紧随其后的 `publish_flushed` 将峰值拉升至 **1022.7 MiB**（+131.5 MiB；第 1–3 次 flush 同样每次精确抬升 +131.7 MiB）。代码审计对应 24.6 万行上的六份临时分配全部同时存活：
       - [`collection.rs`](../../crates/core/src/collection.rs) `publish_partitioned_generation` 构造 `rows: Vec<(Pk, usize, u64)>`（约 11.8 MiB）；
       - [`runtime.rs`](../../crates/core/src/storage/runtime.rs) `publish_partitioned` 再次克隆主键构造 `mapping: Vec<(Pk, usize, Option<RowLocation>)>`（约 15.7 MiB）；
       - [`visibility/partitions.rs`](../../crates/core/src/storage/visibility/partitions.rs) `replace_sources` 同时构造 `mapping: BTreeMap<(SourceId, usize), Option<RowLocation>>`（约 24.6 MiB）、`used: HashSet<(SourceId, usize)>`（约 10 MiB）、`affected: HashSet<Pk>`（约 17 MiB），以及 `before: Vec<(Pk, Vec<PartitionRow>, Vec<Winner>, Option<u64>)>`（约 55 MiB，含约 49.2 万个小堆 `Vec`），理论合计 134.1 MiB，与实测 131.7 MiB 完全吻合。
     - **flush 后堆空闲页滞留与后台 compaction 叠加（1022.7 → 1053–1101.5 MiB）**：16 桶分区下每桶 `SourceVectors` 仅约 7.5 MiB，低于 glibc 的 `M_MMAP_THRESHOLD`（32 MiB），直接落在 `brk` 主堆并钉住堆顶，导致刚释放的 `FrozenGeneration` 留下 200–261 MiB `fordblks` 空闲页；紧接着后台 compaction 在 [`compaction.rs`](../../crates/core/src/storage/compaction.rs) `prepare` 中将全部输出 `Vec<Piece>` 与 `ArrowWriter` 编码缓冲同时持有，叠加在未归还的 `fordblks` 之上将全局 `VmHWM` 推高至 1053–1101.5 MiB。实测仅在 `Db::flush_handle_with` 释放 `work` 后对大批 flush 调用既有 `allocator::release_free_memory()`，紧随第 4 次 flush 的 compaction 即不再抬高 `VmHWM`（1023.9 → 1023.9 MiB）。
2. **HNSW 后台建图耗时与图结构内存偏大**：
   - 在同机 16 核容器上对当前 `Graph::build` 做分阶段剖析（25 万行 128 维门槛夹具 `hard`，M=16、efConstruction=200）：单线程耗时 121.57 s，其中 `search_layer` 占 **88.0%**（9.59 亿次距离计算，111.5 ns/次），第 0 层平均度仅 **21.98 / 32**（仅 9.8% 满度）。
   - 对比 C++ AVX2+FMA 的 `faiss` `IndexHNSWFlat`（同参数）：`faiss` 在 8 线程下建 25 万行 `hard` 需 **16.10 s**（`uniform` 17.03 s），而当前 Rust 8 线程实测 **19.66 s**（`uniform` 24.17 s）。差距来自四处纯工程瓶颈（不涉及放弃确定性）：
     1. 束搜索逐个候选调用 `Query::score`，未能像 `score_tile` 那样按 4 候选复用查询向量并消除跨函数/批预取队列溢出；
     2. `Scratch.tags` 使用 `Vec<u32>`（25 万行占 1 MiB 溢出 L2 缓存），且每次 `search_layer` 重新堆分配两个 `BinaryHeap`、`relinked` 在 `news.len() > 1` 时反复重算已有 32 个邻居的距离；
     3. 每批两个阶段各新建并销毁一次 `std::thread::scope`（25 万行段约创建/汇合 1.4 万次操作系统线程）；
     4. `GraphBuilder` 默认开 2 条构建线程平分 8 核（`2×4`），在 100 万行（4×25 万）上总墙钟与 `1×8` 几乎一致（62.66 s 对 63.93 s），但首段就绪慢一倍（32.23 s 对 16.18 s），拖慢建图期间的检索分流并使瞬时建图内存翻倍；同时建图结束释放临时缓冲后未交还 glibc 空闲堆。
   - **图结构冗余**：当前 `Graph`（格式版本 1）第 0 层按定长 `2M + 1 = 33` 槽存放，100 万行占用 132 MB，但平均度 21.98 导致约 **40 MB** 零填充浪费；`levels`（1 MB）在检索路径中从不读取；`upper_start`（4 MB）93.75% 为 `u32::MAX` 哨兵；`upper`（4.5 MB）同样定长。100 万行合计约 141.5 MB（135 MiB）常驻内存与等量 `.hnsw.mlrs` 磁盘占用。
   - 同机原型验证（不改图边拓扑、不降召回）：4 路非 FMA AVX2 候选打分 + L2 常驻 `Vec<u8>` 访问表 + 复用堆 + 滚动预取 + 缓存 `relinked` 距离 + 段内常驻作用域线程池，已将 25 万行 `hard`（8 线程）压至 **15.62 s**（较 19.66 s 快 **20.5%**，低于同线程数 `faiss` 的 16.10 s），`uniform` 压至 **20.30 s**（快 **16.0%**），且 `recall@10` 完全不变（`hard` 0.9560、`uniform` 0.2740）。（注：原型另测了将 `relinked` 改为按目标组单次缩容，虽再快约 0.3 s 但使 `uniform` 召回从 0.2740 降至 0.2550，**已否决不采用**。）
3. **`2.5.1` 内存口径差异未定因（[兼容性说明](../compatibility.md#已知限制)遗留注记）**：
   - [0041 性能记录](../testing/0041-hnsw-performance.md)中 `2.5.1` 百万行 FLAT RSS 为 722 MiB，而 [0051 验收记录](../testing/0051-flush-peak-memory-performance.md)中为 937 MiB。在同机 25 万行受控对照中已彻底查明：
     - `id + vec`（batch=10000，FLAT）：重开 RSS **295.6 MiB**（AUTOINDEX 293.9 MiB）；
     - `id + vec`（batch=1000，FLAT）：重开 RSS **269.8 MiB**；
     - `id + vec + cat(INT64) + tag(VARCHAR 32)`（batch=1000，FLAT）：重开 RSS **397.8 MiB**（+102–128 MiB / 25 万行；AUTOINDEX 433.9 MiB）。
   - 差异完全来自两份基准的 schema 不同（0041 仅 `id + v + tag(INT64)`、无 `VARCHAR`，0051 含标量 `cat` 与 `tag(VARCHAR 32)` 列），可在文档中收口说明。

## 设计目标与硬约束

1. **核心性能与内存目标**：
   - **多桶分区峰值**：16 桶 partition key 百万行写入+自动 flush 峰值 `VmHWM` 从 **1101.5 MiB** 收敛至 **`≤ 950 MiB`**（预期约 900–930 MiB，与默认集合 911.3 MiB 及 `2.5.1` 937 MiB 齐平），默认集合与 20 周期写删零退化；
   - **HNSW 建图与检索**：百万行 HNSW 后台就绪时间显著缩短（预期提速 ~18%–25%），首段就绪时间缩短近一倍，`during_build_nq1` p99 严守 [0041](0041-hnsw.md) 关口（不相对空闲或基线翻倍），`nq1`/`nq100`/8 客户端 QPS 持平或提升，门槛夹具 100 万行 `recall@10 ≥ 0.95`；
   - **HNSW 内存与磁盘**：紧凑 CSR 图格式使 100 万行（M=16）图结构常驻内存与 `.hnsw.mlrs` 文件体积各降约 **45 MiB**（-32%），叠加建图后堆回收，百万行 HNSW 就绪常驻 RSS 与重开 RSS 均明显下降（预期重开 RSS 由约 850 MiB 降至约 800 MiB，就绪 RSS 下降 ≥ 80 MiB）。
2. **语义与兼容硬约束**：
   - **算法结果与距离逐位不变**：不改变 HNSW 建图批划分、启发式选边与回连顺序，建出的逻辑图边集与 [0041](0041-hnsw.md) 第 6 步 **100% 逐边一致**；`flat::score_candidates` 不启用 FMA，非 NaN 结果与 `Query::score` **跨平台逐位相同**；
   - **共享数据格式零变更**：不改变 WAL、Parquet、manifest、schema、snapshot 与 3.x 互通语义；`compaction::prepare` 流式改写后写出的 Parquet 文件在所有构建（含 `--features filter-parallel-test`）下与整批 `parquet_file::write_new` **逐字节完全一致**，且在默认构建（`CHUNK_ROWS = 8192`）下与旧 `write_output` 逐字节一致；
   - **私有缓存格式升级受控**：`.hnsw.mlrs` 格式版本由 `1` 升至 `2`（按 [0002](0002-data-dir-compat.md) 与 [0043](0043-version-and-compatibility-commitments.md) 登记）。图文件仅是私有缓存而非真值：新版打开旧版 v1 `.mlrs` 时校验版本不符、静默作废并在后台重建 v2；旧版（0.8.0rc1–1.2.0）降级打开新版 v2 `.mlrs` 时同样校验版本不符、静默作废并重建 v1，零数据损失、零报错；
   - **并发、锁序与 fork 安全**：不改变 [0007](0007-m2-storage-engine.md) 锁序与提交点边界；段内线程池仅在单次 `Graph::build` 作用域内存活，仅使用 `std::sync::{RwLock, Mutex, Condvar}`（严禁 `parking_lot` 停放线程，守住 [0003](0003-in-process-server-lifecycle.md#fork)），零 `unsafe`；不占用检索计算池（[0005](0005-search-thread-model.md)）与维护线程。

---

## 核心方案

### 支柱 1：多桶分区 Flush 发布瘦身与 Compaction 流式错峰

#### 1.1 消除分区发布路径的 +131.7 MiB 临时内存尖峰

1. **消除 `collection.rs` 与 `runtime.rs` 之间的 `rows` / `mapping` 重复克隆**：
   - 在 [`collection.rs`](../../crates/core/src/collection.rs) `publish_partitioned_generation` 中，校验阶段只收集 `orders`（校验完即归位，不再构造 11.8 MiB 的 `rows: Vec<(Pk, usize, u64)>`）。
   - `self.chunks` 与 `self.persistent` 是 `Collection` 的互不相交字段；校验通过后，将冻结源的块引用切片 `source_chunks: Vec<&Chunk>`（与 `self.pk_pos`）直接传给 [`PersistentCollection::publish_partitioned`](../../crates/core/src/storage/runtime.rs)。
   - `runtime::publish_partitioned` 仅在一次遍历中直接构造单份紧凑的输入替换描述（供 `Visibility::replace_partition_source` 使用），彻底消除原路径中 `rows`（11.8 MiB）与 `mapping`（15.7 MiB）两份冗余主键向量同时存活的问题。
   - 保持 `PartitionVisibility::replace_sources` 的既有公共签名与行为（供 `drop_partition_sources`、compaction 及现有单测使用），在内部消除四大容器尖峰：
2. **重写 [`PartitionVisibility::replace_sources`](../../crates/core/src/storage/visibility/partitions.rs) 内部结构（保留 100% 校验前置原子性）**：
   - **替换 `BTreeMap<(SourceId, usize), Option<RowLocation>>`（24.6 MiB → ~7.5 MiB）**：建立小表 `input_index: HashMap<SourceId, usize>`（表项数即被替换源数量），每个输入源对应定长 `Vec<Option<Option<RowLocation>>>` 或两数组（`mapped: Vec<Option<RowLocation>>` + 输入行位图 `seen_input: Vec<Vec<u64>>`，后者仅约 30 KiB 用于检测重复/越界输入行），O(1) 索引查询，无树节点指针与堆碎片。
   - **替换 `used: HashSet<(SourceId, usize)>`（~10 MiB → ~30 KiB）**：为每个输出源分配紧凑位图 `Vec<u64>`（`rows.div_ceil(64)` 字）及计数器 `used_count: usize`，查重与完备性检查 O(1) 且零哈希表开销。
   - **替换 `affected: HashSet<Pk>`（~17 MiB → ~2–3 MiB）**：利用 `inputs` 切片生命周期与 `&mut self` 分离的特点，用借用切片引用 `affected: HashSet<&Pk>`（或 `Vec<&Pk>` 配去重集），**零 `Pk::clone()`、零 `VarChar` 字符串堆克隆**。
   - **消除 `before: Vec<(Pk, Vec<PartitionRow>, Vec<Winner>, Option<u64>)>`（~55 MiB、49.2 万小 `Vec` → < 4 KiB）**：
     - 核证不变量：`register_source` 与按 `order` 更新 `self.sources[id].rank` 均不修改 `self.data`、`self.extra`、`self.committed_deletes`、`self.pending_deletes` 或各源的 `row_partitions`；且 `publish_update` 对不同主键 `pk1 != pk2` 读写的 `data`/`extra`/`deleted` 与位图行位彼此完全独立。唯一在更新前必须快照的状态仅为旧的源排名映射 `old_ranks: HashMap<SourceId, usize>`（通常数个至数十个源，< 4 KiB）。
     - 校验全部通过（维持 100% 校验前置原子性：此后 `register_source`、更新 `rank` 与 `publish_update` 均不可因输入非法失败）后，先注册输出源并写入新 `rank`，再逐个 `pk` 流式计算 `old = self.data_rows(pk)`、`old_winners = self.winners_with_ranks(&old, &old_ranks)`、`old_delete = self.deleted(pk)` 与 `new`（直接查紧凑 `input_maps`），原地调用 `publish_update` 并立即释放本行的临时小向量。
   - 效果：24.6 万行分区 flush 的发布阶段临时内存增量由 **+131.7 MiB** 降至约 **25–30 MiB**（净降 > 100 MiB；含经 `Visibility::replace_partition_source` 传递的单份 `mapping` 约 16.9 MiB、紧凑 `mapped` 约 7.5 MiB 与 `affected` 约 2–3 MiB），且分区 compaction 与 `drop_partition` 同样受益。

#### 1.2 Flush 释放冻结代后的堆归还与 Compaction 流式错峰

1. **`Db::flush_handle_with` 释放冻结代后按阈值归还空闲页**：
   - 在 [`db.rs`](../../crates/core/src/db.rs) `flush_handle_with` 中，于释放 `collection` 写锁后、`drop(work)` 之前读取 `flushed_count = work.table.size()`，在 `drop(work)` 之后、**`self.schedule_maintenance(handle)` 之前**，若 `flushed_count >= FLUSH_WRITE_ROWS`（8192），在 Linux glibc 上调用既有 `allocator::release_free_memory()`（位于 `Collection` 状态读写锁之外，锁边界与 [0051](0051-flush-peak-memory.md) B1→B2 相同）。
   - 原因：多桶分区每桶 `SourceVectors` 仅约 7.5 MiB，落在 `brk` 主堆而非独立 `mmap`，`drop(work)` 后释放的 200+ MiB 活跃代会留在 glibc `fordblks` 中；先于 `schedule_maintenance` 交还空闲页，可防止维护线程抢先启动 compaction 叠加在未归还堆上，不再推高 `VmHWM`。
2. **`compaction::prepare` B1（流式写 Parquet）→ `release_free_memory()` → B2（构建 `Vec<Piece>`）错峰**：
   - 当前 [`compaction.rs`](../../crates/core/src/storage/compaction.rs) `prepare` 先对每个输出构造完整 `Vec<Piece>`（最多 2 个输出共 20 万行约 105 MiB），再在其存活期间构造 Arrow `RecordBatch` 与 `ArrowWriter`（约 50–65 MiB）落盘。
   - 改为两阶段错峰（完全保持取消检查点、临时文件注册在创建之前以由 `Prepared::Drop` 清理、以及 0047 `CHUNK_ROWS` 块布局与同源连续 `SourceVectors` 不变量）：
     - **阶段 B1（逐输出流式写 Parquet）**：先规划 `retained` 与 `mapping`，逐个输出（每输出至多 `OUTPUT_ROWS = 100_000` 行）先登记空 `pieces` 与 `temp` 路径，再按固定常量 `FLUSH_WRITE_ROWS = 8192`（与 `CHUNK_ROWS` 解耦）直接从 `inputs` 切片抽取局部列（其中 `FloatVector` 沿用 `memtable.rs` 按 `dim * slice.len()` 预分配，其余列用 `ColumnData::with_capacity`）与 `meta`，经 `arrow_data::data_batch` 喂给 `SegmentWriter::write`，写完 `finish()` 并立即释放 `ArrowWriter`。由于 `FLUSH_WRITE_ROWS` 是 `WRITE_SLICE_ROWS`（4096）的精确 2 倍，送入 `ArrowWriter` 的切片序列在所有构建（含 `--features filter-parallel-test`）下与整批 `parquet_file::write_new` 完全一致（默认构建下 `CHUNK_ROWS = 8192`，与旧 `write_output` 同样**逐字节一致**；`filter-parallel-test` 下旧 `write_output` 按 8 行喂入，新 B1 与 0051 统一改为对齐 `write_new`）。
     - **阶段间堆回收**：全部输出 Parquet 落盘并释放 `ArrowWriter` 之后、开始构建任何 `Vec<Piece>` 之前，若 `retained.len() >= FLUSH_WRITE_ROWS`，调用一次 `allocator::release_free_memory()`（此时在 `Db::compact_transaction` 无锁区段内）。
     - **阶段 B2（逐输出构建 `Vec<Piece>`）**：在每个输出与切块循环前保留 `cancelled()` 检查点，按 `CHUNK_ROWS` 从 `inputs` 直接填充 `SourceVectors::reserve`、`norms` 与按精确容量预留的标量列（使用 [0051](0051-flush-peak-memory.md) 引入的 `ColumnData::with_capacity` 消除 `push_row` 倍增扩容），填入已登记的 `prepared.outputs[output].pieces`。
     - 发布阶段 [`Db::compact_transaction`](../../crates/core/src/db.rs) 释放 `collection` 写锁后先提取日志所需的 `input_rows`，再及时 `drop(prepared)` 与 `drop(view)`（两者均持有旧输入段的 `Arc<ChunkData>`，同步释放即可将旧输入段引用计数归零），随后维护轮次末尾已有的 `allocator::release_free_memory()`（[`maintenance.rs`](../../crates/core/src/maintenance.rs)）即可一并回收旧输入段内存。

---

### 支柱 2：HNSW 建图与检索热路径加速及单段满预算调度

#### 2.1 `flat::score_candidates`：1 查询 × N 候选 4 路批量打分

在 [`crates/core/src/flat.rs`](../../crates/core/src/flat.rs) 新增内部入口：

```rust
pub(crate) fn score_candidates(query: &Query<'_>, rows: &[Candidate<'_>], out: &mut [f32])
```

- 按 4 个候选一组（`chunks_exact(4)`）展开，内循环一次加载查询向量的 16 个 `f32` 分量，同时更新 4 个候选各自独立的 16 路累加器 `[Lanes; 4]`，最后逐个调用既有的 `finish` 与 `Query::to_score`；不足 4 个的尾部直接逐个调用单候选路径。
- x86_64 提供 `#[target_feature(enable = "avx2")]` 副本（由 `avx2::available()` 分派）：与既有 `score_tile` 相同，**不启用 FMA**、16 路两两归约与尾部顺序累加与源码完全一致，整段候选循环与归约内联在同一函数内，消除热循环跨函数调用与代码布局敏感性。
- 通用/aarch64 副本沿用独立累加函数结构（避免 aarch64 上与归约合写退化为 2 路，见 `flat.rs` 模块注释）。
- **逐位等价合同**：对所有维度（含非 16 倍数如 1、17、257）、所有度量（L2 / IP / COSINE）、零向量与 NaN，非 NaN 结果与逐个调用 `Query::score` **逐位（`to_bits()`）相同**，NaN 保证仍为 NaN。

#### 2.2 `Scratch` 与 `search_layer` / `relinked` 热路径重构

1. **`Scratch` 结构改造（[`crates/core/src/hnsw.rs`](../../crates/core/src/hnsw.rs)）**：
   - `tags: Vec<u8>` + `epoch: u8`：25 万行段仅占 **250 KiB**（完整驻留 CPU L2 缓存，原 `Vec<u32>` 占 1 MiB 溢出至 L3），每次 `epoch` 绕回 0（每 255 次检索仅 1 次）执行一次整数组 `tags.fill(0)`。
   - 复用工作缓冲：`frontier: BinaryHeap<Reverse<Cand>>`、`best: BinaryHeap<Cand>`、`fresh: Vec<u32>`；每次 `search_layer` 入口 `clear()`，内部以字段分解借用（不再用易在早退时漏归还的 `mem::take`），4 路打分直接使用局部栈数组 `[Candidate<'_>; 4]` 与 `[f32; 4]`（零 `unsafe`），正常返回时用 `best.drain()` 收集结果以保留堆容量，**彻底消除热路径堆分配**。
2. **`search_layer` 滚动预取 + 4 路打分 + 快速拒绝**：
   - 遍历当前节点邻居，用 L2 常驻 `tags` 收集未访问邻居到 `fresh`；
   - **预算安全判定**：先判断 `limit.saturating_sub(*evals) < fresh.len() as u64`（既覆盖 `greedy` 阶段已耗尽 `*evals > limit` 的情形，又避免 `limit - *evals` 下溢或 `u64::MAX + 1` 上溢）。条件成立时直接回退到与原实现逐行相同的逐个评分循环（每算 1 个邻居执行 `*evals += 1; if *evals > limit { return None; }`），精确保留既有截断语义与 `*evals == limit + 1` 断言；
   - 预算充裕时，按 4 个候选一组调用 `flat::score_candidates`，同时在每组之前向前预取 `k + 4 .. (k + 8).min(fresh.len())` 四个邻居的向量（滚动预取窗口 4，避免一次性发出 32 个邻居导致 L1/L2 line fill buffer 溢出，又保持内存级并行）；
   - **严格等价的 `worst` 缓存**：维护 `worst: Option<Cand>`，仅当 `best.len() >= ef` 时为 `best.peek().copied()`；逐个处理刚算出的候选分数时，若 `worst.is_none_or(|w| cand < w)` 才压入 `frontier` 并按 `admit` 更新 `best`，且**每次 `best` 发生 `push`/`pop` 后立即同步刷新 `worst`**，确保与逐个读取 `best.peek()` 100% 逐边等价，同时省去被拒绝候选的堆访问。
3. **`relinked` 缓存已有邻居距离（零算法变化）**：
   - 保持严格顺序处理 `news`（与原逐条重选完全等价，不合并多条请求以免损伤均匀随机数据的召回）；
   - 当 `ids.len() >= cap` 且首次触发重选时，将已有邻居算出的 `Vec<Cand>` 保留给本组后续 `new` 复用；进入缓存态后对每条后续 `new` **仍先判断 `cached.len() < cap`**：若因上一次启发式 `select` 返回不足 `cap` 个邻居而未满，仅在尾部 `cached.push(new_cand)`（不排序、不调用 `select`，严格保持邻接表顺序）；仅当再次达到 `cached.len() >= cap` 时才 `push`、`sort()` 并调用 `select`、将保留的 `Vec<Cand>` 写回缓存。
   - `plan` 中对批内前序行 `mates` 同样可用 4 路 `score_candidates` 批量打分，排序与截断规则不变。

#### 2.3 段内常驻作用域线程池（零 `unsafe`、fork 安全）

- **问题**：当前 [`par_map`](../../crates/core/src/hnsw.rs) 在每批的第 1、3 阶段各调用一次 `std::thread::scope`，25 万行段约 1000 批、创建并汇合约 1.4 万次操作系统线程。
- **设计**：在单次 `BuilderGraph::build_with` 内创建唯一一个 `std::thread::scope`，存活期与该段建图完全一致（建完自动汇合退出，不建图时零常驻工作线程，不新增 fork 风险）：
  - 图状态包装在局部 `std::sync::RwLock<BuilderGraph>` 中（严禁 `parking_lot`）：
    - 批并行阶段（第 1 阶段 `plan`、第 3 阶段 `relinked`）：主线程通过 `std::sync::{Mutex, Condvar}` 派发阶段任务并唤醒工作线程；工作线程每阶段获取一次无竞争的 `RwLock::read()`，按原子下标领取任务，各线程独享一份 `Scratch`，完成后释放读锁并递减 `remaining`、归零时唤醒主线程；
    - 顺序写回阶段（第 2 阶段写新行邻居与更新入口、第 4 阶段写回 `relinked` 结果）：所有工作线程退出当前阶段并释放读锁后，主线程先清空当前阶段任务句柄（防止虚假唤醒误读图），再获取无竞争的 `RwLock::write()` 完成写入并释放写锁；
  - **动态 `workers()` 与创建失败降级（防 `remaining` 死锁）**：每阶段开始前，先按当前批允许的 `w` 在同一 `scope` 中尝试懒补创建缺失的辅助线程（遇到 `spawn_worker` 失败按既有逻辑记录一次并 `break`），再以**实际存活的辅助线程数 `actual`** 计算本阶段参与数 `active_helpers = (w - 1).min(actual)` 与 `remaining = active_helpers`，随后才发布阶段任务并唤醒，杜绝 `spawn_worker` 失败致 `remaining` 永不归零；
  - **全路径 RAII 收尾与 Panic 安全**：在 `std::thread::scope` 闭包最外层建立 RAII 守卫（覆盖正常结束、取消提前返回 `cancelled()`、以及主线程 panic 展开全部路径），其 `Drop` 在 `scope` 隐式 join 之前无条件置 `shutdown = true` 并 `notify_all()`（取锁用 `unwrap_or_else(PoisonError::into_inner)` 防 double panic）；每个工作线程将阶段任务包在 `std::panic::catch_unwind` 中，捕获后记录首个 panic 载荷、置 `aborted = true`、递减 `remaining` 并唤醒主线程与其他线程退出；全部工作线程在 `scope` 内安全汇合后，由主线程以 `std::panic::resume_unwind` 传播载荷。既有两条 panic 单测（`a_panicking_caller_waits_for_the_helpers`、`a_panicking_worker_propagates_after_the_others_join`）同步改为直接驱动该常驻作用域线程池抽象，删除旧 `par_map` 死代码。
  - **零 `unsafe`**：全程仅使用标准库同步原语与作用域线程。

#### 2.4 `GraphBuilder` 串行单段满预算（`count = 1`）与建图后堆回收

- 修订 [0041](0041-hnsw.md) 第 3 步设计第 2 条与第 6 步：[`GraphBuilder::start`](../../crates/core/src/graph_build.rs) 固定启动 **`count = 1`** 条构建线程，每段独享全部线程预算 `budget = (可用核数 / 2).clamp(1, 16)`（16 核时为 `1×8`）。
- 依据同机 100 万行（4×25 万）对照实测：`1×8` 与 `2×4` 总墙钟持平（63.93 s 对 62.66 s），但首段就绪时间快一倍（16.18 s 对 32.23 s，更早将一半以上数据切离建图期 FLAT 扫描），同时建图期瞬时 `BuilderGraph` 与 `Scratch` 峰值内存减半（约 66 MiB → 33 MiB）且无跨段 L3 缓存争抢。
- 在 `GraphBuilder::run` 完成一个实际执行过 `build` 的任务（`run_task` 返回且临时 `BuilderGraph` 与编码字节 `Vec<u8>` 均已释放、不持任何锁）且 `!self.stop.load(Ordering::Acquire)` 时，于 Linux glibc 上调用一次 `allocator::release_free_memory()`，立即归还建图期间约 20–64 MiB 的临时堆保留页，同时避免停服或 `attach_file`/已取消任务快速跳过时多余调用 `malloc_trim(0)`。

---

### 支柱 3：紧凑不可变 CSR `Graph`（`FORMAT_VERSION = 2`）

#### 3.1 构建态与检索态分离（零算法变动证明）

- 引入私有构建态结构 `BuilderGraph`（保留原定长 `levels`、`layer0`、`upper_start`、`upper` 布局，仅在建图期间短暂存在；建图结束转换为不可变 `Graph` 后立即释放）。
- 收益之一：既有三条跨平台固定摘要单测（`0x39e74349c62af0a4`、`0x9466f9d67fbee1e7`、`0x235724962902a104`）可直接施加在 `BuilderGraph` 上**一字不改全部通过**，从数学上证明支柱 2 的全部优化未改变图中的任何一条边。
- 构建完毕后调用 `BuilderGraph::into_graph() -> Option<Graph>` 压缩为不可变 CSR `Graph`（对 `layer0_edges.len()`、总上层层数 `upper_layer_offsets` 末项以及 `upper_edges.len()` 均做 `u32::try_from` 溢出校验，任一项溢出 `u32` 返回 `None`，走 FLAT，与原有 `upper_start` 溢出策略一致）：

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Graph {
    metric: Metric,
    params: Params,
    rows: u32,
    entry: Option<u32>,
    max_level: u8,
    /// 第 0 层 CSR：长度 rows + 1，单调不降，首为 0，末为 layer0_edges.len()。
    layer0_offsets: Vec<u32>,
    layer0_edges: Vec<u32>,
    /// 上层紧凑 CSR：仅收录 level >= 1 的行（M=16 时约占 6.25%），严格升序。
    upper_nodes: Vec<u32>,
    /// 长度 upper_nodes.len() + 1；第 i 个上层节点拥有层数 level = offsets[i+1] - offsets[i]（>= 1）。
    upper_layer_offsets: Vec<u32>,
    /// 长度 *upper_layer_offsets.last() + 1；槽位 upper_layer_offsets[i] + (layer - 1) 对应第 layer 层边区间。
    upper_edge_offsets: Vec<u32>,
    upper_edges: Vec<u32>,
}
```

- **内存与磁盘收益（100 万行、M=16、平均度 21.98）**：
  - 旧版 v1 `Graph`：`layer0` 132.0 MB + `levels` 1.0 MB + `upper_start` 4.0 MB + `upper` 4.5 MB ≈ **141.5 MB（135.0 MiB）**；
  - 新版 v2 CSR `Graph`：`layer0_offsets` 4.0 MB + `layer0_edges` 87.9 MB + 上层四表合计 ~3.4 MB ≈ **95.3 MB（90.9 MiB）**；
  - **常驻内存与 `.hnsw.mlrs` 磁盘文件各净省约 46 MB（-32.7%）**；同时第 0 层邻接表消除约 31% 无效零填充，提高检索期 L2/L3 缓存行利用率。上层节点表仅约 250 KiB（常驻 L2），`greedy` 仅占检索耗时 < 1%，二分查找开销可忽略。

#### 3.2 序列化格式 v2 与 `is_well_formed` 结构校验

- `FORMAT_VERSION: u32 = 2`（实施时同步更新 [0002](0002-data-dir-compat.md)、[0041](0041-hnsw.md) 以及 [兼容性说明](../compatibility.md) 中的索引、已知限制与降级章节）。
- 编码顺序：`MAGIC (8B)` + `FORMAT_VERSION (u32)` + `FileKey`（与 v1 相同）+ `entry (u32, None=u32::MAX)` + `max_level (u8)` + 六个长度前缀的 `u32` 序列（`layer0_offsets`、`layer0_edges`、`upper_nodes`、`upper_layer_offsets`、`upper_edge_offsets`、`upper_edges`）+ 8 字节尾部 `checksum`。
- `decode` 核对校验和、魔数、`FORMAT_VERSION == 2`、`FileKey`、无尾随字节，随后执行 `is_well_formed()` 全量结构校验（所有 `+ 1` 长度检查均以 `usize::checked_add(1)` 防上溢，保证检索期绝不越界、绝不 panic）：
  1. `m >= 2`、`ef_construction >= 1`、`max_level <= MAX_LEVEL`；
  2. `Some(layer0_offsets.len()) == (rows as usize).checked_add(1)`、`layer0_offsets[0] == 0`、`*layer0_offsets.last() as usize == layer0_edges.len()`，所有相邻对满足**单调不降**（`w[0] <= w[1]`）且 `(w[1] - w[0]) as usize <= 2 * m`，每条边 `< rows`；
  3. `upper_nodes` 严格升序（`w[0] < w[1]`）且全 `< rows`；
  4. `Some(upper_layer_offsets.len()) == upper_nodes.len().checked_add(1)`、`upper_layer_offsets[0] == 0`，所有相邻对满足**严格递增**（`w[0] < w[1]`）且层数 `level = w[1] - w[0]` 满足 `1 <= level <= max_level as u32`；
  5. `Some(upper_edge_offsets.len()) == (*upper_layer_offsets.last() as usize).checked_add(1)`、`upper_edge_offsets[0] == 0`、`*upper_edge_offsets.last() as usize == upper_edges.len()`，所有相邻对满足**单调不降**（`w[0] <= w[1]`）且 `(w[1] - w[0]) as usize <= m`；
  6. 上层任意节点 `i` 的任意层 `layer ∈ 1..=level(i)` 中，每条邻居边 `n` 均存在于 `upper_nodes` 且 `level(n) >= layer`；
  7. `entry` 校验：`None` 时要求 `max_level == 0`、`layer0_edges.is_empty()`、`upper_nodes.is_empty()`；`Some(e)` 时要求 `e < rows`，且若 `max_level > 0` 则 `e` 在 `upper_nodes` 中且 `level(e) == max_level`，若 `max_level == 0` 则 `upper_nodes.is_empty()`。
- **升降级影响**：
  - 升级（旧目录含 v1 `.mlrs`）：`decode` 见 `version != 2` 返回 `None`，不报错，load 后后台重建 v2 并覆盖；
  - 降级（旧版 0.8.0rc1–1.2.0 读含 v2 `.mlrs` 的目录）：旧版 `decode` 见 `version != 1` 返回 `None`，不报错，后台重建 v1 并覆盖；更早版本（≤ 0.7.0rc1）照旧忽略 `.mlrs` 按 FLAT 执行。
  - 完整升级矩阵（`tests/upgrade/upgrade_matrix.py`）在跑过 `< 0.8.0rc1` 对照格检测到图文件字节变化后，自动在后续格记为 `graph build differs from the reference; graph results recorded only`、仅记录 recall（矩阵对 recall 不设门槛），并照常校验全部数据读写与过滤结果。

---

## 正确性测试、变异检查与验收方案

### 1. 单元、集成与故障注入测试

1. **支柱 1（分区发布与 compaction 流式错峰）**：
   - `storage/visibility/partitions.rs`：保留全套现有 `replace_sources` 测试，并补测：多输入源与多输出源的跨分区同主键、重复 `_seq` 依赖 `old_ranks` 平局裁决（验证仅保存 `old_ranks` 与原 `before` 完全等价）、各类非法输入（重复源、重复输入行、越界输入行、重复/越界目标行、遗漏未删除 winner、改动行身份、漏报候选）均在变更前返回 `Err` 且 `self` 状态一字未改；
   - `collection.rs` / `runtime.rs`：分区 flush 含覆盖写入、跨分区 upsert、删除、`VarChar` 与 `Int64` 主键、故障注入（`--features fault-injection`）全通过；
   - `storage/compaction.rs`：**逐字节 Parquet 等价测试**（默认构建与 `--features filter-parallel-test` 均通过）：覆盖全部字段类型（含 nullable 向量 0038、JSON、`$meta`、ARRAY、稀疏、多输出 > `OUTPUT_ROWS`），断言新 B1→B2 `prepare` 写出的 Parquet 文件在两种构建下均与整批 `parquet_file::write_new` **逐字节相等**（且默认构建下与旧 `write_output` 逐字节相等），内存 `Piece` 逐位相等（含 `FloatBuf` 连续性与 `norms`），且中途取消或写失败时临时文件被 `Prepared::Drop` 清理干净。
2. **支柱 2 & 3（`flat::score_candidates`、HNSW 热路径、作用域线程池、CSR 图 v2）**：
   - `flat.rs`：`score_candidates` 逐位等价测试，覆盖维度 `[1, 4, 15, 16, 17, 128, 257]`、候选数 `[0, 1, 2, 3, 4, 5, 7, 8, 13, 64]`、三种度量（L2 / IP / COSINE）、零查询/零候选、含 NaN，逐一断言 `to_bits()` 与 `Query::score` 完全相同；
   - `hnsw.rs`：
     - **零算法漂移证明**：既有三条固定摘要单测（`0x39e74349c62af0a4`、`0x9466f9d67fbee1e7`、`0x235724962902a104`）在 `BuilderGraph` 上一字不改通过，并逐节点逐层断言 `BuilderGraph` 与转换后的 CSR `Graph` 邻居切片完全一致，另固定 CSR `Graph` 摘要在 x86_64 与 aarch64 双架构核验；
     - `Scratch` `Vec<u8>` epoch 绕回测试（连续调用 300 次 `search_layer`，跨过 `epoch = 255 -> 0 -> 1`，断言零误判）；
     - 预算截断测试（`the_budget_stops_the_traversal_midway`、`exceeding_the_distance_budget_reports_over_budget` 精确断言，另补测进入 `search_layer` 前因多层 `greedy` 已耗尽预算使 `*evals > limit` 以及 `limit == u64::MAX` 的边界情形）；
     - 线程池边界测试：`any_worker_count_builds_the_same_graph`、`varying_workers_and_leading_absent_rows_do_not_change_the_graph`、`a_panicking_caller_waits_for_the_helpers`、`a_panicking_worker_propagates_after_the_others_join`、`refused_worker_threads_fall_back_without_changing_the_graph` 全部在常驻作用域线程池下通过；
     - CSR v2 序列化与畸形文件测试：覆盖合法往返、v1 旧版本号拒绝、`FileKey` 任一项不符拒绝、截断/位翻转拒绝，以及**校验和合法但结构非法**的全量变异（`layer0_offsets` 非单调/超 `2M`/首非 0/末不匹配、越界边、`upper_nodes` 未严格升序或越界、`upper_layer_offsets` 首非 0/非严格递增/差值为 0 或超 `max_level`/末长度不匹配、`upper_edge_offsets` 首非 0/非单调/超 `M`/末不匹配、上层边指向非上层节点或层级低于当前层的节点、`entry` 与 `max_level` 不匹配、空图却有边或上层节点）全部返回 `None` 不 panic；
   - 全量 `cargo test --workspace`（默认、`--features fault-injection`、`--features filter-parallel-test`）与 `tests/python`、`tests/compaction`、`tests/storage_interop`、`tests/differential` 全通过。

### 2. 变异检查（实现后逐项验证测试能抓住）

1. 在 `partitions.rs::replace_sources` 中用新 `rank` 替代 `old_ranks` 计算 `old_winners`，验证跨源同 `_seq` 平局用例立刻失败；
2. 在 `compaction.rs::prepare` 中将 B1 流式切片常量改为非 `4096` 倍数（如 `5000`），验证逐字节 Parquet 等价测试立刻失败；
3. 在 `hnsw.rs` `Scratch::reset` 中去掉 `epoch == 0` 的 `tags.fill(0)`，验证 300 轮绕回用例立刻失败；
4. 在 `hnsw.rs` `Graph::is_well_formed` 中去掉上层边目标 `level(n) >= layer` 检查或 `upper_nodes` 严格升序检查，验证畸形文件单测立刻失败；
5. 在 `hnsw.rs` `relinked` 中去掉已有邻居距离缓存或破坏顺序重选，验证 `BuilderGraph` 固定摘要立刻失败。

### 3. 性能与内存验收关口（16 核绑核 Linux 服务器，多轮交替配对）

以实施前最新的 `main`（含 `pymilvus 2.6.19` / `3.0.5` 升级基线）为 `base`、本分支为 `new`，同机交替配对测量：

1. **关口 1（16 桶 partition key 百万行写入峰值，3–5 轮交替）**：
   - `new` 的 `VmHWM` 中位数降至 **`≤ 950 MiB`**（较 `base` ~1102 MiB 净降 ≥ 150 MiB，区间完全不重叠）；稳态 RSS、写入耗时与重开耗时不退化。
2. **关口 2（默认集合百万行写入峰值，3–5 轮交替）**：
   - `new` 的 `VmHWM` 中位数维持在 ~911 MiB 水平，相对 `base` 零退化，写入耗时零退化。
3. **关口 3（百万行反复写删 20 周期，3 轮交替）**：
   - compaction 流式错峰后，峰值 `VmHWM` 持平或进一步下降，每周期耗时不退化。
4. **关口 4（HNSW `benchmarks/hnsw/bench.py` 10 万与 100 万行 `hard` / `uniform`，3 轮交替）**：
   - 100 万行 `hard` / `uniform` `ready_s` 显著下降（预期快 ~18%–25%）；
   - `during_build_nq1` p50 / p99 不超过 [0041](0041-hnsw.md) 关口（不相对基线翻倍）；
   - 100 万行 `hard` `recall@10 ≥ 0.95`，且与 `base` 在同一图边集下结果一致；
   - `nq1`、`nq100`、8 客户端 QPS 持平或提升；
   - 100 万行 `rss_ready_mb` 与 `reopen_rss_mb` 明显下降（`reopen` 净降 ~45 MiB，`rss_ready` 净降 ≥ 80 MiB），`.hnsw.mlrs` 文件总大小净降 ~32%。
5. **关口 5（`2.5.1` 内存口径对照归档）**：
   - 将同机 25 万行不同 schema（`id+vec` 与 `id+vec+cat+tag`）与批大小（1000 / 10000）的 `2.5.1` 实测表写入验收记录，并据此更新 [兼容性说明](../compatibility.md#已知限制)。

## 残余风险与不处理边界

- **macOS 系统分配器缓存**：`allocator::release_free_memory()` 仅在 Linux glibc 上调用 `malloc_trim(0)`；macOS 上 `MallocLargeCache` 行为仍受系统分配器控制，但消除 +131.7 MiB 分区发布临时分配与 -46 MB CSR 图压缩在 macOS 上同样直接减少真实分配量与物理驻留。
- **不引入 FMA 或放弃建图确定性**：与 `faiss` 单线程/多线程仍可能保留小幅差异（尤其 FMA 优势与跨段锁无关插入），但 8 线程下在门槛夹具上原型已追平甚至略快于 `faiss` 同线程数，且守住了跨平台逐位确定性合同。
- **HNSW 索引参数范围、AUTOINDEX 策略、走图门槛与距离预算**：维持 [0041](0041-hnsw.md) 不变。
