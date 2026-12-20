# 升级矩阵

为 [0043](../../docs/decisions/0043-version-and-compatibility-commitments.md)「采纳前须完成的事项」第 1 条提供证据：每个已发布的产品版本写出数据目录，由新版本（候选）打开、核对并继续使用，结论见 0043 第 3 条「1.0 与 0.x」。矩阵在本地执行，不进入发行工作流；预跑以 main 的构建作为新版本，结论只以候选上签发的 wheel 的正式执行为准。

只覆盖升级（旧写新读）。降级由[兼容性说明](../../docs/compatibility.md#降级到旧版本)的降级表与发行工作流的 [previous_reader.py](../release/previous_reader.py) 覆盖；改名、清空与索引删除的意图文件只能由故障注入产生，正式 wheel 不含注入入口，它们的跨版本恢复由 [test_management_crashes.py](../storage_interop/test_management_crashes.py) 等故障注入测试覆盖；合并输出超过 10 万行的切分（[0010](../../docs/decisions/0010-compaction-and-tombstone-gc.md)）不是旧版本特有的布局，不单列。

## 版本与集合

旧版本是 GitHub Release 上的全部产品版本：tag 去掉前缀 `v`，排除 `0.0.*`（发行工作流试点）。清单写在 [scenario.py](scenario.py) 的 `VERSIONS` 中，`prepare` 用 `gh release list` 核对，多出或缺少即报错；新发布的版本须加入清单。

每个旧版本写出它支持的全部集合（`COLLECTIONS`，每项功能一个集合），某个集合建表或写入失败即判该格失败，不试探跳过。引入版本以各版本发行说明、[0002](../../docs/decisions/0002-data-dir-compat.md)、[0014](../../docs/decisions/0014-index-definitions-and-filter-expressions.md) 与各功能决策为准，自检核对其中与降级表对应的部分：

| 引入版本 | 集合 |
| --- | --- |
| 0.1.0rc1 | `base`（各标量、JSON、动态字段、FLAT）、`autoid`、`varchar_pk`、`autoindex`、`json_edge`（各版本都接受的 JSON 边界值）、`big`（含超过 Parquet 行组上限 65536 行的数据文件）、`mass`（大部分行已删除的数据文件） |
| 0.1.0rc3 | `idx_ivf`（IVF_FLAT 与标量 INVERTED 定义）、`idx_hnsw_small`（HNSW 定义）、`dropped_index`（定向删除一个标量索引）、`hnsw`（见下） |
| 0.2.0rc1 | `nullable`（nullable 与默认值）、`array` |
| 0.3.0rc1 | `partitions`（显式分区，含删除分区后再写入）、`pkey_int`、`pkey_str` |
| 0.4.0rc1 | 数据库 `db2`（属性）与其中的 `d2`、别名（含指向改名集合的别名、目标被删的别名随之消失）、`tstz`、`renamed`、`truncated`、`props` |
| 0.5.0rc1 | `text`、`sparse`、`bm25`、`multivec`、`json_private_key` |
| 0.6.0rc1 | `geometry` |
| 0.7.0rc1 | `jieba`、`nullvec` |
| 0.8.0rc1 | 旧版本写出 HNSW 图文件 |

公开接口构造不出持久化的悬空别名（删除集合时别名随之删除，指向不存在的目标会报错），不列入。

## 三种状态

每个旧版本写三个目录：

- `compacted`：每个集合 6 轮写入与 flush，含 upsert 与 delete；合并在后台异步进行、关闭时不等待，写入进程关闭前轮询 manifest，等到合并确实发生（超时即失败）；断言每个分区的数据文件数都少于 flush 次数，即写入最多的分区也发生了合并。
- `flushed`：2 轮写入与 flush（第 4 次 flush 才触发合并）；断言数据文件数等于 flush 次数。
- `wal`：2 轮 flush 后再写一轮，应答后 `os._exit(0)`，留下“段 + WAL”；断言 WAL 文件非空。

数据文件按分区计数，取最大值。0.5.0rc1 之前按 1 万行自动 flush，两次 flush 之间每个集合的写入加删除远低于此。`big` 在 0.5.0rc1 之前放在 `compacted` 目录，持续写入直到后台合并出超过 65536 行的文件（行数由文件名的 `_seq` 区间得出，`big` 只插入不删除），此后一次显式 flush 写出，放在 `flushed` 目录。

`mass` 只放在 `flushed` 目录：一次请求写入 30000 行并 flush，再删除其中 24000 行并 flush。断言只有一个 30000 行的数据文件且已有删除文件。只由 1.4.0 及以前的版本写入：1.5.0 起写入方自己会在后台回收，这个状态不稳定。旧版本不回收它，新版本打开后在后台回收（[0056](../../docs/decisions/0056-reclaim-deleted-rows.md)）。

## HNSW

`hnsw` 集合是一个恰为 12000 行的已 flush 段（0.5.0rc1 之前由 1 万行自动 flush 形成），只放在 `flushed` 目录。段有效行 ≥ 1 万才建图，有效行多于 800 × 实际 ef 才走图（[0041](../../docs/decisions/0041-hnsw.md)），图以段文件名为种子确定性构建。

- FLAT 摘要：100 个固定查询、limit 10、默认 ef；图路径：同样的查询、`ef=12`。
- 能走图的执行者（≥ 0.8.0rc1 的旧版本自读、新版本、对照版本 0.9.0rc2）load 后轮询，直到图路径摘要不同于 FLAT 摘要（图文件出现不等于已用于检索），超时即报“未走图”；更早的旧版本自读要求两者相同。
- ≥ 0.8.0rc1 的旧版本：写入进程关闭前等图文件出现；图路径结果参加新旧比较。
- 更早的旧版本：目录中只有定义。0.9.0rc2 读同一目录的另一份副本作对照，新版本的图路径结果须与之逐位相同，两边重建的图文件逐字节比较；字节不同说明新版本改变了图构建，此后图路径只记录 recall。
- recall@10 只记录，不设门槛（门槛属于 0041）。

## 核对

每格（版本 × 状态）依次执行，每一步是独立子进程：

1. 旧版本写入，同时输出独立的预期内容 E（行集、计数、分区、别名、数据库）；核对磁盘状态。
2. 复制目录：`self` 给旧版本自读，`ref` 给 HNSW 对照，原目录只给新版本。
3. 旧版本自读得到 A，A 与 E 核对：集合、计数、主键集合、写入的每个值（浮点逐位；TIMESTAMPTZ 换算为 UTC 微秒；nullable 且有默认值的字段写入 None 时取默认值）。
4. 新版本读原目录得到 B，要求 B 与 A 完全相同（距离与分数逐位）。
5. HNSW 对照（只对 < 0.8.0rc1，且在继续使用之前）。
6. 新版本以完整能力再读一遍作基线记录。`mass` 先等回收完成（超时即失败）再读，内容须与 B 相同，数据文件字节数须降到一半以下；其余集合不参加比较。
7. 新版本继续使用：每个集合插入、upsert、delete，四轮 flush 触发合并；重开读取 D，与“A 加上本次写入”的模型核对：行与计数逐行一致；检索命中只能是模型中的行，稠密检索的命中数等于 min(limit, 有向量的行数)，不比较分数；过滤探针对未改动的行与 A 的命中相同；每个集合的数据文件都已变化；HNSW 的图文件只对应当前数据文件，且走图。

读取只用旧版本支持的接口（`CAPS`：`list_partitions` 自 0.3.0rc1，数据库与别名自 0.4.0rc1），新旧两方执行同样的探针，不用“报错就跳过”。读取内容：数据库与属性、集合列表与完整 describe、别名、分区、索引；全量 query 与 `count(*)`；每个向量字段的固定查询检索（显式度量，只比较 id 与距离）；BM25 文本检索、`text_match`、几何与 TIMESTAMPTZ 过滤。

跨版本合法的读取差异须加入 [upgrade_matrix.py](upgrade_matrix.py) 的 `WHITELIST`，写明版本区间、比较路径与依据文档；白名单之外的差异一律失败。

## 停服崩溃与结果

步骤的结果文件在关闭服务之前写出并带结束标记。驱动在执行平台上直接启动各步骤（Linux 上驱动本身在容器内），退出码 -11（[停服段错误](../../docs/testing/shutdown-segfault-investigation.md)）时保留现场、不对同一目录重试：新版本执行的步骤（`read-new`、`read-baseline`、`continue`、`read-reopen`）出现 -11 是停服段错误的再现，该格失败（[0044](../../docs/decisions/0044-release-and-iteration-process.md) 第 13 条）；旧版本执行的读取步骤若结果完整，记为停服崩溃（已知风险），不算数据失败；写入步骤若结果完整，记为“无法构造”，该格须换新目录重新构造；结果不完整的崩溃一律判失败。某一格中驱动自身的意外异常记为该格失败，不中断整轮运行。

结果粒度为平台 × 版本 × 状态 × 集合。新版本拒绝打开旧版本写出的任何集合都是失败。失败先按新版本缺陷分析并修复；需要把某个旧版本或功能排除在承诺之外时，由负责人决定。某个旧版本写入 0043 的承诺，前提是它在所有已执行平台、全部状态与集合上通过。

## 用法

工作目录、输入目录与结果都放在仓库外。`run` 与 `container` 一律执行输入目录中 `tool/` 下的副本，汇总记录其哈希，运行中修改仓库里的脚本不会混入同一轮。

```bash
# 本机一侧：核对 Release 清单，下载并核对各版本的 wheel 与 SHA256SUMS，连同新版本 wheel、本工具与约束文件组织成输入目录
python tests/upgrade/upgrade_matrix.py prepare --out <inputs> --platforms macos-arm64 linux-aarch64 linux-x86_64 \
    --new-wheel <wheel>... --new-sha256 <sha256>...

# macOS：在本机执行输入目录中的工具副本。macOS x86_64 把 --platform 换成 macos-x86_64：
# venv 使用 x86_64 的 CPython，在 Apple 芯片上经 Rosetta 执行
python <inputs>/tool/upgrade_matrix.py run --inputs <inputs> --work <work> --platform macos-arm64 \
    --new-version <版本> --new-sha256 <sha256>

# Linux：在容器中执行，输入目录只读挂入，数据目录在容器自己的文件系统，结束后取回结果并删除容器；
# --ssh 在远端主机的 Docker 中执行（先把输入目录拷过去，结束后删除远端目录）
python <inputs>/tool/upgrade_matrix.py container --inputs <inputs> --platform linux-x86_64 \
    --new-version <版本> --new-sha256 <sha256> --image python:3.12-slim-bookworm@sha256:<manifest list digest> \
    --results <results> [--ssh <host> --remote-dir <dir>] [--index-url <PyPI 镜像>]
```

`--versions` 与 `--states` 只用于调试单格，正式结果须覆盖全部版本与状态。`--remote-dir` 须为远端尚不存在的绝对路径（结束后整个删除）；`--uv-version` 是容器中安装的 uv 版本。取回结果失败时容器与远端目录都保留，并打印其位置。

每个版本一个 venv（CPython 3.12，汇总记录其架构），装该版本的 wheel 与 [sdk30.txt](../../.github/ci/requirements/sdk30.txt) 固定的 pymilvus；安装后核对版本号与原生模块哈希。`--index-url` 只用于 PyPI 依赖，本项目的 wheel 一律来自 Release 并按 `SHA256SUMS` 核对。镜像按多架构 manifest list 的 digest 引用。

结果目录的 `summary.json` 记录：工具与约束文件的哈希、uv 版本、新旧 wheel 与原生模块的哈希、每个 venv 的 Python 版本、`pip freeze` 与包索引、平台与主机、白名单、每格结果（含实际核对的集合与探针 `checked`、数据文件数）、停服崩溃、HNSW recall 与图文件比较；容器执行时另有 `container.json` 记录镜像引用与镜像 ID。失败、无法构造或有崩溃的格逐格连同数据目录保留，各步骤日志逐格保存在 `logs/` 下。验收记录按[证据的存放与复核范围](../../docs/testing/README.md)写作本地留存。

`test_upgrade_matrix.py` 是离线自检（清单规则、功能表与降级表、规范化与比较、状态判据、停服崩溃分类），不执行矩阵。
