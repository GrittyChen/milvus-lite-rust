# 0050：过滤全路径性能收口与未 Flush 稀疏/BM25 列式过滤

- 状态：**已实现并验收通过（2026-12-15）**，见[性能对照与验收](../testing/0050-filter-closure-performance.md)。参照版本 `dc96228`。
- 日期：2026-12-15。
- 前置：[0045 过滤求值并行](0045-filter-parallel.md)、[0046 Python 后端过滤](0046-python-backend-filter.md)（含第 2 步逐行零堆操作、第 3 步按节奏提交、残余风险第 2 层与第 4 步组合条件先筛）、[0047 块粒度统一](0047-chunk-granularity.md)、[0048 memtable 的稀疏/BM25 缓存](0048-memtable-sparse-cache.md)、[0049 BM25 批量与单条检索加速](0049-bm25-batch-search.md)、[过滤表达式性能](../testing/filter-performance.md)。

## 问题与基线实测

在完成 0045–0049 后，绝大多数过滤、稠密检索与已提交稀疏/BM25 用例已显著快于官方 2.5.1，但在 16 核绑核 Linux 环境的基线探查（`main` `ae862b4` 对照 2.5.1，仓库外探索测量）中，仍存在四类可明确收口的性能短板：

| 场景 | 表达式 / 用例 | 操作 | 基线 `main`（ms） | `2.5.1`（ms） | 根因 |
| --- | --- | --- | ---: | ---: | --- |
| 100 万行 `f`（恢复） | `tag < 500` | count / query100 | 2.971 / 4.317 | 2.277 / 2.593 | S1（`!requires_source_rows()`）未进 `filter_parallel`，单核串行 |
| 100 万行 `f`（恢复） | `id in [1, 2, 3, 4, 5]` | count | 7.575 | 1.879 | S1 单核串行，且 `eval.rs` 逐块建 `HashSet` + 二分而非缓存位图 |
| 100 万行 `f`（恢复） | `score > 10.5 and score <= 60.25` | count / query100 | 2.279 / 3.522 | 2.867 / 3.203 | S1 单核串行，且第二项仍重扫全量 `live` 并逐字 `Arc::make_mut` |
| 100 万行 `f`（恢复） | `name == "n1234"` | count / query100 | 6.277 / 7.534 | 13.037 / 54.635 | S1 单核串行（同类并行 `name like "n12%"` 仅 3.03 ms） |
| 100 万行 `f`（恢复） | `tag * 3 + 1 > 1500` / 组合式 / `in` | count | 1.61–3.79 | 5.99–13.38 / 不支持 | `columns.rs` 布尔节点仍用 `Vec<bool>` 反复打包/解包与 `all(n)` 分配（0046 残余风险第 2 层） |
| 100 万行 `p`（恢复） | `j["k"] > 500 and tag > 700` | count / query100 | 56.923 / 56.923 | 38.921 / 39.536 | 整源进 Python 路线，未用列式 `tag > 700` 预筛（0046 第 4 步） |
| 100 万行 `p`（恢复） | `j["k"] > 500 and tag == 3` | count / query100 | 56.676 / 57.638 | 3.895 / 5.458 | 同上：高选择性标量条件被忽略，100 万行全量解 JSON（落后 14.5 倍） |
| 100 万行 `p`（恢复） | `tag > 700 and j["k"] > 500` | count / query100 | 39.966 / 39.754 | 38.918 / 39.349 | 即使前置标量条件也在 Python 路线中全量收集 100 万 `DynamicRow` 后逐行求值 |
| 100 万行 `p`（恢复） | `array_contains(arr, 7) and tag > 700` | count / query100 | 45.419 / 46.425 | 23.176 / 23.586 | 同上：数组函数与标量 `and` 未预筛 |
| 100 万行 `p`（恢复） | `text_match(txt, "w7") and tag < 500` / `tag < 500 and text_match(txt, "w7")` | count | 39.554 / 42.148 | 报错 | 无动态键 `Hybrid` 树先跑注定回退的列式一相再全量走 Python，且未预筛 |
| 30 万行未 flush MemTable | BM25 `nq1filter` / `nq32filter`（`n < 150000`） | search | 12.659 / 16.179 | 2.647 / 10.675 | `filter_memtable_blocks` 对 `n < 150000` 仍构造 30 万 `DynamicRow` 走 Python `RecordFilter` |

此外，在已提交段的稀疏/BM25 检索中（[collection.rs](../../crates/core/src/collection.rs) 的 `ReadSnapshot::rank_sparse_inner`），过滤循环仍逐段串行调用 `filter_source`，带复杂过滤时无法利用计算池并行。

## 目标与硬约束

**目标**：一次性收口上述全部过滤与未 flush 过滤短板，使 100 万行 `f`/`p` 的 `count` / `query100` / 带过滤检索以及 30 万行未 flush MemTable 的带过滤 BM25 检索在所有与 2.5.1 可比项上全面领先，同时对组合 `text_match` / `$meta` / 算术 / 复杂布尔树带来显著提速。

**硬约束（不得退让）**：

1. **与参照实现（`dc96228` / v3.2.2+5，含 `#385`）逐位等价**：结果集合、行序、距离数值、错误类型、错误文案以及多源/多合取项的报错先后完全不变。
2. **逐行零堆操作不变量（0046）**：串行与并行入口在稳态下每行 `malloc` 与 `realloc` 均为 0，继续由 [filter_row_allocations.rs](../../crates/core/tests/filter_row_allocations.rs) 守护。
3. **计算池任务不拿锁、不阻塞（0005）**：新增的块级缓存必须完全无锁（`AtomicU8`），不得引入互斥锁或阻塞原语。
4. **并发关口不退化（0045 / 0046）**：所有新增并行过滤路径继续统一走 `Compute::admit_filter`、`Compute::for_each_paced` 与 `Compute::serial_filter`；8 客户端并发过滤下同时进行的单条检索 p99 不超过基线两倍。
5. **不改持久化格式**：不修改 WAL、Parquet、manifest 或任何磁盘文件格式。

**不选的做法**：

- **不做动态键（`Hybrid` 含动态键）预筛**：3.x 对动态键按整个数据源全部存活行做类型推断（0033），预筛丢行会改变推断输入集合与溢出/回退判定，破坏语义。
- **不把 `Like` 纳入 `PythonEquiv` 列式快路径**：Python `LIKE` 的转义与结尾 `\n` 特例与 Arrow `match_like` 存在语义差异（`python.rs::LikePattern`），直接排除以保证 100% 声音（sound）。
- **不把浮点 `In` 纳入 `PythonEquiv`**：Arrow `is_in` 对浮点按位区分 `-0.0` 与 `+0.0`（及 NaN 位型），而 Python 中 `-0.0 in [0.0]` 为 `True`；直接排除浮点/混合 `In`。
- **不缓存解析后的 JSON DOM**：常驻内存代价过高（同 0046 第 1 步决定）。

---

## 方案设计

### 支柱 1：S1 简单表达式并行化与 `eval.rs` / `visibility.rs` 内核收紧

#### 1.1 S1 纳入 `filter_parallel`

- 现状：[collection.rs](../../crates/core/src/collection.rs) 的 `filter_parallel` 首行 `if !predicate.requires_source_rows() { return Batch::NotTried; }` 直接跳过所有 S1（`legacy_shape`）表达式。
- 改法：
  - 空过滤（`predicate.is_empty()`，即 `terms.is_empty() && tree.is_none()`）仍返回 `Batch::NotTried`（不浪费并行调度）。
  - 非空且 `!predicate.requires_source_rows()` 的谓词：每个块天然独立、且 `Predicate::evaluate` 只检查存活行（不会回退整源），因此**不需要** `live * 2 >= rows` 门槛，直接将所有 `chunk.live.any_live()` 的块按块序平铺进 `tasks`；`plan.total` 按 `chunk.live.count_live()` 统计（避免极稀疏表每块仅 1 活行时误触发并行调度），按 `FilterGrain::leaf_rows` 打包成叶子，经 `admit_filter` 与 `for_each_paced` 并行执行 `predicate.evaluate(&chunks[i].columns, &chunks[i].live).ok()`。
  - 任一叶子中任意一块返回 `Err`（例如 `int64 > 2^53` 与浮点字面量比较、或整数溢出字面量），`filter_parallel` 返回 `Batch::Failed`，调用方重置为快照并由串行 `filter_source` 按源序、块序、行序重跑报出精确的第一个错误。
  - [filter_parallel_tests.rs](../../crates/core/src/collection/filter_parallel_tests.rs) 中原断言 `!requires_source_rows() => NotTried` 同步收窄为仅对 `predicate.is_empty()` 成立，同时把 S1 随机表达式纳入并行对拍与错误顺序验证。

#### 1.2 `SourceBits` 与 `eval.rs` 内核收紧

- `SourceBits::all_ones(len: usize)`（[visibility.rs](../../crates/core/src/storage/visibility.rs)）：直接构造 `vec![u64::MAX; len.div_ceil(64)]` 并将尾字有效位之外清零，彻底替代 `SourceBits::from_live(&vec![true; n])`（同步清理 `columns.rs::all`、`dynamic.rs::evaluate_rows`、`collection.rs::publish_insert` 等处，消除 `Vec<bool>` 临时分配）。
- `SourceBits::filter_live_in_place` / `intersect_matching`（[visibility.rs](../../crates/core/src/storage/visibility.rs)）：
  - 在循环外只执行一次 `Arc::make_mut(&mut self.bits)`，不再在每个 64 位字里反复调用 `Arc::make_mut`；
  - 对无逐行转换错误的比较项（以及已在前面完成全量 `live` 上 `check_integer_range` 校验的 `int` vs `float` 比较项），仅按当前 `out` 中的置位过滤：`word == 0` 直接跳过，`word == u64::MAX` 走 64 路无分支直写，稀疏字按 `trailing_zeros` 仅访问存活行。
  - 保留原有「所有 `and` 操作数均在原 `live` 上检查转换错误，不被先前掩码短路」的不变量：`validate_literal`、`value` 常量解析与 `int` vs `float` 的 `check_integer_range` 仍在原 `live`（交可空有效位）上全量执行，仅纯粹无错的值比较改为作用在累计 `out` 上。
- `eval.rs` 主键 `Term::In` 预构查找表（消除 `id in [...]` 的逐块 `HashSet` 与二分瓶颈）：
  - 在 `Predicate` 编译阶段，对 `Term::In` 中作用于声明 schema `Int64` 主键且全部字面量均为 `i64` 范围内 `Literal::Int` 的情形，预构与 `columns.rs::MembershipKeys` 同口径的查找结构（跨度 `< 65536` 用位图 `IntBits`，否则排序数组 `Ints`）；对 `VarChar` 主键全 `Literal::String` 预排序 `Vec<String>`。
  - 运行期 `lookup_precision == 0` 且列类型匹配时直接借用预构键按存活位查表，零逐块堆分配、零 `HashSet` 构建；含浮点字面量或越界整数等特殊情形照旧走原有完整检查路径。

#### 1.3 已提交段稀疏/BM25 检索接入 `filter_parallel`

- 在 `ReadSnapshot::rank_sparse_inner` 中，当 `build_errors.is_empty()`、`!req.negative_top_k`、`predicate.is_some()` 且所有已提交段 `segments` 构成连续块区间 `start..end` 时，先尝试对 `&mut chunks[start..end]` 调用 `filter_parallel(..., predicate, compute, filter_grain)`；仅在 `NotTried` 或 `Failed` 时回退原有逐段串行 `filter_source`（`Failed` 时从快照恢复该区间块）。
- 回退逐段串行 `filter_source` 期间持有 `let _serial = compute.serial_filter()`，待已提交段循环结束后即释放（不进入随后的 MemTable 过滤阶段，也不干扰 `memtable_sparse_tests` 对 MemTable 阶段 `SERIAL_COUNTED` 的观测）。
- 当 `build_errors` 非空或 `req.negative_top_k` 时，仍走原有逐段循环（同样在过滤期间持 `_serial`），100% 保持「段构建错误 → 过滤错误 → 负 `top_k`」的跨段报错顺序。

---

### 支柱 2：`columns.rs` 位打包布尔内核（0046 残余风险第 2 层）

现状：[columns.rs](../../crates/core/src/filter/columns.rs) 中所有产生布尔列的节点（`compare`、`logic`、`negation`、`is_null`、`like`、`in_node` / `Membership::lookup` / `in_list`）均先分配 `Vec<bool>`（8192 行块即 8 KiB），`logic` 再调用 `bool_words` 打包成 `Vec<u64>` 计算后再 `unpack` 回 `Vec<bool>`，`matching` 最终再打包一次；`all(n)` 每次再分配一个 8 KiB `vec![true; n]`。在按节奏提交的高并发下，这些大块临时分配不仅耗 CPU，还放大 glibc 分配区锁争用。

改法：

1. **统一位打包表示**：
   - `Data<'a>` 新增变体 `Data::Bits(SourceBits)`，对应静态类型哨兵 `static BOOL_TYPE: ColumnData = ColumnData::Bool(Vec::new())`（与现有 `TEXT_TYPE` 同模式）。
   - `ColumnRef<'c>` 新增变体 `ColumnRef::Bits(&'c SourceBits)`（`eval::value` 读 `ColumnRef::Bits(bits)` 返回 `Scalar::Bool(bits.get(row))`，`column.data()` 对 `Bits` 返回 `None`，与 `ColumnRef::Text` 对称）。
   - `booleans(values: Vec<bool>, valid: SourceBits)` 改为 `bits_column(values: SourceBits, valid: SourceBits) -> Column<'static>`，数据存为 `Data::Bits(values)`、`shape = Shape::Bool`。
   - 标量布尔字面量（`true` / `false`，仅 1 元素）与 schema `ColumnData::Bool` 原列保持 `Data::Column` 零拷贝借用；`bool_words` 改为返回 `Option<Cow<'_, [u64]>>`：
     - `Data::Bits(bits)` 且 `!column.scalar`：零分配直接返回 `Some(Cow::Borrowed(bits.words()))`；
     - `Data::Bits(bits)` 且 `column.scalar`：按 `bits.get(0)` 广播；
     - `Data::Column(ColumnData::Bool(v))`：标量广播，或原列按 64 位字打包一次。
2. **全内核按字直写 `SourceBits`**：
   - **删除** `mask(&mut [bool], &SourceBits)` 与 `unpack(&[u64], n)`；`all(n)` 改为 `SourceBits::all_ones(n)`。
   - `rows` / `typed_compare`：新增按 64 位字直写的 `pack_rows(n, |row| ...)`（满 64 行块顺序写 `u64` 字、尾块写剩余位），并直接与 `valid.words()` 按位与，一步得到 `SourceBits`，不再产出 `Vec<bool>`。
   - `compare`：支持 `Bool vs Bool` 在 `Data::Bits` 与 `ColumnData::Bool` 任意组合上直接按位或按字比较（例如 `(tag > 1) == (score > 2)`）；标量/回退路径直接向 `Vec<u64>` 置位。
   - `logic`（`And` / `Or`）：直接使用 `bool_words` 返回的 `Cow<[u64]>` 在字上做 Kleene 运算，直接返回 `bits_column(SourceBits::from_words(n, data), SourceBits::from_words(n, valid))`——零 `unpack`。
   - `negation`（`Not`）：对 `bool_words` 逐字取反（尾字清零），直接返回 `bits_column`。
   - `is_null`：直接对 `valid_words` 处理——当 `!value.scalar && negate` 时直接 `value.valid.clone()` 零分配；当 `value.scalar && negate` 时广播后的 `valid_words` 尾字为 `u64::MAX`，与 `!negate` 按字取反一样，均经 `SourceBits::from_words(n, ...)` 清除尾字填充位，返回 `bits_column(..., live.clone())`。
   - `like`：直接按 `valid` 字写 `Vec<u64>`（`valid == 0` 的字直接跳过，不调 `matcher`）。
   - `in_list` / `Membership::lookup`：`Membership::lookup` 与 `in_list` 直接按 64 位字输出 `SourceBits`（支持 `Data::Bits` 作为 `StorageKind::Bool` 输入；`negate == true` 按字取反后必须经 `SourceBits::from_words(n, ...)` 清除尾字填充位），`valid` 使用 `SourceBits::all_ones(n)`。
   - `matching`：对 `Data::Bits` 零拷贝取字与 `valid_words` 按位与。
   - **防 `BOOL_TYPE` 空切片误索引清扫**：`#[cfg(test)] Column::boolean`（`columns.rs`）与 `kernel_tests::outcome`（`columns/kernel_tests.rs`）须显式匹配 `Data::Bits(bits)`，禁止直接经 `data.column()` 索引 `BOOL_TYPE` 空切片或将其格式化为空 `Bool([])`。

等价性：所有节点对有效位与数据位的语义逐位不变（无效行在 `compare`、`like` 中保持 0，`logic` / `negation` / `is_null` / `in` 严格沿用现有 Kleene 与 Arrow 规则），并通过 `columns::kernel_tests` 全套随机对拍与边界单测（含 `n = 0, 1, 63, 64, 65, 128, 129` 跨字边界）守护。

---

### 支柱 3：组合条件安全预筛（0046 第 4 步）与无错预设序 Query 限流早停

#### 3.1 `PythonEquiv` 子树判定（列式与 Python 逐位等价的充分条件）

在 `Tree::compile` 中，对任意 AST 子树 `sub` 静态判定 `is_python_equiv(sub, schema)`，同时收集其引用的可空 `In` 列集合 `nullable_in_cols: Vec<usize>` 以及是否严格非空 `non_nullable: bool`（绝不产出 `None`，只能是 `True` 或 `False`）：

允许出现在 `PythonEquiv` 子树内的节点（**白名单制，其余一律拒绝**）：

| 节点 | 充要条件 | 非空判定（`non_nullable`） |
| --- | --- | --- |
| 叶子：声明 schema 列 | 类型限于 `Bool`、`Int8/16/32/64`、`Float`、`Double`、`VarChar`（排除 `Json`、`Array`、`Timestamptz`、`Geometry`、向量列） | `!field.nullable` |
| 叶子：标量字面量 | `Bool`、`Float`、`String`，或可无损解析为 `i64` 的 `Int` | `true` |
| `Kind::Cmp(op, a, b)` | 两侧均为 `PythonEquiv`；语义族同为数值（`Int`/`Float`）、同为 `String` 或同为 `Bool` | 两侧均非空 |
| `Kind::IsNull { value, exists: false, .. }` | `value` 为 `PythonEquiv` 叶子或子树 | 恒为 `true`（`is null` / `is not null` 在 Python 与 Arrow 中永不返回 `None`） |
| `Kind::In { field, list, negate }` | `field` 为 `Int*` / `VarChar` / `Bool` 声明列（**严禁浮点列与浮点字面量**，避免 `-0.0 in [0.0]` 与 NaN 差异）；`list` 中全部元素为同族字面量且整数可解析为 `i64`。若 `field.nullable` 为真，则将列下标加入 `nullable_in_cols`（运行期须检查该块 `column.validity().is_none()`，含 null 的块放弃快路径以守住 Python `NULL not in [...]` 为 `None` 而 Arrow 为 `True` 的差异） | `!field.nullable` |
| `Kind::And(ids)` / `Kind::Or(ids)` / `Kind::Not(child)` | 所有子节点均为 `PythonEquiv` | 所有子节点均非空 |

**关键等价论证**：
- **整/浮比较**：Arrow `columns.rs` 对 `Int` vs `Float`/`Double` 会校验 `|i| <= 2^53`（f64）或 `|i| <= 2^24`（f32），超出时报 `Failure::Kernel` → 块级求值返回 `None` → 放弃快路径退回 Python 精确比较；在范围内所有整数均可被 IEEE-754 精确表示，比较结果（含 `NaN`、`-0.0`、`±inf`）与 Python 逐位相同。
- **空值与三值逻辑**：`Cmp`、`IsNull`、`And`、`Or`、`Not` 的 Kleene 三值表在 `columns.rs` 与 `python.rs` 逐项一致；`In` 在块内无 null 时两路线逐位一致，块内有 null 时由 `nullable_in_cols` 门控放弃快路径。
- **排除项**：`Like`（转义与结尾 `\n`）、`Arith`（精度、溢出、除零与取模方向）、浮点 `In`（±0.0/NaN）、动态字段、JSON、Array、Timestamptz、Geometry 全部不在白名单内。

#### 3.2 `python.rs` 全量可达错误审计与 `ChunkData` 无锁 `JsonSafeCache`

对 `crates/core/src/filter/{python,python_json,python_num}.rs` 全部 `Err(` 返回点做全量静态审计后，有效编译树在 Python 逐行求值中**唯一可达**的运行期错误仅以下七类：

1. `Literal::Interval` 天数超范围（`timedelta` 报 `OverflowError`）；
2. `Kind::Arith`（日期越界、浮点溢出、字符串重复过长、资源预算超限）；
3. `Kind::List` 直接被求值（如 `json_contains(j["a"], [1])` 中 `mode == "any_one"` 传入 `ListLit` 报 `unknown AST node: ListLit`）；
4. `Kind::In` 左侧求值为 `list`/`dict`（报 `unhashable type`）；
5. `boolean()` 遇到非布尔非空值（如裸动态字段或路径直接作布尔操作数 `d and tag > 1`）；
6. `DataType::Json` 列读取时的 `std::str::from_utf8` 校验失败（`EngineError::Storage`）；
7. `path()` / `container()` 对声明的 `DataType::Json`、`DataType::VarChar` 或 `DataType::Geometry` schema 字段（`#385`；其中 `DataType::Geometry` 内部存为 `ColumnData::VarChar`，恢复路径不校验 WKT，`geo["k"]` 可通过编译并在运行期经 `parsed()` 触发 `decode()`）执行 JSON 解码时触发 `depth >= python_json::MAX_DEPTH`（`9997`）递归深度报错。

由此定义编译期静态分析 `rem_error_free(rem_ids, tree, schema)`：

- **全子节点显式遍历（禁止复用 `columns::referenced_columns`）**：遍历 `rem_ids` 时必须显式访问所有 AST 子节点，包括 `Kind::Contains` 的 `value` **与 `targets`**（`Tree::compile` 语义检查未递归检查 `targets`，故 `array_contains(arr, sp)`、`array_contains(arr, (not arr))`、`array_contains(arr, j)`、`array_contains(arr, s["k"])`、`array_contains(arr, (arr in [1]))` 等均可进入 `Backend::Python` 并在运行期报错）以及 `Kind::TextMatch.field`（`text_match(j, "w7")` 虽被 `columns::referenced_columns` 排除，但 `python.rs` 仍读取 `j` 并执行 `from_utf8`）。
- 返回 `ErrorFree::Never` 若 `rem_ids` 任一子树包含：
  - `Kind::Arith`、`Literal::Interval`；
  - 出现在「`Kind::Contains { mode, targets }`（且 `mode != "any_one"`）的 `targets` 位置」与「`Kind::In.list` 位置」之外的任何 `Kind::List`；
  - 左侧不是非数组/非 JSON/非向量声明标量列的 `Kind::In`；
  - 任何 `FloatVector` / `SparseFloatVector` 列（含出现在 `Contains.targets` 等未做类型限制的位置）；
  - 任何可能把非保证布尔值送入 `Value::boolean()` 的位置（根合取项、`And`/`Or`/`Not` 的直接子节点只允许 `Cmp`/`IsNull`/`Like`/`Contains`/`TextMatch`/`Geometry`/`In`/`And`/`Or`/`Not`/`Literal::Bool`/声明 `Bool` 列，特别拒绝 `Contains.targets` 内嵌的 `(not arr)`、`(tag and true)` 等非布尔操作数）。
- 否则返回 `ErrorFree::IfJsonSafe(cols)`，其中 `cols` 收集：
  - `rem_ids` 全子树（含 `Contains.targets` 与 `TextMatch.field`）中引用的**所有** `DataType::Json` 列下标（覆盖 UTF-8 错误与深度错误）；
  - `rem_ids` 中作为 `Kind::Path { base, .. }`、`Kind::Contains { value, .. }` 或 `Kind::Length(value)` 直接目标的声明 `DataType::VarChar | DataType::Geometry` 列下标（覆盖深度错误；仅用于 `text_match`/`Cmp`/`Like`/`Geometry` 谓词的 `VarChar`/`Geometry` 列不加入 `cols`）。
  - 注意：`cols` 为空时（如 `text_match(txt, "w7")`、`array_contains(arr, 7)`、`$meta["o"]["b"] > 50`），`rem` 在任何块上均**无条件无错**。

在 `ChunkData` 上新增无锁缓存 `JsonSafeCache(Vec<AtomicU8>)`（长度 = `columns.len()`，值 `0 = 未知`，`1 = 安全`，`2 = 不安全`）：
- `Clone` 构造全 `0` 新实例（保证 `merge_tail` 合并新行后绝不沿用旧块的缓存结论）。
- `ChunkData::json_decode_safe(&self, col: usize) -> bool`：
  - 使用 `self.json_safe.0.get(col)` 读取槽位（防止测试代码在 `ChunkData` 构造后再经 `columns.push` 追加列时越界 panic；槽位不存在时直接执行无缓存扫描）；
  - 若槽位已非 `0`，直接 `Ordering::Relaxed` 返回 `slot == 1`（O(1)、无锁、零分配）；
  - 首次访问时扫描 `&self.columns[col]` 的全部非空行：
    - `ColumnData::Json(rows)`：全部非空行满足 `bytes.len() < python_json::MAX_DEPTH && std::str::from_utf8(bytes).is_ok()`；
    - `ColumnData::VarChar(rows)`（同时覆盖 `DataType::VarChar` 与 `DataType::Geometry`）：全部非空行满足 `s.len() < python_json::MAX_DEPTH`；
    - 其他类型直接返回 `false`（防御性保守）；
  - 槽位存在时写回 `1` 或 `2`（`Ordering::Relaxed`）并返回。
- **数学证明**：达到 `depth >= MAX_DEPTH`（`9997`）至少需要 9998 个开括号字节（`[`/`{`），而 JSON 字符串转义只会缩短长度；因此 `bytes.len() < MAX_DEPTH`（`<= 9996`）在任何合法或非法 JSON 输入上均**不可能**触发 `MAX_DEPTH` 递归深度错误。

#### 3.3 根部 `And` 安全预筛与无动态键 `Hybrid` 跳过必退列式相

在 `Tree::compile` 中计算可选计划 `PreScreen`（仅当 `backend == Backend::Python` 或 `backend == Backend::Hybrid && dynamic_keys.is_empty()`）：

1. **无动态键 `Hybrid` 的致命错误门控（`hybrid_columnar_fatal_free`）**：
   - 核查整棵树：全部 `Literal::Int` 可解析为 `i64`、全部 `Literal::Interval` 满足 `interval_micros`（在 `i64` 内），并收集整棵树中 `columns::referenced_columns` 引用的全部 `DataType::Json` 列为 `hybrid_json_cols`。
   - 当上述成立且源内所有有活行的块对 `hybrid_json_cols` 均满足 `json_decode_safe` 时，整源列式路线 `columns::evaluate_rows` 绝无 `Failure::Fatal`（动态键为空、字面量无溢出、JSON UTF-8 全合法），且因 `Backend::Hybrid && keys.is_empty()` 树中必含 `Kind::TextMatch`，列式路线必然报 `Failure::Kernel` 回退 Python。
   - **由此获益 1**：即使根不是 `And`（如 `text_match(txt, "w7")` 或 `text_match(txt, "w7") or tag == 3`），分相并行也可直接判定该源走 Python 一相、跳过必回退的列式一相（不再物化复制 `tag` 列）。
2. **根部 `Kind::And(ids)` 的合取项切分**：
   - 将 `ids` 中满足 `PythonEquiv` 的下标归入 `all_pre`，其余归入 `all_rem`；同时计算严格非空前缀长度 `prefix_nonnull_len`（连续开头既 `PythonEquiv` 又 `non_nullable` 的合取项数）。
   - **模式 A（全量预筛，支持前缀与后缀）**：若 `!all_pre.is_empty()`、`!all_rem.is_empty()`，且 `all_rem` 的 `rem_error_free` 为 `IfJsonSafe(cols)`，且源内所有有活行的块对 `cols`（以及无动态键 `Hybrid` 的 `hybrid_json_cols`）均满足 `json_decode_safe` → 用 `all_pre` 对该源各块做列式预筛，随后仅在存活行上对 `all_rem` 执行残余 Python 求值（`python::evaluate_tree_conjuncts(tree, &all_rem, rows)`）。
   - **模式 B（仅严格非空前缀预筛）**：若模式 A 不成立（例如 `all_rem` 含 `Arith` 或源内某块含超长/非法 UTF-8 JSON），但 `prefix_nonnull_len > 0`（且对无动态键 `Hybrid` 仍满足 `hybrid_columnar_fatal_free` 及 `hybrid_json_cols` 安全）→ 用 `ids[..prefix_nonnull_len]` 预筛，残余项为 `ids[prefix_nonnull_len..]`。因前缀非空，被清掉的行在 3.x 中必为 `False` 而短路，后面的错误绝不会触发。
   - **按源独立选模（支持多源异构）与不破 0046 合同的无损回退**：
     - 对每个有活行的源独立判定其预筛模式：`ModeA`（`pre = all_pre`, `rem = all_rem`）、`ModeB`（`pre = ids[..prefix_nonnull_len]`, `rem = ids[prefix_nonnull_len..]`）或 `None`（不做预筛，走完整表达式）。同一快照中允许源 0 命中 `ModeA` 而源 1（含深度 9998 JSON）自动降级为 `ModeB` 或 `None`。
     - 无论并行还是串行，对单源先在全部有活行块上算出预筛掩码 `Option<SourceBits>`，**仅当该源所有块均返回 `Some`** 时才批量写回 `chunks[range]` 并以该源对应的 `rem` 执行残余 Python 求值；若该源任一块返回 `None`（例如 `int64 > 2^53` 与浮点比较、或 `nullable_in_cols` 某列在该块有 null），则**不修改 `chunks[range]`、且在并行入口中不返回 `Batch::Failed`**，直接将该源回落为完整表达式的 Python 求值（严守 0046 既有不变量：`Backend::Python` 树串行不报错时 `filter_parallel` 必须返回 `Batch::Adopted`）。
     - 只有残余/完整 Python 求值本身报错（`Err`）时，并行入口才返回 `Batch::Failed`，由调用方重置快照回串行重跑以精确保持报错文案与跨源/行序。
   - **残余 Python 求值短路与行序合同**：`python::evaluate_tree_conjuncts(tree, rem_ids, rows)` 严格按 `rem_ids` 原序执行 Kleene `And` 短路（任一项返回 `Some(false)` 即停并判为不命中，`None` 不短路继续对后续项求值以保持与 3.x 一致的错误触发），且在送入 `evaluate_tree_conjuncts` 前对每个源调用 `ordered_live_rows`（MemTable 非原始代按 `row_order` 排序）保证首个出错行顺序逐位一致。
3. **执行路径统一**：
   - **并行入口（`filter_parallel`）**：对选出 `ModeA`/`ModeB` 的源，先将它们的有活行块平铺打包成叶子并行（`for_each_paced`）计算预筛掩码（不原地改 `chunks`），全部叶子完成后按源汇总：全部为 `Some` 的源才写回 `chunk.live` 并记录该源使用对应 `rem`；有任一块为 `None` 的源保持 `chunk.live` 不变并标记使用完整表达式。随后统计各源剩余存活行：存活为 0 的源直接跳过；所有待跑 Python 的源按总存活行决定串行（`< min_rows`）或分段并行（`for_each_paced`，每段按所属源的 `rem` 或完整表达式求值）。
   - **串行入口（`filter_source`）**：同样按单源判定 `ModeA`/`ModeB`/`None`，整源块预筛全为 `Some` 才写回并跑残余 `rem`，任一块为 `None` 则原样走 `evaluate_source_rows`。测试中另保留未预筛的原始 `evaluate_source_rows` 对拍真值。

#### 3.4 预设序无错 `Query` 限流早停

现状：[collection.rs](../../crates/core/src/collection.rs) 的 `query_loaded` 在 `presorted && !order_by_pk && limit.is_some()` 时虽已避免对结果排序，但仍先对全部 100 万行执行完整 `filtered_chunks_parsed` 后才从第 0 块取前 `end` 条。

改法：
- 定义 `predicate.is_chunk_error_free_on(chunks)`（当且仅当整条谓词在所有有活行的块上绝不会产生任何运行期错误）：
  - **空谓词**：恒真；
  - **S1（`!requires_source_rows()`）**：所有 `Compare` 字面量经 `validate_literal` 通过，且要么不存在任何 `Int`/`Float` 混合比较，要么对 `Float`/`Double` 列配 `Literal::Int` 时字面量落在精确表示范围内（`±2^24` / `±2^53`，防止 `fl > 16777217` 或 `d > 9007199254740993` 在 `eval::value` 报越界错）；`Term::In` 同样要求列与全部字面量同族且不含浮点、全部整数字面量在 `i64` 内；
  - **列式树（`Backend::Arrow && chunk_local`）**：树内仅含 `PythonEquiv` 节点且无任何 `Int`/`Float` 混合比较（所有 `Cmp` 两侧同为整数、同为浮点、同为字符串或同为布尔），所有 `In` 无列类型转换；
  - **Python / 无动态键 `Hybrid` 树**：整棵树满足 `rem_error_free == IfJsonSafe(cols)`（且无动态键 `Hybrid` 满足 `hybrid_columnar_fatal_free`），且**所有有活行的块**对 `cols`（及 `hybrid_json_cols`）均满足 `json_decode_safe`（首次冷查会扫描全部有活行块以填充各块 `JsonSafeCache`，后续查询为 O(1) 原子读）。
- 在 `query_loaded` 中，当 `let Some(end) = end`、`!order_by_pk`、`presorted` 且 `predicate.is_chunk_error_free_on(&self.chunks)` 成立时：
  - 先按块序试探前 `PROBE_CHUNKS = 2` 个有活行的块（在 `Filtering::Parallel(compute, _)` 入口下，试探期间持 `let _serial = compute.serial_filter()`，确保调用线程的 CPU 占用被计入并发节流；单块求值照常传播 `?`），收集 `refs`（`RowRef.chunk` 为在 `self.chunks` 中的真实下标）；
  - 一旦 `refs.len() == end`，立即返回 `self.query_page(refs, offset, projection)`（彻底跳过后续块）；
  - 若试探到块索引 `next` 仍未凑够 `end`（高选择性过滤如 `name == "n1234"`、`tag == 3`），**先释放试探阶段的 `_serial` 守卫**，再对剩余切片 `&self.chunks[next..]` 调用 `filter_chunks_slice(..., filtering)`（并行过滤）续收至 `end`，续收写入的 `RowRef.chunk` 必须加上偏移 `next`（即 `next + index`，与 `gather` 按 `self.chunks[r.chunk]` 索引对齐）。
- **等价性**：`presorted` 已保证块序与行序即最终输出顺序，且所有有活行的块已被证明绝不报错，早停与全量过滤后截断前 `end` 条逐位等价（`offset < 0` 与 `limit <= 0` 均沿用既有 `end = (offset + limit).max(1)` 及 `query_page` 逻辑，不作修改）。

---

### 支柱 4：未 Flush MemTable 稀疏/BM25 列式快路径过滤

现状：[collection.rs](../../crates/core/src/collection.rs) 的 `filter_memtable_blocks`（0048 第 2 步）对 MemTable 缓存块一律构造 `Vec<(usize, usize)>` + `Vec<DynamicRow>` 并逐行运行 Python `RecordFilter::evaluate`。对于 30 万行未 flush MemTable 的 `n < 150000`，仅过滤一步就耗时约 10.5 ms（远超 BM25 打分本身的 1.5 ms）。

改法：

1. **复用 `PythonEquiv` 判定**：[filter.rs](../../crates/core/src/filter.rs) 的 `RecordFilter` 在 `compile` 时静态检测整棵 `tree` 是否满足 3.1 节的 `is_python_equiv`（记下 `columnar: Option<Vec<usize>>`，存储 `nullable_in_cols`）。
2. **`RecordFilter::evaluate_chunk(&self, columns: &[ColumnData], live: &SourceBits) -> Option<SourceBits>`**：
   - 若 `self.columnar` 为 `None` 返回 `None`；
   - 若任一 `col` 在 `nullable_in_cols` 中且 `columns[col].validity().is_some()`，返回 `None`；
   - 否则调用 `columns::evaluate_chunk(&self.tree, columns, live)`（复用支柱 2 的位打包内核；遇到 `int64 > 2^53` 与浮点比较等 `Failure::Kernel` 时返回 `None`）。
3. **`filter_memtable_blocks` 优先走列式块过滤**：
   - 当 `filter.supports_columnar()` 时，在**独立词法作用域**内先尝试对 `mem_active` 各块调用 `filter.evaluate_chunk(&chunks[i].columns, &chunks[i].live)`：
     - 满足 `total >= grain.min_rows && leaves.len() >= grain.min_leaves.max(1)` 且取得 `compute.admit_filter(grain.max_requests)` 时，按叶子经 `for_each_paced` 并行求值（全部块均返回 `Some` 时在写回并采用前设 `ADMISSION_HELD_AT_END`）；
     - 否则持 `compute.serial_filter()` 在调用线程上逐块求值（设 `SERIAL_COUNTED`）。
     - 若所有块均返回 `Some(mask)`，写回 `chunks[i].live = mask` 并返回 `true`（零 `DynamicRow`、零 Python 解释器）。
     - 若任意一块返回 `None`，**退出该词法作用域以先释放 `_admission` 或 `_serial` 守卫**（避免落入下半段后导致 `serial_filter_count` 双重计数或占用唯一 `admit_filter(1)` 名额被迫串行），不改动任何 `chunks[i].live`，直接落入 `filter_memtable_blocks` 下半段原有的 Python `RecordFilter` 分段并行/串行路径（**不触发** `build_memtable_fallback`，仍复用已缓存的 MemTable 倒排）；仅当 Python 路径报错时才返回 `false` 交给 `build_memtable_fallback` 按行位次报出第一个错误。

---

## 测试、变异与验收方案

### 正确性与边界测试

1. **支柱 1（S1 并行与 `eval.rs`）**：
   - `filter_parallel_tests`：随机 S1 表达式（单/多 `and`、整数/浮点/字符串/布尔、可空列、主键 `in`、整/浮越界错误）跨多源/多块布局与串行 `filter_source` 逐位对拍；验证出错时返回 `Batch::Failed` 且报错文案与源/行序与串行一致；验证 `id in [...]` 的位图与排序数组路径在 `i64::MIN`/`i64::MAX`、跨度边界 `65535/65536`、空列表、重复键、混合浮点字面量下与 `scalar_model` 逐位一致。
   - `rank_sparse_inner`：已提交段并行过滤与串行对拍，覆盖 `build_errors` 与 `negative_top_k` 优先顺序。
2. **支柱 2（`columns.rs` 位打包内核）**：
   - 扩展 `columns::kernel_tests`：覆盖 `n = 0, 1, 63, 64, 65, 127, 128, 129, 257` 跨字边界、`Data::Bits` 参与 `Bool vs Bool` 比较（如 `(a > 1) == (b < 2)`）、`Bool in [true]`、`Not`/`IsNull`/`Like`/`And`/`Or` 嵌套、标量广播、全空与部分空列，与逐行参考模型逐位比对结果、有效位与错误类型/文案。
3. **支柱 3（组合预筛、无锁 `JsonSafeCache` 与预设序 `Query` 早停）**：
   - **随机对拍（集合层，串行与并行各数千轮）**：随机生成含 `j["k"]`、`$meta["o"]["b"]`、`json_contains*`、`array_contains*`、`array_length`、`text_match`、`ST_*`、`Arith`、`In`、`Like`、`Not`、`Or` 与标量合取项组合的根部 `And` 树，混入可空列、NULL、`NaN`、`-0.0`、`i64::MAX`、深度 9997/9998 JSON、非法 UTF-8、`ListLit` 错误、裸动态布尔值与多源布局，断言：
     - 预筛串行、预筛并行与未预筛原始 `evaluate_source_rows` 的结果位图与错误文案**逐位完全相同**；
     - 在合法常规数据上确认预筛确实被命中（计数 > 0），避免退化为恒不触发。
   - **专项安全边界单测**：
     - 深度 9998 JSON 出现在被 `tag > 700` 滤掉的行上：`j["k"] > 500 and tag > 700` 必须仍报递归深度错（`json_decode_safe == false` 禁用后缀预筛），而 `tag > 700 and j["k"] > 500` 在 `tag` 非空时短路不报错、在 `tag` 可空且该行 `tag` 为 NULL 时仍报错（验证 `None and <error>` 不短路！）；
     - 非法 UTF-8 出现在被后缀滤掉的行上同样必须报错；
     - `merge_tail` 先写入短 JSON 触发缓存 `Safe`，再追加含深度 9998 / 非法 UTF-8 的行合并到同一块后，必须重新扫描并返回 `Unsafe`；
     - 可空列 `not in`、`Like` 结尾 `\n`、浮点 `-0.0 in [0.0]`、`Hybrid` 含动态键、`Hybrid` 含超 `i64` 整数字面量、`json_contains(j["l"], [1]) and tag == 3`、`d and tag == 3`（`d` 为整数）、`array_contains(arr, sp) and tag == 3`（稀疏向量目标）、`array_contains(arr, (not arr)) and tag == 3`（非布尔嵌套目标）、`text_match(j, "w7") and tag == 3`（`j` 含非法 UTF-8）与 `geo["k"] == 1 and tag == 3`（含深度 9998 文本）均不得误判，必须报出与未预筛真值一致的错误；
     - 多源异构测试：源 0 短 JSON + 源 1 深度 9998 JSON，以及源 0 正常 + 源 1 含 `d == 2^54` vs `1.0`（列式预筛返回 `None`），断言位图、报错与 `Backend::Python` `serial.is_ok() => Batch::Adopted` 既有不变量均成立；
     - 预设序 `Query` 早停：对照全量 `query` 验证所有 `limit`/`offset`（含 `offset = 0, >0, <0`）、错误块位于第 3 块之后时必须报错（`is_chunk_error_free_on` 为 `false` 不早停）、`fl > 16777217` 与 `d > 9007199254740993` 必须返回 `is_chunk_error_free_on == false`，并覆盖试探未凑够 `end` 转入 `filter_chunks_slice` 续收后的返回行字段值（验证 `RowRef.chunk = next + index` 偏移）。
4. **支柱 4（MemTable 列式 `RecordFilter`）**：
   - 随机对拍（`filter.rs` + `memtable_sparse_tests.rs`）：覆盖全部标量类型、可空列、NULL、NaN、`-0.0`、`i64::MAX` vs `float`、`in` / `not in`、`and` / `or` / `not`、`is null`，断言 `RecordFilter::evaluate_chunk`（采用或回退）与 `RecordFilter::evaluate` 逐位一致；
   - 验证 `filter_memtable_blocks` 在 `Int64 > 2^53` 与浮点比较、可空 `In` 含 null 块上无缝落回 Python 路径而不触发 `build_memtable_fallback`，且落回前释放列式守卫：断言结束后 `serial_filter_count() == 0`、`admit_filter(1).is_some()`，下半段并行时 `ADMISSION_HELD_AT_END == true`、串行时 `SERIAL_COUNTED == Some(1)`。
5. **逐行零堆操作守护**：
   - 在 [filter_row_allocations.rs](../../crates/core/tests/filter_row_allocations.rs) 的 `PARALLEL` 与 `STANDALONE` 中补入 S1 `id in [...]`、组合预筛全存活（`j["k"] > 5 and tag >= 0`、`text_match(txt, "w3") and tag >= 0`、`array_contains(arr, 1) and tag >= 0`，覆盖并行残余段数封顶）、高选择性组合预筛（如 `j["k"] > 5 and tag < 100`，使 N 与 2N 残余存活行均 `< min_rows(16384)` 稳定覆盖串行残余分支）、中等选择性串行预筛（`STANDALONE` 中 `j["k"] > 5 and tag < 500`）与位打包复杂布尔树，确认 `malloc` 差 ≤ 2、`realloc` 差 = 0。
6. **变异检查**（实现后逐项手工验证测试能抓住）：
   - 去掉 `nullable_in_cols` 运行期 null 门控；
   - 允许可空前缀跳过错误项（`None and <error>`）；
   - 允许含动态键的 `Hybrid` 预筛；
   - `JsonSafeCache::clone` 复制旧缓存而非重置为 `0`；
   - `json_decode_safe` 跳过 UTF-8 检查或放宽长度阈值到 `MAX_DEPTH + 2`；
   - `columns.rs` 位打包尾字未清零；
   - `eval.rs` `int` vs `float` 仅在累计 `out` 而非原 `live` 上检查 `check_integer_range`；
   - `query_loaded` 早停跳过错误检查。

### 性能验收关口（16 核绑核 Linux 服务器，10 轮交替配对）

以对齐 `#385` 后的 `main`（`bac2a9b`）为改前基线、`0050` 为改后，与 `2.5.1` 及 `3.x` 同场测：

1. **集合 `f`（100 万行，恢复布局 10 轮交替 `base`/`new`/`v2`，同进程 Flush 布局 `base`/`new`；全 16 式 + `id in [1..5]`，count / query100 / search1）**：
   - 所有可比格全面快于 `2.5.1`（重点：`tag < 500`、`score > 10.5 and score <= 60.25`、`id in [1..5]`、`name == "n1234"`）；
   - 非目标表达式零显著回退，全部结果摘要与 `base` / `2.5.1` 逐项一致。
2. **集合 `p`（100 万行，恢复布局 10 轮交替 `base`/`new`/`v2`，同进程 Flush 布局 `base`/`new`；全 18 式 + 组合补充式 `tag > 700 and j["k"] > 500`、`j["k"] > 500 and tag == 3`、`array_contains(arr, 7) and tag > 700`、`$meta["o"]["b"] > 50 and tag > 700`、`tag < 500 and text_match(txt, "w7")`）**：
   - `j["k"] > 500 and tag > 700`、`tag > 700 and j["k"] > 500`、`j["k"] > 500 and tag == 3`、`array_contains(arr, 7) and tag > 700` 全部显著快于 `2.5.1`；
   - 单项 JSON / `array_contains` / `text_match` 零回退，全部结果摘要一致。
3. **30 万行未 flush MemTable BM25（10 轮交替 `base`/`new`/`v2`）**：
   - `nq1filter` 降至 `< 2.5 ms`（快于 `2.5.1` 的 `2.65 ms`），`nq32filter` 降至 `< 9 ms`（快于 `2.5.1` 的 `10.68 ms`）；
   - `nq1` / `nq32` 零回退，结果摘要与 `base` 逐位一致。
4. **并发关口（8 客户端并发过滤 + 单客户端连续 nq1 FLAT 检索，覆盖 S1 浮点区间、`name == "n1234"`、`j["k"] > 500 and tag > 700`、`j["k"] > 500`、`text_match(txt, "w7")`）**：
   - 检索 p99 不超过基线的 2 倍，同时并发吞吐显著提升。
5. **内存核对**：记录 `VmRSS` / `VmHWM`，确认无额外常驻内存增长。
