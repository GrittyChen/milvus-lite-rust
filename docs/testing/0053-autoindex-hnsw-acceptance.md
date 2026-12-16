# 0053：AUTOINDEX 启用 HNSW 索引验收记录

日期：2026-12-16。对应 [0053](../decisions/0053-autoindex-hnsw.md) 的正确性、变异检查与 100 万行快速建表服务器端到端验收。

改动分两个功能/设计提交加本验收与文档同步提交：

| 提交 | 内容 |
| --- | --- |
| `b80a332` | 0053 设计决策文档与索引登记 |
| `0c7c2aa` | `index::uses_hnsw_graph` 唯一判定真值、`collection.rs`（`graph_tasks` / `graph_plan`）与 `storage/index_files.rs`（`preflight_partition`）接入 `AUTOINDEX`；补齐 Rust 单测、故障注入测试、`tests/python/test_hnsw.py` 快速建表 E2E、`tests/storage_interop/test_index_storage_interop.py` 3.x 共存与双清理互通测试，并同步 CI/Compare/Release 套件收集预期（`775` / `339`） |

## 结论

**本地/服务器 Rust 全量测试（默认、`fault-injection`、`filter-parallel-test`）、3 项变异检查（6/6 目标用例）、服务器 100 万行快速建表端到端验证，以及远端全平台 `CI`、`Compare`（含真实 3.x `AUTOINDEX` 共存与双清理互通 339 项、全量 Python 775 项与差分回归）和 `release.yml` 演练均已一次全绿通过。真实 `MilvusClient.create_collection(name, dimension=128, metric_type="L2", auto_id=False)` 默认路径自动建出与显式 `HNSW` 逐字节同体积的 4 份 `.vector.hnsw.mlrs`（91.99 MiB），`recall@10 = 0.9760`（976/976 命中距离与 `FLAT` 逐位一致），较同机 `FLAT` 单条 `nq1` p50 快 5.3–7.1×（`1.23–1.65` 对 `8.73 ms`）、`nq100` 快 5.2–6.9×（`17.19–22.85` 对 `118.85 ms`）、8 客户端并发吞吐提升 44×（`6068–6129` 对 `137.0 QPS`），重开同步读入 0 重建且 `drop_index` 彻底清理全部图文件。**

## 正确性测试与变异检查

### 1. Rust 全量测试与静态检查（16 核 Linux 服务器离线构建）

- `cargo fmt --check`：通过；
- `cargo clippy --workspace --all-targets --offline -- -D warnings`：通过；
- `cargo test --workspace --offline`：全量通过（含全部 7 条新增 0053 Rust 单测与集成测试）；
- `cargo test --workspace --features fault-injection --offline`：全量通过（含 `faults::autoindex_drop_with_mlrs_persists_intent_and_blocks_on_reopen`）；
- `cargo test --workspace --features filter-parallel-test --offline`：全量通过（注：首次全并发跑 `filter-parallel-test` 时，与 0053 无关的既有测试 `hnsw::tests::a_panicking_caller_waits_for_the_helpers` 偶发出现一次辅助线程抢先领完 64 项导致主线程未进入 `i >= 3` 的测试调度竞态；重跑全量 `filter-parallel-test` 全部通过）。

### 2. 变异检查（3 项变异，6/6 目标测试均按 `-- --exact` 核验）

| 变异 | 目标单测 | 改前 clean | 注入变异后 | 恢复后 |
| --- | --- | --- | --- | --- |
| M1：`index.rs::uses_hnsw_graph` 移除 `"AUTOINDEX"` | `index::tests::uses_hnsw_graph_matches_only_hnsw_and_autoindex` | `1 passed` | `0 passed; 1 failed` (`rc=101`) | `1 passed` |
| M1（同上） | `db::tests::graphs::autoindex_builds_reopens_and_searches_with_graph_matching_hnsw` | `1 passed` | `0 passed; 1 failed` (`rc=101`) | `1 passed` |
| M2：`collection.rs::graph_plan` 回退为只匹配 `"HNSW"`（保留 `graph_tasks`） | `collection::chunk_layout_tests::graph_plan_accepts_autoindex_and_rejects_flat` | `1 passed` | `0 passed; 1 failed` (`rc=101`) | `1 passed` |
| M2（同上） | `db::tests::graphs::autoindex_builds_reopens_and_searches_with_graph_matching_hnsw` | `1 passed` | `0 passed; 1 failed` (`rc=101`) | `1 passed` |
| M3：`storage/index_files.rs::preflight_partition` 回退为只匹配 `spec.index_type == "HNSW"` | `db::tests::graphs::drop_index_on_autoindex_deletes_both_reference_sidecar_and_mlrs_and_isolates_fields` | `1 passed` | `0 passed; 1 failed` (`rc=101`) | `1 passed` |
| M3（同上） | `db::tests::graphs::create_index_autoindex_cleans_stale_mlrs_left_on_disk` | `1 passed` | `0 passed; 1 failed` (`rc=101`) | `1 passed` |

### 3. Python 端到端与工具自检

- 服务器 release 扩展（`_native.abi3.so` SHA256 `759ce833811936cdf005e95586ef6409849b37357ae24b45958dce41987dd666`）运行 `tests/python/test_hnsw.py`：3/3 全部通过（含新增 `test_autoindex_quickstart_builds_graph_searches_reopens_and_drops`）；
- 本机工具自检 `.venv/bin/pytest tests/ci tests/release tests/sharding tests/upgrade/test_upgrade_matrix.py`：877 passed（含 `docs/compatibility.md` 降级表契约校验）；
- 分片收集核对：`shard.py plan` 精确核对 `tests/python = 775`、`tests/storage_interop = 339`。

## 服务器 100 万行快速建表端到端验收

### 环境与口径

- **环境**：原生 x86_64 服务器（AMD EPYC 7702）上的 `manylinux_2_28` 容器（AlmaLinux 8.10，glibc 2.28），绑定 16 核与单 NUMA 节点；Rust 1.98.1 离线 release 构建、Python 3.12、pymilvus 3.0.2、numpy 2.5.5。
- **数据集**：沿用 [0041](../decisions/0041-hnsw.md) / [0052](0052-hnsw-and-partition-flush-performance.md) 同一份 100 万行 128 维门槛夹具 `hard`（1024 簇，100 条固定查询，L2，top 10），每批 10,000 行写入并显式 `flush`（4×25 万行段）。
- **集合创建方式**：
  - `AUTOINDEX`（2 轮）：直接调用 `MilvusClient.create_collection("auto_1m", dimension=128, metric_type="L2", auto_id=False)`，不显式传 `schema`、`index_params` 或搜索 `ef`（走默认 `M=16, efConstruction=200, ef=64`，且快速建表默认开启 `enable_dynamic_field=True`）；
  - `FLAT`（1 轮参照与真值）：显式创建 `id (INT64, PK)` + `vector (FLOAT_VECTOR, 128)` + `FLAT(L2)`（`enable_dynamic_field=False`）。
- **采样口径**：服务端在独立子进程中运行（[server_process.py](../../benchmarks/baseline/server_process.py)），RSS / `VmHWM` 读取服务端 `/proc/<pid>/status`；`ready_s` 为 `flush` 结束后轮询至 manifest 中全部 4 个段 `.vector.hnsw.mlrs` 落盘的耗时（0.5 s 步长，期间每步穿插采集 1 条 `during_build_nq1`）；8 客户端并发每轮持续 8 秒。

### 实测结果

| 指标 | `FLAT`（参照） | `AUTOINDEX` 第 1 轮 | `AUTOINDEX` 第 2 轮 | 说明 |
| --- | --- | --- | --- | --- |
| `DescribeIndex.index_type` | `FLAT` | `AUTOINDEX` | `AUTOINDEX` | 定义原样保存 |
| 写入 + `flush` 耗时（s） | 33.06 | 38.14 | 37.64 | `AUTOINDEX` 写入期前 3 段自动 flush 已并行建图 |
| `flush` 后建图剩余就绪 `ready_s`（s） | — | 46.80 | 47.36 | 写入 + 就绪总计约 85.0 s |
| `.vector.hnsw.mlrs` 数量 / 总大小 | 0 / 0 | 4 / `96,456,693 B`（91.99 MiB） | 4 / `96,456,693 B`（91.99 MiB） | 与 [0052](0052-hnsw-and-partition-flush-performance.md) 显式 `HNSW` 100 万 `hard` 逐字节同大小 |
| 建图期 `during_build_nq1` p50 / p99（ms） | — | 7.985 / 12.168（92 次） | 8.150 / 15.672（93 次） | 建图不阻塞检索 |
| `recall@10`（相对 `FLAT` 真值） | 1.0000 | **0.9760** | **0.9760** | ≥ 0.95 门槛；976/976 命中行距离与 `FLAT` 逐位一致 |
| 就绪后 `nq1` p50 / p99（ms） | 8.731 / 8.924 | **1.653 / 2.034** | **1.231 / 1.642** | 较 `FLAT` 快 **5.3–7.1×** |
| 就绪后 `nq100` p50 / p99（ms） | 118.853 / 122.738 | **22.846 / 24.092** | **17.186 / 19.983** | 较 `FLAT` 快 **5.2–6.9×** |
| 8 客户端并发吞吐（QPS） | 137.0 | **6128.7** | **6067.7** | 较 `FLAT` 提升 **44.3–44.7×** |
| 服务端稳态 RSS / 峰值 `VmHWM`（MiB） | 728.6 / 885.7 | 887.0 / 1036.7 | 920.8 / 1023.4 | 含 92 MiB CSR 图、默认 `$meta` 列与写期并行建图峰值 |
| 重开 `load_collection` 耗时（s） / RSS（MiB） | 1.568 / 773.6 | 1.916 / 898.1 | 1.762 / 918.2 | 重开同步读入 4 份图（SHA256 全部不变、0 重建），结果逐条一致 |
| `release + drop_index` 清理 `.hnsw.mlrs` | — | 4 → 0（通过） | 4 → 0（通过） | 零残留 |

**口径披露**：
- 本表 `AUTOINDEX` 走真实快速建表接口（默认 `enable_dynamic_field=True`，多一列空 `$meta`），且写入期间前 3 段自动 flush 后后台建图与后续写入并发执行，因此 `VmHWM`（`1023–1037 MiB`）与重开 RSS（`898–918 MiB`）高于不含 `$meta` 且不建图的 `FLAT`（`885.7 / 773.6 MiB`），属于大段自动启用 HNSW 的预期内存成本（约 92 MiB CSR 图 + 默认动态列与写期并行建图缓冲）；需要精确召回或零图开销的场景可显式指定 `index_type="FLAT"`。

## 证据范围与远端验证

按[证据的存放与复核范围](README.md)：

- **仓库内可重跑**：全部 Rust 单元/集成/故障注入测试、`tests/python/test_hnsw.py`、`tests/storage_interop/test_index_storage_interop.py`、`tests/ci` / `tests/release` / `tests/sharding` / `tests/upgrade/test_upgrade_matrix.py`；
- **由负责人本地留存**：服务器 100 万行快速建表 E2E 脚本与原始 `results.jsonl` 输出、3 项变异检查日志与离线构建产物；上述 100 万行服务器性能与内存数字仅由本地留存证据支撑；
- **远端 CI、Compare 与演练（均于提交 `1076a9c` 首次运行全绿，0 失败、0 重试）**：
  - 全平台 `CI`（Linux x86_64 / ARM64、macOS ARM64，含 Rust 默认与完整 FI、`pymilvus 2.6.19` 与 `3.0.5` 全量 775 项、dump E2E、MSRV 1.89 与 Windows 交叉检查）：[49713037199](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/49713037199)（12/12 `success`）；
  - 全平台 `Compare`（Linux x86_64 / ARM64、macOS ARM64 `diff-2.6` / `diff-3.0` 与 Arrow 15/25/26 3.x 存储互通 339 项，含新增 `test_rust_autoindex_graph_files_coexist_with_reference_and_drop_cleans_both`）：[49713037093](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/49713037093)（12/12 `success`）；
  - 发行工作流演练（因 `0c7c2aa` 更新 `tests/release/scorecard.py`，按 [0044 第 8 条](../decisions/0044-release-and-iteration-process.md#8-演练不再是发版步骤) 执行 `release.yml dry_run=true`）：[49716998532](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/49716998532)（28/28 `success`，含四平台构建、真实 wheel/FI 验收、`candidate` 与演练 `attest`）。
