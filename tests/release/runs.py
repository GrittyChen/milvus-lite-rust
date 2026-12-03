"""发行工作流的前置检查与签发前复核（0044 第 6、10 条），以及签发环境的保护规则检查（0022）。

判定逻辑是纯函数，输入为 GitHub REST API 返回的运行与 job 对象；`Gh` 只负责经 gh api 取数，`Git` 只负责读本地仓库，
PyPI 与 TestPyPI 的查询经可注入的 urlopen。
"""

import argparse
import base64
import json
from pathlib import Path
import re
import subprocess
import sys
import http.client
import time
import urllib.error
import urllib.request

import ledger
from candidate import HEX40, HEX64, RELEASE_WORKFLOW, VERSION, CandidateError, require

INHERITED = {"ci": (".github/workflows/ci.yml", "ci-pass"), "compare": (".github/workflows/compare.yml", "compare-pass")}
# 继承只取推送与手动触发的运行：每晚的定时运行与它们并行，不能成为某次推送的「最新」结果（0044 迁移第 2 条）。
INHERITED_EVENTS = ("push", "workflow_dispatch")
ATTEST_JOB = "attest"
SIGN_STEP = "sign"
LEDGER = "docs/releases/consumed-versions.json"
FAILURE_LOG = "docs/testing/failure-log.md"
# 失败登记核对的工作流（0044 第 6 条）。
REGISTERED_WORKFLOWS = (*(path for path, _ in INHERITED.values()), RELEASE_WORKFLOW)
# 随上游失败的汇总 job 与发行工作流的门槛 job 不登记（失败记录的判据）。candidate 只在首步（前序 job 的结论汇总）
# 失败时算随上游失败；它自己的核对失败照常登记。
UNREGISTERED_JOBS = {"ci-pass", "compare-pass", "precheck"}
CANDIDATE_JOB, CANDIDATE_SUMMARY_STEP = "candidate", "前序 job 全部成功"
TIMEOUT_NOTE = "has exceeded the maximum execution time"
PACKAGE = "milvus-lite-rust"
INDEXES = ("https://pypi.org/pypi", "https://test.pypi.org/pypi")
USER_AGENT = "milvus-lite-rust-release-precheck"
# 发行流程的测试版本：只能是预发布，可以指向不在 main 上的提交（0044 第 6 条）。
TEST_VERSION = re.compile(r"0\.0\.\d+(?:a|b|rc)\d+")
FINAL_VERSION = re.compile(r"\d+\.\d+\.\d+")
PREVIOUS_TAG = "manylinux_2_28_x86_64"
# 某摘要上已有的证明只有这两类来源可以判定：本工作流 sign 步骤产生的构建来源证明（invocationId 指向签发它的运行），
# 与 GitHub 在不可变 Release 发布时自动生成的 Release 证明（本工作流不发布 Release）。
PROVENANCE = "https://slsa.dev/provenance/v1"
RELEASE_ATTESTATION = "https://in-toto.io/attestation/release/v0.2"


def run_ref(run):
    return {"id": run["id"], "attempt": run["run_attempt"]}


def inheritable(runs, sha, path):
    return [r for r in runs if r["head_sha"] == sha and r["path"] == path and r["event"] in INHERITED_EVENTS]


def run_snapshot(runs, sha, path):
    """同一提交该工作流可继承运行的 (ID, 最新 attempt)。重跑会增加 attempt 而不改创建时间，排队中的重跑也已计入。"""
    return sorted([r["id"], r["run_attempt"]] for r in inheritable(runs, sha, path))


def select_latest(runs, sha, path):
    """同一提交创建时间最新的推送或手动运行；它本身必须已完成且成功，旧的成功不能替代。"""
    runs = inheritable(runs, sha, path)
    require(runs, f"no push or dispatch {path} run for {sha}")
    latest = max(runs, key=lambda r: (r["created_at"], r["id"]))
    require(latest["status"] == "completed" and latest["conclusion"] == "success",
            f"latest {path} run {latest['id']} attempt {latest['run_attempt']} is {latest['status']}/{latest['conclusion']}")
    return latest


def check_job(jobs, name):
    matched = [j for j in jobs if j["name"] == name]
    require(len(matched) == 1 and matched[0]["status"] == "completed" and matched[0]["conclusion"] == "success",
            f"job {name} is not a single success: {[(j['status'], j['conclusion']) for j in matched]}")


def check_jobs_passed(jobs, path):
    """继承的运行中每个 job 都已完成且成功或跳过。跳过是否合法由汇总 job 判定（summary.py 的三种形态，0044 第 1 条），
    这里只防止汇总之外还有失败或未完成的 job。"""
    bad = [(j["name"], j["status"], j["conclusion"]) for j in jobs
           if j["status"] != "completed" or j["conclusion"] not in ("success", "skipped")]
    require(jobs and not bad, f"{path} run has jobs that did not pass: {bad}")


def signing_started(jobs):
    """签发步骤一旦开始即消费版本。跳过或排队的步骤不算；job 已分配执行机而步骤信息缺失时按已开始处理。"""
    for job in jobs:
        if job["name"] != ATTEST_JOB or job["conclusion"] == "skipped":
            continue
        steps = [s for s in job.get("steps") or [] if s["name"] == SIGN_STEP]
        if not steps:
            if job.get("runner_name"):
                return True
            continue
        if any(s["status"] != "queued" and s["conclusion"] != "skipped" for s in steps):
            return True
    return False


def release_attempts(runs, version, current):
    """同版本正式运行需要检查的 (运行 ID, attempt)：其他运行的全部 attempt，以及本运行此前的 attempt。

    本运行的较早 attempt 也可能已开始签发；只排除正在执行的这一个 attempt。
    """
    pairs = []
    for run in runs:
        if run["display_title"] != f"release v{version}" or run["path"] != RELEASE_WORKFLOW:
            continue
        last = current["attempt"] - 1 if run["id"] == current["id"] else run["run_attempt"]
        pairs += [(run["id"], attempt) for attempt in range(1, last + 1)]
    return pairs


def parse_ref(text):
    try:
        run_id, attempt = (int(x) for x in text.split("."))
    except ValueError as error:
        raise CandidateError(f"run reference must be <id>.<attempt>, got {text!r}") from error
    require(run_id > 0 and attempt > 0, f"run reference must be positive, got {text!r}")
    return {"id": run_id, "attempt": attempt}


# 只读接口的有限重试（0021 第 11 条传输层）：只对可判定为暂时性的传输错误，以及 HTTP 成功但响应体不是合法 JSON
# 的情形重试。任何 HTTP 4xx 都是确定的回答，不重试；429 也不重试，因为 gh api 的错误输出不含 Retry-After。
RETRY_DELAYS = (5, 15, 45)
# 文本取自 gh 的实际输出：DNS 等连接失败为「error connecting to <host>」，服务端断开为「…: EOF」。
TRANSIENT = re.compile(r"HTTP 50[0234]|stream error|CANCEL|timeout|timed out|connection reset|connection refused"
                       r"|unexpected EOF|: EOF$|error connecting to|TLS handshake", re.IGNORECASE | re.MULTILINE)
DEFINITE = re.compile(r"HTTP 4\d\d")


def transient(stderr):
    return not DEFINITE.search(stderr) and bool(TRANSIENT.search(stderr))


def retry_notice(operation, attempt, reason, delay):
    # 写到 stderr：precheck 把结果打印到 stdout，runner 两路都解析工作流命令。
    print(f"::warning title=transport-retry::{operation}: attempt {attempt} failed ({reason}); retrying in {delay}s",
          file=sys.stderr, flush=True)


class Gh:
    """经 gh api 取数。默认不重试；只读且失败可安全重试的调用方显式传 retry=True。0022 的保全路径（门闩与 save；
    verify 不访问接口）保持不重试：门闩是放行签发的唯一判据，失败发生在签发前、不消费版本。"""

    def __init__(self, repo, retry=False, sleep=time.sleep):
        self.repo = repo
        self.retry = retry
        self.sleep = sleep

    def _api(self, path, *extra):
        return subprocess.run(["gh", "api", "-H", "X-GitHub-Api-Version: 2022-11-28", *extra, f"repos/{self.repo}/{path}"],
                              capture_output=True, text=True)

    def _call(self, path, extra=(), parse=None):
        """返回 (result, value)。失败的 result 交给调用方判定；不重试的实例与逐次调用 _api 相同。"""
        attempts = len(RETRY_DELAYS) + 1 if self.retry else 1
        for attempt in range(attempts):
            result = self._api(path, *extra)
            if result.returncode != 0:
                if attempt + 1 == attempts or not transient(result.stderr):
                    return result, None
                reason = result.stderr.strip().splitlines()[-1]
            else:
                try:
                    return result, parse(result.stdout) if parse else result.stdout
                except json.JSONDecodeError as error:
                    if attempt + 1 == attempts:
                        raise
                    reason = f"invalid JSON in a successful response: {error}"
            retry_notice(f"gh api {path}", attempt + 1, reason, RETRY_DELAYS[attempt])
            self.sleep(RETRY_DELAYS[attempt])

    def get(self, path):
        result, value = self._call(path, parse=json.loads)
        require(result.returncode == 0, f"gh api {path} failed: {result.stderr.strip()}")
        return value

    def items(self, path, key):
        result, value = self._call(path, ("--paginate", "--jq", f".{key}[]"),
                                   parse=lambda out: [json.loads(line) for line in out.splitlines() if line])
        require(result.returncode == 0, f"gh api {path} failed: {result.stderr.strip()}")
        return value

    def absent(self, path):
        result, _ = self._call(path)
        if result.returncode == 0:
            return False
        require("HTTP 404" in result.stderr, f"gh api {path} failed: {result.stderr.strip()}")
        return True

    def raw(self, path):
        result, value = self._call(path, ("-H", "Accept: application/vnd.github.raw+json"))
        require(result.returncode == 0, f"gh api {path} failed: {result.stderr.strip()}")
        return value

    def workflow_runs(self, path, query=""):
        return self.items(f"actions/workflows/{Path(path).name}/runs?per_page=100{query}", "workflow_runs")

    def jobs(self, run_id, attempt):
        return self.items(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100", "jobs")


class Git:
    """读本地仓库中某个提交的文件与 tag。工作流的 checkout 带完整历史与 tag（fetch-depth: 0）。"""

    def __init__(self, directory="."):
        self.directory = directory

    def _run(self, *args):
        return subprocess.run(["git", "-C", str(self.directory), *args], capture_output=True)

    def show(self, commit, path):
        """文件内容（bytes）；提交中没有该文件时为 None，提交本身不存在时失败。"""
        require(self._run("cat-file", "-e", f"{commit}^{{commit}}").returncode == 0, f"commit {commit} is not in the repository")
        if self._run("cat-file", "-e", f"{commit}:{path}").returncode != 0:
            return None
        result = self._run("show", f"{commit}:{path}")
        require(result.returncode == 0, f"git show {commit}:{path} failed: {result.stderr.decode(errors='replace').strip()}")
        return result.stdout

    def commits(self, base, head):
        """base（不含）到 head（含）的提交，即 git rev-list base..head。"""
        result = self._run("rev-list", f"{base}..{head}")
        require(result.returncode == 0, f"git rev-list {base}..{head} failed: {result.stderr.decode(errors='replace').strip()}")
        commits = result.stdout.decode().split()
        require(all(HEX40.fullmatch(x) for x in commits), f"git rev-list {base}..{head} returned malformed commits")
        return commits


def inherited_runs(gh, sha):
    """继承的 CI / Compare 运行及同一提交可继承运行的快照。快照供签发前复核：较旧的运行被重跑时，按创建时间选出的
    最新运行不变，只有快照能看出 attempt 增加。"""
    refs, snapshot = {}, {}
    for name, (path, summary) in INHERITED.items():
        rows = gh.workflow_runs(path, f"&head_sha={sha}")
        latest = select_latest(rows, sha, path)
        jobs = gh.jobs(latest["id"], latest["run_attempt"])
        check_job(jobs, summary)
        check_jobs_passed(jobs, path)
        refs[name] = run_ref(latest)
        snapshot[name] = run_snapshot(rows, sha, path)
    return refs, snapshot


def tag_target(gh, version):
    """tag v<版本> 最终指向的提交；tag 不存在时为 None。附注 tag 逐层解引用。"""
    if gh.absent(f"git/ref/tags/v{version}"):
        return None
    obj = gh.get(f"git/ref/tags/v{version}")["object"]
    for _ in range(5):
        if obj["type"] == "commit":
            return obj["sha"]
        require(obj["type"] == "tag", f"tag v{version} points to a {obj['type']}")
        obj = gh.get(f"git/tags/{obj['sha']}")["object"]
    raise CandidateError(f"tag v{version} is nested too deeply")


def index_has(url, urlopen, sleep):
    """True / False 表示索引上有 / 没有（HTTP 404）该版本。5xx 与连接、读取错误按 RETRY_DELAYS 有限重试，用尽后失败；
    其余 HTTP 状态与无法解析的应答直接失败，不当作不存在。签发前复核在审批之后运行，一次抖动不应要求整体重跑。"""
    request = urllib.request.Request(url, headers={"Accept": "application/json", "User-Agent": USER_AGENT})
    for attempt in range(len(RETRY_DELAYS) + 1):
        try:
            with urlopen(request, timeout=60) as response:
                json.loads(response.read())
            return True
        except urllib.error.HTTPError as error:
            if error.code == 404:
                return False
            if error.code < 500 or attempt == len(RETRY_DELAYS):
                raise CandidateError(f"GET {url} returned HTTP {error.code}") from error
            reason = f"HTTP {error.code}"
        except ValueError as error:
            raise CandidateError(f"GET {url} failed: {error}") from error
        except (OSError, http.client.HTTPException) as error:
            if attempt == len(RETRY_DELAYS):
                raise CandidateError(f"GET {url} failed: {error}") from error
            reason = str(error) or type(error).__name__
        retry_notice(f"GET {url}", attempt + 1, reason, RETRY_DELAYS[attempt])
        sleep(RETRY_DELAYS[attempt])


def published_on(version, urlopen=urllib.request.urlopen, sleep=time.sleep):
    """PyPI 与 TestPyPI 中已有该版本的索引；都没有时为 None。只有 HTTP 404 算不存在。"""
    for index in INDEXES:
        if index_has(f"{index}/{PACKAGE}/{version}/json", urlopen, sleep):
            return index
    return None


def consumed_versions(gh, version, current, urlopen=urllib.request.urlopen, sleep=time.sleep):
    """返回已用判据（0044 第 10 条）中 tag 之外命中的那一项；None 表示未用。tag 一项由 check_release 核对：正式运行
    由 tag 触发，tag 必须存在且指向本提交，指向其他提交即拒绝。"""
    if any(r["tag_name"] == f"v{version}" or r["name"] == f"v{version}" for r in gh.items("releases?per_page=100", "")):
        return f"release v{version} exists"
    if version in ledger.loads(gh.raw(f"contents/{LEDGER}?ref=main")):
        return f"version {version} is in the ledger"
    # 运行列表只给出最新 attempt；较早的 attempt 可能已开始签发，逐个检查。
    for run_id, attempt in release_attempts(gh.workflow_runs(RELEASE_WORKFLOW), version, current):
        if signing_started(gh.jobs(run_id, attempt)):
            return f"run {run_id} attempt {attempt} started signing {version}"
    index = published_on(version, urlopen, sleep)
    if index is not None:
        return f"version {version} is on {index}"
    return None


def needs_registration(job, annotations):
    """失败记录的判据：failure 或 timed_out 且有步骤；cancelled、有步骤且带超时注解。汇总与门槛 job 不登记。"""
    if job["name"] in UNREGISTERED_JOBS or job["status"] != "completed" or not job.get("steps"):
        return False
    if job["name"] == CANDIDATE_JOB and any(s.get("name") == CANDIDATE_SUMMARY_STEP and s.get("conclusion") == "failure"
                                            for s in job["steps"]):
        return False
    if job["conclusion"] in ("failure", "timed_out"):
        return True
    return job["conclusion"] == "cancelled" and any(TIMEOUT_NOTE in note for note in annotations(job))


def registered(text):
    """失败记录表格中的 (运行 ID, attempt, job)。表格行格式不符时拒绝，不静默忽略。"""
    rows, header = set(), None
    for line in text.splitlines():
        if not line.startswith("|"):
            continue
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        if header is None:
            header = cells
            require(cells == ["日期", "运行", "attempt", "job", "用例", "特征", "处置"], f"failure log header differs: {cells}")
            continue
        if set(line) <= set("|- "):
            continue
        require(len(cells) == 7 and re.fullmatch(r"\d{4}-\d{2}-\d{2}", cells[0]) and cells[1].isdigit()
                and cells[2].isdigit() and cells[3] and cells[6], f"malformed failure log row {line!r}")
        rows.add((int(cells[1]), int(cells[2]), cells[3]))
    require(header is not None, "failure log has no table")
    return rows


def previous_release(gh):
    """最近一个已发布的正式 Release（API 的 latest 不含预发布与草稿），及其 Linux x86_64 wheel 的 API 摘要。"""
    data = gh.get("releases/latest")
    tag = data.get("tag_name")
    require(isinstance(tag, str) and tag.startswith("v") and FINAL_VERSION.fullmatch(tag[1:]),
            f"latest release tag {tag!r} is not a final version")
    version = tag[1:]
    wheel = f"milvus_lite_rust-{version}-cp310-abi3-{PREVIOUS_TAG}.whl"
    assets = [a for a in data.get("assets", []) if a.get("name") == wheel]
    require(len(assets) == 1, f"release {tag} does not have exactly one {wheel}")
    digest = assets[0].get("digest")
    require(isinstance(digest, str) and digest.startswith("sha256:") and HEX64.fullmatch(digest[7:]),
            f"release {tag} asset {wheel} has no sha256 digest")
    return {"version": version, "wheel": wheel, "sha256": digest[7:]}


def unregistered_failures(gh, git, sha, current, base):
    """上一正式版本的 tag（不含）到本提交（含）每个提交的 CI、Compare 与发行工作流运行，逐个 attempt 找出须登记而
    未登记的失败 job。登记读自 main 上最新的失败记录：运行中途出现的失败须能在发版前补登，不读 tag 所指提交中的文件。"""
    rows = registered(gh.raw(f"contents/{FAILURE_LOG}?ref=main"))

    def annotations(job):
        return [item.get("message", "") for item in gh.items(f"check-runs/{job['id']}/annotations", "")]

    missing = []
    for commit in git.commits(f"v{base}", sha):
        for path in REGISTERED_WORKFLOWS:
            for run in gh.workflow_runs(path, f"&head_sha={commit}"):
                if run["head_sha"] != commit or run["path"] != path:
                    continue
                last = current["attempt"] - 1 if run["id"] == current["id"] else run["run_attempt"]
                for attempt in range(1, last + 1):
                    for job in gh.jobs(run["id"], attempt):
                        if needs_registration(job, annotations) and (run["id"], attempt, job["name"]) not in rows:
                            missing.append(f"{run['id']}.{attempt} {job['name']}")
    return missing


def check_trigger(ref, mode, version):
    """正式运行只能由 tag v<版本> 触发（推送或从该 tag 手动触发）；演练只能从分支触发（0044 第 6 条）。"""
    if mode == "release":
        require(ref == f"refs/tags/v{version}", f"a release run must be triggered by tag v{version}, not {ref}")
    else:
        require(ref.startswith("refs/heads/"), f"a dry run must be triggered from a branch, not {ref}")


def check_on_main(gh, version, sha):
    """提交是 main 的祖先或就是 main 的 HEAD；测试版本例外。"""
    if TEST_VERSION.fullmatch(version):
        return
    status = gh.get(f"compare/{sha}...main").get("status")
    require(status in ("ahead", "identical"), f"commit {sha} is not on main (compare status {status!r})")


def check_release(gh, git, meta, run, urlopen, sleep=time.sleep):
    """正式运行在前置检查与签发前复核中共同的核对：tag 仍指向本提交、提交在 main 上、版本未用、失败均已登记。"""
    version, sha = meta["version"], meta["commit"]
    target = tag_target(gh, version)
    require(target == sha, f"tag v{version} points to {target}, not {sha}")
    check_on_main(gh, version, sha)
    hit = consumed_versions(gh, version, run, urlopen, sleep)
    require(hit is None, f"version already consumed: {hit}")
    missing = unregistered_failures(gh, git, sha, run, meta["previous"]["version"])
    require(not missing, f"failures since v{meta['previous']['version']} are not in {FAILURE_LOG}: {missing}")


# release-signing 的部署策略只允许 tag v*（0044「仓库与 PyPI 设置」）：正式运行只能由该 tag 触发并进入签发。
SIGNING_TAG_POLICY = {"name": "v*", "type": "tag"}


def signed_by_run(gh, digest, run_id):
    """返回该摘要上由运行 run_id（任一 attempt）签发的证明数；来源无法判定的证明一律报错。

    演练不得为正式附件签发证明。不能要求「该摘要没有任何证明」：sdist 可逐字节复现，产品源码自上一个
    正式版本未变时，分支上的演练与已发布版本的 sdist 摘要相同，其上有正式运行与 Release 的证明（0044 第 6 条）。"""
    path = f"attestations/sha256:{digest}"
    if gh.absent(path):
        return 0
    prefix = f"https://github.com/{gh.repo}/actions/runs/"
    count = 0
    for item in gh.items(f"{path}?per_page=100", "attestations"):
        try:
            statement = json.loads(base64.b64decode(item["bundle"]["dsseEnvelope"]["payload"], validate=True))
            kind = statement["predicateType"]
            invocation = statement["predicate"]["runDetails"]["metadata"]["invocationId"] if kind == PROVENANCE else None
        except (KeyError, TypeError, ValueError) as error:
            raise CandidateError(f"attestation on {digest} cannot be parsed: {error!r}") from None
        if kind == RELEASE_ATTESTATION:
            continue
        match = re.fullmatch(re.escape(prefix) + r"(\d+)/attempts/\d+", invocation or "")
        require(kind == PROVENANCE and match, f"attestation on {digest} has an unknown origin: {kind} {invocation}")
        count += int(match.group(1)) == run_id
    return count


def check_signing_environment(gh, name, owner_id):
    """签发环境须恰有一条必需审批人规则与一条部署策略规则：审批人只有仓库所有者、允许自审、管理员不能绕过；
    部署策略为自定义且恰为一条 tag v*。

    引用不存在的环境时 GitHub 会自动建出无保护的同名环境（0022 第 1 节），因此缺失与任何偏差都拒绝：不限部署
    分支、只允许受保护分支、分支策略或其他 tag 策略都不接受。prevent_self_review 只在 required_reviewers 规则对象内，
    环境对象顶层没有该字段（门闩探针实测）；具体的部署策略不在环境对象中，须另读 deployment-branch-policies。
    """
    env = gh.get(f"environments/{name}")
    require(isinstance(env, dict) and env.get("name") == name, f"environment {name} was not returned")
    rules = env.get("protection_rules")
    types = sorted(r.get("type") if isinstance(r, dict) else repr(r) for r in rules) if isinstance(rules, list) else rules
    require(types == ["branch_policy", "required_reviewers"],
            f"environment {name} must have exactly one required reviewers rule and one deployment policy rule: {types!r}")
    rule = next(r for r in rules if r["type"] == "required_reviewers")
    require(rule.get("prevent_self_review") is False, f"environment {name} must allow self-review (the owner triggers and approves)")
    reviewers = rule.get("reviewers")
    require(isinstance(reviewers, list) and len(reviewers) == 1 and isinstance(reviewers[0], dict)
            and reviewers[0].get("type") == "User" and isinstance(reviewers[0].get("reviewer"), dict)
            and type(reviewers[0]["reviewer"].get("id")) is int and reviewers[0]["reviewer"]["id"] == owner_id,
            f"environment {name} must have the repository owner as its only reviewer")
    require(env.get("can_admins_bypass") is False, f"environment {name} lets administrators bypass its protection rules")
    require(env.get("deployment_branch_policy") == {"protected_branches": False, "custom_branch_policies": True},
            f"environment {name} must restrict deployments to custom policies: {env.get('deployment_branch_policy')!r}")
    policies = [{"name": item.get("name"), "type": item.get("type")} if isinstance(item, dict) else item
                for item in gh.items(f"environments/{name}/deployment-branch-policies?per_page=100", "branch_policies")]
    require(policies == [SIGNING_TAG_POLICY], f"environment {name} must allow only the tag policy v*: {policies!r}")


def precheck(gh, git, args, urlopen=urllib.request.urlopen, sleep=time.sleep):
    """顺序：参数与触发方式 → 签发环境 → 上一版本 → 正式运行的核对 → 继承的 CI 与 Compare。
    继承运行放在最后，不满足前面各项时在第一分钟内失败，不必先等同一提交的 CI 与 Compare。
    演练只核对触发方式与继承的运行（0044 第 6 条），不读上一正式 Release：previous-reader 只在正式运行中执行。"""
    require(HEX40.fullmatch(args.sha) and VERSION.fullmatch(args.version), "sha and version must be canonical")
    check_trigger(args.ref, args.mode, args.version)
    meta = {"mode": args.mode, "version": args.version, "commit": args.sha, "run": {"id": args.run_id, "attempt": args.run_attempt}}
    if args.mode == "release":
        require(args.signing_environment and args.owner_id, "a release run must name its signing environment and owner")
        check_signing_environment(gh, args.signing_environment, args.owner_id)
        meta["previous"] = previous_release(gh)
        check_release(gh, git, meta, meta["run"], urlopen, sleep)
    meta["inherited"], meta["inherited_runs"] = inherited_runs(gh, args.sha)
    return meta


def recheck(gh, git, meta, run, urlopen=urllib.request.urlopen, sleep=time.sleep):
    # 只重跑失败 job 时前置检查不会重跑，meta 仍是旧 attempt；签发会落在新 attempt，证明与候选结果对不上，因此拒绝。
    require(meta["run"] == run, f"precheck ran in attempt {meta['run']}, signing would run in {run}; re-run all jobs")
    # 前置检查之后，同一提交上任何新运行或任何旧运行的重跑都是新证据，无论其进行中、失败还是成功都拒绝签发。
    inherited, snapshot = inherited_runs(gh, meta["commit"])
    require(inherited == meta["inherited"] and snapshot == meta["inherited_runs"],
            f"a newer CI / Compare run or re-run appeared since the precheck: {meta['inherited_runs']} -> {snapshot}")
    if meta["mode"] == "release":
        check_release(gh, git, meta, run, urlopen, sleep)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--repo", required=True)
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("precheck")
    p.add_argument("--sha", required=True)
    p.add_argument("--ref", required=True, help="GITHUB_REF of the run")
    p.add_argument("--version", required=True)
    p.add_argument("--mode", choices=("release", "dry-run"), required=True)
    p.add_argument("--run-id", type=int, required=True)
    p.add_argument("--run-attempt", type=int, required=True)
    p.add_argument("--signing-environment", default="")
    p.add_argument("--owner-id", type=int, default=0)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--git-dir", type=Path, default=Path("."))
    r = sub.add_parser("recheck")
    r.add_argument("--meta", type=Path, required=True)
    r.add_argument("--run-id", type=int, required=True)
    r.add_argument("--run-attempt", type=int, required=True)
    r.add_argument("--git-dir", type=Path, default=Path("."))
    a = sub.add_parser("not-signed", help="exit 0 only when no attestation on the digest came from the run")
    a.add_argument("--digest", required=True)
    a.add_argument("--run-id", type=int, required=True)
    args = parser.parse_args(argv)
    gh = Gh(args.repo, retry=True)
    try:
        if args.command == "not-signed":
            require(HEX64.fullmatch(args.digest), f"digest {args.digest!r}")
            count = signed_by_run(gh, args.digest, args.run_id)
            if count:
                print(f"sha256:{args.digest} has {count} attestation(s) from run {args.run_id}", file=sys.stderr)
                return 1
            print(f"sha256:{args.digest} has no attestation from run {args.run_id}")
        elif args.command == "precheck":
            meta = precheck(gh, Git(args.git_dir), args)
            args.out.write_text(json.dumps(meta, sort_keys=True, indent=2) + "\n")
            print(json.dumps(meta, sort_keys=True))
        else:
            recheck(gh, Git(args.git_dir), json.loads(args.meta.read_text()), {"id": args.run_id, "attempt": args.run_attempt})
            print("recheck passed")
    except CandidateError as error:
        print(f"release {args.command} failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
