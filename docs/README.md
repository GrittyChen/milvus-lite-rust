# 文档索引

本目录是用户文档、设计决策、验收与调查记录、发行文档的入口。查某个主题时先在本页找到编号，再读对应文档；进展以决策文档开头的「状态」与验收记录为准，本页不记录进展。

- 用户文档：[使用说明](usage.md)（安装细节、平台与验收范围、命令行与导出、停止与恢复、后台维护与内存、性能）与[兼容性说明](compatibility.md)（支持范围、与官方 3.x 的差异、索引、未实现清单、已知限制、降级）。项目入口是根目录的 [README](../README.md)。
- [decisions/](decisions/)：设计决策，按编号 `NNNN-主题.md`，新决策取下一个编号并在下表加一行。
- [testing/](testing/)：验收与调查记录。证据的分类、谁能复核与记录的写法见 [testing/README.md](testing/README.md)。
- [releases/](releases/)：各版本的发行说明与候选方案，以及[版本台账](releases/consumed-versions.json)。

## 设计决策

| 编号 | 查什么时看 | 验收与调查记录 |
| --- | --- | --- |
| [0001](decisions/0001-refactor-baseline.md) | 为什么以 3.x 而非 2.5.1 为基础；两代架构对比、3.x 的耗时归属；Rust 实现的性能约束 | |
| [0002](decisions/0002-data-dir-compat.md) | 数据目录与 3.x 互通的范围；共享文件的约束（约束 8：分词与 BM25 逐位一致）；索引文件共存规则；跨实现验证矩阵 | |
| [0003](decisions/0003-in-process-server-lifecycle.md) | 进程内服务的生命周期：同路径复用、进程退出时的停止与持久化、fork 后的处理、与 3.x 的差异 | |
| [0004](decisions/0004-m1-scope.md) | M1 范围、阶段性对外差异、验收标准；距离类的默认误差 | |
| [0005](decisions/0005-search-thread-model.md) | 检索的线程模型：RPC 与计算池的分工、计算任务的约束、锁的边界、停服与 fork 下的计算池 | |
| [0006](decisions/0006-m2-scope.md) | M2 范围；3.x 存储层的实测事实与缺陷；与 3.x 的差异；持久化保证（第 19 项）；依赖评估（第 24 项） | [M2 验收](testing/m2-acceptance.md)、[功能与故障证据](testing/m2-correctness.md)、[性能总结](testing/m2-performance-summary.md)、[S1 过滤性能](testing/s1-performance.md) |
| [0007](decisions/0007-m2-storage-engine.md) | 存储引擎结构、取锁顺序、快照与有效位图；WAL、flush、drop 与关闭的提交和失败协议；重复 `_seq` 的平局规则 | |
| [0008](decisions/0008-first-release-scope.md) | 首次发布的最小范围与验收；首发与 3.x 的平台差异（Windows） | |
| [0009](decisions/0009-top-level-dynamic-filter.md) | 顶层动态字段过滤 | |
| [0010](decisions/0010-compaction-and-tombstone-gc.md) | 首发 compaction、正常关闭排空、tombstone GC | [合并验收](testing/compaction-correctness.md) |
| [0011](decisions/0011-committed-delete-state.md) | 独立的已提交删除状态 | 同上 |
| [0012](decisions/0012-cli-server.md) | CLI server 的参数、工作者、信号与停服错误 | [CLI 验收](testing/cli-correctness.md) |
| [0013](decisions/0013-first-release-platform-and-packaging.md) | 首发平台、PID 1、发行物验收；候选阶段决策（发布渠道依 0042 修订为 GitHub Release 加 PyPI、公开地址；候选执行见 0021，Intel Mac 为标准层） | [首发准备验收](testing/first-release-acceptance.md) |
| [0014](decisions/0014-index-definitions-and-filter-expressions.md) | 索引定义、DropIndex 与过滤表达式；删除意图与实施验收矩阵 | [索引定义](testing/index-definitions-acceptance.md)、[过滤表达式](testing/filter-tree-acceptance.md)、[收口](testing/0014-compatibility-closure.md) |
| [0015](decisions/0015-nullable-defaults-and-array.md) | 标量 nullable、默认值与 ARRAY；向量 nullable 延后；真值矩阵与前后兼容 | [调查](testing/0015-schema-investigation.md)、[A 验收](testing/0015-scalar-nullable-acceptance.md)、[A 修复](testing/0015-scalar-nullable-review-fixes.md)、[JSON 写入回归](testing/0015-json-write-regression.md)、[B 验收](testing/0015-array-acceptance.md)、[与 0016 的跨平台验收（含 SDK 临时端口复用的缓存隔离）](testing/0015-0016-cross-platform-acceptance.md) |
| [0016](decisions/0016-query-iteration-and-range-search.md) | Query iterator 与 range search；分区调查结论及冻结边界 | [iterator 验收](testing/0016-query-iterator-acceptance.md)、[range 验收](testing/0016-range-search-acceptance.md)、[分区调查](testing/0016-partition-investigation.md) |
| [0017](decisions/0017-partitions.md) | 显式分区（A：目录安全、按选择集可见性、Drop 保留全局删除）与 partition key（B） | A：[设计调查](testing/0017-partition-design-investigation.md)、[可见性组件](testing/0017-visibility-component.md)、[验收](testing/0017-partition-acceptance.md)、[评审修复](testing/0017-partition-review-fixes.md)；B：[调查](testing/0017-partition-key-investigation.md)、[验收](testing/0017-partition-key-acceptance.md)、[性能](testing/0017-partition-key-performance.md)；[非 key 重复主键 Upsert](testing/0017-non-key-upsert-fix.md)、[跨平台](testing/0017-cross-platform-acceptance.md) |
| [0018](decisions/0018-json-write-normalization.md) | JSON 写入优化：复用已规范化 JSON 构造 WAL | [调查](testing/0018-json-write-investigation.md)、[验收](testing/0018-json-write-acceptance.md)、[诊断工具](../benchmarks/json-write/diagnostics/README.md) |
| [0019](decisions/0019-test-sharding.md) | 候选测试的并行编排与确定性分片 | [试点](testing/0019-pilot-acceptance.md) |
| [0020](decisions/0020-continuous-integration.md) | 持续集成：快速层与对照层、零跳过与汇总判定、`ci-pass` / `compare-pass`、推送方式、重新计数、不纳入 CI 的候选内容；判定层不加 retry；停服路径段错误的风险接受（适用范围与停止条件见调查记录） | [试点](testing/0020-ci-pilot.md)、[停服段错误调查](testing/shutdown-segfault-investigation.md)、[工作流与固定依赖](../.github/ci/README.md) |
| [0021](decisions/0021-release-build-in-ci.md) | 在 CI 中构建与验收发行物：冻结身份、候选结果、版本消费、来源证明、禁止签发后重跑、传输层有限重试（第 11 条）；触发、前置检查与范围已部分由 0044 取代；0013 的本地流程只作诊断 | [试点](testing/0021-release-pilot.md) |
| [0022](decisions/0022-pre-signing-preservation-gate.md) | 签发前的候选保全门闩（已由 0044 第 9 条取消） | [试点](testing/0022-gate-pilot.md) |
| [0023](decisions/0023-aliases-rename-truncate-databases.md) | 别名、改名、清空与集合属性（A：清空与改名的私有意图与提交协议）；多数据库（B：数据库注册表、五个数据库 RPC、`db_name` 路由、属性与隔离）；锁与测试矩阵；跨数据库改名返回 UNIMPLEMENTED | [A 验收](testing/0023-a-acceptance.md)、[B 验收](testing/0023-b-acceptance.md) |
| [0024](decisions/0024-group-by-search.md) | 分组检索的候选窗口、offset 切片、空值组与参数真值；两个不复制的 3.x 缺陷 | [验收](testing/0024-group-by-acceptance.md) |
| [0025](decisions/0025-timestamptz-and-timezone.md) | TIMESTAMPTZ 与 `timezone` 属性：UTC 微秒值、ISO 解析与输出、时区优先级与 `fold=0`、`time_fields`、请求时区的两个校验点与错误先后、毒化整数、内置 tzdata（jiff） | [验收](testing/0025-timestamptz-acceptance.md) |
| [0026](decisions/0026-rerank-and-hybrid-search.md) | HybridSearch 与 rerank（RRF / Weighted / boost / decay）：三个协议表面、分数契约、候选窗口、错误先后 | [验收](testing/0026-rerank-hybrid-acceptance.md) |
| [0027](decisions/0027-reference-3.2.2-upgrade.md) | 参照从 v3.2.1 升级到 `1320d26` 的对外差异；flush 字节预算 | |
| [0028](decisions/0028-multi-vector-fields.md) | 多向量字段：按字段的内存范数、写入检查、登记差异、WAL 中 null 行不按截断处理 | |
| [0029](decisions/0029-text-match.md) | standard 分词与 `text_match`：固定 Unicode 表、hybrid 回退、`analyzer_params` 的判定与持久化 | |
| [0030](decisions/0030-sparse-vectors.md) | 稀疏向量与 IP：打包字节的存储与解码、SPARSE_INVERTED_INDEX 的定义与调参项、惰性倒排的缓存与作废、排序键与错误先后、带分区时先全局判版本 | |
| [0031](decisions/0031-bm25.md) | BM25 function 与全文检索：校验与持久化、分词器、度量换算、按 segment 的统计与 float32 打分 | [验收](testing/0031-bm25-acceptance.md) |
| [0032](decisions/0032-arithmetic-filters.md) | 过滤中的算术：pyarrow / Python / hybrid 三条求值路线、资源上限 | [验收](testing/0032-arithmetic-acceptance.md) |
| [0033](decisions/0033-hybrid-dynamic-inference.md) | hybrid 动态列类型推断对 pyarrow 的复刻；Arrow 15 / 25 的版本差异 | |
| [0034](decisions/0034-geometry.md) | GEOMETRY 字段与几何谓词：WKT 接受范围、求值语义、CPython 3.12 的 `math.hypot` | |
| [0035](decisions/0035-function-chains.md) | 公共 function chain：执行位置、解码与校验先后、各算子求值、`order_by_fields` 的冲突判定、投影合同、三项登记差异、2.6 线的测试机制与“改后复制”的边界 | |
| [0036](decisions/0036-jieba.md) | jieba 分词：jieba-rs 与 0.42.1 的差异及包装层、用户词与上限、3.x 目录的打开口径、参照环境的受控构建 | |
| [0037](decisions/0037-dump.md) | `milvus-lite dump` 导出：3.x 的行为与实测、五处 3.x 缺陷的修正（function 输出、ARRAY VARCHAR、批大小 0、写文件失败、非有限浮点）、失败清理与信号、`tests/dump` 的依赖环境与发行阶段 | |
| [0038](decisions/0038-nullable-dense-vectors.md) | nullable 稠密向量：3.x 写入时换成零向量的实测、按真实 Milvus 语义存为 Arrow null 的决策、pyarrow 低于 26 时 3.x 打不开的互通代价、解码三种形态与整批为空、检索排除、紧凑输出、`ref26` 互通环境 | |
| [0039](decisions/0039-release-speedup.md) | 发行提速（决策 A 已由 0044 取代）：签发路径（头部、最后两个 job、签发工具的 import 闭包）相对已发布基线未变时演练可选、基线规则、候选结果格式 2 的 `dry_run_basis`；测试 job 直接取构建产物与已测摘要交叉核对；macOS 按平台限流；差分会话组只测量 | [试点](testing/0039-release-speedup-pilot.md) |
| [0040](decisions/0040-reclaim-superseded-rows.md) | （搁置）回收被已提交新版本或已提交删除覆盖的旧版本行：写删负载下内存增长的定位与 3.x 对照、单文件重写的设计与原型数据、三方写删基线（本实现已低于 2.5.1）、重启条件与重启前须处理的评审事项 | |
| [0041](decisions/0041-hnsw.md) | HNSW 向量索引：3.x（faiss）的行为真值与已登记的差异（`AUTOINDEX` 已由 0053 改为走 HNSW、`max(ef, 窗口)`、过滤回退）、自写纯 Rust 实现的理由、对齐口径与召回门槛、落盘与生命周期、原型基准数据与据此确定的取值、段内确定性并行建图（第 6 步） | [性能对照与参数标定](testing/0041-hnsw-performance.md)、[段内并行建图的性能对照](testing/0041-hnsw-build-speedup.md) |
| [0042](decisions/0042-pypi-prerelease.md) | 发布到 PyPI：只上传已发布 Release 的同一组文件、发布后才上传、可信发布与独立上传工作流、README 与检查器的改法、首个 PyPI 版本、只 yank 不删、TestPyPI 演练 | [TestPyPI 演练](testing/0042-pypi-pilot.md) |
| [0043](decisions/0043-version-and-compatibility-commitments.md) | 1.0 起的版本与兼容承诺（自 1.0.0 起生效）：版本号规则、与 3.x 的行为、数据目录的升降级、pymilvus / Python / 平台的支持与预告、不在承诺内的项 | [macOS x86_64 升级矩阵](testing/upgrade-matrix-macos-x86_64.md) |
| [0044](decisions/0044-release-and-iteration-process.md) | 日常迭代与发版流程：按路径分类跑 CI / Compare、取消重新计数、失败记录与偶发规则、从 `main` 打 tag 触发、正式运行范围、签发后自动发布与上传 PyPI、版本是否已用、停服段错误的停止条件；取代 0020、0021、0039、0042 的部分条款与 0022 | [失败记录](testing/failure-log.md)、[迁移验收](testing/0044-migration-acceptance.md) |
| [0045](decisions/0045-filter-parallel.md) | 过滤求值并行：设计时的块布局（已提交 segment 的切块后由 0047 统一）、按块路线的块级并行与整源路线（动态字段 / JSON）的分相并行、出错一律回串行重跑以保持报错语义、回退 Python 作为一条路线（按串行先后逐源裁决、Python 求值分段并行）、动态键推断的按序合并（顶层停止、`resolve` 先于转换、键序）、并发准入的名额、测试构建与验收关口 | 第 1、2 步已实现，标定见 0045；第 3 步（大块）由 0047 取代 |
| [0046](decisions/0046-python-backend-filter.md) | Python 后端过滤（JSON 字段路径、`json_contains` / `array_length`、几何与含 `text_match` 的树）的单行开销与分段并行：JSON 字段先按 `json.loads` 文法校验整份文本再在原文上定位、只构造用到的值，与旧解码逐位等价的论证；解释器常数；分段并行与栈深、内存峰值的取舍 | 第 1–3 步已实现（含按节奏提交的补充），同机对照与并发关口已完成；`tag in` 的回退已定因并修复 |
| [0047](decisions/0047-chunk-granularity.md) | 块的粒度与数据来源无关：恢复、flush、分区 flush、compaction 统一按 `CHUNK_ROWS` 切块（不变量、各产生处的做法与复制、主键引用重映射、compaction 逐片写出文件逐字节不变、memtable 测量后决定不切块）；同源向量与范数连续存放、块持视图（第 1b 步，HNSW 的 TLB 定因与 CPI 对照）；两种布局下过滤与稀疏 / BM25 的块粒度扫描 | 第 1、1b 步已实现并验收，两项 HNSW 计数登记为残余风险；第 3 步（性能记录与文档同步）已完成；第 2 步（memtable 切块）测量后决定不做 |
| [0048](decisions/0048-memtable-sparse-cache.md) | memtable 的稀疏 / BM25 检索：按块缓存倒排取代每次重建，只收录建立时的全局存活行，有效位与过滤在打分时应用；BM25 统计由缓存与掩码求出的逐位等价条件、出错与不满足条件时回到原路线、含稀疏字段时尾合并的上限、逐行过滤分段并行 | [性能对照与验收](testing/0048-memtable-sparse-cache-performance.md) |
| [0049](decisions/0049-bm25-batch-search.md) | BM25 批量与单条检索加速：`Bm25Block` 块级最大词频与非空最小长度、唯一词预解析与去重并行 IDF、块级上界降序与精确 MaxScore DAAT（含 IEEE-754 舍入余量论证与 `f32` TAAT 回退）、防长尾工作量切分与组 0 热阈值加共享单调原子阈值；稀疏 IP 保留原局部性仅加全存活与 `TopK::push` 快检 | [性能对照与验收](testing/0049-bm25-batch-search-performance.md) |
| [0050](decisions/0050-filter-closure.md) | 过滤全路径性能收口与未 Flush 稀疏/BM25 列式过滤：S1 并行化与 `eval.rs` 内核收紧、`columns.rs` 位打包布尔内核（0046 残余风险第 2 层）、根部 `And` 安全预筛（0046 第 4 步，含 `PythonEquiv` 边界与 `ChunkData` 无锁 `JsonSafeCache`）与无错预设序 Query 早停、未 flush MemTable `RecordFilter` 列式快路径 | [性能对照与验收](testing/0050-filter-closure-performance.md) |
| [0051](decisions/0051-flush-peak-memory.md) | 消除活跃代双份存储与 Flush 整代物化峰值：`ChunkData` 与 `MemTable` 共享不可变 `Arc<DecodedData>` 及单次尾合并、`MemTable` 紧凑 `PkMap<Entry>`、流式错峰写 Parquet（含大批 B1→B2 交还 glibc 空闲页）与提交前直接构建 `Vec<Piece>` | [性能对照与验收](testing/0051-flush-peak-memory-performance.md) |
| [0052](decisions/0052-hnsw-and-partition-flush.md) | 多桶分区 Flush 峰值收敛、HNSW 建图检索加速与紧凑 CSR 图格式：消除分区发布临时分配与 compaction B1→B2 错峰、`flat::score_candidates` 4 路非 FMA 打分、`Vec<u8>` 访问表与段内常驻作用域线程池、`GraphBuilder` 单段满预算调度、紧凑 CSR 图（`.hnsw.mlrs` 格式版本 2）与 `2.5.1` 内存口径标定 | [性能对照与验收](testing/0052-hnsw-and-partition-flush-performance.md) |
| [0053](decisions/0053-autoindex-hnsw.md) | `AUTOINDEX` 启用 HNSW 索引：修订 0041 保留差异以对齐 3.x 快速建表体验，统一 `uses_hnsw_graph` 判定、共用 `.hnsw.mlrs` 图缓存与侧车清理预检、降级边界与验收方案 | [验收](testing/0053-autoindex-hnsw-acceptance.md) |
| [0054](decisions/0054-filter-expression-templates.md) | 过滤表达式模板（`filter_params` / `expr_template_values`）的替换规则、报错与先后；对照基线升级到 `b9de7db` | 见决策「验收」 |
| [0055](decisions/0055-partition-scoped-delete.md) | 指定分区的删除只删该分区的行：修订 0017，与 3.x 的差异，跨分区同主键的限制 | 见决策「验收」 |
| [0056](decisions/0056-reclaim-deleted-rows.md) | 回收大量删除的数据文件：失效比例达到阈值的单个文件原位重写、判定与提交前重验、调度与关闭、主键表收缩与删除记录分批移除、排除的集合；与搁置的 0040 的关系 | [0056 验收](testing/0056-reclaim-performance.md) |
| [0057](decisions/0057-delete-record-memory.md) | 删除记录的内存占用：已提交删除只由可见性持有一份，Int64 主键用 i64 作键，分批移除在锁外挑选；语义剪除与压缩表示列为放弃方案 | [0057 验收](testing/0057-delete-record-memory.md) |

不依附某个决策的记录：[恢复内存与冷启动](testing/recovery-performance.md)、[批量检索性能](testing/batch-search-performance.md)、[大 limit 检索](testing/large-limit-search-performance.md)（top-k 的范围随 limit 放大、按段打分与代码布局）、[过滤表达式性能](testing/filter-performance.md)（Query limit 取前 k、按块求值、类型化内核与动态字段单遍收集，三方对照；0045 过滤并行与 0046 Python 后端过滤的三方对照与并发关口；0047 块粒度统一后过滤、稀疏与 BM25 的同场对照）、[未 flush 数据与大量删除后的性能](testing/unflushed-and-deleted-data-performance.md)（三方对照；0056 之前大量删除的大文件不被回收，低维批量检索慢于 2.5.1）、[低维批量检索](testing/low-dim-batch-search-performance.md)（转置打分、按工作量分波，三方对照与公平性）、[分配器保留内存](testing/allocator-retention.md)（Linux 上维护轮次后的 `malloc_trim`）、[Parquet 行组上限与写入峰值](testing/parquet-row-group-memory.md)、[关闭时显式解锁](testing/explicit-unlock.md)、[存量 FAISS 定义的 load 度量检查](testing/index-load-metric-investigation.md)（rc2 的 load 修复合同）、[子进程与关闭重开用例的隔离](testing/process-test-isolation.md)、[JSON 数字私有键修复](testing/json-private-number-key-fix.md)（`json_text` 唯一入口的来由）。

## 发行

0.3.0rc3 至 1.0.1 每个版本号的结局以[版本台账](releases/consumed-versions.json)为准；此后已发布的版本以 GitHub Release 与来源证明为准，台账只登记签发后作废的版本与发行流程的测试版本（[0044](decisions/0044-release-and-iteration-process.md) 第 10 条）。

| 版本 | 发行说明 | 候选方案 | 验收 |
| --- | --- | --- | --- |
| 0.1.0rc1–rc3 | | | [验收](testing/first-release-acceptance.md) |
| 0.2.0rc1 | [说明](releases/0.2.0rc1.md) | | [验收](testing/0.2.0rc1-acceptance.md) |
| 0.3.0rc1 | [说明](releases/0.3.0rc1.md) | [方案](releases/next-candidate-plan.md) | [验收](testing/0.3.0rc1-acceptance.md) |
| 0.3.0rc2 | [说明](releases/0.3.0rc2.md) | [方案](releases/0.3.0rc2-candidate-plan.md) | [准备核验](testing/0.3.0rc2-preparation.md)、[验收](testing/0.3.0rc2-acceptance.md) |
| 0.3.0rc3 | [说明](releases/0.3.0rc3.md) | [方案](releases/0.3.0rc3-candidate-plan.md) | [验收](testing/0.3.0rc3-acceptance.md) |
| 0.4.0rc1 | [说明](releases/0.4.0rc1.md) | [方案](releases/0.4.0rc1-candidate-plan.md) | [验收](testing/0.4.0rc1-acceptance.md) |
| 0.5.0rc1 | [说明](releases/0.5.0rc1.md) | [方案](releases/0.5.0rc1-candidate-plan.md) | [验收](testing/0.5.0rc1-acceptance.md) |
| 0.6.0rc1 | [说明](releases/0.6.0rc1.md) | [方案](releases/0.6.0rc1-candidate-plan.md) | [验收](testing/0.6.0rc1-acceptance.md) |
| 0.7.0rc1 | [说明](releases/0.7.0rc1.md) | [方案](releases/0.7.0rc1-candidate-plan.md) | [验收](testing/0.7.0rc1-acceptance.md) |
| 0.8.0rc1 | [说明](releases/0.8.0rc1.md) | [方案](releases/0.8.0rc1-candidate-plan.md) | [验收](testing/0.8.0rc1-acceptance.md) |
| 0.9.0rc1 | [说明](releases/0.9.0rc1.md) | [方案](releases/0.9.0rc1-candidate-plan.md) | [验收](testing/0.9.0rc1-acceptance.md) |
| 0.9.0rc2 | [说明](releases/0.9.0rc2.md) | [方案](releases/0.9.0rc2-candidate-plan.md) | [验收](testing/0.9.0rc2-acceptance.md) |
| 1.0.0rc1 | [说明](releases/1.0.0rc1.md) | [方案](releases/1.0.0rc1-candidate-plan.md) | [验收](testing/1.0.0rc1-acceptance.md) |
| 1.0.0 | [说明](releases/1.0.0.md) | [方案](releases/1.0.0rc1-candidate-plan.md#之后的-100)（沿用 1.0.0rc1） | [验收](testing/1.0.0-acceptance.md) |
| 1.0.1 | [说明](releases/1.0.1.md) | [方案](releases/1.0.1-candidate-plan.md) | [验收](testing/1.0.1-acceptance.md) |
| 1.1.0 | [说明](releases/1.1.0.md) | 发行说明即方案（[0044](decisions/0044-release-and-iteration-process.md)） | Release 正文与候选结果（[0044](decisions/0044-release-and-iteration-process.md)）、[升级矩阵](testing/1.1.0-upgrade-matrix.md) |
| 1.2.0 | [说明](releases/1.2.0.md) | 发行说明即方案（[0044](decisions/0044-release-and-iteration-process.md)） | Release 正文与候选结果（[0044](decisions/0044-release-and-iteration-process.md)）、[升级矩阵与发布记录](testing/1.2.0-upgrade-matrix.md) |
| 1.3.0 | [说明](releases/1.3.0.md) | 发行说明即方案（[0044](decisions/0044-release-and-iteration-process.md)） | Release 正文与候选结果（[0044](decisions/0044-release-and-iteration-process.md)）、[升级矩阵](testing/1.3.0-upgrade-matrix.md) |
| 1.4.0 | [说明](releases/1.4.0.md) | 发行说明即方案（[0044](decisions/0044-release-and-iteration-process.md)） | Release 正文与候选结果（[0044](decisions/0044-release-and-iteration-process.md)）、[升级矩阵与发布记录](testing/1.4.0-upgrade-matrix.md) |
| 1.5.0 | [说明](releases/1.5.0.md) | 发行说明即方案（[0044](decisions/0044-release-and-iteration-process.md)） | Release 正文与候选结果（[0044](decisions/0044-release-and-iteration-process.md)）、[升级矩阵](testing/1.5.0-upgrade-matrix.md) |
| 1.6.0 | [说明](releases/1.6.0.md) | 发行说明即方案（[0044](decisions/0044-release-and-iteration-process.md)） | Release 正文与候选结果（[0044](decisions/0044-release-and-iteration-process.md)）、[升级矩阵与发布记录](testing/1.6.0-upgrade-matrix.md) |

发行流程的命令（以 [0044](decisions/0044-release-and-iteration-process.md) 为准：触发与前置检查见第 6 条，签发、发布与上传见第 9 条；构建与阶段见 [0021](decisions/0021-release-build-in-ci.md)）：

| 任务 | 命令 |
| --- | --- |
| 正式运行（负责人在 `main` 上的版本号提交上创建并推送 tag，推送即触发；测试全部通过后依次签发、发布 Release、公开核验、上传 PyPI，签发与上传各在环境中审批一次；从同一 tag 手动重新触发时 `commit` 为 tag 所指提交，只在签发开始之前可用） | `git tag -a v<版本> -m v<版本> <提交> && git push origin v<版本>`；重新触发：`gh workflow run release.yml --repo <owner/repo> --ref v<版本> -f commit=<完整 SHA> -f version=<版本>` |
| 签发之后某个 job 失败（发布、公开核验或上传）：只重跑失败的 job，各 job 从已有状态接续；不得整体重跑 | `gh run rerun <运行 ID> --failed --repo <owner/repo>` |
| 演练（只能从分支触发，`commit` 须是该分支的最新提交；不要求提交在 `main` 上，不核对、不消费版本，不建 Release、不上传） | `gh workflow run release.yml --repo <owner/repo> --ref <分支> -f commit=<完整 SHA> -f version=<版本> -f dry_run=true` |
| 签发环境配置只读核对（改动 `release-signing` 后、下一次正式运行前） | `gh api repos/<owner/repo>/environments/release-signing`；`gh api repos/<owner/repo>/environments/dry-run-signing` |
| 版本台账校验（只登记签发后作废的版本与发行流程的测试版本，0044 第 10 条） | `python3 tests/release/ledger.py docs/releases/consumed-versions.json` |
| 核对一组 Release 附件（七个文件、候选结果与来源证明，正式运行中 attest、release 与 public-github 都执行；复核较早版本时用该版本 tag 中的工具） | `python3 tests/release/release_set.py --dir <附件目录> --version <版本> --repo <owner/repo>` |
| 发布后再次公开下载核验（正式运行已核验一次；只在 `main` 上触发；`source` 为 `github`、`pypi` 或 `testpypi`，见 [0042](decisions/0042-pypi-prerelease.md)） | `gh workflow run public-check.yml --repo <owner/repo> --ref main -f version=<版本> -f source=github` |
| 上传 PyPI / TestPyPI 的恢复入口（正式运行的 `pypi` job 已无法重跑时使用，守卫与它相同；只在 `main` 上触发，须在对应环境审批；测试版本只能上传 `testpypi`） | `gh workflow run pypi-publish.yml --repo <owner/repo> --ref main -f version=<版本> -f target=pypi` |
