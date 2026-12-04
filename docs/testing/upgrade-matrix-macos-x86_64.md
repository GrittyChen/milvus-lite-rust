# macOS x86_64 升级矩阵

本文补上 [0043](../decisions/0043-version-and-compatibility-commitments.md) 第 3 条与「采纳前须完成的事项」第 2 项中 macOS x86_64 一侧的新读旧：此前的升级矩阵（[1.0.0rc1](1.0.0rc1-acceptance.md#升级矩阵)、[1.0.1](1.0.1-acceptance.md#升级矩阵)）只在 macOS arm64、Linux arm64 与 Linux x86_64 上执行，macOS x86_64 作为残余风险不在承诺之内。证据的分类见[证据的存放与复核范围](README.md)。

## 结论

- 以 `v1.0.1` Release 的 macOS x86_64 wheel 作新版本，`0.1.0rc1` 至 `1.0.1` 的 17 个已发布产品版本 × 3 种状态，51 格全部通过，没有停服崩溃。其中 `0.1.0rc1` 至 `1.0.0` 的 48 格与 1.0.1 验收中其他三个平台的矩阵相同，核对的集合格同为 894 个；另 3 格是 `1.0.1` 自身写出、自身读取，全部 51 格共核对 974 个集合格。
- `0.8.0rc1` 之前写出的 9 个 `flushed` 目录只有 HNSW 定义；新版本为其重建的图文件与对照版本 `0.9.0rc2` 重建的逐字节相同。
- 执行环境是 Apple 芯片的 macOS，新旧各版本的解释器都是 x86_64 的 CPython，经 Rosetta 执行，不是 Intel 硬件。Rosetta 下进程看到的 CPU 不报告 AVX2（`hw.optional.avx2_0` 为 0，`sse4_2` 为 1），因此距离核走的是非 AVX2 路径；多数 Intel Mac 会走 AVX2 路径。
- 据此把 macOS x86_64 纳入 0043 第 3 条，并注明执行方式。判断依据：矩阵核对的是数据目录的读写与继续使用，覆盖了该平台的 wheel 与 macOS 文件系统；读写代码与指令集无关，距离核的求和顺序由源码固定、各指令集结果逐位相同（[0041](../decisions/0041-hnsw.md)）；发行测试在 GitHub 托管的 Intel 执行机上原生执行。升级矩阵本身在 Intel 硬件与 AVX2 路径上没有执行证据。
- 旧读新（上一版本读取新目录）在 macOS x86_64 上仍没有执行，与 1.0.1 验收所列的其他平台相同。

## 方法

工具为 [tests/upgrade](../../tests/upgrade/README.md)，本次为它加入 `macos-x86_64` 平台：wheel 标签为 `macosx_11_0_x86_64`，venv 显式请求 x86_64 的 CPython 3.12，汇总为每个 venv 记录解释器的架构。同时把已发布的 `1.0.1` 加入版本清单，否则 `prepare` 的 Release 清单核对不通过。离线自检 `tests/upgrade` 73 项通过。

```bash
python tests/upgrade/upgrade_matrix.py prepare --out <inputs> --platforms macos-x86_64 \
    --new-wheel <milvus_lite_rust-1.0.1-cp310-abi3-macosx_11_0_x86_64.whl> --new-sha256 <sha256>
python <inputs>/tool/upgrade_matrix.py run --inputs <inputs> --work <work> --platform macos-x86_64 \
    --new-version 1.0.1 --new-sha256 <sha256>
```

通过判据与每格的核对内容见[升级矩阵](../../tests/upgrade/README.md)，白名单为空。

## 执行

2026-12-04，11:29–12:05（本地时间）。

| 项 | 值 |
| --- | --- |
| 工具 | `upgrade_matrix.py` SHA256 `65efaa4e9a52f8e294628d0fa8e87a00e58c15c6c2aa19149849ccf662defd90`、`scenario.py` `6d5e4fd17d00c83b767e6314dcd861eebff3b9b8aad620a0cc7bafc787ced533`（与本记录同一提交） |
| 新版本 | `milvus_lite_rust-1.0.1-cp310-abi3-macosx_11_0_x86_64.whl`，SHA256 `4c92037606b0579663a4989e367e32832067134cdb0fddff5eef7bd3aa33924a`，与 `v1.0.1` Release 的 `SHA256SUMS` 及 [1.0.1 验收记录](1.0.1-acceptance.md)一致 |
| 旧版本 | 17 个版本的 macOS x86_64 wheel 从 Release 下载并按各自的 `SHA256SUMS` 核对；`summary.json` 记录的哈希事后再逐一比对，全部一致 |
| 约束 | `sdk30.txt`（SHA256 `1b295d3d…`，pymilvus 3.0.4），默认包索引 |
| 主机 | Apple M2 Pro，macOS（Darwin 27.2.0）；驱动为 arm64 的 CPython 3.12；Rosetta 下不报告 AVX2 |
| 解释器 | 18 个 venv（17 个旧版本与新版本）都是 x86_64 的 CPython 3.12.16 |
| 结果 | 51 / 51 通过，停服崩溃 0 |

结果、`summary.json`、各步骤日志与输入目录由负责人本地留存；本节结论只由这些本地证据支撑，第三方可用仓库中的工具与公开的各版本 wheel 重跑。
