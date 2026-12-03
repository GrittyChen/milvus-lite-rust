"""按改动范围决定 CI 与 Compare 是否跳过测试 job（0044 第 1 条），结果写入 GITHUB_OUTPUT 的 skip。

三类，按待合入的全部差异取最重的一类：
- docs：`docs/` 下的 Markdown（`docs/releases/` 与 `docs/compatibility.md` 除外）与根 AGENTS.md。CI 与 Compare 都跳过。
- tools：只被 CI 读取的路径（工具自检、基准脚本、发行说明与台账、README、不被 Compare 使用的工作流与脚本），
  以及只改版本号的 Cargo.toml / Cargo.lock。CI 全量，Compare 跳过。
- product：其余一切，包括白名单之外的任何路径。两者都全量。

分类以待合入的全部差异为准，不只看本次推送：工作分支上未经验证的代码提交之后再推一个纯文档提交，
只比较 before..after 会让最终提交绿色放行。PR 取 base 与 PR 提交的 merge-base；main 以外分支的推送取
origin/main 与 HEAD 的 merge-base；main 的推送取 before..after。手动触发与定时运行、base 缺失或为全零、
git 失败、差异为空或出现任何不认识的情形，一律按 product 执行。
"""

import os
import re
import subprocess
import sys
import tomllib

HEX40 = re.compile(r"[0-9a-f]{40}")
ZERO = "0" * 40
REGULAR, ABSENT = "100644", "000000"
DOCS, TOOLS, PRODUCT = "docs", "tools", "product"
ORDER = {DOCS: 0, TOOLS: 1, PRODUCT: 2}
# 被 CI 测试读取的 Markdown 不算文档：打包检查核对 README 与 docs/releases/<版本>.md 的命令，tests/release
# 校验台账，升级矩阵的自检比对 docs/compatibility.md 的降级表。tests/ci 扫描 CI 测试中引用的仓库内文档，防止遗漏。
DOC_PATH = re.compile(r"docs/(?!releases/|compatibility\.md$)(?:[^/]+/)*[^/]+\.md")
ROOT_DOCS = {"AGENTS.md"}
# Compare 不读取的路径。Compare 用到的（tests/differential、storage_interop、sharding、dump、compatibility_audit、
# tests/python 中的探针、tests/conftest.py、grpc_fork.py，以及 compare.yml 调用的 .github/ci 脚本与 requirements）
# 不在这里，按 product 处理。
TOOL_PATH = re.compile(
    r"(?:tests/(?:packaging|platform|release|ci|benchmarks|upgrade)/.+"
    r"|benchmarks/.+"
    r"|docs/releases/.+|docs/compatibility\.md"
    r"|README\.md"
    r"|\.github/workflows/(?:ci|release|pypi-publish|public-check|nightly-rerun)\.yml"
    r"|\.github/ci/(?:rust_results\.py|unittest_summary\.py|pytest_summary\.py|public_release\.py"
    r"|pypi_release\.py|github_release\.py|release_env\.sh|collect_records\.sh|capacity_rerun\.py|README\.md))")
# 只改版本号时按 tools 处理：产品代码与父提交相同，正式运行会在真实 wheel 上完整测试。
VERSION_FILES = {"Cargo.toml", "Cargo.lock"}


class Full(Exception):
    """按全量执行的原因。"""


def git(repo, *args):
    result = subprocess.run(["git", "-C", repo, *args], capture_output=True, text=True)
    if result.returncode != 0:
        raise Full(f"git {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout


def commit(value, what):
    if not HEX40.fullmatch(value or "") or value == ZERO:
        raise Full(f"{what} is missing or not a commit: {value!r}")
    return value


def base_of(repo, event, ref, sha, before, pr_base):
    sha = commit(sha, "head")
    if event == "pull_request":
        return git(repo, "merge-base", commit(pr_base, "pull request base"), sha).strip()
    if event == "push" and ref == "refs/heads/main":
        return commit(before, "push before")
    if event == "push" and ref.startswith("refs/heads/"):
        return git(repo, "merge-base", "refs/remotes/origin/main", sha).strip()
    raise Full(f"event {event} on {ref} always runs in full")


def changed_entries(repo, base, sha):
    """`git diff --raw` 的 (旧模式, 新模式, 路径)。不合并改名，删除与新增两侧路径都参与判定。"""
    out = git(repo, "diff", "--raw", "--no-renames", "--no-ext-diff", "-z", base, sha)
    fields = out.split("\0")
    if fields and fields[-1] == "":
        fields.pop()
    if len(fields) % 2:
        raise Full("unexpected git diff --raw output")
    entries = []
    for meta, path in zip(fields[::2], fields[1::2]):
        parts = meta.lstrip(":").split()
        if len(parts) != 5:
            raise Full(f"unexpected git diff --raw record: {meta!r}")
        entries.append((parts[0], parts[1], path))
    return entries


def without_version(path, text):
    """去掉版本号后的结构：Cargo.toml 去掉 workspace.package.version，Cargo.lock 去掉本仓 crate（无 source）的版本。"""
    data = tomllib.loads(text)
    if path == "Cargo.toml":
        data.get("workspace", {}).get("package", {}).pop("version", None)
    else:
        for package in data.get("package", []):
            if "source" not in package:
                package.pop("version", None)
    return data


def version_only(repo, base, sha, path):
    try:
        old = without_version(path, git(repo, "show", f"{base}:{path}"))
        new = without_version(path, git(repo, "show", f"{sha}:{path}"))
    except tomllib.TOMLDecodeError as error:
        raise Full(f"{path} does not parse: {error}") from error
    return old == new


def scope_of(repo, base, sha, entries):
    if not entries:
        raise Full("empty diff")
    scope, why = DOCS, {}
    for old, new, path in entries:
        # 只接受普通文件的增删改：软链或可执行位的变化可能改变其他文件的含义。
        if {old, new} - {REGULAR, ABSENT} or new == old == ABSENT:
            raise Full(f"{path} changes mode {old} -> {new}")
        if DOC_PATH.fullmatch(path) or path in ROOT_DOCS:
            kind = DOCS
        elif TOOL_PATH.fullmatch(path):
            kind = TOOLS
        elif path in VERSION_FILES and ABSENT not in (old, new) and version_only(repo, base, sha, path):
            kind = TOOLS
        else:
            raise Full(f"{path} is product")
        if ORDER[kind] > ORDER[scope]:
            scope = kind
        why.setdefault(kind, path)
    return scope, why


def classify(repo, event, ref, sha, before, pr_base):
    """返回 (类别, 理由)。"""
    try:
        base = base_of(repo, event, ref, sha, before, pr_base)
        scope, why = scope_of(repo, base, sha, changed_entries(repo, base, sha))
    except Full as reason:
        return PRODUCT, str(reason)
    return scope, f"{base}..{sha}: " + ", ".join(f"{k} (e.g. {v})" for k, v in why.items())


def skip(workflow, scope):
    """CI 只在 docs 时跳过，Compare 在 docs 与 tools 时跳过。"""
    if workflow == "ci":
        return scope == DOCS
    if workflow == "compare":
        return scope in (DOCS, TOOLS)
    raise ValueError(f"unknown workflow {workflow!r}")


def main():
    env = os.environ
    scope, reason = classify(".", env.get("EVENT", ""), env.get("REF", ""), env.get("SHA", ""),
                             env.get("BEFORE", ""), env.get("PR_BASE", ""))
    result = skip(env["WORKFLOW"], scope)
    print(f"{scope} -> {env['WORKFLOW']} {'skips' if result else 'runs'} its test jobs: {reason}")
    with open(env["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        out.write(f"skip={'true' if result else 'false'}\n")


if __name__ == "__main__":
    sys.exit(main())
