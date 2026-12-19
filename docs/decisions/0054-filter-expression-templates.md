# 0054：过滤表达式模板，对照基线升级到 `b9de7db`

- 状态：已实施，验收见下文「验收」。
- 日期：2026-12-19。
- 参照：milvus-lite `b9de7db9a7b8261b1cbede0fe50434eba62bdcaa`（v3.2.2+7，含 [#382](https://github.com/milvus-io/milvus-lite/pull/382)）；此前为 `c2f532b`。
- 前置：[0004](0004-m1-scope.md)、[0014](0014-index-definitions-and-filter-expressions.md)、[0043](0043-version-and-compatibility-commitments.md)。

## 背景

pymilvus 允许过滤条件带占位符，把值另外传入：`filter="age > {age}", filter_params={"age": 25}`（HybridSearch 的子请求用 `expr_params`）。值经请求的 `expr_template_values` 字段发到服务端。此前 3.x 与本实现都忽略这个字段，表达式在解析时报 `unexpected character '{'`（0004 把它列为与 3.x 一样忽略的参数）。上游 #382 加入支持，本实现随对照基线一起跟进，按 [0043](0043-version-and-compatibility-commitments.md#承诺) 属次版本。

`c2f532b` 到 `b9de7db` 只有 #382 这一个提交，没有其他行为变化。

## 行为

用在 Search、Query（含 `count(*)`）、Delete 与 HybridSearch 的每个子请求，规则与 3.x 相同：

| 项目 | 规则 |
| --- | --- |
| 占位符 | `{名字}`，名字由 ASCII 字母、数字、下划线组成且不以数字开头；单引号或双引号内的不算；其他形状的花括号原样交给解析器，由它报错 |
| 能替换的位置 | 只替换值。字段名、运算符与函数名不能用占位符 |
| 标量 | 布尔写成 `true` / `false`；整数原样；浮点按 Python `repr` 的最短往返形式；字符串加单引号，并转义 `\`、`'`、换行、回车与制表符 |
| 数组 | `[v1, v2]`，元素规则同上，可嵌套；不带元素类型的空数组写成 `[]` |
| 报错（code 6） | 缺值时一次列出全部缺失的名字（去重、排序）；值未设置、二进制值、JSON 数组、NaN 与无穷大分别报错；没有用到的值不检查 |

替换只做一遍：值里的花括号和引号都是内容，不会再被替换，也不会改变表达式的结构。

**错误先后**：

- Query：集合不存在 → 模板 → 其余一切（投影、分区、load、解析）。
- Delete：集合不存在 → 分区不存在（[0055](0055-partition-scoped-delete.md)）→ 模板 → 解析。
- Search 与 HybridSearch 子请求：集合不存在 → 查询向量 → `topk` → `metric_type` → 模板 → 范围、分组、`function_score` 等其余参数。

## 实现

[expr_template.rs](../../crates/grpc/src/expr_template.rs) 在 gRPC 层把请求的表达式与模板值换成普通表达式，引擎不变：模板值是协议类型，引擎层不引用 protobuf；替换后的文本走同一个解析器与同样的求值路线，`id in {ids}` 因此照常进入按主键读取和删除的快路径。没有占位符时直接借用原字符串，不复制。

没有选择「让解析器认识占位符、直接绑定类型化的值」：它能省去大数组转文本再解析的开销，但要另外保证字面量类型、报错列号与 3.x 的文本替换一致，而报错文案正是按替换后的文本给出的。

## 与 3.x 的差异

没有新增差异。pymilvus 的 `query_iterator` 收下 `filter_params` 却不发给服务端，用占位符时报缺少值，两边相同。

## 验收

- 单元测试：[expr_template.rs](../../crates/grpc/src/expr_template.rs) 覆盖上游 `test_expr_template.py` 的全部规则，另加多字节字符、未闭合字符串与形状不符的花括号。
- 端到端：原样复制上游 [test_grpc_expr_template.py](../../tests/python/adapter/test_grpc_expr_template.py) 的 9 条用例。
- 差分：[test_expr_template.py](../../tests/differential/test_expr_template.py) 对 30 组有效、14 组无效的表达式与值，在 Query、count、Search、HybridSearch 上逐条比对结果与错误，无效的另比对 Delete；SDK 发不出的值与错误先后用原始 gRPC 比对。
- 基线升级：固定真值全部重新核验，内容不变，只更新基线标识。

### 执行结果

2026-12-19 在 Linux x86_64 上对同时包含 [0055](0055-partition-scoped-delete.md) 的代码执行（MSRV 与 Windows 交叉检查在 macOS 上执行）。原始日志由负责人本地留存，各项都可从仓库重跑：

- Rust 全量单测在默认、故障注入、故障注入加最小过滤粒度三种构建下全部通过，没有忽略的用例；clippy、MSRV 1.89 与 Windows 交叉检查通过。
- `tests/python`（784 条）与 `tests/differential`（886 条）在 pymilvus 3.0.5 与 2.6.19 上通过，`tests/dump` 在 3.0.5 上通过。差分整轮执行时有 4 条（0055 的 `test_partitioned_delete_keeps_other_partitions`）因测试自身一处断言写错而失败，改正后在两个 SDK 上单独重跑通过。
- 固定真值的 `--verify`：过滤、动态列、ARRAY、空值过滤、分词、GEOMETRY、Unicode 与存储样本在 Linux 上通过（需要两套 Arrow 的各执行一次）。时区与公共 function chain 两份真值在 macOS 上逐字节一致；在 Linux 上重新生成时，公元 1 年的年份不补零（`strftime` 的平台差异），4 个衰减值差 1 ULP（数学库差异），与本次改动无关。
- 远端运行，均在同时包含两项改动的提交 `925bcf6` 上首次运行通过：CI [50479598752](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/50479598752)，Compare [50479598791](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/50479598791)；用例数变化改动了 `tests/release`，按 [0044 第 8 条](0044-release-and-iteration-process.md#8-演练不再是发版步骤)执行发行演练 [50482714480](https://github.com/GrittyChen/milvus-lite-rust/actions/runs/50482714480)。
