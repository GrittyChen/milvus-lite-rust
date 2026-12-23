"""Selected high-signal upstream compatibility scenarios (ORM, concurrency, high-dim, wide schema, deep JSON, BM25+Dense hybrid).

精选复制自 milvus-lite b9de7db 的 tests/compatibility/{test_milvus_misc,test_milvus_advanced,test_milvus_final}.py，
Apache-2.0 许可。改动仅限于测试基础设施与并发线程安全卫生：
- server fixture 换成本包的 ServerManager 启停服务；
- client fixture 在 finally 中清理集合并显式调用 c.close()；
- TestConcurrentCollectionOps 与 TestConcurrency 中各线程各自使用独立 RNG，且先全部 join 再断言无存活线程；
- TestORMAPI 保留上游 test_milvus_misc.py 的 dim=8 与 seed=66，并在 finally 中清理集合与断开连接。
"""

from __future__ import annotations

import os
import shutil
import tempfile
import threading

import numpy as np
import pytest
from pymilvus import DataType as MilvusDataType, MilvusClient

from milvus_lite.server_manager import ServerManager

DIM = 16
SEED = 55


@pytest.fixture(scope="module")
def server():
    data_dir = tempfile.mkdtemp(prefix="selected_compat_")
    manager = ServerManager()
    uri = manager.start_and_get_uri(os.path.join(data_dir, "selected.db"))
    assert uri is not None, "failed to start the in-process server"
    try:
        yield int(uri.rsplit(":", 1)[1]), data_dir
    finally:
        try:
            manager.release_all()
        finally:
            shutil.rmtree(data_dir, ignore_errors=True)


@pytest.fixture
def client(server):
    port, _ = server
    c = MilvusClient(uri=f"http://127.0.0.1:{port}")
    try:
        yield c
    finally:
        try:
            for name in c.list_collections():
                c.drop_collection(name)
        finally:
            c.close()


def rvecs(n: int, dim: int = DIM, seed: int = SEED) -> list[list[float]]:
    return np.random.default_rng(seed).standard_normal((n, dim)).astype(np.float32).tolist()


# ── From test_milvus_misc.py ─────────────────────────────────────────

class TestORMAPI:

    def test_orm_connect_and_crud(self, server):
        """Full CRUD using pymilvus ORM API (connections + Collection)"""
        from pymilvus import (
            Collection,
            CollectionSchema,
            DataType,
            FieldSchema,
            connections,
            utility,
        )

        port, _ = server
        alias = f"test_orm_{port}"
        dim = 8

        connections.connect(alias=alias, host="127.0.0.1", port=port)
        try:
            fields = [
                FieldSchema("pk", DataType.INT64, is_primary=True),
                FieldSchema("vec", DataType.FLOAT_VECTOR, dim=dim),
                FieldSchema("tag", DataType.VARCHAR, max_length=64),
            ]
            schema = CollectionSchema(fields, description="ORM test")

            if utility.has_collection("orm_test", using=alias):
                utility.drop_collection("orm_test", using=alias)

            col = Collection("orm_test", schema=schema, using=alias)

            rng = np.random.default_rng(66)
            vecs = rng.standard_normal((10, dim)).astype(np.float32).tolist()
            data = [
                list(range(10)),
                vecs,
                [f"t{i}" for i in range(10)],
            ]
            col.insert(data)

            col.create_index(
                "vec",
                {
                    "index_type": "HNSW",
                    "metric_type": "COSINE",
                    "params": {"M": 16, "efConstruction": 64},
                },
            )
            col.load()

            results = col.search(
                data=[vecs[0]],
                anns_field="vec",
                param={"metric_type": "COSINE"},
                limit=3,
                output_fields=["pk", "tag"],
            )
            assert len(results[0]) == 3
            assert results[0][0].entity.get("pk") == 0

            rows = col.query(expr="pk < 5", output_fields=["pk", "tag"])
            assert len(rows) == 5

            col.delete(expr="pk in [0, 1]")

            rows = col.query(expr="pk >= 0", output_fields=["pk"])
            assert len(rows) == 8

            col.drop()
            assert not utility.has_collection("orm_test", using=alias)
        finally:
            try:
                if utility.has_collection("orm_test", using=alias):
                    utility.drop_collection("orm_test", using=alias)
            finally:
                connections.disconnect(alias)


class TestConcurrentCollectionOps:

    def test_concurrent_create_drop(self, client: MilvusClient):
        """Multi-threaded concurrent creation of different collections"""
        errors = []

        def create_col(name, idx):
            try:
                client.create_collection(name, dimension=DIM)
                assert client.has_collection(name)
                vecs = rvecs(2, seed=SEED + idx)
                client.insert(name, [{"id": i, "vector": vecs[i]} for i in range(2)])
            except Exception as e:
                errors.append(f"{name}: {e}")

        threads = [
            threading.Thread(target=create_col, args=(f"cc_{i}", i))
            for i in range(10)
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=30)
        alive = [t.name for t in threads if t.is_alive()]
        assert not alive, f"concurrent create_col threads timed out: {alive}"

        assert errors == [], f"Errors: {errors}"
        names = client.list_collections()
        for i in range(10):
            assert f"cc_{i}" in names


class TestDeepJsonNesting:

    def test_deep_nested_json_read(self, client: MilvusClient):
        """Deep nested JSON read"""
        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.INT64, is_primary=True)
        schema.add_field("vec", MilvusDataType.FLOAT_VECTOR, dim=DIM)
        schema.add_field("data", MilvusDataType.JSON)

        client.create_collection("deep_json", schema=schema)
        vecs = rvecs(1)
        nested = {
            "level1": {
                "level2": {
                    "level3": {"value": 42, "tags": ["a", "b"]}
                }
            },
            "flat": "hello",
        }
        client.insert("deep_json", [{"pk": 1, "vec": vecs[0], "data": nested}])

        got = client.get("deep_json", ids=[1])
        assert got[0]["data"]["level1"]["level2"]["level3"]["value"] == 42
        assert got[0]["data"]["flat"] == "hello"

    def test_json_nested_filter(self, client: MilvusClient):
        """JSON nested field filter"""
        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.INT64, is_primary=True)
        schema.add_field("vec", MilvusDataType.FLOAT_VECTOR, dim=DIM)
        schema.add_field("info", MilvusDataType.JSON)

        client.create_collection("json_nest_f", schema=schema)
        vecs = rvecs(3)
        client.insert("json_nest_f", [
            {"pk": 0, "vec": vecs[0], "info": {"a": {"b": 1}}},
            {"pk": 1, "vec": vecs[1], "info": {"a": {"b": 5}}},
            {"pk": 2, "vec": vecs[2], "info": {"a": {"b": 10}}},
        ])

        r = client.query("json_nest_f", filter='info["a"]["b"] >= 5',
                         output_fields=["pk", "info"])
        pks = sorted([x["pk"] for x in r])
        assert pks == [1, 2]


class TestNegativePK:

    def test_negative_int64_pk(self, client: MilvusClient):
        """Negative number as INT64 primary key"""
        client.create_collection("neg_pk", dimension=DIM)
        vecs = rvecs(3)
        client.insert("neg_pk", [
            {"id": -100, "vector": vecs[0]},
            {"id": 0, "vector": vecs[1]},
            {"id": 100, "vector": vecs[2]},
        ])

        got = client.get("neg_pk", ids=[-100, 0, 100])
        assert len(got) == 3

        client.delete("neg_pk", ids=[-100])
        got = client.get("neg_pk", ids=[-100])
        assert len(got) == 0


# ── From test_milvus_advanced.py ─────────────────────────────────────

class TestHighDimension:

    def test_768d_vectors(self, client: MilvusClient):
        """768-dimensional vectors (common sentence-transformer dimension)"""
        dim = 768
        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.INT64, is_primary=True)
        schema.add_field("vec", MilvusDataType.FLOAT_VECTOR, dim=dim)

        idx = client.prepare_index_params()
        idx.add_index(field_name="vec", index_type="HNSW", metric_type="COSINE",
                      params={"M": 16, "efConstruction": 64})
        client.create_collection("high_dim", schema=schema, index_params=idx)

        rng = np.random.default_rng(SEED)
        n = 100
        vecs = rng.standard_normal((n, dim)).astype(np.float32)
        client.insert("high_dim", [{"pk": i, "vec": vecs[i].tolist()} for i in range(n)])
        client.load_collection("high_dim")

        results = client.search("high_dim", data=vecs[0:1].tolist(), limit=5,
                                output_fields=["pk"])
        assert results[0][0]["entity"]["pk"] == 0


class TestManyFields:

    def test_20_field_schema(self, client: MilvusClient):
        """Collection with 20 fields"""
        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.INT64, is_primary=True)
        schema.add_field("vec", MilvusDataType.FLOAT_VECTOR, dim=DIM)
        for i in range(18):
            schema.add_field(f"f{i}", MilvusDataType.VARCHAR, max_length=64, nullable=True)

        client.create_collection("many_fields", schema=schema)
        vecs = rvecs(3)
        records = []
        for r in range(3):
            rec = {"pk": r, "vec": vecs[r]}
            for i in range(18):
                rec[f"f{i}"] = f"val_{r}_{i}"
            records.append(rec)

        client.insert("many_fields", records)
        got = client.get("many_fields", ids=[1])
        assert got[0]["f0"] == "val_1_0"
        assert got[0]["f17"] == "val_1_17"


class TestConcurrency:

    def test_concurrent_insert_and_search(self, client: MilvusClient):
        """Multi-threaded concurrent insert and search"""
        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.INT64, is_primary=True)
        schema.add_field("vec", MilvusDataType.FLOAT_VECTOR, dim=DIM)

        idx = client.prepare_index_params()
        idx.add_index(field_name="vec", index_type="HNSW", metric_type="L2",
                      params={"M": 16, "efConstruction": 64})
        client.create_collection("concurrent", schema=schema, index_params=idx)

        init_rng = np.random.default_rng(SEED)
        init_vecs = init_rng.standard_normal((50, DIM)).astype(np.float32)
        client.insert("concurrent", [
            {"pk": i, "vec": init_vecs[i].tolist()} for i in range(50)
        ])
        client.load_collection("concurrent")

        errors = []

        def inserter():
            thread_rng = np.random.default_rng(SEED + 1)
            try:
                for batch in range(5):
                    base = 1000 + batch * 10
                    v = thread_rng.standard_normal((10, DIM)).astype(np.float32)
                    client.insert("concurrent", [
                        {"pk": base + j, "vec": v[j].tolist()} for j in range(10)
                    ])
            except Exception as e:
                errors.append(f"insert: {e}")

        def searcher(offset):
            thread_rng = np.random.default_rng(SEED + offset)
            try:
                for _ in range(10):
                    q = thread_rng.standard_normal((1, DIM)).astype(np.float32).tolist()
                    r = client.search("concurrent", data=q, limit=5,
                                      output_fields=["pk"])
                    assert len(r[0]) > 0
            except Exception as e:
                errors.append(f"search: {e}")

        threads = [
            threading.Thread(target=inserter),
            threading.Thread(target=searcher, args=(2,)),
            threading.Thread(target=searcher, args=(3,)),
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=30)
        alive = [t.name for t in threads if t.is_alive()]
        assert not alive, f"concurrent insert/search threads timed out: {alive}"

        assert errors == [], f"Concurrent errors: {errors}"


class TestEmptyInsert:

    def test_insert_empty_list(self, client: MilvusClient):
        """insert empty list should not raise error, insert_count=0"""
        client.create_collection("empty_ins", dimension=DIM)
        res = client.insert("empty_ins", [])
        assert res["insert_count"] == 0


class TestLargeValues:

    def test_large_varchar(self, client: MilvusClient):
        """Long VARCHAR value"""
        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.INT64, is_primary=True)
        schema.add_field("vec", MilvusDataType.FLOAT_VECTOR, dim=DIM)
        schema.add_field("text", MilvusDataType.VARCHAR, max_length=65535)

        client.create_collection("large_str", schema=schema)
        big_text = "x" * 10000
        vecs = rvecs(1)
        client.insert("large_str", [{"pk": 1, "vec": vecs[0], "text": big_text}])

        got = client.get("large_str", ids=[1])
        assert len(got[0]["text"]) == 10000

    def test_large_json(self, client: MilvusClient):
        """Large JSON object"""
        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.INT64, is_primary=True)
        schema.add_field("vec", MilvusDataType.FLOAT_VECTOR, dim=DIM)
        schema.add_field("data", MilvusDataType.JSON)

        client.create_collection("large_json", schema=schema)
        big_json = {f"key_{i}": f"value_{i}" * 10 for i in range(100)}
        vecs = rvecs(1)
        client.insert("large_json", [{"pk": 1, "vec": vecs[0], "data": big_json}])

        got = client.get("large_json", ids=[1])
        assert got[0]["data"]["key_0"] == "value_0" * 10
        assert len(got[0]["data"]) == 100


class TestSchemaRecreate:

    def test_drop_and_recreate_different_schema(self, client: MilvusClient):
        """Drop same-named collection then recreate with different schema"""
        client.create_collection("evolve", dimension=DIM)
        vecs = rvecs(3)
        client.insert("evolve", [{"id": i, "vector": vecs[i]} for i in range(3)])
        client.drop_collection("evolve")

        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.VARCHAR, is_primary=True, max_length=64)
        schema.add_field("vec", MilvusDataType.FLOAT_VECTOR, dim=DIM)
        schema.add_field("label", MilvusDataType.VARCHAR, max_length=128)

        client.create_collection("evolve", schema=schema)
        vecs2 = rvecs(2, seed=99)
        client.insert("evolve", [
            {"pk": "doc_1", "vec": vecs2[0], "label": "hello"},
            {"pk": "doc_2", "vec": vecs2[1], "label": "world"},
        ])

        got = client.get("evolve", ids=["doc_1"])
        assert got[0]["label"] == "hello"

        got_old = client.get("evolve", ids=["0"])
        assert len(got_old) == 0


# ── From test_milvus_final.py ────────────────────────────────────────

class TestBM25DenseHybrid:

    def test_sparse_dense_hybrid_search(self, client: MilvusClient):
        """BM25 sparse + Dense vector hybrid search -- most typical RAG usage"""
        from pymilvus import AnnSearchRequest, Function, FunctionType, RRFRanker

        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.INT64, is_primary=True, auto_id=True)
        schema.add_field("text", MilvusDataType.VARCHAR, max_length=1024,
                         enable_analyzer=True)
        schema.add_field("sparse", MilvusDataType.SPARSE_FLOAT_VECTOR)
        schema.add_field("dense", MilvusDataType.FLOAT_VECTOR, dim=DIM)

        bm25 = Function(
            name="bm25",
            function_type=FunctionType.BM25,
            input_field_names=["text"],
            output_field_names=["sparse"],
        )
        schema.add_function(bm25)

        idx = client.prepare_index_params()
        idx.add_index(field_name="sparse", index_type="SPARSE_INVERTED_INDEX",
                      metric_type="BM25")
        idx.add_index(field_name="dense", index_type="HNSW", metric_type="COSINE",
                      params={"M": 16, "efConstruction": 64})

        client.create_collection("rag_hybrid", schema=schema, index_params=idx)

        rng = np.random.default_rng(SEED)
        docs = [
            "machine learning algorithms for image recognition",
            "deep neural network training techniques",
            "natural language processing with transformers",
            "database indexing and query optimization",
            "vector similarity search in high dimensions",
            "reinforcement learning for game playing",
            "computer vision object detection methods",
            "text classification using pretrained models",
            "graph neural networks for social analysis",
            "recommendation system collaborative filtering",
        ]
        n = len(docs)
        dense_vecs = rng.standard_normal((n, DIM)).astype(np.float32)
        data = [{"text": docs[i], "dense": dense_vecs[i].tolist()} for i in range(n)]
        client.insert("rag_hybrid", data)
        client.load_collection("rag_hybrid")

        sparse_req = AnnSearchRequest(
            data=["machine learning"],
            anns_field="sparse",
            param={},
            limit=5,
        )
        dense_req = AnnSearchRequest(
            data=dense_vecs[0:1].tolist(),
            anns_field="dense",
            param={},
            limit=5,
        )

        results = client.hybrid_search(
            "rag_hybrid",
            reqs=[sparse_req, dense_req],
            ranker=RRFRanker(k=60),
            limit=5,
            output_fields=["text"],
        )
        assert len(results[0]) == 5
        texts = [h["entity"]["text"] for h in results[0]]
        assert all(isinstance(t, str) and len(t) > 0 for t in texts)


class TestDoublePrecision:

    def test_double_precision_preserved(self, client: MilvusClient):
        """DOUBLE field precision is preserved"""
        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.INT64, is_primary=True)
        schema.add_field("vec", MilvusDataType.FLOAT_VECTOR, dim=DIM)
        schema.add_field("precise", MilvusDataType.DOUBLE)

        client.create_collection("double_test", schema=schema)
        vecs = rvecs(2)
        val = 3.141592653589793238
        client.insert("double_test", [
            {"pk": 1, "vec": vecs[0], "precise": val},
            {"pk": 2, "vec": vecs[1], "precise": 1e-15},
        ])

        got = client.get("double_test", ids=[1, 2])
        assert got[0]["precise"] == pytest.approx(val, rel=1e-10)
        assert got[1]["precise"] == pytest.approx(1e-15, rel=1e-5)


class TestJsonArrayAccess:

    def test_json_array_element_filter(self, client: MilvusClient):
        """Filtering on arrays within JSON fields"""
        schema = client.create_schema()
        schema.add_field("pk", MilvusDataType.INT64, is_primary=True)
        schema.add_field("vec", MilvusDataType.FLOAT_VECTOR, dim=DIM)
        schema.add_field("meta", MilvusDataType.JSON)

        client.create_collection("json_arr", schema=schema)
        vecs = rvecs(4)
        client.insert("json_arr", [
            {"pk": 0, "vec": vecs[0], "meta": {"scores": [90, 85, 92], "level": "A"}},
            {"pk": 1, "vec": vecs[1], "meta": {"scores": [70, 65, 72], "level": "B"}},
            {"pk": 2, "vec": vecs[2], "meta": {"scores": [95, 88, 91], "level": "A"}},
            {"pk": 3, "vec": vecs[3], "meta": {"scores": [50, 45, 55], "level": "C"}},
        ])

        r = client.query("json_arr", filter='meta["level"] == "A"',
                         output_fields=["pk", "meta"])
        pks = sorted([x["pk"] for x in r])
        assert pks == [0, 2]
