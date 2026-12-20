"""大量删除后的原位回收（0056）：任一方写出的目录由本实现重写后，3.x 照常打开、继续写入与合并。"""

import json
import sys

import pytest

from test_cross_implementation import PYTHONS, interpreters, run  # noqa: F401

WRITE = """
import sys
from pymilvus import MilvusClient, DataType
from milvus_lite.server_manager import server_manager_instance as manager
path = sys.argv[1]
client = MilvusClient(path, dedicated=True)
schema = MilvusClient.create_schema(auto_id=False, enable_dynamic_field=True)
schema.add_field('id', DataType.INT64, is_primary=True)
schema.add_field('vector', DataType.FLOAT_VECTOR, dim=2)
indexes = client.prepare_index_params(); indexes.add_index('vector', index_type='HNSW', metric_type='L2')
client.create_collection('c', schema=schema, index_params=indexes)
for start in range(0, 25000, 5000):
    client.insert('c', [{'id': pk * 7919 % 25000, 'vector': [float(pk % 1000), float(pk // 1000)], 'tag': pk} for pk in range(start, start + 5000)])
client.flush('c')
gone = list(range(0, 25000, 2))
for start in range(0, len(gone), 5000):
    client.delete('c', ids=gone[start:start + 5000])
client.flush('c')
client.close(); manager.release_server(path)
"""

# 没有新的写入，只靠打开集合触发；等数据文件被替换后再关闭。
RECLAIM = """
import json, sys, time
from pymilvus import MilvusClient
from milvus_lite.server_manager import server_manager_instance as manager
path = sys.argv[1]
manifest = path + '/collections/c/manifest.json'
def files():
    return json.load(open(manifest))['partitions']['_default']['data_files']
before = json.loads(sys.argv[2])
client = MilvusClient(path, dedicated=True)
client.load_collection('c')
deadline = time.monotonic() + 60
while files() == before:
    assert time.monotonic() < deadline, 'not reclaimed'
    time.sleep(0.05)
client.close(); manager.release_server(path)
"""

READ = """
import json, sys
from pymilvus import MilvusClient
from milvus_lite.server_manager import server_manager_instance as manager
path = sys.argv[1]
client = MilvusClient(path, dedicated=True)
client.load_collection('c')
rows = client.query('c', filter='', limit=16384, output_fields=['id', 'tag'])
hits = client.search('c', [[500.0, 12.0]], limit=10, search_params={'metric_type': 'L2'})[0]
assert len(hits) == 10 and all(hit['id'] % 2 for hit in hits), hits
print(json.dumps([[row['id'], row['tag']] for row in rows]))
client.close(); manager.release_server(path)
"""

# 重新插入已删除的主键并再写三个小文件，凑够四个使双方的普通合并都会执行。
EXTEND = """
import sys
from pymilvus import MilvusClient
from milvus_lite.server_manager import server_manager_instance as manager
path = sys.argv[1]
client = MilvusClient(path, dedicated=True)
client.load_collection('c')
for batch in range(4):
    client.insert('c', [{'id': pk, 'vector': [9.0, 9.0], 'tag': -1} for pk in range(batch * 20, batch * 20 + 20, 2)])
    client.delete('c', ids=[batch * 20 + 1])
    client.flush('c')
assert client.query('c', filter='tag == -1', output_fields=['count(*)']) == [{'count(*)': 40}]
assert client.query('c', output_fields=['count(*)']) == [{'count(*)': 12500 + 40 - 4}]
client.close(); manager.release_server(path)
"""


@pytest.mark.parametrize("writer", ["rust", "reference"])
def test_reclaimed_directories_open_and_continue_in_both_implementations(tmp_path, interpreters, writer):  # noqa: F811
    root = tmp_path / "c.db"
    ref = interpreters[PYTHONS[0]]
    collection = root / "collections/c"
    partition = collection / "partitions/_default"

    def files(kind="data_files"):
        return json.loads((collection / "manifest.json").read_text())["partitions"]["_default"][kind]

    full = ["data/data_000001_025000.parquet"]
    run([sys.executable if writer == "rust" else ref, "-c", WRITE, str(root)], cwd=tmp_path)
    if writer == "reference":
        assert files() == full
        expected = json.loads(run([ref, "-c", READ, str(root)], cwd=tmp_path))
        run([ref, "-c", "import sys\nfrom milvus_lite.db import MilvusLite\n"
             "d = MilvusLite(sys.argv[1]); d.create_snapshot('c', 's'); d.close()\n", str(root)], cwd=tmp_path)
        pinned = {path.name: path.read_bytes() for path in (partition / "data").iterdir()}
    # 本实现写出时可能在关闭前就已回收；没有时由下一次打开继续。
    if files() == full:
        run([sys.executable, "-c", RECLAIM, str(root), json.dumps(full)], cwd=tmp_path)

    (reclaimed,) = files()
    rows = run([interpreters[PYTHONS[1]], "-c",
                "import pyarrow.parquet as pq, sys; t = pq.read_table(sys.argv[1]); t.validate(full=True);"
                "s = t.column('_seq').to_pylist(); assert s == sorted(s);"
                "lo, hi = map(int, sys.argv[2].split('_')[1:3]); assert lo <= s[0] and s[-1] <= hi; print(t.num_rows)",
                str(partition / reclaimed), reclaimed.removesuffix(".parquet")], cwd=tmp_path)
    assert rows == "12500"
    by_reference = json.loads(run([ref, "-c", READ, str(root)], cwd=tmp_path))
    assert len(by_reference) == 12500 and all(pk % 2 for pk, _ in by_reference)
    assert json.loads(run([sys.executable, "-c", READ, str(root)], cwd=tmp_path)) == by_reference
    if writer == "reference":
        assert by_reference == expected
        # snapshot 钉住的原文件留在磁盘上，3.x 仍能据此恢复。
        for name, content in pinned.items():
            assert (partition / "data" / name).read_bytes() == content
        run([ref, "-c", "import sys\nfrom milvus_lite.db import MilvusLite\n"
             "d = MilvusLite(sys.argv[1]); c = d.restore_snapshot('c', 's', 'restored'); c.load()\n"
             "assert c.num_entities == 12500, c.num_entities\nd.close()\n", str(root)], cwd=tmp_path)
    run([ref, "-c", EXTEND, str(root)], cwd=tmp_path)
    final = json.loads(run([sys.executable, "-c", READ.replace("hit['id'] % 2", "True"), str(root)], cwd=tmp_path))
    assert json.loads(run([ref, "-c", READ.replace("hit['id'] % 2", "True"), str(root)], cwd=tmp_path)) == final
    assert len(final) == 12536
