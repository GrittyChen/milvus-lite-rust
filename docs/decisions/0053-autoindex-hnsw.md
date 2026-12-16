# 0053：AUTOINDEX 启用 HNSW 索引

- 状态：已实现并完成服务器验收（待推送补录远端 CI 与 Compare 运行链接；验收记录：[0053 验收记录](../testing/0053-autoindex-hnsw-acceptance.md)；参照实现 `dc96228`）。
- 日期：2026-12-16。
- 依据：[0002 数据目录互通](0002-data-dir-compat.md)、[0014 索引定义、DropIndex 与过滤表达式](0014-index-definitions-and-filter-expressions.md)、[0041 HNSW 向量索引](0041-hnsw.md)、[0043 版本与兼容承诺](0043-version-and-compatibility-commitments.md)、[0052 多桶分区 Flush 峰值收敛、HNSW 建图检索加速与紧凑 CSR 图格式](0052-hnsw-and-partition-flush.md)。

## 背景与动机

在 `pymilvus` 中，快速建表入口 `MilvusClient.create_collection(collection_name, dimension=...)` 默认创建的向量索引类型就是 `AUTOINDEX`。官方 3.x（`dc96228`，[factory.py](../../references/milvus-lite/milvus_lite/index/factory.py)）以 `faiss-cpu` 为硬依赖，因此 `AUTOINDEX` 实际走 HNSW（`FaissHnswIndex`），并把 `build_params` / `search_params` 透传给 HNSW。

[0041](0041-hnsw.md) 落地纯 Rust HNSW 时，出于两点保守考量，将 `AUTOINDEX` 留在 FLAT 路径并登记为与 3.x 的差异：

1. 当时单线程建图很慢（百万行聚簇数据 174 s、均匀随机 660 s），定长图结构常驻内存与磁盘开销偏大（100 万行 M=16 约 135 MiB）；
2. 低于 1 万行的段不建图、高于 1 万行的段走近似检索，召回随数据量切换。

经 [0041 第 6 步](0041-hnsw.md#第-6-步段内确定性并行建图建图提速) 与 [0052](0052-hnsw-and-partition-flush.md) 落地后，前提已发生根本变化：

- **建图显著提速且后台非阻塞**：16 核下百万行 HNSW 后台就绪时间已降至 `hard` 71.0 s、`uniform` 104.8 s（10 万行 `hard` 约 7.0 s），建图期间 `during_build_nq1` p50 降 24%–30%、p99 降 6%–8%，且 `load` 与 `create_index` 不等待建图完成；
- **图常驻内存与磁盘降至约 96 B/行**：紧凑 CSR 图格式（`.hnsw.mlrs` 版本 2）将百万行 M=16 的图内存与磁盘从 135 MiB 降至 92 MiB（约 96 B/行；10 万行仅约 9.2 MiB）；
- **默认用户路径价值显著**：大量用户直接沿用 `MilvusClient.create_collection(name, dimension=...)` 快速建表，未显式指定 `index_type="HNSW"`，在十万至百万行规模上仍受制于 FLAT 暴力扫描（百万行 128 维并发封顶约 139 QPS），无法享受 `0041` 与 `0052` 的 ANN 检索收益。

因此，本决策修订 [0041「已确认的取舍」第 1 项](0041-hnsw.md#已确认的取舍)，让 `AUTOINDEX` 与显式 `HNSW` 统一启用本实现的 HNSW 建图与检索。

## 版本与兼容承诺判定（0043）

按 [0043 第 1、2 条](0043-version-and-compatibility-commitments.md#承诺)：

- **归属次版本（不触发主版本，不需提前一版预告）**：主版本仅针对「不属于修缺陷、也不属于跟进 3.x 的对外行为改变」。官方 3.x 的 `AUTOINDEX` 本就走 HNSW；本改动消除了一项在 [0041](0041-hnsw.md) 与[兼容性说明](../compatibility.md)中登记的与 3.x 的行为差异，属于向 3.x 行为对齐的次版本变化；
- **用户告知与回退路径**：升级后，已存在或新建的 `AUTOINDEX` 集合在单段达到 1 万行时将自动触发后台建图（占用约 96 B/行额外内存与磁盘）并转为近似检索（距离与 FLAT 逐位一致，聚簇数据默认参数 `recall@10 ≥ 0.95`，均匀随机高维数据召回低于 1.0）。发行说明与[兼容性说明](../compatibility.md)须明确写明这一变化、1 万行触发门槛，以及需要精确检索时显式创建 `FLAT` 或 `BRUTE_FORCE` 索引的出路。

## 核心方案

### 1. 统一 HNSW 索引类型判定真值

在 [`crates/core/src/index.rs`](../../crates/core/src/index.rs) 新增唯一判定入口：

```rust
/// 是否启用本实现的 HNSW 建图与图检索（0041、0053）。
pub(crate) fn uses_hnsw_graph(index_type: &str) -> bool {
    matches!(index_type, "HNSW" | "AUTOINDEX")
}
```

- 其余稠密 ANN 索引定义（`HNSW_SQ`、`IVF_FLAT`、`IVF_SQ8`）维持 [0014](0014-index-definitions-and-filter-expressions.md) 与 [0041](0041-hnsw.md) 的处理：原样保存定义，仍按 FLAT 精确执行。
- 索引定义的校验、持久化与 `DescribeIndex` 回显保持不变：`AUTOINDEX` 在 `manifest.json` 中仍保存为 `"index_type": "AUTOINDEX"`，与 3.x 完全互通。

### 2. 完全共用 0041 / 0052 的建图与检索规则

- **建图调度（[`crates/core/src/collection.rs`](../../crates/core/src/collection.rs) `Collection::graph_tasks`）**：
  - 将 `self.indexes.iter().filter(|s| s.index_type == "HNSW")` 改为 `self.indexes.iter().filter(|s| crate::index::uses_hnsw_graph(&s.index_type))`。
  - 复用全部既有门槛与语义：单段 `≥ MIN_GRAPH_ROWS (10_000)` 行才排队建图；`< 10_000` 行、未 flush 的 memtable 与建图完成前的段均走 FLAT；`load_collection`、`create_index`、自动/显式 flush 与 compaction 后的维护轮次均自动复用既有调度路径。
  - 参数与度量：与 3.x [factory.py](../../references/milvus-lite/milvus_lite/index/factory.py) 一致，`Params::from_spec(&spec.params)` 读取可选的 `M`（默认 16）与 `efConstruction`（默认 200）；非支持度量（如 3.x 存量带侧车的 `BM25` / `NONE`）或非法/超限参数时 `Metric::parse` / `Params::from_spec` 返回 `None`，跳过建图并按 FLAT 执行、不报错。
- **检索规划（[`crates/core/src/collection.rs`](../../crates/core/src/collection.rs) `graph_plan`）**：
  - 将 `s.index_type == "HNSW"` 改为 `crate::index::uses_hnsw_graph(&s.index_type)`。
  - 复用 `search_ef(params)`（默认 `ef = 64`，支持请求透传 `ef`，非法参数回退 FLAT）、`used = ef.max(take).min(valid)`、过滤回退阈值 `valid <= used * GRAPH_FLAT_FACTOR (800)` 与距离计算预算上限，确保返回足 `k` 条且距离与 FLAT 逐位相同。

### 3. 共享图文件名（`.hnsw.mlrs`）与清理/意图协议

- **图文件命名沿用 `indexes/<stem>.<字段>.hnsw.mlrs`（格式版本 2）**：
  - 不新增文件后缀或私有文件形态，不修改 `GRAPH_SUFFIX`、`GRAPH_TMP_MARKER`、`parse_sidecar_name`、`index_intent.rs` 或 `truncate_intent.rs` 的持久化格式与路径校验；
  - `flush.rs`（`has_index_sidecar` 防 stem 复用，亦由 `compaction.rs` 调用）、`compaction.rs`（合并清理旧段图）、`recovery.rs`（打开清理孤儿图与 `.tmp-` 文件）全部自动覆盖 `AUTOINDEX` 产出的图文件。
- **侧车预检与删除匹配（[`crates/core/src/storage/index_files.rs`](../../crates/core/src/storage/index_files.rs) `preflight_partition`）**：
  - 将原先要求 `parsed.index_type == spec.index_type.to_lowercase() && spec.index_type == "HNSW"` 的 `.mlrs` 判定拆分清晰：
    ```rust
    let is_ref_sidecar =
        parsed.extension == expected && parsed.index_type == spec.index_type.to_lowercase();
    let is_own_graph = parsed.extension == ".mlrs"
        && parsed.index_type == "hnsw"
        && crate::index::uses_hnsw_graph(&spec.index_type);
    parsed.field_name == spec.field_name && (is_ref_sidecar || is_own_graph)
    ```
  - 覆盖的全部路径：
    1. **`DropIndex(AUTOINDEX)`**：同时匹配并删除 3.x 的 `<stem>.<field>.autoindex.idx` 与本实现的 `<stem>.<field>.hnsw.mlrs`，两类路径均写入 `index_intent` 并执行同一权限预检与故障恢复协议；
    2. **`CreateIndex(AUTOINDEX)` / `CreateIndex(HNSW)`**：若盘上存在该字段残留的 `.hnsw.mlrs`（例如旧版本降级期间删过 `AUTOINDEX`，或真实 3.x 执行 `DropIndex(AUTOINDEX)` / `DropIndex(HNSW)` 跳过 `.mlrs` 留下的文件），在提交新定义前经预检清理，随后按新定义后台重建；
    3. **多向量字段隔离**：匹配仍以 `parsed.field_name == spec.field_name` 精确按字段过滤；集合同时含 `v1`（`AUTOINDEX`）、`v2`（`HNSW`）、`v3`（`FLAT`）时，定向删除 `v1` 只清理 `v1` 的侧车与图，不影响 `v2` 的图文件；
    4. **3.x 互通与 snapshot 保护**：打开 3.x 含 `.autoindex.idx` 的目录时，本实现跳过 `.autoindex.idx` 并在后台建 `.hnsw.mlrs`，3.x 重开时继续用 `.autoindex.idx` 并忽略 `.hnsw.mlrs`；若 3.x 的 snapshot 钉住了 `.autoindex.idx`，`DropIndex(AUTOINDEX)` 保留被钉住的 `.autoindex.idx`、正常删除未钉住的 `.hnsw.mlrs`，后续以冲突定义 `CreateIndex(AUTOINDEX)` 仍按 [0014](0014-index-definitions-and-filter-expressions.md) 被拒绝。

### 4. 升级与降级边界

- **升级（旧版 `0.1.0rc1`–`1.2.0` → 本实现）**：旧版写出的 `AUTOINDEX` 目录无 `.hnsw.mlrs`；升级打开并 `load` 后，单段 `≥ 10_000` 行的段在后台构建 `.hnsw.mlrs`（格式版本 2），构建完成前按 FLAT 检索，无数据迁移、零报错。
- **降级（本实现 → 旧版）**：
  - 降级到 `< 0.8.0rc1`：`AUTOINDEX` 按 FLAT 检索，`.hnsw.mlrs` 原样保留、不读取；
  - 降级到 `0.8.0rc1`–`1.2.0`：旧版 `AUTOINDEX` 同样按 FLAT 检索、不读 `.hnsw.mlrs`；若旧版发生 compaction 合并旧段、重开清理孤儿、`truncate_collection` 或 `CreateIndex(HNSW)`，旧版 `is_graph_file` / `parse_sidecar_name` / 预检仍识别并清理 `.hnsw.mlrs`；**唯一已知残余**：若在 `0.8.0rc1`–`1.2.0` 上对该集合执行 `DropIndex(AUTOINDEX)`，旧版 `index_files.rs` 只对 `spec.index_type == "HNSW"` 匹配 `.mlrs`，不会删除 `AUTOINDEX` 留下的 `.hnsw.mlrs`，该文件将作为无害孤儿留在磁盘，直至后续 compaction、`truncate_collection`、drop 集合、旧版 `CreateIndex(HNSW)`，或升级回本实现后新建 `AUTOINDEX` / `HNSW` 时由预检清理。该行为并入[兼容性说明「降级到旧版本」](../compatibility.md#降级到旧版本)既有「HNSW 图文件（`.mlrs`）」行（遵守 `tests/upgrade/test_upgrade_matrix.py` 对降级表行集的约束）；同步更新 `docs/compatibility.md`、`docs/usage.md`、`README.md`、`AGENTS.md` 及 `0002`、`0014`、`0041` 中的相关措辞。

## 正确性测试、变异检查与验收方案

### 1. 单元、集成、故障注入与 Python 端到端测试

1. **`crates/core/src/index.rs` 与 `collection::graph_plan` 单测**：
   - 验证 `uses_hnsw_graph` 对 `"HNSW"`、`"AUTOINDEX"` 返回 `true`，对其余类型（`"FLAT"`、`"BRUTE_FORCE"`、`"HNSW_SQ"`、`"IVF_FLAT"`、`"IVF_SQ8"`、`"INVERTED"`、`"SPARSE_INVERTED_INDEX"`、小写/未知字符串）返回 `false`；
   - 直接为 `collection::graph_plan` 增加单测（仿照 `crates/core/src/collection/chunk_layout_tests.rs` 中的 `graph_plan_skips_segments_whose_layout_fails_the_check`），验证 `AUTOINDEX` 在有效行超过 `used * GRAPH_FLAT_FACTOR` 时返回非空 `plan.segments` 且 `plan.excluded` 标记对应块（不依赖进程全局计数器，零并发竞态）。
2. **`crates/core/src/db.rs`（`db::tests::graphs`）**：
   - `AUTOINDEX` 满 10,000 行 flush 后自动后台建图并落盘 `.hnsw.mlrs`、重开 `load_collection` 同步读入不重建；在 `valid > 800 * ef`（例如 `ef = 4` 或更高行数配合小 `ef`）条件下检索，验证 `AUTOINDEX` 走图结果与显式 `HNSW` 逐条一致、命中行距离与 `FLAT` 逐位一致，并在高维/小 `ef` 确定性用例中断言其与精确 `FLAT` 存在预期近似差异（同时单独运行可复核 `GRAPH_SEARCHES` 递增）；
   - `AUTOINDEX` 透传自定义 `M` / `efConstruction` 与搜索 `ef`，以及含非法参数（如 `M: "abc"`）时跳过建图回退 FLAT 不报错；
   - `DropIndex(AUTOINDEX)` 同时删除 3.x `.autoindex.idx` 与本实现 `.hnsw.mlrs`；
   - 多向量字段（`v1: AUTOINDEX` + `v2: HNSW`）定向删除 `v1` 只删 `v1` 的图文件，保留 `v2` 的图文件且重开可复用；
   - 降级/3.x 残留场景：无索引但盘上残留 `data_*.v.hnsw.mlrs` 时，调用 `CreateIndex(AUTOINDEX)` 在提交前清除旧图文件并按新定义重建。
3. **`crates/core/tests/index_changes.rs`（含 `--features fault-injection`）**：
   - `AUTOINDEX` 含 `.hnsw.mlrs` 执行 `DropIndex` 在删除后/提交前故障注入时正确写入 `index_intent` 并在重开时封锁；
   - snapshot 钉住 3.x `.autoindex.idx` 时，`DropIndex(AUTOINDEX)` 保留被钉住的 `.autoindex.idx` 并删除未钉住的 `.hnsw.mlrs`，且后续以不同度量重建 `AUTOINDEX` 仍因 snapshot 冲突被拒绝。
4. **`tests/python/test_hnsw.py` 与 `tests/storage_interop/test_index_storage_interop.py`**：
   - 在 `tests/python/test_hnsw.py` 新增真实 `pymilvus` 快速建表（`MilvusClient.create_collection(name, dimension=DIM, metric_type="L2", auto_id=False)`，不显式传 `index_params`）30,000 行测试，复用 `ef = 32` 检索参数（满足 `30,000 > 800 × 32 = 25,600` 以真正走图），验证 `DescribeIndex` 为 `AUTOINDEX`、后台自动落盘 `.hnsw.mlrs`、检索距离与 `FLAT` 逐位一致且 `recall@10 ≥ 0.95`、重开复用图文件不重写、`release_collection + drop_index` 后 `.hnsw.mlrs` 被彻底清除；
   - 扩展 `tests/storage_interop/test_index_storage_interop.py`，覆盖真实 3.x 与本实现在 `AUTOINDEX` 集合上的 `.autoindex.idx` / `.hnsw.mlrs` 双向共存（3.x 忽略 `.hnsw.mlrs`、本实现重开复用 `.hnsw.mlrs`）以及本实现 `DropIndex(AUTOINDEX)` 同时清理两类文件的场景。
5. **全量回归**：服务器运行 `cargo test --workspace`（默认、`--features fault-injection`、`--features filter-parallel-test`）与 `cargo clippy --workspace --all-targets -- -D warnings`，`tests/python`、`tests/compaction`、`tests/storage_interop`、`tests/differential` 全通过；远端全平台 `CI` 与 `Compare` 全绿。

### 2. 变异检查（实现后逐项验证测试能抓住）

1. 在 `index.rs::uses_hnsw_graph` 中移除 `"AUTOINDEX"` 分支，验证 `db::tests::graphs` 的 `AUTOINDEX` 建图测试立刻失败；
2. 在 `collection.rs::graph_plan` 中回退为只匹配 `"HNSW"`（保留 `graph_tasks` 建图），验证 `collection` 中 `graph_plan` 直接单测（断言 `AUTOINDEX` 返回非空 `plan.segments`）以及 `db::tests::graphs` 中 `AUTOINDEX` 走图近似差异断言立刻失败（两者均不依赖全局计数器，零并发遮蔽）；
3. 在 `storage/index_files.rs::preflight_partition` 中回退 `.mlrs` 匹配条件为只认 `spec.index_type == "HNSW"`，验证 `DropIndex(AUTOINDEX)` 清理 `.hnsw.mlrs` 与 `CreateIndex(AUTOINDEX)` 清理残留图的测试立刻失败。

### 3. 服务器端到端验证（16 核绑核 Linux 容器）

在服务器容器上通过真实 `pymilvus` 快速建表路径 `MilvusClient.create_collection("auto_1m", dimension=128, metric_type="L2", auto_id=False)` 写入 100 万行门槛夹具 `hard` 数据（4×25 万行段），与同数据集显式 `FLAT` 集合同机对照，核验并归档到验收记录：

- `DescribeIndex` 确认 `index_type == "AUTOINDEX"`；
- 自动/显式 flush 后后台自动建图落盘 4 份 `.hnsw.mlrs`（总大小 ~92 MiB）及就绪耗时；
- 就绪前后单条 `nq1`、批量 `nq100`、8 客户端并发 QPS 相对 `FLAT` 达到与 [0052](../testing/0052-hnsw-and-partition-flush-performance.md) 显式 `HNSW` 同等级别加速；
- `recall@10 ≥ 0.95` 且命中行距离与 `FLAT` 逐位一致；
- 就绪 RSS、重开 RSS 及重开后无需重建图直接检索；
- `release_collection + drop_index` 清理全部 4 份 `.hnsw.mlrs` 文件。

## 残余风险与不处理边界

- **其余 ANN 定义**：`HNSW_SQ`、`IVF_FLAT`、`IVF_SQ8` 不在本决策范围内，仍按 [0014](0014-index-definitions-and-filter-expressions.md) 保存定义并走 FLAT。
- **走图门槛与默认参数**：沿用 `MIN_GRAPH_ROWS = 10_000`、`GRAPH_FLAT_FACTOR = 800` 及 `M=16 / efConstruction=200 / ef=64`，不做额外调参。
- **降级旧版 `DropIndex(AUTOINDEX)` 残留**：如上文第 4 节所述，在 `0.8.0rc1`–`1.2.0` 上删除 `AUTOINDEX` 可能遗留无害 `.hnsw.mlrs` 孤儿文件，属旧版代码固有限制，不影响数据正确性与重开，已在降级表说明。
