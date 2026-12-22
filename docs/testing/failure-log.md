# 失败记录

按 [0044](../decisions/0044-release-and-iteration-process.md) 第 3 条登记：提交进入 `main` 历史的 `CI`、`Compare` 与发行工作流运行中，每个失败的 job 一行。按 job 的 API 字段判定：

- 登记：`conclusion` 为 `failure` 或 `timed_out` 且至少有一个步骤；`conclusion` 为 `cancelled`、至少有一个步骤，且该 job 的注解中有 GitHub 的超时信息（`has exceeded the maximum execution time`）。
- 不登记：没有步骤的 job（未分配到执行机，或排队中被取消；签发审批被拒绝的 `attest` 也没有步骤）；没有超时注解的 `cancelled`（被更新的运行顶替、手动取消）；汇总 job `ci-pass`、`compare-pass`，以及发行工作流 `candidate` 在首步「前序 job 全部成功」失败的情形，它们随上游失败而失败，上游已逐个登记（`candidate` 自身的核对失败照常登记）；发行工作流的门槛 job `precheck`，它的失败是确定的拒绝（触发方式、版本已用、未登记的失败、继承的运行未完成等），不是测试结果。

发版前的前置检查经 API 读取 `main` 上的本文件，核对上一个正式版本以来的失败都能按「运行、attempt、job」找到；只核对登记是否存在，处置是否正确由登记者负责。

处置只用以下几种写法：

- `偶发`：满足第 3 条的全部条件；「特征」写清现场，供同特征第二次出现时对照。
- `缺陷，<提交> 修复`。
- `停服段错误再现，负责人 <日期> 决定：<决定>`：按第 13 条，不能记为偶发。

表格每行的「日期」为 `YYYY-MM-DD`（UTC），「运行」为运行 ID（各工作流的运行 ID 互不相同，因此不另列工作流），「attempt」为数字，「job」为 API 返回的 job 名，各列不含竖线。

| 日期 | 运行 | attempt | job | 用例 | 特征 | 处置 |
| --- | --- | --- | --- | --- | --- | --- |
| 2026-12-05 | 47461080502 | 1 | python-3.0.4 (macos-15) | tests/sharding/test_sharding.py::test_driver_signal_terminates_every_shard_and_records_failure[15] | 夜间运行中 driver.wait(timeout=30) 触发 subprocess.TimeoutExpired，无崩溃报告；artifact 上传因冒号路径失败且用例未抓取超时输出，残留进程被执行机清理；已于 bf43f41 补齐现场抓取与清理，Linux x86_64 服务器定向重复 200 轮不复现（故障平台为 macos-15） | 偶发 |
| 2026-12-10 | 48500141490 | 1 | rust (macos-15) | filters_do_not_allocate_per_row | 进程级分配计数纳入 libtest 60s 提示线程分配，报 [parallel] malloc +3 超出余量 2 | 缺陷，31e95f2 修复 |
| 2026-12-10 | 48500141490 | 1 | rust (ubuntu-24.04-arm) | filters_do_not_allocate_per_row | 进程级分配计数纳入 libtest 60s 提示线程分配，报 [parallel] malloc +3 超出余量 2 | 缺陷，31e95f2 修复 |
| 2026-12-10 | 48500141490 | 2 | rust (ubuntu-24.04-arm) | filters_do_not_allocate_per_row | 进程级分配计数纳入 libtest 60s 提示线程分配，报 [parallel] malloc +3 超出余量 2 | 缺陷，31e95f2 修复 |
| 2026-12-12 | 48961388161 | 1 | interop (macos-15-intel) | tests/storage_interop/test_cross_implementation.py::test_every_wal_byte_cut_and_middle_corruption_matches_reader[MILVUS_LITE_ARROW25_PYTHON] | 夜间运行中 shard-1 该用例单次失败，无崩溃报告；artifact 上传因冒号路径失败未留分片日志，已于 bf43f41 改为经 collect_records.sh 收集；前晚同提交 31e95f2（48756872844）与次晚 26261c2（49084534159）夜间运行均通过，Linux x86_64 服务器定向重复 200 轮不复现（故障平台为 macos-15-intel） | 偶发 |
| 2026-12-14 | 49210208475 | 1 | rust (ubuntu-24.04) | cargo fmt --all -- --check | 代码未按 rustfmt 格式化 | 缺陷，f83652d 修复 |
| 2026-12-14 | 49210208475 | 1 | rust (ubuntu-24.04-arm) | cargo fmt --all -- --check | 代码未按 rustfmt 格式化 | 缺陷，f83652d 修复 |
| 2026-12-14 | 49210208475 | 1 | rust (macos-15) | cargo fmt --all -- --check | 代码未按 rustfmt 格式化 | 缺陷，f83652d 修复 |
| 2026-12-14 | 49210208372 | 1 | diff-2.6 (ubuntu-24.04) | tests/differential 收集计数检查 | 收集数量 876 与预期 874 不符 | 缺陷，f83652d 修复 |
| 2026-12-14 | 49210208372 | 1 | diff-3.0 (ubuntu-24.04) | tests/differential 收集计数检查 | 收集数量 876 与预期 874 不符 | 缺陷，f83652d 修复 |
| 2026-12-14 | 49210208372 | 1 | diff-2.6 (ubuntu-24.04-arm) | tests/differential 收集计数检查 | 收集数量 876 与预期 874 不符 | 缺陷，f83652d 修复 |
| 2026-12-14 | 49210208372 | 1 | diff-3.0 (ubuntu-24.04-arm) | tests/differential 收集计数检查 | 收集数量 876 与预期 874 不符 | 缺陷，f83652d 修复 |
| 2026-12-14 | 49210208372 | 1 | diff-2.6 (macos-15) | tests/differential 收集计数检查 | 收集数量 876 与预期 874 不符 | 缺陷，f83652d 修复 |
| 2026-12-14 | 49210208372 | 1 | diff-3.0 (macos-15) | tests/differential 收集计数检查 | 收集数量 876 与预期 874 不符 | 缺陷，f83652d 修复 |
| 2026-12-14 | 49362287078 | 1 | rust (ubuntu-24.04) | deep_string_json_limits_do_not_depend_on_serdes_storage_limit | 3d88723 按 #385 停止解码动态字段字符串，但该集成测试仍将 blob 存于动态字段 | 缺陷，bac2a9b 修复 |
| 2026-12-14 | 49362287078 | 1 | rust (ubuntu-24.04-arm) | deep_string_json_limits_do_not_depend_on_serdes_storage_limit | 3d88723 按 #385 停止解码动态字段字符串，但该集成测试仍将 blob 存于动态字段 | 缺陷，bac2a9b 修复 |
| 2026-12-14 | 49362287078 | 1 | rust (macos-15) | deep_string_json_limits_do_not_depend_on_serdes_storage_limit | 3d88723 按 #385 停止解码动态字段字符串，但该集成测试仍将 blob 存于动态字段 | 缺陷，bac2a9b 修复 |
| 2026-12-14 | 49407650224 | 1 | rust (ubuntu-24.04) | presorted_query_early_stop_matches_full_query_and_preserves_errors | 504d058 新增单测通过 Db 建 5 个小段，后台 compaction 在取快照前将 5 段合并为 2 段导致下标 4 越界 | 缺陷，09c3e03 修复 |
| 2026-12-15 | 49560525549 | 1 | diff-2.6 (ubuntu-24.04) | tests/differential/test_rerank_scenarios.py::test_rerank_probe_scenarios_match_3x | pymilvus 2.6.19 改用标准库 json.dumps 允许发送 Infinity / NaN，原严格 serde_json 拒绝 num rrf k inf 与 num wtd weight inf | 缺陷，2b2f18b 修复 |
| 2026-12-15 | 49560525549 | 1 | diff-3.0 (ubuntu-24.04) | tests/differential/test_rerank_scenarios.py::test_rerank_probe_scenarios_match_3x | pymilvus 3.0.5 改用标准库 json.dumps 允许发送 Infinity / NaN，原严格 serde_json 拒绝 num rrf k inf 与 num wtd weight inf | 缺陷，2b2f18b 修复 |
| 2026-12-15 | 49560525549 | 1 | diff-2.6 (ubuntu-24.04-arm) | tests/differential/test_rerank_scenarios.py::test_rerank_probe_scenarios_match_3x | pymilvus 2.6.19 改用标准库 json.dumps 允许发送 Infinity / NaN，原严格 serde_json 拒绝 num rrf k inf 与 num wtd weight inf | 缺陷，2b2f18b 修复 |
| 2026-12-15 | 49560525549 | 1 | diff-3.0 (ubuntu-24.04-arm) | tests/differential/test_rerank_scenarios.py::test_rerank_probe_scenarios_match_3x | pymilvus 3.0.5 改用标准库 json.dumps 允许发送 Infinity / NaN，原严格 serde_json 拒绝 num rrf k inf 与 num wtd weight inf | 缺陷，2b2f18b 修复 |
| 2026-12-15 | 49560525549 | 1 | diff-2.6 (macos-15) | tests/differential/test_rerank_scenarios.py::test_rerank_probe_scenarios_match_3x | pymilvus 2.6.19 改用标准库 json.dumps 允许发送 Infinity / NaN，原严格 serde_json 拒绝 num rrf k inf 与 num wtd weight inf | 缺陷，2b2f18b 修复 |
| 2026-12-15 | 49560525549 | 1 | diff-3.0 (macos-15) | tests/differential/test_rerank_scenarios.py::test_rerank_probe_scenarios_match_3x | pymilvus 3.0.5 改用标准库 json.dumps 允许发送 Infinity / NaN，原严格 serde_json 拒绝 num rrf k inf 与 num wtd weight inf | 缺陷，2b2f18b 修复 |
| 2026-12-15 | 49590793449 | 1 | tests (macos-x86_64, python) | actions/download-artifact（未执行测试步骤） | 托管执行机拉取工作流产物时 GitHub Actions API 偶发 DNS 解析失败（ENOTFOUND），无测试步骤运行；同运行 Attempt 2 与后续全新完整演练 49643125886 均通过 | 偶发 |
| 2026-12-15 | 49590793449 | 4 | candidate | 候选结果与 SHA256SUMS | 因 Attempt 1–3 对偶发 ENOTFOUND 与 0-step 执行机容量取消执行了 --failed 局部重跑，candidate.py 按设计拒绝签发前跨 attempt 的 precheck（precheck ran in attempt 1, not in attempt 4）；改用全新完整演练 49643125886 Attempt 1 全绿通过 | 偶发 |
| 2026-12-16 | 49763056349 | 1 | tests (macos-x86_64, python) | uv pip install（dump26 依赖）与 actions/upload-artifact | macos-15-intel 托管执行机在完成全部 4 组 775/775 端到端全套测试后突发网络中断，uv pip install 拉取 PyPI azure-core 连续 3 次 Connect operation timed out（exit 2），随后保存运行记录报 CreateArtifact ENOTFOUND；无失败用例、无崩溃报告 | 偶发 |
| 2026-12-16 | 49799193932 | 1 | rust (macos-15) | 测试（完整 FI） | 超过 20 分钟时限被取消，没有失败的断言或 panic：该 job 在相邻各次运行中用时 11–18 分钟，时限余量不足；这次整体偏慢（默认测试 691 秒，其他运行 331–571 秒），到时限时最后一个大的单测程序仍在推进，604 项已通过 602 项。超时取消后没有进程现场，依据只有测试日志；时限提高到 30 分钟 | 缺陷，daa25c5 修复 |
| 2026-12-19 | 50499974676 | 1 | build (macos-x86_64) | actions/upload-artifact | macos-15-intel 托管执行机上构建与检查全部成功，最后上传产物时报 CreateArtifact ENOTFOUND（解析不到 GitHub 的域名），没有执行测试；同一轮其余三个平台的构建与上传正常。同类执行机的 ENOTFOUND 此前见 49590793449（下载产物）与 49763056349（同一上传步骤、同一报错），不在本项目代码中，但按第 3 条累计规则本次起按缺陷处理 | 缺陷，4a9794a 修复：工作流产物的上传与下载步骤加有限重试，发行演练 50518170682 通过；当次整体重跑 |
| 2026-12-21 | 50745715361 | 1 | python-3.0.5 (macos-15) | tests/sharding/test_sharding.py::test_driver_signal_terminates_every_shard_and_records_failure[1] | 驱动收到 SIGHUP 后 30 秒不退出；现场中三个分片都已结束，一个已回收、两个是僵尸，驱动仍在睡眠。与 47461080502 是同一特征第二次出现。原因：信号处理函数抛出的异常可以落在 Popen.poll() 取得 _waitpid_lock 与进入 try 之间，锁不再释放，清理时的 wait() 永久阻塞；Linux 上紧密轮询的探针中约 11% 的信号泄漏该锁，与平台无关 | 缺陷，3372712 修复 |
| 2026-12-22 | 50989346932 | 2 | public-pypi (manylinux_2_28_aarch64) | 从 PyPI 安装 | 上传完成约 75 秒后 pip 报找不到 milvus-lite-rust==1.6.0，列出的版本止于 1.5.0；同一批文件在其余三个平台安装通过，attempt 3 通过。等待步骤只查 JSON API，不查 pip 所读的 simple 索引，两者分别缓存 | 缺陷，2c7a5d1 修复 |
