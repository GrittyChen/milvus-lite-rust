"""PyPI / TestPyPI 上传与上传后可见性核对的工具（0042，0044 第 9 条）。

发行工作流的 pypi job 与恢复入口 pypi-publish.yml 共用 guard；发行集合与来源证明由 release_set.py 在上传之前核对，
Release 的读取、匿名下载与 tag 提交的判据取自 public_release.py，本工具不重复实现。分工如下：
- guard：上传前的守卫：Release 已发布且不可变、tag 指向候选结果的冻结提交、待传文件与 Release 附件逐字节相同；
  目标为 pypi 时拒绝流程测试版本并要求冻结 tag 已纳入 PyPI；目标索引上的现有文件都属于本组且同名同哈希，
  只列出缺少的文件，wheel 在前、sdist 最后；
- files：恢复入口的上传 job 中按 verify job 输出的摘要核对 SHA256SUMS 与五个文件，按同样的顺序列出；
- wait-visible：上传后在固定上限内等待目标索引恰好列出这五个文件，哈希与 SHA256SUMS 一致。
"""

import argparse
import gzip
import json
import os
from pathlib import Path
import sys
import time
import urllib.error
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests" / "release"))

import candidate as c  # noqa: E402

sys.path.insert(0, str(Path(__file__).resolve().parent))

import public_release  # noqa: E402

PACKAGE = "milvus-lite-rust"
USER_AGENT = "milvus-lite-rust-pypi-publish"
INDEXES = {
    "pypi": {"json": "https://pypi.org/pypi", "simple": "https://pypi.org/simple", "files": "https://files.pythonhosted.org/"},
    "testpypi": {"json": "https://test.pypi.org/pypi", "simple": "https://test.pypi.org/simple",
                 "files": "https://test-files.pythonhosted.org/"},
}
# 0.0.* 是发行流程的测试版本：只能上传 TestPyPI（0044「迁移」第 4 阶段）。
FLOW_TEST_PREFIX = "0.0."
# pip 读取 simple 索引时的请求头。索引按 Accept 与 Accept-Encoding 分别缓存，用别的值查到的不是 pip 看到的那一份。
SIMPLE_HEADERS = {
    "Accept": "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html; q=0.1, text/html; q=0.01",
    "Accept-Encoding": "gzip, deflate",
    "User-Agent": USER_AGENT,
}


class PublishError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise PublishError(message)


def check_version(version, target):
    require(isinstance(version, str) and c.VERSION.fullmatch(version), f"bad version {version!r}")
    require(target in INDEXES, f"unknown target {target!r}")
    require(target != "pypi" or not version.startswith(FLOW_TEST_PREFIX), f"{version} is a release-flow test version")


def read_sums(path, expected_sha256=None):
    if expected_sha256 is not None:
        require(c.sha256_file(path) == expected_sha256, "verified SHA256SUMS changed between jobs")
    sums = c.parse_sums(Path(path).read_text())
    return sums


def formal_sums(sums, version):
    names = c.formal_names(version)
    missing = [name for name in names if name not in sums]
    require(not missing, f"SHA256SUMS lacks {missing}")
    return {name: sums[name] for name in names}


def index_files(target, version, urlopen=urllib.request.urlopen):
    """返回 {文件名: sha256}；版本或项目不存在（HTTP 404）时为空。其余 HTTP 错误原样失败。"""
    url = f"{INDEXES[target]['json']}/{PACKAGE}/{version}/json"
    request = urllib.request.Request(url, headers={"Accept": "application/json", "User-Agent": USER_AGENT})
    try:
        with urlopen(request, timeout=60) as response:
            data = json.loads(response.read())
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return {}
        raise PublishError(f"GET {url} returned HTTP {error.code}") from error
    except json.JSONDecodeError as error:
        raise PublishError(f"GET {url} returned invalid JSON: {error}") from error
    files = {}
    for item in data.get("urls", []):
        name = item.get("filename")
        digest = item.get("digests", {}).get("sha256")
        require(isinstance(name, str) and isinstance(digest, str) and c.HEX64.fullmatch(digest),
                f"index lists a malformed file {item!r}")
        require(name not in files, f"index lists {name} twice")
        address = item.get("url")
        require(isinstance(address, str) and address.startswith(INDEXES[target]["files"])
                and address.endswith("/" + name), f"index serves {name} from {address!r}")
        files[name] = digest
    return files


def check_existing(existing, expected):
    """索引上的文件必须全部属于本组且同名同哈希；返回尚未上传的文件名。"""
    foreign = sorted(set(existing) - set(expected))
    require(not foreign, f"index already has files outside this release: {foreign}")
    for name, digest in existing.items():
        require(digest == expected[name], f"index has {name} with sha256 {digest}, release has {expected[name]}")
    return [name for name in expected if name not in existing]


def upload_order(names):
    # wheel 在前、sdist 最后：中途失败时不会出现只有 sdist 的状态，让缺 wheel 的平台落到本机构建。
    return sorted(n for n in names if n.endswith(".whl")) + sorted(n for n in names if not n.endswith(".whl"))


def guard(args, token, urlopen=urllib.request.urlopen):
    """返回按上传顺序排列的待传文件路径。args.dir 是匿名下载的 Release 附件。"""
    directory = Path(args.dir)
    release = public_release.api_get(f"repos/{args.repo}/releases/tags/v{args.version}", token, urlopen)
    assets = {a["name"]: a["sha256"] for a in public_release.check_release(release, args.repo, args.version)}
    for name in ["SHA256SUMS", *c.formal_names(args.version)]:
        require(name in assets and c.sha256_file(directory / name) == assets[name], f"{name} differs from the Release asset")
    expected = formal_sums(read_sums(directory / "SHA256SUMS"), args.version)
    for name, digest in expected.items():
        require(c.sha256_file(directory / name) == digest, f"{name} differs from SHA256SUMS")
    public_release.tag_commit(directory, args.tag_dir, args.version)
    if args.target == "pypi":
        public_release.pypi_install_command(args.tag_dir, args.version)
    pending = check_existing(index_files(args.target, args.version, urlopen), expected)
    print(f"{args.target}: {len(expected) - len(pending)} of {len(expected)} files already uploaded; pending {pending}")
    return [directory / name for name in upload_order(pending)]


def files(args):
    expected = formal_sums(read_sums(args.sums, args.sums_sha256), args.version)
    for name, digest in expected.items():
        require(c.sha256_file(Path(args.dir) / name) == digest, f"{name} differs from the verified SHA256SUMS")
    for name in upload_order(expected):
        print(Path(args.dir) / name)


def simple_missing(target, expected, urlopen=urllib.request.urlopen):
    """pip 所读的 simple 索引中还没有的文件；已列出的文件哈希必须相同。"""
    url = f"{INDEXES[target]['simple']}/{PACKAGE}/"
    try:
        with urlopen(urllib.request.Request(url, headers=SIMPLE_HEADERS), timeout=60) as response:
            body = response.read()
            if response.headers.get("Content-Encoding") == "gzip":
                body = gzip.decompress(body)
        listed = {item["filename"]: item["hashes"].get("sha256") for item in json.loads(body)["files"]}
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return sorted(expected)
        raise PublishError(f"GET {url} returned HTTP {error.code}") from error
    except (ValueError, KeyError, TypeError, AttributeError) as error:
        raise PublishError(f"GET {url} returned a malformed index: {error!r}") from error
    for name in expected.keys() & listed.keys():
        require(listed[name] == expected[name],
                f"simple index has {name} with sha256 {listed[name]}, release has {expected[name]}")
    return sorted(expected.keys() - listed.keys())


def wait_visible(args, urlopen=urllib.request.urlopen, clock=time.monotonic, sleep=time.sleep):
    """固定上限内等待索引恰好列出这五个文件（0042 决策 5）：这是等待可见，不是重试判定。
    JSON API 与 pip 所读的 simple 索引各自缓存，前者可见时后者仍可能是旧的，两者都列出才算可见。

    索引上出现本组以外的文件或哈希不同，立即失败，不再等待；只有“还没看到”与连接失败会继续等待。"""
    expected = formal_sums(read_sums(args.sums, args.sums_sha256), args.version)
    deadline = clock() + args.timeout
    while True:
        try:
            pending = check_existing(index_files(args.target, args.version, urlopen), expected)
            reason = f"not yet listed: {pending}"
            if pending == []:
                pending = simple_missing(args.target, expected, urlopen)
                reason = f"simple index does not list yet: {pending}"
        except OSError as error:
            # 连接失败、读取响应体时超时或被重置（URLError、TimeoutError、ConnectionError 都是 OSError）；
            # 非 404 的 HTTP 错误已在 index_files 中转成 PublishError，不在这里继续等。
            pending, reason = None, f"connection failed: {error}"
        if pending == []:
            print(f"{args.target} lists exactly the {len(expected)} release files with matching sha256")
            return
        require(clock() + args.interval <= deadline, f"{args.target} after {args.timeout} s: {reason}")
        print(f"waiting for {args.target}: {reason}", flush=True)
        sleep(args.interval)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("guard")
    p.add_argument("--repo", required=True)
    p.add_argument("--version", required=True)
    p.add_argument("--target", required=True)
    p.add_argument("--tag-dir", type=Path, required=True)
    p.add_argument("--dir", type=Path, required=True)
    p.add_argument("--out", type=Path, help="write the pending files in upload order, one path per line")
    p = sub.add_parser("files")
    p.add_argument("--version", required=True)
    p.add_argument("--target", required=True)
    p.add_argument("--dir", type=Path, required=True)
    p.add_argument("--sums", type=Path, required=True)
    p.add_argument("--sums-sha256", required=True)
    p = sub.add_parser("wait-visible")
    p.add_argument("--version", required=True)
    p.add_argument("--target", required=True)
    p.add_argument("--sums", type=Path, required=True)
    p.add_argument("--sums-sha256", required=True)
    p.add_argument("--timeout", type=int, default=600)
    p.add_argument("--interval", type=int, default=15)
    args = parser.parse_args(argv)
    try:
        check_version(args.version, args.target)
        if args.command == "guard":
            token = os.environ.get("GH_TOKEN")
            require(token, "GH_TOKEN is required to read the release")
            pending = guard(args, token)
            if args.out:
                args.out.write_text("".join(f"{path}\n" for path in pending))
        elif args.command == "files":
            files(args)
        else:
            wait_visible(args)
    except (PublishError, public_release.PublicCheckError, c.CandidateError, OSError) as error:
        print(f"pypi publish rejected: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
