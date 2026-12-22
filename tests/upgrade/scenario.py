"""升级矩阵的子进程脚本：旧版本写入、各版本读取、新版本继续使用（0043 采纳前事项 1）。

旧版本与新版本运行同一份代码，只依赖标准库与 pymilvus。写入哪些集合由写入者的版本号决定（功能表
`COLLECTIONS`），读取时可执行哪些探针由写出目录的旧版本决定（能力表 `CAPS`），新旧两方因此执行同样的探针，
结果才可比较。每一步写出结果文件后才关闭服务，结果文件末尾带结束标记，供驱动区分停服崩溃与结果不完整。
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import re
import struct
import sys
import time

VERSIONS = ("0.1.0rc1", "0.1.0rc2", "0.1.0rc3", "0.2.0rc1", "0.3.0rc1", "0.3.0rc2", "0.3.0rc3", "0.4.0rc1",
            "0.5.0rc1", "0.6.0rc1", "0.7.0rc1", "0.8.0rc1", "0.9.0rc1", "0.9.0rc2",
            "1.0.0rc1", "1.0.0", "1.0.1", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0")
STATES = ("compacted", "flushed", "wal")
# 读取探针的能力边界（各版本实测：更早的版本返回 UNIMPLEMENTED）。
CAPS = {"list_partitions": "0.3.0rc1", "databases": "0.4.0rc1", "aliases": "0.4.0rc1"}
GRAPH_VERSION = "0.8.0rc1"      # 自此版本起写图文件、检索走图（0041）
AUTO_FLUSH_ROWS_UNTIL = "0.5.0rc1"  # 此前按 1 万行自动 flush（0027 第 2 步之前）
GRAPH_EF = 12                   # 800 × 12 = 9600 < 12000：图路径（graph_plan）
HNSW_ROWS = 12000
BIG_ROWS = 70000                # 大于 Parquet 行组上限 65536
BIG_LIMIT = 400000              # 0.5.0rc1 之前等合并出大文件时最多写入的行数
MASS_ROWS = 30000               # 一次请求写入，各版本都形成一个数据文件（早于 0.5.0rc1 的自动 flush 整批写出）
MASS_KEEP = 5                   # 每 5 行留 1 行：删除 24000 行，越过回收的比例与行数下限（0056）
RECLAIMS = "1.5.0"             # 自此版本起后台回收大量删除的文件（0056）
ROWS_PER_ROUND = 5
# compacted：第 4 次 flush 后后台合并，关闭时不等待；写 6 轮后再等到合并确实发生才关闭；
# flushed 不超过 3 次（第 4 次即触发合并）；wal：前两轮 flush，最后一轮留在 WAL
ROUNDS = {"compacted": 6, "flushed": 2, "wal": 3}
QUERY_LIMIT = 16384
END = "end"


def vkey(version):
    base, _, rc = version.partition("rc")
    return tuple(int(x) for x in base.split(".")) + (int(rc) if rc else 1 << 30,)


def at_least(version, intro):
    return vkey(version) >= vkey(intro)


def f32(x):
    return struct.unpack("f", struct.pack("f", x))[0]


def vec(rnd, dim):
    # 1/16 的整数倍，float32 精确表示，写入值即读出值
    return [rnd.randint(-160, 160) / 16 for _ in range(dim)]


# ---------------------------------------------------------------- 集合定义

def dt():
    from pymilvus import DataType
    return DataType


class Spec:
    """一个集合：名字、所在数据库、引入版本、建表、行生成、写入方式。"""
    db = "default"
    pk = "id"
    autoid = False
    kind = "rounds"          # rounds | big | mass | hnsw
    intro = "0.1.0rc1"
    upsert = True

    def __init__(self, name, intro, schema, index, row, **kw):
        self.name, self.intro, self._schema, self._index, self._row = name, intro, schema, index, row
        for k, v in kw.items():
            setattr(self, k, v)

    def create(self, c, version):
        s = c.create_schema(auto_id=self.autoid, enable_dynamic_field=getattr(self, "dynamic", False))
        self._schema(s, dt())
        p = c.prepare_index_params()
        self._index(p)
        kw = {"properties": self.properties} if hasattr(self, "properties") else {}
        c.create_collection(self.name, schema=s, index_params=p, **kw)

    def row(self, i, variant=0):
        rnd = random.Random(f"{self.name}/{i}/{variant}")
        row = self._row(i, variant, rnd)
        if not self.autoid:
            row = {self.pk: self.pk_value(i), **row}
        return row

    def pk_value(self, i):
        return f"k{i:05d}" if self.pk_type == "varchar" else i

    pk_type = "int64"

    def expect(self, row):
        """写入行 → 读出时应有的值（只含写入方确知的键）。"""
        out = dict(row)
        for k, v in getattr(self, "defaults", {}).items():
            # 省略的字段取默认值；nullable 且有默认值的字段写入 None 时同样取默认值（Milvus 语义）
            if k not in out or (out[k] is None and v is not None):
                out[k] = v
        for k, v in list(out.items()):
            if k in getattr(self, "tstz", ()) and v is not None:
                out[k] = {"$tstz": tstz_micros(v)}
        return out


def tstz_micros(text):
    from datetime import datetime, timezone
    t = datetime.fromisoformat(text.replace("Z", "+00:00"))
    if t.tzinfo is None:
        raise ValueError(f"timestamp without offset: {text}")
    delta = t.astimezone(timezone.utc) - datetime(1970, 1, 1, tzinfo=timezone.utc)
    return (delta.days * 86400 + delta.seconds) * 1_000_000 + delta.microseconds


def flat(field, metric="L2"):
    return lambda p: p.add_index(field, index_type="FLAT", metric_type=metric)


def s_base(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=4)
    for name, t in (("b", T.BOOL), ("i8", T.INT8), ("i16", T.INT16), ("i32", T.INT32), ("i64", T.INT64),
                    ("f", T.FLOAT), ("d", T.DOUBLE)):
        s.add_field(name, t)
    s.add_field("s", T.VARCHAR, max_length=32)
    s.add_field("j", T.JSON)


def r_base(i, var, rnd):
    i %= 1000  # 继续使用时行号从 100000 起，数值字段保持在各类型范围内
    return {"v": vec(rnd, 4), "b": (i + var) % 2 == 0, "i8": (i * 7 + var) % 127 - 60, "i16": i * 300 - 7000 + var,
            "i32": i * 70000 - 3 + var, "i64": i * 3_000_000_000 + var, "f": f32(i / 8 + var), "d": i / 3 + var,
            "s": f"s{i}-{var}", "j": {"a": i, "n": {"x": [i, "y", None, True]}, "var": var}, "dyn": i * 10 + var}


def s_vec(dim=4):
    def build(s, T):
        s.add_field("id", T.INT64, is_primary=True)
        s.add_field("v", T.FLOAT_VECTOR, dim=dim)
        s.add_field("s", T.VARCHAR, max_length=32)
    return build


def r_vec(i, var, rnd):
    return {"v": vec(rnd, 4), "s": f"s{i}-{var}"}


JSON_EDGE = [{"nest": {"a": [{"b": {"c": [1, [2, [3]]]}}]}}, {"wide": [2 ** 63 - 1, -2 ** 63, 2 ** 53 + 1]}, {"uni": "中文 ü 🚀"},
             {"esc": "q\"\\\n\t/"}, {"tiny": 1.5e-300}, {"max": 1.7976931348623157e308}, {"negz": -0.0},
             {}, [], {"": "empty key"}, {"k" * 300: 1}]


def s_json(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=4)
    s.add_field("j", T.JSON)


def s_index_ivf(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=4)
    s.add_field("s", T.VARCHAR, max_length=32)
    s.add_field("n", T.INT64)


def i_index_ivf(p):
    p.add_index("v", index_type="IVF_FLAT", metric_type="L2", params={"nlist": 4})
    p.add_index("s", index_type="INVERTED")
    p.add_index("n", index_type="INVERTED")


def i_hnsw_small(p):
    p.add_index("v", index_type="HNSW", metric_type="COSINE", params={"M": 8, "efConstruction": 64})


def i_dropped(p):
    p.add_index("v", index_type="FLAT", metric_type="IP")
    p.add_index("s", index_type="INVERTED")


def s_hnsw(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=8)


def i_hnsw(p):
    p.add_index("v", index_type="HNSW", metric_type="L2", params={"M": 16, "efConstruction": 200})


def r_hnsw(i, var, rnd):
    return {"v": [rnd.randint(-1000, 1000) / 16 for _ in range(8)]}


def s_nullable(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=4)
    s.add_field("x", T.INT64, nullable=True)
    s.add_field("dv", T.VARCHAR, max_length=8, default_value="dd")
    s.add_field("y", T.DOUBLE, nullable=True, default_value=1.5)
    s.add_field("b", T.BOOL, nullable=True)
    s.add_field("jn", T.JSON, nullable=True)


def r_nullable(i, var, rnd):
    row = {"v": vec(rnd, 4)}
    if i % 3 != 0:
        row["x"] = i + var
    if i % 2:
        row["dv"] = f"v{i % 100}"
        row["y"] = None
    if i % 4 == 1:
        row["b"] = bool(var)
    row["jn"] = None if i % 5 == 0 else {"i": i}
    return row


def s_array(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=4)
    s.add_field("ai", T.ARRAY, element_type=T.INT32, max_capacity=4)
    s.add_field("al", T.ARRAY, element_type=T.INT64, max_capacity=4)
    s.add_field("as_", T.ARRAY, element_type=T.VARCHAR, max_capacity=3, max_length=8)
    s.add_field("ad", T.ARRAY, element_type=T.DOUBLE, max_capacity=3)
    s.add_field("ab", T.ARRAY, element_type=T.BOOL, max_capacity=2)
    s.add_field("an", T.ARRAY, element_type=T.INT16, max_capacity=2, nullable=True)


def r_array(i, var, rnd):
    return {"v": vec(rnd, 4), "ai": list(range(i % 5)), "al": [2 ** 40 + i, -i], "as_": [f"a{i}", ""][: i % 3],
            "ad": [i / 4, -0.5], "ab": [bool(i % 2)], "an": None if i % 2 else [i % 1000, var]}


def s_part(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=4)


def s_pkey(key_type):
    def build(s, T):
        s.add_field("id", T.INT64, is_primary=True)
        s.add_field("v", T.FLOAT_VECTOR, dim=4)
        if key_type == "int":
            s.add_field("k", T.INT64, is_partition_key=True)
        else:
            s.add_field("k", T.VARCHAR, max_length=8, is_partition_key=True)
    return build


def r_pkey(key_type):
    # 第 0 轮之后的行都落在同一个桶，使该桶的 flush 文件数与轮数相同（状态断言按分区取最大文件数）
    def row(i, var, rnd):
        k = 3 if i >= ROWS_PER_ROUND else i
        return {"v": vec(rnd, 4), "k": k if key_type == "int" else f"k{k}"}
    return row


def s_tstz(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=4)
    s.add_field("ts", T.TIMESTAMPTZ)
    s.add_field("tn", T.TIMESTAMPTZ, nullable=True)


def r_tstz(i, var, rnd):
    return {"v": vec(rnd, 4), "ts": f"2025-0{1 + i % 9}-1{i % 10}T0{i % 10}:3{var}:00+08:00",
            "tn": None if i % 2 else f"2025-0{1 + i % 9}-01T23:59:5{i % 10}.123456Z"}


def s_text(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=4)
    s.add_field("t", T.VARCHAR, max_length=128, enable_analyzer=True, enable_match=True,
                analyzer_params={"tokenizer": "standard", "filter": ["lowercase"]})


WORDS = ["apple", "Banana", "cherry", "delta", "echo", "fox", "the", "quick", "Milvus", "rust"]


def r_text(i, var, rnd):
    return {"v": vec(rnd, 4), "t": " ".join(WORDS[(i * 3 + k + var) % len(WORDS)] for k in range(1 + i % 4))}


def s_sparse(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("d", T.FLOAT_VECTOR, dim=2)
    s.add_field("sp", T.SPARSE_FLOAT_VECTOR)


def i_sparse(p):
    p.add_index("d", index_type="FLAT", metric_type="L2")
    p.add_index("sp", index_type="SPARSE_INVERTED_INDEX", metric_type="IP")


def r_sparse(i, var, rnd):
    return {"d": vec(rnd, 2), "sp": {rnd.randint(0, 50): rnd.randint(1, 64) / 8 for _ in range(1 + i % 4)}}


def s_bm25(tokenizer):
    def build(s, T):
        from pymilvus import Function, FunctionType
        s.add_field("id", T.INT64, is_primary=True)
        s.add_field("t", T.VARCHAR, max_length=256, enable_analyzer=True, analyzer_params=tokenizer)
        s.add_field("sp", T.SPARSE_FLOAT_VECTOR)
        s.add_function(Function(name="bm", function_type=FunctionType.BM25, input_field_names=["t"],
                                output_field_names=["sp"]))
    return build


def i_bm25(p):
    p.add_index("sp", index_type="SPARSE_INVERTED_INDEX", metric_type="BM25")


ZH = ["向量数据库", "米尔维斯", "全文检索", "中文分词", "高效", "存储", "查询", "我们", "使用", "测试"]


def r_bm25(i, var, rnd):
    return {"t": " ".join(WORDS[(i * 7 + k + var) % len(WORDS)] for k in range(2 + i % 5))}


def r_jieba(i, var, rnd):
    return {"t": "".join(ZH[(i * 3 + k + var) % len(ZH)] for k in range(2 + i % 4))}


def s_multivec(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v1", T.FLOAT_VECTOR, dim=4)
    s.add_field("v2", T.FLOAT_VECTOR, dim=3)


def i_multivec(p):
    p.add_index("v1", index_type="FLAT", metric_type="L2")
    p.add_index("v2", index_type="FLAT", metric_type="COSINE")


def r_multivec(i, var, rnd):
    return {"v1": vec(rnd, 4), "v2": vec(rnd, 3)}


def r_private(i, var, rnd):
    return {"v": vec(rnd, 4), "j": {"$serde_json::private::Number": str(i), "k": var}}


def s_geometry(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=4)
    s.add_field("g", T.GEOMETRY, nullable=True)


def r_geometry(i, var, rnd):
    shapes = [f"POINT ({i % 7} {var + 1})", None, f"POLYGON (({i} 0, {i + 4} 0, {i + 4} 4, {i} 4, {i} 0))",
              f"point({-i} {i}.5)"]
    return {"v": vec(rnd, 4), "g": shapes[i % 4]}


def s_nullvec(s, T):
    s.add_field("id", T.INT64, is_primary=True)
    s.add_field("v", T.FLOAT_VECTOR, dim=4, nullable=True)


def r_nullvec(i, var, rnd):
    return {"v": None if i % 3 == 1 else vec(rnd, 4)}


def r_json_edge(i, var, rnd):
    return {"v": vec(rnd, 4), "j": JSON_EDGE[(i + var) % len(JSON_EDGE)]}


COLLECTIONS = [
    Spec("base", "0.1.0rc1", s_base, flat("v"), r_base, dynamic=True),
    Spec("autoid", "0.1.0rc1", s_vec(), flat("v", "IP"), r_vec, autoid=True, upsert=False),
    Spec("varchar_pk", "0.1.0rc1", lambda s, T: (s.add_field("id", T.VARCHAR, max_length=16, is_primary=True),
                                                  s.add_field("v", T.FLOAT_VECTOR, dim=4),
                                                  s.add_field("s", T.VARCHAR, max_length=32)),
         flat("v", "COSINE"), r_vec, pk_type="varchar"),
    Spec("autoindex", "0.1.0rc1", s_vec(), lambda p: p.add_index("v", index_type="AUTOINDEX", metric_type="L2"),
         r_vec),
    Spec("json_edge", "0.1.0rc1", s_json, flat("v"), r_json_edge),
    Spec("big", "0.1.0rc1", s_part, flat("v"), lambda i, var, rnd: {"v": vec(rnd, 4)}, kind="big"),
    Spec("mass", "0.1.0rc1", s_part, flat("v"), lambda i, var, rnd: {"v": vec(rnd, 4)}, kind="mass"),
    Spec("idx_ivf", "0.1.0rc3", s_index_ivf, i_index_ivf, lambda i, var, rnd: {"v": vec(rnd, 4), "s": f"s{i % 3}",
                                                                                "n": i * 5 + var}),
    Spec("idx_hnsw_small", "0.1.0rc3", s_vec(), i_hnsw_small, r_vec),
    Spec("dropped_index", "0.1.0rc3", s_vec(), i_dropped, r_vec, drop_index="s_idx"),
    Spec("hnsw", "0.1.0rc3", s_hnsw, i_hnsw, r_hnsw, kind="hnsw"),
    Spec("nullable", "0.2.0rc1", s_nullable, flat("v"), r_nullable,
         defaults={"x": None, "dv": "dd", "y": 1.5, "b": None}),
    Spec("array", "0.2.0rc1", s_array, flat("v"), r_array),
    Spec("partitions", "0.3.0rc1", s_part, flat("v"), lambda i, var, rnd: {"v": vec(rnd, 4)},
         partitions=("p1",)),
    Spec("pkey_int", "0.3.0rc1", s_pkey("int"), flat("v"), r_pkey("int")),
    Spec("pkey_str", "0.3.0rc1", s_pkey("str"), flat("v"), r_pkey("str")),
    Spec("d2", "0.4.0rc1", s_vec(), flat("v"), r_vec, db="db2", aliases=("al_d2",)),
    Spec("tstz", "0.4.0rc1", s_tstz, flat("v"), r_tstz, tstz=("ts", "tn"), properties={"timezone": "Asia/Shanghai"}),
    Spec("renamed", "0.4.0rc1", s_vec(), flat("v"), r_vec, rename_from="renamed_src", aliases=("al_renamed",)),
    Spec("truncated", "0.4.0rc1", s_vec(), flat("v"), r_vec, truncate=True),
    Spec("props", "0.4.0rc1", s_vec(), flat("v"), r_vec, alter={"mlr.upgrade": "1", "timezone": "UTC"}),
    Spec("text", "0.5.0rc1", s_text, flat("v"), r_text),
    Spec("sparse", "0.5.0rc1", s_sparse, i_sparse, r_sparse),
    Spec("bm25", "0.5.0rc1", s_bm25({"tokenizer": "standard", "filter": ["lowercase"]}), i_bm25, r_bm25,
         generated=("sp",)),
    Spec("multivec", "0.5.0rc1", s_multivec, i_multivec, r_multivec),
    Spec("json_private_key", "0.5.0rc1", s_json, flat("v"), r_private),
    Spec("geometry", "0.6.0rc1", s_geometry, flat("v"), r_geometry),
    Spec("jieba", "0.7.0rc1", s_bm25({"tokenizer": "jieba"}), i_bm25, r_jieba, generated=("sp",)),
    Spec("nullvec", "0.7.0rc1", s_nullvec, flat("v"), r_nullvec),
]
SPECS = {(s.db, s.name): s for s in COLLECTIONS}
DB_PROPS = {"db2": {"mlr.upgrade": "db"}}
DROPPED = ("gone", "0.4.0rc1", "al_gone")   # 建别名后删除集合：别名随之消失


def specs_for(version):
    return [s for s in COLLECTIONS if at_least(version, s.intro)]


def kind_for(spec, version, state):
    """该集合在该状态目录中的写入方式；None 表示不放在这个目录。"""
    if spec.kind == "mass" and at_least(version, RECLAIMS):
        return None
    if spec.kind in ("hnsw", "mass"):
        return spec.kind if state == "flushed" else None
    if spec.kind == "big":
        early = not at_least(version, AUTO_FLUSH_ROWS_UNTIL)
        return "big" if state == ("compacted" if early else "flushed") else None
    return state


# ---------------------------------------------------------------- 通用

def client(path):
    from pymilvus import MilvusClient
    return MilvusClient(str(path), dedicated=True)


def release(c, path):
    from milvus_lite.server_manager import server_manager_instance as m
    c.close()
    m.release_server(str(path))


def use(c, db, version):
    if at_least(version, CAPS["databases"]):
        c.use_database(db)


def dump(path, data):
    data[END] = True
    tmp = Path(str(path) + ".tmp")
    tmp.write_text(json.dumps(data, sort_keys=True, ensure_ascii=False, default=repr))
    os.replace(tmp, path)


def collection_root(db_path, spec):
    return Path(db_path) / ("collections" if spec.db == "default" else f"databases/{spec.db}/collections") / spec.name


def most_data_files(db_path, spec):
    manifest = json.loads((collection_root(db_path, spec) / "manifest.json").read_text())
    return max((len(p["data_files"]) for p in manifest["partitions"].values()), default=0)


def graph_files(db_path, spec):
    root = collection_root(db_path, spec)
    return sorted(str(p.relative_to(root)) for p in root.glob("partitions/*/indexes/*.hnsw.mlrs"))


def wait_for(cond, what, timeout=300):
    deadline = time.monotonic() + timeout
    while True:
        value = cond()
        if value:
            return value
        if time.monotonic() > deadline:
            raise SystemExit(f"timed out waiting for {what}")
        time.sleep(0.25)


# ---------------------------------------------------------------- 写入

def insert(c, spec, rows, partition=None):
    kw = {"partition_name": partition} if partition else {}
    res = c.insert(spec.name, rows, **kw)
    if spec.autoid:
        ids = list(res["ids"])
        if len(ids) != len(rows):
            raise SystemExit(f"{spec.name}: insert returned {len(ids)} ids for {len(rows)} rows")
        return [{spec.pk: pk, **row} for pk, row in zip(ids, rows)]
    return rows


def write_rounds(c, spec, state, model, plan, db_path):
    parts = [None, *getattr(spec, "partitions", ())]
    rounds = ROUNDS[state]
    for r in range(rounds):
        for n in range(ROWS_PER_ROUND):
            i = r * ROWS_PER_ROUND + n
            part = parts[i % len(parts)]
            for row in insert(c, spec, [spec.row(i)], part):
                model[row[spec.pk]] = spec.expect(row)
        if r == 1:
            pks = sorted(model, key=str)
            if spec.upsert:
                target = spec.pk_value(0)
                part = parts[0]
                row = spec.row(0, variant=1)
                c.upsert(spec.name, [row], **({"partition_name": part} if part else {}))
                model[target] = spec.expect(row)
            victim = pks[1]
            c.delete(spec.name, ids=[victim])
            del model[victim]
        if not (state == "wal" and r == rounds - 1):
            c.flush(spec.name)
    plan["flushes"] = rounds if state != "wal" else rounds - 1
    if state == "compacted":
        # 合并在后台异步进行，关闭时不等待；关闭前等到合并确实发生
        wait_for(lambda: most_data_files(db_path, spec) < plan["flushes"], f"{spec.name} compaction", timeout=180)


def data_file_rows(db_path, spec):
    """数据文件名为 data_<起始 _seq>_<结束 _seq>；只插入、不删除的集合中区间长度即行数。"""
    manifest = Path(db_path) / "collections" / spec.name / "manifest.json"
    if not manifest.exists():
        return {}
    out = {}
    for part in json.loads(manifest.read_text())["partitions"].values():
        for f in part["data_files"]:
            m = re.fullmatch(r"data/data_(\d+)_(\d+)\.parquet", f)
            if m is None:
                raise SystemExit(f"{spec.name}: unexpected data file name {f}")
            out[f] = int(m.group(2)) - int(m.group(1)) + 1
    return out


def write_big(c, spec, version, model, db_path, plan):
    def insert_rows(start, stop):
        for lo in range(start, stop, 5000):
            rows = [spec.row(i) for i in range(lo, lo + 5000)]
            c.insert(spec.name, rows)
            model.update((r["id"], spec.expect(r)) for r in rows)

    if at_least(version, AUTO_FLUSH_ROWS_UNTIL):
        insert_rows(0, BIG_ROWS)
        c.flush(spec.name)
    else:
        # 此前按 1 万行自动 flush，超过 65536 行的文件只能由后台合并形成，合并时机不定：
        # 持续写入直到合并出这样的文件，行数随时机变化，预期内容按实际写入记录。
        written = 0
        while True:
            insert_rows(written, written + 10000)
            written += 10000
            if written >= BIG_ROWS:
                deadline = time.monotonic() + 20
                while time.monotonic() < deadline and max(data_file_rows(db_path, spec).values(), default=0) <= 65536:
                    time.sleep(0.5)
                if max(data_file_rows(db_path, spec).values(), default=0) > 65536:
                    break
            if written >= BIG_LIMIT:
                raise SystemExit(f"{spec.name}: no data file above 65536 rows after {written} rows")
    plan["rows_written"] = len(model)


def write_mass(c, spec, model):
    """一个数据文件，随后删除其中大部分行并提交删除；旧版本不回收，留给新版本。"""
    rows = [spec.row(i) for i in range(MASS_ROWS)]
    c.insert(spec.name, rows)
    c.flush(spec.name)
    c.delete(spec.name, ids=[r["id"] for r in rows if r["id"] % MASS_KEEP])
    c.flush(spec.name)
    model.update((r["id"], spec.expect(r)) for r in rows if r["id"] % MASS_KEEP == 0)


def write_hnsw(c, spec, version, model, db_path, plan):
    c.load_collection(spec.name)
    for start in range(0, HNSW_ROWS, 4000):
        rows = [spec.row(i) for i in range(start, start + 4000)]
        c.insert(spec.name, rows)
        model.update((r["id"], spec.expect(r)) for r in rows)
    if at_least(version, AUTO_FLUSH_ROWS_UNTIL):
        c.flush(spec.name)
    if at_least(version, GRAPH_VERSION):
        # flush 后不会等图建好；关闭前等图文件出现
        plan["graph_files"] = wait_for(lambda: graph_files(db_path, spec), f"{spec.name} graph file")


def write(args):
    version, state, path = args.version, args.state, Path(args.db)
    c = client(path)
    out = {"version": version, "state": state, "collections": {}, "aliases": {}, "databases": ["default"]}
    for db, props in DB_PROPS.items():
        if any(s.db == db for s in specs_for(version)):
            c.create_database(db)
            c.alter_database_properties(db, props)
            out["databases"].append(db)
    for spec in specs_for(version):
        kind = kind_for(spec, version, state)
        if kind is None:
            continue
        use(c, spec.db, version)
        model, plan = {}, {"kind": kind, "db": spec.db}
        source = getattr(spec, "rename_from", spec.name)
        if source != spec.name:
            renamed = Spec(source, spec.intro, spec._schema, spec._index, spec._row)
            renamed.create(c, version)
            for alias in getattr(spec, "aliases", ()):
                c.create_alias(source, alias)
            c.rename_collection(source, spec.name)
        else:
            spec.create(c, version)
            for alias in getattr(spec, "aliases", ()):
                c.create_alias(spec.name, alias)
        for part in getattr(spec, "partitions", ()):
            c.create_partition(spec.name, part)
        if getattr(spec, "truncate", False):
            c.insert(spec.name, [spec.row(i) for i in range(900, 903)])
            c.flush(spec.name)
            c.truncate_collection(spec.name)
        if hasattr(spec, "drop_index"):
            c.release_collection(spec.name)
            c.drop_index(spec.name, spec.drop_index)
        if hasattr(spec, "alter"):
            c.alter_collection_properties(spec.name, spec.alter)
        if spec.name == "partitions":
            # 删除分区后再写入：p_drop 中已 flush 的数据随分区删除
            c.create_partition(spec.name, "p_drop")
            c.insert(spec.name, [spec.row(i) for i in range(800, 803)], partition_name="p_drop")
            c.flush(spec.name)
            c.release_collection(spec.name)
            c.drop_partition(spec.name, "p_drop")
        if kind == "big":
            write_big(c, spec, version, model, path, plan)
        elif kind == "mass":
            write_mass(c, spec, model)
        elif kind == "hnsw":
            write_hnsw(c, spec, version, model, path, plan)
        else:
            write_rounds(c, spec, state, model, plan, path)
        key = f"{spec.db}/{spec.name}"
        out["collections"][key] = {"plan": plan, "count": len(model), "pk": spec.pk,
                                   "partitions": sorted(["_default", *getattr(spec, "partitions", ())]),
                                   "rows": [model[k] for k in sorted(model, key=str)]}
        out["aliases"][key] = sorted(getattr(spec, "aliases", ()))
    if at_least(version, DROPPED[1]):
        use(c, "default", version)
        gone = Spec(DROPPED[0], DROPPED[1], s_vec(), flat("v"), r_vec)
        gone.create(c, version)
        c.create_alias(gone.name, DROPPED[2])
        c.drop_collection(gone.name)
    dump(args.out, out)
    if state == "wal":
        os._exit(0)
    release(c, path)


# ---------------------------------------------------------------- 读取

def canon(value):
    """比较用的规范形式：浮点按 double 十六进制（逐位），字典键排序，字典的键统一为字符串。"""
    if isinstance(value, bool) or value is None or isinstance(value, str):
        return value
    if isinstance(value, int):
        return value
    if isinstance(value, float):
        return {"$f": value.hex()}
    if isinstance(value, dict):
        return {str(k): canon(v) for k, v in sorted(value.items(), key=lambda kv: str(kv[0]))}
    if isinstance(value, (list, tuple)):
        return [canon(v) for v in value]
    if isinstance(value, bytes):
        return {"$b": value.hex()}
    if hasattr(value, "tolist"):
        return canon(value.tolist())
    return {"$repr": repr(value)}


def fields_of(desc):
    return {f["name"]: f for f in desc["fields"]}


def vector_fields(desc):
    from pymilvus import DataType
    dense = {DataType.FLOAT_VECTOR}
    return [(f["name"], "sparse" if f["type"] == DataType.SPARSE_FLOAT_VECTOR else "dense", f)
            for f in desc["fields"] if f["type"] in dense or f["type"] == DataType.SPARSE_FLOAT_VECTOR]


def fetch_rows(c, name, pk, count):
    if count <= QUERY_LIMIT:
        return c.query(name, filter="", output_fields=["*"], limit=QUERY_LIMIT)
    rows, lo = [], -1
    while len(rows) < count:
        if lo > 10 ** 7:
            raise SystemExit(f"{name}: collected {len(rows)} of {count} rows")
        rows += c.query(name, filter=f"{pk} > {lo} and {pk} <= {lo + 10000}", output_fields=["*"], limit=QUERY_LIMIT)
        lo += 10000
    return rows


def hits(result):
    return [[[h["id"], float(h["distance"]).hex()] for h in q] for q in result]


def search_probes(c, name, desc, indexes, count):
    out = {}
    if count == 0:
        return out
    generated = {f for fn in desc.get("functions", []) for f in fn.get("output_field_names", [])}
    for field, kind, info in vector_fields(desc):
        metric = indexes.get(field, {}).get("metric_type")
        if metric is None:
            raise SystemExit(f"{name}.{field}: no vector index")
        rnd = random.Random(f"query/{name}/{field}")
        limit = min(count, 50)
        params = {"metric_type": metric}
        if field in generated:
            data = ["apple quick fox", "Milvus rust delta", "向量数据库 查询"]
        elif kind == "sparse":
            data = [{rnd.randint(0, 50): 1.0 + k for k in range(3)} for _ in range(3)]
        else:
            data = [vec(rnd, info["params"]["dim"]) for _ in range(3)]
        out[field] = hits(c.search(name, data=data, anns_field=field, limit=limit, search_params=params))
    return out


def filter_probes(c, name, desc, pk):
    from pymilvus import DataType
    out = {}
    for f in desc["fields"]:
        params = f.get("params", {})
        expr = None
        if f["type"] == DataType.VARCHAR and str(params.get("enable_match", "")).lower() == "true":
            expr = f"text_match({f['name']}, 'apple fox')"
        elif f["type"] == DataType.GEOMETRY:
            expr = f"ST_INTERSECTS({f['name']}, 'POLYGON ((0 0, 6 0, 6 6, 0 6, 0 0))')"
        elif f["type"] == DataType.TIMESTAMPTZ:
            expr = f"{f['name']} > ISO '2025-04-01T00:00:00Z'"
        if expr:
            out[f["name"]] = sorted(r[pk] for r in c.query(name, filter=expr, output_fields=[pk], limit=QUERY_LIMIT))
    return out


def graph_digest(c, name, ef):
    rnd = random.Random("graph-queries")
    data = [[rnd.randint(-1000, 1000) / 16 for _ in range(8)] for _ in range(100)]
    params = {"metric_type": "L2"}
    if ef is not None:
        params["params"] = {"ef": ef}
    return hits(c.search(name, data=data, anns_field="v", limit=10, search_params=params))


def digest(value):
    return hashlib.sha256(json.dumps(value).encode()).hexdigest()


def graph_probe(c, name, mode):
    """FLAT 摘要（默认 ef，800 × ef 大于行数）与图路径摘要（ef=12）。"""
    flat_hits = graph_digest(c, name, None)
    if mode == "wait-graph":
        graph_hits = wait_for(lambda: (lambda g: g if digest(g) != digest(flat_hits) else None)(
            graph_digest(c, name, GRAPH_EF)), f"{name} graph search")
    else:
        graph_hits = graph_digest(c, name, GRAPH_EF)
        if digest(graph_hits) != digest(flat_hits):
            raise SystemExit(f"{name}: executor without graph search returned non-FLAT results")
    recall = sum(len({h[0] for h in g} & {h[0] for h in f}) for g, f in zip(graph_hits, flat_hits)) / 1000
    return {"flat": digest(flat_hits), "graph": digest(graph_hits), "graph_hits": graph_hits, "recall": recall}


def describe_indexes(c, name):
    return {i: c.describe_index(name, i) for i in sorted(c.list_indexes(name))}


def read(args):
    caps_version, path = args.caps, Path(args.db)
    c = client(path)
    out = {"caps": caps_version, "collections": {}}
    dbs = ["default"]
    if at_least(caps_version, CAPS["databases"]):
        dbs = sorted(c.list_databases())
        out["databases"] = dbs
        out["database_props"] = {db: c.describe_database(db) for db in dbs}
    for db in dbs:
        use(c, db, caps_version)
        if at_least(caps_version, CAPS["aliases"]):
            out.setdefault("all_aliases", {})[db] = sorted(c.list_aliases()["aliases"])
        for name in sorted(c.list_collections()):
            key = f"{db}/{name}"
            desc = c.describe_collection(name)
            pk = next(f["name"] for f in desc["fields"] if f.get("is_primary"))
            entry = {"describe": desc, "indexes": describe_indexes(c, name)}
            if at_least(caps_version, CAPS["aliases"]):
                entry["aliases"] = sorted(c.list_aliases(name)["aliases"])
            if at_least(caps_version, CAPS["list_partitions"]):
                entry["partitions"] = sorted(c.list_partitions(name))
            c.load_collection(name)
            if args.reclaimed and key == "default/mass":
                # 回收在打开后由后台执行：等旧文件被替换，再读回收后的内容
                wait_for(lambda: max(data_file_rows(path, SPECS[("default", "mass")]).values()) < MASS_ROWS,
                         f"{name} reclaim")
            count = c.query(name, filter="", output_fields=["count(*)"])[0]["count(*)"]
            rows = sorted(fetch_rows(c, name, pk, count), key=lambda r: (str(type(r[pk])), r[pk]))
            if len(rows) != count:
                raise SystemExit(f"{key}: query returned {len(rows)} rows, count(*) is {count}")
            entry.update(count=count, pk=pk, rows=[canon(dict(r)) for r in rows])
            metrics = {i: v.get("metric_type") for i, v in
                       ((v.get("field_name", i), v) for i, v in entry["indexes"].items())}
            entry["search"] = search_probes(c, name, desc, {f: {"metric_type": m} for f, m in metrics.items()}, count)
            entry["filters"] = filter_probes(c, name, desc, pk)
            if name == "hnsw" and args.graph != "none":
                entry["graph"] = graph_probe(c, name, args.graph)
            entry["describe"] = canon(desc)
            entry["indexes"] = canon(entry["indexes"])
            out["collections"][key] = entry
    out["describe_database"] = canon(out.get("database_props"))
    out.pop("database_props", None)
    dump(args.out, out)
    release(c, path)


# ---------------------------------------------------------------- 继续使用

def continue_(args):
    """新版本在旧目录上继续写入：每个集合插入、upsert、删除，四轮 flush 以触发合并。"""
    version, path = args.version, Path(args.db)
    c = client(path)
    delta = {}
    for spec in specs_for(version):
        key = f"{spec.db}/{spec.name}"
        if key not in args.present:
            continue
        use(c, spec.db, VERSIONS[-1])  # 继续使用的是新版本，数据库接口总是可用
        c.load_collection(spec.name)
        existing = sorted((r[spec.pk] for r in c.query(spec.name, filter="", output_fields=[spec.pk],
                                                         limit=QUERY_LIMIT)), key=str)
        upserted, deleted, inserted = {}, [], {}
        parts = [None, *getattr(spec, "partitions", ())]
        for r in range(4):
            for n in range(3):
                i = 100000 + r * 3 + n
                part = parts[i % len(parts)]
                for row in insert(c, spec, [spec.row(i)], part):
                    inserted[str(row[spec.pk])] = spec.expect(row)
            if r == 0 and existing:
                if spec.upsert:
                    target = existing[0]
                    i = target if spec.pk_type == "int64" else int(str(target)[1:])
                    row = spec.row(i, variant=7)
                    c.upsert(spec.name, [row], **({"partition_name": parts[0]} if parts[0] else {}))
                    upserted[str(target)] = spec.expect(row)
                victim = existing[-1]
                c.delete(spec.name, ids=[victim])
                deleted.append(str(victim))
            c.flush(spec.name)
        delta[key] = {"inserted": inserted, "upserted": upserted, "deleted": deleted}
    dump(args.out, {"delta": delta})
    release(c, path)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="cmd", required=True)
    w = sub.add_parser("write")
    w.add_argument("--version", required=True, choices=VERSIONS)
    w.add_argument("--state", required=True, choices=STATES)
    r = sub.add_parser("read")
    r.add_argument("--caps", required=True)
    r.add_argument("--graph", choices=("none", "expect-flat", "wait-graph"), default="none")
    r.add_argument("--reclaimed", action="store_true")
    k = sub.add_parser("continue")
    k.add_argument("--version", required=True, choices=VERSIONS)
    k.add_argument("--present", nargs="*", default=[])
    for p in (w, r, k):
        p.add_argument("--db", required=True)
        p.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    {"write": write, "read": read, "continue": continue_}[args.cmd](args)


if __name__ == "__main__":
    sys.exit(main())
