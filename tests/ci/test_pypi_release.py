"""PyPI 上传工具的反证（0042，0044 第 9 条）：上传守卫（Release 已发布且不可变、tag 指向冻结提交、待传文件与 Release 附件
逐字节相同、流程测试版本只能上传 TestPyPI、冻结 tag 是否纳入 PyPI）、索引上的现有文件只能属于本组且同名同哈希、
恢复入口的上传 job 按 verify job 的摘要核对文件、wheel 在前 sdist 最后、可见性等待的上限与立即失败条件、
恢复入口工作流的身份与权限约束。"""

import gzip
import hashlib
import io
import json
from pathlib import Path
import re
import subprocess
import sys
import urllib.error

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / ".github" / "ci"))

import pypi_release as pp  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
VERSION = "0.9.0rc2"
NAMES = pp.c.formal_names(VERSION)
PYPI = f"python -m pip install --only-binary milvus-lite-rust milvus-lite-rust=={VERSION}"
REPO = "owner/repo"


def frozen_tree(tmp_path, export=True, readme=PYPI, version=VERSION):
    """冻结 tag 的检出：检查器、README，tag v<版本> 指向 HEAD。"""
    root = tmp_path / "frozen"
    (root / "tests" / "packaging").mkdir(parents=True)
    body = "def release_install_commands(version):\n    return set()\n"
    if export:
        body += ("def pypi_install_command(version):\n"
                 "    return f'python -m pip install --only-binary milvus-lite-rust milvus-lite-rust=={version}'\n")
    (root / "tests" / "packaging" / "check_artifacts.py").write_text(body)
    (root / "README.md").write_text(f"# t\n\n```bash\n{readme}\n```\n")
    git = ["git", "-C", str(root), "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
    for command in (["init", "-q"], ["add", "."], ["commit", "-q", "-m", "x"], ["tag", f"v{version}"]):
        subprocess.run(git + command, check=True, capture_output=True)
    return root


def head(tag_dir):
    return subprocess.run(["git", "-C", str(tag_dir), "rev-parse", "HEAD"], check=True, capture_output=True,
                          text=True).stdout.strip()


def release_dir(tmp_path, commit="0" * 40, version=VERSION):
    root = tmp_path / "release"
    root.mkdir(parents=True)
    sums = {}
    for name in pp.c.formal_names(version):
        body = name.encode()
        (root / name).write_bytes(body)
        sums[name] = hashlib.sha256(body).hexdigest()
    # 真实 Release 的 SHA256SUMS 还覆盖候选结果 JSON（共六行），它不上传，也不应出现在待传或等待的集合中。
    candidate = f"candidate-{version}-1-1.json"
    text = json.dumps({"commit": commit})
    (root / candidate).write_text(text)
    (root / "SHA256SUMS").write_text(pp.c.sums_text({**sums, candidate: hashlib.sha256(text.encode()).hexdigest()}))
    return root, sums


class Body(io.BytesIO):
    def __init__(self, data, headers=()):
        super().__init__(data)
        self.headers = dict(headers)


def simple_body(files, compress=True):
    data = json.dumps({"files": [{"filename": n, "hashes": {"sha256": d}} for n, d in files.items()]}).encode()
    return Body(gzip.compress(data), {"Content-Encoding": "gzip"}) if compress else Body(data)


class Index:
    """假的索引 JSON API 与 simple 索引：files 为 None 时返回 404。"""

    def __init__(self, target, files=None, status=None):
        self.target, self.files, self.status, self.urls = target, files, status, []

    def __call__(self, request, timeout):
        self.urls.append(request.full_url)
        if self.status is not None:
            raise urllib.error.HTTPError(request.full_url, self.status, "x", {}, None)
        if self.files is None:
            raise urllib.error.HTTPError(request.full_url, 404, "not found", {}, None)
        if request.full_url.startswith(pp.INDEXES[self.target]["simple"]):
            return simple_body(self.files)
        host = pp.INDEXES[self.target]["files"]
        urls = [{"filename": n, "digests": {"sha256": d}, "url": f"{host}packages/aa/bb/{n}"}
                for n, d in self.files.items()]
        return io.BytesIO(json.dumps({"urls": urls}).encode())


class Args:
    def __init__(self, **kw):
        self.__dict__.update(kw)


class Github:
    """假的 GitHub 接口：releases/tags/v<版本> 按 release 目录给出已发布、不可变的 Release；其余地址交给 index。"""

    def __init__(self, directory, index, **changes):
        self.directory, self.index, self.changes, self.requests = directory, index, changes, []

    def release(self):
        tag = f"v{VERSION}"
        assets = [{"name": p.name, "state": "uploaded", "size": p.stat().st_size,
                   "digest": f"sha256:{pp.c.sha256_file(p)}",
                   "browser_download_url": f"https://github.com/{REPO}/releases/download/{tag}/{p.name}"}
                  for p in sorted(self.directory.iterdir())]
        data = {"tag_name": tag, "draft": False, "prerelease": True, "immutable": True, "assets": assets}
        for key, value in self.changes.items():
            value(data) if callable(value) else data.update({key: value})
        return data

    def __call__(self, request, timeout):
        if request.full_url.startswith("https://api.github.com/"):
            self.requests.append(request)
            assert request.full_url == f"https://api.github.com/repos/{REPO}/releases/tags/v{VERSION}"
            return io.BytesIO(json.dumps(self.release()).encode())
        return self.index(request, timeout)


def guard_args(tmp_path, target="pypi", tag_dir=None, **kw):
    tag_dir = tag_dir or frozen_tree(tmp_path)
    directory, _ = release_dir(tmp_path, head(tag_dir))
    return Args(repo=REPO, version=VERSION, target=target, tag_dir=tag_dir, dir=directory, **kw)


def guard(args, index, **changes):
    github = Github(args.dir, index, **changes)
    pending = pp.guard(args, "token", github)
    assert [r.get_header("Authorization") for r in github.requests] == ["Bearer token"]
    return [path.name for path in pending]


@pytest.mark.parametrize("version", ["0.0.1rc903", "0.0.2rc1", "0.0.2"])
def test_flow_test_versions_only_go_to_testpypi(version):
    with pytest.raises(pp.PublishError, match="release-flow test version"):
        pp.check_version(version, "pypi")
    pp.check_version(version, "testpypi")


@pytest.mark.parametrize("version", ["v0.9.0rc2", "0.9.0rc2 ", "0.9.0-rc.2", ""])
def test_bad_version_rejected(version):
    with pytest.raises(pp.PublishError, match="bad version"):
        pp.check_version(version, "pypi")


def test_unknown_target_rejected():
    with pytest.raises(pp.PublishError, match="unknown target"):
        pp.check_version(VERSION, "pypi.org")


def test_guard_passes_and_lists_pending_files(tmp_path):
    index = Index("pypi")
    assert guard(guard_args(tmp_path), index) == pp.upload_order(NAMES)
    assert index.urls == [f"https://pypi.org/pypi/milvus-lite-rust/{VERSION}/json"]


def test_guard_lists_only_the_missing_files_wheels_first(tmp_path):
    # 已传两个 wheel：只列出其余两个 wheel 与 sdist，sdist 最后（0044「迁移」第 3 条）。
    args = guard_args(tmp_path)
    _, sums = release_dir(tmp_path / "x")
    wheels = [n for n in NAMES if n.endswith(".whl")]
    pending = guard(args, Index("pypi", {n: sums[n] for n in wheels[:2]}))
    assert pending == wheels[2:] + [f"milvus_lite_rust-{VERSION}.tar.gz"]
    assert guard(args, Index("pypi", sums)) == []


@pytest.mark.parametrize("change, message", [
    ({"draft": True}, "draft"),
    ({"immutable": False}, "not immutable"),
    ({"prerelease": False}, "prerelease flag"),
    ({"tag_name": "v0.9.0rc1"}, "release tag"),
    ({"assets": lambda d: d["assets"].pop()}, r"\.tar\.gz differs from the Release asset"),
    ({"assets": lambda d: d["assets"][0].update(digest="sha256:" + "e" * 64)}, "differs from the Release asset"),
], ids=["draft", "mutable", "prerelease", "tag", "missing-asset", "asset-digest"])
def test_guard_requires_the_published_immutable_release(tmp_path, change, message):
    with pytest.raises((pp.PublishError, pp.public_release.PublicCheckError), match=message):
        guard(guard_args(tmp_path), Index("pypi"), **change)


def test_guard_requires_the_files_to_equal_the_release_assets(tmp_path):
    args = guard_args(tmp_path)
    github = Github(args.dir, Index("pypi"))
    release = github.release()
    (args.dir / NAMES[0]).write_bytes(b"tampered")
    github.release = lambda: release
    with pytest.raises(pp.PublishError, match=f"{re.escape(NAMES[0])} differs from the Release asset"):
        pp.guard(args, "token", github)


def test_guard_requires_the_tag_to_point_to_the_candidate_commit(tmp_path):
    tag_dir = frozen_tree(tmp_path)
    directory, _ = release_dir(tmp_path, "1" * 40)
    args = Args(repo=REPO, version=VERSION, target="pypi", tag_dir=tag_dir, dir=directory)
    with pytest.raises(pp.public_release.PublicCheckError, match="candidate commit is"):
        guard(args, Index("pypi"))


def test_pypi_target_requires_a_frozen_tag_that_publishes_to_pypi(tmp_path):
    with pytest.raises(pp.public_release.PublicCheckError, match="do not publish to PyPI"):
        guard(guard_args(tmp_path / "a", tag_dir=frozen_tree(tmp_path / "fa", export=False)), Index("pypi"))
    with pytest.raises(pp.public_release.PublicCheckError, match="PyPI install command"):
        guard(guard_args(tmp_path / "b", tag_dir=frozen_tree(tmp_path / "fb", readme="x")), Index("pypi"))


def test_testpypi_target_accepts_an_old_frozen_tag(tmp_path):
    # TestPyPI 演练用已发布的旧版本，它们的冻结 tag 没有 PyPI 命令（0042 决策 11）。
    args = guard_args(tmp_path, target="testpypi", tag_dir=frozen_tree(tmp_path / "old", export=False))
    index = Index("testpypi")
    assert guard(args, index) == pp.upload_order(NAMES)
    assert index.urls == [f"https://test.pypi.org/pypi/milvus-lite-rust/{VERSION}/json"]


def test_guard_rejects_foreign_or_different_files(tmp_path):
    args = guard_args(tmp_path)
    _, sums = release_dir(tmp_path / "x")
    with pytest.raises(pp.PublishError, match="outside this release"):
        guard(args, Index("pypi", {**sums, "milvus_lite_rust-0.9.0rc2-cp310-abi3-win_amd64.whl": "a" * 64}))
    with pytest.raises(pp.PublishError, match="with sha256"):
        guard(args, Index("pypi", {NAMES[0]: "b" * 64}))


def test_guard_rejects_files_that_differ_from_sums(tmp_path):
    # Release 附件本身与 SHA256SUMS 不符：附件逐字节相同仍须拒绝。
    args = guard_args(tmp_path)
    (args.dir / NAMES[0]).write_bytes(b"tampered")
    with pytest.raises(pp.PublishError, match="differs from SHA256SUMS"):
        guard(args, Index("pypi"))


def test_guard_requires_all_five_files(tmp_path):
    args = guard_args(tmp_path)
    sums = pp.c.parse_sums((args.dir / "SHA256SUMS").read_text())
    del sums[NAMES[-1]]
    (args.dir / "SHA256SUMS").write_text(pp.c.sums_text(sums))
    with pytest.raises(pp.PublishError, match="lacks"):
        guard(args, Index("pypi"))


@pytest.mark.parametrize("status", [403, 500])
def test_index_errors_other_than_404_fail(tmp_path, status):
    with pytest.raises(pp.PublishError, match=f"HTTP {status}"):
        guard(guard_args(tmp_path), Index("pypi", status=status))


def test_guard_writes_the_upload_order(tmp_path, monkeypatch):
    args = guard_args(tmp_path)
    monkeypatch.setenv("GH_TOKEN", "token")
    monkeypatch.setattr(pp, "guard", lambda a, token: [a.dir / n for n in pp.upload_order(NAMES)])
    out = tmp_path / "order.txt"
    assert pp.main(["guard", "--repo", REPO, "--version", VERSION, "--target", "pypi", "--tag-dir", str(args.tag_dir),
                    "--dir", str(args.dir), "--out", str(out)]) == 0
    assert [Path(line).name for line in out.read_text().splitlines()] == pp.upload_order(NAMES)
    monkeypatch.delenv("GH_TOKEN")
    assert pp.main(["guard", "--repo", REPO, "--version", VERSION, "--target", "pypi", "--tag-dir", str(args.tag_dir),
                    "--dir", str(args.dir)]) == 1


def test_index_must_serve_files_from_its_own_host(tmp_path):
    class Elsewhere(Index):
        def __call__(self, request, timeout):
            urls = [{"filename": NAMES[0], "digests": {"sha256": "a" * 64}, "url": f"https://evil.example/{NAMES[0]}"}]
            return io.BytesIO(json.dumps({"urls": urls}).encode())
    with pytest.raises(pp.PublishError, match="serves"):
        pp.index_files("pypi", VERSION, Elsewhere("pypi"))


def test_upload_order_puts_sdist_last():
    order = pp.upload_order(NAMES)
    assert order[-1] == f"milvus_lite_rust-{VERSION}.tar.gz"
    assert all(name.endswith(".whl") for name in order[:-1]) and len(order) == 5


def test_files_checks_the_verified_sums(tmp_path, capsys):
    directory, _ = release_dir(tmp_path)
    sums = directory / "SHA256SUMS"
    digest = hashlib.sha256(sums.read_bytes()).hexdigest()
    pp.files(Args(version=VERSION, target="pypi", dir=directory, sums=sums, sums_sha256=digest))
    printed = capsys.readouterr().out.split()
    assert [Path(p).name for p in printed] == pp.upload_order(NAMES)
    with pytest.raises(pp.PublishError, match="changed between jobs"):
        pp.files(Args(version=VERSION, target="pypi", dir=directory, sums=sums, sums_sha256="c" * 64))
    (directory / NAMES[0]).write_bytes(b"tampered")
    with pytest.raises(pp.PublishError, match="verified SHA256SUMS"):
        pp.files(Args(version=VERSION, target="pypi", dir=directory, sums=sums, sums_sha256=digest))


class Clock:
    def __init__(self):
        self.now = 0.0

    def __call__(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


def wait_args(tmp_path, target="pypi", timeout=60, interval=15):
    directory, sums = release_dir(tmp_path)
    path = directory / "SHA256SUMS"
    return Args(version=VERSION, target=target, sums=path, sums_sha256=hashlib.sha256(path.read_bytes()).hexdigest(),
                timeout=timeout, interval=interval), sums


class Sequence:
    """JSON API 依次返回给定的索引状态；None 表示 404，"down" 表示连接失败。simple 索引另给状态，默认与末项相同。"""

    def __init__(self, target, states, simple=None):
        self.target, self.states, self.calls = target, list(states), 0
        self.simple = list(simple or [self.states[-1]])

    def __call__(self, request, timeout):
        if "/simple/" in request.full_url:
            assert request.get_header("Accept").startswith("application/vnd.pypi.simple.v1+json")
            state = self.simple.pop(0) if len(self.simple) > 1 else self.simple[0]
            if state == "down":
                raise urllib.error.URLError("timed out")
            return Index(self.target, state)(request, timeout)
        state = self.states[min(self.calls, len(self.states) - 1)]
        self.calls += 1
        if state == "down":
            raise urllib.error.URLError("timed out")
        return Index(self.target, state)(request, timeout)


def test_wait_visible_waits_until_exactly_the_five_files(tmp_path):
    args, sums = wait_args(tmp_path)
    clock = Clock()
    opener = Sequence("pypi", [None, "down", {NAMES[0]: sums[NAMES[0]]}, sums])
    pp.wait_visible(args, opener, clock, clock.sleep)
    assert opener.calls == 4 and clock.now == 45


def test_wait_visible_also_waits_for_the_index_pip_reads(tmp_path):
    """JSON API 已列出、pip 所读的 simple 索引仍是旧缓存时继续等待。"""
    args, sums = wait_args(tmp_path)
    old = {"milvus_lite_rust-0.1.0.tar.gz": "e" * 64}
    clock = Clock()
    pp.wait_visible(args, Sequence("pypi", [sums], [None, old, "down", {**old, **sums}]), clock, clock.sleep)
    assert clock.now == 45
    clock = Clock()
    with pytest.raises(pp.PublishError, match="after 60 s: simple index does not list yet"):
        pp.wait_visible(args, Sequence("pypi", [sums], [old]), clock, clock.sleep)
    clock = Clock()
    with pytest.raises(pp.PublishError, match="simple index has .* with sha256"):
        pp.wait_visible(args, Sequence("pypi", [sums], [{**sums, NAMES[0]: "d" * 64}]), clock, clock.sleep)
    assert clock.now == 0


def test_simple_index_responses():
    expected = {NAMES[0]: "a" * 64}
    assert pp.simple_missing("pypi", expected, lambda *_, **__: simple_body(expected, compress=False)) == []
    for body in (b"<html>", b"[]", b'{"files": [{"filename": "x"}]}'):
        with pytest.raises(pp.PublishError, match="malformed index"):
            pp.simple_missing("pypi", expected, lambda *_, body=body, **__: Body(body))
    with pytest.raises(pp.PublishError, match="HTTP 503"):
        pp.simple_missing("pypi", expected, Index("pypi", status=503))


def test_wait_visible_gives_up_at_the_deadline(tmp_path):
    args, _ = wait_args(tmp_path, timeout=60)
    clock = Clock()
    with pytest.raises(pp.PublishError, match="after 60 s: not yet listed"):
        pp.wait_visible(args, Sequence("pypi", [None]), clock, clock.sleep)
    assert clock.now <= 60


def test_wait_visible_fails_at_once_on_foreign_or_different_files(tmp_path):
    args, sums = wait_args(tmp_path)
    clock = Clock()
    with pytest.raises(pp.PublishError, match="outside this release"):
        pp.wait_visible(args, Sequence("pypi", [{**sums, "x.whl": "a" * 64}]), clock, clock.sleep)
    with pytest.raises(pp.PublishError, match="with sha256"):
        pp.wait_visible(args, Sequence("pypi", [{NAMES[0]: "d" * 64}]), clock, clock.sleep)
    assert clock.now == 0


def test_main_rejects_flow_test_version_before_anything(capsys, tmp_path, monkeypatch):
    monkeypatch.setenv("GH_TOKEN", "token")
    assert pp.main(["guard", "--repo", REPO, "--version", "0.0.2rc1", "--target", "pypi", "--tag-dir", str(tmp_path),
                    "--dir", str(tmp_path)]) == 1
    assert "release-flow test version" in capsys.readouterr().err


def test_candidate_result_in_sums_is_never_uploaded(tmp_path, capsys):
    args = guard_args(tmp_path)
    assert len(pp.c.parse_sums((args.dir / "SHA256SUMS").read_text())) == 6
    assert guard(args, Index("pypi")) == pp.upload_order(NAMES)
    sums = args.dir / "SHA256SUMS"
    capsys.readouterr()
    pp.files(Args(version=VERSION, target="pypi", dir=args.dir, sums=sums,
                  sums_sha256=hashlib.sha256(sums.read_bytes()).hexdigest()))
    assert [Path(p).name for p in capsys.readouterr().out.split()] == pp.upload_order(NAMES)


class Listing:
    """直接给出索引 JSON 的 urls 列表。"""

    def __init__(self, urls):
        self.urls = urls

    def __call__(self, request, timeout):
        return io.BytesIO(json.dumps({"urls": self.urls}).encode())


def entry(name, host="https://files.pythonhosted.org/", path="packages/aa/bb/", digest="a" * 64):
    return {"filename": name, "digests": {"sha256": digest}, "url": f"{host}{path}{name}"}


def test_index_lists_each_file_once():
    with pytest.raises(pp.PublishError, match="twice"):
        pp.index_files("pypi", VERSION, Listing([entry(NAMES[0]), entry(NAMES[0])]))


@pytest.mark.parametrize("target, item", [
    ("pypi", entry(NAMES[0], path="packages/aa/bb/x-")),
    ("pypi", entry(NAMES[0], host="https://test-files.pythonhosted.org/")),
    ("testpypi", entry(NAMES[0])),
    ("pypi", entry(NAMES[0], host="https://files.pythonhosted.org.evil.example/")),
], ids=["name-suffix", "pypi-from-test-host", "testpypi-from-pypi-host", "lookalike-host"])
def test_index_file_address_must_match_host_and_name(target, item):
    with pytest.raises(pp.PublishError, match="serves"):
        pp.index_files(target, VERSION, Listing([item]))


def test_index_file_addresses_accepted_per_target():
    assert pp.index_files("pypi", VERSION, Listing([entry(NAMES[0])])) == {NAMES[0]: "a" * 64}
    test = entry(NAMES[0], host="https://test-files.pythonhosted.org/")
    assert pp.index_files("testpypi", VERSION, Listing([test])) == {NAMES[0]: "a" * 64}


def test_wait_visible_keeps_waiting_through_read_timeouts(tmp_path):
    args, sums = wait_args(tmp_path)
    clock = Clock()
    calls = []

    def opener(request, timeout):
        calls.append(1)
        if len(calls) == 1:
            raise TimeoutError("read timed out")
        return Index("pypi", sums)(request, timeout)
    pp.wait_visible(args, opener, clock, clock.sleep)
    assert len(calls) == 3 and clock.now == 15


# ---- 工作流约束 ----

WORKFLOW = ROOT / ".github" / "workflows" / "pypi-publish.yml"
MAIN_GUARD = "    if: github.ref == 'refs/heads/main'"


def jobs(text):
    found, job = {}, None
    for line in text.split("\njobs:\n", 1)[1].splitlines():
        if re.match(r"^  [a-z][a-z0-9-]*:\s*$", line):
            job = line.strip()[:-1]
            found[job] = []
        elif job:
            found[job].append(line)
    return {name: "\n".join(lines) for name, lines in found.items()}


def steps(body):
    found = []
    for line in body.splitlines():
        if line.startswith("      - "):
            found.append(line)
        elif found:
            found[-1] += "\n" + line
    return found


def step(body, marker):
    matched = [s for s in steps(body) if marker in s]
    return matched[0] if len(matched) == 1 else ""


def case_branch(body, label):
    match = re.search(rf"^\s+{label}\) (.*?) ;;$", body, re.M)
    return match.group(1) if match else ""


def workflow_problems(text):
    problems = []
    found = jobs(text)
    if sorted(found) != ["pypi-pass", "upload", "verify"]:
        return [f"jobs are {sorted(found)}"]
    verify, upload, summary = found["verify"], found["upload"], found["pypi-pass"]
    for name in ("verify", "upload"):
        body = found[name]
        if MAIN_GUARD not in body.splitlines():
            problems.append(f"{name} is not restricted to refs/heads/main")
        if body.count("          ref: ${{ github.sha }}") != body.count("path: default") or "path: default" not in body:
            problems.append(f"{name}: default checkout not bound to github.sha")
    checkouts = [s for s in steps(text) if "uses: actions/checkout@" in s]
    if not checkouts or any("persist-credentials: false" not in s for s in checkouts):
        problems.append("a checkout persists credentials")
    header = "\n".join(line for line in text.split("\njobs:\n", 1)[0].splitlines() if not line.lstrip().startswith("#"))
    if "id-token" in verify or "id-token" in header or "id-token" in summary:
        problems.append("id-token outside the upload job")
    if "      id-token: write" not in upload.splitlines():
        problems.append("upload has no id-token")
    if "      attestations: read" not in verify.splitlines():
        problems.append("verify cannot read attestations")
    if "    environment: ${{ inputs.target }}" not in upload.splitlines():
        problems.append("upload does not run in the target environment")
    if "    needs: verify" not in upload.splitlines():
        problems.append("upload does not depend on verify")
    if "frozen/tests/release/release_set.py" not in step(verify, "release_set"):
        problems.append("verify does not use the frozen release_set")
    guard_step = step(verify, "pypi_release.py guard")
    if "default/.github/ci/pypi_release.py guard " not in guard_step or "--tag-dir frozen" not in guard_step \
            or "GH_TOKEN: ${{ github.token }}" not in guard_step:
        problems.append("verify does not run the upload guard against the frozen tag")
    if '--target "$TARGET"' not in step(upload, "pypi_release.py files "):
        problems.append("files does not check the target")
    if "path: ${{ runner.temp }}/release\n" not in step(verify, "upload-artifact"):
        problems.append("verify does not hand over the verified release directory")
    if "SUMS_SHA256: ${{ needs.verify.outputs.sums_sha256 }}" not in upload:
        problems.append("upload does not take the digest from verify")
    for marker in ("pypi_release.py files ", "pypi_release.py wait-visible "):
        if '--sums-sha256 "$SUMS_SHA256"' not in step(upload, marker):
            problems.append(f"{marker.strip()} does not use the verified digest")
    upload_step = step(upload, "uv publish")
    if "--trusted-publishing always" not in upload_step or "< /dev/null" not in upload_step:
        problems.append("upload does not force trusted publishing with closed stdin")
    if '< "$RUNNER_TEMP/upload-order.txt"' not in upload_step:
        problems.append("upload does not follow the order from files")
    if "--publish-url https://test.pypi.org/legacy/" not in case_branch(upload_step, "testpypi"):
        problems.append("testpypi does not use the TestPyPI upload endpoint")
    if "--publish-url" in case_branch(upload_step, "pypi") or "https://pypi.org/simple/" not in case_branch(upload_step, "pypi"):
        problems.append("pypi branch is wrong")
    if any(not re.search(r"\bbash \.github/ci/install_uv\.sh\b", line) for line in text.splitlines()
           if "install_uv.sh" in line and not line.lstrip().startswith("#")):
        problems.append("install_uv.sh is not run with bash")
    for block in re.findall(r"run: \|?\n?((?:.*\n)*?)(?=\s+- |\s*\n  [a-z]|\Z)", text):
        if "${{ inputs." in block or "${{ github.event" in block:
            problems.append("inputs interpolated into a run block")
            break
    if "    if: always()" not in summary.splitlines() or "    needs: [verify, upload]" not in summary.splitlines() \
            or 'test "$VERIFY" = success && test "$UPLOAD" = success' not in summary:
        problems.append("pypi-pass does not require both jobs")
    if re.search(r"secrets\.|PYPI_TOKEN|password", text, re.I):
        problems.append("workflow references a secret or password")
    if "continue-on-error" in text:
        problems.append("a step or job may fail without failing the run")
    if any(re.match(r"^        if:", line) for line in (verify + "\n" + upload).splitlines()):
        problems.append("a verify or upload step is conditional")
    frozen = [s for s in checkouts if "path: frozen" in s]
    if len(frozen) != 1 or "          ref: refs/tags/v${{ inputs.version }}\n" not in frozen[0] + "\n" \
            or text.count("refs/tags/v${{ inputs.version }}") != 1:
        problems.append("the frozen checkout is not the version tag")
    perms = re.search(r"^    permissions:\n((?:      .*\n)+)", upload + "\n", re.M)
    if not perms or perms.group(1) != "      contents: read\n      id-token: write\n":
        problems.append("upload permissions are not exactly contents: read and id-token: write")
    return problems


def test_workflow_constraints():
    assert workflow_problems(WORKFLOW.read_text()) == []


def replace_once(old, new):
    def mutate(text):
        assert old in text, old
        return text.replace(old, new, 1)
    return mutate


@pytest.mark.parametrize("mutate", [
    replace_once(MAIN_GUARD, "    if: always()"),
    replace_once("      id-token: write", "      contents: read"),
    replace_once("    environment: ${{ inputs.target }}", ""),
    replace_once("--trusted-publishing always", "--trusted-publishing automatic"),
    replace_once("permissions:\n  contents: read\n", "permissions:\n  contents: read\n  id-token: write\n"),
    replace_once("frozen/tests/release/release_set.py", "default/tests/release/release_set.py"),
    lambda t: t + "\n# uses ${{ secrets.PYPI_TOKEN }}\n",
    replace_once("default/.github/ci/pypi_release.py guard ", "echo guard "),
    replace_once("pypi_release.py wait-visible ", "echo wait-visible "),
    replace_once(" --publish-url https://test.pypi.org/legacy/", ""),
    replace_once('--sums-sha256 "$SUMS_SHA256" > "$RUNNER_TEMP/upload-order.txt"',
                 '--sums-sha256 "$(sha256sum "$RUNNER_TEMP/release/SHA256SUMS" | cut -c1-64)" > "$RUNNER_TEMP/upload-order.txt"'),
    replace_once("bash .github/ci/install_uv.sh", ".github/ci/install_uv.sh"),
    replace_once("          persist-credentials: false\n", ""),
    replace_once("      attestations: read\n", ""),
    replace_once("path: ${{ runner.temp }}/release\n", "path: ${{ runner.temp }}/release/SHA256SUMS\n"),
    replace_once(' "$file" < /dev/null', ' "$file"'),
    replace_once('guard --repo "$GITHUB_REPOSITORY" --version "$VERSION"', 'guard --repo "$GITHUB_REPOSITORY" --version "${{ inputs.version }}"'),
    replace_once("--tag-dir frozen --dir", "--tag-dir default --dir"),
    replace_once('files --version "$VERSION" --target "$TARGET"', 'files --version "$VERSION"'),
    replace_once("    needs: [verify, upload]", "    needs: [verify]"),
    replace_once("    if: always()", "    if: success()"),
    replace_once("      - name: 上传守卫\n", "      - name: 上传守卫\n        continue-on-error: true\n"),
    replace_once("      - name: 索引上恰为这五个文件\n", "      - name: 索引上恰为这五个文件\n        if: false\n"),
    replace_once("ref: refs/tags/v${{ inputs.version }}", "ref: refs/heads/main"),
    replace_once("      id-token: write\n", "      id-token: write\n      attestations: write\n"),
], ids=["guard", "id-token", "environment", "automatic", "top-id-token", "default-release-set", "secret",
        "no-upload-guard", "no-wait-visible", "no-testpypi-endpoint", "own-digest", "install-uv-exec", "credentials",
        "no-attestations", "artifact-path", "stdin", "inputs-in-run", "guard-default-tree", "files-target",
        "summary-needs", "summary-if",
        "continue-on-error", "step-if", "frozen-ref", "extra-permission"])
def test_workflow_mutations_detected(mutate):
    text = WORKFLOW.read_text()
    mutated = mutate(text)
    assert mutated != text
    assert workflow_problems(mutated)
