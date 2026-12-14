//! 过滤热路径的分配守护（0046）：串行与并行入口、列式与 Python 两条路线，稳态下每行的 malloc 与 realloc
//! 都为 0。同一表达式在行数为 N 与 2N 的两份数据上各计一次分配次数，二者之差只能来自逐行的分配。
//!
//! 语料按「值的表示 × 节点」生成：同一个节点遇到的值可能来自整数列、VARCHAR、JSON 字段里有无转义的字符串、
//! 动态字段等不同表示，逐行分配往往只出现在其中一种组合上。登记的例外（容器的比较与算术、超出 int64 的
//! 整数、字符串的重复与拼接）每行一次按输入大小分配，只要求不 realloc。
//!
//! 计数用进程级的全局分配器，只在计数窗口内记执行求值的线程，所以本文件只有一个测试，测量期间不打印；
//! 测试构建取最小并行粒度时不运行。
#![cfg(not(feature = "filter-parallel-test"))]
#![allow(clippy::unwrap_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use milvus_lite_core::filter::ParsedFilter;
use milvus_lite_core::{
    Collection, CollectionSchema, Compute, DataType, FieldSchema, InputValues, InsertBatch,
    ReadSnapshot,
};

static MALLOC: AtomicU64 = AtomicU64::new(0);
static REALLOC: AtomicU64 = AtomicU64::new(0);
/// 计算池线程记入的 malloc：池线程靠名字识别，名字对不上时它恒为 0，据此报错，而不是静默少计。
static POOL_MALLOC: AtomicU64 = AtomicU64::new(0);
static WINDOW: AtomicBool = AtomicBool::new(false);

/// `Compute::new` 给工作线程起的名字前缀。
const POOL_PREFIX: &str = "milvus-lite-cpu-";

/// 线程在计数中的角色。只记执行求值的线程（测试线程与计算池线程）：libtest 的主线程在测试运行满
/// 60 秒时打印提示，这一次分配两块，进程级计数会把它算进恰好处在计数窗口里的那个表达式。
#[derive(Clone, Copy, PartialEq)]
enum Role {
    Unknown,
    Resolving,
    Test,
    Pool,
    Other,
}

thread_local! {
    // const 初始化、无析构，分配器里任何时候都能访问。
    static ROLE: Cell<Role> = const { Cell::new(Role::Unknown) };
}

/// 当前分配是否计入；计入且来自计算池时返回 `Some(true)`。
fn counted() -> Option<bool> {
    if !WINDOW.load(Relaxed) {
        return None;
    }
    let role = ROLE.with(|role| {
        if role.get() == Role::Unknown {
            // 识别期间的分配（若有）不计，也不会递归识别。
            role.set(Role::Resolving);
            let pool = std::thread::current()
                .name()
                .is_some_and(|name| name.starts_with(POOL_PREFIX));
            role.set(if pool { Role::Pool } else { Role::Other });
        }
        role.get()
    });
    match role {
        Role::Test => Some(false),
        Role::Pool => Some(true),
        Role::Unknown | Role::Resolving | Role::Other => None,
    }
}

fn note_malloc() {
    if let Some(pool) = counted() {
        MALLOC.fetch_add(1, Relaxed);
        if pool {
            POOL_MALLOC.fetch_add(1, Relaxed);
        }
    }
}

struct Counting;

// SAFETY: 每个方法原样转给 System，只多读写线程局部的角色与原子计数，满足 GlobalAlloc 的全部约定。角色是
// const 初始化、无析构的线程局部量，访问不分配；首次识别调用 `thread::current()`，即使它分配，重入的
// 分配也因角色为 Resolving 而不再识别。窗口内识别的只有测试线程与计算池线程，都在线程局部量销毁前完成。
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_malloc();
        // SAFETY: 调用方对 alloc 的约定原样传给 System。
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_malloc();
        // SAFETY: 同上。
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: ptr 由本分配器（即 System）以 layout 分配。
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if counted().is_some() {
            REALLOC.fetch_add(1, Relaxed);
        }
        // SAFETY: ptr 由本分配器（即 System）以 layout 分配。
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// 串行入口跑全部语料；并行入口在服务粒度（`FilterGrain::SERVICE`）下至少 16384 行才并行，只跑
/// [`PARALLEL`]：解释器与列式物化两个入口共用，并行独有的是分相的取值与写回，几条路线各取代表即可。
/// 判据是 N 与 2N 行的计数之差，与行数无关的分配互相抵消，串行行数不必更大。并行的叶子与 Python 求值
/// 的段各有行数下限，到了按线程数封顶的规模，个数才不随行数变化：Python 的段在 [`THREADS`] × 16 段 ×
/// 2048 行处封顶，并行行数取这个值。
const SERIAL_ROWS: usize = 2048;
const PARALLEL_ROWS: usize = THREADS * 16 * 2048;
const BATCHES: usize = 8;
const THREADS: usize = 2;

fn field(name: &str, data_type: DataType) -> FieldSchema {
    FieldSchema::new(name, data_type)
}

fn schema() -> CollectionSchema {
    let text = |name: &str| FieldSchema {
        max_length: Some(65535),
        ..field(name, DataType::VarChar)
    };
    let array = |name: &str, element: DataType| FieldSchema {
        element_type: Some(element),
        max_capacity: Some(16),
        max_length: Some(100),
        ..field(name, DataType::Array)
    };
    CollectionSchema {
        functions: Vec::new(),
        fields: vec![
            FieldSchema {
                is_primary: true,
                ..field("id", DataType::Int64)
            },
            FieldSchema {
                dim: Some(2),
                ..field("v", DataType::FloatVector)
            },
            field("tag", DataType::Int64),
            field("i32", DataType::Int32),
            FieldSchema {
                nullable: true,
                ..field("ni", DataType::Int64)
            },
            field("b", DataType::Bool),
            field("f", DataType::Double),
            field("fl", DataType::Float),
            text("s"),
            FieldSchema {
                nullable: true,
                ..text("ns")
            },
            FieldSchema {
                enable_analyzer: true,
                enable_match: true,
                ..text("txt")
            },
            field("j", DataType::Json),
            field("ts", DataType::Timestamptz),
            field("geo", DataType::Geometry),
            array("arr", DataType::Int64),
            array("arrs", DataType::VarChar),
            array("arrd", DataType::Double),
        ],
        enable_dynamic_field: true,
        properties: vec![],
    }
}

/// 第 `i` 行的 JSON 字段：每 20 行一份 2 KB 级的文档，其余是短文档；字符串一半带转义。
fn json_row(i: usize) -> String {
    let k = i % 1000;
    let escaped = if i.is_multiple_of(2) {
        r#"s\"3\n"#
    } else {
        "s3"
    };
    let pad = if i.is_multiple_of(20) {
        "x".repeat(2000)
    } else {
        String::new()
    };
    format!(
        concat!(
            r#"{{"k":{k},"c":"c{c}","s":"{escaped}","u":"中{c}","f":{f}.5,"t":{t},"#,
            r#""big":1180591620717411303424,"a":{{"b":{b}}},"l":[{l0},{l1},7],"#,
            r#""ls":["a{c}","b","s3"],"m":[{{"z":1}},{{"z":{c}}}],"o":{{"x":1}},"pad":"{pad}"}}"#
        ),
        k = k,
        c = k % 10,
        escaped = escaped,
        f = k % 7,
        t = k.is_multiple_of(2),
        b = k % 100,
        l0 = k % 5,
        l1 = k % 3,
        pad = pad,
    )
}

/// 动态字段：`het` 在整数与字符串之间交替，使这个键回退到 Python 路线。
fn meta_row(i: usize) -> String {
    let het = if i.is_multiple_of(2) {
        (i % 10).to_string()
    } else {
        format!("\"h{}\"", i % 10)
    };
    format!(
        r#"{{"n":{},"df":{}.5,"str":"d{}","desc":"e\"{}","het":{het},"o":{{"b":{}}},"darr":[1,{},3]}}"#,
        i % 100,
        i % 9,
        i % 10,
        i % 10,
        i % 100,
        i % 4,
    )
}

fn geometry_row(i: usize) -> String {
    let (x, y) = (i % 10, i % 7);
    if i.is_multiple_of(2) {
        format!("POINT ({x} {y})")
    } else {
        format!(
            "POLYGON (({x} {y}, {} {y}, {} {}, {x} {}, {x} {y}))",
            x + 2,
            x + 2,
            y + 2,
            y + 2
        )
    }
}

fn text_row(i: usize) -> String {
    let words = "alpha beta gamma delta ";
    let body = if i.is_multiple_of(20) {
        words.repeat(100)
    } else {
        words.to_string()
    };
    format!("w{} {body}z{}", i % 10, i % 7)
}

fn batch(rows: std::ops::Range<usize>) -> InsertBatch {
    let n = rows.len();
    let ints = |f: fn(usize) -> i64| InputValues::Int(rows.clone().map(f).collect());
    let nullable = |values: InputValues| InputValues::Nullable {
        values: Box::new(values),
        validity: milvus_lite_core::data::Validity::from_bools(
            &rows.clone().map(|i| i % 3 != 0).collect::<Vec<_>>(),
        ),
    };
    let strings = |f: fn(usize) -> String| InputValues::Str(rows.clone().map(f).collect());
    let arrays = |f: fn(usize) -> InputValues| {
        InputValues::Array(rows.clone().map(|i| Some(f(i))).collect())
    };
    InsertBatch {
        num_rows: n,
        columns: vec![
            ("id".into(), ints(|i| i as i64)),
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 2,
                    values: vec![1.0; n * 2],
                },
            ),
            ("tag".into(), ints(|i| (i % 1000) as i64)),
            ("i32".into(), ints(|i| (i % 100) as i64)),
            ("ni".into(), nullable(ints(|i| (i % 10) as i64))),
            (
                "b".into(),
                InputValues::Bool(rows.clone().map(|i| i.is_multiple_of(2)).collect()),
            ),
            (
                "f".into(),
                InputValues::Float(rows.clone().map(|i| (i % 100) as f64 / 2.0).collect()),
            ),
            (
                "fl".into(),
                InputValues::Float(rows.clone().map(|i| (i % 10) as f64 + 0.5).collect()),
            ),
            ("s".into(), strings(|i| format!("s{}", i % 50))),
            ("ns".into(), nullable(strings(|i| format!("s{}", i % 10)))),
            ("txt".into(), strings(text_row)),
            (
                "j".into(),
                InputValues::Json(rows.clone().map(|i| json_row(i).into_bytes()).collect()),
            ),
            (
                "ts".into(),
                ints(|i| 1_700_000_000_000_000 + (i % 1000) as i64 * 86_400_000_000),
            ),
            ("geo".into(), strings(geometry_row)),
            (
                "arr".into(),
                arrays(|i| {
                    InputValues::Int(
                        (0..(i % 8 + 1) as i64)
                            .map(|x| (x + i as i64) % 10)
                            .collect(),
                    )
                }),
            ),
            (
                "arrs".into(),
                arrays(|i| {
                    InputValues::Str(
                        (0..i % 4 + 1)
                            .map(|x| format!("e{}", (x + i) % 10))
                            .collect(),
                    )
                }),
            ),
            (
                "arrd".into(),
                arrays(|i| {
                    InputValues::Float(
                        (0..i % 4 + 1)
                            .map(|x| ((x + i) % 10) as f64 + 0.5)
                            .collect(),
                    )
                }),
            ),
            (
                "$meta".into(),
                InputValues::Json(rows.clone().map(|i| meta_row(i).into_bytes()).collect()),
            ),
        ],
    }
}

fn collection(rows: usize) -> ReadSnapshot {
    let mut collection = Collection::new("c", schema()).unwrap();
    let step = rows / BATCHES;
    for start in (0..rows).step_by(step) {
        collection.insert(batch(start..start + step)).unwrap();
    }
    collection.load().unwrap();
    collection.read_snapshot()
}

/// 节点所作用的值的各种表示。
const OPERANDS: &[&str] = &[
    // 整数：整数列、可空整数列、JSON 整数、动态整数、数组元素、JSON 数组元素
    "tag",
    "i32",
    "ni",
    r#"j["k"]"#,
    r#"j["a"]["b"]"#,
    "n",
    r#"o["b"]"#,
    "arr[0]",
    r#"j["l"][1]"#,
    // 浮点
    "f",
    "fl",
    r#"j["f"]"#,
    "df",
    "arrd[1]",
    // 字符串：VARCHAR、无转义与带转义的 JSON 字符串、\u 转义、动态字符串、数组元素
    "s",
    "ns",
    r#"j["c"]"#,
    r#"j["s"]"#,
    r#"j["u"]"#,
    "str",
    "desc",
    "arrs[0]",
    r#"j["ls"][2]"#,
    // 布尔、时间、类型不一（回退 Python）、超出 int64
    "b",
    r#"j["t"]"#,
    "ts",
    "het",
    r#"j["big"]"#,
];

/// 以 `{x}` 代表操作数的节点，字面量覆盖整数、浮点、字符串、布尔与超出 int64 的整数。
const NODES: &[&str] = &[
    "{x} == 5",
    "{x} < 2.5",
    r#"{x} == "s3""#,
    r#"{x} >= "s3""#,
    "{x} == true",
    "{x} > 1180591620717411303424",
    r#"{x} like "%3_""#,
    "{x} in [1, 2, 3, 7]",
    r#"{x} in ["s1", "s3", "e1"]"#,
    "{x} + 1 > 5",
    "{x} - 1.5 < 2",
    "{x} is null",
    "not ({x} != 5) or tag < 3",
];

/// 不带操作数的节点。
const STANDALONE: &[&str] = &[
    r#"s like "s%""#,
    r#"j["c"] like "c%""#,
    r#"tag in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]"#,
    r#"s not in ["s1", "s2", "c3", "d4", "e5", "h6"]"#,
    "f / 2 > 1",
    r#"j["k"] - 1.5 < 2"#,
    r#"j["s"] == "s3" and tag > 5"#,
    r#"j["k"] > 5 and tag < 500"#,
    "array_contains(arr, 3)",
    "array_contains_any(arr, [1, 2, 3, 4, 5, 6])",
    "array_contains_all(arr, [1, 2])",
    r#"array_contains(arrs, "e3")"#,
    r#"array_contains_any(arrs, ["e1", "e2", "e3", "e4", "e5", "e6"])"#,
    "array_contains(arrd, 1.5)",
    r#"json_contains(j["l"], 3)"#,
    r#"json_contains_any(j["l"], [1, 2, 3, 4, 5, 6])"#,
    r#"json_contains_all(j["l"], [1, 2])"#,
    r#"json_contains(j["ls"], "b")"#,
    r#"json_contains(j["m"], 1)"#,
    r#"json_contains(j["m"], "s3")"#,
    r#"json_contains_any(j["m"], [1, 2, 3, 4, 5, 6])"#,
    r#"json_contains(j["l"], tag)"#,
    "json_contains(darr, 2)",
    "json_contains_any(darr, [1, 2, 3, 4, 5, 6])",
    "array_length(arr) == 3",
    "array_length(arrs) > 2",
    r#"text_match(txt, "w3")"#,
    r#"text_match(txt, "w3 gamma z5 omega")"#,
    r#"text_match(txt, "w3") and j["k"] > 5"#,
    r#"text_match(txt, "w3") or n > 50"#,
    r#"text_match(txt, "w3") and het == 3"#,
    r#"ST_CONTAINS(geo, "POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))")"#,
    r#"ST_WITHIN(geo, "POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))")"#,
    r#"ST_INTERSECTS(geo, "POINT (1 1)")"#,
    r#"ST_DWITHIN(geo, "POINT (0 0)", 3.0)"#,
    "ST_ISVALID(geo)",
    "ts > ISO '2024-01-01T00:00:00Z'",
    "ts + INTERVAL 'P1D' > ISO '2024-01-01T00:00:00Z'",
];

/// 并行入口的代表：按块路线、整源分相的列式（动态键、JSON 列、VARCHAR 列）、分相后回退 Python、
/// Python 后端、含 text_match 的树、几何。
const PARALLEL: &[&str] = &[
    r#"tag > 5 and s == "s3""#,
    "id in [1, 2, 3, 4, 5]",
    r#"(tag > 5 and tag < 50) or (s == "s3" and not (tag == 10))"#,
    r#"n > 50 and s like "s1%""#,
    r#"str == "d3" or j["c"] == "c3""#,
    r#"het == 3 and s == "s3""#,
    r#"j["s"] == "s3" and json_contains(j["l"], 3)"#,
    r#"j["k"] == 3 and $meta["desc"] like "e%""#,
    r#"j["k"] > 5 and tag >= 0"#,
    r#"text_match(txt, "w3") and tag >= 0"#,
    r#"array_contains(arr, 1) and tag >= 0"#,
    r#"j["k"] > 5 and tag < 100"#,
    r#"text_match(txt, "w3 gamma") and n > 5 and s >= "s3""#,
    r#"ST_WITHIN(geo, "POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))") and str != "d1""#,
    // 整源路线取引用的列：可空 VARCHAR、作文本用的 JSON 列、元素为字符串与数值的数组。
    r#"n > 5 and ns == "s3""#,
    r#"n > 5 and j like "%c3%""#,
    r#"n > 5 and array_contains(arrs, "e3")"#,
    r#"n > 5 and arrs[0] == "e1""#,
    "n > 5 and array_length(arr) == 3",
    "n > 5 and arrd[0] > 2.5",
    // 数组列进入整源列式路线：内核只看类型与有效位。
    "n > 5 and arrs is null",
    "n > 5 or arrs is not null",
];

/// 登记的例外：逐行解码或构造的大小只取决于输入，每行至多几次大小确定的分配，不增长（realloc 为 0）。
const EXCEPTIONS: &[&str] = &[
    // 容器（JSON 与 ARRAY）的比较与算术要解码或构造整个容器。
    r#"j["o"] == j["o"]"#,
    r#"j["l"] < j["ls"]"#,
    r#"j["l"] + j["l"] == j["l"]"#,
    r#"json_contains(j["m"], j["o"])"#,
    "n > 5 and arrs == arrs",
    // 超出 int64 的整数运算。
    r#"j["big"] + 1 > 5"#,
    // 字符串的重复与拼接（动态键与 JSON 字符串，类型检查放行，在 Python 路线求值）。
    r#"str * 2 == "d3d3""#,
    r#"str + str == "d3d3""#,
    r#"j["c"] + j["c"] == "c3c3""#,
];

struct Entry {
    expr: String,
    /// 登记的例外：只要求不增长。超出 int64 的整数做算术也是例外。
    exception: bool,
    /// 来自 [`NODES`] 的组合：类型不匹配被拒绝或求值报错都属正常（没有逐行的稳态），按模板统计覆盖。
    node: Option<usize>,
}

fn corpus() -> Vec<Entry> {
    let mut out: Vec<Entry> = NODES
        .iter()
        .enumerate()
        .flat_map(|(node, template)| {
            OPERANDS.iter().map(move |x| {
                let arithmetic = template.contains(" + ") || template.contains(" - ");
                Entry {
                    expr: template.replace("{x}", x),
                    exception: *x == r#"j["big"]"# && arithmetic,
                    node: Some(node),
                }
            })
        })
        .collect();
    let fixed = |exception| {
        move |e: &&str| Entry {
            expr: e.to_string(),
            exception,
            node: None,
        }
    };
    out.extend(STANDALONE.iter().map(fixed(false)));
    out.extend(EXCEPTIONS.iter().map(fixed(true)));
    out
}

/// 每个节点模板至少要在这么多种操作数表示上实际求值成功，防止语料因语法或类型规则变化大面积失效。
const MIN_PER_NODE: usize = 5;

/// 一次求值的分配次数（malloc, realloc），先预热两次。
fn count(run: impl Fn() -> Result<usize, String>) -> Result<(u64, u64), String> {
    run()?;
    run()?;
    let (malloc, realloc) = (MALLOC.load(Relaxed), REALLOC.load(Relaxed));
    WINDOW.store(true, Relaxed);
    let result = run();
    WINDOW.store(false, Relaxed);
    result?;
    Ok((
        MALLOC.load(Relaxed) - malloc,
        REALLOC.load(Relaxed) - realloc,
    ))
}

/// 行数为 `rows` 与 `2 * rows` 的两次计数之差超过 `slack` 时返回这个差。
fn per_row(small: u64, large: u64, slack: u64) -> Option<u64> {
    let diff = large.abs_diff(small);
    (diff > slack).then_some(diff)
}

/// 缓冲都按每次求值或每个源分配、容量一次给足，与行数无关，所以两次计数本应相同。malloc 留 2 次给并行
/// 入口：任务从池外提交进 crossbeam 的注入队列，它每 63 个任务分配一块，两次计数的任务数相同（前提是
/// [`PARALLEL_ROWS`] 达到段数封顶的规模），但在进程累计的提交序列里位置不同，跨过的块边界可差一块（实测 ±1）。realloc 不留：随行数倍增扩容的缓冲在 2N
/// 行上恰好多一次 realloc，也算违规。
const MALLOC_SLACK: u64 = 2;
const REALLOC_SLACK: u64 = 0;

struct Measured {
    expr: String,
    parallel: bool,
    rows: usize,
    malloc: Option<u64>,
    realloc: Option<u64>,
}

fn measure(
    snapshots: &[ReadSnapshot; 2],
    rows: usize,
    compute: Option<&Compute>,
    expr: &str,
) -> Result<Measured, String> {
    let parsed = ParsedFilter::parse(expr).map_err(|e| format!("{expr}: {e}"))?;
    let mut counts = Vec::new();
    for snapshot in snapshots {
        counts.push(count(|| {
            match compute {
                Some(compute) => snapshot.count_filtered_parallel(&parsed, compute),
                None => snapshot.count_filtered_parsed(&parsed),
            }
            .map_err(|e| format!("{expr}: {e}"))
        })?);
    }
    Ok(Measured {
        expr: expr.to_string(),
        parallel: compute.is_some(),
        rows,
        malloc: per_row(counts[0].0, counts[1].0, MALLOC_SLACK),
        realloc: per_row(counts[0].1, counts[1].1, REALLOC_SLACK),
    })
}

#[test]
fn filters_do_not_allocate_per_row() {
    ROLE.with(|role| role.set(Role::Test));
    let compute = Compute::new(std::num::NonZeroUsize::new(THREADS).unwrap()).unwrap();
    let serial = [collection(SERIAL_ROWS), collection(2 * SERIAL_ROWS)];
    let parallel = [collection(PARALLEL_ROWS), collection(2 * PARALLEL_ROWS)];
    let corpus = corpus();
    let mut results = Vec::new();
    let mut errors = Vec::new();
    let mut measured = vec![0; NODES.len()];
    let started = std::time::Instant::now();
    for entry in &corpus {
        match measure(&serial, SERIAL_ROWS, None, &entry.expr) {
            Ok(m) => {
                if let Some(node) = entry.node {
                    measured[node] += 1;
                }
                results.push((m, entry.exception));
            }
            Err(e) if entry.node.is_some() => drop(e),
            Err(e) => errors.push(e),
        }
    }
    for expr in PARALLEL {
        for (snapshots, rows, compute) in [
            (&serial, SERIAL_ROWS, None),
            (&parallel, PARALLEL_ROWS, Some(&compute)),
        ] {
            match measure(snapshots, rows, compute, expr) {
                Ok(m) => results.push((m, false)),
                Err(e) => errors.push(e),
            }
        }
    }
    let elapsed = started.elapsed();
    // 测量结束后才打印。
    let mut violations = Vec::new();
    for (m, exception) in &results {
        let path = if m.parallel { "parallel" } else { "serial" };
        if let Some(r) = m.realloc {
            violations.push(format!(
                "{} [{path}] realloc +{r} at {} rows",
                m.expr,
                2 * m.rows
            ));
        }
        if let (Some(r), false) = (m.malloc, exception) {
            violations.push(format!(
                "{} [{path}] malloc +{r} at {} rows",
                m.expr,
                2 * m.rows
            ));
        }
    }
    eprintln!("{} measured in {elapsed:?}", results.len());
    for v in &violations {
        eprintln!("  violation {v}");
    }
    for e in &errors {
        eprintln!("  error {e}");
    }
    let thin: Vec<_> = NODES
        .iter()
        .zip(&measured)
        .filter(|(_, count)| **count < MIN_PER_NODE)
        .collect();
    // 池线程一次都没计入，说明它的名字已不是 POOL_PREFIX，并行路径的分配会被全部漏计。
    assert!(
        POOL_MALLOC.load(Relaxed) > 0,
        "no allocation counted on threads named {POOL_PREFIX}*"
    );
    assert!(violations.is_empty(), "{} violations", violations.len());
    // 固定的条目都要能求值；节点模板的覆盖不得低于下限。
    assert!(errors.is_empty(), "{} fixed entries failed", errors.len());
    assert!(
        thin.is_empty(),
        "node templates measured too rarely: {thin:?}"
    );
}
