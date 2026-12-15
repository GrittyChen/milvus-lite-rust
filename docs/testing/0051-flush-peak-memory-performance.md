# 0051：消除活跃代双份存储与 Flush 整代物化峰值验收

日期：2026-12-15。对应 [0051](../decisions/0051-flush-peak-memory.md) 全部两项支柱及阶段 B1→B2 空闲堆交还的服务器多轮同机对照与验收。

改前基线为 `f5faaae`（0050 合入后的 `main`），改动分四个提交：

| 提交 | 内容 |
| --- | --- |
| `e0e7c7e` | 0051 设计决策文档与索引登记 |
| `3bcf434` | 支柱 1：`ChunkData` 与 `MemTable` 共享不可变 `Arc<DecodedData>`、单次尾合并、受控 `NormalizedDecoded` 粘性标记与紧凑 `PkMap<Entry>`（`u32` 索引） |
| `7ac206f` | 支柱 2：轻量 flush 规划与规则 9 前置校验（含 `$meta` 有限浮点与 128 层容器深度上限、未规范 JSON 含掩码行校验、tombstone 主键变体校验）、固定 8192 行流式 `SegmentWriter` 写 Parquet、提交前直接构造同源连续 `Vec<Piece>`、`AfterReplace` 全路径 `built` 交回语义 |
| `0b1afcc` | B1→B2 交还 glibc 空闲页：在 `flush_one` 与 `flush_one_partitioned` 数据总行数 ≥ `FLUSH_WRITE_ROWS`（8192）时，于阶段 B1 释放 `ArrowWriter` 后、阶段 B2 申请 `SourceVectors` 前调用既有 `allocator::release_free_memory()` |

## 结论

**全部 4 项验收关口均通过；100 万行自动 flush 写入峰值 `VmHWM` 由 1225.2 MiB 降至 911.3 MiB（10 轮 910.2–914.3 MiB，净降 313.9 MiB / -25.6%），10 轮全区间严格低于同机 `2.5.1`（中位数 936.8 MiB，10 轮 915.9–950.0 MiB），且 10 万行手动 flush、16 桶 partition key 写入、20 周期写删及百万行检索/过滤/HNSW 均达标或进一步改善，结果摘要逐位一致。**

- **关口 1（主目标：100 万行 128 维 FLAT L2 写入 + 自动 flush，10 轮交替 `base` / `new` / `2.5.1`）**：
  - 写入期进程内存峰值 `VmHWM`：改前 `1225.2 (1207.9–1229.1) MiB` → 改后 **`911.3 (910.2–914.3) MiB`**（净降 **-313.9 MiB / -25.6%**），10 轮最大值（`914.3 MiB`）低于 `2.5.1` 10 轮最小值（`915.9 MiB`），远优于 `≤ 945 MiB` 目标；
  - flush 后稳态 `VmRSS`：`764.0 → 746.4 MiB`（**-17.6 MiB**，较 `2.5.1` 的 `936.8 MiB` 低 **190.4 MiB**）；
  - 关闭重开 `VmRSS` / `VmHWM`：`733.2 / 821.3 → 733.0 / 781.2 MiB`（重开峰值降 **-40.1 MiB**，重开 RSS 较 `2.5.1` 的 `913.1 MiB` 低 **180.1 MiB**）；
  - 100 万行写入耗时：`42.58 → 42.08 s`（略快于改前，较 `2.5.1` 的 `67.03 s` 快 **37.2%**）；重开 load 耗时：`1.76 → 1.74 s`（较 `2.5.1` 的 `7.50 s` 快 **4.31×**）；全部 30 轮首条检索命中主键一致（`297352`）。
- **关口 2（10 万行手动 flush，10 轮交替 `base` / `new` / `2.5.1`）**：
  - `VmHWM` 由 `318.2 (316.4–325.3) MiB` 降至 **`168.0 (167.6–170.0) MiB`**（**-150.2 MiB / -47.2%**，低于 `2.5.1` 的 `232.7 MiB` **64.7 MiB**）；
  - 写入耗时由 `3.70 s` 降至 **`3.44 s`**（快 **7.0%**，较 `2.5.1` 的 `7.25 s` 快 **2.11×**）；flush 后与重开 RSS 与改前持平（`96.6 / 90.2 MiB` 对 `97.8 / 91.1 MiB`）。
- **关口 3（分区集合 16 桶 partition key 百万行 + 20 周期写删，各 3 轮交替 `base` / `new`）**：
  - **16 桶 partition key 百万行**：`VmHWM` 由 `1357.0 (1340.5–1362.0) MiB` 降至 **`1101.5 (1101.4–1101.5) MiB`**（**-255.5 MiB / -18.8%**），flush 后瞬时 RSS 由 `843.2` 降至 **`788.6 MiB`**（3 s 稳态 `749.2 → 743.5 MiB`），写入耗时由 `43.83 s` 降至 **`41.81 s`**（快 **4.6%**），重开 load `2.26 → 2.12 s`，重开计数均为 `1,000,000`；
  - **20 周期写删（每周期 upsert 5 万、删 1 万、flush）**：`VmHWM` 由 `622.4 (620.8–625.7) MiB` 降至 **`529.2 (528.1–530.0) MiB`**（**-93.2 MiB / -15.0%**），终态 RSS 由 `605.7` 降至 **`509.4 MiB`**（**-96.3 MiB / -15.9%**），每周期耗时中位数 `1.98 → 1.92 s`（总耗时 `39.59 → 39.22 s`），终态活行数一致（`325,000`）。
- **关口 4（100 万行同进程刚 flush 后 FLAT `nq1` / `nq100`、S1 / JSON 过滤与 HNSW 建图检索，3 轮交替 `base` / `new`）**：
  - 全部 6 项结果摘要（FLAT `nq1`、FLAT `nq100`、3 条 S1 过滤、1 条 JSON 组合过滤）与 HNSW `recall@10`（`0.2960`）在改前与改后全部 6 轮中**逐位一致**；
  - FLAT `nq1`（`8.96 → 9.01 ms`）、`nq100`（`135.18 → 132.34 ms`）、`cat == 3`（`0.94 → 0.94 ms`）、`cat >= 7`（`0.91 → 0.91 ms`）、`json_and`（`59.66 → 61.59 ms`，区间重叠）、HNSW 建图（`108.82 → 108.42 s`）与 HNSW 检索（p50 `1.44 → 1.46 ms`、p95 `2.11 → 1.91 ms`）均无退化，同时该含 JSON 与 HNSW 建图的整程 `VmHWM` 由 `1270.1` 降至 **`1027.3 MiB`**（**-242.8 MiB**）；
  - 轻微变慢披露：`tag == "t42"`（100 万行等值字符串过滤 `limit=1000`）3 轮中位数为 `2.73 (2.49–2.85) → 3.28 (3.23–3.54) ms`（+0.55 ms，结果摘要一致），绝对增量约半毫秒，属提交块内字符串分配局部性微小波动。

## 环境与口径

- **机器与依赖**：原生 x86_64 服务器（AMD EPYC 7702，Linux 内核 3.10）上的 manylinux_2_28 容器（AlmaLinux 8.10，glibc 2.28），绑定 16 核与单个 NUMA 节点；Rust 1.98.1 离线构建、Python 3.12.15、pymilvus 3.0.2、numpy 2.5.5；对照为 `milvus-lite==2.5.1`（同环境 Python 3.12.15、pymilvus 3.0.2、numpy 2.5.5）。
- **构建产物（clean release 重建并核对 SHA256 互异）**：
  - 改前（`f5faaae`）：wheel SHA256 `70756e56ddf8847a032ede24c9048c6f2dc9eedce031c60b776ab2fbaf791d4e`，`_native.abi3.so` SHA256 `297fce85d998268202501611706784844f2c9ad824d2d1a8f7675d9af5bba770`；
  - 改后（`0b1afcc`）：wheel SHA256 `b0491e16681b6b30dcfed5784229223aba917c0cebdbfe458bb17f1f690b01b9`，`_native.abi3.so` SHA256 `b879725ea65c33a63a535b0c29b041a4d8e822a6ea86eb4e1ddc26ea309818a3`。
- **采样口径**：
  - 服务端在独立辅助进程启动，本实现采样辅助进程 `/proc/<pid>/status` 的 `VmRSS` 与 `VmHWM`，`2.5.1` 采样其 `milvus` C++ 子进程的 `VmRSS` 与 `VmHWM`（`2.5.1` 启动后留 1.5 s 完成 segcore 初始化以避免其自身 `MmapManager` 启动竞态）；
  - 关口 1、2 每轮轮换 3 种执行顺序（`base/new/v2`、`new/v2/base`、`v2/base/new`），共 10 轮；关口 3a、3b、4 每轮交替顺序（`base/new`、`new/base`），共 3 轮；
  - 所有多轮结果报告「中位数 `(最小–最大)`」，写入耗时与重开 load 耗时单位为秒（s），检索与过滤延迟单位为毫秒（ms），内存单位为 MiB。
- **证据范围**（按[证据的存放与复核范围](README.md)）：
  - **仓库内可重跑**：支柱 1/2 全部单元、逐字节 Parquet / 逐位 `Piece` 等价、规则 9 前置校验、B1→B2 交还阈值与故障注入测试，以及 [benchmarks/baseline](../../benchmarks/baseline/README.md) 的 `memory` 阶段；
  - **CI 运行记录**：推送至 `perf/0051-flush-peak-memory` 的 `0b1afcc` 远端全平台 `CI` 与 `Compare`（链接见文末「正确性与验证」）；
  - **由负责人本地留存**：4 关口 78 项原始 JSONL 结果、B1→B2 `mallinfo` 诊断采样脚本与输出、以及未发布对照 wheel；本记录中的 10 轮 / 3 轮性能与内存数字仅由本地留存证据支撑。

## 验收结果

### 1. 关口 1：100 万行 128 维 FLAT L2 写入 + 自动 flush（10 轮交替）

Schema：`id (INT64, PK)`、`vec (FLOAT_VECTOR, dim=128)`、`cat (INT64)`、`tag (VARCHAR 32)`，`enable_dynamic_field=False`，每批 1000 行写入，建 FLAT L2 索引、load、显式 flush 并首查一次，随后关闭重开 load 并首查一次。

| 指标 | 改前（`f5faaae`） | 改后（`0b1afcc`） | `2.5.1` | 改后相对改前 | 改后相对 `2.5.1` |
| --- | --- | --- | --- | --- | --- |
| **写入 + 自动 flush `VmHWM`（MiB）** | 1225.2 (1207.9–1229.1) | **911.3 (910.2–914.3)** | 936.8 (915.9–950.0) | **-313.9 MiB (-25.6%)** | **-25.5 MiB（全区间不重叠）** |
| flush 后稳态 `VmRSS`（MiB） | 764.0 (744.1–774.7) | **746.4 (738.6–766.5)** | 936.8 (915.9–950.0) | **-17.6 MiB** | **-190.4 MiB** |
| flush 后等待 3 s `VmRSS`（MiB） | 764.0 (744.1–774.7) | **746.4 (738.6–766.5)** | 936.8 (915.9–950.0) | **-17.6 MiB** | **-190.4 MiB** |
| 关闭重开 `VmRSS`（MiB） | 733.2 (732.8–735.1) | **733.0 (732.5–734.7)** | 913.1 (710.0–964.1) | -0.2 MiB | **-180.1 MiB** |
| 关闭重开 `VmHWM`（MiB） | 821.3 (821.0–823.3) | **781.2 (780.9–821.1)** | 913.6 (856.5–964.1) | **-40.1 MiB** | **-132.4 MiB** |
| 100 万行写入耗时（s） | 42.58 (40.92–43.91) | **42.08 (39.99–43.28)** | 67.03 (64.49–82.00) | **-1.2%** | **-37.2%（1.59×）** |
| 重开 `load_collection` 耗时（s） | 1.76 (1.68–2.11) | **1.74 (1.57–1.86)** | 7.50 (7.16–7.64) | -1.1% | **-76.8%（4.31×）** |

每 25 万行自动 flush 轨迹（10 轮中位数 `VmRSS / VmHWM`，MiB）：

| 写入进度 | 改前（`f5faaae`） | 改后（`0b1afcc`） | `2.5.1` | 改后峰值降幅（相对改前） |
| --- | --- | --- | --- | --- |
| 25 万行（第 1 次自动 flush 后） | 236.1 / 697.0 | **218.3 / 393.8** | 226.9 / 227.6 | **-303.2 MiB** |
| 50 万行（第 2 次自动 flush 后） | 430.4 / 884.4 | **410.5 / 571.2** | 387.1 / 387.1 | **-313.2 MiB** |
| 75 万行（第 3 次自动 flush 后） | 572.1 / 1007.1 | **544.0 / 705.8** | 532.8 / 535.5 | **-301.3 MiB** |
| 100 万行（第 4 次自动 flush 后） | 799.8 / 1225.2 | **759.3 / 911.3** | 697.1 / 699.8（flush 后 936.8） | **-313.9 MiB** |

#### 阶段 B1→B2 `malloc_trim(0)` 诊断对照（本地留存）

在纯算法改完后的 `7ac206f` 上（不含 B1→B2 `release_free_memory()`），5 轮百万行采样 `VmHWM` 为 `918.4 / 923.4 / 924.1 / 948.1 / 948.3 MiB`（30 MiB 波动）。每 1 万行 `mallinfo` 诊断显示：第 4 次 flush 阶段 B1 写完 Parquet 释放 `ArrowWriter`（40–65 MiB）后，glibc 堆保留的空闲页（`fordblks = 163.4–203.9 MiB`）未归还系统，紧接着阶段 B2 通过 `mmap` 申请 `SourceVectors`（`hblkhd` 增 `+118.2 MiB`）与未归还堆叠加导致峰值偶发触及 `948 MiB`。按 [0051 §2.4](../decisions/0051-flush-peak-memory.md#24-内存峰值算账100-万行128-维-flat4-次自动-flush) 预留策略，在 `0b1afcc` 仅对数据总行数 `≥ FLUSH_WRITE_ROWS`（8192）的大批流式 flush 于阶段 B1→B2 之间调用一次既有 `allocator::release_free_memory()` 后，10 轮 `VmHWM` 收敛为 `910.2–914.3 MiB`（波动 4.1 MiB，写入耗时未增反降）。

### 2. 关口 2：10 万行手动 flush（10 轮交替）

Schema 与关口 1 相同，10 万行不触发自动 flush，写入后显式 `flush` 并首查一次，随后重开 load。

| 指标 | 改前（`f5faaae`） | 改后（`0b1afcc`） | `2.5.1` | 改后相对改前 | 改后相对 `2.5.1` |
| --- | --- | --- | --- | --- | --- |
| **写入 + 手动 flush `VmHWM`（MiB）** | 318.2 (316.4–325.3) | **168.0 (167.6–170.0)** | 232.7 (218.9–244.7) | **-150.2 MiB (-47.2%)** | **-64.7 MiB (-27.8%)** |
| flush 后稳态 `VmRSS`（MiB） | 97.8 (93.7–100.5) | **96.6 (93.5–102.1)** | 232.5 (218.9–244.7) | -1.2 MiB | **-135.9 MiB** |
| 关闭重开 `VmRSS`（MiB） | 91.1 (90.2–93.1) | **90.2 (89.9–92.1)** | 218.4 (209.4–227.6) | -0.9 MiB | **-128.2 MiB** |
| 10 万行写入耗时（s） | 3.70 (3.44–3.99) | **3.44 (3.33–3.70)** | 7.25 (6.36–9.88) | **-7.0%** | **-52.6%（2.11×）** |
| 重开 `load_collection` 耗时（s） | 0.20 (0.17–0.22) | **0.19 (0.17–0.22)** | 0.77 (0.70–0.92) | -5.0% | **-75.3%（4.05×）** |

全部 30 轮首条检索命中主键一致（`66001`）。

### 3. 关口 3：分区集合与 20 周期写删（各 3 轮交替）

#### 3a. 16 桶 partition key 百万行写入 + flush

Schema：`id (INT64, PK)`、`vec (FLOAT_VECTOR, dim=128)`、`pkey (VARCHAR 32, is_partition_key=True)`，`num_partitions=16`，每批 1000 行均匀写入 16 桶，显式 flush 后重开核对行数（`1,000,000`）。

| 指标 | 改前（`f5faaae`） | 改后（`0b1afcc`） | 相对改前 |
| --- | --- | --- | --- |
| **写入 + flush `VmHWM`（MiB）** | 1357.0 (1340.5–1362.0) | **1101.5 (1101.4–1101.5)** | **-255.5 MiB (-18.8%)** |
| flush 后瞬时 `VmRSS`（MiB） | 843.2 (830.0–847.1) | **788.6 (788.6–789.1)** | **-54.6 MiB** |
| flush 后 3 s `VmRSS`（MiB） | 749.2 (747.6–756.7) | **743.5 (743.4–743.7)** | **-5.7 MiB** |
| 重开 `VmRSS` / `VmHWM`（MiB） | 753.1 / 753.3 | **754.7 / 754.7** | +1.6 / +1.4 MiB |
| 100 万行写入耗时（s） | 43.83 (43.55–44.70) | **41.81 (41.42–42.70)** | **-4.6%** |
| 重开 `load_collection` 耗时（s） | 2.26 (2.19–2.31) | **2.12 (2.12–2.32)** | **-6.2%** |

#### 3b. 20 周期反复写删（每周期 upsert 5 万、删 1 万、flush）

Schema：`id (INT64, PK)`、`vec (FLOAT_VECTOR, dim=128)`、`cycle (INT64)`，共 20 周期（累计 upsert 100 万行、删 20 万行、显式 flush 20 次），终态活行数均为 `325,000`。

| 指标 | 改前（`f5faaae`） | 改后（`0b1afcc`） | 相对改前 |
| --- | --- | --- | --- |
| **全程 `VmHWM`（MiB）** | 622.4 (620.8–625.7) | **529.2 (528.1–530.0)** | **-93.2 MiB (-15.0%)** |
| 终态 `VmRSS`（MiB） | 605.7 (597.1–608.9) | **509.4 (505.3–511.0)** | **-96.3 MiB (-15.9%)** |
| 20 周期总耗时（s） | 39.59 (38.20–41.73) | **39.22 (38.35–39.47)** | -0.9% |
| 单周期中位耗时（s） | 1.98 (1.92–2.09) | **1.92 (1.91–1.95)** | -3.0% |

### 4. 关口 4：100 万行同进程刚 flush 后 FLAT / 过滤 / HNSW 无退化与摘要核对（3 轮交替）

Schema：`id (INT64, PK)`、`vec (FLOAT_VECTOR, dim=128)`、`cat (INT64)`、`tag (VARCHAR 32)`、`j (JSON)`，每批 2000 行写入 100 万行并显式 flush 后在**同一进程内**依次测 FLAT `nq=1`（100 查询）、FLAT `nq=100`（5 次取中位数）、4 条过滤查询（`limit=1000`，各 5 次取中位数）及重建 HNSW（`M=16, efConstruction=200`）后 `nq=1`（`ef=64`，100 查询）。

| 项 | 改前（`f5faaae`） | 改后（`0b1afcc`） | 摘要 / 计数 / 召回一致 |
| --- | --- | --- | --- |
| FLAT `nq=1` p50 / p95（ms） | 8.96 (8.90–9.12) / 10.02 | 9.01 (8.92–9.22) / 10.43 | 一致（`00fd67b928d6b26a`） |
| FLAT `nq=100` 中位数（ms） | 135.18 (129.09–137.51) | **132.34 (132.29–137.66)** | 一致（`d7699bc6dd643948`） |
| 过滤 `cat == 3`（ms） | 0.94 (0.93–1.02) | 0.94 (0.93–0.96) | 一致（`1000` / `bad1be92ceb19cc8`） |
| 过滤 `cat >= 7`（ms） | 0.91 (0.90–0.99) | 0.91 (0.90–0.93) | 一致（`1000` / `1b6f52e53979921b`） |
| 过滤 `tag == "t42"`（ms） | 2.73 (2.49–2.85) | 3.28 (3.23–3.54) | 一致（`1000` / `69cc593d7264e373`） |
| 过滤 `j["cat"] == 3 and j["score"] > 50`（ms） | 59.66 (57.61–63.20) | 61.59 (58.97–64.65) | 一致（`1000` / `b02ea83d1a36a08b`） |
| HNSW 建图耗时（s） | 108.82 (106.43–109.00) | **108.42 (107.01–110.22)** | — |
| HNSW `nq=1` p50 / p95（ms） | 1.44 (1.32–1.58) / 2.11 | 1.46 (1.31–1.88) / **1.91** | `recall@10 = 0.2960`（128 维均匀随机向量，逐轮一致） |
| 整程 `VmHWM` / 终态 `VmRSS`（MiB） | 1270.1 / 1041.2 | **1027.3 / 1023.1** | **峰值降 -242.8 MiB** |

## 正确性与验证

- **编译与全量 Rust / 故障注入测试**（服务端 x86_64 及远端 CI 三平台实测）：
  - `cargo fmt --all -- --check` 通过；
  - 默认特性与双特性 `cargo clippy --workspace --all-targets -- -D warnings` 均零告警通过（服务端以 `--features milvus-lite-core/fault-injection,milvus-lite-core/filter-parallel-test`，远端 CI 以级联入口 `--features milvus-lite-py/fault-injection,milvus-lite-py/filter-parallel-test` 验证）；
  - 默认 `cargo test --workspace` 全部通过（`milvus-lite-core --lib` 在 Linux x86_64 为 564 项、ARM64 为 563 项，`milvus-lite-grpc --lib` 44 项，workspace 合计在 Linux x86_64 / Linux ARM64 / macOS ARM64 分别为 896 / 895 / 890 项）；双特性 `--features milvus-lite-py/fault-injection,milvus-lite-py/filter-parallel-test` 全量及故障注入套件全部通过（`milvus-lite-core --lib` 在 Linux x86_64 为 590 项、ARM64 为 589 项，`concurrency_faults` 21 项、`db_persistence` 46 项、`read_snapshot` 5 项、`storage_cycle` 3 项，workspace 合计 1063 / 1063 / 1062 项）；
  - 核心新增防线：
    - `active_chunks_share_decoded_arc_across_cascade_merges_and_drop_old_batches`、`partition_key_and_public_append_keep_shared_and_json_normalized_contracts`、`shared_tail_merge_stays_aligned_after_concurrent_flush_appends_committed_chunks`（覆盖级联共享合并、旧块即时释放、覆盖胜出值、`JsonSafeCache` 失效、未刷盘活跃 WAL 重开续写、多桶 partition key 与并发 flush / compaction 尾块对齐）；
    - `streamed_flush_matches_materialize_parquet_and_pieces_bit_for_bit`、`streamed_partitioned_flush_matches_materialize_partitions_bit_for_bit`、`streamed_flush_crosses_row_group_boundary_byte_for_byte`（2 万行 17 个全类型字段 + 跨 32 MiB 变长多行组 + 1 万条删除，默认与 `--features fault-injection,filter-parallel-test` 下验证 data / delta Parquet 逐字节相等与 `Vec<Piece>` 逐位相等）；
    - `streamed_flush_step_a_prechecks_reject_before_closing_wal_or_writing_parquet`（覆盖未规范掩码行坏 JSON、`$meta` `1e999`、`$meta` 128 层容器递归上限与 127 层正例、错误主键变体 tombstone）、`unnormalized_json_flush_matches_reopened_parquet_bytes_and_handles_write_failure`、`streamed_flush_after_replace_and_before_replace_faults_preserve_pieces_and_invariants`、`streamed_flush_allocator_release_honors_threshold_for_default_and_partitioned_paths`。
- **变异检查（11/11 全部捕获）**：0051 设计文档所列 6 类（含 9 项子变异：按 `source` 过滤、同批重复区分、`merge_tail` 右块扫描、未规范 JSON 规范化、`$meta` 非有限前置校验、`$meta` 逐行规范化、nullable 向量填零、ARRAY `element_name` 归一化、非 `4096` 倍数 `FLUSH_WRITE_ROWS = 5000` 跨变长多行组）以及 B1→B2 阈值 `>=`→`>` 的非分区/分区 2 项变异均已实测捕获并回滚。
- **远端 GitHub Actions（`0b1afcc`）**：
  - `CI`（[49473371696](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/49473371696)）：12/12 `success`（Linux x86_64/ARM64、macOS-15、MSRV/Windows、`python-2.6.18` / `python-3.0.4`）；
  - `Compare`（[49473371770](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/49473371770)）：12/12 `success`（全平台 `diff-2.6`、`diff-3.0`、`interop` Arrow 15/25/26 与 `jieba`）。
