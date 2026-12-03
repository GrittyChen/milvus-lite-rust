"""release job 工具的反证（0044 第 9 条）：发行说明的链接固定到冻结提交、目标与锚点不存在即拒绝；发布可以安全重跑：
没有 Release 时先核对 tag 再建草稿，草稿中相同的附件跳过、未传完的删除重传、不符即失败，已发布时只核对；发布后读回
已发布、不可变、latest 与预发布标记符合版本号，附件与正文与预期相同。"""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import urllib.parse

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / ".github" / "ci"))

import github_release as gr  # noqa: E402

REPO = "owner/repo"
ATTESTATION = f"https://github.com/{REPO}/attestations/75848149"


def git(root, *args):
    return subprocess.run(["git", "-C", str(root), "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
                          check=True, capture_output=True, text=True).stdout.strip()


def repository(tmp_path, notes, version="1.2.0"):
    root = tmp_path / "repo"
    (root / "docs" / "releases").mkdir(parents=True)
    (root / "docs" / "decisions").mkdir(parents=True)
    (root / "crates" / "grpc" / "proto").mkdir(parents=True)
    (root / "docs" / "decisions" / "0001-x.md").write_text("# 0001：标题\n\n## 决策\n\n## 不采用的方案\n\n```\n# 不是标题\n```\n")
    (root / "docs" / "compatibility.md").write_text("# 兼容性说明\n\n## 降级到旧版本\n\n## 降级到旧版本\n")
    (root / "crates" / "grpc" / "proto" / "README.md").write_text("proto\n")
    (root / "docs" / "releases" / f"{version}.md").write_text(notes)
    git(root, "init", "-q")
    git(root, "add", ".")
    git(root, "commit", "-q", "-m", "x")
    return root, git(root, "rev-parse", "HEAD")


GOOD_NOTES = ("# 1.2.0 发行说明\n\n见 [0001](../decisions/0001-x.md#决策)、[说明](../compatibility.md#降级到旧版本-1)、"
              "[proto](../../crates/grpc/proto/) 与 [外部](https://example.com/a)。\n")


def test_notes_pin_relative_links_to_the_commit(tmp_path):
    root, commit = repository(tmp_path, GOOD_NOTES)
    body = gr.notes(root, REPO, commit, "1.2.0")
    base = f"https://github.com/{REPO}/blob/{commit}"
    tree = f"https://github.com/{REPO}/tree/{commit}"
    assert body == (f"# 1.2.0 发行说明\n\n见 [0001]({base}/docs/decisions/0001-x.md#决策)、"
                    f"[说明]({base}/docs/compatibility.md#降级到旧版本-1)、[proto]({tree}/crates/grpc/proto) 与 "
                    "[外部](https://example.com/a)。\n")


@pytest.mark.parametrize("notes, message", [
    ("见 [x](../decisions/0002-y.md)。\n", "link target missing"),
    ("见 [x](../decisions/0001-x.md#不是标题)。\n", "anchor missing"),
    ("见 [x](../decisions/0001-x.md#采用的方案)。\n", "anchor missing"),
    ("见 [x](../compatibility.md#降级到旧版本-2)。\n", "anchor missing"),
    ("见 [x](../../crates/grpc/proto/#x)。\n", "anchor missing"),
    ("见 [x](#安装)。\n", "in-page anchor"),
    ("见 [x][ref]。\n\n[ref]: ../decisions/0001-x.md\n", "reference-style"),
    ("见 [x](../../../outside.md)。\n", "leaves the repository"),
    ("见 [x](<../decisions/0001-x.md>)。\n", "link target missing"),
    ("见 [x](../decisions/0001-x.md \"标题\")。\n", "unpinned link"),
])
def test_notes_reject_links_that_cannot_be_pinned(tmp_path, notes, message):
    root, commit = repository(tmp_path, notes)
    with pytest.raises(gr.ReleaseError, match=message):
        gr.notes(root, REPO, commit, "1.2.0")


def test_notes_must_exist_at_the_commit(tmp_path):
    root, commit = repository(tmp_path, GOOD_NOTES)
    with pytest.raises(gr.ReleaseError, match="release notes docs/releases/1.3.0.md are missing"):
        gr.notes(root, REPO, commit, "1.3.0")


def test_notes_cli(tmp_path, capsys):
    root, commit = repository(tmp_path, GOOD_NOTES)
    assert gr.main(["notes", "--repo", REPO, "--version", "1.2.0", "--commit", commit, "--repo-dir", str(root)]) == 0
    assert gr.main(["notes", "--repo", REPO, "--version", "1.3.0", "--commit", commit, "--repo-dir", str(root)]) == 1
    assert gr.main(["notes", "--repo", REPO, "--version", "1.2.0", "--commit", "HEAD", "--repo-dir", str(root)]) == 1
    assert "missing" in capsys.readouterr().err


# ---- 发布 ----

def release_files(tmp_path, version, commit, mode="release"):
    directory = tmp_path / "release"
    directory.mkdir()
    for name in gr.c.formal_names(version):
        (directory / name).write_bytes(name.encode())
    candidate = f"candidate-{version}-100-2.json"
    (directory / candidate).write_text(json.dumps({"mode": mode, "version": version, "commit": commit,
                                                  "run": {"id": 100, "attempt": 2}}))
    (directory / "SHA256SUMS").write_text("sums\n")
    return directory


def digest(data):
    return hashlib.sha256(data).hexdigest()


class FakeApi(gr.Api):
    """内存中的 GitHub：草稿只在列表中可见，发布后才能按 tag 读取；发布即不可变。"""

    def __init__(self, version, commit, releases=(), latest="v1.0.1"):
        super().__init__(REPO, "token")
        self.version, self.tag_sha, self.latest = version, commit, latest
        self.releases_data = [dict(r) for r in releases]
        self.calls, self.next_id = [], 1000

    def asset(self, name, data, state="uploaded"):
        self.next_id += 1
        return {"id": self.next_id, "name": name, "state": state, "size": len(data), "digest": f"sha256:{digest(data)}",
                "browser_download_url": f"https://github.com/{REPO}/releases/download/v{self.version}/{name}"}

    def find(self, release_id):
        return next(r for r in self.releases_data if r["id"] == release_id)

    def call(self, method, url, data=None, content_type="application/json"):
        api = f"https://api.github.com/repos/{REPO}/"
        uploads = f"https://uploads.github.com/repos/{REPO}/releases/"
        path = url[len(api):] if url.startswith(api) else url
        self.calls.append((method, path))
        if method == "GET" and path.startswith("releases?per_page=100&page="):
            return [] if not path.endswith("=1") else [dict(r) for r in self.releases_data]
        if method == "GET" and path.startswith("git/ref/tags/"):
            return {"object": {"type": "commit", "sha": self.tag_sha}}
        if method == "POST" and path == "releases":
            release = {"id": 7, "assets": [], "immutable": False, **data}
            self.releases_data.append(release)
            return dict(release)
        if method == "PATCH" and path.startswith("releases/"):
            release = self.find(int(path.split("/")[1]))
            assert release["draft"], "a published release must not be edited"
            # 实测：草稿的 PATCH 不带 tag_name 会变成 untagged-…。
            release.update({k: v for k, v in data.items() if k != "make_latest"})
            release.setdefault("tag_name", "")
            if "tag_name" not in data:
                release["tag_name"] = "untagged-0"
            if data.get("draft") is False:
                release["immutable"] = True
                if data["make_latest"] == "true":
                    self.latest = release["tag_name"]
            return dict(release)
        if method == "DELETE" and path.startswith("releases/assets/"):
            asset_id = int(path.split("/")[2])
            for release in self.releases_data:
                release["assets"] = [a for a in release["assets"] if a["id"] != asset_id]
            return None
        if method == "POST" and path.startswith(uploads):
            release_id = int(path[len(uploads):].split("/")[0])
            name = urllib.parse.parse_qs(urllib.parse.urlsplit(path).query)["name"][0]
            assert content_type == "application/octet-stream"
            self.find(release_id)["assets"].append(self.asset(name, data))
            return None
        if method == "GET" and path.startswith("releases/tags/"):
            found = [r for r in self.releases_data if r["tag_name"] == path.split("/")[-1] and not r["draft"]]
            if not found:
                raise gr.ReleaseError(f"GET {url} returned HTTP 404")
            return dict(found[0])
        if method == "GET" and path == "releases/latest":
            return {"tag_name": self.latest}
        if method == "GET" and path.startswith("releases/"):
            return dict(self.find(int(path.split("/")[1])))
        raise AssertionError((method, path))

    def mutations(self):
        return [(m, p) for m, p in self.calls if m != "GET"]


COMMIT = "c" * 40
BODY = "正文\n"


def published_assets(api, directory):
    return [api.asset(p.name, p.read_bytes()) for p in sorted(directory.iterdir())]


@pytest.mark.parametrize("version, latest_flag", [("1.2.0", "true"), ("1.2.0rc1", "false"), ("0.0.2rc1", "false")])
def test_publish_from_scratch(tmp_path, version, latest_flag):
    directory = release_files(tmp_path, version, COMMIT)
    api = FakeApi(version, COMMIT)
    gr.publish(api, version, COMMIT, directory, BODY, log=lambda _: None)
    release = api.releases_data[0]
    assert release["tag_name"] == f"v{version}" and release["name"] == f"milvus-lite-rust {version}"
    assert release["prerelease"] is (latest_flag == "false") and release["draft"] is False and release["body"] == BODY
    uploads = [p for m, p in api.mutations() if p.startswith("https://uploads.")]
    names = [urllib.parse.parse_qs(urllib.parse.urlsplit(p).query)["name"][0] for p in uploads]
    assert names == gr.upload_order({p.name: "" for p in directory.iterdir()})
    assert names[-2].startswith("candidate-") and names[-1] == "SHA256SUMS" and names[-3].endswith(".tar.gz")
    # 先核对 tag 再建草稿；发布请求带 make_latest，正式版为 true，预发布为 false。
    assert api.calls.index(("GET", f"git/ref/tags/v{version}")) < api.calls.index(("POST", "releases"))
    assert api.latest == (f"v{version}" if latest_flag == "true" else "v1.0.1")


def test_publish_resumes_a_partial_draft(tmp_path):
    directory = release_files(tmp_path, "1.2.0", COMMIT)
    api = FakeApi("1.2.0", COMMIT)
    names = sorted(p.name for p in directory.iterdir())
    assets = [api.asset(names[0], (directory / names[0]).read_bytes()),
              api.asset(names[1], (directory / names[1]).read_bytes()),
              api.asset(names[2], b"partial", state="starter")]
    api.releases_data = [{"id": 7, "tag_name": "v1.2.0", "draft": True, "prerelease": False, "immutable": False,
                          "body": "旧", "assets": assets}]
    gr.publish(api, "1.2.0", COMMIT, directory, BODY, log=lambda _: None)
    assert ("POST", "releases") not in api.calls
    assert ("DELETE", f"releases/assets/{assets[2]['id']}") in api.calls
    uploaded = [urllib.parse.parse_qs(urllib.parse.urlsplit(p).query)["name"][0]
                for m, p in api.mutations() if p.startswith("https://uploads.")]
    assert sorted(uploaded) == sorted(names[2:])
    assert api.releases_data[0]["body"] == BODY and api.releases_data[0]["draft"] is False


def test_publish_on_an_already_published_release_only_checks(tmp_path):
    directory = release_files(tmp_path, "1.2.0", COMMIT)
    api = FakeApi("1.2.0", COMMIT, latest="v1.2.0")
    api.releases_data = [{"id": 7, "tag_name": "v1.2.0", "draft": False, "prerelease": False, "immutable": True,
                          "body": BODY, "assets": published_assets(api, directory)}]
    gr.publish(api, "1.2.0", COMMIT, directory, BODY, log=lambda _: None)
    assert api.mutations() == []


@pytest.mark.parametrize("change, message", [
    (lambda r: r.update(body="其他"), "published body differs"),
    (lambda r: r.update(immutable=False), "not immutable"),
    (lambda r: r["assets"][0].update(digest="sha256:" + "0" * 64), "published assets differ"),
    (lambda r: r["assets"].pop(), "published assets differ"),
], ids=["body", "mutable", "digest", "missing"])
def test_publish_rejects_a_published_release_that_differs(tmp_path, change, message):
    directory = release_files(tmp_path, "1.2.0", COMMIT)
    api = FakeApi("1.2.0", COMMIT, latest="v1.2.0")
    release = {"id": 7, "tag_name": "v1.2.0", "draft": False, "prerelease": False, "immutable": True, "body": BODY,
               "assets": published_assets(api, directory)}
    change(release)
    api.releases_data = [release]
    with pytest.raises((gr.ReleaseError, gr.public_release.PublicCheckError), match=message):
        gr.publish(api, "1.2.0", COMMIT, directory, BODY, log=lambda _: None)
    assert api.mutations() == []


@pytest.mark.parametrize("version, latest, message", [
    ("1.2.0", "v1.0.1", "latest release is v1.0.1"),
    ("1.2.0rc1", "v1.2.0rc1", "marked latest"),
])
def test_readback_checks_latest(tmp_path, version, latest, message):
    directory = release_files(tmp_path, version, COMMIT)
    api = FakeApi(version, COMMIT, latest=latest)
    api.releases_data = [{"id": 7, "tag_name": f"v{version}", "draft": False, "prerelease": version != "1.2.0",
                          "immutable": True, "body": BODY, "assets": published_assets(api, directory)}]
    with pytest.raises(gr.ReleaseError, match=message):
        gr.publish(api, version, COMMIT, directory, BODY, log=lambda _: None)


@pytest.mark.parametrize("assets, message", [
    (lambda api, d: [api.asset("other.whl", b"x")], "unexpected asset"),
    (lambda api, d: [api.asset(sorted(p.name for p in d.iterdir())[0], b"other bytes")], "has digest"),
    (lambda api, d: [api.asset("SHA256SUMS", b"sums\n"), api.asset("SHA256SUMS", b"sums\n")], "twice"),
], ids=["foreign", "different", "duplicate"])
def test_publish_rejects_a_draft_that_differs(tmp_path, assets, message):
    directory = release_files(tmp_path, "1.2.0", COMMIT)
    api = FakeApi("1.2.0", COMMIT)
    api.releases_data = [{"id": 7, "tag_name": "v1.2.0", "draft": True, "prerelease": False, "immutable": False,
                          "body": "", "assets": assets(api, directory)}]
    with pytest.raises(gr.ReleaseError, match=message):
        gr.publish(api, "1.2.0", COMMIT, directory, BODY, log=lambda _: None)
    assert not any(p.startswith("https://uploads.") or (m == "PATCH" and "draft" in p) for m, p in api.mutations())


def test_publish_requires_the_tag_to_point_to_the_commit(tmp_path):
    directory = release_files(tmp_path, "1.2.0", COMMIT)
    api = FakeApi("1.2.0", "d" * 40)
    with pytest.raises(gr.ReleaseError, match="does not point to"):
        gr.publish(api, "1.2.0", COMMIT, directory, BODY, log=lambda _: None)
    assert api.mutations() == []


def test_publish_rechecks_the_tag_before_publishing_a_draft(tmp_path):
    directory = release_files(tmp_path, "1.2.0", COMMIT)
    api = FakeApi("1.2.0", "d" * 40)
    api.releases_data = [{"id": 7, "tag_name": "v1.2.0", "draft": True, "prerelease": False, "immutable": False,
                          "body": "", "assets": []}]
    with pytest.raises(gr.ReleaseError, match="does not point to"):
        gr.publish(api, "1.2.0", COMMIT, directory, BODY, log=lambda _: None)
    assert api.releases_data[0]["draft"] is True


def test_publish_rejects_two_releases_for_the_tag(tmp_path):
    directory = release_files(tmp_path, "1.2.0", COMMIT)
    api = FakeApi("1.2.0", COMMIT)
    api.releases_data = [{"id": i, "tag_name": "v1.2.0", "draft": True, "assets": []} for i in (7, 8)]
    with pytest.raises(gr.ReleaseError, match="2 releases use v1.2.0"):
        gr.publish(api, "1.2.0", COMMIT, directory, BODY, log=lambda _: None)


@pytest.mark.parametrize("change, message", [
    (lambda d: (d / "extra.whl").write_bytes(b""), "attachment set differs"),
    (lambda d: (d / "SHA256SUMS").unlink(), "attachment set differs"),
    (lambda d: next(d.glob("candidate-*")).write_text(json.dumps({"mode": "dry-run", "version": "1.2.0"})), "not this release"),
], ids=["extra", "missing", "dry-run"])
def test_local_files_are_exactly_the_release(tmp_path, change, message):
    directory = release_files(tmp_path, "1.2.0", COMMIT)
    change(directory)
    with pytest.raises(gr.ReleaseError, match=message):
        gr.local_files(directory, "1.2.0")


def test_release_body_appends_the_evidence(tmp_path):
    root, commit = repository(tmp_path, GOOD_NOTES)
    directory = release_files(tmp_path, "1.2.0", commit)
    digests, data = gr.local_files(directory, "1.2.0")
    body = gr.release_body(root, REPO, "1.2.0", data, digests, ATTESTATION)
    notes, appendix = body.split("\n## 发行证据与附件\n")
    assert notes == gr.notes(root, REPO, commit, "1.2.0")
    assert f"[100 / attempt 2](https://github.com/{REPO}/actions/runs/100/attempts/2)" in appendix
    assert f"[证明]({ATTESTATION})" in appendix and "--source-ref refs/tags/v1.2.0" in appendix
    rows = [line for line in appendix.splitlines() if line.startswith("| `")]
    assert [row.split("`")[1] for row in rows] == gr.upload_order(digests)
    assert all(row.split("`")[3] == digests[row.split("`")[1]] for row in rows)


@pytest.mark.parametrize("url", ["", "https://github.com/other/repo/attestations/1",
                                 f"https://github.com/{REPO}/attestations/1/x", f"https://github.com/{REPO}/attestations/"])
def test_release_body_requires_this_repositorys_attestation(tmp_path, url):
    root, commit = repository(tmp_path, GOOD_NOTES)
    directory = release_files(tmp_path, "1.2.0", commit)
    digests, data = gr.local_files(directory, "1.2.0")
    with pytest.raises(gr.ReleaseError, match="bad attestation url"):
        gr.release_body(root, REPO, "1.2.0", data, digests, url)


def test_publish_cli_requires_a_token(tmp_path, monkeypatch, capsys):
    monkeypatch.delenv("GH_TOKEN", raising=False)
    directory = release_files(tmp_path, "1.2.0", COMMIT)
    assert gr.main(["publish", "--repo", REPO, "--version", "1.2.0", "--dir", str(directory),
                    "--attestation-url", ATTESTATION]) == 1
    assert "GH_TOKEN" in capsys.readouterr().err
