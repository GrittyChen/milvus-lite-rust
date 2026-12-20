"""升级矩阵：每个已发布的产品版本写出数据目录，由新版本打开、核对并继续使用（0043 采纳前事项 1）。

三个子命令：
- `prepare`（本机一侧，需要 `gh` 与网络）：核对 Release 清单，下载各版本对应平台的 wheel 与 `SHA256SUMS`
  并核对，连同本工具与约束文件组织成输入目录；
- `run`（执行平台上）：复核 wheel，建 venv，逐个（版本 × 状态）执行写入、旧版本自读、新版本读取、HNSW 对照、
  继续使用与重开核对，写出汇总；
- `container`（本机一侧）：在本机或经 ssh 在远端的 Docker 容器中执行 `run` 并取回结果。

设计、判据与范围见 README。
"""

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import shlex
import shutil
import subprocess
import sys
import time
import traceback
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
import scenario as sc  # noqa: E402

REPO = Path(__file__).resolve().parents[2]
CONSTRAINTS = REPO / ".github/ci/requirements/sdk30.txt"
PLATFORM_TAGS = {"macos-arm64": "macosx_11_0_arm64", "macos-x86_64": "macosx_11_0_x86_64",
                 "linux-aarch64": "manylinux_2_28_aarch64", "linux-x86_64": "manylinux_2_28_x86_64"}
# venv 的解释器请求：Linux 走容器架构；macOS 两个平台都显式固定架构，避免 Apple 芯片上同时装有更高补丁版的
# x86_64 CPython 时 `uv venv -p 3.12` 为 macos-arm64 误选 Rosetta 解释器。
PYTHON_REQUESTS = {"macos-arm64": "cpython-3.12-macos-aarch64", "macos-x86_64": "cpython-3.12-macos-x86_64"}
DOCKER_PLATFORMS = {"linux-aarch64": "linux/arm64", "linux-x86_64": "linux/amd64"}
GRAPH_REFERENCE = "0.9.0rc2"    # 为 < 0.8.0rc1 目录建图的对照版本（与新版本同样的确定性构建）
STEP_TIMEOUT = 1800
SIGSEGV = -11
IDENTITY = ("import hashlib, importlib.metadata as m, pathlib, milvus_lite._native as n;"
            "print(m.version('milvus-lite-rust'), hashlib.sha256(pathlib.Path(n.__file__).read_bytes()).hexdigest())")
# 跨版本合法的读取差异：(旧版本下限, 旧版本上限, 差异路径的正则, 依据)。白名单之外的差异一律失败。
WHITELIST = []


def wheel_name(version, label):
    return f"milvus_lite_rust-{version}-cp310-abi3-{PLATFORM_TAGS[label]}.whl"


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def native_sha256(wheel):
    with zipfile.ZipFile(wheel) as z:
        names = [n for n in z.namelist() if re.fullmatch(r"milvus_lite/_native[^/]*\.(so|pyd)", n)]
        if len(names) != 1:
            raise SystemExit(f"{wheel}: expected one native module, found {names}")
        return sha256_bytes(z.read(names[0]))


def sums_entry(sums, name):
    found = [line.split()[0] for line in Path(sums).read_text().splitlines()
             if line.split() and line.split()[-1].lstrip("*") == name]
    if len(found) != 1:
        raise SystemExit(f"{sums}: expected one entry for {name}, found {len(found)}")
    return found[0]


def product_versions(tags):
    """Release tag → 产品版本：去掉前缀 v，排除 0.0.* 的发行工作流试点。"""
    versions = set()
    for tag in tags:
        if not tag.startswith("v"):
            raise SystemExit(f"unexpected release tag {tag}")
        if not tag[1:].startswith("0.0."):
            versions.add(tag[1:])
    return versions


def check_release_list(tags):
    found = product_versions(tags)
    if found != set(sc.VERSIONS):
        raise SystemExit(f"release list differs from the matrix: missing {sorted(set(sc.VERSIONS) - found)}, "
                         f"extra {sorted(found - set(sc.VERSIONS))}")


# ---------------------------------------------------------------- prepare

def prepare(args):
    out = Path(args.out)
    out.mkdir(parents=True)
    tags = json.loads(subprocess.run(["gh", "release", "list", "--limit", "500", "--json", "tagName"], check=True,
                                     capture_output=True, text=True, cwd=REPO).stdout)
    check_release_list(t["tagName"] for t in tags)
    for version in sc.VERSIONS:
        target = out / "old" / version
        target.mkdir(parents=True)
        patterns = ["SHA256SUMS"] + [wheel_name(version, label) for label in args.platforms]
        cmd = ["gh", "release", "download", f"v{version}", "-D", str(target), "--clobber"]
        for p in patterns:
            cmd += ["-p", p]
        # 下载是可重试的传输步骤，完整性由随后的 SHA256SUMS 核对保证
        for attempt in range(1, 4):
            if subprocess.run(cmd, cwd=REPO).returncode == 0:
                break
            if attempt == 3:
                raise SystemExit(f"downloading {version} failed three times")
            time.sleep(10)
        for label in args.platforms:
            name = wheel_name(version, label)
            if sha256(target / name) != sums_entry(target / "SHA256SUMS", name):
                raise SystemExit(f"{version}/{name}: SHA256 does not match SHA256SUMS")
    new = out / "new"
    new.mkdir()
    for wheel, digest in zip(args.new_wheel, args.new_sha256):
        if sha256(wheel) != digest:
            raise SystemExit(f"{wheel}: SHA256 does not match {digest}")
        shutil.copy2(wheel, new / Path(wheel).name)
    tool = out / "tool"
    tool.mkdir()
    for name in ("upgrade_matrix.py", "scenario.py"):
        shutil.copy2(Path(__file__).resolve().parent / name, tool / name)
    shutil.copy2(CONSTRAINTS, out / "constraints.txt")
    print(json.dumps({"inputs": str(out), "versions": list(sc.VERSIONS), "platforms": args.platforms}))


# ---------------------------------------------------------------- run：环境

class Env:
    def __init__(self, work, inputs, label, index_url, uv):
        self.work, self.inputs, self.label, self.index_url, self.uv = work, inputs, label, index_url, uv
        self.venvs, self.info = {}, {}

    def uv_env(self):
        # 包索引只由 --index-url 决定，不继承环境中的索引设置，汇总里记录的索引即实际使用的索引
        env = {k: v for k, v in os.environ.items()
               if k not in ("UV_DEFAULT_INDEX", "UV_INDEX_URL", "UV_INDEX", "UV_EXTRA_INDEX_URL", "PIP_INDEX_URL",
                            "PIP_EXTRA_INDEX_URL")}
        if self.index_url:
            env["UV_DEFAULT_INDEX"] = self.index_url
        return env

    def build(self, key, wheel, expected_version):
        venv = self.work / "venvs" / key
        constraints = self.inputs / "constraints.txt"
        pin = next(line.split("==")[1].strip() for line in constraints.read_text().splitlines()
                   if line.startswith("pymilvus=="))
        uv = [self.uv]
        subprocess.run(uv + ["venv", "-q", "-p", PYTHON_REQUESTS.get(self.label, "3.12"), str(venv)], check=True,
                       env=self.uv_env())
        python = venv / "bin/python"
        subprocess.run(uv + ["pip", "install", "-q", "--python", str(python), "--no-deps", str(wheel)], check=True,
                       env=self.uv_env())
        subprocess.run(uv + ["pip", "install", "-q", "--python", str(python), "-c", str(constraints),
                             f"pymilvus=={pin}"], check=True, env=self.uv_env())
        version, native, py, machine = subprocess.run(
            [str(python), "-B", "-c", IDENTITY + ";import platform;print(platform.python_version(), platform.machine())"],
            check=True, capture_output=True, text=True).stdout.split()
        if (version, native) != (expected_version, native_sha256(wheel)):
            raise SystemExit(f"{key}: installed {version} with native {native}, expected {expected_version} "
                             f"with {native_sha256(wheel)}")
        freeze = subprocess.run(uv + ["pip", "freeze", "--python", str(python)], check=True, capture_output=True,
                                text=True).stdout.splitlines()
        self.venvs[key] = python
        self.info[key] = {"version": version, "wheel": Path(wheel).name, "wheel_sha256": sha256(wheel),
                          "native_sha256": native, "python": py, "machine": machine, "freeze": freeze,
                          "index": self.index_url or "default"}
        return python


# ---------------------------------------------------------------- run：步骤

def step(python, args, out, log, timeout=STEP_TIMEOUT):
    """执行一个子进程步骤，返回 (退出码, 结果是否完整)。结果在关闭服务之前写出并带结束标记。"""
    cmd = [str(python), "-B", str(Path(sc.__file__).resolve()), *args, "--out", str(out)]
    env = {k: v for k, v in os.environ.items() if not k.startswith("PYTHON")}
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    with open(log, "w") as f:
        f.write(shlex.join(cmd) + "\n")
        f.flush()
        try:
            rc = subprocess.run(cmd, stdout=f, stderr=subprocess.STDOUT, env=env, timeout=timeout,
                                cwd=Path(out).parent).returncode
        except subprocess.TimeoutExpired:
            return "timeout", False
    complete = False
    if Path(out).exists():
        try:
            complete = json.loads(Path(out).read_text()).get(sc.END) is True
        except json.JSONDecodeError:
            complete = False
    return rc, complete


MAX_PROBLEMS = 50


class Cell:
    """一格（版本 × 状态）：问题按集合记录，`*` 表示整格；`checked` 记录实际核对过的集合与探针。"""

    def __init__(self, version, state):
        self.version, self.state = version, state
        self.status = "pass"
        self.problems, self.crashes, self.allowed, self.notes, self.checked = [], [], [], {}, {}
        self.dropped = 0

    def fail(self, where, message):
        if len(self.problems) < MAX_PROBLEMS:
            self.problems.append([where, message])
        else:
            self.dropped += 1
        self.status = "fail"

    def result(self):
        return {"version": self.version, "state": self.state, "status": self.status, "problems": self.problems,
                "problems_not_listed": self.dropped, "crashes": self.crashes, "allowed": self.allowed,
                "notes": self.notes, "checked": self.checked}


def check_step(cell, name, rc, complete, log, writer=False, new=False):
    """返回是否可以继续使用该步骤的结果。new 表示由新版本执行：新版本的停服段错误是再现，停止发版（0044 第 13 条）。"""
    if rc == 0 and complete:
        return True
    if rc == SIGSEGV and complete and not new:
        # 结果已写出、崩溃发生在关闭服务时：已知的停服段错误
        if writer:
            # 写入步骤缺了关闭时的排空合并与最后一次 flush，目录不是设计的状态
            cell.status = "unconstructible"
            cell.crashes.append({"step": name, "rc": rc, "log": str(log)})
            return False
        cell.crashes.append({"step": name, "rc": rc, "log": str(log)})
        return True
    cell.fail("*", f"{name}: exit {rc}, result {'complete' if complete else 'incomplete'}; see {log}")
    return False


def collection_dir(db_path, key):
    db, name = key.split("/", 1)
    base = Path(db_path) if db == "default" else Path(db_path) / "databases" / db
    return base / "collections" / name


def check_state(cell, db_path, expected):
    """写入后的磁盘状态断言（README「三种状态」）。"""
    for key, info in expected["collections"].items():
        plan, root = info["plan"], collection_dir(db_path, key)
        manifest = json.loads((root / "manifest.json").read_text())
        files = {p: len(v["data_files"]) for p, v in manifest["partitions"].items()}
        total, most = sum(files.values()), max(files.values(), default=0)
        kind = plan["kind"]
        if kind == "big":
            # 只插入、不删除：数据文件名的 _seq 区间长度即行数
            rows = sc.data_file_rows(db_path, sc.SPECS[("default", "big")])
            if max(rows.values(), default=0) <= 65536:
                cell.fail(key, f"big: no data file above 65536 rows, files {rows}")
            continue
        if kind == "mass":
            rows = sc.data_file_rows(db_path, sc.SPECS[("default", "mass")])
            deltas = sum(len(v["delta_files"]) for v in manifest["partitions"].values())
            if list(rows.values()) != [sc.MASS_ROWS] or not deltas:
                cell.fail(key, f"mass: expected one data file of {sc.MASS_ROWS} rows with committed deletes, "
                               f"files {rows}, {deltas} delta files")
            continue
        if kind == "hnsw":
            if total != 1 or info["count"] != sc.HNSW_ROWS:
                cell.fail(key, f"hnsw: expected one data file of {sc.HNSW_ROWS} rows, manifest has {files}, "
                               f"{info['count']} rows")
            continue
        flushes = plan["flushes"]
        if kind == "compacted" and not (0 < most < flushes):
            cell.fail(key, f"compacted: no partition merged its {flushes} flushes, manifest has {files}")
        if kind in ("flushed", "wal") and most != flushes:
            cell.fail(key, f"{kind}: expected {flushes} unmerged flushes, manifest has {files}")
        if kind == "wal" and not any(p.stat().st_size > 0 for p in root.glob("wal/wal_data_*.arrow")):
            cell.fail(key, "wal: no non-empty WAL file")


# ---------------------------------------------------------------- 比较

def tstz_value(value):
    return {"$tstz": sc.tstz_micros(value)} if isinstance(value, str) else value


def compare_expected(cell, expected, actual):
    """A 与写入方的独立预期 E：集合、计数、主键、写入的值、分区、别名、数据库。"""
    caps = expected["version"]
    if set(expected["collections"]) != set(actual["collections"]):
        cell.fail("*", f"collections differ: expected {sorted(expected['collections'])}, "
                       f"read {sorted(actual['collections'])}")
    if sc.at_least(caps, sc.CAPS["databases"]) and actual.get("databases") != sorted(expected["databases"]):
        cell.fail("*", f"databases: expected {sorted(expected['databases'])}, read {actual.get('databases')}")
    for key, exp in expected["collections"].items():
        got = actual["collections"].get(key)
        if got is None:
            continue
        if got["count"] != exp["count"]:
            cell.fail(key, f"count {got['count']} != expected {exp['count']}")
        pk = exp["pk"]
        rows = {str(r[pk]): r for r in got["rows"]}
        want = {str(r[pk]): r for r in exp["rows"]}
        if set(rows) != set(want):
            cell.fail(key, f"primary keys differ: missing {sorted(set(want) - set(rows))[:5]}, "
                           f"extra {sorted(set(rows) - set(want))[:5]}")
            continue
        bad = [pk_ for pk_, row in want.items() if not row_matches(row, rows[pk_])]
        if bad:
            cell.fail(key, f"{len(bad)} rows differ from the written values, first {bad[0]}: "
                           f"wrote {json.dumps(sc.canon(want[bad[0]]))[:300]} read {json.dumps(rows[bad[0]])[:300]}")
        if sc.at_least(caps, sc.CAPS["list_partitions"]):
            parts = exp["partitions"]
            if key.split("/", 1)[1].startswith("pkey_"):
                parts = sorted(["_default", *[f"_pk_{i}" for i in range(16)]])
            if got["partitions"] != parts:
                cell.fail(key, f"partitions {got['partitions']} != expected {parts}")
        if sc.at_least(caps, sc.CAPS["aliases"]) and got["aliases"] != expected["aliases"][key]:
            cell.fail(key, f"aliases {got['aliases']} != expected {expected['aliases'][key]}")
    if sc.at_least(caps, sc.CAPS["aliases"]):
        want = {}
        for key, aliases in expected["aliases"].items():
            want.setdefault(key.split("/", 1)[0], []).extend(aliases)
        want = {db: sorted(want.get(db, [])) for db in actual["all_aliases"]}
        if actual["all_aliases"] != want:
            cell.fail("*", f"aliases by database {actual['all_aliases']} != expected {want}")


def row_matches(written, read):
    for k, v in written.items():
        if k not in read:
            return False
        got = read[k]
        if isinstance(v, dict) and set(v) == {"$tstz"}:
            got = tstz_value(got)
            if got != v:
                return False
        elif sc.canon(v) != got:
            return False
    return True


def diff_paths(a, b, path=""):
    if type(a) is not type(b):
        return [path or "/"]
    if isinstance(a, dict):
        out = []
        for k in sorted(set(a) | set(b), key=str):
            if k not in a or k not in b:
                out.append(f"{path}/{k}")
            else:
                out += diff_paths(a[k], b[k], f"{path}/{k}")
        return out
    if isinstance(a, list):
        if len(a) != len(b):
            return [f"{path}[len {len(a)} != {len(b)}]"]
        out = []
        for i, (x, y) in enumerate(zip(a, b)):
            out += diff_paths(x, y, f"{path}[{i}]")
        return out
    return [] if a == b else [path or "/"]


def whitelisted(version, path):
    for lo, hi, pattern, reason in WHITELIST:
        if sc.vkey(lo) <= sc.vkey(version) <= sc.vkey(hi) and re.fullmatch(pattern, path):
            return reason
    return None


def strip_graph(read):
    out = json.loads(json.dumps(read))
    for entry in out["collections"].values():
        entry.pop("graph", None)
    out.pop(sc.END, None)
    return out


def compare_reads(cell, a, b, with_graph):
    """A（旧版本自读）== B（新版本读取）；图路径只对能走图的旧版本参加比较。"""
    left, right = (a, b) if with_graph else (strip_graph(a), strip_graph(b))
    for path in diff_paths(left, right):
        reason = whitelisted(cell.version, path)
        if reason:
            cell.allowed.append([path, reason])
            continue
        parts = path.split("/")
        key = "/".join(parts[2:4]) if len(parts) > 3 and parts[1] == "collections" else "*"
        cell.fail(key, f"new version read differs at {path}")


def check_reclaimed(cell, b, baseline, size_before, size_after):
    """大量删除的文件由新版本回收后，内容与回收前的读取逐项相同，数据文件确实变小。"""
    key = "default/mass"
    if key not in b["collections"]:
        return
    cell.notes["reclaim_bytes"] = {"before": size_before, "after": size_after}
    if not 0 < size_after < size_before / 2:
        cell.fail(key, f"reclaim left {size_after} of {size_before} data file bytes")
    left, right = (r["collections"].get(key, {}) for r in (b, baseline))
    for field in ("count", "rows", "search", "indexes"):
        for path in diff_paths(left.get(field), right.get(field)):
            cell.fail(key, f"read after reclaim differs at {field}{path}")


def data_bytes(db_path, key):
    """manifest 引用的数据文件的总字节数；集合不在该目录中时为 0。"""
    root = collection_dir(db_path, key)
    if not (root / "manifest.json").exists():
        return 0
    parts = json.loads((root / "manifest.json").read_text())["partitions"]
    return sum((root / "partitions" / p / f).stat().st_size for p, v in parts.items() for f in v["data_files"])


def graph_files(db_path, key):
    root = collection_dir(db_path, key)
    return {p.relative_to(root).as_posix(): sha256(p) for p in sorted(root.glob("partitions/*/indexes/*.hnsw.mlrs"))}


def data_files(db_path, key):
    manifest = json.loads((collection_dir(db_path, key) / "manifest.json").read_text())
    return sorted(f for part in manifest["partitions"].values() for f in part["data_files"])


DENSE = 101  # DataType.FLOAT_VECTOR


def check_continued(cell, a, delta, d, db_path, before):
    """继续使用后重开读取 D 与模型（A + 本次写入）一致。

    行与计数逐行核对；检索命中只能是模型中的行，稠密检索命中数等于 min(limit, 有向量的行数)；过滤探针对未改动的
    行与 A 的命中相同；每个集合的数据文件都已变化（本次写入的 flush）；HNSW 的图文件只对应当前数据文件。
    """
    for key, change in delta["delta"].items():
        base, got = a["collections"].get(key), d["collections"].get(key)
        if base is None or got is None:
            cell.fail(key, "collection missing before or after continued use")
            continue
        pk = base["pk"]
        model = {str(r[pk]): ("full", r) for r in base["rows"]}
        for victim in change["deleted"]:
            model.pop(victim, None)
        for target, row in {**change["upserted"], **change["inserted"]}.items():
            model[target] = ("partial", row)
        rows = {str(r[pk]): r for r in got["rows"]}
        if set(rows) != set(model) or got["count"] != len(model):
            cell.fail(key, f"after continued use: {got['count']} rows, model has {len(model)}; missing "
                           f"{sorted(set(model) - set(rows))[:5]}, extra {sorted(set(rows) - set(model))[:5]}")
            continue
        for k, (how, row) in model.items():
            ok = rows[k] == row if how == "full" else row_matches(row, rows[k])
            if not ok:
                cell.fail(key, f"after continued use row {k} differs: model {json.dumps(sc.canon(row))[:300]} "
                               f"read {json.dumps(rows[k])[:300]}")
                break
        live = set(model)
        dense = {f["name"] for f in got["describe"]["fields"] if f["type"] == DENSE}
        for field, queries in got.get("search", {}).items():
            hits = [[str(h[0]) for h in q] for q in queries]
            ghosts = {h for q in hits for h in q} - live
            if ghosts:
                cell.fail(key, f"after continued use search on {field} returned rows not in the model: "
                               f"{sorted(ghosts)[:5]}")
            if field in dense:
                values = [row.get(field, "missing") for _, row in model.values()]
                if "missing" not in values:
                    want = min(min(got["count"], 50), sum(v is not None for v in values))
                    if any(len(q) != want for q in hits):
                        cell.fail(key, f"after continued use search on {field} returned "
                                       f"{[len(q) for q in hits]} hits, expected {want}")
        untouched = {k for k, (how, _) in model.items() if how == "full"}
        for field, ids in got.get("filters", {}).items():
            now = {str(x) for x in ids}
            if field not in base.get("filters", {}):
                cell.fail(key, f"filter probe {field} appeared only after continued use")
                continue
            was = {str(x) for x in base["filters"][field]}
            if now - live or (now & untouched) != (was & untouched):
                cell.fail(key, f"after continued use filter on {field} changed for untouched rows")
        after = data_files(db_path, key)
        cell.notes.setdefault("data_files", {})[key] = {"before": len(before.get(key, [])), "after": len(after)}
        if after == before.get(key):
            cell.fail(key, "data files unchanged after continued use")
    for key in d["collections"]:
        if key.endswith("/hnsw"):
            root = collection_dir(db_path, key)
            stems = {Path(f).stem for f in data_files(db_path, key)}
            graphs = [Path(p).name.split(".")[0] for p in graph_files(db_path, key)]
            if not graphs or set(graphs) - stems:
                cell.fail(key, f"graph files {graphs} do not match data files {sorted(stems)} under {root.name}")


# ---------------------------------------------------------------- run

def graph_mode(version):
    return "wait-graph" if sc.at_least(version, sc.GRAPH_VERSION) else "expect-flat"


def graph_compared(version, graph_state):
    """图路径是否参加 A == B：旧版本能走图，且已做过的对照都表明新版本与对照版本的图构建相同。

    还没有对照结果时按相同处理（从严）；任何一格的图文件字节不同，此后只记录 recall。
    """
    return sc.at_least(version, sc.GRAPH_VERSION) and all(graph_state.get("same", {}).values())


def checked_summary(read):
    return {key: {"count": e["count"], "search": sorted(e.get("search", {})), "filters": sorted(e.get("filters", {})),
                  "graph": "graph" in e} for key, e in read["collections"].items()}


def run_cell(env, cell, new_version, graph_state):
    version, state = cell.version, cell.state
    d = env.work / "cells" / version / state
    d.mkdir(parents=True)
    old, new = env.venvs[version], env.venvs["new"]
    orig = d / "orig.db"
    started = time.monotonic()

    rc, ok = step(old, ["write", "--version", version, "--state", state, "--db", str(orig)], d / "e.json",
                  d / "write.log")
    if not check_step(cell, "write", rc, ok, d / "write.log", writer=True):
        return
    expected = json.loads((d / "e.json").read_text())
    check_state(cell, orig, expected)
    has_hnsw = "default/hnsw" in expected["collections"]
    mass_bytes = data_bytes(orig, "default/mass")
    shutil.copytree(orig, d / "self.db", symlinks=True)
    need_ref = has_hnsw and not sc.at_least(version, sc.GRAPH_VERSION)
    if need_ref:
        shutil.copytree(orig, d / "ref.db", symlinks=True)

    rc, ok = step(old, ["read", "--caps", version, "--graph", graph_mode(version), "--db", str(d / "self.db")],
                  d / "a.json", d / "read-old.log")
    if not check_step(cell, "read-old", rc, ok, d / "read-old.log"):
        return
    a = json.loads((d / "a.json").read_text())
    cell.checked = checked_summary(a)
    compare_expected(cell, expected, a)

    rc, ok = step(new, ["read", "--caps", version, "--graph", "wait-graph", "--db", str(orig)], d / "b.json",
                  d / "read-new.log")
    if not check_step(cell, "read-new", rc, ok, d / "read-new.log", new=True):
        return
    b = json.loads((d / "b.json").read_text())
    with_graph = graph_compared(version, graph_state)
    if sc.at_least(version, sc.GRAPH_VERSION) and not with_graph:
        cell.notes["graph"] = "graph build differs from the reference; graph results recorded only"
    compare_reads(cell, a, b, with_graph)
    if has_hnsw:
        old_graph = a["collections"].get("default/hnsw", {}).get("graph", {})
        new_graph = b["collections"].get("default/hnsw", {}).get("graph")
        if new_graph is None:
            cell.fail("default/hnsw", "new version read has no graph probe")
            return
        cell.notes["recall"] = {"old": old_graph.get("recall"), "new": new_graph["recall"]}

    if need_ref:
        rc, ok = step(env.venvs[GRAPH_REFERENCE], ["read", "--caps", version, "--graph", "wait-graph", "--db",
                                                    str(d / "ref.db")], d / "c.json", d / "read-ref.log")
        if not check_step(cell, "read-ref", rc, ok, d / "read-ref.log"):
            return
        c = json.loads((d / "c.json").read_text())
        mine, ref = graph_files(orig, "default/hnsw"), graph_files(d / "ref.db", "default/hnsw")
        same = bool(mine) and mine == ref
        graph_state.setdefault("same", {})[f"{version}/{state}"] = same
        cell.notes["graph_files"] = {"new": mine, "reference": ref, "same": same}
        ref_graph = c["collections"].get("default/hnsw", {}).get("graph")
        if ref_graph is None:
            cell.fail("default/hnsw", f"{GRAPH_REFERENCE} read has no graph probe")
            return
        cell.notes["recall"]["reference"] = ref_graph["recall"]
        if same and new_graph["graph_hits"] != ref_graph["graph_hits"]:
            cell.fail("default/hnsw", f"graph search differs from {GRAPH_REFERENCE} on the same directory")
        elif not same:
            cell.notes["graph"] = "graph build differs from the reference; graph results recorded only"

    rc, ok = step(new, ["read", "--caps", new_version, "--graph", "wait-graph", "--reclaimed", "--db", str(orig)],
                  d / "baseline.json", d / "read-baseline.log")
    if check_step(cell, "read-baseline", rc, ok, d / "read-baseline.log", new=True):
        check_reclaimed(cell, b, json.loads((d / "baseline.json").read_text()), mass_bytes,
                        data_bytes(orig, "default/mass"))

    before = {key: data_files(orig, key) for key in expected["collections"]}
    rc, ok = step(new, ["continue", "--version", version, "--db", str(orig), "--present",
                        *expected["collections"]], d / "delta.json", d / "continue.log")
    if not check_step(cell, "continue", rc, ok, d / "continue.log", new=True):
        return
    rc, ok = step(new, ["read", "--caps", version, "--graph", "wait-graph", "--db", str(orig)], d / "d.json",
                  d / "read-reopen.log")
    if not check_step(cell, "read-reopen", rc, ok, d / "read-reopen.log", new=True):
        return
    check_continued(cell, a, json.loads((d / "delta.json").read_text()), json.loads((d / "d.json").read_text()),
                    orig, before)
    cell.notes["seconds"] = round(time.monotonic() - started, 1)


def run_cell_guarded(env, version, state, new_version, graph_state):
    """一格中的意外异常记为该格失败，不中断整轮运行。"""
    cell = Cell(version, state)
    try:
        run_cell(env, cell, new_version, graph_state)
    except Exception:
        cell.fail("*", "driver error: " + traceback.format_exc()[-3000:])
    return cell


def keep_evidence(work, results, cell):
    """逐格保存日志；失败、无法构造或有崩溃的格连同数据目录一并保存。"""
    src = work / "cells" / cell.version / cell.state
    for log in src.glob("*.log"):
        target = results / "logs" / cell.version / cell.state / log.name
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(log, target)
    if cell.status != "pass" or cell.crashes:
        shutil.copytree(src, results / "cells" / cell.version / cell.state, symlinks=True)


def host_info():
    info = {"machine": platform.machine(), "system": platform.system(), "release": platform.release(),
            "driver_python": platform.python_version()}
    cpuinfo = Path("/proc/cpuinfo")
    if cpuinfo.exists():
        text = cpuinfo.read_text()
        model = re.search(r"^model name\s*:\s*(.+)$", text, re.M)
        info["cpu"] = model.group(1) if model else None
        info["avx2"] = " avx2" in text
    else:
        info["cpu"] = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True,
                                     text=True).stdout.strip() or None
    return info


def run(args):
    inputs, work = Path(args.inputs).resolve(), Path(args.work).resolve()
    work.mkdir(parents=True)
    versions = args.versions or list(sc.VERSIONS)
    unknown = set(versions) - set(sc.VERSIONS)
    if unknown:
        raise SystemExit(f"unknown versions {sorted(unknown)}")
    env = Env(work, inputs, args.platform, args.index_url, args.uv)
    new_wheel = inputs / "new" / wheel_name(args.new_version, args.platform)
    if sha256(new_wheel) != args.new_sha256:
        raise SystemExit(f"{new_wheel}: SHA256 does not match {args.new_sha256}")
    for version in sorted(set(versions) | {GRAPH_REFERENCE}, key=sc.vkey):
        wheel = inputs / "old" / version / wheel_name(version, args.platform)
        if sha256(wheel) != sums_entry(inputs / "old" / version / "SHA256SUMS", wheel.name):
            raise SystemExit(f"{wheel}: SHA256 does not match SHA256SUMS")
        env.build(version, wheel, version)
    env.build("new", new_wheel, args.new_version)
    here = Path(__file__).resolve().parent
    summary = {"platform": args.platform, "host": host_info(), "image": args.image,
               "tool": {name: sha256(here / name) for name in ("upgrade_matrix.py", "scenario.py")},
               "constraints_sha256": sha256(inputs / "constraints.txt"),
               "uv": subprocess.run([args.uv, "--version"], capture_output=True, text=True).stdout.strip(),
               "new": env.info["new"], "venvs": env.info, "versions": versions, "states": args.states,
               "whitelist": WHITELIST, "cells": []}
    graph_state = {}
    results = work / "results"
    results.mkdir()

    def write_summary():
        summary["graph"] = graph_state
        counts = {}
        for cell in summary["cells"]:
            counts[cell["status"]] = counts.get(cell["status"], 0) + 1
        summary["counts"] = counts
        summary["crashes"] = sum(len(c["crashes"]) for c in summary["cells"])
        (results / "summary.json").write_text(json.dumps(summary, indent=1, ensure_ascii=False))
        return counts

    for version in sorted(versions, key=sc.vkey):
        for state in args.states:
            print(f"== {version} {state}", flush=True)
            cell = run_cell_guarded(env, version, state, args.new_version, graph_state)
            summary["cells"].append(cell.result())
            keep_evidence(work, results, cell)
            print(json.dumps({"version": version, "state": state, "status": cell.status,
                              "problems": cell.problems[:3]}, ensure_ascii=False), flush=True)
            write_summary()
    counts = write_summary()
    print(json.dumps({"counts": counts, "crashes": summary["crashes"], "graph": graph_state}))
    return 0 if set(counts) <= {"pass"} else 1


# ---------------------------------------------------------------- container

def container(args, runner=subprocess.run):
    """在 Docker 容器中执行 run：输入目录只读挂入，数据目录在容器自己的文件系统。

    取回结果成功后才删除容器与远端目录；取回失败时保留二者并打印位置，供人工取回。
    """
    if "@sha256:" not in args.image:
        raise SystemExit("--image must be pinned by digest: <name>@sha256:<manifest list digest>")
    remote = None
    if args.ssh:
        remote = PurePosixPath(args.remote_dir)
        if not remote.is_absolute():
            raise SystemExit("--remote-dir must be an absolute path")
    results = Path(args.results)
    results.mkdir(parents=True)  # 已存在即报错，避免容器跑完才发现

    def sh(cmd, **kw):
        full = ["ssh", args.ssh, shlex.join(cmd)] if args.ssh else cmd
        return runner(full, **kw)

    inputs = Path(args.inputs).resolve()
    host_inputs = inputs
    if remote is not None:
        sh(["mkdir", str(remote)], check=True)  # 不带 -p：必须是新建的专用目录，结束时整个删除
        host_inputs = remote / "inputs"
        runner(["scp", "-q", "-r", str(inputs), f"{args.ssh}:{host_inputs}"], check=True)
    name = f"mlr-upgrade-{args.platform}-{int(time.time())}"
    # 人工中断时容器与远端目录不会被清理，先打印位置
    print(json.dumps({"container": name, "remote_dir": str(remote) if remote else None}), flush=True)
    inner = ["python", "/in/tool/upgrade_matrix.py", "run", "--inputs", "/in", "--work", "/work", "--platform",
             args.platform, "--new-version", args.new_version, "--new-sha256", args.new_sha256, "--image", args.image]
    if args.index_url:
        inner += ["--index-url", args.index_url]
    if args.versions:
        inner += ["--versions", *args.versions]
    pip = ["pip", "install", "-q", f"uv=={args.uv_version}"] + (["-i", args.index_url] if args.index_url else [])
    script = f"{shlex.join(pip)} && {shlex.join(inner)}"
    rc = sh(["docker", "run", "--name", name, "--platform", DOCKER_PLATFORMS[args.platform], "-v",
             f"{host_inputs}:/in:ro", args.image, "sh", "-c", script]).returncode
    inspected = sh(["docker", "image", "inspect", "--format", "{{.Id}}", args.image], capture_output=True, text=True)
    image_id = inspected.stdout.strip() if inspected.returncode == 0 else None
    try:
        if remote is not None:
            sh(["docker", "cp", f"{name}:/work/results", str(remote / "results")], check=True)
            runner(["scp", "-q", "-r", f"{args.ssh}:{remote / 'results'}/.", str(results)], check=True)
        else:
            sh(["docker", "cp", f"{name}:/work/results/.", str(results)], check=True)
    except subprocess.CalledProcessError as e:
        print(json.dumps({"retrieval_failed": str(e), "container": name, "remote_dir": str(remote) if remote else None,
                          "container_exit": rc}))
        return 2
    cleanup = [sh(["docker", "rm", "-f", name], capture_output=True).returncode]
    if remote is not None:
        cleanup.append(sh(["rm", "-rf", str(remote)]).returncode)
    if any(cleanup):
        print(json.dumps({"cleanup_failed": cleanup, "container": name,
                          "remote_dir": str(remote) if remote else None}), flush=True)
    (results / "container.json").write_text(json.dumps(
        {"image": args.image, "image_id": image_id, "platform": args.platform, "container_exit": rc}, indent=1))
    print(json.dumps({"container_exit": rc, "results": str(results), "image_id": image_id}))
    if image_id is None:
        print("image ID could not be read; container.json records it as missing", file=sys.stderr)
        return rc or 3
    return rc


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("prepare")
    p.add_argument("--out", required=True)
    p.add_argument("--platforms", nargs="+", choices=sorted(PLATFORM_TAGS), required=True)
    p.add_argument("--new-wheel", nargs="+", required=True)
    p.add_argument("--new-sha256", nargs="+", required=True)
    r = sub.add_parser("run")
    r.add_argument("--image", default=None)
    r.add_argument("--uv", default="uv")
    c = sub.add_parser("container")
    c.add_argument("--image", required=True, help="python:3.12-slim-bookworm@sha256:<manifest list digest>")
    c.add_argument("--results", required=True)
    c.add_argument("--ssh", default=None)
    c.add_argument("--remote-dir", default=None)
    c.add_argument("--uv-version", default="0.12.23")
    for q in (r, c):
        q.add_argument("--inputs", required=True)
        q.add_argument("--platform", choices=sorted(PLATFORM_TAGS), required=True)
        q.add_argument("--new-version", required=True)
        q.add_argument("--new-sha256", required=True)
        q.add_argument("--index-url", default=None)
        q.add_argument("--versions", nargs="*", default=None)
    r.add_argument("--work", required=True)
    r.add_argument("--states", nargs="+", choices=sc.STATES, default=list(sc.STATES))
    args = parser.parse_args(argv)
    if args.cmd == "prepare":
        if len(args.new_wheel) != len(args.new_sha256):
            raise SystemExit("--new-wheel and --new-sha256 must pair up")
        return prepare(args)
    if args.cmd == "container":
        if args.ssh and not args.remote_dir:
            raise SystemExit("--ssh needs --remote-dir")
        if args.platform not in DOCKER_PLATFORMS:
            raise SystemExit(f"{args.platform} does not run in a container")
        return container(args)
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
