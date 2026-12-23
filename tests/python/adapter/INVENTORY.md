# 参照实现 tests/adapter 用例清单

对照版本：以 milvus-lite v3.2.1（`43d1257`）的 [tests/adapter/](https://github.com/milvus-io/milvus-lite/tree/v3.2.1/tests/adapter) 为原表，加上当前参照 `b9de7db`（v3.2.2+7，在 `1320d26` 基础上含 `#385` 的 3 组参数化断言增量与 `#382` 的两个表达式模板文件；`#384` 仅改动 `tests/test_dump_tool.py`，见文末 CLI 入口说明）的增量，51 个文件共 696 条用例函数（v3.2.1 的 637 条，加 0027 盘点的 3 条、0030 盘点的稀疏用例 25 条与 0054 盘点的 31 条）。原表条目链接到 v3.2.1，增量条目链接到对应提交并逐条注明来源。复用规则见 [0004「验收」第 2 项](../../../docs/decisions/0004-m1-scope.md#验收)及 [0006 第 25 项](../../../docs/decisions/0006-m2-scope.md#决策项)。本目录的用例复制自上游，Apache-2.0 许可；各文件保留上游的用例本体，文件头的注释写明改动。

## 状态

| 状态 | 含义 | 条数 |
| --- | --- | --- |
| 已复制 | 原样复制到本目录 | 335 |
| 改后复制 | 仅按 0004「验收」第 2 项、0006 第 25 项、0035 决策 D 与 0038 授权的条件替换，逐条说明改动 | 20 |
| 范围外 | 用到当前切片不支持的功能，或断言 3.x 自身也不满足的上游契约，不复制；未实现能力的代表性入口见「范围外功能的 `UNIMPLEMENTED` 断言」 | 30 |
| 待复用 | 原功能阻断已解除，尚未复制到本地默认套件；0015 的条目已通过固定外部套件验收 | 53 |
| 依赖内部模块 | 导入或使用 3.x 的内部模块、内部对象，换成本实现后无法运行 | 48 |
| 不运行 | 上游被同名定义覆盖，上游自己也不运行 | 1 |

以上是逐条列出的 37 个文件中的 487 条（含 0054 的 9 条、0027 从 `1320d26` 盘点的 3 条、0030 盘点的 18 条、0031 按 `1320d26` 逐条列出的 4 个文件 35 条，0032 从 test_milvus_compat_v2.py 拆出的 4 条，以及 0034 复制的 test_grpc_geometry.py 8 条），其余 15 个文件的 209 条整个文件记一行原因，见「整个文件不复用的文件」（test_milvus_compat_v2.py 拆出 4 条后其余 20 条仍记在那里，所以它在两处都出现）。

「已复制」与「改后复制」共 355 个用例函数，参数化展开后 429 条（补回 `test_grpc_quickstart.py::test_pymilvus_quickstart` 1 条；0054 新增 9 个函数、9 条：过滤表达式模板，取自 `b9de7db`；`dc96228` / `#385` 在 `test_dynamic_path_and_array_filters_through_grpc` 新增 3 组动态字段字符串断言 × query/search 共 6 条；0038 新增 1 个函数、1 条：nullable 稠密向量上的删除，改后复制；0035 新增 19 个函数、21 条：公共 function chain，全部为改后复制；0034 新增 8 个函数、8 条：GEOMETRY 字段与几何谓词；0032 新增 4 个函数、4 条：过滤中的算术；0031 新增 39 个函数、46 条：BM25 / 全文检索的 4 个文件 30 个函数、HybridSearch 中依赖 BM25 的 9 个函数，均取自 `1320d26`；0030 新增 15 个函数、27 条：稀疏向量的上游 Milvus 场景；0029 新增 4 个函数、4 条：`text_match`；0028 新增 1 个函数、1 条：多向量字段；0027 新增 2 个函数、6 条，取自 `1320d26`：Search 的主键投影与带分区的 count(*)；上游同批新增的 `test_hybrid_search_honors_primary_key_projection` 依赖 BM25，随 0031 复制；0026 第 3 步新增 4 个函数、4 条：HybridSearch 的顶层 decay、TIMESTAMPTZ 时区与 `time_fields`、顶层 boost，以及动态字段 `["*"]` 随 Hybrid 分组返回；0026 第 2 步新增 1 个函数、1 条：Search 的 decay；0026 第 1 步新增 8 个函数、10 条：Search 的 boost 7 个函数 9 条，动态字段 `["*"]` 随 boost 返回 1 条；0025 新增 22 个函数、22 条：TIMESTAMPTZ 的 16 个与数据库 `timezone` 属性的 6 个；0024 新增 6 个函数、6 条：分组检索 5 个与动态字段 `["*"]` 随分组返回 1 个；0023 B 新增 19 个函数、31 条：数据库用例 17 个函数 29 条，加两个按数据库隔离的用例）。S1 恢复 [test_grpc_crud.py](test_grpc_crud.py) 中的原过滤表达式，并纳入除 LIKE 外的全部 19 条；它们在本实现与真实 3.x 上的两条客户端线均作为 S1 验收。随后迁移全部 40 条待复用用例，恢复此前为绕过过滤限制而替换的原表达式；顶层动态字段切片另加入原样的 TestDynamicField 用例。0014 已恢复原 HNSW 定义，并新增创建 HNSW、DropIndex 和 describe 参数的原用例；检索仍按 FLAT 执行。

历史的 HNSW→FLAT 授权替换按 0014 恢复原定义；`== N` 换成 `in [N]` 的条件见 0004「验收」第 2 项及 0006 第 25 项。已接通 S1 的 CRUD 副本不再替换表达式或读回方式。其余副本只删去随范围外用例一起不再使用的 import、helper 与空的分节标题；上游用于跳过的 `importorskip` 改为直接导入（本仓不允许因缺依赖静默跳过），上游因 HNSW 需要 faiss 而加的 `skipif` 随 HNSW 一起去掉。起服务的 fixture 与清理见 [conftest.py](conftest.py)。

0015 切片 A 已在固定外部原始套件中实跑；本表将其中 52 个 nullable 相关函数标为待复用，说明列保留其原阻断内容，不再将该内容视为当前能力缺失。它们不计入上述 180 个已复制函数，也不增加本地默认套件；原始用例按固定 commit 在仓库外运行，详见 [A 验收](../../../docs/testing/0015-scalar-nullable-acceptance.md)。

## 逐条列出的文件

0004 最初挑出的 7 个候选文件，以及含范围内用例的其余文件，逐条列出。

### [test_grpc_collection_lifecycle.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py)（0004 候选文件）

18 条：已复制 18。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_create_collection_and_list`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L43) | 已复制 |  |
| [`test_create_collection_then_drop`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L48) | 已复制 |  |
| [`test_create_collection_duplicate_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L56) | 已复制 |  |
| [`test_drop_nonexistent_is_idempotent`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L63) | 已复制 |  |
| [`test_has_collection_returns_true_for_existing`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L72) | 已复制 |  |
| [`test_has_collection_returns_false_for_missing`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L77) | 已复制 |  |
| [`test_has_collection_after_drop`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L83) | 已复制 |  |
| [`test_list_collections_empty`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L93) | 已复制 |  |
| [`test_list_collections_multiple_sorted`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L97) | 已复制 |  |
| [`test_rename_collection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L112) | 已复制 |  |
| [`test_rename_collection_preserves_data`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L119) | 已复制 |  |
| [`test_describe_collection_returns_schema`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L135) | 已复制 |  |
| [`test_describe_collection_field_types`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L143) | 已复制 |  |
| [`test_describe_collection_vector_dim_preserved`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L156) | 已复制 |  |
| [`test_describe_collection_varchar_max_length_preserved`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L163) | 已复制 |  |
| [`test_describe_collection_includes_partitions`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L170) | 已复制 |  |
| [`test_describe_collection_unknown_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L177) | 已复制 |  |
| [`test_dynamic_field_round_trip`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_lifecycle.py#L186) | 已复制 |  |

### [test_grpc_crud.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py)（0004 候选文件）

20 条：已复制 20。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_insert_returns_inserted_ids`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L59) | 已复制 | |
| [`test_insert_multiple_batches_accumulates`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L67) | 已复制 | |
| [`test_insert_into_unknown_collection_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L75) | 已复制 | |
| [`test_insert_round_trip_preserves_field_values`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L80) | 已复制 | |
| [`test_upsert_returns_upsert_count`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L95) | 已复制 | |
| [`test_upsert_overwrites_existing`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L102) | 已复制 | |
| [`test_query_by_id_in_list`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L120) | 已复制 | |
| [`test_query_by_id_with_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L128) | 已复制 | |
| [`test_query_by_filter_expression`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L143) | 已复制 | |
| [`test_query_with_complex_expression`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L151) | 已复制 | |
| [`test_query_with_like_pattern`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L162) | 已复制 | 0014 切片 B，保留参照原用例 |
| [`test_query_with_no_matches`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L169) | 已复制 | |
| [`test_query_unknown_collection_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L176) | 已复制 | |
| [`test_get_by_ids`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L185) | 已复制 | |
| [`test_get_by_ids_with_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L191) | 已复制 | |
| [`test_get_missing_ids_returns_empty`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L198) | 已复制 | |
| [`test_delete_by_ids`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L207) | 已复制 | |
| [`test_delete_idempotent`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L214) | 已复制 | |
| [`test_delete_by_filter_active_true`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L226) | 已复制 | |
| [`test_delete_by_filter_no_match`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_crud.py#L235) | 已复制 | |


### [test_grpc_search.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py)（0004 候选文件）

16 条：已复制 14，范围外 1，不运行 1。（新增 1 条取自 `1320d26`，见 [0027](../../../docs/decisions/0027-reference-3.2.2-upgrade.md)）

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_search_returns_top_k`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L69) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_search_multiple_queries`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L77) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_search_self_query_returns_self_top1`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L91) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_search_with_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L105) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_search_primary_key_is_projected_only_when_requested`](https://github.com/milvus-io/milvus-lite/blob/1320d26ec3d88b23b525e774df6e3c8e7c208f81/tests/adapter/test_grpc_search.py#L117) | 已复制 | 取自 `1320d26`，参数化 5 条；恢复 HNSW 原定义（0014，按 FLAT 执行） |
| [`test_search_default_output_fields_is_empty`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L117) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_search_with_filter_active_only`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L132) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_search_with_complex_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L144) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_search_with_filter_no_match`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L157) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_search_after_release_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L171) | 不运行 | 被 [L184](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L184) 的同名定义覆盖，上游也不运行 |
| [`test_search_after_release_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L184) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_search_unknown_collection_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L190) | 已复制 |  |
| [`test_search_brute_force_backend`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L199) | 已复制 |  |
| [`test_search_distances_returned`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L218) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_search_results_sorted_by_cosine_score_descending`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L227) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_hnsw_search_recall_against_brute_force`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_search.py#L245) | 范围外 | 写入 1 万行，3.x 会 flush 并真正建出 HNSW |

### [test_grpc_server_startup.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_server_startup.py)（0004 候选文件）

6 条：已复制 4，依赖内部模块 2。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_server_starts_and_binds_port`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_server_startup.py#L23) | 依赖内部模块 | 断言 fixture 返回的 3.x `db` 对象（[L26](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_server_startup.py#L26)–28） |
| [`test_server_data_dir_lock_held`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_server_startup.py#L31) | 依赖内部模块 | 导入内部模块（[L34](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_server_startup.py#L34)、[L35](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_server_startup.py#L35)） |
| [`test_pymilvus_client_constructs_successfully`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_server_startup.py#L50) | 已复制 |  |
| [`test_get_version_returns_milvus_lite_string`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_server_startup.py#L57) | 已复制 |  |
| [`test_unimplemented_rpc_raises_clean_error`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_server_startup.py#L77) | 已复制 |  |
| [`test_connection_survives_unimplemented_call`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_server_startup.py#L89) | 已复制 |  |

### [test_auto_id.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py)（0004 候选文件）

12 条：已复制 4，依赖内部模块 8。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`TestAutoIdEngine::test_insert_without_pk`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L39) | 依赖内部模块 | 导入内部模块（[L27](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L27)、[L30](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L30)） |
| [`TestAutoIdEngine::test_multiple_inserts_increasing`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L52) | 依赖内部模块 | 导入内部模块（[L27](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L27)、[L30](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L30)） |
| [`TestAutoIdEngine::test_get_by_auto_id`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L64) | 依赖内部模块 | 导入内部模块（[L27](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L27)、[L30](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L30)） |
| [`TestAutoIdEngine::test_search_on_auto_id_collection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L77) | 依赖内部模块 | 导入内部模块（[L27](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L27)、[L30](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L30)） |
| [`TestAutoIdEngine::test_insert_with_pk_still_works`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L92) | 依赖内部模块 | 导入内部模块（[L27](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L27)、[L30](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L30)） |
| [`TestAutoIdEngine::test_flush_preserves_auto_ids`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L102) | 依赖内部模块 | 导入内部模块（[L27](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L27)、[L30](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L30)） |
| [`TestAutoIdEngine::test_auto_id_only_on_int64`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L115) | 依赖内部模块 | 导入内部模块（[L117](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L117)、[L120](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L120)、[L127](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L127)） |
| [`TestAutoIdEngine::test_num_entities_with_auto_id`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L130) | 依赖内部模块 | 导入内部模块（[L27](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L27)、[L30](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L30)） |
| [`test_grpc_auto_id_create_and_insert`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L146) | 已复制 |  |
| [`test_grpc_auto_id_search`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L168) | 已复制 |  |
| [`test_grpc_auto_id_query`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L195) | 已复制 |  |
| [`test_grpc_auto_id_ids_increasing`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_auto_id.py#L225) | 已复制 |  |

### [test_grpc_quickstart.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_quickstart.py)（0004 候选文件）

2 条：已复制 2。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_pymilvus_quickstart`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_quickstart.py#L26) | 已复制 | 过滤、delete、分区、flush、HNSW 均已支持，已恢复原用例 |
| [`test_quickstart_multi_query_search`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_quickstart.py#L146) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |

### [test_grpc_error_mapping.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py)（0004 候选文件）

9 条：已复制 4，依赖内部模块 5。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_collection_not_found_dual_codes`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L32) | 依赖内部模块 | 直接调用 3.x 错误映射，[L14](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L14)–25 顶层导入 |
| [`test_collection_not_loaded_code`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L40) | 依赖内部模块 | 直接调用 3.x 错误映射，[L14](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L14)–25 顶层导入 |
| [`test_schema_validation_code`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L47) | 依赖内部模块 | 直接调用 3.x 错误映射，[L14](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L14)–25 顶层导入 |
| [`test_unknown_exception_maps_to_unexpected`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L54) | 依赖内部模块 | 直接调用 3.x 错误映射，[L14](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L14)–25 顶层导入 |
| [`test_drop_nonexistent_is_idempotent`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L65) | 已复制 |  |
| [`test_search_after_release_reports_not_loaded`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L70) | 已复制 |  |
| [`test_rename_nonexistent_reports_not_found`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L92) | 已复制 |  |
| [`test_hybrid_search_unimplemented`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L99) | 依赖内部模块 | 导入内部模块（[L104](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L104)） |
| [`test_create_alias_nonexistent_collection_reports_not_found`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_error_mapping.py#L108) | 已复制 |  |

### [test_crud_alignment.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment.py)

8 条：已复制 8。（新增 1 条取自 `1320d26`，见 [0027](../../../docs/decisions/0027-reference-3.2.2-upgrade.md)）

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_delete_by_filter_without_load`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment.py#L41) | 已复制 |  |
| [`test_query_count_star`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment.py#L65) | 已复制 |  |
| [`test_query_count_star_with_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment.py#L76) | 已复制 |  |
| [`test_query_count_star_no_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment.py#L86) | 已复制 |  |
| [`test_query_count_star_no_filter_with_partition_names`](https://github.com/milvus-io/milvus-lite/blob/1320d26ec3d88b23b525e774df6e3c8e7c208f81/tests/adapter/test_crud_alignment.py#L96) | 已复制 | 取自 `1320d26` |
| [`test_get_with_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment.py#L100) | 已复制 |  |
| [`test_search_round_decimal`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment.py#L119) | 已复制 |  |
| [`test_query_wildcard_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment.py#L139) | 已复制 |  |

### [test_crud_alignment_milvus.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment_milvus.py)

6 条：已复制 5，改后复制 1。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_delete_with_filters`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment_milvus.py#L90) | 已复制 |  |
| [`test_delete_with_filters_nullable_vector_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment_milvus.py#L142) | 改后复制 | nullable 稠密向量由 0038 接入；去掉上游建表失败时的 `try/except` + `pytest.skip`，建表失败直接报错（本仓不允许静默跳过），其余原样 |
| [`test_count_with_expr`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment_milvus.py#L208) | 已复制 |  |
| [`test_get_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment_milvus.py#L242) | 已复制 |  |
| [`test_query_output_fields_all`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment_milvus.py#L280) | 已复制 |  |
| [`test_search_round_decimal`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_crud_alignment_milvus.py#L325) | 已复制 |  |

### [test_dynamic_field_coverage.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_dynamic_field_coverage.py)

8 条：已复制 8。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_dynamic_get_projection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_dynamic_field_coverage.py#L88) | 已复制 |  |
| [`test_dynamic_wildcard_preserves_all_json_types`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_dynamic_field_coverage.py#L101) | 已复制 |  |
| [`test_dynamic_path_and_array_filters_through_grpc`](https://github.com/milvus-io/milvus-lite/blob/dc962283f5a860e2220ed2755e532c30c451b26d/tests/adapter/test_dynamic_field_coverage.py#L137) | 已复制 | 0014 切片 B；随 `dc96228`（#385）同步 `mixed` 字符串不再二次解码的 3 组断言 |
| [`test_dynamic_multi_query_search_with_meta_projection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_dynamic_field_coverage.py#L160) | 已复制 |  |
| [`test_dynamic_zero_hit_search_with_meta_projection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_dynamic_field_coverage.py#L180) | 已复制 | 0014 切片 B，保留参照原用例 |
| [`test_dynamic_star_survives_grpc_group_by`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_dynamic_field_coverage.py#L198) | 已复制 | 0024 |
| [`test_dynamic_star_survives_grpc_ranker`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_dynamic_field_coverage.py#L218) | 已复制 | 0026 第 1 步 |
| [`test_dynamic_star_survives_hybrid_search_group_by`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_dynamic_field_coverage.py#L246) | 已复制 | 0026 第 3 步 |

### [test_function_chain.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py)


22 条：改后复制 19，已复制 1，依赖内部模块 2。`1320d26` 与 v3.2.1 相同。

公共 function chain 由 0035 纳入，按 0035 决策 D「改后复制」：链用 [chainwire.py](../chainwire.py) 里与 pymilvus 3.0 `FunctionChain` / `FunctionChainStage` / `col` / `fn` 同名的写法构造（pymilvus 2.6 没有这些类；与 SDK `to_proto()` 的等价由 [组件真值生成器](../../differential/generate_function_chain_fixtures.py) 逐条核对），经 `sending`（SDK 发出的 Search）或 `attach`（原始请求）发送；断言不变，只有注明替换点的四条换成等价的可观察断言。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_search_function_chain_reranks_by_hidden_field_and_serializes_score`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L188) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_function_chain_preserves_explicit_dynamic_output_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L214) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_function_chain_preserves_default_dynamic_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L237) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_function_chain_preserves_explicit_dynamic_field_on_temp_collision`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L259) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_function_chain_preserves_default_dynamic_field_on_temp_collision`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L281) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_function_chain_uses_primary_field_name_as_id_alias`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L302) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search与原始请求；替换点：去掉对参照 `Collection.search` 入参的观察（[L307](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L307)–318、L330），保留结果、分数与响应 `output_fields == ["title"]` 的断言 |
| [`test_search_function_chain_limit_changes_each_query_chunk`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L348) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_function_chain_keeps_query_chunks_independent`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L372) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_function_chain_without_sort_preserves_ann_order`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L397) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_function_chain_explicit_id_tie_break`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L416) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_function_chain_rewrites_metric_scores`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L446) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search；参数化 3 条 |
| [`test_public_chain_keeps_requested_candidate_budget`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L479) | 依赖内部模块 | 不复制：断言的是参照 `Collection.search` 的入参（[L483](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L483)）。“不放大候选窗口”由 [差分](../../differential/test_function_chains.py) 与 [test_function_chains.py](../test_function_chains.py) 的 `limit` / `offset` / 分组格子覆盖 |
| [`test_public_chain_preserves_group_by_response_metadata`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L518) | 改后复制 | 链经 `attach` 写进原始 SearchRequest |
| [`test_raw_search_rejects_function_score_function_chain_conflict`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L544) | 改后复制 | 链经 `attach` 写进原始 SearchRequest |
| [`test_raw_search_rejects_order_by_function_chain_conflict_before_ann`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L567) | 改后复制 | 链经 `attach` 写进原始 SearchRequest；替换点：参照用 monkeypatch 让 `Collection.search` 直接失败（[L572](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L572)–580），改为在未加载的 collection 上发同一请求（冲突检查若晚于检索会先报 101） |
| [`test_raw_search_rejects_unknown_rerank_provider_as_illegal_argument`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L601) | 改后复制 | 链经 `attach` 写进原始 SearchRequest |
| [`test_raw_search_rejects_request_rerank_endpoint_as_illegal_argument`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L629) | 改后复制 | 链经 `attach` 写进原始 SearchRequest |
| [`test_raw_search_rejects_unsupported_rerank_param_before_ann`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L658) | 改后复制 | 链经 `attach` 写进原始 SearchRequest；替换点同上（[L663](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L663)、L669–672） |
| [`test_raw_search_rejects_primary_name_conflicting_with_system_column`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L696) | 改后复制 | 链经 `attach` 写进原始 SearchRequest；替换点：参照用 monkeypatch 把普通 collection 的 schema 换成主键名为 `$score` 的 schema 并让检索失败（[L701](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L701)–731），改为经公开接口直接建这样的 collection |
| [`test_raw_hybrid_search_rejects_function_chains`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L751) | 改后复制 | 链经 `attach(..., field=15)` 写进原始 HybridSearchRequest |
| [`test_search_without_function_chain_preserves_legacy_behavior`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L770) | 已复制 |  |
| [`test_parse_search_request_accepts_legacy_shape_without_new_messages`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L794) | 依赖内部模块 | 调用 [L13](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_function_chain.py#L13) 顶层导入的 `parse_search_request` |

### [test_grpc_index.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py)

18 条：已复制 17，待复用 1。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_create_index_hnsw`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L66) | 已复制 | 0014 接入索引定义与 DropIndex；错误码由差分及翻译测试补充验证 |
| [`test_create_index_brute_force`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L73) | 已复制 |  |
| [`test_create_index_duplicate_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L80) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_create_index_unknown_collection_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L87) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_create_index_metric_round_trip`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L92) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_drop_index`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L101) | 已复制 | 0014 接入索引定义与 DropIndex；错误码由差分及翻译测试补充验证 |
| [`test_drop_index_unknown_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L111) | 已复制 | 0014 接入索引定义与 DropIndex；错误码由差分及翻译测试补充验证 |
| [`test_load_state_before_create_index`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L122) | 已复制 |  |
| [`test_load_state_after_create_index_is_loaded`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L131) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_load_collection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L137) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_release_collection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L143) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_load_release_cycle`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L150) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_get_load_state_unknown_collection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L158) | 已复制 |  |
| [`test_describe_index_returns_params`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L169) | 已复制 | 0014 接入索引定义与 DropIndex；错误码由差分及翻译测试补充验证 |
| [`test_describe_index_state_is_finished`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L176) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_describe_index_name_matches_field_name`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L183) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`test_describe_index_empty_when_no_index`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L190) | 已复制 |  |
| [`test_create_scalar_inverted_index_query_and_search`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_index.py#L196) | 待复用 | 过滤表达式（`age >= 20`）、flush、标量索引、nullable |

### [test_grpc_show_in_memory.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_show_in_memory.py)

6 条：已复制 3，范围外 3。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_show_collections_in_memory_reports_loaded_percentage`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_show_in_memory.py#L37) | 已复制 |  |
| [`test_show_collections_in_memory_reports_released_percentage`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_show_in_memory.py#L55) | 已复制 |  |
| [`test_show_collections_in_memory_filters_requested_names`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_show_in_memory.py#L75) | 已复制 |  |
| [`test_show_partitions_in_memory_reports_collection_load_percentage`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_show_in_memory.py#L92) | 范围外 | 分区 |
| [`test_show_partitions_in_memory_reports_released_collection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_show_in_memory.py#L109) | 范围外 | 分区 |
| [`test_show_partitions_in_memory_filters_requested_names`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_show_in_memory.py#L128) | 范围外 | 分区 |

### [test_issue_19_20.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py)

10 条：已复制 6，依赖内部模块 4。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`TestDynamicFieldTypes::test_dynamic_int_value_returned`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L13) | 已复制 |  |
| [`TestDynamicFieldTypes::test_dynamic_float_value_returned`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L30) | 已复制 |  |
| [`TestDynamicFieldTypes::test_dynamic_bool_value_returned`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L47) | 已复制 |  |
| [`TestDynamicFieldTypes::test_dynamic_mixed_types`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L63) | 已复制 |  |
| [`TestDynamicFieldTypes::test_dynamic_list_value_returned`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L84) | 已复制 |  |
| [`TestDynamicFieldTypes::test_dynamic_dict_value_returned`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L101) | 已复制 |  |
| [`TestJiebaAnalyzerKey::test_jieba_via_type_key`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L122) | 依赖内部模块 | 导入内部模块（[L125](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L125)）；断言改写为 gRPC 层用例，见 [test_jieba.py](../test_jieba.py) |
| [`TestJiebaAnalyzerKey::test_jieba_via_tokenizer_key_still_works`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L129) | 依赖内部模块 | 导入内部模块（[L132](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L132)）；断言改写为 gRPC 层用例，见 [test_jieba.py](../test_jieba.py) |
| [`TestJiebaAnalyzerKey::test_standard_via_type_key`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L136) | 依赖内部模块 | 导入内部模块（[L137](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L137)） |
| [`TestJiebaAnalyzerKey::test_default_without_key`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L141) | 依赖内部模块 | 导入内部模块（[L142](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_19_20.py#L142)） |

### [test_issue_fixes.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py)

9 条：已复制 5，范围外 2，依赖内部模块 2。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_dynamic_field_query_output`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L19) | 已复制 |  |
| [`test_multi_vector_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L56) | 已复制 | 0028 |
| [`test_ip_distance_sign`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L92) | 依赖内部模块 | 导入内部模块（[L94](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L94)、[L95](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L95)、[L96](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L96)） |
| [`test_grpc_large_batch_insert`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L124) | 已复制 |  |
| [`test_describe_index_by_field_name`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L146) | 已复制 |  |
| [`test_autoindex_uses_hnsw`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L169) | 依赖内部模块 | 导入内部模块（[L171](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L171)、[L172](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L172)） |
| [`test_raw_distance_semantics_match_milvus_server`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L190) | 已复制 |  |
| [`test_dynamic_wildcard_and_meta_search_output`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L266) | 已复制 |  |
| [`test_dynamic_array_filter_search`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_issue_fixes.py#L292) | 待复用 | 原过滤阻断已解除，固定外部套件通过；尚未复制 |

### [test_milvus_compat.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py)

40 条：已复制 30，范围外 9，待复用 1。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`TestInsert::test_insert_and_count`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L88) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestInsert::test_insert_string_pk`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L94) | 已复制 |  |
| [`TestInsert::test_insert_multiple_batches`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L104) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestSearch::test_search_basic`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L127) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestSearch::test_search_self_query_l2`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L135) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestSearch::test_search_metric_types`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L145) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestSearch::test_search_with_filter_int`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L152) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestSearch::test_search_with_filter_bool`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L164) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestSearch::test_search_with_filter_varchar_like`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L176) | 范围外 | 过滤表达式（`varchar like "str_01%"`）、HNSW |
| [`TestSearch::test_search_with_filter_and_or`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L188) | 范围外 | 过滤表达式（`id >= 100 and (bool_field == true or float_field < 50.0)`）、HNSW |
| [`TestSearch::test_search_with_filter_in`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L202) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestSearch::test_search_with_filter_not`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L215) | 范围外 | 过滤表达式（`not (id < 100)`）、HNSW |
| [`TestSearch::test_search_multi_query`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L227) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestSearch::test_search_with_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L237) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestSearch::test_search_results_sorted_by_cosine_score_descending`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L249) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestQuery::test_query_all`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L263) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestQuery::test_query_with_limit`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L269) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestQuery::test_query_id_in_list`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L275) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestQuery::test_query_range_expression`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L285) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestQuery::test_query_varchar_like_prefix`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L296) | 范围外 | 过滤表达式（`varchar like "str_00%"`）、HNSW |
| [`TestQuery::test_query_bool_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L308) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestQuery::test_query_not_in`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L319) | 范围外 | 过滤表达式（`id not in [0, 1, 2]`）、HNSW |
| [`TestQuery::test_get_by_ids`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L332) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestQuery::test_get_missing_ids_returns_empty`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L338) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestQuery::test_query_output_fields_subset`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L344) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestDelete::test_delete_by_ids`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L361) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestDelete::test_delete_by_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L370) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestDelete::test_delete_then_search_excludes_deleted`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L379) | 范围外 | delete、HNSW |
| [`TestDelete::test_delete_nonexistent_pk_no_error`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L388) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestUpsert::test_upsert_existing_pk_overwrites`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L401) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestUpsert::test_upsert_new_pk_inserts`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L418) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestUpsert::test_upsert_multiple_times`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L435) | 已复制 | 恢复 HNSW 原定义（0014，按 FLAT 执行，无需 faiss） |
| [`TestPartition::test_partition_lifecycle`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L459) | 范围外 | 分区 |
| [`TestPartition::test_partition_insert_and_search_scoped`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L468) | 范围外 | 分区、HNSW |
| [`TestIndexLifecycle::test_index_create_load_release_drop_cycle`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L507) | 范围外 | DropIndex；断言索引类型为 HNSW |
| [`TestDynamicField::test_dynamic_field_insert_and_query`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L551) | 已复制 | 顶层动态字段过滤，函数体保持原文 |
| [`TestNullableField::test_nullable_varchar_insert_and_query`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L585) | 待复用 | 过滤表达式（`title like "t%"`）、nullable |
| [`TestCollectionLifecycle::test_create_describe_drop`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L620) | 已复制 |  |
| [`TestCollectionLifecycle::test_create_duplicate_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L628) | 已复制 |  |
| [`TestCollectionLifecycle::test_list_multiple_collections`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat.py#L634) | 已复制 |  |

### [test_milvus_compat_crud.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py)

52 条：已复制 4，范围外 5，待复用 43。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`TestInsert::test_insert_basic`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L75) | 待复用 | 过滤表达式（`id >= 0`）、nullable |
| [`TestInsert::test_insert_empty_list`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L80) | 待复用 | 过滤表达式（`id >= 0`）、nullable |
| [`TestInsert::test_insert_missing_vector_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L85) | 待复用 | nullable |
| [`TestInsert::test_insert_dim_mismatch_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L90) | 待复用 | nullable |
| [`TestInsert::test_insert_extra_field_no_dynamic_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L95) | 待复用 | nullable |
| [`TestInsert::test_insert_with_dynamic_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L102) | 待复用 | 过滤表达式（`id == 1`）、nullable |
| [`TestInsert::test_insert_string_pk`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L111) | 已复制 |  |
| [`TestUpsert::test_upsert_as_insert`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L130) | 待复用 | 过滤表达式（`id >= 0`）、upsert、nullable |
| [`TestUpsert::test_upsert_overwrites_existing`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L140) | 待复用 | 过滤表达式（`id == 1`）、upsert、nullable |
| [`TestUpsert::test_upsert_multiple_times`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L152) | 待复用 | 过滤表达式（`id == 1`）、upsert、nullable |
| [`TestUpsert::test_upsert_with_dynamic_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L163) | 待复用 | 过滤表达式（`id == 1`）、upsert、nullable |
| [`TestUpsert::test_upsert_duplicate_pk_in_batch`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L175) | 待复用 | 过滤表达式（`id == 1`）、upsert、nullable |
| [`TestDelete::test_delete_by_ids`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L192) | 待复用 | delete、nullable |
| [`TestDelete::test_delete_by_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L198) | 待复用 | 过滤表达式（`id < 10`）、delete、nullable |
| [`TestDelete::test_delete_then_search_excludes`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L204) | 待复用 | delete、nullable |
| [`TestDelete::test_delete_all_then_query_empty`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L212) | 待复用 | 过滤表达式（`id >= 0`）、delete、nullable |
| [`TestQuery::test_query_default`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L224) | 待复用 | 过滤表达式（`id >= 0`）、nullable |
| [`TestQuery::test_query_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L229) | 待复用 | 过滤表达式（`id == 0`）、nullable |
| [`TestQuery::test_query_output_fields_wildcard`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L236) | 待复用 | 过滤表达式（`id == 0`）、nullable |
| [`TestQuery::test_query_empty_collection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L244) | 待复用 | 过滤表达式（`id >= 0`）、nullable |
| [`TestQuery::test_query_empty_in_list`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L249) | 待复用 | nullable |
| [`TestQuery::test_query_not_in`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L255) | 待复用 | 过滤表达式（`id not in [0, 1]`）、nullable |
| [`TestQuery::test_query_not_in_empty_returns_all`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L262) | 待复用 | 过滤表达式（`id not in []`）、nullable |
| [`TestQuery::test_query_with_limit`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L269) | 待复用 | 过滤表达式（`id >= 0`）、nullable |
| [`TestQuery::test_query_pagination`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L274) | 待复用 | 过滤表达式（`id >= 0`）、nullable |
| [`TestQuery::test_query_offset_beyond_total`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L286) | 待复用 | 过滤表达式（`id >= 0`）、nullable |
| [`TestQuery::test_query_by_bool_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L292) | 待复用 | 过滤表达式（`active == true`）、nullable |
| [`TestQuery::test_query_by_float_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L299) | 待复用 | 过滤表达式（`score > 0.5`）、nullable |
| [`TestQuery::test_query_multi_logical`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L306) | 待复用 | 过滤表达式（`id >= 10 and id < 20 and active == true`）、nullable |
| [`TestQuery::test_query_like`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L316) | 待复用 | 过滤表达式（`title like "doc_1%"`）、nullable |
| [`TestQuery::test_query_dup_pk_returns_latest`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L323) | 待复用 | 过滤表达式（`id == 1`）、nullable |
| [`TestQuery::test_query_without_loading_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L335) | 待复用 | 过滤表达式（`id >= 0`）、nullable |
| [`TestQuery::test_query_not_exist_collection_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L346) | 已复制 |  |
| [`TestGet::test_get_basic`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L357) | 待复用 | nullable |
| [`TestGet::test_get_nonexistent_ids`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L362) | 待复用 | nullable |
| [`TestGet::test_get_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L367) | 待复用 | nullable |
| [`TestSearch::test_search_basic`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L379) | 待复用 | nullable |
| [`TestSearch::test_search_with_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L388) | 待复用 | 过滤表达式（`id >= 100`）、nullable |
| [`TestSearch::test_search_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L396) | 待复用 | nullable |
| [`TestSearch::test_search_l2_metric`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L405) | 待复用 | nullable |
| [`TestSearch::test_search_offset`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L417) | 待复用 | nullable |
| [`TestSearch::test_search_batch_queries`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L428) | 待复用 | nullable |
| [`TestSearch::test_search_string_pk`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L437) | 已复制 |  |
| [`TestSearch::test_search_nonexistent_collection_raises`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L451) | 已复制 |  |
| [`TestPartition::test_query_specific_partition`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L461) | 范围外 | 过滤表达式（`id >= 0`）、分区、nullable |
| [`TestPartition::test_query_multiple_partitions`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L480) | 范围外 | 过滤表达式（`id >= 0`）、分区、nullable |
| [`TestPartition::test_query_empty_partition`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L498) | 范围外 | 过滤表达式（`id >= 0`）、分区、nullable |
| [`TestDefaultValue::test_insert_with_default_value`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L515) | 范围外 | 过滤表达式（`id == 1`）、default value |
| [`TestDefaultValue::test_insert_override_default_value`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L536) | 范围外 | 过滤表达式（`id == 1`）、default value |
| [`TestNullable::test_insert_null_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L560) | 待复用 | 过滤表达式（`id == 1`）、nullable |
| [`TestNullable::test_query_is_null`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L569) | 待复用 | 过滤表达式（`title is null`）、nullable |
| [`TestNullable::test_query_is_not_null`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_crud.py#L578) | 待复用 | 过滤表达式（`title is not null`）、nullable |

### [test_milvus_compat_search.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py)

16 条：已复制 7，范围外 5，待复用 4。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`TestSearchJSON::test_search_json_comparison`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L53) | 范围外 | 过滤表达式（`info["number"] >= 50`） |
| [`TestSearchJSON::test_search_json_nested`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L60) | 范围外 | 过滤表达式（`info["nested"]["a"] >= 500`） |
| [`TestSearchJSON::test_search_json_string_eq`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L67) | 范围外 | 过滤表达式（`info["tag"] == "cat_0"`） |
| [`TestSearchJSON::test_query_json_nested_like`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L75) | 范围外 | 过滤表达式（`info["nested"]["b"] like "nested_1%"`） |
| [`TestSearchPagination::test_paginated_search_matches_full`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L105) | 已复制 |  |
| [`TestSearchPagination::test_search_offset_beyond_total`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L116) | 已复制 |  |
| [`TestSearchPagination::test_search_pagination_with_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L121) | 已复制 |  |
| [`TestSearchPagination::test_search_pagination_in_partition`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L134) | 范围外 | 分区 |
| [`TestSearchTextMatch::test_search_with_text_match_single_token`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L180) | 已复制 |  |
| [`TestSearchTextMatch::test_search_with_text_match_multi_token`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L188) | 已复制 |  |
| [`TestSearchTextMatch::test_query_with_text_match`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L196) | 已复制 |  |
| [`TestSearchTextMatch::test_search_text_match_combined_with_scalar`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L203) | 已复制 |  |
| [`TestUpsertViaGRPC::test_upsert_overwrites`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L239) | 待复用 | 过滤表达式（`id == 1`）、upsert、nullable |
| [`TestUpsertViaGRPC::test_upsert_new_pk_as_insert`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L250) | 待复用 | 过滤表达式（`id == 3`）、upsert、nullable |
| [`TestUpsertViaGRPC::test_upsert_then_search`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L258) | 待复用 | upsert、nullable |
| [`TestUpsertViaGRPC::test_upsert_multiple_times`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_search.py#L270) | 待复用 | 过滤表达式（`id == 1`）、upsert、nullable |

### [test_milvus_compat_v3.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py)

26 条：已复制 22，范围外 1，待复用 3。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`TestVarcharPK::test_search_varchar_pk_equality`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L129) | 已复制 |  |
| [`TestVarcharPK::test_query_varchar_pk_like_prefix`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L147) | 已复制 | 0014 切片 B，保留参照原用例 |
| [`TestVarcharPK::test_upsert_varchar_pk`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L165) | 已复制 |  |
| [`TestPaginationConsistency::test_paginated_search_matches_full`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L195) | 已复制 |  |
| [`TestPaginationConsistency::test_offset_beyond_count_returns_empty`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L222) | 已复制 |  |
| [`TestPaginationConsistency::test_search_pagination_with_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L235) | 已复制 |  |
| [`TestPartitionPagination::test_search_in_partition_returns_only_partition_data`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L270) | 范围外 | 分区 |
| [`TestJsonFieldFilters::test_query_json_nested_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L330) | 已复制 | 0014 切片 B，保留参照原用例 |
| [`TestJsonFieldFilters::test_search_json_string_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L346) | 已复制 | 0014 切片 B，保留参照原用例 |
| [`TestMultiNullableTypes::test_query_multi_null_checks`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L398) | 待复用 | 过滤表达式（`int_val is null and text is not null`）、nullable |
| [`TestMultiNullableTypes::test_query_or_with_nullable`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L419) | 待复用 | 过滤表达式（`int_val is null or float_val > 2.0`）、nullable |
| [`TestStringInFilter::test_search_varchar_in_list`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L452) | 已复制 | 0014 切片 B，保留参照原用例 |
| [`TestStringInFilter::test_query_varchar_not_in`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L467) | 已复制 | 0014 切片 B，保留参照原用例 |
| [`TestMixedFilter::test_search_mixed_int_varchar`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L489) | 已复制 |  |
| [`TestDistanceOrdering::test_cosine_scores_descending`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L512) | 已复制 |  |
| [`TestDistanceOrdering::test_self_query_cosine_score_near_one`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L523) | 已复制 |  |
| [`TestDeleteAllNullable::test_delete_all_then_verify_empty`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L541) | 待复用 | 过滤表达式（`id >= 0`）、delete、nullable |
| [`TestChainedRange::test_query_range_both_bounds`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L590) | 已复制 |  |
| [`TestGetWithOutputFields::test_get_explicit_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L611) | 已复制 |  |
| [`TestFilterZeroMatch::test_search_filter_no_match`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L631) | 已复制 |  |
| [`TestFilterZeroMatch::test_query_filter_no_match`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L643) | 已复制 |  |
| [`TestAutoIdViaGrpc::test_auto_id_insert_returns_ids`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L660) | 已复制 |  |
| [`TestMultiQuerySearch::test_multi_nq_self_query`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L698) | 已复制 |  |
| [`TestVarcharEmptyComparison::test_varchar_gte_empty_matches_all`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L718) | 已复制 |  |
| [`TestGetPartialMiss::test_get_mixed_existing_and_missing`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L736) | 已复制 |  |
| [`TestGetPartialMiss::test_get_all_missing`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v3.py#L744) | 已复制 |  |

### [test_milvus_lite_compat.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_lite_compat.py)

7 条：已复制 6，依赖内部模块 1。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`TestServerManager::test_start_and_get_uri`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_lite_compat.py#L23) | 已复制 |  |
| [`TestServerManager::test_reuse_same_path`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_lite_compat.py#L36) | 已复制 |  |
| [`TestServerManager::test_different_paths`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_lite_compat.py#L47) | 已复制 |  |
| [`TestServerManager::test_release_server`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_lite_compat.py#L57) | 依赖内部模块 | 断言私有属性 `mgr._servers`（[L63](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_lite_compat.py#L63)） |
| [`TestPymilvusIntegration::test_full_lifecycle_via_server_manager`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_lite_compat.py#L69) | 已复制 |  |
| [`TestPymilvusIntegration::test_shorthand_create_collection`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_lite_compat.py#L134) | 已复制 |  |
| [`TestPymilvusIntegration::test_dot_db_uri_via_pymilvus`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_lite_compat.py#L155) | 已复制 |  |

### [test_offset.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py)

8 条：已复制 3，依赖内部模块 5。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`TestOffsetEngine::test_search_offset_skips_top`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L42) | 依赖内部模块 | 导入内部模块（[L26](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L26)、[L29](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L29)） |
| [`TestOffsetEngine::test_search_offset_zero_is_default`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L56) | 依赖内部模块 | 导入内部模块（[L26](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L26)、[L29](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L29)） |
| [`TestOffsetEngine::test_search_offset_beyond_count`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L64) | 依赖内部模块 | 导入内部模块（[L26](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L26)、[L29](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L29)） |
| [`TestOffsetEngine::test_query_offset`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L71) | 依赖内部模块 | 导入内部模块（[L26](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L26)、[L29](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L29)） |
| [`TestOffsetEngine::test_query_offset_without_limit`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L83) | 依赖内部模块 | 导入内部模块（[L26](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L26)、[L29](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L29)） |
| [`test_grpc_search_offset`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L111) | 已复制 |  |
| [`test_grpc_query_offset`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L124) | 已复制 |  |
| [`test_grpc_search_offset_empty`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_offset.py#L135) | 已复制 |  |

### [test_p0_features.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py)

10 条：已复制 6，范围外 4。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_alias_lifecycle_and_alias_reads`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py#L16) | 已复制 |  |
| [`test_truncate_collection_preserves_schema`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py#L49) | 已复制 |  |
| [`test_list_indexes_returns_index_names`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py#L68) | 已复制 |  |
| [`test_get_partition_stats`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py#L82) | 范围外 | 分区 |
| [`test_truncate_preserves_metadata_and_clears_mutation_history`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py#L103) | 已复制 |  |
| [`test_truncate_released_collection_then_flush`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py#L156) | 已复制 |  |
| [`test_truncate_is_database_isolated`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py#L172) | 已复制 |  |
| [`test_collection_stats_follow_upsert_delete_flush_and_truncate`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py#L195) | 已复制 |  |
| [`test_partition_stats_follow_upsert_delete_and_flush`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py#L231) | 范围外 | delete、upsert、分区、flush |
| [`test_statistics_missing_resources_raise`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_p0_features.py#L273) | 范围外 | 分区 |

### [test_grpc_collection_properties.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_properties.py)

4 条：已复制 4。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_collection_properties_set_replace_and_delete`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_properties.py#L23) | 已复制 |  |
| [`test_alter_missing_collection_has_no_side_effect`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_properties.py#L42) | 已复制 |  |
| [`test_collection_properties_via_alias`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_properties.py#L53) | 已复制 |  |
| [`test_collection_properties_are_database_isolated`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_collection_properties.py#L68) | 已复制 |  |

### [test_grpc_database.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py)（0023 B）

23 条：已复制 23（原有 6 个用到数据库 `timezone` 属性的用例随 0025 第 4 步复制）。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_database_lifecycle`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L61) | 已复制 |  |
| [`test_create_database_with_timezone_property`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L72) | 已复制 |  |
| [`test_alter_database_timezone_property`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L81) | 已复制 |  |
| [`test_drop_database_timezone_property`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L94) | 已复制 |  |
| [`test_alter_missing_database_properties_fails_without_changes`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L114) | 已复制 |  |
| [`test_drop_missing_database_properties_fails_without_changes`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L139) | 已复制 |  |
| [`test_default_database_exists`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L161) | 已复制 |  |
| [`test_create_default_database_fails_and_default_remains`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L166) | 已复制 |  |
| [`test_create_duplicate_database_fails_and_database_remains`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L177) | 已复制 |  |
| [`test_unsafe_database_name_create_and_drop_fail_without_changes`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L191) | 已复制 |  |
| [`test_database_name_over_255_bytes_create_fails_without_changes`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L207) | 已复制 |  |
| [`test_missing_database_operation_fails_without_changes`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L224) | 已复制 |  |
| [`test_drop_default_database_fails_and_default_remains`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L243) | 已复制 |  |
| [`test_drop_nonempty_database_fails_and_collection_remains`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L254) | 已复制 |  |
| [`test_using_database_routes_collection_metadata`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L270) | 已复制 |  |
| [`test_same_collection_name_data_isolated_by_database`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L285) | 已复制 |  |
| [`test_collection_name_can_match_database_name`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L322) | 已复制 |  |
| [`test_same_collection_name_isolated_between_nondefault_databases`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L338) | 已复制 |  |
| [`test_rename_collection_stays_in_current_database`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L374) | 已复制 |  |
| [`test_nondefault_database_query_and_search_data_isolated`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L410) | 已复制 |  |
| [`test_client_db_name_connects_directly_to_database`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L458) | 已复制 |  |
| [`test_same_alias_isolated_by_database`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L478) | 已复制 |  |
| [`test_using_database_rejects_non_string_without_changing_default_state`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_database.py#L528) | 已复制 |  |

### [test_boost_ranker.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_boost_ranker.py)（0026）

8 条：已复制 8。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| `test_search_with_boost_ranker_filter` | 已复制 | 第 1 步 |
| `test_search_with_boost_ranker_preserves_vector_output` | 已复制 | 第 1 步 |
| `test_search_with_boost_ranker_filter_field_not_output` | 已复制 | 第 1 步 |
| `test_hybrid_top_level_boost_ranker_filter_field_not_output` | 已复制 | 第 3 步 |
| `test_search_with_boost_ranker_function_score_modes` | 已复制 | 第 1 步 |
| `test_search_boost_ranker_with_search_filter_and_limit` | 已复制 | 第 1 步 |
| `test_search_boost_ranker_score_affected` | 已复制 | 第 1 步 |
| `test_search_boost_ranker_invalid_params`（参数化 3 条） | 已复制 | 第 1 步 |

### [test_hybrid_search.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py)（0026）

20 条：已复制 12，依赖内部模块 8。0031 起本地副本改为从 `1320d26` 复制：该版本中依赖 BM25 的用例直接以文本检索，不再导入 3.x 的 `milvus_lite.analyzer`。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_weighted_basic`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L101) | 依赖内部模块 | `TestRerankerUnit`：导入 3.x 的 `milvus_lite.adapter.grpc.reranker` |
| [`test_rrf_basic`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L119) | 依赖内部模块 | 同上 |
| [`test_weighted_empty`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L134) | 依赖内部模块 | 同上 |
| [`test_rrf_single_route`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L139) | 依赖内部模块 | 同上 |
| [`test_offset`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L149) | 依赖内部模块 | 同上 |
| [`test_chain_score_conversion_keeps_ip_direction`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L159) | 依赖内部模块 | 导入 3.x 的 `servicer._hit_score_for_chain` |
| [`test_hybrid_weighted_dense_bm25`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L172) | 已复制 | 0031；`1320d26` 中已不导入内部模块 |
| [`test_hybrid_top_level_function_score_weighted`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L212) | 已复制 | 0031；`1320d26` 中已不导入内部模块 |
| [`test_hybrid_top_level_decay_uses_hidden_input_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L252) | 已复制 | 第 3 步 |
| [`test_hybrid_top_level_model_uses_hidden_input_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L298) | 依赖内部模块 | 替换 3.x 的 `milvus_lite.rerank.factory.create_rerank_provider` |
| [`test_search_top_level_decay_uses_hidden_input_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L359) | 已复制 | 第 2 步 |
| [`test_search_top_level_model_uses_hidden_input_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L401) | 依赖内部模块 | 替换 3.x 的 `milvus_lite.rerank.factory.create_rerank_provider` |
| [`test_hybrid_rrf_dense_bm25`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L458) | 已复制 | 0031；`1320d26` 中已不导入内部模块 |
| [`test_hybrid_search_honors_primary_key_projection`](https://github.com/milvus-io/milvus-lite/blob/1320d26ec3d88b23b525e774df6e3c8e7c208f81/tests/adapter/test_hybrid_search.py#L96) | 已复制 | 取自 `1320d26`；0031（参数化 2 条） |
| [`test_hybrid_output_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L495) | 已复制 | 0031 |
| [`test_hybrid_group_by_hidden_field_not_output`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L521) | 已复制 | 0031 |
| [`test_hybrid_with_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L550) | 已复制 | 0031 |
| [`test_hybrid_timestamptz_timezone_and_time_fields`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L576) | 已复制 | 第 3 步 |
| [`test_hybrid_single_route_same_as_search`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L623) | 已复制 | 0031 |
| [`test_hybrid_bm25_no_explicit_metric`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_hybrid_search.py#L685) | 已复制 | 0031 |

### [test_grpc_fts.py](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_grpc_fts.py)（0031）

7 条：已复制 7。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_create_collection_with_bm25`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_grpc_fts.py#L20) | 已复制 | 0031 |
| [`test_describe_collection_shows_functions`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_grpc_fts.py#L45) | 已复制 | 0031 |
| [`test_insert_with_bm25_function`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_grpc_fts.py#L108) | 已复制 | 0031 |
| [`test_bm25_search_via_grpc`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_grpc_fts.py#L119) | 已复制 | 0031 |
| [`test_text_match_filter_via_grpc`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_grpc_fts.py#L147) | 已复制 | 0031 |
| [`test_text_match_multi_token_via_grpc`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_grpc_fts.py#L163) | 已复制 | 0031 |
| [`test_text_match_with_dense_search`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_grpc_fts.py#L179) | 已复制 | 0031 |

### [test_milvus_fts_compat.py](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py)（0031）

14 条：已复制 14。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_bm25_auto_generation`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L94) | 已复制 | 0031 |
| [`test_bm25_search_text_query`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L106) | 已复制 | 0031 |
| [`test_bm25_search_relevance_ordering`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L129) | 已复制 | 0031 |
| [`test_text_match_single_token`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L151) | 已复制 | 0031 |
| [`test_text_match_multi_token_or`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L164) | 已复制 | 0031 |
| [`test_text_match_no_results`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L178) | 已复制 | 0031 |
| [`test_text_match_with_dense_search`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L193) | 已复制 | 0031 |
| [`test_text_match_and_scalar_filter`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L208) | 已复制 | 0031 |
| [`test_bm25_search_with_filter`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L229) | 已复制 | 0031 |
| [`test_bm25_search_after_flush`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L251) | 已复制 | 0031 |
| [`test_upsert_updates_bm25`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L274) | 已复制 | 0031 |
| [`test_delete_excludes_from_bm25`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L311) | 已复制 | 0031 |
| [`test_bm25_multiple_queries`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L335) | 已复制 | 0031 |
| [`test_bm25_output_fields`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_fts_compat.py#L359) | 已复制 | 0031 |

### [test_multi_index.py](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_multi_index.py)（0031）

7 条：已复制 3，依赖内部模块 4。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_create_two_indexes`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_multi_index.py#L55) | 依赖内部模块 | `TestMultiIndexEngine`：直接构造 3.x 的 `milvus_lite.engine.collection.Collection` |
| [`test_load_builds_both`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_multi_index.py#L71) | 依赖内部模块 | `TestMultiIndexEngine`：直接构造 3.x 的 `milvus_lite.engine.collection.Collection` |
| [`test_drop_one_keeps_other`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_multi_index.py#L95) | 依赖内部模块 | `TestMultiIndexEngine`：直接构造 3.x 的 `milvus_lite.engine.collection.Collection` |
| [`test_get_index_info_per_field`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_multi_index.py#L112) | 依赖内部模块 | `TestMultiIndexEngine`：直接构造 3.x 的 `milvus_lite.engine.collection.Collection` |
| [`test_grpc_multi_index_create`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_multi_index.py#L148) | 已复制 | 0031 |
| [`test_grpc_multi_index_search_both`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_multi_index.py#L165) | 已复制 | 0031 |
| [`test_grpc_drop_one_index`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_multi_index.py#L186) | 已复制 | 0031 |

### [test_sparse_field_contract.py](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_sparse_field_contract.py)（`1320d26` 新增）（0031）

7 条：已复制 6，依赖内部模块 1。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_pymilvus_sparse_ip_scores_and_field_default`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_sparse_field_contract.py#L49) | 已复制 | 0031（参数化 4 条） |
| [`test_pymilvus_bm25_omitted_metric_uses_its_own_index`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_sparse_field_contract.py#L61) | 已复制 | 0031 |
| [`test_pymilvus_rejects_invalid_field_input_metric_combinations`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_sparse_field_contract.py#L74) | 已复制 | 0031（参数化 4 条） |
| [`test_hybrid_sparse_ip_route_preserves_inner_product_ranking`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_sparse_field_contract.py#L81) | 已复制 | 0031 |
| [`test_hybrid_resolves_sparse_and_bm25_defaults_independently`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_sparse_field_contract.py#L89) | 已复制 | 0031 |
| [`test_invalid_hybrid_route_fails_entire_request`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_sparse_field_contract.py#L100) | 已复制 | 0031 |
| [`test_search_decoder_preserves_metric_omission`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_sparse_field_contract.py#L111) | 依赖内部模块 | 调用 3.x 翻译层的 `parse_search_request` |

### [test_group_by.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py)（0024）

11 条：已复制 5，依赖内部模块 6。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_group_by_varchar`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L58) | 依赖内部模块 | 3.x 内部 `Collection`（`milvus_lite.engine.collection`）的引擎层用例 |
| [`test_group_by_int64`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L75) | 依赖内部模块 | 3.x 内部 `Collection`（`milvus_lite.engine.collection`）的引擎层用例 |
| [`test_group_size`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L90) | 依赖内部模块 | 3.x 内部 `Collection`（`milvus_lite.engine.collection`）的引擎层用例 |
| [`test_strict_group_size_true`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L110) | 依赖内部模块 | 3.x 内部 `Collection`（`milvus_lite.engine.collection`）的引擎层用例 |
| [`test_strict_group_size_false`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L129) | 依赖内部模块 | 3.x 内部 `Collection`（`milvus_lite.engine.collection`）的引擎层用例 |
| [`test_no_group_by_backward_compat`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L146) | 依赖内部模块 | 3.x 内部 `Collection`（`milvus_lite.engine.collection`）的引擎层用例 |
| [`test_grpc_group_by_basic`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L186) | 已复制 |  |
| [`test_grpc_group_by_group_size`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L201) | 已复制 |  |
| [`test_grpc_group_by_strict`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L218) | 已复制 |  |
| [`test_grpc_group_by_with_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L237) | 已复制 |  |
| [`test_grpc_group_by_nullable_varchar`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_group_by.py#L253) | 已复制 |  |

### [test_grpc_timestamptz_milvus_compat.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py)（0025）

16 条：已复制 16。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_milvus_client_timestamptz_utc_insert_query`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L57) | 已复制 |  |
| [`test_milvus_client_timestamptz_query_operators_and_interval`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L75) | 已复制 |  |
| [`test_milvus_client_timestamptz_default_value`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L116) | 已复制 |  |
| [`test_milvus_client_timestamptz_default_value_uses_collection_timezone`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L133) | 已复制 |  |
| [`test_milvus_client_timestamptz_search_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L151) | 已复制 |  |
| [`test_milvus_client_timestamptz_insert_delete_upsert_flush`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L171) | 已复制 |  |
| [`test_milvus_client_timestamptz_invalid_time_format`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L195) | 已复制 |  |
| [`test_milvus_client_timestamptz_upstream_edge_cases`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L210) | 已复制 |  |
| [`test_milvus_client_timestamptz_feb_29`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L234) | 已复制 |  |
| [`test_milvus_client_timestamptz_request_timezone_filter_matrix`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L250) | 已复制 |  |
| [`test_milvus_client_timestamptz_collection_timezone_property`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L295) | 已复制 |  |
| [`test_milvus_client_timestamptz_alter_collection_timezone`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L347) | 已复制 |  |
| [`test_milvus_client_timestamptz_alter_collection_timezone_after_insert`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L380) | 已复制 |  |
| [`test_milvus_client_timestamptz_database_timezone_default`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L422) | 已复制 |  |
| [`test_milvus_client_timestamptz_different_time_expressions`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L456) | 已复制 |  |
| [`test_milvus_client_timestamptz_different_timezone_query`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_timestamptz_milvus_compat.py#L497) | 已复制 |  |

### [test_milvus_sparse_compat.py](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py)（0030，`1320d26` 新增）

18 条：已复制 15（参数化展开后 27 条），范围外 3。上游改编自 Milvus 的 tests/python_client。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_sparse_search_default`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L135) | 已复制 |  |
| [`test_sparse_search_with_filter`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L147) | 已复制 |  |
| [`test_sparse_search_output_field`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L156) | 已复制 |  |
| [`test_sparse_search_different_nq`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L170) | 已复制 |  |
| [`test_sparse_search_invalid_metric_type`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L178) | 已复制 |  |
| [`test_sparse_invalid_metric_upstream_error_contract`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L193) | 范围外 | 断言上游 Milvus 的错误码 1100 与原文，3.x 与本实现都不满足；上游以 strict xfail 记录，与本仓零跳过门槛冲突。本实现的对应行为由同文件的 `test_sparse_search_invalid_metric_type` / `test_sparse_index_rejects_unsupported_metric` 断言 |
| [`test_sparse_index_rejects_unsupported_metric`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L214) | 已复制 |  |
| [`test_sparse_invalid_index_metric_upstream_error_contract`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L227) | 范围外 | 断言上游 Milvus 的错误码 1100 与原文，3.x 与本实现都不满足；上游以 strict xfail 记录，与本仓零跳过门槛冲突。本实现的对应行为由同文件的 `test_sparse_search_invalid_metric_type` / `test_sparse_index_rejects_unsupported_metric` 断言 |
| [`test_sparse_index_dim`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L238) | 已复制 |  |
| [`test_sparse_search_after_delete`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L247) | 已复制 |  |
| [`test_ip_topk_and_score_order`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L260) | 已复制 |  |
| [`test_sparse_query_without_matches`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L271) | 已复制 |  |
| [`test_sparse_index_search_after_reload`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L278) | 已复制 |  |
| [`test_sparse_search_high_filter_ratio`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L296) | 已复制 |  |
| [`test_sparse_search_iterator`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L308) | 已复制 |  |
| [`test_sparse_range_search`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L333) | 已复制 |  |
| [`test_sparse_upsert_preserves_count_and_updates_scores`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L348) | 已复制 |  |
| [`test_sparse_scipy_insert_and_search`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_sparse_compat.py#L366) | 范围外 | 不复制：验证的是客户端编码，需要 scipy，本仓不为一条用例在开发环境与 CI 引入它；pymilvus 把 scipy 矩阵编码成与 dict 相同的字节，服务端路径由同文件其他用例、差分与 Rust 组件测试覆盖。需要时在仓库外带 scipy 的环境手工运行 |

### [test_milvus_compat_v2.py](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_compat_v2.py)（0032，只列算术 4 条）

4 条：已复制 4。只拆出 `TestArithmeticFilters`；文件其余 20 条仍按「整个文件不复用的文件」记录。0032「实施步骤」列了其中 3 条，同类的 `test_multiply_in_filter` 一并复制。共享的 `_create_loaded_nullable` 建 HNSW 定义（按 0014 接受、检索按 FLAT 执行）并写入 nullable 的 FLOAT / VARCHAR。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_multiply_in_filter`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_compat_v2.py#L245) | 已复制 | `score * 100 > 50` |
| [`test_add_in_filter`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_compat_v2.py#L258) | 已复制 | `int_val + 10 > 50` |
| [`test_divide_in_filter`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_compat_v2.py#L271) | 已复制 | `int_val / 10 >= 5` |
| [`test_arithmetic_in_search_filter`](https://github.com/milvus-io/milvus-lite/blob/1320d26/tests/adapter/test_milvus_compat_v2.py#L284) | 已复制 | Search 的 `score * 100 > 80` |

### [test_grpc_geometry.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_geometry.py)（0034）

8 条：已复制 8。文件在 `1320d26` 与 v3.2.1 相同。上游按 pymilvus 是否有 GEOMETRY 类型跳过的 `skipif` 去掉：支持的两条 pymilvus 线都有这个类型。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_milvus_client_geometry_create_insert_query`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_geometry.py#L60) | 已复制 | 原文读回 |
| [`test_milvus_client_geometry_spatial_predicates`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_geometry.py#L77) | 已复制 | `ST_WITHIN`、`ST_CONTAINS`、`ST_INTERSECTS` |
| [`test_milvus_client_geometry_search_filter`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_geometry.py#L104) | 已复制 | Search 的 `ST_WITHIN` 与输出 |
| [`test_milvus_client_geometry_nullable_and_isvalid`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_geometry.py#L126) | 已复制 | `is null` 与 `ST_ISVALID` |
| [`test_milvus_client_geometry_default_value`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_geometry.py#L141) | 已复制 | 缺省与显式 `None` 取默认值 |
| [`test_milvus_client_geometry_dwithin`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_geometry.py#L157) | 已复制 | `ST_DWITHIN` |
| [`test_milvus_client_geometry_invalid_wkt_rejected`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_geometry.py#L175) | 已复制 | 无效 WKT 写入被拒绝；上游只按宽松的正则匹配异常，原样保留，错误码与文案由差分对照 |
| [`test_milvus_client_geometry_filter_on_non_geometry_field_rejected`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_geometry.py#L183) | 已复制 | VARCHAR 字段上的几何谓词被拒绝；宽松匹配同上 |

## [test_grpc_compaction.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_compaction.py)

2 条：已复制 2。自动维护及两个应答 RPC 的合同见 [0010](../../../docs/decisions/0010-compaction-and-tombstone-gc.md)；Completed 是兼容应答，不表示后台维护已排空。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| `test_compact_empty_collection_reports_completed` | 已复制 | 空集合应答 |
| `test_compact_preserves_logical_rows_and_search` | 已复制 | 更新、删除与检索结果保持 |

## 范围外功能的 `UNIMPLEMENTED` 断言

范围外的用例不复制，也不用 skip 占位。下表保留 M1 当时的断言分类；0014 / 0015 / 0016 已接入的功能不再 UNIMPLEMENTED（几何谓词随 0034 接入，表中用例里的 `st_isvalid(id)` 现在断言类型错误），当前范围以相应决策和测试为准：

| 功能 | 用例 |
| --- | --- |
| 0014、0025 与 0032 之外的过滤构造（几何谓词） | [test_grpc_translation.py](../test_grpc_translation.py) 的 `test_search_m1_unsupported`、`test_query_m1_unsupported`、`test_pymilvus_entry_points_remaining_unsupported` |
| Query / search iterator V1 | 0016 A / B 接续；V2 不增加服务端实现 |
| 分区 RPC；写入、检索、查询指定 `_default` 以外的分区；partition key | `test_insert_m1_unsupported`、`test_search_m1_unsupported`、`test_query_m1_unsupported`、`test_pymilvus_entry_points_remaining_unsupported` |
| 跨数据库改名（数据库 RPC 本身已由 0023 B 实现；数据库 `timezone` 属性已由 0025 实现） | 差分测试 `tests/differential/test_databases.py` 与 `test_rename.py` 的预期差异断言 |
| schema：`ARRAY<GEOMETRY>`（GEOMETRY 字段已由 0034 实现）、`ARRAY<TIMESTAMPTZ>`、nullable 稠密向量、向量默认值、JSON/嵌套 ARRAY 元素、function | `test_create_collection_remaining_unsupported`、`test_pymilvus_entry_points_remaining_unsupported` |
| 写入 null 值 | `test_insert_m1_unsupported` |
| 修改 schema | `test_pymilvus_entry_points_remaining_unsupported` |
| rerank 的 model provider（含与 group_by 同时出现） | `test_search_m1_unsupported`、`test_pymilvus_entry_points_remaining_unsupported` |
| FLAT、BRUTE_FORCE、AUTOINDEX 以外的索引类型 | `test_create_index_m1_unsupported` |
| DropIndex | `test_pymilvus_entry_points_remaining_unsupported` |
| GetCompactionPlans | [test_server_manager.py](../test_server_manager.py) 的 `test_unimplemented_rpc_reason` |
| snapshot 等其余未列出的 RPC 与 service | `test_unimplemented_rpc_reason`（未实现的 RPC 统一由 [guard.rs](../../../crates/grpc/src/guard.rs) 处理） |

### [test_grpc_expr_template.py](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_grpc_expr_template.py)（0054）

9 条：已复制 9，取自 `b9de7db`。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_query_scalar_and_array_templates`](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_grpc_expr_template.py#L82) | 已复制 |  |
| [`test_search_with_template_filter`](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_grpc_expr_template.py#L93) | 已复制 |  |
| [`test_float_and_bool_templates`](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_grpc_expr_template.py#L105) | 已复制 |  |
| [`test_string_values_are_quoted_not_injected`](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_grpc_expr_template.py#L115) | 已复制 |  |
| [`test_delete_with_template`](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_grpc_expr_template.py#L133) | 已复制 |  |
| [`test_get_by_pk_fast_path_with_array_template`](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_grpc_expr_template.py#L143) | 已复制 |  |
| [`test_count_star_with_template`](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_grpc_expr_template.py#L153) | 已复制 |  |
| [`test_hybrid_search_per_route_template`](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_grpc_expr_template.py#L163) | 已复制 |  |
| [`test_missing_template_value_is_an_error`](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_grpc_expr_template.py#L182) | 已复制 |  |

## 整个文件不复用的文件

以下文件没有 M1 范围内的用例，整个文件记一行原因。

| 文件 | 用例 | 原因 |
| --- | --- | --- |
| [test_against_milvus.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_against_milvus.py) | 17 | 连接真实的 Milvus 服务（`MILVUS_URI`），不针对 milvus-lite |
| [test_array_field.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_array_field.py) | 9 | 0015 B 后 gRPC 用例待复用；其中 7 条依赖内部模块，仍不直接复制 |
| [test_array_milvus.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_array_milvus.py) | 22 | 0015 B 已通过固定外部套件，待复用 |
| [test_expr_template.py](https://github.com/milvus-io/milvus-lite/blob/b9de7db/tests/adapter/test_expr_template.py) | 22 | 取自 `b9de7db`；直接调用内部模块 `translators.expr_template`，规则改写为 [expr_template.rs](../../../crates/grpc/src/expr_template.rs) 的单元测试（0054） |
| [test_grpc_partition_key.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_partition_key.py) | 6 | partition key |
| [test_grpc_snapshot.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_snapshot.py) | 10 | snapshot；全部依赖内部模块：经 fixture 返回的 3.x `db` 对象创建 snapshot，[L11](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_snapshot.py#L11) 顶层导入 |
| [test_grpc_translators_records.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_translators_records.py) | 26 | 全部依赖内部模块：3.x 翻译层的单元测试，[L21](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_translators_records.py#L21)–28 顶层导入 |
| [test_grpc_translators_result.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_translators_result.py) | 1 | 依赖内部模块：3.x 翻译层的单元测试，[L3](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_translators_result.py#L3)–5 顶层导入 |
| [test_grpc_translators_schema.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_translators_schema.py) | 16 | 全部依赖内部模块：3.x 翻译层的单元测试，[L14](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_grpc_translators_schema.py#L14)–19 顶层导入 |
| [test_iterator.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_iterator.py) | 11 | 6 条 Query iterator 由 0016 在固定外部原始套件实跑，待复用；1 条 search iterator V1 由 0016 B 接续；4 条依赖内部模块 |
| [test_json_field.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_json_field.py) | 21 | 共享 fixture 的 JSON 字段为 nullable，并写入了 null 值（[L18](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_json_field.py#L18)、L37）；多数用例还用 JSON 过滤表达式 |
| [test_milvus_compat_partition_key.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_partition_key.py) | 9 | partition key；其中 3 条只断言抛出异常，`UNIMPLEMENTED` 也会通过 |
| [test_milvus_compat_v2.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_milvus_compat_v2.py) | 20 | 全部用到过滤表达式，多数还有 nullable 与 HNSW；`TestArithmeticFilters` 的 4 条已由 0032 拆出，见上文逐条列出的同名文件 |
| [test_range_search.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_range_search.py) | 11 | 0016 B 在固定外部原始套件实跑，5 条待复用；6 条依赖内部模块 |
| [test_server_restart.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_server_restart.py) | 8 | 重启后读回数据，M1 只在内存中；其中 7 条依赖内部模块（[L24](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/adapter/test_server_restart.py#L24) 顶层导入） |

## tests/compatibility

[tests/compatibility/](https://github.com/milvus-io/milvus-lite/tree/v3.2.1/tests/compatibility) 的 9 个文件共 239 条用例（`b9de7db` 未增删）。2026-12-23 已在 Linux x86_64 容器中对 `1.6.0` 完成外部全量缺口审计（`pymilvus 3.0.5` 与 `2.6.19` 双线）：

- 除 `test_database_gaps.py`（全部 2 个函数均为 `strict xfail`，与本仓零跳过门闩冲突）与已迁入的 `test_function_chain_l2.py` 外，其余 7 个文件 **227 / 227 条在双 SDK 线全部通过、零失败**；同轮对 `tests/adapter/` 42 个非纯内部模块文件的审计中，**573 / 573 条走 gRPC 的用例在双 SDK 线全部通过、零产品级失败**（剩余失败仅来自 3.x 内部模块导入或客户端 `scipy` 缺失）。
- 为控制默认 `tests/python/` 的串行时长（发行工作流在 Intel Mac 上连续执行 4 遍 `--shards 1`），不将已由差分与端到端重复覆盖的用例全量迁入，仅精选填补现有盲区的两份文件迁入 [tests/python/compatibility/](../compatibility/)（不计入上文 `tests/adapter` 的统计）：
  - [test_partial_update.py](../compatibility/test_partial_update.py)（23 条）：整文件改后复制自 `b9de7db`，覆盖 `partial_update=True` 全矩阵；仅替换 `server` fixture 为本包 `ServerManager` 并在 `client` fixture 补 `client.close()`。
  - [test_selected_scenarios.py](../compatibility/test_selected_scenarios.py)（15 条）：精选自 `test_milvus_misc.py`（ORM API、并发建集合、深层 JSON 嵌套与过滤、负 INT64 主键）、`test_milvus_advanced.py`（768 维、20 字段 schema、多线程并发读写、空列表写入、大 VARCHAR/JSON、同名集合换 schema 重建）与 `test_milvus_final.py`（BM25+Dense HybridSearch、DOUBLE 精度、JSON 数组字段过滤）；替换 fixture 并补齐线程独立 RNG 与 `join` 退出断言。
- 注：上文 37 个文件表中的历史 `待复用`（53 条，主要为标量 nullable）与陈旧 `范围外` 条目，以及「整个文件不复用的文件」中的 ARRAY / iterator / range / JSON / partition_key 用例，已在上述外部审计与默认差分套件中全部通过，表内保留历史记录供溯源；离线工具 [tests/compatibility_audit/](../../compatibility_audit/README.md) 的样本基线仍为 `v3.2.1 / 43d1257`。

### [test_function_chain_l2.py](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py)

10 条：改后复制 9，不复制 1（0035）；`1320d26` 与 v3.2.1 相同。整文件复制到 [tests/python/compatibility/test_function_chain_l2.py](../compatibility/test_function_chain_l2.py)：起服务的 `server` fixture 换成本包的 server_manager；上游在 pymilvus 没有 Function Chain API 时整模块跳过（[L11](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L11)–34），本仓两条 SDK 线都运行，去掉这两处跳过，链的构造与发送同上节 test_function_chain.py；断言不变。不计入上文 tests/adapter 的统计。

| 用例 | 状态 | 说明 |
| --- | --- | --- |
| [`test_search_with_l2_function_chain_sdk_reranks_by_scalar_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L156) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_with_l2_function_chain_sdk_uses_hidden_input_field`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L173) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_with_l2_function_chain_sdk_temp_column_not_returned`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L191) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_with_l2_function_chain_sdk_limit_op`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L222) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_rejects_l2_function_chain_write_readonly_system_column`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L241) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_rejects_l2_function_chain_reserved_temp_output`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L259) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_rejects_l2_function_chain_read_internal_system_input`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L277) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_rejects_l2_function_chain_read_unknown_system_input`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L295) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search |
| [`test_search_rejects_l2_function_chain_with_function_score`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L313) | 不复制 | 断言的是 pymilvus 3.0 客户端在发出请求前抛出的 `ParamError`，请求到不了服务端；服务端的冲突由 adapter 的 `test_raw_search_rejects_function_score_function_chain_conflict` 覆盖 |
| [`test_search_rejects_l2_function_chain_with_order_by`](https://github.com/milvus-io/milvus-lite/blob/v3.2.1/tests/compatibility/test_function_chain_l2.py#L333) | 改后复制 | 链经 `sending` 写进 SDK 发出的 Search；`order_by_fields` 照常经 SDK 参数发出（两条 SDK 线写法相同） |

## CLI 入口用例（独立来源）

[test_cli_entrypoints.py](../test_cli_entrypoints.py) 另原样复制参照 tests/test_dump_tool.py 的 test_main_dispatches_server 和 test_package_module_main_delegates_to_cmdline，共 2 条。它们不属于 tests/adapter 的 637 条统计，起服务/信号与参数的真实验证见 test_cli.py 和差分的 test_cli_server.py。该文件其余 5 条 dump 用例改后复制在 [test_cli_dump.py](../test_cli_dump.py)：本实现改用 MilvusClient，fake 对象随之改写，用例主体保持原意（[0037](../../../docs/decisions/0037-dump.md)）；上游 `c2f532b`（`#384`）亦已迁至 MilvusClient 并新增 1 条真实 `MilvusClient` 端到端用例，该场景已由 `tests/dump/e2e` 与 `tests/dump/diff` 完整覆盖。

0014 切片 B 原样恢复 8 个函数、参数化 23 条：CRUD LIKE、动态路径/数组及零命中投影、VARCHAR 主键 LIKE、JSON 路径、VARCHAR in/not in。nullable、分区、ARRAY 字段、算术等其他阻断仍保留，不因新增过滤能力扩大复制范围。

0015 B 的固定外部样本新增通过 42 条 ARRAY 相关用例；本表的两个 ARRAY 文件尚未复制，不计入 180 个已复制函数，也不加入默认套件。动态数组过滤的历史范围外条目改为待复用。当前 ARRAY 支持及限定边界见 [B 验收](../../../docs/testing/0015-array-acceptance.md)，历史分节中的 nullable / ARRAY 阻断说明不代表当前缺失。
