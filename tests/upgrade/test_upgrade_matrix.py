"""升级矩阵的离线自检：清单规则、功能表与能力表、规范化与比较、状态判据、停服崩溃分类。"""

import json
from pathlib import Path
import re
import zipfile

import pytest

import scenario as sc
import upgrade_matrix as um

REPO = Path(__file__).resolve().parents[2]


# ---------------------------------------------------------------- 清单

def test_release_list_rule_excludes_pilots():
    tags = [f"v{v}" for v in sc.VERSIONS] + ["v0.0.1rc902", "v0.0.1rc903"]
    um.check_release_list(tags)
    assert um.product_versions(tags) == set(sc.VERSIONS)


@pytest.mark.parametrize("tags, message", [
    ([f"v{v}" for v in sc.VERSIONS[:-1]], "missing \\['1.4.0'\\]"),
    ([f"v{v}" for v in sc.VERSIONS] + ["v1.4.1"], "extra \\['1.4.1'\\]"),
])
def test_release_list_mismatch_fails(tags, message):
    with pytest.raises(SystemExit, match=message):
        um.check_release_list(tags)


def test_release_tag_without_prefix_fails():
    with pytest.raises(SystemExit, match="unexpected release tag"):
        um.product_versions(["0.1.0rc1"])


def test_versions_are_ordered_and_parse():
    assert list(sc.VERSIONS) == sorted(sc.VERSIONS, key=sc.vkey)
    assert sc.vkey("0.10.0rc1") > sc.vkey("0.9.0rc2")
    assert sc.vkey("1.0.0") > sc.vkey("1.0.0rc9")


# ---------------------------------------------------------------- 功能表与能力表

def downgrade_table():
    """兼容性说明「降级到旧版本」：功能 → 引入版本。"""
    text = (REPO / "docs/compatibility.md").read_text()
    section = text.split("## 降级到旧版本", 1)[1].split("\n## ", 1)[0]
    rows = {}
    for line in section.splitlines():
        cells = [c.strip() for c in line.strip().strip("|").split("|")]
        if len(cells) == 4 and re.fullmatch(r"\d+\.\d+\.\d+rc\d+", cells[1]):
            rows[cells[0]] = cells[1]
    return rows


# 降级表每一行对应的矩阵集合；降级表之外的引入边界（0.1.0rc3 的索引定义等）见 README 的功能表。
DOWNGRADE_ROWS = {
    "nullable / 默认值 / ARRAY 等 schema 属性": {"nullable", "array"},
    "非默认分区、partition key": {"partitions", "pkey_int", "pkey_str"},
    "多数据库": {"d2"},
    "别名": {"renamed", "d2"},
    "TIMESTAMPTZ 字段、`timezone` 属性": {"tstz"},
    "`text_match` 分析器属性、稀疏向量、BM25 function、多向量字段": {"text", "sparse", "bm25", "multivec"},
    "GEOMETRY 字段": {"geometry"},
    "jieba 分词器、nullable 稠密向量字段": {"jieba", "nullvec"},
}


def test_feature_table_matches_downgrade_table():
    table = downgrade_table()
    by_name = {s.name: s for s in sc.COLLECTIONS}
    for row, names in DOWNGRADE_ROWS.items():
        assert row in table, row
        for name in names:
            assert by_name[name].intro == table[row], (name, row)
    # HNSW 图文件一行：写图的版本边界
    assert table["HNSW 图文件（`.mlrs`）"] == sc.GRAPH_VERSION
    assert set(table) == set(DOWNGRADE_ROWS) | {"HNSW 图文件（`.mlrs`）"}


def test_feature_table_is_well_formed():
    keys = [(s.db, s.name) for s in sc.COLLECTIONS]
    assert len(keys) == len(set(keys))
    for spec in sc.COLLECTIONS:
        assert spec.intro in sc.VERSIONS
        assert spec.kind in ("rounds", "big", "mass", "hnsw")
    assert {s.name for s in sc.specs_for("0.1.0rc1")} == {
        "base", "autoid", "varchar_pk", "autoindex", "json_edge", "big", "mass"}
    assert {s.name for s in sc.specs_for("0.1.0rc3")} - {s.name for s in sc.specs_for("0.1.0rc2")} == {
        "idx_ivf", "idx_hnsw_small", "dropped_index", "hnsw"}
    assert {s.name for s in sc.specs_for(sc.VERSIONS[-1])} == {s.name for s in sc.COLLECTIONS}
    for v in sc.CAPS.values():
        assert v in sc.VERSIONS
    assert sc.DROPPED[1] in sc.VERSIONS


def test_state_layout():
    hnsw = sc.SPECS[("default", "hnsw")]
    big = sc.SPECS[("default", "big")]
    assert [sc.kind_for(hnsw, "0.9.0rc2", s) for s in sc.STATES] == [None, "hnsw", None]
    assert [sc.kind_for(big, "0.4.0rc1", s) for s in sc.STATES] == ["big", None, None]
    assert [sc.kind_for(big, "0.5.0rc1", s) for s in sc.STATES] == [None, "big", None]
    mass = sc.SPECS[("default", "mass")]
    assert [sc.kind_for(mass, v, s) for v in ("0.1.0rc1", "1.4.0") for s in sc.STATES] == [None, "mass", None] * 2
    # 自己会回收的版本写不出稳定的待回收文件
    assert [sc.kind_for(mass, sc.RECLAIMS, s) for s in sc.STATES] == [None] * 3
    # 越过 0056 的回收下限：失效行不少于 1 万且不低于三成
    deleted = sc.MASS_ROWS - sc.MASS_ROWS // sc.MASS_KEEP
    assert deleted >= 10000 and deleted / sc.MASS_ROWS >= 0.3
    base = sc.SPECS[("default", "base")]
    assert [sc.kind_for(base, "0.1.0rc1", s) for s in sc.STATES] == list(sc.STATES)
    # 0.5.0rc1 之前按 1 万行自动 flush：每个集合两次 flush 之间累计的写入加删除须低于 1 万
    assert sc.ROWS_PER_ROUND + 2 < 10000
    assert sc.ROUNDS["flushed"] <= 3 and sc.ROUNDS["compacted"] >= 5 and sc.ROUNDS["wal"] >= 2
    # 图路径：有效行多于 800 × 实际 ef（limit 10 小于 ef）
    assert sc.HNSW_ROWS >= 10000 and 800 * sc.GRAPH_EF < sc.HNSW_ROWS and sc.BIG_ROWS > 65536


def test_rows_are_deterministic_and_fit_types():
    for spec in sc.COLLECTIONS:
        if spec.kind != "rounds":
            continue
        for i in (0, 1, 7, 100000, 100011):
            assert spec.row(i) == spec.row(i)
        # upsert 的目标是第 0 行（写入用变体 1，继续使用用变体 7），新值必须与原值不同
        assert spec.row(0) != spec.row(0, 1) != spec.row(0, 7) != spec.row(0)
    base = sc.SPECS[("default", "base")].row(100011)
    assert -128 <= base["i8"] < 128 and -32768 <= base["i16"] < 32768 and -2 ** 31 <= base["i32"] < 2 ** 31
    assert all(v == sc.f32(v) for v in base["v"]) and base["f"] == sc.f32(base["f"])


def test_expectation_fills_defaults_and_timestamps():
    nullable = sc.SPECS[("default", "nullable")]
    row = {"id": 3, "v": [0.0] * 4, "y": None, "jn": None}
    assert nullable.expect(row) == {"id": 3, "v": [0.0] * 4, "y": 1.5, "jn": None, "x": None, "dv": "dd",
                                    "b": None}
    tstz = sc.SPECS[("default", "tstz")]
    got = tstz.expect({"id": 1, "ts": "2025-01-01T08:00:00+08:00", "tn": None})
    assert got["ts"] == {"$tstz": 1735689600000000} and got["tn"] is None
    with pytest.raises(ValueError):
        sc.tstz_micros("2025-01-01T08:00:00")


# ---------------------------------------------------------------- 规范化与比较

def test_canon_is_bitwise():
    assert sc.canon(-0.0) != sc.canon(0.0)
    assert sc.canon(1.0) == {"$f": "0x1.0000000000000p+0"}
    assert sc.canon({2: 1.5, "1": True}) == {"1": True, "2": {"$f": "0x1.8000000000000p+0"}}
    assert sc.canon(1) != sc.canon(1.0) and sc.canon(True) is True


def expected_and_read():
    rows = [{"id": 1, "v": [1.0], "ts": {"$tstz": 0}}, {"id": 2, "v": [2.0], "ts": {"$tstz": 1}}]
    e = {"version": "0.4.0rc1", "databases": ["default"], "aliases": {"default/c": ["al"]},
         "collections": {"default/c": {"count": 2, "pk": "id", "partitions": ["_default"], "rows": rows,
                                       "plan": {"kind": "flushed", "flushes": 2}}}}
    read_rows = [{"id": 1, "v": [sc.canon(1.0)], "ts": "1970-01-01T00:00:00Z", "extra": 5},
                 {"id": 2, "v": [sc.canon(2.0)], "ts": "1970-01-01T00:00:00.000001Z"}]
    a = {"databases": ["default"], "all_aliases": {"default": ["al"]},
         "collections": {"default/c": {"count": 2, "rows": read_rows, "partitions": ["_default"],
                                       "aliases": ["al"]}}}
    return e, a


def test_expected_matches_read():
    e, a = expected_and_read()
    cell = um.Cell("0.4.0rc1", "flushed")
    um.compare_expected(cell, e, a)
    assert cell.status == "pass", cell.problems


@pytest.mark.parametrize("mutate, where, message", [
    (lambda a: a["collections"]["default/c"]["rows"][0]["v"].__setitem__(0, sc.canon(1.5)), "default/c",
     "rows differ"),
    (lambda a: a["collections"]["default/c"]["rows"][1].__setitem__("ts", "1970-01-01T00:00:00Z"), "default/c",
     "rows differ"),
    (lambda a: a["collections"]["default/c"].__setitem__("count", 3), "default/c", "count 3"),
    (lambda a: a["collections"]["default/c"]["rows"].pop(), "default/c", "primary keys differ"),
    (lambda a: a["collections"]["default/c"].__setitem__("aliases", []), "default/c", "aliases"),
    (lambda a: a.__setitem__("databases", ["db2", "default"]), "*", "databases"),
    (lambda a: a["collections"].__setitem__("default/x", a["collections"]["default/c"]), "*", "collections differ"),
])
def test_expected_mismatch_fails(mutate, where, message):
    e, a = expected_and_read()
    mutate(a)
    cell = um.Cell("0.4.0rc1", "flushed")
    um.compare_expected(cell, e, a)
    assert cell.status == "fail" and any(w == where and message in m for w, m in cell.problems), cell.problems


def test_read_comparison_and_whitelist(monkeypatch):
    a = {"collections": {"default/hnsw": {"rows": [1], "graph": {"graph": "x"}}}, sc.END: True}
    b = {"collections": {"default/hnsw": {"rows": [1], "graph": {"graph": "y"}}}, sc.END: True}
    cell = um.Cell("0.5.0rc1", "flushed")
    um.compare_reads(cell, a, b, with_graph=False)
    assert cell.status == "pass"
    um.compare_reads(cell, a, b, with_graph=True)
    assert cell.problems == [["default/hnsw", "new version read differs at /collections/default/hnsw/graph/graph"]]
    monkeypatch.setattr(um, "WHITELIST", [("0.5.0rc1", "0.5.0rc1", r"/collections/default/hnsw/graph/graph", "doc")])
    cell = um.Cell("0.5.0rc1", "flushed")
    um.compare_reads(cell, a, b, with_graph=True)
    assert cell.status == "pass" and cell.allowed == [["/collections/default/hnsw/graph/graph", "doc"]]
    cell = um.Cell("0.6.0rc1", "flushed")
    um.compare_reads(cell, a, b, with_graph=True)
    assert cell.status == "fail"


def test_diff_paths():
    assert um.diff_paths({"a": [1, 2]}, {"a": [1, 3]}) == ["/a[1]"]
    assert um.diff_paths({"a": 1}, {"b": 1}) == ["/a", "/b"]
    assert um.diff_paths([1], [1, 2]) == ["[len 1 != 2]"]
    assert um.diff_paths(1, 1.0) == ["/"]


# ---------------------------------------------------------------- 状态判据

def collection(root, key, partitions, wal=None, names=None, deltas=0):
    path = um.collection_dir(root, key)
    path.mkdir(parents=True)
    manifest = {"partitions": {p: {"data_files": names or [f"data/d{i}.parquet" for i in range(n)],
                                   "delta_files": ["delta"] * deltas} for p, n in partitions.items()}}
    (path / "manifest.json").write_text(json.dumps(manifest))
    if wal is not None:
        (path / "wal").mkdir()
        (path / "wal/wal_data_000003.arrow").write_bytes(b"x" * wal)


def state_case(tmp_path, kind, partitions, count=10, flushes=None, wal=None):
    key = {"hnsw": "default/hnsw", "big": "default/big", "mass": "default/mass"}.get(kind, "default/c")
    names, deltas = None, partitions.pop("deltas", 0)
    if kind in ("big", "mass"):
        names = [f"data/data_{a:06d}_{b:06d}.parquet" for a, b in partitions.pop("ranges")]
        partitions["_default"] = len(names)
    collection(tmp_path, key, partitions, wal, names, deltas)
    plan = {"kind": kind}
    if flushes is not None:
        plan["flushes"] = flushes
    cell = um.Cell("0.9.0rc2", "x")
    um.check_state(cell, tmp_path, {"collections": {key: {"plan": plan, "count": count}}})
    return cell


@pytest.mark.parametrize("kind, partitions, flushes, wal, count, ok", [
    ("compacted", {"_default": 2, "p1": 1}, 6, None, 10, True),
    ("compacted", {"_default": 6}, 6, None, 10, False),
    ("compacted", {"_default": 0}, 6, None, 10, False),
    ("flushed", {"_default": 2, "p1": 2}, 2, None, 10, True),
    ("flushed", {"_default": 1}, 2, None, 10, False),
    ("wal", {"_default": 2}, 2, 10, 10, True),
    ("wal", {"_default": 2}, 2, 0, 10, False),
    ("wal", {"_default": 2}, 2, None, 10, False),
    ("big", {"ranges": [(1, 70000)]}, None, None, 70000, True),
    ("big", {"ranges": [(1, 40000), (40001, 110000)]}, None, None, 110000, True),
    ("big", {"ranges": [(1, 40000), (40001, 70000)]}, None, None, 70000, False),
    ("big", {"ranges": [(1, 65536)]}, None, None, 65536, False),
    ("mass", {"ranges": [(1, 30000)], "deltas": 1}, None, None, 6000, True),
    ("mass", {"ranges": [(1, 30000)]}, None, None, 6000, False),
    ("mass", {"ranges": [(1, 29996)], "deltas": 1}, None, None, 6000, False),
    ("mass", {"ranges": [(1, 15000), (15001, 30000)], "deltas": 1}, None, None, 6000, False),
    ("hnsw", {"_default": 1}, None, None, sc.HNSW_ROWS, True),
    ("hnsw", {"_default": 1}, None, None, 9999, False),
])
def test_state_assertions(tmp_path, kind, partitions, flushes, wal, count, ok):
    cell = state_case(tmp_path, kind, partitions, count, flushes, wal)
    assert (cell.status == "pass") is ok, cell.problems


@pytest.mark.parametrize("after, size, ok", [
    ({"count": 2, "rows": [1, 2], "search": {}, "indexes": {}}, 20, True),
    ({"count": 2, "rows": [1, 3], "search": {}, "indexes": {}}, 20, False),
    ({"count": 2, "rows": [1, 2], "search": {"v": [1]}, "indexes": {}}, 20, False),
    ({"count": 2, "rows": [1, 2], "search": {}, "indexes": {}}, 100, False),
    ({"count": 2, "rows": [1, 2], "search": {}, "indexes": {}}, 0, False),
])
def test_reclaimed_content_and_size(after, size, ok):
    before = {"count": 2, "rows": [1, 2], "search": {}, "indexes": {}}
    cell = um.Cell("1.4.0", "flushed")
    um.check_reclaimed(cell, {"collections": {"default/mass": before}}, {"collections": {"default/mass": after}},
                       100, size)
    assert (cell.status == "pass") is ok, cell.problems


# ---------------------------------------------------------------- 停服崩溃

@pytest.mark.parametrize("name, rc, complete, writer, new, status, keep, crashes", [
    ("read-old", 0, True, False, False, "pass", True, 0),
    ("read-old", um.SIGSEGV, True, False, False, "pass", True, 1),
    ("read-old", um.SIGSEGV, False, False, False, "fail", False, 0),
    ("read-old", 1, True, False, False, "fail", False, 0),
    ("read-old", 0, False, False, False, "fail", False, 0),
    ("read-old", "timeout", False, False, False, "fail", False, 0),
    ("write", um.SIGSEGV, True, True, False, "unconstructible", False, 1),
    ("write", um.SIGSEGV, False, True, False, "fail", False, 0),
    ("write", 1, True, True, False, "fail", False, 0),
    # 同一完整结果由新版本产生：停服段错误再现，该格失败（0044 第 13 条）。
    ("read-new", 0, True, False, True, "pass", True, 0),
    ("read-new", um.SIGSEGV, True, False, True, "fail", False, 0),
    ("continue", um.SIGSEGV, True, False, True, "fail", False, 0),
    ("read-reopen", um.SIGSEGV, False, False, True, "fail", False, 0),
])
def test_step_classification(name, rc, complete, writer, new, status, keep, crashes):
    cell = um.Cell("0.9.0rc2", "flushed")
    assert um.check_step(cell, name, rc, complete, "log", writer=writer, new=new) is keep
    assert cell.status == status and len(cell.crashes) == crashes


def test_new_version_steps_are_marked():
    # run_cell 中每个 step() 之后紧跟判定它的 check_step()：由新版本 venv（变量 new）执行的步骤必须以 new=True
    # 判定，其余（旧版本、参照）不得带 new=True。新增步骤时漏标也会在这里失败。
    import ast
    import inspect
    import textwrap
    tree = ast.parse(textwrap.dedent(inspect.getsource(um.run_cell)))
    calls = sorted((node for node in ast.walk(tree) if isinstance(node, ast.Call) and isinstance(node.func, ast.Name)
                    and node.func.id in ("step", "check_step")), key=lambda n: (n.lineno, n.col_offset))
    names = [c.func.id for c in calls]
    assert names == ["step", "check_step"] * (len(calls) // 2) and len(calls) == 14, names
    for run, check in zip(calls[::2], calls[1::2]):
        by_new = isinstance(run.args[0], ast.Name) and run.args[0].id == "new"
        marked = any(k.arg == "new" and isinstance(k.value, ast.Constant) and k.value.value is True
                     for k in check.keywords)
        assert by_new == marked, ast.unparse(check)


# ---------------------------------------------------------------- 继续使用

def continued_case(tmp_path):
    collection(tmp_path, "default/c", {"_default": 3})
    fields = [{"name": "id", "type": 5}, {"name": "v", "type": um.DENSE}]
    a = {"collections": {"default/c": {"pk": "id", "filters": {"t": [1, 3]},
                                       "rows": [{"id": 1, "v": [1]}, {"id": 2, "v": [2]}, {"id": 3, "v": None}]}}}
    delta = {"delta": {"default/c": {"deleted": ["3"], "upserted": {"2": {"id": 2, "v": [5.0]}},
                                     "inserted": {"7": {"id": 7, "v": [7.0]}}}}}
    d = {"collections": {"default/c": {"count": 3, "describe": {"fields": fields}, "filters": {"t": [1, 7]},
                                       "search": {"v": [[[1, "x"], [2, "y"], [7, "z"]]]},
                                       "rows": [{"id": 1, "v": [1]}, {"id": 2, "v": [sc.canon(5.0)], "extra": 0},
                                                {"id": 7, "v": [sc.canon(7.0)]}]}}}
    return a, delta, d, {"default/c": ["data/old.parquet"]}


def test_continued_model(tmp_path):
    a, delta, d, before = continued_case(tmp_path)
    cell = um.Cell("0.9.0rc2", "flushed")
    um.check_continued(cell, a, delta, d, tmp_path, before)
    assert cell.status == "pass", cell.problems
    assert cell.notes["data_files"] == {"default/c": {"before": 1, "after": 3}}


@pytest.mark.parametrize("mutate, message", [
    (lambda d, b: d["rows"][0].__setitem__("v", [9]), "row 1 differs"),
    (lambda d, b: d["rows"].pop(), "model has 3"),
    (lambda d, b: d["search"]["v"][0].append([3, "w"]), "rows not in the model"),
    (lambda d, b: d["search"]["v"][0].pop(), "expected 3"),
    (lambda d, b: d["filters"].__setitem__("t", [7]), "filter on t changed"),
    (lambda d, b: d["filters"].__setitem__("u", []), "appeared only after"),
    (lambda d, b: b.__setitem__("default/c", [f"data/d{i}.parquet" for i in range(3)]), "data files unchanged"),
])
def test_continued_mismatch_fails(tmp_path, mutate, message):
    a, delta, d, before = continued_case(tmp_path)
    mutate(d["collections"]["default/c"], before)
    cell = um.Cell("0.9.0rc2", "flushed")
    um.check_continued(cell, a, delta, d, tmp_path, before)
    assert cell.status == "fail" and any(message in m for _, m in cell.problems), cell.problems


def test_continued_missing_collection_is_a_failure(tmp_path):
    cell = um.Cell("0.9.0rc2", "flushed")
    um.check_continued(cell, {"collections": {}}, {"delta": {"default/c": {}}}, {"collections": {}}, tmp_path, {})
    assert cell.problems == [["default/c", "collection missing before or after continued use"]]


def test_continued_graph_files_follow_data_files(tmp_path):
    collection(tmp_path, "default/hnsw", {"_default": 1})
    root = um.collection_dir(tmp_path, "default/hnsw")
    index = root / "partitions/_default/indexes"
    index.mkdir(parents=True)
    (index / "d0.v.hnsw.mlrs").write_bytes(b"g")
    d = {"collections": {"default/hnsw": {"count": 0, "rows": []}}}
    a = {"collections": {"default/hnsw": {"pk": "id", "rows": []}}}
    cell = um.Cell("0.9.0rc2", "flushed")
    um.check_continued(cell, a, {"delta": {}}, d, tmp_path, {})
    assert cell.status == "pass", cell.problems
    (index / "old.v.hnsw.mlrs").write_bytes(b"g")
    um.check_continued(cell, a, {"delta": {}}, d, tmp_path, {})
    assert cell.status == "fail"


def test_graph_comparison_follows_reference_results():
    assert not um.graph_compared("0.7.0rc1", {})
    assert um.graph_compared("0.8.0rc1", {})
    assert um.graph_compared("0.9.0rc2", {"same": {"0.1.0rc3/flushed": True, "0.5.0rc1/flushed": True}})
    assert not um.graph_compared("0.9.0rc2", {"same": {"0.1.0rc3/flushed": True, "0.5.0rc1/flushed": False}})


def test_unexpected_driver_error_fails_only_that_cell(monkeypatch):
    def boom(env, cell, new_version, graph_state):
        raise KeyError("default/x")
    monkeypatch.setattr(um, "run_cell", boom)
    cell = um.run_cell_guarded(None, "0.1.0rc1", "wal", "0.9.0rc2", {})
    assert cell.status == "fail" and cell.problems[0][0] == "*" and "KeyError" in cell.problems[0][1]


def test_problem_list_is_capped():
    cell = um.Cell("0.1.0rc1", "wal")
    for i in range(um.MAX_PROBLEMS + 7):
        cell.fail("*", str(i))
    assert len(cell.problems) == um.MAX_PROBLEMS and cell.result()["problems_not_listed"] == 7


# ---------------------------------------------------------------- container

class Recorder:
    def __init__(self, fail_on=None):
        self.calls, self.fail_on = [], fail_on

    def __call__(self, cmd, check=False, capture_output=False, text=False):
        import subprocess
        self.calls.append(cmd)
        rc = 1 if self.fail_on and self.fail_on in " ".join(cmd) else 0
        if check and rc:
            raise subprocess.CalledProcessError(rc, cmd)
        return subprocess.CompletedProcess(cmd, rc, stdout="sha256:img" if capture_output else None)


def container_args(tmp_path, **kw):
    import argparse
    base = dict(image="python:3.12-slim-bookworm@sha256:" + "a" * 64, results=str(tmp_path / "results"),
                ssh="host", remote_dir="/data/new-dir", inputs=str(tmp_path), platform="linux-x86_64",
                new_version="0.9.0rc2", new_sha256="b" * 64, index_url=None, versions=None, uv_version="0.12.23")
    base.update(kw)
    return argparse.Namespace(**base)


def test_container_cleans_up_after_retrieval(tmp_path):
    rec = Recorder()
    assert um.container(container_args(tmp_path), rec) == 0
    flat = [" ".join(c) for c in rec.calls]
    assert any("mkdir /data/new-dir" in c and "-p" not in c for c in flat)
    assert any("docker rm -f" in c for c in flat) and any("rm -rf /data/new-dir" in c for c in flat)
    assert json.loads((tmp_path / "results/container.json").read_text())["image_id"] == "sha256:img"


def test_container_keeps_everything_when_retrieval_fails(tmp_path):
    rec = Recorder(fail_on="scp -q -r host:")
    assert um.container(container_args(tmp_path), rec) == 2
    flat = [" ".join(c) for c in rec.calls]
    assert not any("docker rm" in c or "rm -rf" in c for c in flat)


@pytest.mark.parametrize("kw, message", [
    ({"image": "python:3.12-slim-bookworm"}, "pinned by digest"),
    ({"remote_dir": "relative/dir"}, "absolute path"),
])
def test_container_rejects_bad_arguments_before_running(tmp_path, kw, message):
    rec = Recorder()
    with pytest.raises(SystemExit, match=message):
        um.container(container_args(tmp_path, **kw), rec)
    assert rec.calls == []


def test_container_rejects_relative_remote_dir_without_creating_results(tmp_path):
    with pytest.raises(SystemExit, match="absolute path"):
        um.container(container_args(tmp_path, remote_dir="rel"), Recorder())
    assert not (tmp_path / "results").exists()


def test_container_refuses_existing_results(tmp_path):
    (tmp_path / "results").mkdir()
    rec = Recorder()
    with pytest.raises(FileExistsError):
        um.container(container_args(tmp_path), rec)
    assert rec.calls == []


# ---------------------------------------------------------------- 输入核对

def test_sums_and_native_digest(tmp_path):
    sums = tmp_path / "SHA256SUMS"
    sums.write_text("aa  a.whl\nbb  b.whl\n")
    assert um.sums_entry(sums, "b.whl") == "bb"
    with pytest.raises(SystemExit, match="expected one entry"):
        um.sums_entry(sums, "c.whl")
    wheel = tmp_path / "w.whl"
    with zipfile.ZipFile(wheel, "w") as z:
        z.writestr("milvus_lite/_native.abi3.so", b"native")
        z.writestr("milvus_lite/__init__.py", b"")
    assert um.native_sha256(wheel) == um.sha256_bytes(b"native")
    with zipfile.ZipFile(wheel, "a") as z:
        z.writestr("milvus_lite/_native2.abi3.so", b"other")
    with pytest.raises(SystemExit, match="expected one native module"):
        um.native_sha256(wheel)


def test_wheel_names():
    assert um.wheel_name("0.1.0rc1", "linux-x86_64") == "milvus_lite_rust-0.1.0rc1-cp310-abi3-manylinux_2_28_x86_64.whl"
    assert um.wheel_name("1.0.1", "macos-x86_64") == "milvus_lite_rust-1.0.1-cp310-abi3-macosx_11_0_x86_64.whl"
    assert set(um.DOCKER_PLATFORMS) < set(um.PLATFORM_TAGS)
    assert set(um.PYTHON_REQUESTS) == set(um.PLATFORM_TAGS) - set(um.DOCKER_PLATFORMS)
    assert um.PYTHON_REQUESTS["macos-arm64"] == "cpython-3.12-macos-aarch64"
    assert um.PYTHON_REQUESTS["macos-x86_64"] == "cpython-3.12-macos-x86_64"


def test_container_records_missing_image_id(tmp_path):
    rec = Recorder(fail_on="docker image inspect")
    assert um.container(container_args(tmp_path), rec) == 3
    assert json.loads((tmp_path / "results/container.json").read_text())["image_id"] is None


def test_container_reports_failed_cleanup(tmp_path, capsys):
    rec = Recorder(fail_on="rm -rf /data/new-dir")
    assert um.container(container_args(tmp_path), rec) == 0
    assert "cleanup_failed" in capsys.readouterr().out


def test_compaction_wait_reads_the_busiest_partition(tmp_path):
    spec = sc.SPECS[("db2", "d2")]
    collection(tmp_path, "db2/d2", {"_default": 2, "p1": 5})
    assert sc.most_data_files(tmp_path, spec) == 5
    assert sc.collection_root(tmp_path, spec) == um.collection_dir(tmp_path, "db2/d2")
