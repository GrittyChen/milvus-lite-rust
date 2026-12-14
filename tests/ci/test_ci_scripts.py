"""改动分类与汇总判定的反证（0020「判定与流程」第 3 条，0044 第 1、2 条）：分类按待合入的全部差异取最重的一类，
白名单之外与任何异常都按 product；汇总只接受执行时全部成功或分类为跳过时重 job 全部跳过两种形态；
夜间重跑只在失败全部是未分配执行机时触发。"""

import json
from pathlib import Path
import re
import subprocess
import sys
import zlib

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / ".github" / "ci"))

import capacity_rerun  # noqa: E402
import changes  # noqa: E402
import summary  # noqa: E402

ZERO = "0" * 40
CARGO_TOML = """[workspace]
members = ["crates/core"]

[workspace.package]
version = "1.0.1"
edition = "2024"

[workspace.dependencies]
tokio = "1"
"""
CARGO_LOCK = """version = 4

[[package]]
name = "milvus-lite-core"
version = "1.0.1"
dependencies = ["tokio"]

[[package]]
name = "tokio"
version = "1.48.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"""


def sh(repo, *args):
    return subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True, text=True).stdout.strip()


def commit_files(repo, files, message):
    for name, content in files.items():
        path = repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
        sh(repo, "add", name)
    sh(repo, "commit", "-q", "-m", message)
    return sh(repo, "rev-parse", "HEAD")


@pytest.fixture
def repo(tmp_path):
    """main 上有代码与文档；origin/main 指向 main，模拟 checkout 取得的远端分支。"""
    repo = tmp_path / "repo"
    repo.mkdir()
    sh(repo, "init", "-q", "-b", "main")
    sh(repo, "config", "user.email", "ci@example.invalid")
    sh(repo, "config", "user.name", "ci")
    base = commit_files(repo, {"src.rs": "a\n", "docs/a.md": "a\n", "AGENTS.md": "a\n", "README.md": "a\n",
                               "Cargo.toml": CARGO_TOML, "Cargo.lock": CARGO_LOCK}, "base")
    sh(repo, "update-ref", "refs/remotes/origin/main", base)
    sh(repo, "checkout", "-q", "-b", "work")
    return repo, base


def branch_push(repo, sha):
    return changes.classify(str(repo), "push", "refs/heads/work", sha, ZERO, "")


@pytest.mark.parametrize("files", [
    {"docs/a.md": "b\n"},
    {"docs/decisions/new.md": "b\n"},
    {"AGENTS.md": "b\n"},
    {"docs/a.md": "b\n", "AGENTS.md": "b\n"},
])
def test_documentation(repo, files):
    repo, _ = repo
    scope, reason = branch_push(repo, commit_files(repo, files, "docs"))
    assert scope == "docs", reason


@pytest.mark.parametrize("files", [
    {"README.md": "b\n"},
    {"docs/releases/consumed-versions.json": "{}\n"},
    {"docs/releases/1.0.2.md": "b\n"},
    {"docs/compatibility.md": "b\n"},
    {"tests/release/runs.py": "b\n"},
    {"tests/packaging/check_artifacts.py": "b\n"},
    {"tests/upgrade/scenario.py": "b\n"},
    {"benchmarks/baseline/run.py": "b\n"},
    {".github/workflows/ci.yml": "b\n"},
    {".github/workflows/release.yml": "b\n"},
    {".github/workflows/nightly-rerun.yml": "b\n"},
    {".github/ci/pypi_release.py": "b\n"},
    {".github/ci/github_release.py": "b\n"},
    {".github/ci/capacity_rerun.py": "b\n"},
    {"docs/a.md": "b\n", "tests/ci/test_x.py": "b\n"},
])
def test_tools(repo, files):
    repo, _ = repo
    scope, reason = branch_push(repo, commit_files(repo, files, "tools"))
    assert scope == "tools", reason


@pytest.mark.parametrize("files", [
    {"src.rs": "b\n"},
    {"docs/a.txt": "b\n"},
    {"sub/AGENTS.md": "b\n"},
    {"tests/python/inherited_lock_probe.py": "b\n"},
    {"tests/differential/conftest.py": "b\n"},
    {"tests/sharding/shard.py": "b\n"},
    {"tests/conftest.py": "b\n"},
    {".github/workflows/compare.yml": "b\n"},
    {".github/ci/fetch.py": "b\n"},
    {".github/ci/changes.py": "b\n"},
    {".github/ci/collect_records.sh": "b\n"},
    {".github/ci/requirements/dev.txt": "b\n"},
    {"pyproject.toml": "b\n"},
    {"new-top-level.txt": "b\n"},
    {"docs/a.md": "b\n", "README.md": "b\n", "src.rs": "b\n"},
])
def test_product(repo, files):
    repo, _ = repo
    scope, reason = branch_push(repo, commit_files(repo, files, "change"))
    assert scope == "product" and "is product" in reason


def test_version_only_bump_is_tools(repo):
    repo, _ = repo
    files = {"Cargo.toml": CARGO_TOML.replace('"1.0.1"', '"1.0.2"'),
             "Cargo.lock": CARGO_LOCK.replace('version = "1.0.1"', 'version = "1.0.2"'),
             "README.md": "1.0.2\n", "docs/releases/1.0.2.md": "notes\n"}
    scope, reason = branch_push(repo, commit_files(repo, files, "bump"))
    assert scope == "tools", reason


@pytest.mark.parametrize("files", [
    # 版本号之外还改了依赖
    {"Cargo.toml": CARGO_TOML.replace('"1.0.1"', '"1.0.2"').replace('tokio = "1"', 'tokio = "2"')},
    # 第三方 crate 的版本变化不是版本号提交
    {"Cargo.lock": CARGO_LOCK.replace('version = "1.48.0"', 'version = "1.49.0"')},
    {"Cargo.lock": CARGO_LOCK.replace('version = "1.0.1"', 'version = "1.0.2"') + '\n[[package]]\nname = "x"\n'},
    {"Cargo.toml": "not toml ["},
])
def test_cargo_changes_beyond_the_version_are_product(repo, files):
    repo, _ = repo
    scope, reason = branch_push(repo, commit_files(repo, files, "cargo"))
    assert scope == "product", reason


def test_deleted_cargo_toml_is_product(repo):
    repo, _ = repo
    sh(repo, "rm", "-q", "Cargo.toml")
    sh(repo, "commit", "-q", "-m", "rm")
    scope, reason = branch_push(repo, sh(repo, "rev-parse", "HEAD"))
    assert scope == "product" and "Cargo.toml" in reason


def test_earlier_unverified_commit_on_the_branch_is_not_bypassed(repo):
    # 先推代码、再推纯文档：以 merge-base 到 HEAD 的全部差异判定，最终提交仍按 product。
    repo, _ = repo
    code = commit_files(repo, {"src.rs": "b\n"}, "code")
    docs = commit_files(repo, {"docs/a.md": "b\n"}, "docs")
    scope, reason = changes.classify(str(repo), "push", "refs/heads/work", docs, code, "")
    assert scope == "product" and "src.rs" in reason


def test_pull_request_uses_the_whole_pr_diff(repo):
    repo, base = repo
    commit_files(repo, {"src.rs": "b\n"}, "code")
    head = commit_files(repo, {"docs/a.md": "b\n"}, "docs")
    assert changes.classify(str(repo), "pull_request", "refs/pull/1/merge", head, "", base)[0] == "product"
    sh(repo, "checkout", "-q", "-b", "docs-pr", base)
    docs = commit_files(repo, {"docs/a.md": "c\n"}, "docs")
    scope, reason = changes.classify(str(repo), "pull_request", "refs/pull/2/merge", docs, "", base)
    assert scope == "docs", reason


def test_main_push_uses_before_after(repo):
    repo, base = repo
    docs = commit_files(repo, {"docs/a.md": "b\n"}, "docs")
    assert changes.classify(str(repo), "push", "refs/heads/main", docs, base, "")[0] == "docs"
    code = commit_files(repo, {"src.rs": "b\n"}, "code")
    docs2 = commit_files(repo, {"docs/a.md": "c\n"}, "docs")
    # 一次快进带入代码与文档两个提交时，before..after 包含代码。
    assert changes.classify(str(repo), "push", "refs/heads/main", docs2, docs, "")[0] == "product"
    assert changes.classify(str(repo), "push", "refs/heads/main", docs2, code, "")[0] == "docs"


@pytest.mark.parametrize("event, ref, before, pr_base, message", [
    ("workflow_dispatch", "refs/heads/work", "", "", "always runs in full"),
    ("schedule", "refs/heads/main", "", "", "always runs in full"),
    ("push", "refs/tags/v1", "", "", "always runs in full"),
    ("push", "refs/heads/main", ZERO, "", "push before"),
    ("push", "refs/heads/main", "", "", "push before"),
    ("pull_request", "refs/pull/1/merge", "", "", "pull request base"),
    ("pull_request", "refs/pull/1/merge", "", ZERO, "pull request base"),
    ("push", "refs/heads/main", "f" * 40, "", "git diff"),
])
def test_unknown_or_missing_base_runs_in_full(repo, event, ref, before, pr_base, message):
    repo, _ = repo
    docs = commit_files(repo, {"docs/a.md": "b\n"}, "docs")
    scope, reason = changes.classify(str(repo), event, ref, docs, before, pr_base)
    assert scope == "product" and message in reason


def test_missing_origin_main_and_empty_diff_run_in_full(repo):
    repo, base = repo
    scope, reason = branch_push(repo, base)
    assert scope == "product" and "empty diff" in reason
    docs = commit_files(repo, {"docs/a.md": "b\n"}, "docs")
    sh(repo, "update-ref", "-d", "refs/remotes/origin/main")
    scope, reason = branch_push(repo, docs)
    assert scope == "product" and "merge-base" in reason


@pytest.mark.parametrize("path", ["docs/link.md", "tests/release/link.py"])
def test_mode_changes_run_in_full(repo, path):
    repo, _ = repo
    (repo / path).parent.mkdir(parents=True, exist_ok=True)
    (repo / path).symlink_to("/dev/null")
    sh(repo, "add", path)
    sh(repo, "commit", "-q", "-m", "link")
    scope, reason = branch_push(repo, sh(repo, "rev-parse", "HEAD"))
    assert scope == "product" and "120000" in reason


def test_executable_bit_runs_in_full(repo):
    repo, _ = repo
    sh(repo, "update-index", "--cacheinfo", f"100755,{sh(repo, 'hash-object', '-w', 'docs/a.md')},docs/a.md")
    sh(repo, "commit", "-q", "-m", "exec")
    scope, reason = branch_push(repo, sh(repo, "rev-parse", "HEAD"))
    assert scope == "product" and "100755" in reason


def test_deleted_and_renamed_documents(repo):
    repo, _ = repo
    sh(repo, "mv", "docs/a.md", "docs/b.md")
    sh(repo, "commit", "-q", "-m", "rename")
    assert branch_push(repo, sh(repo, "rev-parse", "HEAD"))[0] == "docs"
    sh(repo, "mv", "docs/b.md", "notes.md")
    sh(repo, "commit", "-q", "-m", "move out")
    scope, reason = branch_push(repo, sh(repo, "rev-parse", "HEAD"))
    assert scope == "product" and "notes.md" in reason


# CI 执行的测试与工具所在目录：其中以字符串引用、且在仓库中存在的 Markdown 都会影响 CI 结果，不能判为文档。
CI_READERS = ["tests/ci", "tests/release", "tests/packaging", "tests/platform", "tests/benchmarks", "tests/upgrade",
              "tests/compatibility_audit", "benchmarks", ".github/ci"]
QUOTED_MARKDOWN = re.compile(r"[\"']((?:docs/[^\"'{}]*|AGENTS)\.md)[\"']")
# 发版时经 API 读取 main 上的版本、CI 测试不读仓库中这份文件的 Markdown：失败记录（0044 第 3 条）保持文档类，
# 登记失败不触发全量 CI；格式不符由前置检查拒绝。
READ_FROM_MAIN = {"docs/testing/failure-log.md"}


def test_markdown_read_by_ci_is_not_documentation():
    root = Path(__file__).resolve().parents[2]
    referenced = set()
    for folder in CI_READERS:
        for source in (root / folder).rglob("*.py"):
            if source.name in ("test_ci_scripts.py", "changes.py"):  # 分类器自身的定义与用例
                continue
            for path in QUOTED_MARKDOWN.findall(source.read_text(encoding="utf-8")):
                if (root / path).is_file():
                    referenced.add(path)
    assert "docs/compatibility.md" in referenced
    leaked = sorted(p for p in referenced - READ_FROM_MAIN if changes.DOC_PATH.fullmatch(p) or p in changes.ROOT_DOCS)
    assert not leaked, f"read by CI but classified as documentation: {leaked}"


@pytest.mark.parametrize("workflow, scope, skip", [
    ("ci", "docs", True), ("ci", "tools", False), ("ci", "product", False),
    ("compare", "docs", True), ("compare", "tools", True), ("compare", "product", False),
])
def test_skip_by_workflow(workflow, scope, skip):
    assert changes.skip(workflow, scope) is skip


def test_unknown_workflow_is_rejected():
    with pytest.raises(ValueError):
        changes.skip("release", "docs")


def test_main_writes_github_output(repo, tmp_path, monkeypatch):
    repo, _ = repo
    tools = commit_files(repo, {"tests/release/x.py": "b\n"}, "tools")
    out = tmp_path / "output"
    monkeypatch.chdir(repo)
    for key, value in {"EVENT": "push", "REF": "refs/heads/work", "SHA": tools, "BEFORE": ZERO, "PR_BASE": "",
                       "GITHUB_OUTPUT": str(out)}.items():
        monkeypatch.setenv(key, value)
    monkeypatch.setenv("WORKFLOW", "compare")
    changes.main()
    monkeypatch.setenv("WORKFLOW", "ci")
    changes.main()
    monkeypatch.setenv("EVENT", "workflow_dispatch")
    monkeypatch.setenv("WORKFLOW", "compare")
    changes.main()
    assert out.read_text() == "skip=true\nskip=false\nskip=false\n"


def needs(mode, *results, classifier="success"):
    data = {"changes": {"result": classifier, "outputs": {} if mode is None else {"skip": mode}}}
    data.update({f"job{i}": {"result": r, "outputs": {}} for i, r in enumerate(results)})
    return data


@pytest.mark.parametrize("data", [
    needs("false", "success", "success"),
    needs("true", "skipped", "skipped"),
])
def test_summary_accepts_the_two_forms(data):
    assert summary.verdict(data)[0]


@pytest.mark.parametrize("data", [
    needs("false", "success", "skipped"),
    needs("false", "success", "failure"),
    needs("false", "cancelled", "success"),
    needs("true", "skipped", "success"),
    needs("true", "skipped", "failure"),
    needs("true", "skipped", "cancelled"),
    needs("true"),
    needs(None, "skipped", "skipped"),
    needs("", "success"),
    needs("yes", "skipped"),
    needs("false", "success", classifier="failure"),
    needs("true", "skipped", classifier="skipped"),
    {"job0": {"result": "success"}},
])
def test_summary_rejects_everything_else(data):
    assert not summary.verdict(data)[0]


def test_summary_main_exit_code(monkeypatch):
    monkeypatch.setenv("NEEDS", json.dumps(needs("true", "skipped")))
    assert summary.main() == 0
    monkeypatch.setenv("NEEDS", json.dumps(needs("true", "success")))
    assert summary.main() == 1


NOT_ACQUIRED = "The job was not acquired by Runner of type hosted even after multiple attempts"
MANUAL = "The run was canceled by @someone."


def job(name, conclusion, steps, note=None):
    """note：该 job 的注解；未给出时，没有步骤的 job 按未分配到执行机（与历史运行 46916871555 的实际注解相同）。"""
    if note is None:
        note = NOT_ACQUIRED if steps == 0 else "Process completed with exit code 1."
    return {"id": zlib.crc32(f"{name}/{conclusion}/{steps}".encode()), "name": name, "conclusion": conclusion,
            "steps": [{"name": f"s{i}"} for i in range(steps)], "note": note}


def notes(j):
    return [j["note"]]


@pytest.mark.parametrize("jobs, rerun", [
    # 未分配到执行机：没有步骤并带注解；汇总 job 随之失败，不参与判断。
    ([job("compare (macos-15)", "cancelled", 0), job("compare-pass", "failure", 3), job("x", "success", 5)], True),
    ([job("a", "cancelled", 0), job("b", "failure", 0), job("ci-pass", "failure", 2)], True),
    # 汇总 job 自己也未分配到执行机（运行结论为 cancelled）。
    ([job("a", "cancelled", 0), job("compare-pass", "cancelled", 0)], True),
    # 有一个失败的 job 执行过步骤：真实失败、超时或中途取消，不重跑。
    ([job("a", "cancelled", 0), job("b", "failure", 4), job("compare-pass", "failure", 3)], False),
    ([job("a", "cancelled", 2, MANUAL), job("compare-pass", "failure", 3)], False),
    # 排队中被手动取消：没有步骤，但没有未分配的注解。
    ([job("a", "cancelled", 0, MANUAL), job("compare-pass", "cancelled", 0, MANUAL)], False),
    ([job("a", "cancelled", 0), job("b", "cancelled", 0, MANUAL)], False),
    # 只有汇总 job 失败、或没有失败：不重跑。
    ([job("compare-pass", "failure", 3), job("x", "success", 5)], False),
    ([job("x", "success", 5), job("y", "skipped", 0)], False),
])
def test_capacity_only(jobs, rerun):
    assert capacity_rerun.capacity_only(jobs, notes)[0] is rerun


@pytest.mark.parametrize("jobs, posted", [
    ([job("a", "cancelled", 0), job("compare-pass", "cancelled", 0)], True),
    ([job("a", "failure", 0), job("compare-pass", "failure", 3)], True),
    ([job("a", "cancelled", 2, MANUAL), job("compare-pass", "failure", 3)], False),
    ([job("a", "cancelled", 0, MANUAL), job("compare-pass", "cancelled", 0, MANUAL)], False),
])
def test_capacity_rerun_entry(monkeypatch, jobs, posted):
    calls = []
    by_id = {j["id"]: j for j in jobs}

    def fake(*args):
        calls.append(args)
        if args[0] == "--paginate" and "/jobs?" in args[1]:
            return "\n".join(json.dumps(j) for j in jobs)
        if args[0] == "--paginate" and "/annotations?" in args[1]:
            return by_id[int(args[1].split("/check-runs/")[1].split("/")[0])]["note"] + "\n"
        return ""

    monkeypatch.setattr(capacity_rerun, "gh", fake)
    for key, value in {"REPO": "o/r", "RUN_ID": "7", "RUN_ATTEMPT": "1"}.items():
        monkeypatch.setenv(key, value)
    assert capacity_rerun.main() == 0
    assert (("-X", "POST", "repos/o/r/actions/runs/7/rerun-failed-jobs") in calls) is posted


def test_nightly_rerun_accepts_failure_and_cancelled_runs():
    # 汇总 job 也未分配到执行机时运行结论为 cancelled；只接受 failure 会让最需要恢复的夜间运行不被处理。
    text = (Path(__file__).resolve().parents[2] / ".github/workflows/nightly-rerun.yml").read_text()
    assert "conclusion == 'failure'" in text and "conclusion == 'cancelled'" in text
    assert "github.event.workflow_run.event == 'schedule'" in text and "run_attempt == 1" in text
