# milvus-proto

本目录的 `.proto` 文件取自 [milvus-io/milvus-proto](https://github.com/milvus-io/milvus-proto) 的 `proto/` 目录，未做修改，许可为 Apache License 2.0（见同目录 [LICENSE](LICENSE)）。

- commit：`7bc2036820046941bea899b228e899b860cd1c7b`，即 pymilvus v3.0.5 的 `pymilvus/grpc_gen/milvus-proto` 子模块所指向的版本（3.0 的 `MilvusService` 是 2.6 的超集，见 [AGENTS.md「技术栈」](../../../AGENTS.md#技术栈)与下文第 4 条）。
- 文件：`milvus.proto` 及其传递依赖 `common.proto`、`schema.proto`、`feder.proto`、`msg.proto`、`rg.proto`；上游的 `tokenizer.proto` 不被引用，未收录。`google/protobuf/descriptor.proto` 由 protox 内置提供。
- 核对：`MilvusService`、`ClientTelemetryService`、`ProxyService` 的 RPC 数（149 / 4 / 1）与 pymilvus 3.0.5 的 `milvus_pb2` 一致。
- 读取范围：相对 3.0.2 时的 `9e4f0eb`，3.0.4（`25c64c1`）新增的有行级权限（RLS）的 5 个 RPC 与各写入、检索请求的 `rls_principal` / `skip_rls`、`FieldSchema.element_nullable` / `type_schema`、`ScalarField` / `VectorField.valid_data`、`SubSearchRequest.function_chains`、`FieldPartialUpdateOp` 的 `PATH_REPLACE` / `path`、`SnapshotSummary` 与 `UpsertRequest.write_condition`；3.0.5（`7bc2036`）在 `SearchIteratorV2Results` 新增 `cursor` 字段。新 RPC 不在已实现清单中，由 guard 返回 UNIMPLEMENTED，3.x 同样不实现；新增字段除 `write_condition` 外都不读取（`search_iterator_v2_results` 不填充，`search_iter_cursor` 与其余 V2 探测键一并忽略），3.x 也不读取。`PATH_REPLACE` 经 `field_ops` 发送，`write_condition` 是条件写入，本实现都返回 UNIMPLEMENTED（3.x 分别静默按替换处理、忽略条件，差异已在 [0006](../../../docs/decisions/0006-m2-scope.md) 登记）。2.6.19 的 proto 是 3.0 的子集（`MilvusService` 为 122）。

升级时整体替换这些文件，更新上面的 commit，并重新核对 RPC 数与 pymilvus 的对应关系。生成代码由 [build.rs](../build.rs) 在编译时产生，不入库。
