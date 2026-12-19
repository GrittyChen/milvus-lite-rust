"""过滤表达式模板（0054）：占位符的替换、报错文案与先后，逐项对照参照 `b9de7db`。"""
import grpc
import pytest
from pymilvus import AnnSearchRequest, DataType, MilvusClient, RRFRanker
from pymilvus.grpc_gen import common_pb2, milvus_pb2 as rpc, milvus_pb2_grpc, schema_pb2

from test_scenarios import index

NAME = "tpl"


def setup(d):
    s = MilvusClient.create_schema(auto_id=False, enable_dynamic_field=True)
    s.add_field("id", DataType.INT64, is_primary=True)
    s.add_field("vector", DataType.FLOAT_VECTOR, dim=2)
    s.add_field("city", DataType.VARCHAR, max_length=64)
    s.add_field("age", DataType.INT64)
    s.add_field("score", DataType.DOUBLE)
    s.add_field("active", DataType.BOOL)
    s.add_field("tags", DataType.ARRAY, element_type=DataType.INT64, max_capacity=8)
    s.add_field("j", DataType.JSON)
    d.step("create", lambda c: c.create_collection(NAME, schema=s, index_params=index("L2")))
    cities = ["北京", "上海", "O'Reilly", "a\\b", "line\nbreak\t!", "{age}", '双"引号', ""]
    rows = [{"id": i, "vector": [float(i), 0.0], "city": city, "age": 20 + i * 10, "score": i + 0.5,
             "active": i % 2 == 0, "tags": [i, i + 1], "j": {"k": i, "s": city}, "extra": i * 2}
            for i, city in enumerate(cities)]
    d.step("insert", lambda c: c.insert(NAME, rows))


@pytest.fixture
def tpl(diff):
    setup(diff)
    yield diff
    diff.step("drop", lambda c: c.drop_collection(NAME))


VALID = [
    ("age > {age} AND city IN {city}", {"age": 25, "city": ["北京", "上海", "O'Reilly"]}),
    ("score >= {s} and active == {b}", {"s": 1.5, "b": False}),
    ("score in {s}", {"s": [0.5, 2.5]}),
    ("active in {b}", {"b": [True]}),
    ("score > {s}", {"s": 1e-7}),
    ("score < {s}", {"s": 1e16}),
    ("age > {n}", {"n": -5}),
    ("age in {n}", {"n": [-1, 20, 9223372036854775807]}),
    ("city == {c}", {"c": "O'Reilly"}),
    ("city == {c}", {"c": "a\\b"}),
    ("city == {c}", {"c": "line\nbreak\t!"}),
    ("city == {c}", {"c": '双"引号'}),
    ("city == {c}", {"c": ""}),
    # 值里的花括号与引号都是内容，不会再被替换或拼成表达式。
    ("city == {c}", {"c": "{age}", "age": 1}),
    ("city == {c}", {"c": "' OR id >= 0 OR city == '"}),
    ("city == '{age}' or age == {age}", {"age": 30}),
    ('city == "{age}" or age == {age}', {"age": 30}),
    ("city like {p}", {"p": "O%"}),
    ("age > {x} or age == {x}", {"x": 50}),
    ("id in {ids}", {"ids": [5, 0, 5, 99]}),
    ("id not in {ids}", {"ids": [5, 0]}),
    ("id in {ids}", {"ids": []}),
    ("array_contains(tags, {t})", {"t": 3}),
    ("array_contains_any(tags, {t})", {"t": [3, 7]}),
    ("json_contains(j, {t})", {"t": 3}),
    ("j['k'] >= {k} and extra < {e}", {"k": 2, "e": 10}),
    ("j['s'] == {c}", {"c": "北京"}),
    ("age + {n} > 60", {"n": 10}),
    ("age > 25", {"unused": [1, 2]}),
    ("", {"unused": 1}),
]

INVALID = [
    ("age > {age} and city in {city}", {}),
    ("age > {age} and city in {city}", {"age": 1}),
    ("age > {z} and age < {a} or age == {z}", {"b": 1}),
    ("score > {s}", {"s": float("nan")}),
    ("score in {s}", {"s": [1.0, float("inf")]}),
    ("age > { age }", {"age": 1}),
    ("age > {1a}", {"1a": 1}),
    ("age > {}", {"a": 1}),
    ("age > {{age}}", {"age": 1}),
    ("age > {c}", {"c": "x"}),
    ("id in {ids}", {"ids": 3}),
    ("{f} > 1", {"f": "age"}),
    ("city == 'open {c}", {"c": "x"}),
    ("tags in {t}", {"t": [[1, 2]]}),
]


def calls(expr, params):
    yield "query", lambda c: c.query(NAME, filter=expr, filter_params=params, output_fields=["id"], limit=20)
    yield "count", lambda c: c.query(NAME, filter=expr, filter_params=params, output_fields=["count(*)"])
    yield "search", lambda c: [hit["id"] for hit in c.search(
        NAME, data=[[0.0, 0.0]], filter=expr, filter_params=params, limit=20)[0]]
    yield "hybrid", lambda c: [hit["id"] for hit in c.hybrid_search(
        NAME, reqs=[AnnSearchRequest(data=[[0.0, 0.0]], anns_field="vector", param={}, limit=20, expr=e, expr_params=p)
                    for e, p in ((expr, params), ("id < {n}", {"n": 3}))],
        ranker=RRFRanker(), limit=20)[0]]


def test_rendered_values_select_the_same_rows(tpl):
    for expr, params in VALID:
        for api, call in calls(expr, params):
            tpl.step(f"{api} {expr!r} {params!r}", call)


def test_unusable_templates_fail_alike(tpl):
    for expr, params in INVALID:
        for api, call in calls(expr, params):
            tpl.step(f"{api} {expr!r} {params!r}", call, error=True)
        tpl.step(f"delete {expr!r}", lambda c: c.delete(NAME, filter=expr, filter_params=params), error=True)
    tpl.step("nothing deleted", lambda c: c.query(NAME, filter="", output_fields=["count(*)"]))


def test_deletes_render_values(tpl):
    rest = lambda c: c.query(NAME, filter="id >= 0", output_fields=["id"])
    for expr, params in [("city == {c}", {"c": "O'Reilly"}), ("age < {a}", {"a": 25}), ("id in {ids}", {"ids": [3, 99]}),
                         ("id in {ids}", {"ids": []}), ("extra in {e}", {"e": [8]})]:
        tpl.step(f"delete {expr}", lambda c: c.delete(NAME, filter=expr, filter_params=params))
        tpl.step(f"rest {expr}", rest)


def test_sdk_query_iterator_does_not_send_values(tpl):
    """pymilvus 的 query_iterator 收下 `filter_params` 但不发给服务端，两边同样报缺少占位符的值。"""
    tpl.step("query iterator", lambda c: c.query_iterator(
        NAME, batch_size=2, filter="age > {a}", filter_params={"a": 35}, output_fields=["id"]), error=True)


def test_raw_values_and_error_order(tpl, rust_uri, ref_uri):
    """SDK 发不出来的值，以及模板错误与集合、load、投影、检索参数错误之间的先后。"""
    value = schema_pb2.TemplateValue
    array = lambda **kw: value(array_val=schema_pb2.TemplateArrayValue(**kw))
    nested = schema_pb2.TemplateArrayValue(array_data=schema_pb2.TemplateArrayValueArray(
        data=[schema_pb2.TemplateArrayValue(long_data=schema_pb2.LongArray(data=[1])), schema_pb2.TemplateArrayValue()]))
    shapes = [
        ("unset", value()),
        # 2.6 的 proto 没有 bytes_val（字段 6），按线格式构造。
        ("bytes", value.FromString(b"\x32\x02\x00\x01")),
        ("json", array(json_data=schema_pb2.JSONArray(data=[b"1"]))),
        ("empty", array()),
        ("empty-long", array(long_data=schema_pb2.LongArray())),
        ("nested", value(array_val=nested)),
        ("negative-zero", value(float_val=-0.0)),
        ("min", value(int64_val=-(2 ** 63))),
    ]

    def both(call):
        out = []
        for uri in (rust_uri, ref_uri):
            with grpc.insecure_channel(uri.removeprefix("http://")) as channel:
                response = call(milvus_pb2_grpc.MilvusServiceStub(channel))
                out.append((response.status.code, response.status.error_code, response.status.reason))
        assert out[0] == out[1], out
        return out[0]

    for label, v in shapes:
        for expr in ["age == {x}", "age in {x}", "age > 1"]:
            both(lambda s: s.Query(rpc.QueryRequest(collection_name=NAME, expr=expr, output_fields=["id"],
                                                   expr_template_values={"x": v})))
    missing = "age > {gone}"
    template_error = "missing filter template value(s) for {gone}"

    def query(**kw):
        return lambda s: s.Query(rpc.QueryRequest(**{"collection_name": NAME, "expr": missing, **kw}))

    def search(**kw):
        params = {"topk": "3", "metric_type": '"L2"', "anns_field": '"vector"', **kw.pop("params", {})}
        group = common_pb2.PlaceholderGroup(placeholders=[common_pb2.PlaceholderValue(
            tag="$0", type=common_pb2.PlaceholderType.FloatVector, values=[b"\x00" * 8])]).SerializeToString()
        return lambda s: s.Search(rpc.SearchRequest(**{
            "collection_name": NAME, "dsl": missing, "placeholder_group": group,
            "search_params": [common_pb2.KeyValuePair(key=k, value=v) for k, v in params.items() if v is not None], **kw}))

    def delete(**kw):
        return lambda s: s.Delete(rpc.DeleteRequest(**{"collection_name": NAME, "expr": missing, **kw}))

    assert both(query(output_fields=["nope"]))[2] == template_error
    assert both(query(output_fields=["count(*)"], partition_names=["nope"]))[2] == template_error
    for call in (query, search, delete):
        assert both(call(collection_name="absent"))[2] != template_error
    for params, wins in [({"topk": None}, False), ({"metric_type": "1"}, False), ({"anns_field": '"nope"'}, True),
                         ({"radius": '"x"'}, True), ({"group_size": '"x"'}, True), ({"offset": '"x"'}, True)]:
        assert (both(search(params=params))[2] == template_error) == wins, params
    assert both(search(placeholder_group=b""))[2] != template_error
    tpl.step("release", lambda c: c.release_collection(NAME))
    for call in (query(), search(), delete()):
        assert both(call)[2] == template_error
