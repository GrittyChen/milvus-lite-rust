//! 并行过滤（0045 第 1 步的块级并行与第 2 步的整源分相）与串行路径（逐源 `filter_source`）的集合层对拍：
//! 随机块布局、随机布尔树与动态字段表达式，位图与报错都须完全相同。

use std::num::NonZeroUsize;
use std::sync::Arc;

use super::*;
use crate::filter::tree_tests::{Rng, boolean, random_columns, random_schema};
use crate::filter::{ParsedFilter, Predicate};

fn compute(threads: usize) -> Compute {
    Compute::new(NonZeroUsize::new(threads).unwrap()).unwrap()
}

fn chunk(
    columns: Vec<ColumnData>,
    live: &[bool],
    source: u64,
    generation: u64,
    row_start: usize,
    orders: Vec<u64>,
) -> Chunk {
    let n = live.len();
    Chunk {
        data: Arc::new(ChunkData {
            columns,
            meta: None,
            norms: vec![0.0; n],
            seqs: vec![1; n],
            orders,
            sparse: SparseCache::default(),
            graphs: GraphCache::default(),
        }),
        live: SourceBits::from_live(live),
        generation,
        source: SourceId(source),
        row_start,
        source_rank: 0,
    }
}

/// 一个源的块行数：恢复布局（多个不超过 1024 行的读批，这里缩小）、同进程 flush 的单块、memtable 的多个
/// 写入块（非原始代，位次打乱）。
#[derive(Clone, Copy, Debug)]
enum Layout {
    Recovered,
    Single,
    Memtable,
}

const SIZES: [usize; 6] = [0, 1, 63, 64, 65, 129];

fn source(rng: &mut Rng, id: u64, layout: Layout) -> Vec<Chunk> {
    let sizes: Vec<usize> = match layout {
        Layout::Recovered | Layout::Memtable => {
            (0..1 + rng.below(5)).map(|_| *rng.pick(&SIZES)).collect()
        }
        Layout::Single => vec![*rng.pick(&[0_usize, 1, 64, 129, 300])],
    };
    let rows: usize = sizes.iter().sum();
    // 存活位：全活、随机稠密、稀疏（多数走整源）、恰好一半（源级判定的边界 live * 2 == rows）。
    let mut live: Vec<bool> = match rng.below(5) {
        0 => vec![true; rows],
        1 | 2 => (0..rows).map(|_| rng.below(8) != 0).collect(),
        3 => (0..rows).map(|_| rng.below(8) == 0).collect(),
        _ => {
            let mut live = vec![false; rows];
            let mut set = 0;
            while set * 2 < rows {
                let row = rng.below(rows as u64) as usize;
                if !live[row] {
                    live[row] = true;
                    set += 1;
                }
            }
            live
        }
    };
    // 整块无存活行的块：不求值。
    if rng.below(3) == 0 && !sizes.is_empty() {
        let k = rng.below(sizes.len() as u64) as usize;
        let start: usize = sizes[..k].iter().sum();
        live[start..start + sizes[k]].fill(false);
    }
    let mut orders: Vec<u64> = (0..rows as u64).collect();
    if matches!(layout, Layout::Memtable) {
        for i in (1..orders.len()).rev() {
            orders.swap(i, rng.below(i as u64 + 1) as usize);
        }
    }
    let generation = u64::from(matches!(layout, Layout::Memtable));
    let mut out = Vec::new();
    let mut start = 0;
    for n in sizes {
        out.push(chunk(
            random_columns(rng, n),
            &live[start..start + n],
            id,
            generation,
            start,
            orders[start..start + n].to_vec(),
        ));
        start += n;
    }
    out
}

fn layout(rng: &mut Rng) -> Vec<Chunk> {
    let sources = 1 + rng.below(4);
    let mixed = rng.below(4) == 0;
    let fixed = *rng.pick(&[Layout::Recovered, Layout::Single, Layout::Memtable]);
    (0..sources)
        .flat_map(|id| {
            let layout = if mixed {
                *rng.pick(&[Layout::Recovered, Layout::Single, Layout::Memtable])
            } else {
                fixed
            };
            source(rng, id, layout)
        })
        .collect()
}

fn outcome(result: &Result<Vec<Chunk>>) -> std::result::Result<Vec<SourceBits>, String> {
    match result {
        Ok(chunks) => Ok(chunks.iter().map(|c| c.live.clone()).collect()),
        Err(error) => Err(format!("{error:?}")),
    }
}

#[derive(Default, Debug)]
struct Seen {
    adopted: usize,
    not_tried: usize,
    failed_ok: usize,
    failed_err: usize,
    serial_err: usize,
}

#[test]
fn parallel_filter_matches_serial_on_random_layouts() {
    let schema = random_schema();
    let computes: Vec<Compute> = [1, 2, 3, 16].into_iter().map(compute).collect();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut seen = Seen::default();
    for round in 0..6_000 {
        let expr = boolean(&mut rng, 2);
        let Ok(parsed) = ParsedFilter::parse(&expr) else {
            continue;
        };
        let Ok(predicate) = Predicate::from_parsed(&parsed, &schema) else {
            continue;
        };
        let chunks = layout(&mut rng);
        let grain = FilterGrain {
            leaves_per_thread: *rng.pick(&[1, 2, 64, usize::MAX]),
            min_leaf_rows: *rng.pick(&[1, 64, 65, 200, 100_000]),
            min_rows: *rng.pick(&[0, 0, 1, 300]),
            min_leaves: *rng.pick(&[0, 1, 1, 2, 3]),
            batch_rows: *rng.pick(&[1, 200, usize::MAX]),
            max_requests: *rng.pick(&[1, usize::MAX]),
        };
        let compute = rng.pick(&computes);
        let serial = outcome(&filter_chunks(&chunks, &predicate, Filtering::Serial));
        let parallel = outcome(&filter_chunks(
            &chunks,
            &predicate,
            Filtering::Parallel(compute, grain),
        ));
        assert_eq!(
            parallel,
            serial,
            "round {round}: {expr}; grain {grain:?}; threads {}",
            compute.threads()
        );
        let mut scratch = chunks.clone();
        let batch = filter_parallel(&mut scratch, &predicate, compute, grain);
        // 既不能逐块求值、整源路线也不能分相的谓词不走批量入口：进了必然失败，白算一遍再串行重跑。
        if !(predicate.requires_source_rows()
            && (predicate.chunk_local() || predicate.staged_keys().is_some()))
        {
            assert!(matches!(batch, Batch::NotTried), "round {round}: {expr}");
        }
        match batch {
            Batch::Adopted => seen.adopted += 1,
            Batch::NotTried => seen.not_tried += 1,
            Batch::Failed if serial.is_ok() => seen.failed_ok += 1,
            Batch::Failed => seen.failed_err += 1,
        }
        seen.serial_err += usize::from(serial.is_err());
    }
    // 各种结局都要走到：采用、不走批量入口、并行失败后串行报错。按块求值只在存活行上报错，这批语料里
    // 「并行失败、串行成功」没有出现（failed_ok 为 0），出现时同样由串行重跑得到结果。
    assert!(
        seen.adopted > 1_000 && seen.not_tried > 300 && seen.failed_err > 100,
        "{seen:?}"
    );
}

fn int64_source(id: u64, chunks: &[(&[i64], &[bool])]) -> Vec<Chunk> {
    let schema = random_schema();
    let d = schema.fields.iter().position(|f| f.name == "d").unwrap();
    let mut start = 0;
    chunks
        .iter()
        .map(|(values, live)| {
            let n = values.len();
            let mut columns: Vec<ColumnData> = random_columns(&mut Rng(1), n);
            columns[d] = ColumnData::Int64(values.to_vec());
            let out = chunk(
                columns,
                live,
                id,
                0,
                start,
                (start as u64..(start + n) as u64).collect(),
            );
            start += n;
            out
        })
        .collect()
}

/// 按块路线的谓词（需要源内全部行、可逐块求值）。
fn predicate(expr: &str) -> Predicate {
    let p = Predicate::from_parsed(&ParsedFilter::parse(expr).unwrap(), &random_schema()).unwrap();
    assert!(p.requires_source_rows() && p.chunk_local(), "{expr}");
    p
}

const MIN: FilterGrain = FilterGrain {
    leaves_per_thread: usize::MAX,
    min_leaf_rows: 1,
    min_rows: 0,
    min_leaves: 1,
    batch_rows: 1,
    max_requests: usize::MAX,
};

/// 超出 2^53 的整数与浮点字面量比较时报错；`d` 列放这样的值，报错与否就取决于哪些行被求值。
const BAD: i64 = 9_007_199_254_740_993;

/// 死行上会报错的值不使批量入口失败（按块内核只在存活行上报错），不引起串行重跑。
#[test]
fn dead_rows_do_not_fail_the_batch() {
    let p = predicate("d > 0.5 or s == \"zz\"");
    let chunks = int64_source(
        0,
        &[
            (&[1, 2], &[true, true]),
            (&[BAD], &[false]),
            (&[BAD, 3], &[false, true]),
        ],
    );
    let mut scratch = chunks.clone();
    assert!(matches!(
        filter_parallel(&mut scratch, &p, &compute(2), MIN),
        Batch::Adopted
    ));
    let lives: Vec<_> = scratch.iter().map(|c| c.live.clone()).collect();
    assert_eq!(
        lives,
        [
            SourceBits::from_live(&[true, true]),
            SourceBits::from_live(&[false]),
            SourceBits::from_live(&[false, true]),
        ]
    );
}

/// 源 0 按块失败（串行回落整源后报源 0 的值），源 1 存活不足一半走整源并报另一个值：并行入口不得报出
/// 源 1 的错误。
#[test]
fn errors_keep_the_serial_source_order() {
    let p = predicate("d > 0.5 or s == \"zz\"");
    let mut chunks = int64_source(0, &[(&[1, BAD], &[true, true])]);
    chunks.extend(int64_source(
        1,
        &[(&[1, 2, 3, -BAD], &[false, false, false, true])],
    ));
    for threads in [1, 2, 16] {
        let compute = compute(threads);
        let serial = outcome(&filter_chunks(&chunks, &p, Filtering::Serial));
        let parallel = outcome(&filter_chunks(
            &chunks,
            &p,
            Filtering::Parallel(&compute, MIN),
        ));
        assert!(
            serial.as_ref().unwrap_err().contains("9007199254740993 "),
            "{serial:?}"
        );
        assert_eq!(parallel, serial);
        let mut scratch = chunks.clone();
        assert!(matches!(
            filter_parallel(&mut scratch, &p, &compute, MIN),
            Batch::Failed
        ));
    }
}

/// 引用 JSON 列路径的树走 Python 路线，不能逐块求值，整源也不分相：不走批量入口，直接由串行路径求值。
#[test]
fn trees_over_json_do_not_enter_leaves() {
    let mut schema = random_schema();
    schema
        .fields
        .push(crate::schema::FieldSchema::new("j", DataType::Json));
    let parsed = ParsedFilter::parse("d > 0.5 or j[\"k\"] == 1").unwrap();
    let p = Predicate::from_parsed(&parsed, &schema).unwrap();
    assert!(p.requires_source_rows() && !p.chunk_local());
    let mut chunks = int64_source(0, &[(&[1, 2], &[true, true]), (&[3], &[true])]);
    assert!(matches!(
        filter_parallel(&mut chunks, &p, &compute(2), MIN),
        Batch::NotTried
    ));
}

#[test]
fn leaf_rows_cap_the_leaves_per_request() {
    let grain = FilterGrain {
        leaves_per_thread: 2,
        min_leaf_rows: 2048,
        min_rows: 0,
        min_leaves: 2,
        batch_rows: 1,
        max_requests: usize::MAX,
    };
    assert_eq!(grain.leaf_rows(1_000_000, 16), 31_250);
    assert_eq!(grain.leaf_rows(10_000_000, 16), 312_500);
    assert_eq!(grain.leaf_rows(10_000, 16), 2048);
    assert_eq!(grain.leaf_rows(0, 16), 2048);
    assert_eq!(MIN.leaf_rows(1_000_000, 16), 1);
}

/// 打包只取可逐块求值的源中有存活行的块；叶子是相邻、覆盖全部入选块的区间，除最后一个外都达到
/// 叶子行数且去掉最后一块就不足，因此叶子数不超过 ⌈总行数 / 叶子行数⌉ + 1。
#[test]
fn leaves_take_live_chunks_of_chunk_local_sources_in_order() {
    let mut rng = Rng(0x51_7cc1_b727_220a);
    for _ in 0..3_000 {
        let chunks = layout(&mut rng);
        let chunk_local = rng.below(4) != 0;
        let grain = FilterGrain {
            leaves_per_thread: *rng.pick(&[1, 2, usize::MAX]),
            min_leaf_rows: *rng.pick(&[1, 64, 200, 2048]),
            min_rows: 0,
            min_leaves: 1,
            batch_rows: 1,
            max_requests: usize::MAX,
        };
        let threads = *rng.pick(&[1, 2, 3, 16]);
        let plan = plan_leaves(&chunks, chunk_local, grain, threads);
        let mut expected = Vec::new();
        let mut whole = Vec::new();
        for range in source_ranges(&chunks) {
            let live: usize = chunks[range.clone()]
                .iter()
                .map(|c| c.live.count_live())
                .sum();
            let rows: usize = chunks[range.clone()].iter().map(|c| c.live.len).sum();
            if chunk_local && live * 2 >= rows {
                expected.extend(range.filter(|&i| chunks[i].live.any_live()));
            } else {
                whole.push(range);
            }
        }
        assert_eq!(plan.tasks, expected);
        assert_eq!(plan.whole, whole);
        let rows = |r: &std::ops::Range<usize>| -> usize {
            plan.tasks[r.clone()]
                .iter()
                .map(|&i| chunks[i].live.len)
                .sum()
        };
        assert_eq!(plan.total, rows(&(0..plan.tasks.len())));
        let leaf_rows = grain.leaf_rows(plan.total, threads);
        let mut next = 0;
        for (k, leaf) in plan.leaves.iter().enumerate() {
            assert_eq!(leaf.start, next);
            assert!(leaf.end > leaf.start);
            next = leaf.end;
            if k + 1 < plan.leaves.len() {
                let last = chunks[plan.tasks[leaf.end - 1]].live.len;
                assert!(rows(leaf) >= leaf_rows && rows(leaf) - last < leaf_rows);
            }
        }
        assert_eq!(next, plan.tasks.len());
        assert!(plan.leaves.len() <= plan.total.div_ceil(leaf_rows) + 1);
    }
}

/// 报错行落在第一个、中间、最后一个叶子，或同时落在多个叶子：并行失败后由串行重跑，报错逐字相同。
#[test]
fn errors_in_any_leaf_match_serial() {
    let p = predicate("d > 0.5 or s == \"zz\"");
    let ok: &[i64] = &[1, 2, 3];
    let live: &[bool] = &[true, true, true];
    let bad_at = |slot: usize| -> Vec<i64> {
        let mut v = ok.to_vec();
        v[slot] = if slot == 0 { BAD } else { -BAD };
        v
    };
    for bad in [&[0][..], &[2], &[3], &[1, 3], &[0, 1, 2, 3]] {
        let values: Vec<Vec<i64>> = (0..4)
            .map(|k| {
                if bad.contains(&k) {
                    bad_at(k % 3)
                } else {
                    ok.to_vec()
                }
            })
            .collect();
        let spec: Vec<(&[i64], &[bool])> = values.iter().map(|v| (v.as_slice(), live)).collect();
        let chunks = int64_source(0, &spec);
        for threads in [1, 2, 16] {
            let compute = compute(threads);
            let serial = outcome(&filter_chunks(&chunks, &p, Filtering::Serial));
            assert!(serial.is_err(), "{bad:?}");
            let parallel = outcome(&filter_chunks(
                &chunks,
                &p,
                Filtering::Parallel(&compute, MIN),
            ));
            assert_eq!(parallel, serial, "{bad:?}");
            let mut scratch = chunks.clone();
            assert!(matches!(
                filter_parallel(&mut scratch, &p, &compute, MIN),
                Batch::Failed
            ));
        }
    }
}

/// 生产粒度：门槛与每线程叶子数是并发关口的标定结果（0045「第 1 步的标定」），改动须重新测量。
#[cfg(not(feature = "filter-parallel-test"))]
#[test]
fn service_grain_is_the_calibrated_one() {
    let g = FilterGrain::SERVICE;
    assert_eq!(
        (
            g.leaves_per_thread,
            g.min_leaf_rows,
            g.min_rows,
            g.min_leaves,
            g.batch_rows,
            g.max_requests
        ),
        (2, 2048, 16384, 2, 1 << 22, 1)
    );
}

/// 生产粒度下的公开并行入口：多块、超过门槛、多线程，count / Query（limit、offset）/ 按主键排序的 Query
/// 与串行入口逐项相同，报错也相同。
#[cfg(not(feature = "filter-parallel-test"))]
#[test]
fn public_parallel_entries_match_serial_at_service_grain() {
    use crate::data::{InputValues, InsertBatch};
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut vector = FieldSchema::new("vec", DataType::FloatVector);
    vector.dim = Some(128);
    let mut name = FieldSchema::new("name", DataType::VarChar);
    name.max_length = Some(16);
    let schema = CollectionSchema {
        functions: Vec::new(),
        fields: vec![id, vector, FieldSchema::new("tag", DataType::Int64), name],
        enable_dynamic_field: false,
        properties: vec![],
    };
    let mut collection = Collection::new("p", schema).unwrap();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let batch = 1024;
    for b in 0..40_i64 {
        let ids: Vec<i64> = (b * batch..(b + 1) * batch).rev().collect();
        let tags: Vec<i64> = (0..batch)
            .map(|_| {
                if b == 33 && rng.below(512) == 0 {
                    BAD
                } else {
                    rng.below(1000) as i64
                }
            })
            .collect();
        let names: Vec<String> = (0..batch).map(|_| format!("n{}", rng.below(100))).collect();
        collection
            .insert(InsertBatch {
                num_rows: batch as usize,
                columns: vec![
                    ("id".into(), InputValues::Int(ids)),
                    (
                        "vec".into(),
                        InputValues::FloatVector {
                            dim: 128,
                            values: vec![0.0; batch as usize * 128],
                        },
                    ),
                    ("tag".into(), InputValues::Int(tags)),
                    ("name".into(), InputValues::Str(names)),
                ],
            })
            .unwrap();
    }
    collection.load().unwrap();
    let snapshot = collection.read_snapshot();
    let compute = compute(3);
    let probe = Predicate::from_parsed(
        &ParsedFilter::parse("(tag > 10 and tag < 300) or name == \"n42\"").unwrap(),
        &snapshot.schema,
    )
    .unwrap();
    let mut scratch = snapshot.chunks.clone();
    assert!(scratch.len() > 2, "{}", scratch.len());
    assert!(matches!(
        filter_parallel(&mut scratch, &probe, &compute, FilterGrain::SERVICE),
        Batch::Adopted
    ));
    let fields = ["id".to_owned(), "tag".to_owned()];
    for expr in [
        "tag in [0, 17, 34, 51, 68, 85, 102, 119, 136, 153]",
        "(tag > 10 and tag < 300) or name == \"n42\"",
        "tag > 0.5 or name == \"zz\"",
    ] {
        let parsed = ParsedFilter::parse(expr).unwrap();
        let show = |r: Result<QueryResult>| format!("{r:?}");
        assert_eq!(
            format!("{:?}", snapshot.count_filtered_parallel(&parsed, &compute)),
            format!("{:?}", snapshot.count_filtered_parsed(&parsed)),
            "{expr}"
        );
        for (limit, offset) in [(None, 0), (Some(100), 0), (Some(50), 2000)] {
            assert_eq!(
                show(snapshot.query_parallel(&parsed, &fields, limit, offset, &compute)),
                show(snapshot.query_parsed(&parsed, &fields, limit, offset)),
                "{expr}"
            );
            assert_eq!(
                show(snapshot.query_ordered_parallel(&parsed, &fields, limit, offset, &compute)),
                show(snapshot.query_ordered_parsed(&parsed, &fields, limit, offset)),
                "{expr}"
            );
        }
    }
    let error = snapshot
        .count_filtered_parsed(&ParsedFilter::parse("tag > 0.5 or name == \"zz\"").unwrap());
    assert!(error.is_err());
}

// ---- 第 2 步：整源路线的分相并行 ----

fn dynamic_schema() -> CollectionSchema {
    CollectionSchema {
        enable_dynamic_field: true,
        ..random_schema()
    }
}

fn with_meta(mut chunk: Chunk, meta: Vec<Map<String, Value>>) -> Chunk {
    Arc::get_mut(&mut chunk.data).unwrap().meta = Some(meta);
    chunk
}

/// 一个源的动态取值偏向某种类型（多数源推断成功），少量异类值使推断回退、转换失败或溢出。
fn dynamic_value(rng: &mut Rng, flavor: u64, odd: u64) -> Option<Value> {
    use serde_json::json;
    if rng.below(8) == 0 {
        return None;
    }
    if rng.below(10) == 0 {
        return Some(Value::Null);
    }
    let odd = odd > 0 && rng.below(odd) == 0;
    Some(match if odd { 9 } else { flavor } {
        0 => json!(*rng.pick(&[0_i64, 1, 2, -1, 5, 9_007_199_254_740_993])),
        1 => match rng.below(3) {
            0 => json!(*rng.pick(&[0_i64, 1, 2])),
            _ => json!(*rng.pick(&[1.5_f64, 0.0, 2.5, -1.0])),
        },
        2 => json!(*rng.pick(&["a", "abc", "b", "0.0", "1"])),
        3 => json!(rng.below(2) == 0),
        // 浮点里混 bool：double 列把 bool 转成 1.0 / 0.0，单独成源时又是 Bool。
        4 => match rng.below(3) {
            0 => json!(rng.below(2) == 0),
            _ => json!(*rng.pick(&[1.5_f64, 0.0])),
        },
        5 => match rng.below(5) {
            0 => json!([1, 2]),
            1 => json!([1.5, true]),
            2 => json!([]),
            3 => json!({"b": 2, "a": [1]}),
            _ => json!({"a": [2], "c": "x"}),
        },
        _ => match rng.below(6) {
            0 => json!(9_223_372_036_854_775_808_u64),
            1 => json!("x"),
            2 => json!(true),
            3 => json!(2.5),
            4 => json!([1]),
            _ => json!({"k": 1}),
        },
    })
}

fn dynamic_layout(rng: &mut Rng) -> Vec<Chunk> {
    let chunks = layout(rng);
    let mut flavors = std::collections::HashMap::new();
    let flavor = |rng: &mut Rng| *rng.pick(&[0, 0, 0, 1, 1, 1, 2, 3, 4, 5]);
    let common = (flavor(rng), flavor(rng), 0);
    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        // 多数源取值与整个布局同类（推断成功），少数源换一类或混入异类值（推断回退、转换失败或溢出）。
        let (fx, fy, odd) = *flavors.entry(chunk.source).or_insert_with(|| {
            if rng.below(4) == 0 {
                let odd = *rng.pick(&[0, 40, 200]);
                (rng.below(6), rng.below(6), odd)
            } else {
                common
            }
        });
        let meta = (0..chunk.live.len)
            .map(|_| {
                let mut row = Map::new();
                for (key, flavor) in [("x", fx), ("y", fy)] {
                    if let Some(value) = dynamic_value(rng, flavor, odd) {
                        row.insert(key.into(), value);
                    }
                }
                row
            })
            .collect();
        out.push(with_meta(chunk, meta));
    }
    out
}

const DYNAMIC_LITERALS: [&str; 13] = [
    "0",
    "1",
    "2",
    "-1",
    "1.5",
    "0.0",
    "\"a\"",
    "\"0.0\"",
    "\"1\"",
    "true",
    "false",
    "9223372036854775808",
    "9007199254740993",
];

fn dynamic_term(rng: &mut Rng, legacy: bool) -> String {
    let key = *rng.pick(&["x", "x", "y", "$meta[\"x\"]"]);
    let literals = |rng: &mut Rng| {
        let numeric = rng.below(2) == 0;
        (0..1 + rng.below(3))
            .map(|_| {
                if numeric {
                    *rng.pick(&["0", "1", "2", "1.5", "-1"])
                } else {
                    *rng.pick(&DYNAMIC_LITERALS)
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    match rng.below(if legacy { 3 } else { 7 }) {
        0 | 1 => format!(
            "{key} {} {}",
            rng.pick(&["==", "!=", "<", "<=", ">", ">="]),
            // 数值字面量居多：与多数源的类型相容，不回退。
            if rng.below(2) == 0 {
                *rng.pick(&["0", "1", "2", "1.5"])
            } else {
                *rng.pick(&DYNAMIC_LITERALS)
            }
        ),
        2 => format!("{key} in [{}]", literals(rng)),
        3 => format!("{key} not in [{}]", literals(rng)),
        4 => format!("{key} is {}null", rng.pick(&["", "not "])),
        5 => format!("{key} like \"a%\""),
        _ => format!("{key} + 1 > {}", rng.pick(&["1", "2.5"])),
    }
}

/// S1 项路线（AND 连接的比较与 `in`）与布尔树路线都要出现。
fn dynamic_expr(rng: &mut Rng) -> String {
    match rng.below(4) {
        0 => (0..1 + rng.below(3))
            .map(|_| match rng.below(4) {
                0 => format!("d {} 1", rng.pick(&["<", ">", "=="])),
                _ => dynamic_term(rng, true),
            })
            .collect::<Vec<_>>()
            .join(" and "),
        1 => format!("{} or {}", dynamic_term(rng, false), boolean(rng, 1)),
        2 => format!("not ({})", dynamic_term(rng, false)),
        _ => format!(
            "({} and {}) or {}",
            dynamic_term(rng, false),
            dynamic_term(rng, false),
            dynamic_term(rng, false)
        ),
    }
}

#[derive(Default, Debug)]
struct StagedSeen {
    adopted_terms: usize,
    adopted_tree: usize,
    not_tried: usize,
    failed_ok: usize,
    failed_err: usize,
}

#[test]
fn staged_filter_matches_serial_on_random_dynamic_layouts() {
    let schema = dynamic_schema();
    let computes: Vec<Compute> = [1, 2, 3, 16].into_iter().map(compute).collect();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut seen = StagedSeen::default();
    for round in 0..6_000 {
        let expr = dynamic_expr(&mut rng);
        let Ok(parsed) = ParsedFilter::parse(&expr) else {
            continue;
        };
        let Ok(predicate) = Predicate::from_parsed(&parsed, &schema) else {
            continue;
        };
        let chunks = dynamic_layout(&mut rng);
        let grain = FilterGrain {
            leaves_per_thread: *rng.pick(&[1, 2, 64, usize::MAX]),
            min_leaf_rows: *rng.pick(&[1, 1, 3, 64, 200, 100_000]),
            min_rows: *rng.pick(&[0, 0, 0, 1, 300]),
            min_leaves: *rng.pick(&[0, 1, 1, 2, 3]),
            batch_rows: *rng.pick(&[1, 50, 200, usize::MAX]),
            max_requests: *rng.pick(&[1, usize::MAX]),
        };
        let compute = rng.pick(&computes);
        let fallbacks_before = crate::filter::PYTHON_FALLBACKS.with(|n| n.get());
        let serial = outcome(&filter_chunks(&chunks, &predicate, Filtering::Serial));
        let fallbacks = crate::filter::PYTHON_FALLBACKS.with(|n| n.get()) - fallbacks_before;
        let parallel = outcome(&filter_chunks(
            &chunks,
            &predicate,
            Filtering::Parallel(compute, grain),
        ));
        assert_eq!(
            parallel,
            serial,
            "round {round}: {expr}; grain {grain:?}; threads {}",
            compute.threads()
        );
        let mut scratch = chunks.clone();
        match filter_parallel(&mut scratch, &predicate, compute, grain) {
            Batch::Adopted if predicate.uses_tree() => seen.adopted_tree += 1,
            Batch::Adopted => seen.adopted_terms += 1,
            Batch::NotTried => seen.not_tried += 1,
            Batch::Failed if serial.is_ok() => {
                // 只有串行也回退了 Python 才允许失败：列式路线能直接成功的，分相也必须成功。
                assert!(fallbacks > 0, "round {round}: {expr}; grain {grain:?}");
                seen.failed_ok += 1;
            }
            Batch::Failed => seen.failed_err += 1,
        }
    }
    // 两条路线都有采用；回退 Python（串行成功）与报错（串行失败）都要走到。种子固定，各门槛取实测的约一半，
    // 改动语料的生成后按新的实测重定。
    assert!(
        seen.adopted_terms > 100
            && seen.adopted_tree > 500
            && seen.not_tried > 500
            && seen.failed_ok > 1000
            && seen.failed_err > 200,
        "{seen:?}"
    );
}

/// 单个动态键取值的源：一块、全部存活，原始代。
fn meta_source(id: u64, values: &[Value]) -> Vec<Chunk> {
    let n = values.len();
    let meta = values
        .iter()
        .map(|v| [("x".to_owned(), v.clone())].into_iter().collect())
        .collect();
    vec![with_meta(
        chunk(
            random_columns(&mut Rng(1), n),
            &vec![true; n],
            id,
            0,
            0,
            (0..n as u64).collect(),
        ),
        meta,
    )]
}

fn dynamic_predicate(expr: &str) -> Predicate {
    let p = Predicate::from_parsed(&ParsedFilter::parse(expr).unwrap(), &dynamic_schema()).unwrap();
    assert!(p.staged_keys().is_some() && !p.chunk_local(), "{expr}");
    p
}

/// 一个源推断回退 Python，其余源正常：并行失败，由串行重跑得到结果（Python 求值成功、不报错）。
#[test]
fn one_source_falling_back_to_python_reruns_serially() {
    use serde_json::json;
    for expr in ["x > 0", "x > 0 or d == 1"] {
        let p = dynamic_predicate(expr);
        let mut chunks = meta_source(0, &[json!(1), json!(2)]);
        chunks.extend(meta_source(1, &[json!(true), json!(1.5)]));
        chunks.extend(meta_source(2, &[json!(3), json!(-1)]));
        let serial = outcome(&filter_chunks(&chunks, &p, Filtering::Serial));
        assert!(serial.is_ok(), "{expr}: {serial:?}");
        for threads in [1, 2, 16] {
            let compute = compute(threads);
            let parallel = outcome(&filter_chunks(
                &chunks,
                &p,
                Filtering::Parallel(&compute, MIN),
            ));
            assert_eq!(parallel, serial, "{expr}");
            let mut scratch = chunks.clone();
            assert!(matches!(
                filter_parallel(&mut scratch, &p, &compute, MIN),
                Batch::Failed
            ));
        }
    }
}

/// 只在死行（含整源无存活行）上出现的异类、溢出取值不参与推断：批量入口照常采用。
#[test]
fn dead_rows_are_not_inferred() {
    use serde_json::json;
    let p = dynamic_predicate("x > 1");
    let mut chunks = meta_source(0, &[json!("a"), json!(9_223_372_036_854_775_808_u64)]);
    chunks[0].live = SourceBits::new(2);
    let mut live = meta_source(1, &[json!(1), json!([1]), json!(2), json!("b")]);
    live[0].live = SourceBits::from_live(&[true, false, true, false]);
    chunks.extend(live);
    let mut scratch = chunks.clone();
    assert!(matches!(
        filter_parallel(&mut scratch, &p, &compute(2), MIN),
        Batch::Adopted
    ));
    assert_eq!(
        scratch[1].live.live_rows().collect::<Vec<_>>(),
        vec![2],
        "{scratch:?}"
    );
    assert_eq!(
        outcome(&Ok(scratch)),
        outcome(&filter_chunks(&chunks, &p, Filtering::Serial))
    );
}

/// 失败后必须从快照重新串行：已写回的批改变了源的存活行，在它上面重新推断的结果不同。源 0 的 `[1.5, false]`
/// 推断为 Float，`false` 转成 0.0 与 "0.0" 相等而保留；只剩 `false` 时推断为 Bool，`"0.0"` 不能转成 bool，
/// 回退 Python 后 `False in ["0.0"]` 为假。源 1 推断回退，使第二批失败。
#[test]
fn failure_restarts_from_the_snapshot() {
    use serde_json::json;
    let p = dynamic_predicate("x in [\"0.0\"]");
    let mut chunks = meta_source(0, &[json!(1.5), json!(false)]);
    chunks.extend(meta_source(1, &[json!(true), json!(1.5)]));
    let serial = outcome(&filter_chunks(&chunks, &p, Filtering::Serial)).unwrap();
    assert_eq!(serial[0], SourceBits::from_live(&[false, true]));
    let mut scratch = chunks.clone();
    assert!(matches!(
        filter_parallel(&mut scratch, &p, &compute(2), MIN),
        Batch::Failed
    ));
    assert_eq!(scratch[0].live, SourceBits::from_live(&[false, true]));
    let rerun_on_written = outcome(&filter_chunks(&scratch, &p, Filtering::Serial)).unwrap();
    assert_ne!(rerun_on_written[0], serial[0]);
    let parallel = outcome(&filter_chunks(
        &chunks,
        &p,
        Filtering::Parallel(&compute(2), MIN),
    ));
    assert_eq!(parallel, Ok(serial));
}

/// 分批：相邻源按存活行累加，不超过 `batch_rows`，单个源超过时自成一批；存活行为 0 的源不进计划；
/// 叶子数不足或行数低于门槛时不分相。
#[test]
fn staged_plan_batches_sources_by_live_rows() {
    let sizes: [(usize, usize); 5] = [(10, 10), (0, 4), (30, 40), (5, 5), (100, 100)];
    let mut chunks = Vec::new();
    for (id, &(live, rows)) in sizes.iter().enumerate() {
        let mut bits = vec![false; rows];
        bits[..live].fill(true);
        chunks.push(chunk(
            random_columns(&mut Rng(1), rows),
            &bits,
            id as u64,
            0,
            0,
            (0..rows as u64).collect(),
        ));
    }
    let whole: Vec<_> = (0..sizes.len()).map(|i| i..i + 1).collect();
    let grain = FilterGrain {
        batch_rows: 40,
        ..MIN
    };
    let plan = plan_staged(&chunks, &whole, grain, 4).unwrap();
    let ranges: Vec<_> = plan
        .sources
        .iter()
        .map(|(r, live)| (r.start, *live))
        .collect();
    assert_eq!(ranges, vec![(0, 10), (2, 30), (3, 5), (4, 100)]);
    assert_eq!(plan.batches, vec![0..2, 2..3, 3..4]);
    assert_eq!(plan.leaf_rows, 1);
    let one = FilterGrain {
        batch_rows: usize::MAX,
        ..MIN
    };
    assert_eq!(
        plan_staged(&chunks, &whole, one, 4).unwrap().batches,
        vec![0..4]
    );
    let high = FilterGrain {
        min_rows: 146,
        ..MIN
    };
    assert!(plan_staged(&chunks, &whole, high, 4).is_none());
    let few = FilterGrain {
        min_leaf_rows: 1000,
        min_leaves: 5,
        ..MIN
    };
    assert!(plan_staged(&chunks, &whole, few, 4).is_none());
    assert!(plan_staged(&chunks, &whole[1..2], MIN, 4).is_none());
}

/// 不排序的条件：全部原始代、按起始行先后且互不重叠。其余情形（含原始代的块乱序排列）照常排序。
#[test]
fn live_rows_skip_sorting_only_in_physical_order() {
    let mut rng = Rng(0x0dd_ba11_cafe_f00d);
    for _ in 0..2_000 {
        let k = 1 + rng.below(5) as usize;
        let sizes: Vec<usize> = (0..k).map(|_| *rng.pick(&SIZES)).collect();
        let mut starts: Vec<usize> = sizes
            .iter()
            .scan(0, |at, n| {
                let start = *at;
                *at += n + rng.below(3) as usize;
                Some(start)
            })
            .collect();
        let mut order: Vec<usize> = (0..k).collect();
        if rng.below(3) == 0 {
            for i in (1..k).rev() {
                order.swap(i, rng.below(i as u64 + 1) as usize);
            }
        }
        let starts_in_order: Vec<usize> = order.iter().map(|&i| starts[i]).collect();
        starts = starts_in_order;
        let generation = u64::from(rng.below(3) == 0);
        let mut next_order = 0_u64;
        let chunks: Vec<Chunk> = order
            .iter()
            .enumerate()
            .map(|(j, &i)| {
                let n = sizes[i];
                let live: Vec<bool> = (0..n).map(|_| rng.below(3) != 0).collect();
                let mut orders: Vec<u64> = (next_order..next_order + n as u64).collect();
                next_order += n as u64 + 1;
                for r in (1..n).rev() {
                    orders.swap(r, rng.below(r as u64 + 1) as usize);
                }
                chunk(
                    random_columns(&mut Rng(1), n),
                    &live,
                    0,
                    generation,
                    starts[j],
                    orders,
                )
            })
            .collect();
        // 位次互不相同，排序结果唯一：原始代取起始行 + 行号，非原始代取 orders。
        let key = |&(i, row): &(usize, usize)| {
            let c: &Chunk = &chunks[i];
            if c.generation == 0 {
                (c.row_start + row) as u64
            } else {
                c.orders[row]
            }
        };
        let mut expected: Vec<(usize, usize)> = (0..chunks.len())
            .flat_map(|c| chunks[c].live.live_rows().map(move |r| (c, r)))
            .collect();
        expected.sort_by_key(key);
        assert_eq!(
            ordered_live_rows(&chunks),
            expected,
            "{starts:?} {generation}"
        );
    }
}

/// 生产粒度下动态字段经公开并行入口分相求值：两条整源路线（S1 项与布尔树）都被采用，count / Query 与串行
/// 入口逐项相同；异构取值使推断回退的表达式、报错的表达式由串行重跑得到相同结果。
#[cfg(not(feature = "filter-parallel-test"))]
#[test]
fn public_parallel_entries_stage_dynamic_fields_at_service_grain() {
    use crate::data::{InputValues, InsertBatch};
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut vector = FieldSchema::new("vec", DataType::FloatVector);
    vector.dim = Some(128);
    let schema = CollectionSchema {
        functions: Vec::new(),
        fields: vec![id, vector, FieldSchema::new("tag", DataType::Int64)],
        enable_dynamic_field: true,
        properties: vec![],
    };
    let mut collection = Collection::new("p", schema).unwrap();
    let mut rng = Rng(0x7f4a_7c15_9e37_79b9);
    let batch = 1024;
    for b in 0..40_i64 {
        let ids: Vec<i64> = (b * batch..(b + 1) * batch).rev().collect();
        let tags: Vec<i64> = (0..batch).map(|_| rng.below(1000) as i64).collect();
        let metas: Vec<Vec<u8>> = (0..batch)
            .map(|_| {
                let mut row = Map::new();
                row.insert("k".into(), Value::from(rng.below(1000)));
                row.insert("s".into(), Value::from(format!("v{}", rng.below(20))));
                // 一个批里的 `h` 混有字符串：引用它的表达式推断回退 Python。
                let h = if b == 21 && rng.below(64) == 0 {
                    Value::from("x")
                } else {
                    Value::from(rng.below(10))
                };
                row.insert("h".into(), h);
                serde_json::to_vec(&Value::Object(row)).unwrap()
            })
            .collect();
        collection
            .insert(InsertBatch {
                num_rows: batch as usize,
                columns: vec![
                    ("id".into(), InputValues::Int(ids)),
                    (
                        "vec".into(),
                        InputValues::FloatVector {
                            dim: 128,
                            values: vec![0.0; batch as usize * 128],
                        },
                    ),
                    ("tag".into(), InputValues::Int(tags)),
                    (META_FIELD.into(), InputValues::Json(metas)),
                ],
            })
            .unwrap();
    }
    collection.load().unwrap();
    let snapshot = collection.read_snapshot();
    let compute = compute(3);
    for (expr, tree) in [
        ("k > 500 and tag < 300", false),
        ("$meta[\"k\"] > 500", false),
        ("s == \"v7\" or tag == 3", true),
        ("not ($meta[\"k\"] > 500)", true),
    ] {
        let probe =
            Predicate::from_parsed(&ParsedFilter::parse(expr).unwrap(), &snapshot.schema).unwrap();
        assert_eq!(probe.uses_tree(), tree, "{expr}");
        let mut scratch = snapshot.chunks.clone();
        assert!(
            matches!(
                filter_parallel(&mut scratch, &probe, &compute, FilterGrain::SERVICE),
                Batch::Adopted
            ),
            "{expr}"
        );
    }
    let fields = ["id".to_owned(), "tag".to_owned()];
    for expr in [
        "k > 500 and tag < 300",
        "$meta[\"k\"] > 500",
        "s == \"v7\" or tag == 3",
        "h > 4",
        "h + 1 > 4 or tag == 3",
        "k > 9223372036854775808",
        "k in [1, 2, 3] and s like \"v1%\"",
    ] {
        let parsed = ParsedFilter::parse(expr).unwrap();
        let show = |r: Result<QueryResult>| format!("{r:?}");
        assert_eq!(
            format!("{:?}", snapshot.count_filtered_parallel(&parsed, &compute)),
            format!("{:?}", snapshot.count_filtered_parsed(&parsed)),
            "{expr}"
        );
        for (limit, offset) in [(None, 0), (Some(100), 0), (Some(50), 2000)] {
            assert_eq!(
                show(snapshot.query_parallel(&parsed, &fields, limit, offset, &compute)),
                show(snapshot.query_parsed(&parsed, &fields, limit, offset)),
                "{expr}"
            );
        }
    }
}

/// 并发准入：名额用满时不走批量入口（调用方在自己的线程上串行，结果与串行相同），归还后照常并行。
/// 按块路线与整源路线共用同一个名额。
#[test]
fn requests_beyond_the_admission_limit_run_serially() {
    use serde_json::json;
    let chunk_local = predicate("d > 0.5 or s == \"zz\"");
    let chunked = int64_source(0, &[(&[1, 2], &[true, true]), (&[3], &[true])]);
    let staged = dynamic_predicate("x > 1");
    let mut dynamic = meta_source(0, &[json!(1), json!(2)]);
    dynamic.extend(meta_source(1, &[json!(3)]));
    let compute = compute(2);
    let grain = FilterGrain {
        max_requests: 1,
        ..MIN
    };
    for (p, chunks) in [(&chunk_local, &chunked), (&staged, &dynamic)] {
        let serial = outcome(&filter_chunks(chunks, p, Filtering::Serial));
        let held = compute.admit_filter(1).unwrap();
        let mut scratch = chunks.clone();
        assert!(matches!(
            filter_parallel(&mut scratch, p, &compute, grain),
            Batch::NotTried
        ));
        assert_eq!(
            outcome(&filter_chunks(
                chunks,
                p,
                Filtering::Parallel(&compute, grain)
            )),
            serial
        );
        drop(held);
        ADMISSION_HELD_AT_END.set(false);
        let mut scratch = chunks.clone();
        assert!(matches!(
            filter_parallel(&mut scratch, p, &compute, grain),
            Batch::Adopted
        ));
        assert_eq!(outcome(&Ok(scratch)), serial);
        assert!(ADMISSION_HELD_AT_END.get());
        // 批量入口返回后名额已归还。
        assert!(compute.admit_filter(1).is_some());
    }
}
