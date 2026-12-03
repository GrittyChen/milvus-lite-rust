# 0044 迁移验收：第 3、4 阶段

本文记录 [0044](../decisions/0044-release-and-iteration-process.md)「迁移」第 3 阶段（签发后的发布链路）与第 4 阶段（以测试版本 `0.0.2rc1` 上线验证）的证据。第 1、2 阶段的验证写在各自提交的说明中（`20ccda9`、`300ac5c`）。

证据的分类与复核范围见[证据的存放与复核范围](README.md)：运行、Release、来源证明与 TestPyPI 文件是公开产物，可按下文的身份复核；工具自检可在仓库内重跑；本地模拟的原始输出由负责人本地留存。

## 结论

- 签发之后的四个 job（`release`、`public-github`、`pypi`、`public-pypi`）在 tag 推送触发的正式运行中全部走通：发布不可变的预发布 Release、公开下载核验、经可信发布上传 TestPyPI、四个平台从 TestPyPI 安装冒烟。
- tag 推送路径首次实测：运行标题为 `release v0.0.2rc1`，`MODE` 与签发环境在没有 `inputs` 时取正式值，正式模式的前置检查通过；`release_attempts` 识别该运行。
- 签发之后「重跑失败的 job」实测可用：第 1 次 attempt 的候选产物在第 2 次 attempt 中仍可下载、摘要不变，`release` 遇到已发布的 Release 只做核对。
- 中途取消没有落在上传过程中（见下文），远端只实测了「已发布之后续跑」；草稿已建、部分上传之后的续跑只有本地真实 API 的验证。

## 第 3 阶段

### 本地检查

在实施分支的工作树上执行，2026-12-04。

| 套件 | 收集数 | 结果 |
| --- | --- | --- |
| `tests/release` | 429 | 全部通过 |
| `tests/ci` | 327 | 全部通过 |
| `tests/packaging` | 221 | 全部通过 |
| `tests/platform` / `tests/benchmarks` / `tests/upgrade` | 15 / 70 / 73 | 全部通过 |
| `tests/compatibility_audit/selfcheck.py` | 22 | 全部通过 |

另有 actionlint 1.7.12 无告警、`git diff --check` 通过。

用真实数据与真实 API 的本地模拟（原始输出由负责人本地留存）：

- `github_release.py notes` 对 1.0.1、1.0.0、0.9.0rc2、0.9.0rc1 生成的正文与已发布 Release 的正文逐字相同；`docs/releases/` 中 14 份发行说明全部可生成。
- 上传守卫对已发布的 v1.0.1 得出 PyPI 待传 0、TestPyPI 待传 5；篡改文件与错误版本被拒绝。`readback` 对 v1.0.1 通过。
- 用真实 API 建草稿、部分上传、续跑、按列表核对，两轮均收敛（发布的 PATCH 被拦截，探测草稿事后删除，未建 tag）。实测发现：草稿用 `releases/tags/<tag>` 读不到；不带 `tag_name` 的 PATCH 会使草稿变为 `untagged-…`，因此所有 PATCH 都带 `tag_name`。

两轮独立评审：第一轮确认两处文档过期与目录链接固定为 `blob` 的问题，均已修正；第二轮复审修正部分，未发现新问题。

### 远端运行

提交 `1854739`（分支 `ci/0044-phase3`）：

- CI [47167966711](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/47167966711)：通过。
- Compare [47167966409](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/47167966409)：全量执行，通过。
- 分支演练 [47190640642](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/47190640642)（`version=1.0.1`、`dry_run=true`）：第 1 次 attempt 中 `tests (macos-arm64, fi)` 未分配到托管执行机被取消，`candidate` 随之失败；演练按约定整体重跑，第 2 次 attempt 通过。`precheck` 在演练中也生成了 Release 正文（1.0.1 的发行说明固定到 `1854739`）；`attest` 在 `dry-run-signing` 中签发并核对演练没有留下来源证明；`release`、`public-github`、`pypi`、`public-pypi` 均被跳过。

## 第 4 阶段

### 测试版本提交与 tag

- 提交 `13b717c`（临时分支 `test/0.0.2rc1`）只改版本号与随之改变的命令，新增[发行说明](https://github.com/GrittyChen/milvus-lite-rust/blob/v0.0.2rc1/docs/releases/0.0.2rc1.md)（只在 tag 保留的提交中，不在 `main`）。CI [47167967364](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/47167967364) 第 1 次 attempt 中 `python-3.0.4 (macos-15)` 未分配到托管执行机被取消，只重跑失败的 job 后通过；Compare [47167967312](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/47167967312) 通过。
- 推送 tag 前，用真实 API 在本地执行前置检查中不依赖 tag 的各项：`release-signing` 的保护规则、上一版本（1.0.1）、版本未用、自 v1.0.1 以来没有未登记的失败，均通过。
- 带注释的 tag `v0.0.2rc1` 指向 `13b717c6a5bb1ae6463d03704e45996b3f6ab8dc`，不在 `main` 的历史中（测试版本的例外）。

### 正式运行 [47177546924](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/47177546924)

时间为 UTC，2026-12-03。

| attempt | 时间 | 事件 |
| --- | --- | --- |
| 1 | 18:46 | tag 推送触发，运行标题 `release v0.0.2rc1`；`precheck` 以正式模式通过（含发行说明的正文生成） |
| 1 | 19:49 | 全部测试 job 通过，`candidate` 通过；最长的一项为 `tests (macos-x86_64, python)`（19:06–19:49） |
| 1 | 19:53–19:55 | `release-signing` 审批后 `attest` 签发成功 |
| 1 | 19:55–19:56 | `release` 建草稿、上传七个附件、发布（Release 的 `published_at` 为 19:56:19）；取消在此之后到达，「发布」一步的结论为 `cancelled` |
| 2 | 19:57–19:58 | 只重跑失败的 job：`release` 下载第 1 次 attempt 的候选产物（摘要相同），`release_set` 通过，输出 `v0.0.2rc1 is already published` 后只做核对 |
| 2 | 19:58–19:59 | `public-github` 通过 |
| 2 | 19:59–20:01 | `testpypi` 审批后 `pypi` 通过：五个文件经可信发布上传，索引可见且哈希一致 |
| 2 | 20:01–20:02 | `public-pypi` 的 Linux x86_64、Linux arm64、macOS x86_64 通过 |
| 2 | 20:01–20:52 | `public-pypi (macosx_11_0_arm64)` 未分配到托管执行机被取消 |
| 3 | 20:57–20:58 | 只重跑该 job，从 TestPyPI 安装冒烟通过；运行结论为成功 |

中途取消的计划是在 `release` 上传附件时中断，再验证续跑。实际上取消请求在「发布」一步开始约 12 秒后到达，此时七个附件已全部上传、Release 已发布；该步日志在取消报错之前一行已输出读回通过（`v0.0.2rc1 is published, immutable and holds the 7 attested files`），但步骤结论为 `cancelled`。所以本次只实测了「已发布之后续跑」这一分支，由第 2 次 attempt 的 `release` 完成核对。草稿已建、部分上传之后的续跑由上文的本地真实 API 模拟与 [test_github_release.py](../../tests/ci/test_github_release.py) 覆盖，远端没有实测。

### 结果核对

- Release [v0.0.2rc1](https://github.com/GrittyChen/milvus-lite-rust/releases/tag/v0.0.2rc1)：已发布、预发布、不可变；`latest` 仍为 v1.0.1。正文由发行说明与「发行证据与附件」一节组成，附件摘要表与 `SHA256SUMS` 一致。
- TestPyPI 上 `milvus-lite-rust 0.0.2rc1` 的五个文件与 Release 的 `SHA256SUMS` 逐个一致。
- 本地从 Release 下载 Linux x86_64 wheel，`gh attestation verify ... --source-ref refs/tags/v0.0.2rc1` 通过，改为 `--source-ref refs/heads/main` 被拒绝（输出由负责人本地留存；证明本身公开，可按 Release 正文中的命令重做）。
- 用真实 API 调用 `runs.release_attempts` 得到该运行的全部 attempt，`signing_started` 为真，`consumed_versions` 判定 `0.0.2rc1` 已用。
- 台账登记 `0.0.2rc1`（运行 47177546924，attempt 1），与 `0.0.1rc903` 相同；临时分支 `test/0.0.2rc1` 已删除，提交由 tag 保留。

本次出现的三次 macOS 容量取消（测试版本提交的 CI、正式运行的 `public-pypi` 与分支演练各一次）都是未分配到执行机，按 0044 第 3 条不要求登记，前两次只重跑失败的 job、演练整体重跑后均通过。

## 观察与残余风险

- macOS arm64 托管执行机紧张时，`public-pypi (macosx_11_0_arm64)` 可能排队近一小时后被取消；它在上传之后、只做核验，重跑不影响已上传的文件。
- 刚上传的附件摘要、刚发布的 Release 的不可变属性在本次运行中都能立即读到，没有观察到延迟；PyPI JSON 接口的缓存对续传的影响没有触发。
