"""大量删除后本实现原位重写数据文件（0056）：重写前、重写后与重开后的结果都与不重写的 3.x 一致。"""

import json
from pathlib import Path
import time

from pymilvus import DataType, MilvusClient
import pytest

from compare import hits
from test_reopen import pair  # noqa: F401
from test_scenarios import index

ROWS = 25_000


def data_files(root):
    manifest = json.loads((Path(root) / "collections/c/manifest.json").read_text())
    return {name: files["data_files"] for name, files in manifest["partitions"].items()}


def wait_until_replaced(root, before):
    deadline = time.monotonic() + 60
    while (now := data_files(root)) == before:
        assert time.monotonic() < deadline, f"no file was rewritten: {before}"
        time.sleep(0.05)
    return now


@pytest.mark.parametrize("varchar", [False, True])
def test_results_do_not_change_when_deleted_rows_are_reclaimed(pair, varchar):  # noqa: F811
    """默认阈值：25000 行删去一半。VARCHAR 用例另分到两个分区，较小的那个达不到阈值。"""
    def pk(value):
        return f"é{value}" if varchar else value

    definition = MilvusClient.create_schema(auto_id=False, enable_dynamic_field=True)
    definition.add_field("id", DataType.VARCHAR if varchar else DataType.INT64, is_primary=True,
                         **({"max_length": 32} if varchar else {}))
    definition.add_field("vector", DataType.FLOAT_VECTOR, dim=2)
    definition.add_field("n", DataType.INT64, nullable=True)
    diff = pair.open()
    diff.step("create", lambda c: c.create_collection("c", schema=definition, index_params=index("L2")))
    if varchar:
        diff.step("partition", lambda c: c.create_partition("c", "p"))

    def row(value):
        # 大量同分向量；动态字段的类型逐行不同，过滤按存活行推断类型。
        tag = [value, f"t{value % 11}", None, value / 2][value % 4]
        return {"id": pk(value), "vector": [float(value % 5), float(value % 7)],
                "n": None if value % 13 == 0 else value % 100, "tag": tag}

    # 主键乱序写入，物理行序与主键次序无关。
    order = [value * 7919 % ROWS for value in range(ROWS)]
    for start in range(0, ROWS, 5000):
        rows = [row(value) for value in order[start:start + 5000]]
        diff.step(f"insert_{start}", lambda c: c.insert("c", rows))
    if varchar:
        extra = [row(value) for value in range(ROWS, ROWS + 2000)]
        diff.step("insert_p", lambda c: c.insert("c", extra, partition_name="p"))
    diff.step("flush", lambda c: c.flush("c"))
    # 覆盖一部分存活行并先 flush：旧版本不因 upsert 回收，但与新版本的裁决不能变。
    changed = [row(value) | {"n": 7} for value in range(1, 200, 2)]
    diff.step("upsert", lambda c: c.upsert("c", changed))
    diff.step("flush upsert", lambda c: c.flush("c"))
    before = data_files(pair.rust_path)
    assert [len(files) for files in before.values()] == ([2, 1] if varchar else [2])

    def check(label, client):
        fields = ["id", "n", "tag"]
        # offset 与 limit 之和不能超过 16384，存活行因此一次取完。
        full = client.step(f"{label} full", lambda c: c.query("c", filter="", limit=16_384, output_fields=fields))[1]
        client.step(f"{label} page", lambda c: c.query("c", filter="", limit=37, offset=6001, output_fields=fields))
        client.step(f"{label} count", lambda c: c.query("c", filter="", output_fields=["count(*)"]))
        for expression in ["n > 50", "n is null", 'tag like "t1%"', "tag > 20000", 'tag > "t3"', "not (tag > 3)",
                           "tag + n > 300", 'id in ["é3", "é5"]' if varchar else "id in [3, 5]"]:
            client.step(f"{label} {expression}",
                        lambda c: c.query("c", filter=expression, limit=500, output_fields=fields))
        client.step(f"{label} get", lambda c: c.get("c", [pk(1), pk(2), pk(3)], output_fields=fields))
        vectors = {row["id"]: None for row in full}
        client.step(f"{label} search",
                    lambda c: c.search("c", [[1.0, 2.0], [4.0, 6.0]], limit=20, output_fields=["n"],
                                       search_params={"metric_type": "L2"}),
                    hits("L2", [[1.0, 2.0], [4.0, 6.0]], vectors, k=20))
        # 并列按 0004 容忍互换，次序另由本实现重写前后的逐项比较固定。
        ids = [hit["id"] for hit in client.rust.search("c", [[1.0, 2.0]], limit=300,
                                                      search_params={"metric_type": "L2"})[0]]
        return full, ids

    # 只有一个文件达到阈值；删除先留在 memtable 中比较一次。
    gone = [pk(value) for value in range(0, ROWS, 2)] + ([pk(ROWS)] if varchar else [])
    for start in range(0, len(gone), 5000):
        part = gone[start:start + 5000]
        diff.step(f"delete_{start}", lambda c: c.delete("c", ids=part))
    expected = check("unflushed", diff)
    assert data_files(pair.rust_path) == before
    diff.step("flush deletes", lambda c: c.flush("c"))
    after = wait_until_replaced(pair.rust_path, before)
    # 只含删除的 flush 不产生数据文件，变化只能来自回收；新文件占用旧文件的位置。
    assert after["_default"][0] != before["_default"][0]
    assert after["_default"][1:] == before["_default"][1:] and after.get("p") == before.get("p")
    assert data_files(pair.ref_path) == before
    assert check("reclaimed", diff) == expected

    # 重写后继续写入：重新插入已删除的主键，再删去另一些。
    again = [row(value) for value in range(0, 400, 2)]
    diff.step("insert again", lambda c: c.insert("c", again))
    diff.step("delete more", lambda c: c.delete("c", ids=[pk(value) for value in range(1001, 1401, 2)]))
    written = check("written", diff)
    pair.close()
    diff = pair.open()
    diff.step("load", lambda c: c.load_collection("c"))
    reopened = check("reopened", diff)
    # 多分区时运行期与重开后的来源次序本来就不同，只与 3.x 比较。
    assert varchar or reopened == written
