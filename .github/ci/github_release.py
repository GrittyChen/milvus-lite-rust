"""发行工作流 release job 的工具（0044 第 9 条）：生成 Release 正文，建草稿、上传七个附件、核对摘要、发布并读回。

- notes：冻结提交中的发行说明 docs/releases/<版本>.md，相对链接固定到冻结提交，目标文件与锚点须在该提交中存在。
  前置检查执行它：签发之后正文生成失败，只能换版本重来，因此在签发之前确认。
- publish：可以安全重跑，先读取已有状态再动作。没有 Release 时，核对 tag 指向冻结提交后建草稿。已有草稿时，与预期
  相同的附件跳过，未传完的删除后重传，名字或摘要不符即失败。已发布时只核对，不再修改。发布后读回：已发布、不可变，
  预发布标记与 latest 符合版本号，附件与正文都与预期相同。

附件集合与来源证明由 release_set.py 在本步之前核对，本工具只按文件摘要比较。
"""

import argparse
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import unicodedata
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests" / "release"))

import candidate as c  # noqa: E402

sys.path.insert(0, str(Path(__file__).resolve().parent))

import public_release  # noqa: E402

API = "https://api.github.com"
UPLOADS = "https://uploads.github.com"
USER_AGENT = "milvus-lite-rust-release"
FINAL = re.compile(r"\d+\.\d+\.\d+")


class ReleaseError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise ReleaseError(message)


class Api:
    """GitHub REST 的最小封装。失败不重试：release job 可以只重跑失败的 job，重跑时从已有状态接续。"""

    def __init__(self, repo, token, urlopen=urllib.request.urlopen):
        self.repo, self.token, self.urlopen = repo, token, urlopen

    def call(self, method, url, data=None, content_type="application/json"):
        headers = {"Accept": "application/vnd.github+json", "Authorization": f"Bearer {self.token}",
                   "X-GitHub-Api-Version": "2022-11-28", "User-Agent": USER_AGENT}
        if data is not None:
            headers["Content-Type"] = content_type
            if content_type == "application/json":
                data = json.dumps(data).encode()
        request = urllib.request.Request(url, data=data, method=method, headers=headers)
        try:
            with self.urlopen(request, timeout=300) as response:
                body = response.read()
        except urllib.error.HTTPError as error:
            raise ReleaseError(f"{method} {url} returned HTTP {error.code}") from error
        return json.loads(body) if body else None

    def repo_url(self, path):
        return f"{API}/repos/{self.repo}/{path}"

    def get(self, path):
        return self.call("GET", self.repo_url(path))

    def releases(self):
        """全部 Release，含草稿（有写权限的 token 才看得到草稿）。"""
        found, page = [], 1
        while True:
            batch = self.get(f"releases?per_page=100&page={page}")
            require(isinstance(batch, list), "release list is not a list")
            found += batch
            if len(batch) < 100:
                return found
            page += 1

    def tag_commit(self, tag):
        """tag 最终指向的提交；附注 tag 逐层解引用。"""
        obj = self.get(f"git/ref/tags/{tag}")["object"]
        for _ in range(5):
            if obj["type"] == "commit":
                return obj["sha"]
            require(obj["type"] == "tag", f"tag {tag} points to a {obj['type']}")
            obj = self.get(f"git/tags/{obj['sha']}")["object"]
        raise ReleaseError(f"tag {tag} is nested too deeply")


def git_show(repo_dir, commit, path):
    result = subprocess.run(["git", "-C", str(repo_dir), "show", f"{commit}:{path}"], capture_output=True)
    if result.returncode != 0:
        return None
    return result.stdout.decode()


def slugs(markdown):
    """GitHub 为标题生成的锚点：小写，只保留字母、数字、连字符、下划线与空格，空格换成连字符，重复的加序号。"""
    found, seen = set(), {}
    markdown = re.sub(r"^(```|~~~).*?^\1[^\n]*$", "", markdown, flags=re.M | re.S)
    for heading in re.findall(r"^#{1,6} (.+?)\s*$", markdown, re.M):
        slug = "".join(ch for ch in heading.strip().lower() if ch in "-_ " or unicodedata.category(ch)[0] in "LN")
        slug = slug.replace(" ", "-")
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        found.add(slug if count == 0 else f"{slug}-{count}")
    return found


def notes(repo_dir, repo, commit, version):
    """发行说明的相对链接固定到冻结提交。目标文件与锚点不存在、页内锚点与引用式链接都拒绝；去掉固定后须与原文相同。"""
    path = f"docs/releases/{version}.md"
    text = git_show(repo_dir, commit, path)
    require(text is not None, f"release notes {path} are missing at {commit}")
    base = f"https://github.com/{repo}"
    pinned = []

    def pin(match):
        label, target = match.group(1), match.group(2)
        require(not target.startswith("#"), f"in-page anchor in release notes: {target}")
        if re.match(r"[a-z]+:", target):
            return match.group(0)
        file, _, fragment = target.partition("#")
        full = str(PurePosixPath(os.path.normpath(str(PurePosixPath(path).parent / file))))
        require(not full.startswith(".."), f"link leaves the repository: {target}")
        # 文件用 blob、目录用 tree：git show 对目录也成功（输出条目列表），须先按对象类型区分。
        kind = subprocess.run(["git", "-C", str(repo_dir), "cat-file", "-t", f"{commit}:{full}"], capture_output=True, text=True)
        kind = kind.stdout.strip() if kind.returncode == 0 else None
        require(kind in ("blob", "tree"), f"link target missing at {commit}: {target}")
        content = git_show(repo_dir, commit, full) if kind == "blob" else None
        if fragment:
            require(full.endswith(".md") and content is not None and fragment in slugs(content),
                    f"anchor missing at {commit}: {target}")
        url = f"{base}/{kind}/{commit}/{full}" + (f"#{fragment}" if fragment else "")
        pinned.append((target, url))
        return f"[{label}]({url})"

    body = re.sub(r"\[([^\]]*)\]\(([^)\s]+)\)", pin, text)
    for match in re.finditer(r"\]\(([^)]*)\)", body):
        require(re.match(r"[a-z]+:", match.group(1)), f"unpinned link left: {match.group(0)}")
    require(not re.search(r"^\s*\[[^\]]+\]:\s", body, re.M) and not re.search(r"\]\[[^\]]*\]", body),
            "reference-style links in release notes")
    back = body
    for target, url in pinned:
        back = back.replace(f"({url})", f"({target})", 1)
    require(back == text, "release notes differ after removing the pinned links")
    return body


def upload_order(names):
    wheels = sorted(n for n in names if n.endswith(".whl"))
    sdists = sorted(n for n in names if n.endswith(".tar.gz"))
    return wheels + sdists + sorted(n for n in names if n.startswith("candidate-")) + ["SHA256SUMS"]


def local_files(directory, version):
    """目录中的七个附件及其摘要；候选结果须为正式运行、本版本。"""
    directory = Path(directory)
    names = sorted(p.name for p in directory.iterdir())
    candidates = [n for n in names if re.fullmatch(rf"candidate-{re.escape(version)}-\d+-\d+\.json", n)]
    require(len(candidates) == 1, f"expected one candidate result, found {candidates}")
    expected = sorted(c.formal_names(version) + candidates + ["SHA256SUMS"])
    require(names == expected, f"attachment set differs: {names}")
    data = json.loads((directory / candidates[0]).read_text())
    require(data.get("mode") == "release" and data.get("version") == version, "candidate result is not this release")
    return {name: c.sha256_file(directory / name) for name in names}, data


def appendix(repo, version, data, digests, attestation_url):
    base = f"https://github.com/{repo}"
    run, commit = data["run"], data["commit"]
    name = next(n for n in digests if n.startswith("candidate-"))
    rows = [f"| `{n}` | `{digests[n]}` |" for n in upload_order(digests)]
    return "\n".join([
        "",
        "## 发行证据与附件",
        "",
        f"- 冻结提交：[`{commit}`]({base}/commit/{commit})；tag `v{version}`。",
        f"- 正式运行：[{run['id']} / attempt {run['attempt']}]({base}/actions/runs/{run['id']}/attempts/{run['attempt']})；"
        f"候选结果 `{name}`。",
        f"- 构建来源证明：七个附件由该运行在一次签发中取得（[证明]({attestation_url})），可在下载目录核对："
        f"`gh attestation verify <文件> --repo {repo} --signer-workflow {repo}/{c.RELEASE_WORKFLOW} "
        f"--source-ref refs/tags/v{version}`。",
        "",
        "| 附件 | SHA256 |",
        "| --- | --- |",
        *rows,
    ]) + "\n"


def release_body(repo_dir, repo, version, data, digests, attestation_url):
    require(re.fullmatch(rf"https://github\.com/{re.escape(repo)}/attestations/\d+", attestation_url or ""),
            f"bad attestation url {attestation_url!r}")
    return notes(repo_dir, repo, data["commit"], version).rstrip("\n") + "\n" + appendix(repo, version, data, digests,
                                                                                          attestation_url)


def check_assets(release, digests, allow_partial):
    """返回已上传且相同的附件名与需要删除的未传完附件；名字不在预期内或摘要不同即失败。"""
    done, stale = set(), []
    for asset in release.get("assets", []):
        name = asset.get("name")
        require(name in digests, f"release has an unexpected asset {name!r}")
        require(name not in done, f"release has {name} twice")
        if asset.get("state") != "uploaded":
            require(allow_partial, f"asset {name} is {asset.get('state')!r}")
            stale.append(asset)
            continue
        require(asset.get("digest") == f"sha256:{digests[name]}", f"asset {name} has digest {asset.get('digest')}, "
                                                                  f"expected sha256:{digests[name]}")
        done.add(name)
    return done, stale


def publish(api, version, commit, directory, body, log=print):
    digests, _ = local_files(directory, version)
    tag = f"v{version}"
    prerelease = FINAL.fullmatch(version) is None
    found = [r for r in api.releases() if r.get("tag_name") == tag]
    require(len(found) <= 1, f"{len(found)} releases use {tag}")
    release = found[0] if found else None
    if release is None:
        require(api.tag_commit(tag) == commit, f"tag {tag} does not point to {commit}")
        release = api.call("POST", api.repo_url("releases"), {"tag_name": tag, "name": f"milvus-lite-rust {version}",
                                                             "body": body, "draft": True, "prerelease": prerelease})
        log(f"created draft {release['id']}")
    if release.get("draft"):
        # 草稿的 PATCH 不带 tag_name 时，GitHub 可能把它改成 untagged-…（实测：tag 尚不存在的草稿），因此每次都带上。
        release = api.call("PATCH", api.repo_url(f"releases/{release['id']}"),
                           {"tag_name": tag, "name": f"milvus-lite-rust {version}", "body": body, "prerelease": prerelease})
        require(release.get("tag_name") == tag, f"draft {release['id']} lost its tag: {release.get('tag_name')!r}")
        done, stale = check_assets(release, digests, allow_partial=True)
        for asset in stale:
            api.call("DELETE", api.repo_url(f"releases/assets/{asset['id']}"))
            log(f"deleted incomplete asset {asset['name']}")
        for name in upload_order(digests):
            if name in done:
                log(f"already uploaded {name}")
                continue
            query = urllib.parse.urlencode({"name": name})
            api.call("POST", f"{UPLOADS}/repos/{api.repo}/releases/{release['id']}/assets?{query}",
                     (Path(directory) / name).read_bytes(), "application/octet-stream")
            log(f"uploaded {name}")
        release = api.get(f"releases/{release['id']}")
        done, _ = check_assets(release, digests, allow_partial=False)
        require(done == set(digests), f"draft lacks {sorted(set(digests) - done)}")
        # 发布会在 tag 不存在时按 target_commitish 新建 tag，因此发布前再核对一次。
        require(api.tag_commit(tag) == commit, f"tag {tag} does not point to {commit}")
        api.call("PATCH", api.repo_url(f"releases/{release['id']}"),
                 {"tag_name": tag, "draft": False, "make_latest": "false" if prerelease else "true"})
        log(f"published {tag}")
    else:
        log(f"{tag} is already published")
    readback(api, version, digests, body)


def readback(api, version, digests, body):
    tag = f"v{version}"
    data = api.get(f"releases/tags/{tag}")
    assets = public_release.check_release(data, api.repo, version)
    require({a["name"]: a["sha256"] for a in assets} == digests, "published assets differ from the attested files")
    require(data.get("body") == body, "published body differs from the expected body")
    latest = api.get("releases/latest").get("tag_name")
    if FINAL.fullmatch(version):
        require(latest == tag, f"latest release is {latest}, not {tag}")
    else:
        require(latest != tag, f"prerelease {tag} is marked latest")
    print(f"{tag} is published, immutable and holds the {len(digests)} attested files")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("notes")
    p.add_argument("--repo", required=True)
    p.add_argument("--version", required=True)
    p.add_argument("--commit", required=True)
    p.add_argument("--repo-dir", type=Path, default=Path("."))
    p = sub.add_parser("publish")
    p.add_argument("--repo", required=True)
    p.add_argument("--version", required=True)
    p.add_argument("--dir", type=Path, required=True)
    p.add_argument("--attestation-url", required=True)
    p.add_argument("--repo-dir", type=Path, default=Path("."))
    args = parser.parse_args(argv)
    try:
        require(c.VERSION.fullmatch(args.version), f"bad version {args.version!r}")
        if args.command == "notes":
            require(c.HEX40.fullmatch(args.commit), f"bad commit {args.commit!r}")
            body = notes(args.repo_dir, args.repo, args.commit, args.version)
            print(f"release notes for {args.version} pinned to {args.commit}: {len(body)} characters")
        else:
            token = os.environ.get("GH_TOKEN")
            require(token, "GH_TOKEN is required")
            digests, data = local_files(args.dir, args.version)
            body = release_body(args.repo_dir, args.repo, args.version, data, digests, args.attestation_url)
            publish(Api(args.repo, token), args.version, data["commit"], args.dir, body)
    except (ReleaseError, c.CandidateError, public_release.PublicCheckError, OSError, KeyError, ValueError) as error:
        print(f"release {args.command} failed: {error!r}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
