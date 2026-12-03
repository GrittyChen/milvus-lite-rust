"""前置检查、签发前复核与发布附件核对的反证（0044 第 6、10 条）：触发方式不符、不在 main 上、进行中或失败的新运行、
已用的版本（含较早 attempt 与 PyPI）、未登记的失败、他次运行的证明、演练结果混入与篡改都必须被拒绝。"""

import http.client
import io
import json
from pathlib import Path
import shutil
from types import SimpleNamespace
import urllib.error

import pytest

import candidate as c
import release_set
import runs
from test_candidate import COMMIT, PREVIOUS, VERSION, build_env, build_inputs, identity, meta, stages

CI = ".github/workflows/ci.yml"
COMPARE = ".github/workflows/compare.yml"
PROBE = Path(__file__).parent / "fixtures" / "gate_probe"
OWNER = 11266581
SIGNING = "release-signing"
TAG = f"refs/tags/v{VERSION}"
EARLIER = "b" * 40
LOG_HEADER = "| 日期 | 运行 | attempt | job | 用例 | 特征 | 处置 |\n| --- | --- | --- | --- | --- | --- | --- |\n"


def probe(name):
    return json.loads((PROBE / name).read_text())


def signing_environment(name=SIGNING):
    """以探针的环境响应为基础的正确配置：必需审批人规则与部署策略规则各一条，关闭管理员绕过，部署策略为自定义；
    具体策略（只有 tag v*）由 deployment-branch-policies 另行返回。"""
    env = probe("environment.json")
    env["name"] = name
    env["can_admins_bypass"] = False
    env["deployment_branch_policy"] = {"protected_branches": False, "custom_branch_policies": True}
    return env


def policy(name="v*", type="tag"):
    """deployment-branch-policies 的条目，字段取自 pypi 环境的实际响应。"""
    return {"id": 68702830, "node_id": "MDE2OkdhdGVCcmFuY2hQb2xpY3k2ODcwMjgzMA==", "name": name, "type": type}


def run(id, created, status="completed", conclusion="success", sha=COMMIT, path=CI, attempt=1, title="CI", event="push"):
    return {"id": id, "run_attempt": attempt, "created_at": created, "status": status, "conclusion": conclusion,
            "head_sha": sha, "path": path, "display_title": title, "event": event}


def test_latest_run_is_by_creation_not_completion():
    assert runs.select_latest([run(1, "10:00"), run(2, "11:00")], COMMIT, CI)["id"] == 2
    with pytest.raises(c.CandidateError, match="in_progress"):
        runs.select_latest([run(1, "10:00"), run(2, "11:00", "in_progress", None)], COMMIT, CI)
    with pytest.raises(c.CandidateError, match="failure"):
        runs.select_latest([run(1, "10:00"), run(2, "11:00", conclusion="failure")], COMMIT, CI)
    for conclusion in ("cancelled", "skipped"):
        with pytest.raises(c.CandidateError):
            runs.select_latest([run(1, "10:00"), run(2, "11:00", conclusion=conclusion)], COMMIT, CI)
    with pytest.raises(c.CandidateError, match="no push or dispatch .* run"):
        runs.select_latest([run(1, "10:00", sha="b" * 40)], COMMIT, CI)


def test_other_workflows_commits_and_events_do_not_count():
    rows = [run(1, "10:00"), run(2, "12:00", sha="b" * 40, conclusion="failure"),
            run(3, "12:00", path=".github/workflows/x.yml", conclusion="failure"),
            # 每晚的定时运行与 PR 运行不继承，即使更新、失败或仍在进行。
            run(4, "13:00", "in_progress", None, event="schedule"), run(5, "13:00", conclusion="failure", event="pull_request")]
    assert runs.select_latest(rows, COMMIT, CI)["id"] == 1
    assert runs.select_latest(rows + [run(6, "14:00", event="workflow_dispatch")], COMMIT, CI)["id"] == 6
    assert runs.run_snapshot(rows, COMMIT, CI) == [[1, 1]]
    with pytest.raises(c.CandidateError, match="no push or dispatch"):
        runs.select_latest([run(4, "13:00", event="schedule")], COMMIT, CI)


def job(name, status="completed", conclusion="success", steps=None, runner="runner", id=0):
    return {"id": id, "name": name, "status": status, "conclusion": conclusion, "steps": steps, "runner_name": runner}


def step(status="completed", conclusion="success"):
    return {"name": runs.SIGN_STEP, "status": status, "conclusion": conclusion}


def test_summary_job_must_be_single_success():
    runs.check_job([job("ci-pass")], "ci-pass")
    for jobs in ([], [job("ci-pass", conclusion="skipped")], [job("ci-pass"), job("ci-pass")]):
        with pytest.raises(c.CandidateError):
            runs.check_job(jobs, "ci-pass")


def test_inherited_run_accepts_skipped_jobs_but_not_failures():
    # 汇总的第三种形态（0044 第 1 条）：工具类提交的 Compare 测试 job 全部跳过，汇总为 success。
    runs.check_jobs_passed([job("changes"), job("diff-3.0 (macos-15)", conclusion="skipped"), job("compare-pass")], COMPARE)
    for bad in (job("rust (macos-15)", conclusion="failure"), job("rust (macos-15)", conclusion="cancelled"),
                job("rust (macos-15)", "in_progress", None)):
        with pytest.raises(c.CandidateError, match="did not pass"):
            runs.check_jobs_passed([job("changes"), bad, job("ci-pass")], CI)
    with pytest.raises(c.CandidateError):
        runs.check_jobs_passed([], CI)


@pytest.mark.parametrize("jobs, started", [
    ([job("attest", steps=[step()])], True),
    ([job("attest", conclusion="failure", steps=[step(conclusion="failure")])], True),
    ([job("attest", "in_progress", None, steps=[step("in_progress", None)])], True),
    ([job("attest", conclusion="failure", steps=[])], True),
    ([job("attest", conclusion="failure", steps=[step(conclusion="skipped")])], False),
    ([job("attest", "in_progress", None, steps=[step("queued", None)])], False),
    ([job("attest", conclusion="skipped", steps=[])], False),
    ([job("attest", conclusion="cancelled", steps=[], runner=None)], False),
    ([job("candidate", steps=[step()])], False),
])
def test_signing_started(jobs, started):
    assert runs.signing_started(jobs) is started


def dry_run(**changes):
    return {**run(7, "09:00", path=runs.RELEASE_WORKFLOW, title=f"dry-run v{VERSION}"), **changes}


def latest_release(version=PREVIOUS["version"], digest=PREVIOUS["sha256"]):
    wheel = f"milvus_lite_rust-{version}-cp310-abi3-manylinux_2_28_x86_64.whl"
    return {"tag_name": f"v{version}", "assets": [{"name": wheel, "digest": f"sha256:{digest}"},
                                                  {"name": f"milvus_lite_rust-{version}.tar.gz", "digest": "sha256:" + "0" * 64}]}


class FakeGh:
    """按 REST 路径返回固定数据；jobs 以 (运行 ID, attempt) 为键，未登记的运行返回成功的汇总 job。

    tag v<VERSION> 默认指向 COMMIT（正式运行由它触发）；COMMIT 在 main 上；上一正式版本到 COMMIT 之间还有 EARLIER。
    """

    def __init__(self):
        self.ci = [run(1, "10:00")]
        self.compare = [run(2, "10:00", path=COMPARE, title="Compare")]
        self.release_runs, self.jobs_by_attempt, self.annotations = [], {}, {}
        self.tags, self.releases, self.ledger = {f"v{VERSION}": COMMIT}, [], {"format": 1, "versions": []}
        self.failure_log = LOG_HEADER
        self.policies = {SIGNING: [policy()]}
        self.paths = {f"environments/{SIGNING}": signing_environment(), f"compare/{COMMIT}...main": {"status": "ahead"},
                      "releases/latest": latest_release()}

    def workflow_runs(self, path, query=""):
        rows = {CI: self.ci, COMPARE: self.compare, runs.RELEASE_WORKFLOW: self.release_runs}[path]
        if query.startswith("&head_sha="):
            rows = [r for r in rows if r["head_sha"] == query.removeprefix("&head_sha=")]
        return rows

    def jobs(self, run_id, attempt):
        return self.jobs_by_attempt.get((run_id, attempt), [job("ci-pass"), job("compare-pass")])

    def absent(self, path):
        return path.removeprefix("git/ref/tags/") not in self.tags

    def items(self, path, key):
        if path.startswith("check-runs/"):
            return [{"message": m} for m in self.annotations.get(int(path.split("/")[1]), [])]
        if path.startswith("environments/"):
            assert path.endswith("/deployment-branch-policies?per_page=100") and key == "branch_policies", (path, key)
            name = path.split("/")[1]
            if name not in self.policies:
                raise c.CandidateError(f"gh api {path} failed: gh: Not Found (HTTP 404)")
            return self.policies[name]
        return self.releases

    def raw(self, path):
        return self.failure_log if path.startswith(f"contents/{runs.FAILURE_LOG}") else json.dumps(self.ledger)

    def get(self, path):
        if path.startswith("git/ref/tags/") and path.removeprefix("git/ref/tags/") in self.tags:
            return {"object": {"type": "commit", "sha": self.tags[path.removeprefix("git/ref/tags/")]}}
        if path not in self.paths:
            raise c.CandidateError(f"gh api {path} failed: gh: Not Found (HTTP 404)")
        return self.paths[path]


class FakeGit:
    def __init__(self):
        self.calls = []

    def commits(self, base, head):
        self.calls.append((base, head))
        assert (base, head) == (f"v{PREVIOUS['version']}", COMMIT)
        return [COMMIT, EARLIER]


def not_found(request, timeout):
    raise urllib.error.HTTPError(request.full_url, 404, "Not Found", {}, None)


def published(index):
    def urlopen(request, timeout):
        if request.full_url.startswith(index):
            return io.BytesIO(b'{"urls": []}')
        return not_found(request, timeout)
    return urlopen


def args(**changes):
    return SimpleNamespace(**{**dict(sha=COMMIT, ref=TAG, version=VERSION, mode="release", run_id=100, run_attempt=1,
                                     signing_environment=SIGNING, owner_id=OWNER), **changes})


def dry_args(**changes):
    return args(**{"mode": "dry-run", "ref": "refs/heads/ci/x", **changes})


@pytest.fixture
def gh():
    return FakeGh()


def no_sleep(seconds):
    pass


def precheck(gh, urlopen=not_found, **changes):
    return runs.precheck(gh, FakeGit(), args(**changes), urlopen, no_sleep)


def release_run(id, attempt, sha=COMMIT, conclusion="failure"):
    return run(id, "08:00", conclusion=conclusion, path=runs.RELEASE_WORKFLOW, attempt=attempt, title=f"release v{VERSION}",
               sha=sha)


def test_precheck_passes_and_records_runs(gh):
    out = precheck(gh)
    assert out["inherited"] == {"ci": {"id": 1, "attempt": 1}, "compare": {"id": 2, "attempt": 1}}
    assert out["inherited_runs"] == {"ci": [[1, 1]], "compare": [[2, 1]]}
    assert out["previous"] == PREVIOUS
    assert set(out) == {"mode", "version", "commit", "run", "inherited", "inherited_runs", "previous"}


@pytest.mark.parametrize("mutate, message", [
    (lambda gh: gh.ci.append(run(3, "11:00", "in_progress", None)), "in_progress"),
    (lambda gh: gh.ci.append(run(3, "11:00", conclusion="failure")), "failure"),
    (lambda gh: gh.jobs_by_attempt.update({(1, 1): [job("ci-pass", conclusion="failure")]}), "ci-pass"),
    (lambda gh: gh.jobs_by_attempt.update({(1, 1): [job("changes"), job("rust (macos-15)", conclusion="failure"),
                                                     job("ci-pass")]}), "did not pass"),
    # 版本已用（0044 第 10 条）：只有 tag 指向其他提交、只有 Release、只有台账、只有历史正式签发，各自都拒绝。
    (lambda gh: gh.tags.update({f"v{VERSION}": EARLIER}), "points to"),
    (lambda gh: gh.releases.append({"tag_name": f"v{VERSION}", "name": "x"}), "release"),
    (lambda gh: gh.ledger["versions"].append({"version": VERSION, "run_id": 5, "run_attempt": 1, "outcome": "abandoned"}), "ledger"),
    (lambda gh: gh.ledger.update(format=9), "ledger format"),
    (lambda gh: (gh.release_runs.append(release_run(50, 1, sha=EARLIER, conclusion="success")),
                 gh.jobs_by_attempt.update({(50, 1): [job("attest", conclusion="failure", steps=[step(conclusion="failure")])]})),
     "started signing"),
    # 提交不在 main 上。
    (lambda gh: gh.paths.update({f"compare/{COMMIT}...main": {"status": "diverged"}}), "not on main"),
    (lambda gh: gh.paths.update({f"compare/{COMMIT}...main": {"status": "behind"}}), "not on main"),
    (lambda gh: gh.paths.pop(f"compare/{COMMIT}...main"), "HTTP 404"),
    # 上一正式版本读不到或附件不符。
    (lambda gh: gh.paths.pop("releases/latest"), "HTTP 404"),
    (lambda gh: gh.paths.update({"releases/latest": dict(latest_release(), assets=[])}), "exactly one"),
    (lambda gh: gh.paths.update({"releases/latest": latest_release(digest="Z" * 64)}), "digest"),
    # latest 本不返回预发布；误标为正式版的 rc 不能成为上一正式版本。
    (lambda gh: gh.paths.update({"releases/latest": latest_release(version="1.1.0rc1")}), "not a final version"),
])
def test_precheck_rejects(gh, mutate, message):
    mutate(gh)
    with pytest.raises(c.CandidateError, match=message):
        precheck(gh)


@pytest.mark.parametrize("index", runs.INDEXES)
def test_version_on_pypi_or_testpypi_is_consumed(gh, index):
    with pytest.raises(c.CandidateError, match=f"is on {index}"):
        precheck(gh, published(index))


@pytest.mark.parametrize("error, calls", [
    (urllib.error.HTTPError("u", 503, "Unavailable", {}, None), 4), (urllib.error.URLError("timed out"), 4),
    (TimeoutError("read timed out"), 4), (http.client.IncompleteRead(b""), 4),
    # 4xx（404 除外）是确定的回答，不重试。
    (urllib.error.HTTPError("u", 403, "Forbidden", {}, None), 1)])
def test_pypi_query_errors_fail_instead_of_counting_as_absent(gh, error, calls):
    seen = []

    def urlopen(request, timeout):
        seen.append(request.full_url)
        raise error
    with pytest.raises(c.CandidateError, match="GET https://pypi.org"):
        precheck(gh, urlopen)
    assert len(seen) == calls


def test_pypi_transient_error_is_retried(gh):
    failures = [urllib.error.HTTPError("u", 502, "Bad Gateway", {}, None), ConnectionResetError("reset")]
    slept = []

    def urlopen(request, timeout):
        if failures:
            raise failures.pop(0)
        return not_found(request, timeout)
    runs.precheck(gh, FakeGit(), args(), urlopen, slept.append)
    assert slept == list(runs.RETRY_DELAYS[:2])


def test_pypi_answer_that_is_not_json_fails(gh):
    with pytest.raises(c.CandidateError, match="failed"):
        precheck(gh, lambda request, timeout: io.BytesIO(b"<html>"))


def test_pypi_queries_both_indexes_for_the_package():
    seen = []

    def urlopen(request, timeout):
        seen.append(request.full_url)
        return not_found(request, timeout)
    assert runs.published_on(VERSION, urlopen) is None
    assert seen == [f"https://pypi.org/pypi/milvus-lite-rust/{VERSION}/json",
                    f"https://test.pypi.org/pypi/milvus-lite-rust/{VERSION}/json"]


def test_annotated_tag_is_dereferenced(gh):
    gh.tags = {}
    gh.paths[f"git/ref/tags/v{VERSION}"] = {"object": {"type": "tag", "sha": "d" * 40}}
    gh.paths[f"git/tags/{'d' * 40}"] = {"object": {"type": "commit", "sha": COMMIT}}
    gh.absent = lambda path: path != f"git/ref/tags/v{VERSION}"
    precheck(gh)
    gh.paths[f"git/tags/{'d' * 40}"] = {"object": {"type": "commit", "sha": EARLIER}}
    with pytest.raises(c.CandidateError, match="points to"):
        precheck(gh)


def test_release_run_needs_the_tag_on_this_commit(gh):
    gh.tags = {}
    with pytest.raises(c.CandidateError, match="points to None"):
        precheck(gh)


@pytest.mark.parametrize("ref", ["refs/heads/main", "refs/heads/ci/x", "refs/tags/v9.9.9", f"refs/tags/{VERSION}"])
def test_release_run_must_be_triggered_by_its_tag(gh, ref):
    with pytest.raises(c.CandidateError, match="must be triggered by tag"):
        precheck(gh, ref=ref)


def test_dry_run_from_branch_passes_without_release_checks(gh):
    # 演练不要求提交在 main 上，不核对版本已用与失败登记（0044 第 6 条）。
    gh.paths[f"compare/{COMMIT}...main"] = {"status": "diverged"}
    gh.tags = {f"v{VERSION}": EARLIER}
    gh.ledger["versions"].append({"version": VERSION, "run_id": 5, "run_attempt": 1, "outcome": "abandoned"})
    gh.ci.insert(0, run(3, "09:00", conclusion="failure"))
    gh.jobs_by_attempt[(3, 1)] = [job("rust (macos-15)", conclusion="failure", steps=[{}])]
    # 演练不读上一正式 Release：latest 缺失或异常都不影响（previous-reader 只在正式运行中执行）。
    gh.paths.pop("releases/latest")
    out = runs.precheck(gh, None, dry_args(), published(runs.INDEXES[0]))
    assert out["mode"] == "dry-run" and "previous" not in out
    gh.paths["releases/latest"] = latest_release(version="1.1.0rc1")
    runs.precheck(gh, None, dry_args(), not_found)


@pytest.mark.parametrize("ref", [TAG, "refs/pull/1/merge"])
def test_dry_run_must_come_from_a_branch(gh, ref):
    with pytest.raises(c.CandidateError, match="from a branch"):
        runs.precheck(gh, None, dry_args(ref=ref), not_found)


def test_test_version_may_be_off_main(gh):
    version = "0.0.2rc1"
    gh.tags = {f"v{version}": COMMIT}
    gh.paths[f"compare/{COMMIT}...main"] = {"status": "diverged"}
    runs.precheck(gh, FakeGit(), args(version=version, ref=f"refs/tags/v{version}"), not_found)
    # 测试版本只能是预发布：0.0.N 正式版号与其他版本都要求在 main 上。
    for other in ("0.1.2rc1", "0.0.5"):
        with pytest.raises(c.CandidateError, match="not on main"):
            runs.check_on_main(gh, other, COMMIT)


def test_dry_runs_and_failures_before_signing_do_not_consume(gh):
    # 同版本只有演练（即使已签发演练文件）或签发前失败的正式运行：正式检查通过。
    gh.release_runs.append(release_run(50, 2, conclusion="success"))
    gh.jobs_by_attempt[(50, 1)] = [job("attest", conclusion="skipped", steps=[])]
    gh.jobs_by_attempt[(50, 2)] = [job("attest", conclusion="failure", steps=[step(conclusion="skipped")])]
    gh.release_runs.append(dry_run(id=60, conclusion="success"))
    gh.jobs_by_attempt[(60, 1)] = [job("attest", steps=[step()])]
    gh.failure_log = LOG_HEADER + "| 2026-12-03 | 50 | 2 | attest | 签发前复核 | 前置检查之后有新运行 | 缺陷，abc1234 修复 |\n"
    precheck(gh)


def test_earlier_attempt_that_started_signing_consumes_the_version(gh):
    gh.release_runs.append(release_run(50, 2, sha=EARLIER))
    gh.jobs_by_attempt[(50, 1)] = [job("attest", conclusion="failure", steps=[step(conclusion="failure")])]
    gh.jobs_by_attempt[(50, 2)] = [job("attest", conclusion="skipped", steps=[])]
    with pytest.raises(c.CandidateError, match="attempt 1 started signing"):
        precheck(gh)


def test_current_runs_earlier_attempt_that_started_signing_consumes_the_version(gh):
    # 本运行 attempt 1 已开始签发后失败，负责人重跑全部 job 进入 attempt 2：仍须拒绝。
    gh.release_runs.append(release_run(100, 2))
    gh.jobs_by_attempt[(100, 1)] = [job("attest", conclusion="failure", steps=[step(conclusion="failure")])]
    with pytest.raises(c.CandidateError, match="run 100 attempt 1 started signing"):
        precheck(gh, run_attempt=2)


def test_current_attempt_itself_is_not_counted(gh):
    gh.release_runs.append(release_run(100, 1))
    gh.jobs_by_attempt[(100, 1)] = [job("attest", "in_progress", None, steps=[step("in_progress", None)]),
                                     job("tests (linux-x86_64, python)", conclusion="failure", steps=[{}])]
    precheck(gh, run_attempt=1)


# ---- 失败登记（0044 第 3、6 条；判据见 docs/testing/failure-log.md） ----

def failed(name, id=0, conclusion="failure"):
    return job(name, conclusion=conclusion, steps=[{"name": "x"}], id=id)


def log_row(run_id, attempt, name):
    return f"| 2026-12-03 | {run_id} | {attempt} | {name} | 用例 | 特征 | 偶发 |\n"


def test_unregistered_failure_on_an_earlier_commit_blocks_the_release(gh):
    gh.ci.append(run(30, "07:00", sha=EARLIER, conclusion="failure", attempt=2, event="schedule"))
    gh.jobs_by_attempt[(30, 1)] = [failed("rust (macos-15)"), failed("ci-pass")]
    with pytest.raises(c.CandidateError, match=r"not in docs/testing/failure-log.md: \['30.1 rust \(macos-15\)'\]"):
        precheck(gh)
    gh.failure_log += log_row(30, 1, "rust (macos-15)")
    precheck(gh)
    # 登记须对上运行、attempt 与 job 三者。
    for row in (log_row(30, 2, "rust (macos-15)"), log_row(31, 1, "rust (macos-15)"), log_row(30, 1, "rust (ubuntu-24.04)")):
        gh.failure_log = LOG_HEADER + row
        with pytest.raises(c.CandidateError, match="failure-log"):
            precheck(gh)


@pytest.mark.parametrize("workflow", [COMPARE, runs.RELEASE_WORKFLOW])
def test_every_registered_workflow_is_checked(gh, workflow):
    rows = gh.compare if workflow == COMPARE else gh.release_runs
    rows.append(run(40, "07:00", sha=EARLIER, conclusion="failure", path=workflow, title=f"dry-run v{VERSION}"))
    gh.jobs_by_attempt[(40, 1)] = [failed("diff-3.0 (macos-15)")]
    with pytest.raises(c.CandidateError, match="40.1"):
        precheck(gh)


def test_earlier_attempt_of_the_current_run_must_be_registered(gh):
    gh.release_runs.append(release_run(100, 2))
    gh.jobs_by_attempt[(100, 1)] = [failed("tests (macos-x86_64, python)")]
    with pytest.raises(c.CandidateError, match="100.1 tests"):
        precheck(gh, run_attempt=2)


@pytest.mark.parametrize("bad, note, needed", [
    (failed("rust (macos-15)", id=7, conclusion="cancelled"), "The job has exceeded the maximum execution time of 1h0m0s", True),
    (failed("rust (macos-15)", id=7, conclusion="cancelled"), "The operation was canceled.", False),
    (failed("rust (macos-15)", id=7, conclusion="cancelled"), None, False),
    # 未分配到执行机：0 个步骤。
    (job("rust (macos-15)", conclusion="failure", steps=[], id=7), None, False),
    (job("rust (macos-15)", conclusion="cancelled", steps=[], id=7),
     "The job was not acquired by Runner of type hosted even after multiple attempts", False),
    (failed("compare-pass"), None, False),
    (failed("precheck"), None, False),
    (job("candidate", conclusion="failure", steps=[{"name": "前序 job 全部成功", "conclusion": "failure"}]), None, False),
    # candidate 自身的核对失败（如已测摘要与装配清单不符）照常登记。
    (job("candidate", conclusion="failure", steps=[{"name": "前序 job 全部成功", "conclusion": "success"},
                                                   {"name": "候选结果与 SHA256SUMS", "conclusion": "failure"}]), None, True),
    (failed("rust (macos-15)", conclusion="timed_out"), None, True),
    (failed("attest"), None, True),
    (job("rust (macos-15)", "in_progress", None, steps=[{}]), None, False),
])
def test_registration_criteria(gh, bad, note, needed):
    gh.ci.append(run(30, "07:00", sha=EARLIER, conclusion="failure"))
    gh.jobs_by_attempt[(30, 1)] = [bad]
    gh.annotations[7] = [note] if note else []
    if needed:
        with pytest.raises(c.CandidateError, match="30.1"):
            precheck(gh)
    else:
        precheck(gh)


@pytest.mark.parametrize("text, message", [
    ("", "no table"),
    ("| 日期 | 运行 | job |\n| --- | --- | --- |\n", "header"),
    (LOG_HEADER + "| 2026-12-03 | 30 | x | rust | 用例 | 特征 | 偶发 |\n", "malformed"),
    (LOG_HEADER + "| 2026-12-03 | 30 | 1 | rust | 用例 | 特征 |\n", "malformed"),
    (LOG_HEADER + "| 12/03 | 30 | 1 | rust | 用例 | 特征 | 偶发 |\n", "malformed"),
    (LOG_HEADER + "| 2026-12-03 | 30 | 1 | rust | 用例 | 特征 |  |\n", "malformed"),
])
def test_failure_log_must_be_well_formed(gh, text, message):
    gh.failure_log = text
    with pytest.raises(c.CandidateError, match=message):
        precheck(gh)


def test_failure_log_rows_are_parsed():
    # 不读仓库中的失败记录：它是文档类，登记失败不应触发全量 CI；格式不符由前置检查在第一分钟内拒绝。
    assert runs.registered(LOG_HEADER + log_row(30, 1, "rust (macos-15)")) == {(30, 1, "rust (macos-15)")}


def test_failure_log_is_read_from_main(gh):
    seen = []
    raw = gh.raw
    gh.raw = lambda path: seen.append(path) or raw(path)
    precheck(gh)
    assert f"contents/{runs.FAILURE_LOG}?ref=main" in seen


# ---- 签发前复核 ----

def recheck(gh, recorded, run, urlopen=not_found):
    return runs.recheck(gh, FakeGit(), recorded, run, urlopen, no_sleep)


def test_recheck_rejects_partial_rerun(gh):
    recorded = precheck(gh)
    with pytest.raises(c.CandidateError, match="re-run all jobs"):
        recheck(gh, recorded, {"id": 100, "attempt": 2})


def test_recheck_rejects_newer_inherited_run_and_consumed_version(gh):
    recorded = precheck(gh)
    recheck(gh, recorded, {"id": 100, "attempt": 1})
    gh.compare.append(run(9, "12:00", path=COMPARE, title="Compare"))
    with pytest.raises(c.CandidateError, match="newer"):
        recheck(gh, recorded, {"id": 100, "attempt": 1})
    gh.compare.pop()
    gh.ci[0] = dict(gh.ci[0], run_attempt=2)
    with pytest.raises(c.CandidateError, match="newer"):
        recheck(gh, recorded, {"id": 100, "attempt": 1})
    gh.ci[0] = dict(gh.ci[0], run_attempt=1)
    # 每晚的定时运行在构建期间出现，不改变继承的运行。
    gh.ci.append(run(10, "13:00", "in_progress", None, event="schedule"))
    recheck(gh, recorded, {"id": 100, "attempt": 1})
    with pytest.raises(c.CandidateError, match="is on https://test.pypi.org"):
        recheck(gh, recorded, {"id": 100, "attempt": 1}, published(runs.INDEXES[1]))
    gh.tags[f"v{VERSION}"] = EARLIER
    with pytest.raises(c.CandidateError, match="points to"):
        recheck(gh, recorded, {"id": 100, "attempt": 1})


def test_recheck_rejects_failure_registered_too_late(gh):
    recorded = precheck(gh)
    gh.ci.append(run(30, "11:00", sha=EARLIER, conclusion="failure", event="schedule"))
    gh.jobs_by_attempt[(30, 1)] = [failed("rust (macos-15)")]
    with pytest.raises(c.CandidateError, match="failure-log"):
        recheck(gh, recorded, {"id": 100, "attempt": 1})


def test_recheck_of_a_dry_run_skips_release_checks(gh):
    recorded = runs.precheck(gh, None, dry_args(), not_found)
    gh.tags = {}
    runs.recheck(gh, None, recorded, {"id": 100, "attempt": 1}, published(runs.INDEXES[0]))


@pytest.mark.parametrize("status, conclusion", [("queued", None), ("in_progress", None), ("completed", "failure"),
                                                ("completed", "success")])
def test_recheck_rejects_rerun_of_an_older_run(gh, status, conclusion):
    # 前置检查时较旧的运行 A 已成功、较新的 B 被选中；构建期间重跑 A，A 的创建时间不变，按创建时间仍选 B。
    gh.ci.insert(0, run(3, "09:00"))
    recorded = precheck(gh)
    assert recorded["inherited"]["ci"] == {"id": 1, "attempt": 1}
    gh.ci[0] = run(3, "09:00", status, conclusion, attempt=2)
    with pytest.raises(c.CandidateError, match="re-run appeared"):
        recheck(gh, recorded, {"id": 100, "attempt": 1})


def test_git_commits_lists_the_range(tmp_path):
    import subprocess

    def git(*argv):
        return subprocess.run(["git", "-C", str(tmp_path), *argv], check=True, capture_output=True, text=True).stdout.strip()
    git("init", "-q")
    for name in ("a", "b", "c"):
        git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", name)
        if name == "a":
            git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "tag", "-a", "v1.0.0", "-m", "v1.0.0")
    head = git("rev-parse", "HEAD")
    assert runs.Git(tmp_path).commits("v1.0.0", head) == git("rev-list", "v1.0.0..HEAD").split()
    assert len(runs.Git(tmp_path).commits("v1.0.0", head)) == 2
    with pytest.raises(c.CandidateError, match="rev-list"):
        runs.Git(tmp_path).commits("v9.9.9", head)


REPO = "owner/repo"


@pytest.fixture
def release_dir(tmp_path):
    artifacts, fi = build_inputs(tmp_path)
    out = c.write(meta(), identity(), artifacts, fi, stages(), build_env(), tmp_path / "out")
    directory = tmp_path / "release"
    directory.mkdir()
    for name in c.formal_names(VERSION):
        shutil.copy2(artifacts / name, directory / name)
    shutil.copy2(out, directory / out.name)
    shutil.copy2(out.parent / "SHA256SUMS", directory / "SHA256SUMS")
    return directory


def statement(subjects, run_id=100, attempt=2, commit=COMMIT, workflow=runs.RELEASE_WORKFLOW):
    invocation = f"https://github.com/{REPO}/actions/runs/{run_id}/attempts/{attempt}"
    return {"subject": [{"name": n, "digest": {"sha256": d}} for n, d in subjects.items()],
            "predicate": {"runDetails": {"metadata": {"invocationId": invocation}},
                          "buildDefinition": {"externalParameters": {"workflow": {"path": workflow}},
                                              "resolvedDependencies": [{"digest": {"gitCommit": commit}}]}}}


def duplicated_subject(signed):
    signed["subject"].append(dict(signed["subject"][0]))
    return signed


def transparency_log(directory, *extra):
    """模拟透明日志：签发时的七个文件共享一个多主体证明；extra 为同摘要上的其他证明。"""
    log = [statement({p.name: c.sha256_file(p) for p in directory.iterdir()}), *extra]
    calls = []

    def statements_for(path, repo, commit=None):
        calls.append((path.name, commit))
        digest = c.sha256_file(path)
        found = [s for s in log if digest in {x["digest"]["sha256"] for x in s["subject"]}]
        c.require(repo == REPO and found, f"no attestation for {path.name}")
        return found
    return statements_for, calls


def test_release_set_verifies(release_dir):
    statements_for, calls = transparency_log(release_dir)
    data = release_set.verify(release_dir, VERSION, REPO, statements_for, prepare=lambda d: None)
    assert data["mode"] == "release"
    assert calls[0] == ("candidate-1.2.0rc3-100-2.json", None)
    assert sorted(name for name, _ in calls[1:]) == sorted(p.name for p in release_dir.iterdir())
    assert all(commit == COMMIT for _, commit in calls[1:])


def tamper_mode(directory):
    path = next(directory.glob("candidate-*.json"))
    data = json.loads(path.read_text())
    data["mode"] = "dry-run"
    path.write_text(json.dumps(data, sort_keys=True, indent=2) + "\n")


@pytest.mark.parametrize("mutate, message", [
    (lambda d: next(d.glob("candidate-*.json")).unlink(), "expected one candidate result"),
    (tamper_mode, "no attestation"),
    (lambda d: (d / "dry-run-candidate-1.2.0rc3-101-1.json").write_text("{}"), "extra"),
    (lambda d: (d / "milvus_lite_rust-1.2.0rc3.tar.gz").write_bytes(b"other"), "exactly the seven"),
    (lambda d: (d / "SHA256SUMS").unlink(), "missing"),
    (lambda d: (d / "extra.whl").write_bytes(b""), "extra"),
])
def test_release_set_rejects(release_dir, mutate, message):
    statements_for, _ = transparency_log(release_dir)
    mutate(release_dir)
    with pytest.raises(c.CandidateError, match=message):
        release_set.verify(release_dir, VERSION, REPO, statements_for)


@pytest.mark.parametrize("other, message", [
    (lambda s: statement(s, run_id=101), "attested by .*/runs/101/"),
    (lambda s: statement(s, attempt=1), "attested by .*/attempts/1"),
    (lambda s: statement(s, commit="b" * 40), "attested for"),
    (lambda s: statement(s, workflow=".github/workflows/other.yml"), "attested for"),
    (lambda s: statement({k: v for k, v in s.items() if k != "SHA256SUMS"}), "exactly the seven"),
    (lambda s: duplicated_subject(statement(s)), "exactly the seven"),
])
def test_release_set_rejects_attestations_from_other_invocations(release_dir, other, message):
    signed = {p.name: c.sha256_file(p) for p in release_dir.iterdir()}
    statements_for, _ = transparency_log(release_dir, other(signed))
    with pytest.raises(c.CandidateError, match=message):
        release_set.verify(release_dir, VERSION, REPO, statements_for)


def test_release_set_rejects_when_only_another_run_attested(release_dir):
    signed = {p.name: c.sha256_file(p) for p in release_dir.iterdir()}

    def statements_for(path, repo, commit=None):
        return [statement(signed, run_id=101)]
    with pytest.raises(c.CandidateError, match="runs/101/"):
        release_set.verify(release_dir, VERSION, REPO, statements_for)


def test_release_set_rejects_dry_run_result_even_if_attested(release_dir):
    tamper_mode(release_dir)
    path = next(release_dir.glob("candidate-*.json"))
    sums = c.parse_sums((release_dir / "SHA256SUMS").read_text())
    sums[path.name] = c.sha256_file(path)
    (release_dir / "SHA256SUMS").write_text(c.sums_text(sums))
    statements_for, _ = transparency_log(release_dir)
    with pytest.raises(c.CandidateError, match="does not match content"):
        release_set.verify(release_dir, VERSION, REPO, statements_for)


def test_release_set_rejects_inconsistent_signed_set(release_dir):
    # 即使七个文件一起签发，SHA256SUMS 与附件不符仍须拒绝。
    sums = c.parse_sums((release_dir / "SHA256SUMS").read_text())
    sums[c.formal_names(VERSION)[0]] = "0" * 64
    (release_dir / "SHA256SUMS").write_text(c.sums_text(sums))
    statements_for, _ = transparency_log(release_dir)
    with pytest.raises(c.CandidateError, match="SHA256SUMS does not match"):
        release_set.verify(release_dir, VERSION, REPO, statements_for)


def test_release_set_prepare_hook_and_version(release_dir):
    statements_for, _ = transparency_log(release_dir)

    def reject(data):
        raise c.CandidateError("tag exists")
    with pytest.raises(c.CandidateError, match="tag exists"):
        release_set.verify(release_dir, VERSION, REPO, statements_for, prepare=reject)
    with pytest.raises(c.CandidateError, match="expected one candidate result"):
        release_set.verify(release_dir, "1.2.0rc4", REPO, statements_for)


@pytest.mark.parametrize("mutate, message", [
    (lambda gh: gh.tags.update({f"v{VERSION}": COMMIT}), "tag"),
    (lambda gh: gh.releases.append({"tag_name": f"v{VERSION}", "name": "x"}), "release"),
    (lambda gh: gh.ledger["versions"].append({"version": VERSION, "run_id": 99, "run_attempt": 1, "outcome": "candidate"}), "ledger records run"),
    (lambda gh: gh.ledger["versions"].append({"version": VERSION, "run_id": 100, "run_attempt": 2, "outcome": "abandoned"}), "outcome"),
    (lambda gh: gh.ledger.update(versions={}), "list"),
])
def test_prepare_checks(gh, mutate, message):
    data = meta()
    gh.tags.clear()  # 旧的人工发布准备要求 tag 尚不存在（第 3 阶段改为核对 Release）。
    release_set.prepare_checks(gh, data)
    gh.ledger["versions"].append({"version": VERSION, "run_id": 100, "run_attempt": 2, "outcome": "candidate"})
    release_set.prepare_checks(gh, data)
    gh.ledger["versions"].clear()
    mutate(gh)
    with pytest.raises(c.CandidateError, match=message):
        release_set.prepare_checks(gh, data)


def test_probe_environment_fields():
    # 探针实测：prevent_self_review 只在必需审批人规则内，环境对象顶层没有该字段。
    env = probe("environment.json")
    assert "prevent_self_review" not in env
    assert [(r["type"], r.get("prevent_self_review")) for r in env["protection_rules"]] == \
        [("required_reviewers", False), ("branch_policy", None)]


def env_gh(env, policies=None):
    gh = FakeGh()
    if env is None:
        del gh.paths[f"environments/{SIGNING}"]
    else:
        gh.paths[f"environments/{SIGNING}"] = env
    if policies is not None:
        gh.policies[SIGNING] = policies
    return gh


def with_rule(**changes):
    env = signing_environment()
    env["protection_rules"][0].update(changes)
    return env


def with_reviewers(*reviewers):
    env = signing_environment()
    env["protection_rules"][0]["reviewers"] = list(reviewers)
    return env


def reviewer(id=OWNER, type="User"):
    return {"type": type, "reviewer": {"id": id, "login": "someone"}}


def test_signing_environment_accepts_the_required_configuration():
    runs.check_signing_environment(env_gh(signing_environment()), SIGNING, OWNER)


ONLY_REVIEWERS = [r for r in signing_environment()["protection_rules"] if r["type"] == "required_reviewers"]


@pytest.mark.parametrize("env, message", [
    (None, "HTTP 404"),
    (dict(signing_environment(), protection_rules=[]), "exactly one required reviewers rule and one deployment policy rule"),
    (dict(signing_environment(), protection_rules=signing_environment()["protection_rules"] * 2), "exactly one"),
    (dict(signing_environment(), protection_rules=[{"type": "wait_timer", "wait_timer": 5}]), "exactly one"),
    (dict(signing_environment(), protection_rules=signing_environment()["protection_rules"] + [{"type": "branch_policy"}]), "exactly one"),
    (dict(signing_environment(), protection_rules=signing_environment()["protection_rules"] + [{"type": "custom_rule"}]), "exactly one"),
    # 0044 之前的配置：只有审批规则、部署分支不限。
    (dict(signing_environment(), protection_rules=ONLY_REVIEWERS, deployment_branch_policy=None), "exactly one"),
    (with_rule(prevent_self_review=True), "self-review"),
    ({**signing_environment(), "protection_rules": [
        {k: v for k, v in signing_environment()["protection_rules"][0].items() if k != "prevent_self_review"},
        *signing_environment()["protection_rules"][1:]]}, "self-review"),
    (with_reviewers(), "only reviewer"),
    (with_reviewers(reviewer(), reviewer(42)), "only reviewer"),
    (with_reviewers(reviewer(42)), "only reviewer"),
    (with_reviewers(reviewer(type="Team")), "only reviewer"),
    (with_reviewers(reviewer(id=str(OWNER))), "only reviewer"),
    (dict(signing_environment(), can_admins_bypass=True), "bypass"),
    ({k: v for k, v in signing_environment().items() if k != "can_admins_bypass"}, "bypass"),
    (dict(signing_environment(), deployment_branch_policy=None), "custom policies"),
    (dict(signing_environment(), deployment_branch_policy={"protected_branches": True, "custom_branch_policies": False}),
     "custom policies"),
    ({k: v for k, v in signing_environment().items() if k != "deployment_branch_policy"}, "custom policies"),
    (signing_environment("other"), "was not returned"),
])
def test_signing_environment_rejects(env, message):
    with pytest.raises(c.CandidateError, match=message):
        runs.check_signing_environment(env_gh(env), SIGNING, OWNER)


@pytest.mark.parametrize("policies", [
    [], [policy("main", "branch")], [policy("v*", "branch")], [policy("v1*")], [policy("*")],
    [policy(), policy("main", "branch")], [policy(), policy()], [{"name": "v*"}],
])
def test_signing_environment_allows_only_the_tag_policy(policies):
    # 无限制、分支策略与其他 tag 策略都拒绝。
    with pytest.raises(c.CandidateError, match="only the tag policy v"):
        runs.check_signing_environment(env_gh(signing_environment(), policies), SIGNING, OWNER)


def test_signing_environment_policies_must_be_readable():
    gh = env_gh(signing_environment())
    del gh.policies[SIGNING]
    with pytest.raises(c.CandidateError, match="HTTP 404"):
        runs.check_signing_environment(gh, SIGNING, OWNER)


def test_precheck_checks_the_signing_environment_only_for_release_runs():
    gh = env_gh(dict(signing_environment(), can_admins_bypass=True))
    with pytest.raises(c.CandidateError, match="bypass"):
        precheck(gh)
    runs.precheck(gh, None, dry_args(), not_found)
    runs.precheck(env_gh(None), None, dry_args(signing_environment="", owner_id=0), not_found)
    for missing in (dict(signing_environment=""), dict(owner_id=0)):
        with pytest.raises(c.CandidateError, match="signing environment and owner"):
            precheck(env_gh(signing_environment()), **missing)


def probe_attest(name):
    """探针中引用环境的 job 名为 gate；改为 attest 后即发行工作流在等待审批或被拒绝时的 jobs 响应。"""
    jobs = probe(name)["jobs"]
    for item in jobs:
        if item["name"] == "gate":
            item["name"] = runs.ATTEST_JOB
    return jobs


def test_probe_waiting_and_rejected_attest_has_not_started_signing():
    waiting, rejected = probe_attest("jobs-waiting.json"), probe_attest("jobs-rejected.json")
    attest = [j for j in waiting if j["name"] == runs.ATTEST_JOB][0]
    assert (attest["status"], attest["runner_name"], attest["steps"]) == ("waiting", None, [])
    attest = [j for j in rejected if j["name"] == runs.ATTEST_JOB][0]
    assert (attest["conclusion"], attest["runner_name"], attest["steps"]) == ("failure", "", [])
    assert runs.signing_started(waiting) is False and runs.signing_started(rejected) is False


def test_release_run_rejected_at_the_gate_does_not_consume(gh):
    # 被拒绝的 attest 没有步骤：既不消费版本，也不要求登记。
    gh.release_runs.append(release_run(50, 1))
    gh.jobs_by_attempt[(50, 1)] = probe_attest("jobs-rejected.json")
    precheck(gh)
