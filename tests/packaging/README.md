# 首发发行物验收

合同见 [0013](../../docs/decisions/0013-first-release-platform-and-packaging.md)。检查器默认版本为 `0.0.2rc1`；脚本不上传或发布发行物。根 `pyproject.toml` 是唯一配置；从仓库根和 sdist 解包根执行 `maturin build`，也可以保留 `-m crates/py/Cargo.toml`。

## 构建与安装

```bash
# work_dir 必须是仓库外的全新目录。构建模式需要 uv、maturin 和实际目标解释器。
.venv/bin/python tests/packaging/run_acceptance.py --work-dir <work_dir> --constraints <constraints.txt> --suite --suite-expect 768
# 将这一轮构建出的同一个 wheel/sdist 复用于不同 Python / SDK；测试解释器不用装 maturin。
.venv/bin/python tests/packaging/run_acceptance.py --work-dir <test310> --python <python310> --sdk 2.6.18 --constraints <constraints.txt> --wheel <same.whl> --sdist <same.tar.gz> --suite --suite-expect 768
.venv/bin/python tests/packaging/run_acceptance.py --work-dir <test315> --python <python315> --sdk 3.0.4 --constraints <constraints.txt> --wheel <same.whl> --sdist <same.tar.gz> --suite --suite-expect 768
```

`--constraints` 必填，是该解释器与 SDK 组合的完整固定依赖集合（例如 [.github/ci/requirements/](../../.github/ci/requirements/) 下对应的 `.txt`），两个安装环境都按它安装，结果记录其 SHA256。安装后核对两个环境实际加载的原生模块与 wheel 内的一致。`--suite` 经 [分片工具](../sharding/README.md) 单片执行 tests/python（`--shards 1 --order round-robin --expect-group 0`，工作目录在仓库外），按 `summary.json` 要求收集数与执行数都等于 `--suite-expect`，任何 skip、xpass 或失败都不输出通过记录；发行工作流从 [阶段矩阵](../release/scorecard.py) 取该数量。

运行器使用目标默认 CPU、locked 构建，macOS 显式部署下限 11.0。实际 Linux 构建须在 glibc 2.28 环境执行，并使用 `maturin build --compatibility manylinux_2_28`；随后检查 ELF 版本依赖，不将重命名标签视为下限证明。

```bash
<python> tests/packaging/check_artifacts.py --wheel <wheel> --sdist <sdist> --repo <repo> --binary
<python> tests/packaging/check_artifacts.py --wheel <fi-wheel> --sdist <sdist> --repo <repo> --kind fi --binary
<python> -m pytest tests/packaging tests/platform
```

检查器核对版本、cp310/abi3 与平台标签、原生库架构及最低系统、两份许可证、console script、长描述源与安装/冲突说明、相对链接、未确认外链/项目 URL 元数据及禁入文件。正式 wheel 不得含测试入口，FI wheel 必须含隔离入口。归档与安装是两组检查；缺 SDK 的安装环境启动真实 CLI，由另一个 SDK 环境发 RPC，SDK 环境则验证 `.db` 写入、过滤、flush、删除、停止与重开。任一子步骤失败都不输出通过记录。复用模式要求 wheel/sdist 成对且已存在，先复制到本次独立目录，检查与安装都使用这份副本；不重建、不改变输入文件。输出中的 wheel SHA256 可用于核对各 Python / SDK 使用的是同一个产物。

## 源码与拒绝门槛

从 sdist 解包到仓库外，核对根配置、完整 Cargo 输入、Python 包及 proto 许可；分别由根入口、`-m` 入口构建，并以 pip/PEP 517 安装。检查器拒绝 sdist 中任何 `rust-toolchain.toml`；源码用户的工具链不由发行包固定，因此必须执行下面两套 MSRV 检查；用户的工具链不由开发固定版本替代。

```bash
PYO3_PYTHON=<gil-python> cargo +1.89.0 check --workspace --all-targets --locked
PYO3_PYTHON=<gil-python> cargo +1.89.0 check --workspace --all-targets --all-features --locked
PYO3_PYTHON=<free-threaded-python> cargo check -p milvus-lite-py --locked
PYO3_PYTHON=<pypy-python> cargo check -p milvus-lite-py --locked
PYO3_NO_PYTHON=1 cargo check -p milvus-lite-py --target x86_64-pc-windows-msvc --locked
```

后三条必须失败并匹配 `milvus-lite-rust build rejected:` 的对应原因，其它编译错误不算通过。Windows 未装 Rust 时，构建后端可能先报 cargo 缺失；用户需从长描述获知不支持。Windows core/grpc 静态门槛见 [平台流程](../platform/README.md)，不等于 Windows 可运行。

CPython 3.10、3.15 各跑两条 SDK 全套；3.11–3.14 用同一个正式 wheel 冒烟。Intel Mac 按 0013 依 0021 的修订为标准层，与 macOS arm64 执行相同门槛；候选在发行工作流中执行，本地脚本只作诊断。资源缺口与实跑计数集中在 [首发验收记录](../../docs/testing/first-release-acceptance.md)，不将准备切片完成写成已发布。

完整 README（含代码示例、无协议 www. 地址）中的地址只接受已确认仓库 `https://github.com/GrittyChen/milvus-lite-rust` 及其下路径（按路径段匹配；相似仓库名、其它大小写、http、www、端口、`.`/`..` 段与百分号编码均拒绝，任何地址带用户信息也拒绝），以及 `apache.org` / `www.apache.org` 与本地 RPC 示例的 `127.0.0.1` / `localhost`。内联与引用式的文件相对链接均拒绝；出现 HTML `href` / `src` 属性即拒绝。元数据的 `Project-URL` 必须恰为 Repository 与 Issues 两项，不接受 `Home-page`。为避免从 PyPI 取到同名的他人包（0013 候选阶段决策 6），安装命令用白名单而不解析 shell 或 Markdown：反斜杠续行合并后，逐行检查原文与 HTML 解码后的文本；移除已确认仓库地址后，同一行内 milvus、lite、rust 依次出现（不区分大小写）即视为引用本包名。除标题 `# milvus-lite-rust` 外，这样的行去除首尾空白后必须逐字等于 `release_install_commands(version)` 的两条安装命令、`release_verify_commands(version)` 的四条来源证明校验命令，或 `pypi_install_command(version)` 的 PyPI 安装命令（[0042](../../docs/decisions/0042-pypi-prerelease.md) 决策 6）之一；七条都须出现（PyPI 命令自 0.9.0rc2 起必需，上传工作流与公开核验据此判断该版本已纳入 PyPI），版本随 `--version` 变化；校验命令每个正式 wheel 平台一条，只认本仓库、`release.yml` 签发与完整的版本化文件名，并以 `--source-ref refs/tags/v<版本>` 限定由 tag 触发的运行（[0044](../../docs/decisions/0044-release-and-iteration-process.md) 起正式运行由 tag 触发；由冻结分支签发的 1.0.1 例外，主分支 README 在下一次改版本号之前仍描述它），通配符、额外参数与其它 gh 子命令都不在白名单内；README 与对应版本发行说明中的四条校验命令由测试保证逐字相同；`$` 与花括号在任何位置都拒绝（README 的 Python 示例因此用 `dict(...)`）。检查器防的是按常规写法误写的按名安装：任意大小写与 `-_.` 分隔，或在三段之间插入引号、转义、字符引用、Markdown 与 HTML 标记、链接，都会被识别。这一判定宁可多拒：同一行依次提到官方 milvus-lite 与 Rust 的句子需要调整语序或分行，正文也不再以行内代码写出发行名。不在检查范围、由 README 评审把关：在单词字母中间插入内容的刻意混淆；运行时计算或变换（命令替换、变量、管道中的文本变换、printf 或解释器的转义序列等），无论单行或跨行；长描述之外的内容（如 requirements 文件）；依赖当前目录已有文件的通配符。
