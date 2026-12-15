# 0052：多桶分区 Flush 峰值收敛、HNSW 建图检索加速与紧凑 CSR 图格式验收

日期：2026-12-15。对应 [0052](../decisions/0052-hnsw-and-partition-flush.md) 全部三项支柱的服务器多轮同机对照与验收。

改前基线为 `2b2f18b`（`pymilvus 2.6.19` / `3.0.5` 升级与 rerank 非有限 JSON 修复提交），改动分四个提交：

| 提交 | 内容 |
| --- | --- |
| `1937f14` | 0052 设计决策文档与索引登记 |
| `120c49c` | 支柱 1：消除分区发布路径的重复主键克隆与四大临时容器尖峰（扁平 `input_maps`、位图、`HashSet<&Pk>` 与仅保存 `old_ranks` 的流式 `publish_update`）、`Db::flush_handle_with` 释放冻结代后按阈值归还 glibc 空闲页、`compaction::prepare` B1 流式写 Parquet → `release_free_memory()` → B2 构建 `Vec<Piece>` 错峰与 `compact_transaction` 提前释放旧输入段 |
| `2ed1ff8` | 支柱 2 与 3：`flat::score_candidates` 4 路非 FMA 批量打分、`Scratch` L2 常驻 `Vec<u8>` 访问表与工作缓冲复用、滚动预取、缓存 `relinked` 已有邻居距离、零 `unsafe` fork 安全段内常驻作用域线程池、`GraphBuilder` 单段满预算调度（`count = 1`）与建图后堆回收、构建态 `BuilderGraph` 与紧凑不可变 CSR `Graph`（`.hnsw.mlrs` 格式版本 2）分离与全量 7 规则 `is_well_formed` 校验 |
| `4fe17d3` | 变异检查单测加固（32 MiB 不可压缩变长多行组 compaction 逐字节对照、`Scratch` 异查询绕回、`upper_nodes` 无遮蔽严格升序变异）与本验收记录及兼容性/使用文档同步（不改变任何生产代码） |

## 结论

**全部 5 项验收关口均通过；16 桶 partition key 百万行写入峰值 `VmHWM` 由 1101.5 MiB 降至 918.2 MiB（-183.3 MiB / -16.6%，5 轮区间完全不重叠，低于 `≤ 950 MiB` 关口与同机 `2.5.1` 的 936.8 MiB），百万行 HNSW 后台就绪时间缩短 45%（`hard` `131.02 → 70.97 s`、`uniform` `189.61 → 104.82 s`），建图期 `during_build_nq1` p50 降 24%–30%、p99 降 6%–8%，`.hnsw.mlrs` 文件体积与常驻内存净降 32%（`135.0 → 91.9–92.0 MiB`），百万行就绪 RSS 降 72–99 MiB、重开 RSS 降 43–46 MiB，且全部召回与结果摘要逐轮一致。**

- **关口 1（16 桶 partition key 百万行写入 + flush，5 轮交替）**：
  - 写入期 `VmHWM`：`1101.5 (1101.1–1101.6) → 918.2 (917.7–918.8) MiB`（**-183.3 MiB / -16.6%**，5 轮零重叠，远优于 `≤ 950 MiB` 目标）；
  - flush 后瞬时 `VmRSS`：`789.3 → 777.5 MiB`（**-11.8 MiB**）；写入耗时 `42.75 → 41.96 s`（-1.8%），重开 load `2.02 → 1.97 s`（-2.5%），全部 10 轮重开计数一致（`1,000,000`）；
  - 波动披露：flush 后等待 3 s `VmRSS` 中位数为 `744.4 (743.4–744.9) → 762.2 (761.0–778.0) MiB`、重开 `VmRSS` 为 `753.3 (753.0–755.2) → 758.3 (758.0–760.1) MiB`（与后台维护完成时机及 glibc 堆布局相关，主目标峰值与瞬时 RSS 均显著下降）。
- **关口 2（默认集合百万行写入 + 自动 flush，5 轮交替）**：
  - `VmHWM`：`910.4 (910.2–910.8) → 910.7 (910.3–916.5) MiB`（+0.3 MiB，中位数持平；仅第 1 轮出现 916.5 MiB，后 4 轮为 910.3–913.1 MiB）；
  - flush 后稳态 `VmRSS`：`746.1 → 739.4 MiB`（**-6.7 MiB**）；重开 `VmRSS` 均为 `733.2 MiB`（重开 `VmHWM` `821.4 → 833.0 MiB`）；写入耗时 `41.32 → 40.83 s`（-1.2%），重开 load `1.63 → 1.59 s`；全部 10 轮首查命中主键一致（`297352`）。
- **关口 3（20 周期写删，每周期 upsert 5 万、删 1 万、flush，3 轮交替）**：
  - 全程 `VmHWM`：`530.5 (527.7–530.7) → 524.0 (523.1–527.8) MiB`（**-6.5 MiB**）；
  - 终态 `VmRSS`：`507.9 (501.3–509.4) → 473.6 (472.9–477.9) MiB`（**-34.3 MiB / -6.8%**，3 轮零重叠）；
  - 20 周期总耗时 `38.21 (38.18–39.90) → 38.76 (38.48–39.46) s`、单周期中位 `1.92 → 1.94 s`（区间重叠，持平）；终态活行数全部为 `325,000`。
- **关口 4（HNSW `benchmarks/hnsw/bench.py` 10 万 `hard`、100 万 `hard` 与 100 万 `uniform`，各 3 轮交替）**：
  - **100 万行 `hard`（4×25 万段）**：就绪耗时 **`131.02 → 70.97 s`（-45.8%，快 1.85×）**，`during_build_nq1` p50 **`7.96 → 5.58 ms`（-29.9%）**、p99 **`11.66 → 10.93 ms`（-6.3%）**，`.hnsw.mlrs` **`134.96 → 91.99 MiB`（-31.8%）**，`rss_ready` **`906.8 → 807.5 MiB`（-99.3 MiB）**，`reopen_rss` **`887.2 → 841.4 MiB`（-45.8 MiB）**，`nq100` `15.45 → 15.14 ms`，8 客户端 QPS **`6239.5 → 6485.2`（+3.9%，零重叠）**，`recall@10 = 0.9760` 全 6 轮一致；
  - **100 万行 `uniform`（4×25 万段）**：就绪耗时 **`189.61 → 104.82 s`（-44.7%，快 1.81×）**，`during_build_nq1` p50 **`8.49 → 6.46 ms`（-23.9%）**、p99 **`12.48 → 11.45 ms`（-8.3%）**，`.hnsw.mlrs` **`134.96 → 91.91 MiB`（-31.9%）**，`rss_ready` **`913.1 → 841.1 MiB`（-72.0 MiB，3 轮零重叠；略低于设计期预估的 ≥ 80 MiB，主因 `uniform` 边度与堆保留页波动）**，`reopen_rss` **`886.6 → 843.7 MiB`（-42.9 MiB）**，`nq100` **`19.63 → 18.77 ms`（-4.4%）**，8 客户端 QPS **`4895.7 → 5152.3`（+5.2%，零重叠）**，`recall@10 = 0.2820` 全 6 轮一致；
  - **10 万行 `hard`（1×10 万段）**：就绪耗时 `8.02 → 7.02 s`（-12.5%，受 0.5 s 轮询步长量化），`.hnsw.mlrs` `13.50 → 9.17 MiB`（-32.1%），`reopen_rss` `99.3 → 94.3 MiB`，8 客户端 QPS `7363.9 → 7664.1`，`recall@10 = 0.9470` 全 6 轮一致；
  - 波动披露：空闲单流 `nq1` p50 在 100 万 `hard` 为 `1.184 (0.978–1.409) → 1.290 (1.053–1.485) ms`（p99 由 `1.650` 降至 `1.531 ms`）、100 万 `uniform` 为 `1.259 (1.096–1.776) → 1.450 (1.346–1.603) ms`，区间大面积重叠；100 万 `hard` 单客户端并发 QPS 为 `723.2 → 649.0`（100 万 `uniform` 则由 `569.8` 升至 `646.7`），属单请求小开销路径的 gRPC 唤醒/CPU 频点波动，批检索与 8 客户端吞吐全面提升。
- **关口 5（`2.5.1` 内存口径标定，25 万行 3 轮）**：
  - 同机 25 万行实测证实：仅 `id + vec` 时 `2.5.1` FLAT 重开 RSS 为 `281.6–287.6 MiB`（批大小 10000 与 1000 接近），加入标量 `cat (INT64) + tag (VARCHAR 32)` 后重开 RSS 升至 **`389.8 MiB`（+102–108 MiB / 25 万行，约 +36%–38%）**；`AUTOINDEX`（HNSW）由 `277.9 MiB` 升至 `425.8 MiB`（+148 MiB）。[0041](0041-hnsw-performance.md)（722 MiB，无 VARCHAR 标量）与 [0051](0051-flush-peak-memory-performance.md)（937 MiB，含 `cat + tag(VARCHAR 32)`）之间约三分之一的差异完全由 schema 不同导致。

## 环境与口径

- **机器与依赖**：原生 x86_64 服务器（AMD EPYC 7702，Linux 内核 3.10）上的 manylinux_2_28 容器（AlmaLinux 8.10，glibc 2.28），绑定 16 核与单个 NUMA 节点；Rust 1.98.1 离线构建、Python 3.12.15、pymilvus 3.0.2、numpy 2.5.5；关口 5 对照为同环境 `milvus-lite==2.5.1`。
- **构建产物（clean release 重建并核对 SHA256 互异）**：
  - 改前（`2b2f18b`）：`_native.abi3.so` SHA256 `dac0f445708303c05ffc226be964ddd6dd269854410d25ee1fbdac8df1577aef`；
  - 改后（`2ed1ff8`）：`_native.abi3.so` SHA256 `8f7e8c394eed81294232cdffc0f8fc54d8f8767b344eef1e915a65861981751d`。
- **采样口径**：
  - 关口 1–3 在独立服务子进程测量 `/proc/<pid>/status` 的 `VmRSS` / `VmHWM`，每轮交替执行顺序（`base/new`、`new/base`）；
  - 关口 4 直接运行仓库脚本 [benchmarks/hnsw/bench.py](../../benchmarks/hnsw/bench.py)（Schema：`id (INT64, PK)`、`v (FLOAT_VECTOR, 128)`、`tag (INT64)`，`M=16, efConstruction=200, ef=64`，L2，top10），每轮交替执行顺序；`ready_s` 从 flush 结束轮询至各段 `.hnsw.mlrs` 全部落盘（0.5 s 步长），期间并行采集 `during_build_nq1`；
  - 关口 5 采样 `2.5.1` C++ `milvus` 子进程的 `VmRSS` / `VmHWM`，共 3 轮；
  - 所有多轮结果报告「中位数 `(最小–最大)`」，耗时单位为秒（s），延迟单位为毫秒（ms），内存与文件体积单位为 MiB。
- **证据范围**（按[证据的存放与复核范围](README.md)）：
  - **仓库内可重跑**：支柱 1–3 全部 Rust 单元、逐字节 Parquet、逐位 `score_candidates`、3 条 `BuilderGraph` 固定摘要、CSR v2 24 项畸形文件（全部 7 条规则均有无遮蔽用例）与故障注入测试，以及 [benchmarks/hnsw/bench.py](../../benchmarks/hnsw/bench.py)；
  - **CI 运行记录**：推送至 `perf/0052-hnsw-and-partition-flush` 的 `4fe17d3` 远端全平台 `CI` 与 `Compare`（覆盖 Linux x86_64、Linux ARM64 与 macOS ARM64，跨架构图摘要与 `score_candidates` 逐位等价均已全绿通过，链接见文末「正确性与验证」）；
  - **由负责人本地留存**：5 关口原始 JSONL 与文本输出、逐子阶段诊断记录及未发布对照构建；本记录中的服务器多轮性能与内存数字仅由本地留存证据支撑。

## 验收结果

### 1. 关口 1：16 桶 partition key 百万行写入 + flush（5 轮交替）

Schema：`id (INT64, PK)`、`vec (FLOAT_VECTOR, dim=128)`、`pkey (VARCHAR 32, is_partition_key=True)`，`num_partitions=16`，每批 1000 行均匀写入 16 桶，显式 flush 后重开核对行数（`1,000,000`）。

| 指标 | 改前（`2b2f18b`） | 改后（`2ed1ff8`） | 改后相对改前 |
| --- | --- | --- | --- |
| **写入 + flush `VmHWM`（MiB）** | 1101.5 (1101.1–1101.6) | **918.2 (917.7–918.8)** | **-183.3 MiB (-16.6%，全区间不重叠)** |
| flush 后瞬时 `VmRSS`（MiB） | 789.3 (788.8–791.0) | **777.5 (776.3–778.0)** | **-11.8 MiB** |
| flush 后 3 s `VmRSS`（MiB） | 744.4 (743.4–744.9) | 762.2 (761.0–778.0) | +17.8 MiB |
| 重开 `VmRSS` / `VmHWM`（MiB） | 753.3 (753.0–755.2) / 753.3 | 758.3 (758.0–760.1) / 758.3 | +5.0 / +5.0 MiB |
| 100 万行写入耗时（s） | 42.75 (42.00–43.12) | **41.96 (41.38–44.28)** | **-1.8%** |
| 重开 `load_collection` 耗时（s） | 2.02 (2.00–2.05) | **1.97 (1.94–2.04)** | **-2.5%** |

### 2. 关口 2：默认集合百万行写入 + 自动 flush（5 轮交替）

Schema：`id (INT64, PK)`、`vec (FLOAT_VECTOR, dim=128)`、`cat (INT64)`、`tag (VARCHAR 32)`，`enable_dynamic_field=False`，每批 1000 行写入 100 万行并显式 flush、首查后重开。

| 指标 | 改前（`2b2f18b`） | 改后（`2ed1ff8`） | 改后相对改前 |
| --- | --- | --- | --- |
| **写入 + 自动 flush `VmHWM`（MiB）** | 910.4 (910.2–910.8) | 910.7 (910.3–916.5) | +0.3 MiB（持平） |
| flush 后稳态 `VmRSS`（MiB） | 746.1 (745.8–746.5) | **739.4 (738.2–768.5)** | **-6.7 MiB** |
| 重开 `VmRSS`（MiB） | 733.2 (733.1–733.4) | 733.2 (732.8–735.0) | 0.0 MiB |
| 重开 `VmHWM`（MiB） | 821.4 (821.2–821.7) | 833.0 (832.6–835.0) | +11.6 MiB |
| 100 万行写入耗时（s） | 41.32 (39.97–43.07) | **40.83 (40.35–41.27)** | **-1.2%** |
| 重开 `load_collection` 耗时（s） | 1.63 (1.60–1.68) | **1.59 (1.55–1.71)** | **-2.5%** |

全部 10 轮首条检索命中主键一致（`297352`）。

### 3. 关口 3：20 周期反复写删（3 轮交替）

Schema：`id (INT64, PK)`、`vec (FLOAT_VECTOR, dim=128)`、`cycle (INT64)`，每周期 upsert 5 万行、删 1 万行、显式 flush，共 20 周期；终态活行数均为 `325,000`。

| 指标 | 改前（`2b2f18b`） | 改后（`2ed1ff8`） | 改后相对改前 |
| --- | --- | --- | --- |
| **全程 `VmHWM`（MiB）** | 530.5 (527.7–530.7) | **524.0 (523.1–527.8)** | **-6.5 MiB** |
| **终态 `VmRSS`（MiB）** | 507.9 (501.3–509.4) | **473.6 (472.9–477.9)** | **-34.3 MiB (-6.8%，零重叠)** |
| 20 周期总耗时（s） | 38.21 (38.18–39.90) | 38.76 (38.48–39.46) | +1.4%（区间重叠） |
| 单周期中位耗时（s） | 1.92 (1.91–1.99) | 1.94 (1.93–1.96) | +1.0%（区间重叠） |

### 4. 关口 4：HNSW `benchmarks/hnsw/bench.py`（各 3 轮交替）

#### 4a. 100 万行 `hard`（4 段 × 25 万行）

| 指标 | 改前（`2b2f18b`） | 改后（`2ed1ff8`） | 改后相对改前 |
| --- | --- | --- | --- |
| **后台就绪耗时 `ready_s`（s）** | 131.02 (129.00–131.08) | **70.97 (69.98–71.00)** | **-60.05 s (-45.8%，快 1.85×)** |
| **建图期 `during_build_nq1` p50 / p99（ms）** | 7.96 (7.94–8.00) / 11.66 (11.55–12.32) | **5.58 (5.56–5.69) / 10.93 (10.90–12.12)** | **-29.9% / -6.3%** |
| **`.hnsw.mlrs` 总大小（MiB / 字节）** | 134.96（141,514,697 B） | **91.99（96,456,693 B）** | **-42.97 MiB (-31.8%)** |
| **就绪常驻 `rss_ready`（MiB）** | 906.8 (897.6–916.1) | **807.5 (805.6–829.2)** | **-99.3 MiB（零重叠）** |
| **重开 `reopen_rss`（MiB）** | 887.2 (886.2–887.3) | **841.4 (841.3–841.5)** | **-45.8 MiB（零重叠）** |
| 重开 `load_collection` 耗时（s） | 1.756 (1.697–1.801) | **1.680 (1.678–1.685)** | **-4.3%** |
| `recall@10` | 0.9760 (0.9760–0.9760) | **0.9760 (0.9760–0.9760)** | **逐轮一致（≥ 0.95）** |
| `nq1` p50 / p99（ms） | 1.184 (0.978–1.409) / 1.650 | 1.290 (1.053–1.485) / **1.531** | 区间重叠 / p99 -7.2% |
| `nq100` p50 / p99（ms） | 15.45 (14.20–18.62) / 19.81 | **15.14 (14.75–18.56) / 19.58** | -2.0% / -1.2% |
| 过滤 10% / 1% / 0.1% p50（ms，召回全 1.0） | 2.290 / 1.223 / 1.173 | 2.298 / **1.178** / **1.117** | 持平至略快 |
| 大批量 `k=100` / `k=1000` 峰值 RSS（MiB） | 938.0 / 1141.3 | **846.7 / 1054.5** | **-91.3 / -86.8 MiB** |
| 并发 1 / 4 / 8 客户端 QPS | 723.2 / 3329.3 / 6239.5 (6191.4–6355.9) | 649.0 / 3326.5 / **6485.2 (6449.9–6517.2)** | 8 并发 **+3.9%（零重叠）** |

#### 4b. 100 万行 `uniform`（4 段 × 25 万行）

| 指标 | 改前（`2b2f18b`） | 改后（`2ed1ff8`） | 改后相对改前 |
| --- | --- | --- | --- |
| **后台就绪耗时 `ready_s`（s）** | 189.61 (189.10–190.09) | **104.82 (104.26–105.27)** | **-84.79 s (-44.7%，快 1.81×)** |
| **建图期 `during_build_nq1` p50 / p99（ms）** | 8.49 (8.46–8.51) / 12.48 (12.39–12.58) | **6.46 (6.43–6.51) / 11.45 (11.10–11.74)** | **-23.9% / -8.3%** |
| **`.hnsw.mlrs` 总大小（MiB / 字节）** | 134.96（141,514,697 B） | **91.91（96,379,369 B）** | **-43.05 MiB (-31.9%)** |
| **就绪常驻 `rss_ready`（MiB）** | 913.1 (887.2–918.2) | **841.1 (808.1–856.8)** | **-72.0 MiB（零重叠，略低于预估 ≥ 80 MiB）** |
| **重开 `reopen_rss`（MiB）** | 886.6 (822.8–888.4) | **843.7 (842.2–844.1)** | **-42.9 MiB** |
| `recall@10` | 0.2820 (0.2820–0.2820) | **0.2820 (0.2820–0.2820)** | **逐轮一致** |
| `nq1` p50 / p99（ms） | 1.259 (1.096–1.776) / 1.531 | 1.450 (1.346–1.603) / 1.820 | 区间重叠 |
| `nq100` p50（ms） | 19.63 (18.82–19.77) | **18.77 (18.54–19.40)** | **-4.4%** |
| 过滤 10% / 1% / 0.1% p50（ms，召回全 1.0） | 2.380 / 1.245 / 1.143 | **2.313** / 1.265 / 1.142 | 持平 |
| 大批量 `k=100` / `k=1000` 峰值 RSS（MiB） | 944.3 / 1159.1 | **844.5 / 1049.1** | **-99.8 / -110.0 MiB** |
| 并发 1 / 4 / 8 客户端 QPS | 569.8 / 3011.7 / 4895.7 (4888.8–5020.6) | **646.7** / 2946.2 / **5152.3 (5142.8–5218.4)** | 8 并发 **+5.2%（零重叠）** |

#### 4c. 10 万行 `hard`（1 段 × 10 万行）

| 指标 | 改前（`2b2f18b`） | 改后（`2ed1ff8`） | 改后相对改前 |
| --- | --- | --- | --- |
| 后台就绪耗时 `ready_s`（s） | 8.02 (8.01–8.03) | **7.02 (7.01–7.02)** | **-1.00 s (-12.5%，0.5 s 轮询量化)** |
| 建图期 `during_build_nq1` p50 / p99（ms） | 2.38 / 3.08 | 2.37 / 3.05 | 持平 |
| `.hnsw.mlrs` 大小（MiB / 字节） | 13.50（14,158,024 B） | **9.17（9,618,028 B）** | **-4.33 MiB (-32.1%)** |
| 就绪 `rss_ready` / 重开 `reopen_rss`（MiB） | 149.3 / 99.3 | **143.3 / 94.3** | **-6.0 / -5.0 MiB** |
| `recall@10` | 0.9470 (0.9470–0.9470) | **0.9470 (0.9470–0.9470)** | **逐轮一致** |
| `nq100` p50（ms） / 8 客户端 QPS | 7.98 / 7363.9 | **7.85 / 7664.1** | 略优 |

### 5. 关口 5：`2.5.1` 内存口径标定（3 轮）

同机 25 万行（128 维）受控对照，逐组对比 schema（是否含 `cat(INT64) + tag(VARCHAR 32)`）、批大小（`1000` / `10000`）与索引类型（`FLAT` / `AUTOINDEX`），报告 3 轮中位数与区间（单位 MiB）：

| 工况（25 万行，128 维） | flush 后 `VmRSS` | 写入+建索引 `VmHWM` | 重开 `VmRSS` | 重开 `VmHWM` |
| --- | --- | --- | --- | --- |
| `id + vec`，batch=10000，FLAT | 315.0 (312.0–317.7) | 371.2 (369.0–380.9) | **281.6 (281.3–305.6)** | 306.6 (306.6–316.6) |
| `id + vec`，batch=1000，FLAT | 280.9 (271.7–289.9) | 333.6 (331.8–335.3) | **287.6 (281.7–305.6)** | 314.4 (304.6–318.6) |
| `id + vec`，batch=10000，AUTOINDEX | 298.6 (291.9–300.9) | 416.0 (413.5–416.9) | **277.9 (277.9–297.9)** | 379.3 (375.3–379.3) |
| `id + vec + cat + tag(VARCHAR 32)`，batch=1000，FLAT | **380.3 (373.8–385.1)** | 388.3 (381.8–393.1) | **389.8 (377.6–399.8)** | 389.8 (377.6–399.8) |
| `id + vec + cat + tag(VARCHAR 32)`，batch=1000，AUTOINDEX | **391.5 (387.1–413.2)** | 432.5 (425.3–436.9) | **425.8 (407.9–431.8)** | 425.8 (407.9–431.8) |

结论：加入 `cat(INT64) + tag(VARCHAR 32)` 两个标量列后，`2.5.1` FLAT 的重开 RSS 在 25 万行上多占 **102–108 MiB**（+36%–38%），flush 后 RSS 多占 **65–99 MiB**；批大小从 1000 增至 10000 仅影响写入瞬时峰值而不改变重开常驻内存。由此完全解释了 [0041](0041-hnsw-performance.md)（722 MiB，仅 `id + v + tag(INT64)` 无 `VARCHAR`）与 [0051](0051-flush-peak-memory-performance.md)（937 MiB，含 `cat + tag(VARCHAR 32)`）的口径差异，并已收口写入 [兼容性说明](../compatibility.md#已知限制)。

## 正确性与验证

- **编译与全量 Rust / 故障注入测试**（原生 Linux x86_64 服务器验证并经远端 CI / Compare 三平台全绿复核）：
  - `cargo fmt --all -- --check` 通过；
  - 默认特性与双特性 `--features milvus-lite-core/fault-injection,milvus-lite-core/filter-parallel-test` 的 `cargo clippy --workspace --all-targets -- -D warnings` 均零告警通过；
  - 默认与 `--features fault-injection` 全量 `cargo test --workspace`，以及 `--features filter-parallel-test` 下的 `storage::visibility::partitions`、`storage::compaction`、`hnsw` 与 `flat` 单测全部通过；
  - 本地文档与工具自检：`tests/upgrade/test_upgrade_matrix.py`、`tests/ci/` 与 `tests/release/` 共 825 项全部通过（核对 [兼容性说明](../compatibility.md#降级到旧版本) 降级表结构未被破坏）。
- **核心新增与保留防线**：
  - 分区可见性：`replace_sources_uses_old_ranks_for_duplicate_seq_ties` 与 `replace_sources_rejects_invalid_inputs_atomically`（验证 `old_ranks` 跨源同 `_seq` 平局与 100% 校验前置原子性）；
  - Compaction 流式错峰：`prepare_streamed_parquet_matches_write_new_byte_for_byte_and_honors_trim_threshold`、`prepare_streamed_parquet_crosses_row_group_boundary_byte_for_byte`（采用不可压缩伪随机 `FloatVector(1024)` + 前短后长变长伪随机 `VarChar`，显式断言 `num_row_groups() >= 2` 跨 32 MiB 行组边界，默认与 `filter-parallel-test` 下与 `parquet_file::write_new` 逐字节相等）与 `prepare_cancellation_cleans_up_temporary_files`；
  - `flat::score_candidates`：`candidate_scores_match_single_scores`（全维度/全候选数/三度量/零向量/NaN 逐位等价）与 `avx2_kernels_are_bit_identical_to_the_baseline_kernels`（AVX2 4 路与 SSE2 基准直接逐位对照）；
  - HNSW 确定性与 CSR v2：既有 3 条固定摘要单测（`0x39e74349c62af0a4`、`0x9466f9d67fbee1e7`、`0x235724962902a104`）在 `BuilderGraph` 上一字不改全部通过，并逐节点逐层校验 `BuilderGraph` 与转换后的 CSR `Graph` 邻接切片一致；`scratch_epoch_wraparound_clears_tags_without_false_hits`（异查询跨 255 → 0 → 1 绕回并自断言绕回前残留 `tag == 1`）、`greedy_exhausting_budget_and_u64_max_limit_do_not_overflow`、强制辅助线程 panic 测试 `a_panicking_worker_propagates_after_the_others_join`、`file_round_trip_and_every_mismatch_invalidates`（含 v1 旧版本号拒绝）与 24 项畸形 CSR 结构变异测试 `structurally_invalid_files_with_valid_checksums_are_rejected`（全部 7 条规则均有无遮蔽用例）。
- **变异检查（8/8 全部实测捕获并回滚）**：
  1. `partitions.rs::replace_sources` 用新 `rank`（`self.winners`）替换 `self.winners_with_ranks(&old, &old_ranks)` → `replace_sources_uses_old_ranks_for_duplicate_seq_ties` 失败；
  2. `compaction.rs::write_output_streamed` 将 `FLUSH_WRITE_ROWS` 分别改为 `5000`（破坏 `write_batch_size`）与 `5120`（对齐 `1024` 但不对齐 `4096`）→ `prepare_streamed_parquet_crosses_row_group_boundary_byte_for_byte` 均失败；
  3. `hnsw.rs::Scratch::reset` 去掉 `self.tags.fill(0)` → `scratch_epoch_wraparound_clears_tags_without_false_hits` 失败；
  4. `hnsw.rs::Graph::is_well_formed` 去掉 `upper_nodes` 严格升序检查 → `structurally_invalid_files_with_valid_checksums_are_rejected` 失败；
  5. `hnsw.rs::Graph::is_well_formed` 去掉上层边目标 `lvl >= layer` 检查 → `structurally_invalid_files_with_valid_checksums_are_rejected` 失败；
  6. `hnsw.rs::relinked` 破坏缓存态 `cands.len() < cap` 尾部追加分支 → `large_graph_is_identical_across_platforms` 固定摘要失败；
  7. `hnsw.rs::relinked` 破坏 `news` 顺序重选（逆序）→ `large_graph_is_identical_across_platforms` 固定摘要失败。
- **远端 GitHub Actions（`4fe17d3`）**：
  - `CI`（[49620256532](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/49620256532)）：12/12 `success`（Linux x86_64/ARM64、macOS-15、MSRV/Windows、`python-2.6.19` / `python-3.0.5`，3 条 HNSW 固定摘要与 `score_candidates` 逐位等价在 x86_64 与 ARM64 双架构全部通过）；
  - `Compare`（[49620256644](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/49620256644)）：12/12 `success`（全平台 `diff-2.6`、`diff-3.0`、`interop` Arrow 15/25/26 与 `jieba`）。
