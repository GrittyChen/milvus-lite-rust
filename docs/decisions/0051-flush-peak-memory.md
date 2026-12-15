# 0051：消除活跃代双份存储与 Flush 整代物化峰值

- 状态：已实现并完成同机 10 轮验收（参照实现 `dc96228`）；验收结果见 [0051 性能对照与验收](../testing/0051-flush-peak-memory-performance.md)。
- 日期：2026-12-15。
- 依据：[0001 重构基线选择](0001-refactor-baseline.md)、[0002 数据目录互通](0002-data-dir-compat.md)、[0007 M2 存储引擎](0007-m2-storage-engine.md)、[0017 分区](0017-partitions.md)、[0018 JSON 写入规范化](0018-json-write-normalization.md)、[0038 nullable 稠密向量](0038-nullable-dense-vectors.md)、[0047 块粒度统一与同源向量连续存放](0047-chunk-granularity.md)、[分配器保留内存](../testing/allocator-retention.md)、[Parquet 行组上限与写入峰值](../testing/parquet-row-group-memory.md)。

## 问题与实测定位

百万行写入场景下，本实现的稳态服务端内存（Linux 约 737–762 MiB）已明显低于官方 2.5.1（约 946 MiB），但**写入期间的服务端进程内存峰值（`VmHWM`）仍显著高于 2.5.1**，是目前全项目基础指标中最后一项落后的硬伤。

2026-12-15 在原生 x86_64 服务器容器（16 核 AMD EPYC 7702，glibc 2.28）上以 `f5faaae` 与 `2.5.1` 同口径复测（100 万行、128 维 FLAT L2、每批 1000 行写入，与 [benchmarks/baseline](../../benchmarks/baseline/README.md) 的 `memory` 阶段相同），服务端进程每 5 万行采样的轨迹如下（MiB）：

| 阶段 | `f5faaae` `VmRSS` / `VmHWM` | `2.5.1` `VmRSS` / `VmHWM` | 观察 |
| --- | --- | --- | --- |
| 写入至 20 万行（尚未自动 flush） | 309.8 / 309.8 | 208.2 / 208.2 | 本实现每 5 万行涨约 53 MiB（约为单份数据 27 MiB 的 **2 倍**） |
| 第 1 次自动 flush 后（25 万行，`pq=1`） | 253.4 / **715.4** | 229.6 / 229.6 | flush 后 RSS 回落至 253 MiB，但 flush 瞬时冲高至 715.4 MiB（**+462 MiB**） |
| 写入至 95 万行（3 个已提交段 + 20 万活跃行） | **896.9** / 1003.3 | 659.2 / 660.7 | 活跃代双份驻留使 flush 前 RSS 已达 896.9 MiB |
| 第 4 次自动 flush 后（100 万行，`pq=4`） | 796.8 / **1210.4** | 700.0 / 702.9 | flush 瞬时再叠 +313 MiB，全局峰值 `VmHWM` 达 **1210.4 MiB** |
| 显式 flush + 首次检索后（稳态） | **762.2** / 1210.4 | **945.7** / **945.7** | 稳态低 183.5 MiB，但写入峰值高 **+264.7 MiB** |
| 关闭重开 load + 首次检索后 | **736.8** / **819.6** | 947.0 / 948.1 | 重开 RSS 低 210.2 MiB，写入耗时 43.85 s 对 63.26 s |

代码审计定位出两块完全独立、可逐一消除的大块内存冗余：

1. **冗余 1：活跃代在 `MemTable` 与 `Collection.chunks` 中双份驻留（约 +140–160 MiB）**
   - 每次写入（[`runtime.rs`](../../crates/core/src/storage/runtime.rs) `append_normalized_partition` 与 [`partition_key.rs`](../../crates/core/src/collection/partition_key.rs)）将一份 `DecodedData` 交给 `MemTable.batches`，紧接着 `Collection::publish_insert` 将同一批数据放进 `Collection.chunks`，随后双方**各自独立调用 `merge_tail`**。
   - 虽然 [0047](0047-chunk-granularity.md) 第 1b 步引入了 `FloatBuf`（`Arc<Vec<f32>>`），但合并第 2 批时 `FloatBuf` 强引用计数为 2，`MemTable::merge_tail` 与 `Collection::merge_tail` 均触发写时复制，各自重新分配一整段全新的向量与标量缓冲区。
   - 结果 128 MiB 预算的活跃代写满时，内存中实际同时存在两份完整的活跃代数据（约 256 MiB），并且每次尾合并都白做了一遍整列拷贝。此外，[`memtable.rs`](../../crates/core/src/storage/memtable.rs) 的 `active` 使用 `HashMap<Pk, Entry>`（`Pk` 32 字节、`Entry` 48 字节），25 万行额外占用约 23 MiB；[`collection.rs`](../../crates/core/src/collection.rs) `from_recovered` 恢复活跃 WAL 时也对 `MemTable` 的 `Arc<DecodedData>` 整批 `.clone()` 了全部标量与 `meta`。
2. **冗余 2：`flush_one` / `flush_one_partitioned` 的整代 `RecordBatch` 物化、Arrow 往返解码与峰值重叠（约 +260–340 MiB）**
   - 当前 [`memtable.rs`](../../crates/core/src/storage/memtable.rs) `materialize_with` / `materialize_partitions` 先用未预留容量的 `Vec` 逐行 `push_row` 拼出整代 `columns`（约 130 MiB，扩容瞬时更高），在其存活期间调用 `arrow_data::data_batch` 构造整张约 130 MiB 的 `RecordBatch`；
   - 紧接着 [`runtime.rs`](../../crates/core/src/storage/runtime.rs) `flush_one` / `flush_one_partitioned` 立刻对整张 `RecordBatch` 调用 `decode_pieces` 再解码出一份约 130 MiB 的 `Vec<Piece>`；
   - 随后 [`flush.rs`](../../crates/core/src/storage/flush.rs) 在 `FrozenMemTable`、`RecordBatch`、`Vec<Piece>` 三者**全部同时存活**的情况下调用 `parquet_file::write_new`，再叠加 Parquet 行组编码缓冲（`ROW_GROUP_BYTES = 32 MiB`，含压缩与编码临时区约 45–65 MiB）。
   - 同时 [`collection.rs`](../../crates/core/src/collection.rs) `publish_generation` 中的 `refs` 未按行数预留，在 `FrozenGeneration` 与 `Vec<Piece>` 同时存活时追加 25 万个 `(Pk, RowRef)` 会触发多次倍增扩容。

## 设计目标与硬约束

1. **核心目标**：百万行自动 flush 写入期间的服务端进程峰值 `VmHWM` 降至接近或低于同机 `2.5.1`（目标 `≤ 945 MiB`，较基线 `1210 MiB` 净降 ≥ 250 MiB），同时稳态 RSS、写入吞吐、检索/过滤延迟零退化（预期写入吞吐小幅提升）。
2. **零磁盘格式变更**：
   - 不改变 `schema.json`、Arrow IPC WAL、Parquet 文件（行组上限 `65536` 行 / `32 MiB`、切片 `4096` 行、SNAPPY 压缩）与 manifest format 2；
   - 新流式 flush 写出的 data / delta Parquet 文件在所有构建（含 `--features filter-parallel-test`）下须与旧 `materialize` + `write_new` **逐字节完全一致**（写盘切片使用独立于 `CHUNK_ROWS` 的固定常量 `FLUSH_WRITE_ROWS = 2 * WRITE_SLICE_ROWS = 8192`，保证每片均为 `WRITE_SLICE_ROWS` 的整数倍）。
3. **严格保持存储与并发不变量**：
   - 严守 [0007](0007-m2-storage-engine.md) 锁序与提交点边界：所有确定性校验必须在第一个破坏性副作用（`sync_and_close_wal`、`prepare_flush`、`output_name` 删孤儿、`SegmentWriter::create`）之前完成；所有 Parquet 写盘与 `Vec<Piece>` 内存分配（包括 `SourceVectors::reserve` 的 OOM 检查）**必须在 `fs_commit::commit_manifest` 之前完成**，保证提交点前失败可完整重试、绝不在提交点后因分配失败 poison collection；`AfterReplace`（含目录同步失败、`AfterReplace` panic、`WalCleanup` 失败）必须完整保留并交回已构建的 `Vec<Piece>` 以完成内存发布；
   - 严守 [0047](0047-chunk-granularity.md) 第 1b 步不变量：已提交源仍按 `CHUNK_ROWS` 切块，同源向量与范数连续存放、块持 `FloatBuf` 视图，HNSW TLB 局部性不变；
   - 严守 [0015](0015-nullable-defaults-and-array.md) ARRAY 子字段名诊断语义（`element_name = "element"`）、[0038](0038-nullable-dense-vectors.md) 空向量语义、[0018](0018-json-write-normalization.md) JSON 写入规范化语义与 `$meta` 严格 JSON 校验/规范化语义：磁盘 Parquet 与内存 `Piece` 在空值占位、JSON 字节、`$meta` 与 `ArrayData` 行为上保持 100% 逐位等价；
   - 在大批（数据总行数 `≥ FLUSH_WRITE_ROWS` 即 8192 行）流式 flush 的阶段 B1 释放 `ArrowWriter` 之后、阶段 B2 申请 `SourceVectors` 之前，于 Linux glibc 上调用既有 `allocator::release_free_memory()` 交还编码阶段残留的空闲堆页（小 flush 跳过；常规路径位于 `Collection` 状态读写锁之外，清空路径 `Db::flush_locked` 复用同一路径），避免 B1 空闲堆与 B2 `mmap` 向量缓冲叠加。

---

## 核心方案

### 支柱 1：活跃代零重复存储与 `MemTable` 元数据瘦身

#### 1.1 `ChunkData` 共享不可变 `Arc<DecodedData>`

将 [`ChunkData`](../../crates/core/src/collection.rs) 中的 `columns`、`meta`、`seqs` 收拢为共享字段 `pub(crate) decoded: Arc<DecodedData>`，并为 `ChunkData` 实现 `Deref<Target = DecodedData>`：

```rust
#[derive(Debug, Clone)]
pub(crate) struct ChunkData {
    pub(crate) decoded: Arc<DecodedData>,
    pub(crate) norms: FloatBuf,
    orders: Vec<u64>,
    sparse: SparseCache,
    pub(crate) graphs: GraphCache,
    pub(crate) json_safe: JsonSafeCache,
}
```

- `Chunk` 已有 `Deref<Target = ChunkData>`，经两级零开销解引用后全仓读取 `chunk.columns` / `chunk.seqs` / `chunk.meta` 的语义不变；热循环均在循环外取列切片。
- `ChunkData::clone` 仍自动重建 `SparseCache`、`GraphCache` 与全 `0` 的 `JsonSafeCache`（[0050](0050-filter-closure.md) 合并失效不变量不变）。
- `Collection::from_recovered` 恢复活跃 WAL 块时，直接 `Arc::clone(batch)` 共享 `MemTable` 的只读 `Arc<DecodedData>`，不再整批 `.clone()` 标量列与 `meta`，且跳过 `self.merge_tail()`（恢复阶段 `active_memtable` 已完成 `MemTable::merge_tail`，避免与 `MemTable` 块边界脱节）。

#### 1.2 持久化写入单次尾合并、零重复复制

- **单次构造 `DecodedData` 与受控规范化类型（严守 0018 边界 1–2）**：
  - 在 [`arrow_data.rs`](../../crates/core/src/storage/arrow_data.rs) 中提供仅能由 `normalize_data_json` 产出的 crate 私有所有权载体（如 `NormalizedDecoded`，消费 `NormalizedColumns` 与 `seqs`/`meta` 封装已规范化的 `DecodedData`），不接受外部任意布尔标志。
  - 常规写入（[`collection.rs`](../../crates/core/src/collection.rs) `insert_columns`）：校验与 `normalize_data_json`、按本次新行调用 `has_null_dense_vector` 判定之后，直接将 `columns`、`meta`、`seqs` 移入 `NormalizedDecoded` 交给 [`PersistentCollection::append_normalized_partition`](../../crates/core/src/storage/runtime.rs)（不再多克隆一份 `columns` / `meta` / `seqs`），写完 WAL 后在 `publish_insert_shared` 中按需触发 `emit_null_vector_warning`。
  - partition key 写入（[`partition_key.rs`](../../crates/core/src/collection/partition_key.rs)）：每个 `PreparedBucket` 只持有一份 `DecodedData`（持久化路径包装为 `NormalizedDecoded`），P3 校验直接读取该字段；持久化路径将其移入 `append_normalized_prepared_partition`，内存集合路径将其包装为 `Arc::new(decoded)` 交给 `publish_insert`。
  - 公开的 `PersistentCollection::append` / `append_partition` 保持原签名与非规范化语义，仍经 `apply_partition_data` 将 `MemTable.json_normalized` 粘性置为 `false`，绝不信任外部未规范化 JSON 文本。
- **单次 `merge_tail` 并返回共享批**：
  - `MemTable::apply_partition_data`（以及仅接收 `NormalizedDecoded` 的内部入口 `apply_normalized_partition_data`）推入 `Arc::new(decoded)` 后执行 `MemTable::merge_tail`，返回：
    ```rust
    pub(crate) struct AppliedBatch {
        pub(crate) batch: Arc<DecodedData>,
        /// 本次尾合并吞并的「已有」尾块数量（0 表示未发生合并，k > 0 表示将原最后 k 个批与本批合为 batch）。
        pub(crate) merged_tail: usize,
    }
    ```
  - `MemTable::merge_tail` 优化：只扫描右块对应区间 `a..merged.seqs.len()` 的主键（前 `0..a` 本就位于 `left`，无需重复提取和哈希查找），将 `entry.batch == right` 更新为 `(left, entry.row + a)`；合并过程中若提前失败，原 `self.batches` 与 `self.active` 不受破坏。
- **`Collection::publish_insert_shared` 复用共享批**：
  - 内存集合（`self.persistent.is_none()`）仍沿用 `publish_insert` + `Collection::merge_tail()`。
  - `has_null_dense_vector` / `emit_null_vector_warning` 仅对本次新写入的 `n` 行判定（在移交 `decoded` 之前检查），不因与历史恢复 WAL 块合并而误触发。
  - 持久化集合拿到 `AppliedBatch { batch, merged_tail }` 后：
    - 当 `merged_tail == 0`：用 `Arc::clone(&batch)` 构造新 `Chunk` 插入 `self.chunks`，**零数据复制**，不再调用 `Collection::merge_tail()`。
    - 当 `merged_tail > 0`：并发 flush 发布（`publish_generation` / `publish_partitioned_generation`）与后台 compaction（`publish_compaction`）均可能在 `self.chunks` 全局末尾追加 `generation == 0` 的已提交块，因此必须**按 `source` 过滤**取该活跃源末尾 `merged_tail` 个块：`self.chunks.iter().rev().filter(|(_, c)| c.source == source).take(merged_tail)`（反转回升序后校验 `generation`、首尾行号紧邻至本次 `row_start` 且总行数 + `n == batch.seqs.len()`）：
      1. 保留最左旧尾块的 `left_id`（`read_snapshot`、`publish_generation` 与 `publish_partitioned_generation` 均按 `source` 分组并按 `chunk_id` 升序遍历，原地替换 `left_id` 并移除右侧 `merged_tail - 1` 个同源块完全保持该源 `chunk_id` 与 `row_start` 升序）；
      2. 对新来的 `n` 行（位于 `batch` 的 `base..base + n`，其中 `base = batch.seqs.len() - n`）维护独立 `new_live`（初始全 `true`），逐行执行与原 `publish_insert` 等价的 `order` 继承/分配、`pk_index` 更新与失效位清除：**以 `old.chunk == left_id && old.row >= base` 精确区分同批重复主键**（清除 `new_live[old.row - base]`），其余全部情况（含覆盖 `left_id` 原有旧行 `old.chunk == left_id && old.row < base`、覆盖右侧旧尾块或更早块）均调用 `self.clear_live(old)`；
      3. 将这 `merged_tail` 个旧尾块与新 `n` 行的 `norms`、`orders`、`live` 依次拼接，以同一个 `Arc::clone(&batch)` 构造合并后的 `Chunk`（`json_safe` / `sparse` / `graphs` 全新初始化）；
      4. 遍历被吞并的右侧 `merged_tail - 1` 个旧尾块中仍存活的行（`live == true`），将 `pk_index` 中指向 `(old_id, row)` 的 `RowRef` 重映射为 `(left_id, offset + row)`；
      5. 移除右侧 `merged_tail - 1` 个旧尾块，以合并块替换 `left_id`。
    - 防御性回退（仅当异常或测试人为破坏块对齐导致上述校验不满足时）：仅从 `batch` 末尾切片 `base..base + n` 复制本次新行构造 `DecodedData` 走常规 `publish_insert`，绝不将已合并的整批 `batch` 重复插入。
  - 效果：整个活跃代（无论 128 维还是高维 / 窄行 / JSON / ARRAY / 稀疏，含并发 flush 与 compaction 交错场景）在内存中仅存 **1 份**，且每次写入消除整套 `Collection::merge_tail` 的列拷贝；旧合并前小块的 `Arc<DecodedData>` 在替换后立即归零释放（有在途读快照时随快照自然释放）。

#### 1.3 `MemTable` 内部元数据紧凑化与 JSON 规范化标记

- `MemTable.active` 由 `HashMap<Pk, Entry>` 改为已有的 [`PkMap<Entry>`](../../crates/core/src/data.rs)（`Int64` 主键由 32 字节降至 8 字节），为 `PkMap` 补充只读 `values()` 迭代方法。
- `Entry` 的索引字段紧凑为 `u32`（`seq: u64`, `position: u64`, `partition: u32`, `batch: u32`, `row: u32`, `global_row: u32`，共 32 字节，原 48 字节）。在 `apply_partition_data` 更新 `visibility.extend_source` 之前同时校验 `u32::try_from(new_len)` 与 `u32::try_from(self.batches.len())`（覆盖重复空批导致 `batches.len()` 增长而不增加 `physical_rows` 的场景），在 `merge_tail` 更新 `entry.row` 前校验 `u32::try_from(merged.seqs.len())`，溢出均返回 `MemTableError::PositionExhausted`。25 万行活跃代 `active` 表约减少 10–12 MiB。
- `MemTable` 增加粘性标志 `json_normalized: bool`（初始 `true`）：仅经 `NormalizedDecoded` 进入的内部入口 `apply_normalized_partition_data` 保持当前值（已为 `false` 时绝不翻回 `true`）；公开的 `apply_data` / `apply_partition_data`（含 `PersistentCollection::append` / `append_partition` 与 WAL 恢复）一律将其置为 `false`。用于支柱 2 判断是否可跳过冗余 JSON 二次解析，同时对来自 3.x WAL 或公开存储入口的未规范 JSON 严格执行规范化校验（[0018](0018-json-write-normalization.md)）。

---

### 支柱 2：流式错峰 Flush 与直接构建 `Vec<Piece>`

彻底重构 [`runtime::flush_one`](../../crates/core/src/storage/runtime.rs) 与 `flush_one_partitioned` 及其在 [`flush.rs`](../../crates/core/src/storage/flush.rs) / [`memtable.rs`](../../crates/core/src/storage/memtable.rs) 中的支撑原语（保留原有公开的 `FrozenMemTable::materialize`、`materialize_partitions` 与 `flush::flush_generation` 以保持既有 API 与单测兼容，生产 flush 全面改走流式路径）：

#### 2.1 步骤 A：轻量规划 `FlushPlan` 与全量确定性前置校验（零行数据复制）

新增 `FrozenMemTable::plan(&self, schema)` 与 `FrozenMemTable::plan_partitions(&self, schema, known)`：

- **在任何破坏性副作用（`BEFORE_COMMIT_PAUSE`、`sync_and_close_wal`、`prepare_flush`、`output_name` 删孤儿、`SegmentWriter::create`）之前完成全部确定性校验**：
  - 非分区路径拒绝非 `_default` 分区的活跃行或 tombstone；
  - 分区路径校验 `known` 含 `0` 且无重复，校验每条活跃行与显式 tombstone 均属于 `known`；
  - 逐行核对 `live_at_freeze.is_live(self.source, entry.global_row)`（缺失报 `MissingFrozenRow`）；
  - 存在数据行时提前构建并校验 `arrow_data::data_schema(schema)`，存在删除行时提前校验 `arrow_data::delta_schema(schema)` 及每条 tombstone 主键变体与 `schema` 主键类型一致；
  - 开启 `$meta` 时提前校验每条选中行对应 `batch.meta` 存在（缺失报 `Meta`），并无分配递归检查 `$meta` 不含会经 `pyjson::dumps` 写出 `"Infinity"`/`"-Infinity"` 的非有限浮点（失败返回 `InvalidMeta` / `BeforeReplace`，防止任何 Parquet 落盘或写出无法重开的目录）；
  - 当 `!memtable.json_normalized` 时，对 `DataType::Json` 列的全部选中行（**含被 validity 掩码遮住的空行**，对齐 `arrow_data.rs` 既有用例）做零整批分配的 JSON 语法与非有限浮点预检（正常 Rust 写入路径 `json_normalized == true` 时跳过，零额外开销）；
- 按 `entry.position` 排序，产出：
  - `mapping: Vec<Option<usize>>`（或分区版 `Vec<Option<(u32, usize)>>`）；
  - 每个有数据分区的紧凑行索引 `entries: Vec<PlannedRow>`（`batch: u32, row: u32, seq: u64`，仅 16 字节/行，25 万行仅 4 MiB）与在**全部 `entries` 上扫描算出的** `data_range: Option<(u64, u64)>`（覆盖写入继承旧 `position` 但带更大 `seq`，不可仅取首末行）；
  - 每个有删除分区的有序 tombstones（分区版保持「先显式目标排序、再追加 `_all` 排序」的 3.x 顺序）与在**全部 `tombstones` 上扫描算出的** `delta_range: Option<(u64, u64)>`。
- 随后按原有精确位置执行 `BEFORE_COMMIT_PAUSE` 与 `generation.sync_and_close_wal(dir)`；分区 flush 在没有任何有数据/有删除分区时保留向 `_default` 补空计划的逻辑以推进 `active_wal_number` 与 `version`。

#### 2.2 步骤 B1：按固定 `FLUSH_WRITE_ROWS = 8192` 流式编码写 Parquet（写完立即释放 `ArrowWriter`）

在 [`flush.rs`](../../crates/core/src/storage/flush.rs) 新增内部流式提交原语 `flush_partitions_streamed`（复用与 `flush_partitions_generation` 相同的 `catch_unwind`、`BeforeReplace`/`AfterReplace`/`WalCleanup` 分类、`panic_at_flush_boundary`、`collect_wal`、`snapshot::load_pins`、`prepare_flush`、`sync_inherited`、`output_name` 与 `commit_manifest`）：

- **写盘切片常量解耦**：定义固定常量 `const FLUSH_WRITE_ROWS: usize = 2 * parquet_file::WRITE_SLICE_ROWS;`（所有构建下恒为 `8192`，附编译期断言 `FLUSH_WRITE_ROWS.is_multiple_of(parquet_file::WRITE_SLICE_ROWS)`），与 `#[cfg(feature = "filter-parallel-test")]` 下缩小为 `8` 的读块常量 `CHUNK_ROWS` 解耦，确保隔离测试构建下写出的 Parquet 文件同样与 `write_new` 逐字节一致。
- **校验阶段**：核对 `next_wal`、分区注册、`data_range`/`delta_range` 不超过 `frozen_max_seq`、非空 flush 存在 WAL、加载 pins、`partition_paths::prepare_flush`（目录校验与创建）、`sync_inherited`。
- **流式写 Data Parquet**：
  - 对每个有数据的分区经 `output_name` 分配文件名（清理同名未钉住孤儿，避让侧车与已引用名），打开 `parquet_file::SegmentWriter::create(&path, Arc::new(arrow_data::data_schema(schema)?))`；
  - 按 `entries.chunks(FLUSH_WRITE_ROWS)`（每片至多 8192 行，128 维仅约 4 MiB）：
    - 直接从 `FrozenMemTable.batches` 抽取这 1 片（最多 8192 行），按精确容量构造局部列与 `meta`，经 `FrozenMemTable::encode_data_slice` 调用 `arrow_data::data_batch_for_flush`（按 `json_normalized` 在内部选择 `JsonEncoding::Normalized` 或 `JsonEncoding::Canonicalize`）构造小 `RecordBatch`；
    - 喂给 `writer.write(&batch)`（内部每片切成 2 个 `4096` 行子片交给 `ArrowWriter`，与整批 `write_new` 的切片序列完全一致，**Parquet 文件逐字节相同**）；
    - 本次循环结束立即 `drop(batch)` 释放 4 MiB 临时内存；
  - 调用 `writer.finish()` 完成 Parquet 收尾并 `fsync`，**立即释放整个 `ArrowWriter` 与行组编码缓冲（约 45–65 MiB）**。
- **流式写 Delta Parquet**：
  - 对每个有删除的分区按 `tombstones.chunks(FLUSH_WRITE_ROWS)` 通过 `SegmentWriter` 逐片写出 delta Parquet 并 `finish()` 释放，消除大批删除时的整批 delta `RecordBatch` 峰值，同样逐字节一致。
- 每个分区调用 `fs_commit::sync_dir(&data_dir)` 与 `fs_commit::sync_dir(&delta_dir)`。
- **峰值账**：阶段 B1 执行时 `Vec<Piece>` 尚未分配，峰值增量仅约 `4 MiB（单片）+ 45–65 MiB（Parquet 缓冲）≈ 50–70 MiB`。

#### 2.3 步骤 B2：在 `commit_manifest` 之前直接从 `FrozenMemTable` 构造 `Vec<Piece>`（零 Arrow 往返、零扩容）

Parquet 写盘结束且 `ArrowWriter` 全部释放后、**在 `fs_commit::commit_manifest` 原子提交点之前**，`flush_partitions_streamed` 调用泛型回调 `build_pieces: impl FnOnce() -> Result<T, String>` 直接从 `FrozenMemTable` 与 `PlannedRow` 构建各分区的 `Vec<Piece>`，并将产物存入位于 `catch_unwind` 外侧的 `let mut built: Option<T> = None;`（与 `committed` 并列）：

- **同源连续向量精确预留（0047 第 1b 步）**：
  - 调用 `SourceVectors::reserve(schema, entries.len())` 一次性 `try_reserve_exact` 整源向量缓冲（零扩容；若 OOM，返回 `CommitPhase::BeforeReplace` 错误，**不替换 manifest、不 poison collection**）。
- **逐块构造 `DecodedData`（每块至多 `CHUNK_ROWS` 行，保持隔离构建对小块读布局的覆盖）**：
  - 标量/字符串/JSON/数组/稀疏列均按 `rows.len()` 精确预留容量（新增 `ColumnData::with_capacity(field, rows)`，仅在标量等非向量列按块长预留，避免 `push_row` 扩容）；
  - `FloatVector` 列不经 `push_row`，仿照 [`compaction.rs`](../../crates/core/src/storage/compaction.rs#L326-L368) 直接从 `src` 拷贝切片到 `sink.field(k)`，空行写入 `dim` 个 `0.0`（守住 [0038](0038-nullable-dense-vectors.md) 空行填零不变量），并收集 `valid[k]`；仅当本块确有空行时包装为 `ColumnData::Nullable`，与 `decode_column` 100% 一致；
  - **非向量列的空行值槽与格式归一化（与 `decode_batch(..., has_partition = false, ...)` 逐位等价）**：
    - 遇到 `src.is_null(row)` 时，按 `decode_column` 同口径写入规范占位（`Json` 写 `b"null"`、`VarChar`/`Geometry` 写 `""`、`SparseFloatVector` 写 `&[]`、数值写零、`Array` 写空元素段）；对于非空 `Array` 行内的**空子元素**，同样按 `decode_column` 写入规范零值（`""` / `0` / `false` / `0.0`），避免来自测试或异常 WAL 的脏占位与解码结果出现任何差异；
    - `DataType::Json` 非空行：若 `memtable.json_normalized` 为 `true` 直接拷贝字节；若为 `false`，调用与 `json_strings` 共用的规范化函数，确保内存 `Piece` 与刚写入 Parquet 的字节逐位一致；
    - `DataType::Array`：拷贝完成后统一将 `element_name` 设为 `"element".into()`（对齐 `arrow_data.rs` `decode_batch` 的 `!has_partition` 分支与 PyArrow 15/25 Parquet compliant nested type 子字段名，保持 [0015](0015-nullable-defaults-and-array.md) 过滤诊断文本与重开恢复一致）；
    - `$meta`：逐行经 `arrow_data::canonicalize_meta_map`（`pyjson::dumps` → `json_text::value_str`）规范化每行 `Map<String, Value>`（逐行处理无整批临时开销），确保嵌套键排序与 `arbitrary_precision` 数字文本格式（如 `1E2` → `100.0`、`-0` → `0`、`1e-999` → `0.0`）与旧路径 `data_batch` + `decode_pieces` 逐位一致；
- **整源范数冻结**：全部块拼装完毕后调用 `sink.freeze(None, parts.iter_mut())`，算出整源连续 `norms` 并切片为各块的 `FloatBuf` 视图。
- **阶段 B3（原子提交与发布，`AfterReplace` 必交回 `built`）**：执行 `fs_commit::commit_manifest`、`panic_at_flush_boundary(AfterReplace)`、`cleanup_wal`；无论成功还是发生 `CommitPhase::AfterReplace` 错误/panic（目录同步失败、`AfterReplace` panic、`WalCleanup` 失败），`flush_partitions_streamed` 均从 `catch_unwind` 外侧的 `built` 取出已构建的 `T` 随已提交 manifest 一并交回 `runtime::flush_one` / `flush_one_partitioned` 组装 `FlushOutcome` 交给 `publish_flushed`，绝不丢失读视图或误 poison collection。同时在 [`collection.rs`](../../crates/core/src/collection.rs) `publish_generation` 中将 `refs` 改为 `Vec::with_capacity(rows)` 消除发布锁内的倍增扩容。

#### 2.4 内存峰值算账（100 万行、128 维 FLAT、4 次自动 flush）

| 阶段 | 改前 `f5faaae`（估算 / 实测） | 改后 0051 预期 |
| --- | --- | --- |
| 第 4 次 flush 前（75 万已提交 + 25 万活跃） | ~920 MiB（活跃代双份驻留） | **~755–765 MiB**（活跃代单份共享 + `PkMap`/紧凑 `Entry`） |
| 阶段 B1：流式写 Parquet（无 `pieces`） | 整代 `columns` + `RecordBatch` + `pieces` + writer 同时叠加 → **1210.4 MiB** | `~760 + 55–70` ≈ **~815–835 MiB**（写完即释放 writer） |
| 阶段 B2：直接构造第 4 代 `Vec<Piece>`（无 Arrow / writer） | （与上步重叠） | `~760 + 130` ≈ **~885–900 MiB** |
| 第 4 次 flush 结束 + 维护 trim（稳态） | 762.2 MiB | **~740–762 MiB**（不变或略低） |
| **同机 `2.5.1` 基准参照** | `VmHWM` **945.7 MiB** | 预期 **低于 `2.5.1`（净降 ~300 MiB）** |

> 实测（`7ac206f`）确认了上述预判：第 4 次 flush 阶段 B1 写完 Parquet 释放 `ArrowWriter` 后，Linux glibc 堆保留 163–204 MiB 空闲页未归还系统，紧接着阶段 B2 `mmap` 申请 118 MiB `SourceVectors` 使峰值在 918–948 MiB 波动。因此最终实现（`0b1afcc`）在 `flush_one` / `flush_one_partitioned` 的 `build_pieces` 闭包开头，仅当本次数据总行数 `≥ FLUSH_WRITE_ROWS`（8192）时调用一次既有 `allocator::release_free_memory()`（常规 `Db::flush_handle_with` 不持 `Collection` 状态读写锁，`Db::truncate_collection -> flush_locked` 复用同一路径），将 10 轮 `VmHWM` 收敛至 `910.2–914.3 MiB`（中位数 `911.3 MiB`，低于同机 `2.5.1` 的 `936.8 MiB`）。

---

## 正确性测试、变异检查与验收方案

### 1. 单元、集成与故障注入测试

1. **支柱 1（活跃代共享与单次尾合并）**：
   - `collection.rs`：
     - 验证连续多次写入触发 `merge_tail`（1 级与多级级联如 `1k+1k+2k+4k`）后，活跃 `ChunkData.decoded` 与 `MemTable.read_batches()` 满足 `Arc::ptr_eq`；
     - 验证并发 flush 发布与后台 compaction 发布在 `self.chunks` 全局末尾追加已提交块后，继续向活跃代连续写入触发尾合并仍满足 `Arc::ptr_eq`（按 `source` 过滤匹配）；
     - 验证合并发生后，被吞并旧块的 `Weak<DecodedData>` 在 `publish_insert_shared` 返回后立即失效（`upgrade().is_none()`），证明无残留引用泄漏；
     - 验证「同批既覆盖 `left_id` 原有旧行又含同批重复主键」、跨尾块主键覆盖、覆盖更早同代块、覆盖已提交块、删除后重新写入、upsert partial update、partition key 多桶混合写入下，`pk_index`、`orders`、`live`、`JsonSafeCache` 失效（[0050](0050-filter-closure.md)）与 `SparseCache` 重建（[0048](0048-memtable-sparse-cache.md)）全部正确；
     - 更新并强化 `recovered_segments_move_buffers_into_read_blocks_while_wal_keeps_its_batch`：断言 `from_recovered` 后活跃 WAL 读块与 `MemTable` 共享同一不可变 `Arc<DecodedData>` 且原 `MemTable` 批未被篡改；
   - `memtable.rs` / `runtime.rs`：`PkMap<Entry>` 与紧凑 `u32` `Entry` 的覆盖/删除/重复主键/`merge_tail` 只扫右块边界测试；验证经 `PersistentCollection::append` / `append_partition` 写入未规范 JSON 后 `json_normalized == false`，flush 时正常规范化并拒绝非法 JSON。
2. **支柱 2（流式错峰 Flush 与直接构建 `Vec<Piece>`）**：
   - **逐字节与逐字段等价测试（核心防线，默认构建与 `--features fault-injection,filter-parallel-test` 均无条件通过）**：覆盖全部字段类型（`BOOL`、`INT8/16/32/64`、`FLOAT`、`DOUBLE`、`VARCHAR`、`TIMESTAMPTZ`、`GEOMETRY`、`JSON` 含非规范输入与 Unicode、`ARRAY` 含各种元素类型、元素 null 脏占位与父 null、`FLOAT_VECTOR` 含多向量与 nullable 空向量 0038、`SPARSE_FLOAT_VECTOR` 含空值、`$meta` 动态字段含乱序嵌套键与 `1E2`/`-0`/`1e-999` 等非规范数字）、跨多 `FLUSH_WRITE_ROWS`（如 20000 行覆盖 `8192 + 8192 + 3616`）、主键覆盖（乱序 `seq` 验证全量 `(min, max)`）、删除与纯删除代、空代、以及显式分区 + partition key 多分区：
     - 断言流式 flush 写出的 data / delta Parquet 文件与旧 `materialize` + `write_new` **逐字节完全相等**；
     - 断言直接构建的 `Vec<Piece>` 与旧 `materialize` + `decode_pieces`（含 `columns`、`validity`、`seqs`、`meta`、`norms`、`FloatBuf` 同源连续性 `same_buffer` / `offset`、`ArrayData.element_name == "element"`、null 行与空子元素值槽）**逐位完全相等**；
     - 断言前置校验与规则 9：从 3.x 风格未规范化 JSON 写入 `MemTable` 后 flush，内存 `Piece` 与重开磁盘读回的 JSON 字节完全一致；注入未规范坏 JSON（含被 validity 掩码遮住的空行、位于第 2 分片的坏行）、`$meta` 含 `1e999`、以及错误主键类型的 tombstone 时，均在 Step A 返回 `BeforeReplace`、manifest 未更新、`data/` 与 `delta/` 下无新建半成品 Parquet 文件、`wal_files` 未被提前关闭且目录可正常重开；
   - **故障注入回归（`--features fault-injection`）**：
     - 全量现有 `concurrency_faults`、`db_persistence`、`read_snapshot`、`tests/compaction` 与 `tests/python` 零回归；
     - 新增 FI 用例覆盖：`PREPARE_PANIC`、`BEFORE_COMMIT_PAUSE` 期间并发读写删、写 Parquet 失败、`CommitPhase::BeforeReplace` panic、以及 `AfterReplace` 全路径（`inject_manifest_dir_sync_failure_once`、`inject_flush_worker_panic_once(AfterReplace)`、`inject_wal_unlink_failure_once`、`inject_wal_unlink_panic_once`），验证 `AfterReplace` 均交回完整 `pieces` 且 `publish_flushed` 正常发布、集合不被 poison。
   - **存储互通**：`tests/storage_interop` 全套（Arrow 15 / 25 / 26）与 `tests/differential`（pymilvus 2.6 / 3.0）全通过。

### 2. 变异检查（实现后逐项验证测试能抓住）

1. 破坏 `publish_insert_shared` 中按 `source` 过滤或被吞并右侧旧尾块的 `pk_index` 重映射；
2. 破坏 `publish_insert_shared` 中 `old.chunk == left_id && old.row >= base` 对同批重复与 `left_id` 原有旧行的区分；
3. 破坏 `MemTable::merge_tail` 中 `a..merged.seqs.len()` 的扫描起点（漏扫被合并右块主键）；
4. 去掉 `build_pieces` 中 `json_normalized == false` 时的 JSON 规范化，或去掉 `$meta` 的非有限浮点前置校验与逐行规范化；
5. 去掉 `build_pieces` 中 nullable 向量空行填 `0.0` 或 `ArrayData.element_name` 归一化为 `"element"`；
6. 将流式写 Parquet 的 `FLUSH_WRITE_ROWS` 改为非 `4096` 倍数（如 `5000`），验证逐字节 Parquet 等价测试立刻失败。

### 3. 性能与内存验收关口（16 核绑核 Linux 服务器，10 轮交替配对）

以 `f5faaae` 为改前基线、`0051` 为改后，与同机 `2.5.1` 同场交替测：

1. **关口 1（主目标：百万行写入自动 flush `VmHWM` 与稳态 RSS，10 轮交替 `base`/`new`/`v2`）**：
   - `new` 的百万行写入+flush `VmHWM` 10 轮中位数降至 **`≤ 945 MiB`**（低于或追平 `2.5.1`），且 10 轮区间与 `base`（~1210 MiB）完全不重叠、净降 ≥ 250 MiB；
   - flush 后稳态 `VmRSS`、重开 `load` 后 `VmRSS` 不高于 `base`；
   - 写入总耗时与重开 `load` 耗时不慢于 `base`（预期写入更快）。
2. **关口 2（10 万行手动 flush `VmHWM`，10 轮交替 `base`/`new`/`v2`）**：
   - 验证中等规模手动 flush 的峰值大幅下降且低于 `2.5.1`。
3. **关口 3（分区集合 / partition key 百万行写入峰值与反复写删 20 周期，3 轮交替 `base`/`new`）**：
   - 分区集合（16 桶 partition key）写入 `VmHWM` 同样显著下降、无功能或吞吐回退；
   - 百万行反复写删（每周期 upsert 5 万、删 1 万、flush，共 20 周期）的峰值与每周期耗时不退化。
4. **关口 4（检索、过滤与 HNSW 无退化核验）**：
   - 100 万行同进程 Flush 后执行 FLAT `nq1` / `nq100`、典型 S1/JSON 过滤与 HNSW 建图检索，确认 `0047` 同源向量连续布局与查询结果摘要逐位一致、延迟无退化。

## 残余风险与不处理边界

- **超大单次 `insert` 请求的 WAL 批峰值**：单次 RPC 传入数十万行时，`wal_batch` 仍按单次请求整体构造；正常客户端每批 1k–10k 行，此项不在本决策范围内。
- **macOS 系统分配器缓存**：macOS 上 `MallocLargeCache` 会缓存已释放大块，但消除活跃代双份存储与整代 `RecordBatch` 后，macOS 峰值 footprint 同样受益于真实分配量减少。
- **HNSW 建图常驻内存与后台建图耗时**：属 HNSW 图索引本身开销，另行规划。
