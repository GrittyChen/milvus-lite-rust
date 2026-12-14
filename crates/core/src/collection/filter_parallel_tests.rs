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
    let ncols = columns.len();
    Chunk {
        data: Arc::new(ChunkData {
            columns,
            meta: None,
            norms: vec![0.0; n].into(),
            seqs: vec![1; n],
            orders,
            sparse: SparseCache::default(),
            graphs: GraphCache::default(),
            json_safe: JsonSafeCache::new(ncols),
        }),
        live: SourceBits::from_live(live),
        global_live: None,
        generation,
        source: SourceId(source),
        row_start,
        source_rank: 0,
    }
}

/// 一个源的块行数：已提交源的多块（这里缩小且长短不一）、整源单块、memtable 的多个写入块（非原始代，
/// 位次打乱）。并行过滤不依赖块的大小与数目（0047 的切块只是其中一种布局）。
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
            python_segments_per_thread: *rng.pick(&[1, 16, usize::MAX]),
            min_python_rows: *rng.pick(&[1, 7, 64, 100_000]),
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
        // 空过滤直接不走批量入口；非空 S1 与按块/分相树均进入批量入口，无法并行或出错时再回退。
        if predicate.is_empty() {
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
    python_segments_per_thread: usize::MAX,
    min_python_rows: 1,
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

/// 引用 JSON 列路径的树走 Python 路线，不能逐块求值；整源分相（0046 第 3 步），键集为空，Python 一相并行
/// 求值，与串行逐位相同。
#[test]
fn trees_over_json_are_staged_without_keys() {
    let mut schema = random_schema();
    schema
        .fields
        .push(crate::schema::FieldSchema::new("j", DataType::Json));
    let parsed = ParsedFilter::parse("d > 0.5 or j[\"k\"] == 1").unwrap();
    let p = Predicate::from_parsed(&parsed, &schema).unwrap();
    assert!(p.requires_source_rows() && !p.chunk_local() && p.python_backend());
    assert_eq!(p.staged_keys(), Some(Vec::new()));
    let mut chunks = int64_source(0, &[(&[0, 0], &[true, true]), (&[BAD], &[true])]);
    for (chunk, texts) in chunks
        .iter_mut()
        .zip([&[r#"{"k":1}"#, r#"{"k":2}"#][..], &[r#"[1]"#][..]])
    {
        Arc::get_mut(&mut chunk.data)
            .unwrap()
            .columns
            .push(ColumnData::Json(
                texts.iter().map(|t| t.as_bytes().to_vec()).collect(),
            ));
    }
    let serial = outcome(&filter_chunks(&chunks, &p, Filtering::Serial));
    // Python 语义下整数与浮点精确比较，`d` 列的 2^53 + 1 不报错。
    assert_eq!(
        serial,
        Ok(vec![
            SourceBits::from_live(&[true, false]),
            SourceBits::from_live(&[true]),
        ])
    );
    assert!(matches!(
        filter_parallel(&mut chunks, &p, &compute(2), MIN),
        Batch::Adopted
    ));
    assert_eq!(outcome(&Ok(chunks)), serial);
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
        python_segments_per_thread: 16,
        min_python_rows: 2048,
    };
    assert_eq!(grain.leaf_rows(1_000_000, 16), 31_250);
    assert_eq!(grain.leaf_rows(10_000_000, 16), 312_500);
    assert_eq!(grain.leaf_rows(10_000, 16), 2048);
    assert_eq!(grain.leaf_rows(0, 16), 2048);
    assert_eq!(MIN.leaf_rows(1_000_000, 16), 1);
    // Python 求值的段数同样随线程数封顶。
    assert_eq!(grain.python_rows(1_000_000, 16), 3907);
    assert_eq!(grain.python_rows(10_000_000, 16), 39_063);
    assert_eq!(grain.python_rows(100_000, 16), 2048);
    assert_eq!(MIN.python_rows(1_000_000, 16), 1);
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
            python_segments_per_thread: 1,
            min_python_rows: 1,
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
            g.max_requests,
            g.python_segments_per_thread,
            g.min_python_rows
        ),
        (2, 2048, 16384, 2, 1 << 22, 1, 16, 2048)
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
    adopted_python: usize,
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
            python_segments_per_thread: *rng.pick(&[1, 16, usize::MAX]),
            min_python_rows: *rng.pick(&[1, 1, 7, 64, 100_000]),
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
            // 采用时与串行逐位相同；串行报错时不得采用。
            Batch::Adopted => {
                assert!(serial.is_ok(), "round {round}: {expr}; grain {grain:?}");
                assert_eq!(outcome(&Ok(scratch)), serial, "round {round}: {expr}");
                if fallbacks > 0 {
                    seen.adopted_python += 1;
                } else if predicate.uses_tree() {
                    seen.adopted_tree += 1;
                } else {
                    seen.adopted_terms += 1;
                }
            }
            Batch::NotTried => seen.not_tried += 1,
            // 串行成功而失败的只有保守的情形：一段回退、另一段在更后的位置出错（串行先判回退）。S1 项路线的
            // 单项表达式只有一个位置，不会出现。
            Batch::Failed if serial.is_ok() => {
                assert!(fallbacks > 0, "round {round}: {expr}; grain {grain:?}");
                assert!(
                    predicate.uses_tree() || expr.contains(" and "),
                    "round {round}: {expr}; grain {grain:?}"
                );
                seen.failed_ok += 1;
            }
            Batch::Failed => seen.failed_err += 1,
        }
    }
    // 两条路线都有采用；回退 Python 的源以 Python 一相采用，保守的失败只有个位数；报错（串行失败）要走到。
    // 种子固定，各门槛取实测的约一半（保守失败实测 2，上限取 20），改动语料的生成后按新的实测重定。
    assert!(
        seen.adopted_terms > 90
            && seen.adopted_tree > 350
            && seen.adopted_python > 1000
            && seen.failed_ok < 20
            && seen.not_tried > 750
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

/// 一个源推断回退 Python，其余源正常：回退是一条路线，不是失败，批量入口采用（Python 求值在行段上并行）。
#[test]
fn one_source_falling_back_to_python_is_adopted() {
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
            let mut scratch = chunks.clone();
            assert!(matches!(
                filter_parallel(&mut scratch, &p, &compute, MIN),
                Batch::Adopted
            ));
            assert_eq!(outcome(&Ok(scratch)), serial, "{expr}");
            let parallel = outcome(&filter_chunks(
                &chunks,
                &p,
                Filtering::Parallel(&compute, MIN),
            ));
            assert_eq!(parallel, serial, "{expr}");
        }
    }
}

/// 各行取 `x`、`y` 两个动态键（`None` 为缺键）的源：一块、全部存活，原始代。
fn meta_pairs(id: u64, rows: &[(Option<Value>, Option<Value>)]) -> Vec<Chunk> {
    let n = rows.len();
    let meta = rows
        .iter()
        .map(|(x, y)| {
            let mut row = Map::new();
            for (key, value) in [("x", x), ("y", y)] {
                if let Some(value) = value {
                    row.insert(key.into(), value.clone());
                }
            }
            row
        })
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

/// 一行一个叶子（`MIN`）与整源一个叶子两种分段。
fn one_leaf() -> FilterGrain {
    FilterGrain {
        min_leaf_rows: usize::MAX,
        ..MIN
    }
}

/// 并行入口的结论：采用时与串行逐位相同；串行报错时必须失败。
fn assert_batch(chunks: &[Chunk], p: &Predicate, grain: FilterGrain, adopted: bool, what: &str) {
    let serial = outcome(&filter_chunks(chunks, p, Filtering::Serial));
    for threads in [1, 2, 16] {
        let compute = compute(threads);
        let mut scratch = chunks.to_vec();
        match filter_parallel(&mut scratch, p, &compute, grain) {
            Batch::Adopted => {
                assert!(adopted, "{what}: adopted, serial {serial:?}");
                assert_eq!(outcome(&Ok(scratch)), serial, "{what}");
            }
            Batch::Failed => assert!(!adopted, "{what}: failed, serial {serial:?}"),
            Batch::NotTried => panic!("{what}: not tried"),
        }
        let parallel = outcome(&filter_chunks(
            chunks,
            p,
            Filtering::Parallel(&compute, grain),
        ));
        assert_eq!(parallel, serial, "{what}");
    }
}

/// 串行按键序推断，第一个不成功的键决定：键 `x` 溢出、键 `y` 推断回退时报溢出；反过来回退 Python。
/// 两个键的问题落在不同的段或同一段，结论都一样。S1 项路线与布尔树路线各一。
#[test]
fn the_first_key_in_key_order_decides_overflow_or_python() {
    for expr in ["x > 1 and y > 1", "(x > 1 and y > 1) or d == 1"] {
        first_key_decides(&dynamic_predicate(expr));
    }
}

fn first_key_decides(p: &Predicate) {
    use serde_json::json;
    let big = json!(9_223_372_036_854_775_808_u64);
    let x_overflows = meta_pairs(
        0,
        &[
            (Some(json!(1)), Some(json!([1]))),
            (Some(big.clone()), Some(json!(5))),
        ],
    );
    let y_overflows = meta_pairs(
        0,
        &[
            (Some(json!([1])), Some(json!(1))),
            (Some(json!(5)), Some(big.clone())),
        ],
    );
    let overflow = outcome(&filter_chunks(&x_overflows, p, Filtering::Serial));
    assert!(
        overflow.as_ref().is_err_and(|e| e.contains("too large")),
        "{overflow:?}"
    );
    assert!(outcome(&filter_chunks(&y_overflows, p, Filtering::Serial)).is_ok());
    for grain in [MIN, one_leaf()] {
        assert_batch(&x_overflows, p, grain, false, "x overflows");
        assert_batch(&y_overflows, p, grain, true, "y overflows");
    }
    // 前一段只在后一个键溢出，后一段在前一个键回退：键序优先于段序，回退 Python。对象字段 `b` 推断为
    // List(Float)（嵌套列表在 1.5 处停止访问），`"s"` 转换时回退。
    let later_key_first = meta_pairs(
        0,
        &[
            (Some(json!({"a": 1, "b": [1.0]})), Some(big.clone())),
            (Some(json!({"a": 1, "b": [1, 1.5, "s"]})), Some(json!(1))),
        ],
    );
    assert!(outcome(&filter_chunks(&later_key_first, p, Filtering::Serial)).is_ok());
    assert_batch(
        &later_key_first,
        p,
        MIN,
        true,
        "key order before segment order",
    );
    // 推断回退的键之后的键不再推断：`x` 推断回退时，`y` 的 Int 类型不能套到 `x` 的取值上（会在 2^63 处溢出）。
    let x_unresolved = meta_pairs(
        0,
        &[
            (Some(big.clone()), Some(json!(1))),
            (Some(json!([1])), Some(json!(2))),
        ],
    );
    assert!(outcome(&filter_chunks(&x_unresolved, p, Filtering::Serial)).is_ok());
    for grain in [MIN, one_leaf()] {
        assert_batch(&x_unresolved, p, grain, true, "x unresolved");
    }
}

/// 同一个键内按行序第一个转换失败的元素决定：对象字段 `a` 推断为 Int、`b` 推断为 List(Float)（嵌套列表
/// 在 1.5 处停止访问，`"s"` 不计入推断，转换时回退）；一行回退、一行溢出，谁在前谁决定。
#[test]
fn the_first_failing_row_of_a_key_decides_overflow_or_python() {
    use serde_json::json;
    let p = dynamic_predicate("x > 1");
    let fallback = json!({"a": 1, "b": [1, 1.5, "s"]});
    let overflow = json!({"a": 9_223_372_036_854_775_808_u64, "b": [1.0]});
    let python_first = meta_source(0, &[fallback.clone(), overflow.clone()]);
    let overflow_first = meta_source(0, &[overflow, fallback]);
    assert!(outcome(&filter_chunks(&python_first, &p, Filtering::Serial)).is_ok());
    assert!(outcome(&filter_chunks(&overflow_first, &p, Filtering::Serial)).is_err());
    for grain in [MIN, one_leaf()] {
        assert_batch(&python_first, &p, grain, true, "fallback first");
        assert_batch(&overflow_first, &p, grain, false, "overflow first");
    }
}

/// 列式求值只有部分段回退（`x > 0.5` 只在超出 2^53 的整数所在的段回退）时整源走 Python：`x in ["1"]` 列式
/// 把 `"1"` 转成 1 而命中，Python 的 `1 in ["1"]` 为假，混用两种结果会不同。
#[test]
fn a_source_with_any_python_segment_is_evaluated_wholly_in_python() {
    use serde_json::json;
    let p = dynamic_predicate("x in [\"1\"] and x > 0.5");
    let chunks = meta_source(0, &[json!(1), json!(1), json!(BAD)]);
    let serial = outcome(&filter_chunks(&chunks, &p, Filtering::Serial)).unwrap();
    assert_eq!(serial[0], SourceBits::new(3));
    let only_small = meta_source(0, &[json!(1), json!(1)]);
    assert_eq!(
        outcome(&filter_chunks(&only_small, &p, Filtering::Serial)).unwrap()[0],
        SourceBits::from_live(&[true, true])
    );
    for grain in [MIN, one_leaf()] {
        assert_batch(&chunks, &p, grain, true, "mixed segments");
    }
}

/// 前一批列式、后一批 Python、再一批列式（`MIN` 每源一批），以及同一批中相邻的两种源：各源按自己的裁决写回。
#[test]
fn columnar_and_python_sources_are_written_back_independently() {
    use serde_json::json;
    for expr in ["x > 1", "x > 1 or d == 1"] {
        let p = dynamic_predicate(expr);
        let mut chunks = meta_source(0, &[json!(1), json!(2), json!(3)]);
        chunks.extend(meta_source(1, &[json!(true), json!(2.5), json!("a")]));
        chunks.extend(meta_source(2, &[json!(5), json!(0)]));
        for grain in [
            MIN,
            one_leaf(),
            FilterGrain {
                batch_rows: usize::MAX,
                ..MIN
            },
        ] {
            assert_batch(&chunks, &p, grain, true, expr);
        }
    }
}

/// 布尔树在推断成功后由列式内核回退（整数列没有 `like` 的内核）：Hybrid 以 Python 求值采用，与串行相同。
#[test]
fn hybrid_kernel_fallback_is_adopted() {
    use serde_json::json;
    let p = dynamic_predicate("x like \"a%\" or d == 1");
    let chunks = meta_source(0, &[json!(1), json!(2), json!(3)]);
    let before = crate::filter::PYTHON_FALLBACKS.with(|n| n.get());
    assert!(outcome(&filter_chunks(&chunks, &p, Filtering::Serial)).is_ok());
    assert!(crate::filter::PYTHON_FALLBACKS.with(|n| n.get()) > before);
    for grain in [MIN, one_leaf()] {
        assert_batch(&chunks, &p, grain, true, "hybrid kernel fallback");
    }
}

/// Python 求值出错（`in` 的左侧是列表：unhashable）时交给串行，报错与串行相同。
#[test]
fn python_errors_fall_back_to_the_serial_path() {
    use serde_json::json;
    for expr in ["x in [1]", "x in [1] or d == 1"] {
        let p = dynamic_predicate(expr);
        let mut chunks = meta_source(0, &[json!(true), json!(2.5)]);
        chunks.extend(meta_source(1, &[json!(1), json!([1])]));
        assert!(outcome(&filter_chunks(&chunks, &p, Filtering::Serial)).is_err());
        for grain in [MIN, one_leaf()] {
            assert_batch(&chunks, &p, grain, false, expr);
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

/// 失败后必须从快照重新串行：已写回的批改变了源的存活行，在它上面重新推断的结果不同。源 0 的
/// `[1.5, 2^63]` 推断为 Float，2^63 超出 ±2^53 转换回退，Python 求值只保留 2^63；只剩它时推断为 Int，转换
/// 溢出而报错。源 1 的 Python 求值报错（`in` 的左侧是列表），使第二批失败。两次报错的文案不同。
#[test]
fn failure_restarts_from_the_snapshot() {
    use serde_json::json;
    let p = dynamic_predicate("x in [9223372036854775808]");
    let mut chunks = meta_source(0, &[json!(1.5), json!(9_223_372_036_854_775_808_u64)]);
    chunks.extend(meta_source(1, &[json!(1), json!([1])]));
    let serial = outcome(&filter_chunks(&chunks, &p, Filtering::Serial));
    assert!(serial.is_err());
    let mut scratch = chunks.clone();
    assert!(matches!(
        filter_parallel(&mut scratch, &p, &compute(2), MIN),
        Batch::Failed
    ));
    assert_eq!(scratch[0].live, SourceBits::from_live(&[false, true]));
    let rerun_on_written = outcome(&filter_chunks(&scratch, &p, Filtering::Serial));
    assert!(rerun_on_written.is_err());
    assert_ne!(rerun_on_written, serial);
    let parallel = outcome(&filter_chunks(
        &chunks,
        &p,
        Filtering::Parallel(&compute(2), MIN),
    ));
    assert_eq!(parallel, serial);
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
    assert_eq!(plan.python_rows, 1);
    // Python 段的行数由存活行总数（145）与线程数定：max(3, ⌈145 / (4 × 2)⌉) = 19。
    let python = FilterGrain {
        python_segments_per_thread: 2,
        min_python_rows: 3,
        ..MIN
    };
    assert_eq!(
        plan_staged(&chunks, &whole, python, 4).unwrap().python_rows,
        19
    );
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
    // `h` 的取值混有字符串：推断回退的源以 Python 一相求值，同样采用。
    for (expr, tree) in [
        ("k > 500 and tag < 300", false),
        ("$meta[\"k\"] > 500", false),
        ("s == \"v7\" or tag == 3", true),
        ("not ($meta[\"k\"] > 500)", true),
        ("h > 4", false),
        ("h + 1 > 4 or tag == 3", true),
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
/// 按块路线与整源路线共用同一个名额。串行期间计入计算池的串行过滤数、返回后减回，并行采用时不计入
/// （0046「按节奏提交」）。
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
        SERIAL_COUNTED.set(None);
        assert_eq!(
            outcome(&filter_chunks(
                chunks,
                p,
                Filtering::Parallel(&compute, grain)
            )),
            serial
        );
        // 钩子在串行循环内读计数：守卫提前释放（不只是立即丢弃）也会被发现。
        assert_eq!(SERIAL_COUNTED.get(), Some(1));
        assert_eq!(compute.serial_filter_count(), 0);
        drop(held);
        ADMISSION_HELD_AT_END.set(false);
        let mut scratch = chunks.clone();
        assert!(matches!(
            filter_parallel(&mut scratch, p, &compute, grain),
            Batch::Adopted
        ));
        assert_eq!(outcome(&Ok(scratch)), serial);
        assert!(ADMISSION_HELD_AT_END.get());
        SERIAL_COUNTED.set(None);
        assert_eq!(
            outcome(&filter_chunks(
                chunks,
                p,
                Filtering::Parallel(&compute, grain)
            )),
            serial
        );
        assert_eq!(SERIAL_COUNTED.get(), None);
        // 批量入口返回后名额已归还。
        assert!(compute.admit_filter(1).is_some());
    }
}

/// 一段转换回退、另一段转换通过后求值出错（字面量超出 int64）：串行在转换处判回退、不走到求值，
/// 分相同样以 Python 求值采用，不因另一段的求值出错而重跑。
#[test]
fn a_conversion_fallback_precedes_evaluation_errors_of_other_segments() {
    use serde_json::json;
    let p = dynamic_predicate("x in [9223372036854775808]");
    let chunks = meta_source(0, &[json!(1.5), json!(9_223_372_036_854_775_808_u64)]);
    assert_eq!(
        outcome(&filter_chunks(&chunks, &p, Filtering::Serial)),
        Ok(vec![SourceBits::from_live(&[false, true])])
    );
    for grain in [MIN, one_leaf()] {
        assert_batch(&chunks, &p, grain, true, "conversion before evaluation");
    }
}

/// [`random_schema`] 之后追加 JSON 字段 `j`、ARRAY<INT64> 字段 `arr` 与可分词匹配的 VARCHAR 字段 `t`，都可空。
fn python_schema(dynamic: bool) -> CollectionSchema {
    let nullable = |mut field: FieldSchema| {
        field.nullable = true;
        field
    };
    let mut arr = FieldSchema::new("arr", DataType::Array);
    arr.element_type = Some(DataType::Int64);
    arr.max_capacity = Some(4);
    let mut t = FieldSchema::new("t", DataType::VarChar);
    t.max_length = Some(32);
    t.enable_analyzer = true;
    t.enable_match = true;
    let mut schema = random_schema();
    schema.enable_dynamic_field = dynamic;
    schema.fields.extend([
        nullable(FieldSchema::new("j", DataType::Json)),
        nullable(arr),
        nullable(t),
    ]);
    schema
}

/// `n` 层嵌套的列表，最内层是 1。
fn deep_list(n: usize) -> String {
    format!("{}1{}", "[".repeat(n), "]".repeat(n))
}

/// 干净的 JSON 字段取值：重复键、转义、宽整数、顶层非对象、再解码一层的字符串、无效文本（取值为 None）。
const JSON_TEXTS: [&str; 11] = [
    r#"{"k":1,"a":{"b":2},"l":[1,2],"s":"abc"}"#,
    r#"{"k":2.5,"l":[3,"x"],"s":"a"}"#,
    r#"{"k":"x","a":{"b":"y"},"l":[[1],2]}"#,
    r#"{"k":-1,"l":[]}"#,
    r#"{"k":1,"k":3,"s":"aé"}"#,
    r#"{"k":9223372036854775808,"a":{"b":1.5}}"#,
    "[1,2,3]",
    r#""abc""#,
    r#""{\"k\":1}""#,
    "null",
    "{bad",
];

/// 逐行报错的 JSON 字段取值：超出深度上限、无效 UTF-8；另有一种取值类型异常、不报错。
fn dirty_json(rng: &mut Rng) -> Vec<u8> {
    match rng.below(3) {
        0 => br#"{"k":[1],"l":[1]}"#.to_vec(),
        1 => deep_list(9998).into_bytes(),
        _ => b"{\"k\":\"\xff\"}".to_vec(),
    }
}

/// 给每个块追加 [`python_schema`] 的三列。少数源混入逐行报错的 JSON 取值，多数源干净。
fn with_python_columns(rng: &mut Rng, chunks: Vec<Chunk>) -> Vec<Chunk> {
    let schema = python_schema(false);
    let arr = schema.fields.iter().find(|f| f.name == "arr").unwrap();
    let mut odds = std::collections::HashMap::new();
    chunks
        .into_iter()
        .map(|mut chunk| {
            let odd = *odds.entry(chunk.source).or_insert_with(|| {
                if rng.below(4) == 0 {
                    *rng.pick(&[40, 200])
                } else {
                    0
                }
            });
            let n = chunk.live.len;
            let mut texts = Vec::with_capacity(n);
            let mut valid = Vec::with_capacity(n);
            for _ in 0..n {
                valid.push(rng.below(6) != 0);
                texts.push(if odd > 0 && rng.below(odd) == 0 {
                    dirty_json(rng)
                } else {
                    rng.pick(&JSON_TEXTS).as_bytes().to_vec()
                });
            }
            let arrays = crate::data::InputValues::Array(
                (0..n)
                    .map(|_| {
                        (rng.below(6) != 0).then(|| {
                            crate::data::InputValues::Int(
                                (0..rng.below(5))
                                    .map(|_| *rng.pick(&[1, 2, 3, -1]))
                                    .collect(),
                            )
                        })
                    })
                    .collect(),
            );
            let words = ["foo bar", "baz", "", "Foo qux", "bar baz foo", "qux"];
            let text_valid: Vec<bool> = (0..n).map(|_| rng.below(5) != 0).collect();
            let text = (0..n).map(|_| rng.pick(&words).to_string()).collect();
            let columns = &mut Arc::get_mut(&mut chunk.data).unwrap().columns;
            columns.push(ColumnData::Json(texts).with_validity(&valid));
            columns.push(crate::data::array::convert(arr, &arrays).unwrap());
            columns.push(ColumnData::VarChar(text).with_validity(&text_valid));
            chunk
        })
        .collect()
}

/// Python 路线的叶子：JSON 字段路径、`json_contains`、数组函数、算术、LIKE。
fn python_leaf(rng: &mut Rng) -> String {
    let op = *rng.pick(&["==", "!=", "<", ">="]);
    match rng.below(13) {
        0 => format!(
            "j[\"k\"] {op} {}",
            rng.pick(&["1", "2.5", "\"x\"", "-1", "9223372036854775808"])
        ),
        1 => "j[\"a\"][\"b\"] > 1".into(),
        2 => "j[\"l\"][0] == 1".into(),
        3 => format!(
            "json_contains(j[\"l\"], {})",
            rng.pick(&["1", "\"x\"", "[1]"])
        ),
        4 => "json_contains_any(j[\"l\"], [3, 2])".into(),
        5 => format!("array_contains(arr, {})", rng.pick(&["1", "2", "3"])),
        6 => "array_contains_all(arr, [1, 2])".into(),
        7 => format!("array_length(arr) {op} 1"),
        8 => "arr[0] == 1".into(),
        9 => "j[\"k\"] + 1 > 1".into(),
        10 => "j[\"l\"][1] == \"x\"".into(),
        11 => "j[\"s\"] like \"a%\"".into(),
        _ => "json_contains(j, 1)".into(),
    }
}

fn text_leaf(rng: &mut Rng) -> String {
    format!(
        "text_match(t, \"{}\")",
        rng.pick(&["foo", "bar baz", "qux", "nothing"])
    )
}

/// Python 路线的树与含 text_match 的树（列式一相判回退）；与之组合的操作数在列式一相可能先报错（`d` 列的
/// 2^53 + 1 与浮点比较）或推断回退（动态键）。
fn python_expr(rng: &mut Rng, dynamic: bool) -> String {
    let other = |rng: &mut Rng| {
        if dynamic && rng.below(2) == 0 {
            dynamic_term(rng, false)
        } else {
            boolean(rng, 1)
        }
    };
    match rng.below(7) {
        0 => python_leaf(rng),
        1 => format!("{} or {}", python_leaf(rng), other(rng)),
        2 => {
            let second = if rng.below(2) == 0 {
                text_leaf(rng)
            } else {
                python_leaf(rng)
            };
            format!(
                "({} and {second}) or not ({})",
                python_leaf(rng),
                other(rng)
            )
        }
        3 => text_leaf(rng),
        4 => format!("{} and {}", other(rng), text_leaf(rng)),
        5 => format!("not ({} or {})", text_leaf(rng), other(rng)),
        _ => format!("{} or ({} and {})", other(rng), text_leaf(rng), other(rng)),
    }
}

#[derive(Default, Debug)]
struct PythonSeen {
    adopted_python: usize,
    adopted_text: usize,
    not_tried: usize,
    failed_ok: usize,
    failed_err_python: usize,
    failed_err_text: usize,
    rejected: usize,
}

/// 0046 第 3 步：Python 路线的树（键集为空，直接进 Python 一相）与含 text_match 的树（保留列式一相）分相
/// 并行。判据同 0045：串行报错时并行必须失败；采用时位图逐位相同；Python 路线的树串行不报错时不得失败。
#[test]
fn staged_filter_matches_serial_on_python_and_text_match_trees() {
    let schemas = [python_schema(false), python_schema(true)];
    let computes: Vec<Compute> = [1, 2, 3, 16].into_iter().map(compute).collect();
    let mut rng = Rng(0x0046_0003_5eed_0001);
    let mut seen = PythonSeen::default();
    for round in 0..4_000 {
        let dynamic = rng.below(2) == 0;
        let expr = python_expr(&mut rng, dynamic);
        let predicate = ParsedFilter::parse(&expr)
            .and_then(|parsed| Predicate::from_parsed(&parsed, &schemas[usize::from(dynamic)]));
        let Ok(predicate) = predicate else {
            seen.rejected += 1;
            continue;
        };
        let text = !predicate.python_backend();
        assert!(
            predicate.staged_keys().is_some() && !predicate.chunk_local(),
            "round {round}: {expr}"
        );
        // 同时含 JSON 路径与 text_match 的树走 Python 路线，text_match 在 Python 一相逐行求值。
        assert!(
            !text || expr.contains("text_match"),
            "round {round}: {expr}"
        );
        let chunks = if dynamic {
            dynamic_layout(&mut rng)
        } else {
            layout(&mut rng)
        };
        let chunks = with_python_columns(&mut rng, chunks);
        let grain = FilterGrain {
            leaves_per_thread: *rng.pick(&[1, 2, 64, usize::MAX]),
            min_leaf_rows: *rng.pick(&[1, 1, 3, 64, 200, 100_000]),
            min_rows: *rng.pick(&[0, 0, 0, 1, 300]),
            min_leaves: *rng.pick(&[0, 1, 1, 2, 3]),
            batch_rows: *rng.pick(&[1, 50, 200, usize::MAX]),
            max_requests: *rng.pick(&[1, usize::MAX]),
            python_segments_per_thread: *rng.pick(&[1, 16, usize::MAX]),
            min_python_rows: *rng.pick(&[1, 1, 7, 64, 100_000]),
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
            Batch::Adopted => {
                assert!(serial.is_ok(), "round {round}: {expr}; grain {grain:?}");
                assert_eq!(outcome(&Ok(scratch)), serial, "round {round}: {expr}");
                if text {
                    seen.adopted_text += 1;
                } else {
                    seen.adopted_python += 1;
                }
            }
            Batch::NotTried => seen.not_tried += 1,
            // 只有含 text_match 的树会有 0045 的保守失败：一段回退、另一段在更后的位置出错。
            Batch::Failed if serial.is_ok() => {
                assert!(
                    text && fallbacks > 0,
                    "round {round}: {expr}; grain {grain:?}"
                );
                seen.failed_ok += 1;
            }
            Batch::Failed if text => seen.failed_err_text += 1,
            Batch::Failed => seen.failed_err_python += 1,
        }
    }
    // 两类树都有采用与报错；含 text_match 的树的保守失败这批语料没有出现（实测 0，上限同 0045 取 20）。被拒的
    // 只来自 0045 的动态键生成器（`$meta[...] in`、类型不相容的列表）。种子固定，各门槛取实测的约一半，改动
    // 语料的生成后按新的实测重定。
    assert!(
        seen.adopted_python > 450
            && seen.adopted_text > 650
            && seen.not_tried > 550
            && seen.failed_ok < 20
            && seen.failed_err_python > 140
            && seen.failed_err_text > 80
            && seen.rejected < 200,
        "{seen:?}"
    );
}

/// 9996 层的合法文档（深度上限 9997 之内）在计算池线程上求值：校验与定位不递归，片段解码是平面节点，比较
/// 用工作栈，计算池线程的默认栈够用，结果与串行相同。超出上限的文档两边同样报错。
#[test]
fn deep_json_documents_evaluate_on_compute_threads() {
    let mut schema = random_schema();
    schema.fields.push(FieldSchema::new("j", DataType::Json));
    let s = schema.fields.iter().position(|f| f.name == "s").unwrap();
    let source = |text: &str| {
        let mut chunks = int64_source(0, &[(&[0], &[true]), (&[0], &[true])]);
        for chunk in &mut chunks {
            let columns = &mut Arc::get_mut(&mut chunk.data).unwrap().columns;
            columns[s] = ColumnData::VarChar(vec![text.to_owned()]);
            columns.push(ColumnData::Json(vec![text.as_bytes().to_vec()]));
        }
        chunks
    };
    let valid = source(&deep_list(9996));
    let too_deep = source(&deep_list(9998));
    for (expr, chunks, expected) in [
        ("j[0] == j[0]", &valid, Some(true)),
        ("json_contains(j, 1)", &valid, Some(false)),
        ("array_length(j) == 1", &valid, Some(true)),
        ("j[0] + j[0] != j[0]", &valid, Some(true)),
        ("s[0] == j[0]", &valid, Some(true)),
        ("j[0] == 1", &too_deep, None),
        ("s[0] == 1 or d == 0", &too_deep, None),
    ] {
        let p = Predicate::from_parsed(&ParsedFilter::parse(expr).unwrap(), &schema).unwrap();
        assert!(p.python_backend(), "{expr}");
        let serial = outcome(&filter_chunks(chunks, &p, Filtering::Serial));
        match expected {
            Some(hit) => assert_eq!(serial, Ok(vec![SourceBits::from_live(&[hit]); 2]), "{expr}"),
            None => assert!(serial.is_err(), "{expr}: {serial:?}"),
        }
        for threads in [1, 2] {
            let compute = compute(threads);
            let mut scratch = chunks.clone();
            let batch = filter_parallel(&mut scratch, &p, &compute, MIN);
            assert_eq!(
                matches!(batch, Batch::Adopted),
                expected.is_some(),
                "{expr}"
            );
            if expected.is_some() {
                assert_eq!(outcome(&Ok(scratch)), serial, "{expr}");
            }
            assert_eq!(
                outcome(&filter_chunks(
                    chunks,
                    &p,
                    Filtering::Parallel(&compute, MIN)
                )),
                serial,
                "{expr}"
            );
        }
    }
}

/// 生产粒度下 Python 路线的树与含 text_match 的树经公开并行入口分相求值（0046 第 3 步）：都被采用，count /
/// Query 与串行入口逐项相同；报错的表达式由串行重跑得到相同结果。
#[cfg(not(feature = "filter-parallel-test"))]
#[test]
fn public_parallel_entries_stage_python_trees_at_service_grain() {
    use crate::data::{InputValues, InsertBatch};
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut vector = FieldSchema::new("vec", DataType::FloatVector);
    vector.dim = Some(8);
    let mut arr = FieldSchema::new("arr", DataType::Array);
    arr.element_type = Some(DataType::Int64);
    arr.max_capacity = Some(8);
    let mut txt = FieldSchema::new("txt", DataType::VarChar);
    txt.max_length = Some(64);
    txt.enable_analyzer = true;
    txt.enable_match = true;
    let schema = CollectionSchema {
        functions: Vec::new(),
        fields: vec![
            id,
            vector,
            FieldSchema::new("tag", DataType::Int64),
            FieldSchema::new("j", DataType::Json),
            arr,
            txt,
        ],
        enable_dynamic_field: true,
        properties: vec![],
    };
    let mut collection = Collection::new("p", schema).unwrap();
    let mut rng = Rng(0x0046_0003_7a9e_0002);
    let batch = 1024;
    let words = ["alpha", "beta", "gamma", "delta", "omega"];
    for b in 0..40_i64 {
        let n = batch as usize;
        let ids: Vec<i64> = (b * batch..(b + 1) * batch).rev().collect();
        let tags: Vec<i64> = (0..n).map(|_| rng.below(1000) as i64).collect();
        let docs: Vec<Vec<u8>> = (0..n)
            .map(|_| {
                // 一个批里的 `l` 有列表元素：`j["l"][0] + 1` 在这些行上是列表加整数（None），不报错。
                let first = if b == 21 && rng.below(64) == 0 {
                    "[1]".to_owned()
                } else {
                    rng.below(10).to_string()
                };
                format!(
                    r#"{{"k":{},"c":"c{}","a":{{"b":{}}},"l":[{first},{}]}}"#,
                    rng.below(1000),
                    rng.below(20),
                    rng.below(100),
                    rng.below(10)
                )
                .into_bytes()
            })
            .collect();
        let arrays = InputValues::Array(
            (0..n)
                .map(|_| {
                    Some(InputValues::Int(
                        (0..1 + rng.below(8))
                            .map(|_| rng.below(10) as i64)
                            .collect(),
                    ))
                })
                .collect(),
        );
        let texts: Vec<String> = (0..n)
            .map(|_| format!("{} {}", rng.pick(&words), rng.pick(&words)))
            .collect();
        let metas: Vec<Vec<u8>> = (0..n)
            .map(|_| format!(r#"{{"o":{{"b":{}}}}}"#, rng.below(100)).into_bytes())
            .collect();
        collection
            .insert(InsertBatch {
                num_rows: n,
                columns: vec![
                    ("id".into(), InputValues::Int(ids)),
                    (
                        "vec".into(),
                        InputValues::FloatVector {
                            dim: 8,
                            values: vec![0.0; n * 8],
                        },
                    ),
                    ("tag".into(), InputValues::Int(tags)),
                    ("j".into(), InputValues::Json(docs)),
                    ("arr".into(), arrays),
                    ("txt".into(), InputValues::Str(texts)),
                    (META_FIELD.into(), InputValues::Json(metas)),
                ],
            })
            .unwrap();
    }
    collection.load().unwrap();
    let snapshot = collection.read_snapshot();
    let compute = compute(3);
    let adopted = [
        "j[\"k\"] > 500",
        "j[\"c\"] == \"c7\"",
        "j[\"a\"][\"b\"] > 50",
        "json_contains(j[\"l\"], 3)",
        "j[\"k\"] > 500 and tag > 700",
        "$meta[\"o\"][\"b\"] > 50",
        "array_contains(arr, 3)",
        "array_length(arr) > 4",
        "j[\"l\"][0] + 1 > 5",
        "text_match(txt, \"alpha\")",
        "tag > 500 and text_match(txt, \"beta gamma\")",
        "text_match(txt, \"omega\") or o > 50",
    ];
    for expr in adopted {
        let probe =
            Predicate::from_parsed(&ParsedFilter::parse(expr).unwrap(), &snapshot.schema).unwrap();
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
    // 超出 int64 的算术按 Python 精确整数求值、不报错；字符串重复超出单行预算（约 80 MB）报错。
    for expr in adopted.into_iter().chain([
        "j[\"k\"] + 9223372036854775807 * 2 > 0",
        "j[\"c\"] * 20000000 == j[\"c\"]",
    ]) {
        let parsed = ParsedFilter::parse(expr).unwrap();
        assert_eq!(
            snapshot.count_filtered_parsed(&parsed).is_err(),
            expr.contains("20000000"),
            "{expr}"
        );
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

/// [`python_schema`] 的一个源：一块、全部存活，`d` 列与 JSON 字段 `j`、匹配字段 `t` 按给定值，`arr` 为空列表。
fn python_source(d: &[i64], j: &[&[u8]], t: &[&str]) -> Vec<Chunk> {
    let schema = python_schema(false);
    let arr = schema.fields.iter().find(|f| f.name == "arr").unwrap();
    let mut chunks = int64_source(0, &[(d, &vec![true; d.len()])]);
    let columns = &mut Arc::get_mut(&mut chunks[0].data).unwrap().columns;
    columns.push(ColumnData::Json(j.iter().map(|v| v.to_vec()).collect()));
    columns.push(
        crate::data::array::convert(
            arr,
            &crate::data::InputValues::Array(
                (0..d.len())
                    .map(|_| Some(crate::data::InputValues::Int(Vec::new())))
                    .collect(),
            ),
        )
        .unwrap(),
    );
    columns.push(ColumnData::VarChar(
        t.iter().map(|s| s.to_string()).collect(),
    ));
    chunks
}

/// 判 Python 的源按计划的 `python_rows` 另行切段写回，不沿用叶子的切法：10 行、叶子每行一个、Python 段
/// max(3, ⌈10 / (2 × 1)⌉) = 5 行，写回的是两段，拼起来与串行相同。
#[test]
fn python_sources_are_written_back_in_python_segments() {
    let schema = python_schema(false);
    let j: Vec<Vec<u8>> = (0..10)
        .map(|i| format!("{{\"k\": {i}}}").into_bytes())
        .collect();
    let j: Vec<&[u8]> = j.iter().map(|v| v.as_slice()).collect();
    let chunks = python_source(&[0; 10], &j, &["a"; 10]);
    let predicate =
        Predicate::from_parsed(&ParsedFilter::parse("j[\"k\"] > 3").unwrap(), &schema).unwrap();
    assert!(predicate.python_backend());
    let grain = FilterGrain {
        python_segments_per_thread: 1,
        min_python_rows: 3,
        ..MIN
    };
    let compute = compute(2);
    let whole = source_ranges(&chunks);
    let plan = plan_staged(&chunks, &whole, grain, compute.threads()).unwrap();
    assert_eq!((plan.leaf_rows, plan.python_rows), (1, 5));
    let keys = predicate.staged_keys().unwrap();
    let (_, masks) =
        staged_masks(&chunks, &plan.sources, &keys, &predicate, &compute, &plan).unwrap();
    let ranges: Vec<_> = masks.iter().map(|(s, r, _)| (*s, r.clone())).collect();
    assert_eq!(ranges, vec![(0, 0..5), (0, 5..10)]);
    let bits: Vec<bool> = masks
        .iter()
        .flat_map(|(_, r, m)| (0..r.len()).map(move |i| m.get(i)))
        .collect();
    assert_eq!(bits, (0..10).map(|i| i > 3).collect::<Vec<_>>());
    assert_eq!(
        outcome(&filter_chunks(
            &chunks,
            &predicate,
            Filtering::Parallel(&compute, grain)
        )),
        outcome(&filter_chunks(&chunks, &predicate, Filtering::Serial))
    );
}

/// 含 text_match 的树保留列式一相：动态键推断为整数而取值超出 int64 时，串行在转换处报溢出，先于求值，也就
/// 先于 text_match 的回退，分相必须失败；跳过列式一相直接做 Python 求值会按精确整数比较、不报错而被误采用。
/// 取值都在 int64 内时串行在 text_match 处回退，分相以 Python 一相采用。
#[test]
fn text_match_trees_keep_the_columnar_error_order() {
    use serde_json::json;
    let schema = python_schema(true);
    let source = |x: [Value; 2]| -> Vec<Chunk> {
        let meta = x
            .iter()
            .map(|v| [("x".to_owned(), v.clone())].into_iter().collect())
            .collect();
        let mut chunks = python_source(&[0, 0], &[b"{}", b"{}"], &["foo", "bar"]);
        let chunk = chunks.remove(0);
        vec![with_meta(chunk, meta)]
    };
    let wide = source([json!(1), json!(9_223_372_036_854_775_808_u64)]);
    let narrow = source([json!(1), json!(2)]);
    for (expr, chunks, expected) in [
        ("x > 0 and text_match(t, \"foo\")", &wide, None),
        ("text_match(t, \"foo\") or x > 0", &wide, None),
        (
            "x > 1 or text_match(t, \"foo\")",
            &narrow,
            Some([true, true]),
        ),
        (
            "text_match(t, \"foo\") and x > 1",
            &narrow,
            Some([false, false]),
        ),
    ] {
        let p = Predicate::from_parsed(&ParsedFilter::parse(expr).unwrap(), &schema).unwrap();
        assert!(
            !p.python_backend() && p.staged_keys() == Some(vec!["x"]),
            "{expr}"
        );
        let serial = outcome(&filter_chunks(chunks, &p, Filtering::Serial));
        match expected {
            Some(hits) => assert_eq!(serial, Ok(vec![SourceBits::from_live(&hits)]), "{expr}"),
            None => assert!(serial.is_err(), "{expr}: {serial:?}"),
        }
        for grain in [MIN, one_leaf()] {
            assert_batch(chunks, &p, grain, expected.is_some(), expr);
        }
    }
}

/// 含 text_match 的树引用 JSON 字段本身时，列式一相先取列：无效 UTF-8 在取列时报错（串行在回退之前报错），
/// 分相判取列出错、必须失败。无效的取值放在 `t` 命中的行上，前两个表达式在这一行由 text_match 短路、Python
/// 求值不读 `j`，所以跳过列式一相或把取列出错当作回退时会被误采用。
#[test]
fn text_match_trees_fail_when_columns_cannot_be_read() {
    let schema = python_schema(false);
    let chunks = python_source(&[0, 0], &[b"\"x\"", b"\"\xff\""], &["bar", "foo"]);
    for expr in [
        "text_match(t, \"foo\") or j == \"x\"",
        "not text_match(t, \"foo\") and j == \"x\"",
        "j == \"x\" or text_match(t, \"foo\")",
    ] {
        let p = Predicate::from_parsed(&ParsedFilter::parse(expr).unwrap(), &schema).unwrap();
        assert!(!p.python_backend(), "{expr}");
        let serial = outcome(&filter_chunks(&chunks, &p, Filtering::Serial));
        assert!(serial.is_err(), "{expr}: {serial:?}");
        for grain in [MIN, one_leaf()] {
            assert_batch(&chunks, &p, grain, false, expr);
        }
    }
}

/// 0050 支柱 1：S1 非空简单谓词（含稀疏块与主键 `in`）纳入 `filter_parallel`，空过滤不进批量入口，
/// 报错时返回 `Batch::Failed` 并由串行按源序/块序报出第一个错误。
#[test]
fn s1_parallel_adopts_sparse_chunks_pk_in_and_preserves_errors() {
    let schema = random_schema();
    // 存活不足一半的稀疏块同样可被 S1 并行采用，且 `plan_s1_leaves.total` 按存活行数统计。
    let chunks = vec![
        int64_source(0, &[(&[1, 2, 3, 4], &[true, false, false, false])]).remove(0),
        int64_source(1, &[(&[5, 6, 7, 8], &[false, false, true, false])]).remove(0),
    ];
    let plan = plan_s1_leaves(&chunks, MIN, 2);
    assert_eq!(plan.total, 2);
    assert_eq!(plan.tasks, vec![0, 1]);

    // 空过滤不进批量入口。
    let empty = Predicate::from_parsed(&ParsedFilter::parse("").unwrap(), &schema).unwrap();
    let mut scratch = chunks.clone();
    assert!(matches!(
        filter_parallel(&mut scratch, &empty, &compute(2), MIN),
        Batch::NotTried
    ));

    // 普通 S1 范围比较、多 and 与主键 `in` 在并行下被采用且与串行逐位相同。
    for expr in [
        "d >= 1 and d <= 7",
        "d == 7",
        "id in [0, 1, 2, 3, 4]",
        "s == \"a\"",
    ] {
        let p = Predicate::from_parsed(&ParsedFilter::parse(expr).unwrap(), &schema).unwrap();
        assert!(!p.requires_source_rows(), "{expr}");
        assert_batch(&chunks, &p, MIN, true, expr);
    }

    // 稀疏块存活行低于 min_rows 时不误触发并行调度。
    let mut high_min = MIN;
    high_min.min_rows = 3;
    let p = Predicate::from_parsed(&ParsedFilter::parse("d > 0").unwrap(), &schema).unwrap();
    let mut scratch = chunks.clone();
    assert!(matches!(
        filter_parallel(&mut scratch, &p, &compute(2), high_min),
        Batch::NotTried
    ));

    // S1 越界错在任意叶子发生时回退串行，且跨源错误顺序与串行一致。
    let err_chunks = vec![
        int64_source(0, &[(&[1, BAD], &[true, true])]).remove(0),
        int64_source(1, &[(&[BAD + 1], &[true])]).remove(0),
    ];
    let p_err = Predicate::from_parsed(&ParsedFilter::parse("d < 0 and d > 1.0").unwrap(), &schema)
        .unwrap();
    assert!(!p_err.requires_source_rows());
    assert_batch(&err_chunks, &p_err, MIN, false, "s1 error order");
}

/// 0050 支柱 1.3：稀疏/BM25 检索在多个已提交段上并行过滤与串行一致，且保留 `negative_top_k`
/// 与跨段报错先后，串行回退释放 `serial_filter` 计数。
#[test]
fn sparse_committed_segments_filter_in_parallel_and_preserve_error_order() {
    use crate::schema::{CollectionSchema, DataType, FieldSchema};
    use crate::{InputValues, InsertBatch, QueryVectors, SearchRequest};

    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let schema = CollectionSchema {
        functions: Vec::new(),
        fields: vec![
            id,
            FieldSchema::new("tag", DataType::Int64),
            FieldSchema::new("sp", DataType::SparseFloatVector),
        ],
        enable_dynamic_field: false,
        properties: vec![],
    };
    let root = tempfile::tempdir().unwrap();
    let dir = crate::DataDir::open(root.path()).unwrap();
    let db = crate::Db::new(dir, compute(2)).unwrap();
    db.create_collection("", "sp", schema).unwrap();
    // 写入并刷出两段已提交 segment，使 `segments` 跨多段且连续。
    for seg in 0..2_i64 {
        let n = 64_usize;
        let ids: Vec<i64> = (0..n as i64).map(|i| seg * 100 + i).collect();
        let tags: Vec<i64> = (0..n as i64).map(|i| i % 8).collect();
        let vecs: Vec<Vec<(u32, f32)>> = (0..n)
            .map(|i| vec![(1, 1.0 + i as f32 * 0.1), (2, 0.5)])
            .collect();
        db.insert(
            "",
            "sp",
            InsertBatch {
                num_rows: n,
                columns: vec![
                    ("id".into(), InputValues::Int(ids)),
                    ("tag".into(), InputValues::Int(tags)),
                    ("sp".into(), InputValues::SparseFloatVector(vecs)),
                ],
            },
        )
        .unwrap();
        db.flush_collection("", "sp").unwrap();
    }
    db.collection("", "sp").unwrap().write().load().unwrap();
    let snapshot = db.collection("", "sp").unwrap().read().read_snapshot();
    let pool = compute(2);
    let make_req = |negative_top_k: bool| SearchRequest {
        anns_field: Some("sp".into()),
        vectors: QueryVectors::Sparse(vec![vec![(1, 1.0), (2, 1.0)]]),
        metric_type: Some("IP".into()),
        limit: 5,
        offset: 0,
        output_fields: vec!["tag".into()],
        params: serde_json::Map::new(),
        negative_top_k,
    };
    let unpack = |mut tops: Vec<TopK>| -> Vec<(usize, usize, u32)> {
        tops.remove(0)
            .finish()
            .into_iter()
            .map(|(score, row)| (row.at.chunk, row.at.row, score.to_bits()))
            .collect()
    };
    for expr in ["tag < 3", "tag in [1, 3, 5]", "id in [1, 2, 101, 102]"] {
        let req = make_req(false);
        let tz = crate::timezone::TimezoneSource::none();
        let parallel_grain = FilterGrain {
            max_requests: 1,
            ..MIN
        };
        ADMISSION_HELD_AT_END.with(|held| held.set(false));
        let parallel = snapshot
            .rank_sparse_inner(&req, &pool, 2, expr, &tz, 5, parallel_grain, false, false)
            .unwrap();
        assert!(
            ADMISSION_HELD_AT_END.with(|held| held.get()),
            "{expr}: expected parallel committed-segment filter adoption"
        );
        let serial = snapshot
            .rank_sparse_inner(
                &req,
                &pool,
                2,
                expr,
                &tz,
                5,
                FilterGrain {
                    min_rows: usize::MAX,
                    ..MIN
                },
                false,
                false,
            )
            .unwrap();
        assert_eq!(unpack(parallel), unpack(serial), "{expr}");
        assert_eq!(pool.serial_filter_count(), 0);
    }
    // 过滤在多段中失败时触发 `Batch::Failed` 回退串行，并按段序报出第一段的越界错，且不泄漏 `serial_filter`。
    let bad_req = make_req(false);
    let tz = crate::timezone::TimezoneSource::none();
    let bad_parallel = snapshot.rank_sparse_inner(
        &bad_req,
        &pool,
        2,
        "id == 9223372036854775808",
        &tz,
        5,
        MIN,
        false,
        false,
    );
    let bad_serial = snapshot.rank_sparse_inner(
        &bad_req,
        &pool,
        2,
        "id == 9223372036854775808",
        &tz,
        5,
        FilterGrain {
            min_rows: usize::MAX,
            ..MIN
        },
        false,
        false,
    );
    assert_eq!(
        bad_parallel.err().map(|e| e.to_string()),
        bad_serial.err().map(|e| e.to_string())
    );
    assert_eq!(pool.serial_filter_count(), 0);
    // `negative_top_k` 走原逐段检查并在有存活行时报错，且结束后不泄漏 `serial_filter`。
    let neg_req = make_req(true);
    let tz = crate::timezone::TimezoneSource::none();
    assert!(
        snapshot
            .rank_sparse_inner(&neg_req, &pool, 2, "tag < 3", &tz, 5, MIN, false, false)
            .is_err()
    );
    assert_eq!(pool.serial_filter_count(), 0);
    db.close();
}

/// 0050 支柱 3：构建含标量、可空列、JSON、Geometry、Array、Sparse、全文与动态字段的集合测试 schema。
fn prescreen_schema() -> CollectionSchema {
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut v = FieldSchema::new("v", DataType::FloatVector);
    v.dim = Some(1);
    let mut ni = FieldSchema::new("ni", DataType::Int64);
    ni.nullable = true;
    let mut txt = FieldSchema::new("txt", DataType::VarChar);
    txt.max_length = Some(65535);
    txt.enable_analyzer = true;
    txt.enable_match = true;
    let mut s = FieldSchema::new("s", DataType::VarChar);
    s.max_length = Some(65535);
    let mut geo = FieldSchema::new("geo", DataType::Geometry);
    geo.max_length = Some(65535);
    let mut arr = FieldSchema::new("arr", DataType::Array);
    arr.element_type = Some(DataType::Int64);
    arr.max_capacity = Some(16);
    CollectionSchema {
        functions: Vec::new(),
        fields: vec![
            id,
            v,
            FieldSchema::new("tag", DataType::Int64),
            ni,
            FieldSchema::new("d", DataType::Double),
            FieldSchema::new("fl", DataType::Float),
            FieldSchema::new("b", DataType::Bool),
            s,
            txt,
            FieldSchema::new("j", DataType::Json),
            geo,
            arr,
            FieldSchema::new("sp", DataType::SparseFloatVector),
        ],
        enable_dynamic_field: true,
        properties: Vec::new(),
    }
}

/// 不经预筛的原始逐源真值（直接对每个源调用 `filter_whole_source`）。
fn raw_filter_chunks(snapshot: &[Chunk], predicate: &Predicate) -> Result<Vec<Chunk>> {
    let mut chunks = snapshot.to_vec();
    for range in source_ranges(&chunks) {
        if predicate.requires_source_rows() {
            filter_whole_source(&mut chunks[range], predicate)?;
        } else {
            for c in &mut chunks[range] {
                c.live = predicate.evaluate(&c.columns, &c.live)?;
            }
        }
    }
    Ok(chunks)
}

fn prescreen_chunk(
    source: u64,
    row_start: usize,
    n: usize,
    generation: u64,
    mut customize: impl FnMut(&mut Vec<ColumnData>, &mut Vec<Map<String, Value>>),
) -> Chunk {
    let mut cols = vec![
        ColumnData::Int64(
            (0..n)
                .map(|i| (source as i64) * 1000 + (row_start + i) as i64)
                .collect(),
        ),
        ColumnData::FloatVector {
            dim: 1,
            values: vec![1.0; n].into(),
        },
        ColumnData::Int64(
            (0..n)
                .map(|i| ((i + source as usize * 3) % 10) as i64)
                .collect(),
        ),
        ColumnData::Int64((0..n).map(|i| (i % 5) as i64).collect())
            .with_validity(&(0..n).map(|i| i % 3 != 0).collect::<Vec<_>>()),
        ColumnData::Double(
            (0..n)
                .map(|i| match i % 6 {
                    0 => -0.0,
                    1 => 0.0,
                    2 => f64::NAN,
                    _ => (i % 7) as f64 + 0.5,
                })
                .collect(),
        ),
        ColumnData::Float((0..n).map(|i| (i % 5) as f32 + 0.5).collect()),
        ColumnData::Bool((0..n).map(|i| i % 2 == 0).collect()),
        ColumnData::VarChar(
            (0..n)
                .map(|i| {
                    if i % 4 == 0 {
                        "ab\n".into()
                    } else {
                        format!("s{}", i % 4)
                    }
                })
                .collect(),
        ),
        ColumnData::VarChar((0..n).map(|i| format!("w{} alpha", i % 4)).collect()),
        ColumnData::Json(
            (0..n)
                .map(|i| format!(r#"{{"k":{},"l":[{},7]}}"#, (i % 10) * 100, i % 4).into_bytes())
                .collect(),
        ),
        ColumnData::VarChar(
            (0..n)
                .map(|i| format!("POINT ({} {})", i % 5, i % 3))
                .collect(),
        ),
        ColumnData::Array(crate::data::ArrayData {
            element_type: DataType::Int64,
            element_name: "int64".into(),
            offsets: (0..=n).map(|i| i * 2).collect(),
            values: Box::new(ColumnData::Int64(
                (0..n).flat_map(|i| [(i % 5) as i64, 7]).collect(),
            )),
        }),
        ColumnData::SparseFloatVector(crate::data::SparseData::empty_rows(n)),
    ];
    let mut meta: Vec<Map<String, Value>> = (0..n)
        .map(|i| {
            serde_json::json!({
                "o": {"b": (i % 10) * 10},
                "dyn": if i % 2 == 0 { serde_json::json!(i % 5) } else { serde_json::json!("x") },
            })
            .as_object()
            .unwrap()
            .clone()
        })
        .collect();
    customize(&mut cols, &mut meta);
    let ncols = cols.len();
    let orders: Vec<u64> = if generation == 0 {
        (row_start as u64..(row_start + n) as u64).collect()
    } else {
        (0..n as u64).rev().collect()
    };
    Chunk {
        data: Arc::new(ChunkData {
            columns: cols,
            meta: Some(meta),
            norms: vec![1.0; n].into(),
            seqs: vec![1; n],
            orders,
            sparse: SparseCache::default(),
            graphs: GraphCache::default(),
            json_safe: JsonSafeCache::new(ncols),
        }),
        live: SourceBits::from_live(&(0..n).map(|i| i % 11 != 0).collect::<Vec<_>>()),
        global_live: None,
        generation,
        source: SourceId(source),
        row_start,
        source_rank: source as usize,
    }
}

/// 0050 支柱 3：千轮随机组合条件对拍，断言预筛串行、预筛并行与未预筛原始 `evaluate_source_rows`
/// 在结果位图与报错文案上逐位完全相同，且在常规数据上确实命中预筛。
#[test]
fn prescreen_random_parity_matches_raw_evaluate_source_rows() {
    let schema = prescreen_schema();
    let pool = compute(3);
    let clean_chunks = vec![
        prescreen_chunk(0, 0, 17, 0, |_, _| {}),
        prescreen_chunk(0, 17, 15, 0, |_, _| {}),
        prescreen_chunk(1, 0, 19, 1, |_, _| {}),
    ];
    let scalar_terms = [
        "tag > 4",
        "tag == 3",
        "tag in [1, 3, 5, 7]",
        "tag not in [0, 2]",
        "ni > 1",
        "ni is null",
        "ni is not null",
        "ni in [1, 2]",
        "ni not in [1]",
        "ni not in []",
        "not (ni in [1])",
        "d > 1.0",
        "d in [0.0]",
        "d not in [0.0]",
        "fl >= 1.5",
        "b == true",
        "b in [true]",
        r#"s == "s1""#,
        r#"s like "ab""#,
        "(tag > 2 or b == false)",
        "not (tag == 0)",
    ];
    let py_terms = [
        r#"j["k"] > 300"#,
        r#"j["k"] == 500"#,
        r#"json_contains(j["l"], 2)"#,
        r#"json_contains_any(j["l"], [1, 7])"#,
        r#"json_contains_all(j["l"], [7])"#,
        "array_contains(arr, 3)",
        "array_contains_any(arr, [1, 3])",
        "array_length(arr) == 2",
        r#"$meta["o"]["b"] > 30"#,
        r#"text_match(txt, "w1")"#,
        r#"ST_INTERSECTS(geo, "POINT (1 1)")"#,
        "ST_ISVALID(geo)",
        "tag + 1 > 5",
        r#"j["k"] + 1 > 300"#,
    ];
    let mut rng = Rng(0x0050_0003);
    PRE_SCREEN_HITS.with(|n| n.set(0));
    for round in 0..1000 {
        let k_terms = 2 + (rng.below(3) as usize);
        let mut parts = Vec::with_capacity(k_terms);
        for _ in 0..k_terms {
            if rng.below(2) == 0 {
                parts.push(scalar_terms[rng.below(scalar_terms.len() as u64) as usize]);
            } else {
                parts.push(py_terms[rng.below(py_terms.len() as u64) as usize]);
            }
        }
        let expr = parts.join(" and ");
        let parsed = ParsedFilter::parse(&expr).unwrap();
        let pred = Predicate::from_parsed(&parsed, &schema).unwrap();
        let raw = outcome(&raw_filter_chunks(&clean_chunks, &pred));
        let serial = outcome(&filter_chunks(&clean_chunks, &pred, Filtering::Serial));
        assert_eq!(serial, raw, "serial mismatch round {round}: {expr}");
        for grain in [MIN, one_leaf()] {
            let par = outcome(&filter_chunks(
                &clean_chunks,
                &pred,
                Filtering::Parallel(&pool, grain),
            ));
            assert_eq!(par, raw, "parallel mismatch round {round}: {expr}");
        }
    }
    let hits = PRE_SCREEN_HITS.with(|n| n.get());
    assert!(hits > 100, "expected frequent pre-screen hits, got {hits}");
}

/// 0050 支柱 3：全部安全边界（深度 9998 JSON、非法 UTF-8、`None and <error>`、`merge_tail` 缓存失效、
/// `Contains.targets` / `TextMatch.field` / `Geometry` / `In` 列表、`Hybrid` 动态键与越界字面量、
/// 多源异构与 0046 `Batch::Adopted` 不变量）。
#[test]
fn prescreen_security_boundaries_and_heterogeneous_sources() {
    let schema = prescreen_schema();
    let pool = compute(2);
    let deep = format!("{}{}", "[".repeat(9998), "]".repeat(9998));

    let assert_all_match_raw = |chunks: &[Chunk], expr: &str, expect_err: Option<&str>| {
        let parsed = ParsedFilter::parse(expr).unwrap();
        let pred = Predicate::from_parsed(&parsed, &schema).unwrap();
        let raw = outcome(&raw_filter_chunks(chunks, &pred));
        if let Some(substr) = expect_err {
            let err = raw
                .as_ref()
                .expect_err(&format!("expected error containing {substr:?} for {expr}"));
            assert!(err.contains(substr), "{expr}: {err}");
        } else {
            assert!(raw.is_ok(), "{expr}: unexpected err {raw:?}");
        }
        let serial = outcome(&filter_chunks(chunks, &pred, Filtering::Serial));
        assert_eq!(serial, raw, "serial mismatch: {expr}");
        for grain in [MIN, one_leaf()] {
            let par = outcome(&filter_chunks(
                chunks,
                &pred,
                Filtering::Parallel(&pool, grain),
            ));
            assert_eq!(par, raw, "parallel mismatch: {expr}");
        }
    };

    // 1) 深度 9998 JSON 位于被 `tag == 3` 滤掉的行（行 1 的 tag = 1 != 3，且 ni = 1；行 3 的 ni = NULL，tag = 3）
    let deep_chunks = vec![prescreen_chunk(0, 0, 8, 0, |cols, _| {
        if let ColumnData::Json(v) = cols[9].values_mut() {
            v[1] = deep.as_bytes().to_vec(); // tag == 1 (被 tag == 3 滤掉)
            v[3] = deep.as_bytes().to_vec(); // ni == NULL (第 3 行 3 % 3 == 0)
        }
    })];
    // 后缀预筛必须因 `json_decode_safe == false` 禁用，仍报深度错误。
    assert_all_match_raw(
        &deep_chunks,
        r#"j["k"] > 500 and tag == 9"#,
        Some("maximum recursion depth exceeded"),
    );
    // 非空前缀 `tag == 9` 恒为 False 短路全部行（不报错），且必须命中 ModeB 预筛。
    let hits_before = PRE_SCREEN_HITS.with(|n| n.get());
    assert_all_match_raw(&deep_chunks, r#"tag == 9 and j["k"] > 500"#, None);
    assert!(
        PRE_SCREEN_HITS.with(|n| n.get()) > hits_before,
        "ModeB non-nullable prefix must fire pre-screen"
    );
    // 可空前缀 `ni == 9` 在第 3 行产出 `None`，`None and <error>` 不短路，必须报错！
    assert_all_match_raw(
        &deep_chunks,
        r#"ni == 9 and j["k"] > 500"#,
        Some("maximum recursion depth exceeded"),
    );

    // 1b) 精确长度边界（9998 字节未闭合 `[` 串 == MAX_DEPTH + 1，同样触发深度错）：
    // 若阈值被放宽到 `MAX_DEPTH + 2` 会被此用例立刻捕获。
    let open_9998 = "[".repeat(9998);
    let edge_len_chunks = vec![prescreen_chunk(0, 0, 8, 0, |cols, _| {
        if let ColumnData::Json(v) = cols[9].values_mut() {
            v[1] = open_9998.as_bytes().to_vec();
        }
    })];
    assert_all_match_raw(
        &edge_len_chunks,
        r#"j["k"] > 500 and tag == 9"#,
        Some("maximum recursion depth exceeded"),
    );

    // 2) 非法 UTF-8 位于被后缀滤掉的行上：`j["k"]` 与 `text_match(j, ...)` 都必须报错。
    let bad_utf8_chunks = vec![prescreen_chunk(0, 0, 8, 0, |cols, _| {
        if let ColumnData::Json(v) = cols[9].values_mut() {
            v[1] = vec![0xff, 0xfe]; // tag == 1 != 9
        }
    })];
    assert_all_match_raw(
        &bad_utf8_chunks,
        r#"j["k"] > 500 and tag == 9"#,
        Some("utf-8"),
    );
    assert_all_match_raw(
        &bad_utf8_chunks,
        r#"text_match(j, "w1") and tag == 9"#,
        Some("utf-8"),
    );
    // 非空前缀 `tag == 9` 短路 `text_match(j, ...)`（`j` 不在 `columns::referenced_columns` 中）。
    assert_all_match_raw(
        &bad_utf8_chunks,
        r#"tag == 9 and text_match(j, "w1")"#,
        None,
    );
    // 无动态键 Hybrid 中 `j` 被 `like` 引用（属于 `columns::referenced_columns`）：即使前面有非空前缀 `tag == 9`，
    // `hybrid_skip_json_cols` 必须先于 ModeB 拒绝跳相，使 `source_columns` 先行的 UTF-8 报错不被吞掉。
    assert_all_match_raw(
        &bad_utf8_chunks,
        r#"tag == 9 and j like "%a%" and text_match(txt, "w1")"#,
        Some("utf-8"),
    );

    // 3) `geo["k"]` 深度 9998（`DataType::Geometry` 内部存为 `ColumnData::VarChar`）位于被后缀滤掉的行。
    let deep_geo_chunks = vec![prescreen_chunk(0, 0, 8, 0, |cols, _| {
        if let ColumnData::VarChar(v) = cols[10].values_mut() {
            v[1] = deep.clone();
        }
    })];
    assert_all_match_raw(
        &deep_geo_chunks,
        r#"geo["k"] == 1 and tag == 9"#,
        Some("maximum recursion depth exceeded"),
    );

    // 4) `Contains.targets` 中含稀疏向量、非布尔嵌套、嵌套列表，`json_contains` 传 `[1]`，
    // 裸动态非布尔、`j["k"] in [1, 2]`（值为列表）、`Hybrid` 超 i64 字面量，全部不得因后缀预筛吞错。
    let err_chunks = vec![prescreen_chunk(0, 0, 8, 0, |cols, meta| {
        if let ColumnData::Json(v) = cols[9].values_mut() {
            v[1] = br#"{"k":[1],"l":[1,2]}"#.to_vec();
        }
        meta[1].insert("bad_bool".into(), serde_json::json!(42));
    })];
    assert_all_match_raw(
        &err_chunks,
        r#"json_contains(j["l"], [1]) and tag == 9"#,
        Some("ListLit"),
    );
    assert_all_match_raw(
        &err_chunks,
        r#"array_contains(arr, (bad_bool and true)) and tag == 9"#,
        Some("non-boolean"),
    );
    assert_all_match_raw(
        &err_chunks,
        "array_contains(arr, sp) and tag == 9",
        Some("sparse vector"),
    );
    assert_all_match_raw(
        &err_chunks,
        "array_contains(arr, (not arr)) and tag == 9",
        Some("non-boolean"),
    );
    assert_all_match_raw(
        &err_chunks,
        "array_contains(arr, (arr in [1])) and tag == 9",
        Some("unhashable type"),
    );
    assert_all_match_raw(
        &bad_utf8_chunks,
        "array_contains(arr, j) and tag == 9",
        Some("utf-8"),
    );
    let deep_s_chunks = vec![prescreen_chunk(0, 0, 8, 0, |cols, _| {
        if let ColumnData::VarChar(v) = cols[7].values_mut() {
            v[1] = deep.clone();
        }
    })];
    assert_all_match_raw(
        &deep_s_chunks,
        r#"array_contains(arr, s["k"]) and tag == 9"#,
        Some("maximum recursion depth exceeded"),
    );
    assert_all_match_raw(
        &deep_s_chunks,
        "array_contains(arr, array_length(s)) and tag == 9",
        Some("maximum recursion depth exceeded"),
    );
    assert_all_match_raw(
        &deep_s_chunks,
        "array_contains(arr, array_contains(s, 1)) and tag == 9",
        Some("maximum recursion depth exceeded"),
    );
    assert_all_match_raw(
        &err_chunks,
        r#"arr in [1, 2] and j["k"] >= 0 and tag == 9"#,
        Some("unhashable type"),
    );
    assert_all_match_raw(
        &err_chunks,
        r#"tag == 9223372036854775808 and text_match(txt, "w1")"#,
        Some("too large"),
    );
    assert_all_match_raw(
        &err_chunks,
        r#"text_match(txt, "w1") and tag == 9223372036854775808"#,
        None,
    );

    // 5) 含动态键的 `Hybrid` 严禁预筛（否则丢行会改变整源动态类型推断）。
    let dyn_hybrid = Predicate::from_parsed(
        &ParsedFilter::parse(r#"text_match(txt, "w1") and dyn == 2 and tag == 1"#).unwrap(),
        &schema,
    )
    .unwrap();
    assert!(!dyn_hybrid.has_pre_screen());
    assert_all_match_raw(
        &err_chunks,
        r#"text_match(txt, "w1") and dyn == 2 and tag == 1"#,
        None,
    );

    // 6) 可空 `not in`、`Like` 结尾 `\n`、浮点 `-0.0 in [0.0]` 与未预筛逐位一致。
    for expr in [
        r#"ni not in [1] and j["k"] > 300"#,
        r#"ni not in [] and j["k"] > 300"#,
        r#"not (ni in [1]) and j["k"] > 300"#,
        r#"s like "ab" and j["k"] >= 0"#,
        r#"d in [0.0] and j["k"] >= 0"#,
        r#"d not in [0.0] and j["k"] >= 0"#,
    ] {
        assert_all_match_raw(&err_chunks, expr, None);
    }

    // 7) 多源异构：
    // 7a) 源 0 短 JSON + 源 1 深度 9998（在 tag == 1 != 9 行上）：
    let hetero_deep = vec![
        prescreen_chunk(0, 0, 8, 0, |_, _| {}),
        prescreen_chunk(1, 0, 8, 0, |cols, _| {
            if let ColumnData::Json(v) = cols[9].values_mut() {
                v[1] = deep.as_bytes().to_vec();
            }
        }),
    ];
    assert_all_match_raw(
        &hetero_deep,
        r#"j["k"] > 500 and tag == 9"#,
        Some("maximum recursion depth exceeded"),
    );
    assert_all_match_raw(&hetero_deep, r#"tag == 9 and j["k"] > 500"#, None);

    // 7b) 源 0 正常 + 源 1 含 `tag == 2^54` 与浮点 `1.0` 比较（预筛在源 1 返回 None）：
    // 必须不改动源 1 并回落完整 Python，且并行入口仍返回 `Batch::Adopted`（0046 既有不变量）！
    let hetero_big = vec![
        prescreen_chunk(0, 0, 8, 0, |_, _| {}),
        prescreen_chunk(1, 0, 8, 0, |cols, _| {
            if let ColumnData::Int64(v) = cols[2].values_mut() {
                v[2] = 1_i64 << 54;
            }
        }),
    ];
    let expr_big = r#"j["k"] > 300 and tag > 1.0"#;
    assert_all_match_raw(&hetero_big, expr_big, None);
    let pred_big =
        Predicate::from_parsed(&ParsedFilter::parse(expr_big).unwrap(), &schema).unwrap();
    let mut par_copy = hetero_big.clone();
    assert!(matches!(
        filter_parallel(&mut par_copy, &pred_big, &pool, MIN),
        Batch::Adopted
    ));

    // 8) `merge_tail` 缓存失效：先写入短字符串触发 `JsonSafeCache` = Safe(1)，再追加深度 9998 行触发尾合并，
    // 必须重新扫描并返回 Unsafe(2) 从而报出深度错误。
    let mut col = Collection::new("mt", schema.clone()).unwrap();
    let make_row = |id_val: i64, tag_val: i64, s_val: String| InsertBatch {
        num_rows: 1,
        columns: vec![
            ("id".into(), InputValues::Int(vec![id_val])),
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 1,
                    values: vec![1.0],
                },
            ),
            ("tag".into(), InputValues::Int(vec![tag_val])),
            ("ni".into(), InputValues::Int(vec![1])),
            ("d".into(), InputValues::Float(vec![1.0])),
            ("fl".into(), InputValues::Float(vec![1.0])),
            ("b".into(), InputValues::Bool(vec![true])),
            ("s".into(), InputValues::Str(vec![s_val])),
            ("txt".into(), InputValues::Str(vec!["w1".into()])),
            (
                "j".into(),
                InputValues::Json(vec![br#"{"k":600}"#.to_vec()]),
            ),
            ("geo".into(), InputValues::Str(vec!["POINT (0 0)".into()])),
            (
                "arr".into(),
                InputValues::Array(vec![Some(InputValues::Int(vec![1]))]),
            ),
            (
                "sp".into(),
                InputValues::SparseFloatVector(vec![vec![(1, 1.0)]]),
            ),
        ],
    };
    col.insert(make_row(1, 5, r#"{"k":600}"#.into())).unwrap();
    col.load().unwrap();
    let snap1 = col.read_snapshot();
    assert!(snap1.chunks[0].json_decode_safe(7));
    assert_eq!(
        snap1
            .count_filtered(r#"s["k"] > 500 and tag == 5"#)
            .unwrap(),
        1
    );
    // 追加深度 9998 行（tag == 1 != 5）合并进同一尾块。
    col.insert(make_row(2, 1, deep.clone())).unwrap();
    let snap2 = col.read_snapshot();
    assert_eq!(snap2.chunks.len(), 1, "expected merge_tail into 1 chunk");
    assert!(
        !snap2.chunks[0].json_decode_safe(7),
        "merged chunk must invalidate JsonSafeCache"
    );
    let err = snap2
        .count_filtered(r#"s["k"] > 500 and tag == 5"#)
        .unwrap_err()
        .to_string();
    assert!(err.contains("maximum recursion depth exceeded"), "{err}");

    // 9) `JsonSafeCache` 槽位越界防御（模拟测试在构造 ChunkData 后追加列）：不得 panic。
    let mut extra = prescreen_chunk(0, 0, 4, 0, |_, _| {});
    let extra_idx = extra.columns.len();
    Arc::make_mut(&mut extra.data)
        .columns
        .push(ColumnData::Json(vec![deep.as_bytes().to_vec(); 4]));
    assert!(!extra.json_decode_safe(extra_idx));
    let safe_idx = extra.columns.len();
    Arc::make_mut(&mut extra.data)
        .columns
        .push(ColumnData::Json(vec![br#"{"a":1}"#.to_vec(); 4]));
    assert!(extra.json_decode_safe(safe_idx));
}

/// 0050 支柱 3：预设序无错 `Query` 限流早停与全量 `query` 对拍，覆盖 `limit`/`offset` 边界、
/// 试探未凑够转入 `chunks[next..]` 续收的 `RowRef.chunk` 偏移、以及第 3 块之后出错与越界整转浮不得早停。
#[test]
fn presorted_query_early_stop_matches_full_query_and_preserves_errors() {
    let root = tempfile::tempdir().unwrap();
    let dir = crate::DataDir::open(root.path()).unwrap();
    let db = crate::Db::new(dir, compute(2)).unwrap();
    let schema = prescreen_schema();
    db.create_collection("", "q", schema.clone()).unwrap();
    // 写入 5 个独立已提交段（每段 8 行，共 40 行），构成 `presorted == true` 的 5 块快照。
    for seg in 0..5_i64 {
        let n = 8_usize;
        let ids: Vec<i64> = (0..n as i64).map(|i| seg * 10 + i).collect();
        let tags: Vec<i64> = (0..n as i64)
            .map(|i| {
                if seg == 4 && i >= 5 {
                    999
                } else {
                    seg * 10 + i
                }
            })
            .collect();
        db.insert(
            "",
            "q",
            InsertBatch {
                num_rows: n,
                columns: vec![
                    ("id".into(), InputValues::Int(ids)),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 1,
                            values: vec![1.0; n],
                        },
                    ),
                    ("tag".into(), InputValues::Int(tags)),
                    ("ni".into(), InputValues::Int((0..n as i64).collect())),
                    ("d".into(), InputValues::Float(vec![1.5; n])),
                    ("fl".into(), InputValues::Float(vec![2.5; n])),
                    ("b".into(), InputValues::Bool(vec![true; n])),
                    (
                        "s".into(),
                        InputValues::Str((0..n).map(|i| format!("seg{seg}_r{i}")).collect()),
                    ),
                    (
                        "txt".into(),
                        InputValues::Str((0..n).map(|i| format!("w{} item", i % 3)).collect()),
                    ),
                    (
                        "j".into(),
                        InputValues::Json(
                            (0..n)
                                .map(|i| {
                                    format!(r#"{{"k":{}}}"#, seg * 100 + i as i64 * 10).into_bytes()
                                })
                                .collect(),
                        ),
                    ),
                    (
                        "geo".into(),
                        InputValues::Str(vec!["POINT (0 0)".into(); n]),
                    ),
                    (
                        "arr".into(),
                        InputValues::Array(vec![Some(InputValues::Int(vec![1, 2])); n]),
                    ),
                    (
                        "sp".into(),
                        InputValues::SparseFloatVector(vec![vec![(1, 1.0)]; n]),
                    ),
                ],
            },
        )
        .unwrap();
        db.flush_collection("", "q").unwrap();
    }
    db.collection("", "q").unwrap().write().load().unwrap();
    let snap = db.collection("", "q").unwrap().read().read_snapshot();
    assert_eq!(snap.chunks.len(), 5);
    let pool = compute(2);
    let out_fields = vec!["id".into(), "tag".into(), "s".into()];

    // 1) S1 / Arrow / Python / 无动态键 Hybrid 在各类 limit/offset 下均与不限流再切片完全一致；
    // 特别覆盖 `tag == 999`（仅第 5 块命中，试探前 2 块为空后转入 `&chunks[2..]` 续收，校验 `RowRef.chunk = next + index`）。
    for expr in [
        "tag < 30",
        "tag == 999",
        "id in [2, 3, 45, 46, 47]",
        "(tag >= 5 and tag < 25) or tag == 999",
        r#"j["k"] >= 100 and tag >= 10"#,
        r#"j["k"] >= 400 and tag == 999"#,
        r#"text_match(txt, "w1") and tag >= 0"#,
    ] {
        let parsed = ParsedFilter::parse(expr).unwrap();
        let pred = Predicate::from_parsed(&parsed, &schema).unwrap();
        assert!(
            pred.is_chunk_error_free_on(|c| source_json_safe(&snap.chunks, c)),
            "expected error-free early stop: {expr}"
        );
        let full = snap.query_parsed(&parsed, &out_fields, None, 0).unwrap();
        for (limit, offset) in [
            (Some(0), 0),
            (Some(-1), 0),
            (Some(1), 0),
            (Some(3), 0),
            (Some(5), 2),
            (Some(10), 0),
            (Some(3), -2),
            (Some(10), -2),
            (Some(50), 0),
        ] {
            let par = snap
                .query_parallel(&parsed, &out_fields, limit, offset, &pool)
                .unwrap();
            let ser = snap
                .query_parsed(&parsed, &out_fields, limit, offset)
                .unwrap();
            assert_eq!(par.rows, ser.rows, "{expr} limit={limit:?} offset={offset}");
            assert_eq!(pool.serial_filter_count(), 0);
            // 对照 `query_page` 的截断规则：与 `order_by_pk = false` 全量扫描截取一致（含负 offset）。
            let end = limit.map(|l| {
                usize::try_from((i128::from(offset) + i128::from(l)).max(1)).unwrap_or(usize::MAX)
            });
            let taken = end.map_or(full.rows.pks.len(), |e| full.rows.pks.len().min(e));
            let start = if offset < 0 {
                usize::try_from((taken as i128 + i128::from(offset)).max(0)).unwrap_or(0)
            } else {
                usize::try_from(offset).unwrap_or(usize::MAX).min(taken)
            };
            let want_len = taken.saturating_sub(start);
            assert_eq!(
                par.rows.pks.len(),
                want_len,
                "{expr} limit={limit:?} offset={offset}"
            );
            assert_eq!(
                par.rows.pks,
                full.rows.pks[start..taken],
                "{expr} pks mismatch"
            );
            if expr == "tag == 999" && limit == Some(3) && offset == 0 {
                // 确认从第 5 块读出的字符串字段值精确无误（而非误索引到 chunk 2）。
                let (_, s_col) = par
                    .rows
                    .fields
                    .iter()
                    .find(|(name, _)| name == "s")
                    .unwrap();
                let ColumnData::VarChar(vals) = s_col.values() else {
                    panic!("expected VarChar");
                };
                assert_eq!(vals, &["seg4_r5", "seg4_r6", "seg4_r7"]);
            }
        }
    }

    // 2) `fl > 16777217` 与 `d > 9007199254740993` 必须返回 `is_chunk_error_free_on == false` 且报错。
    for bad_s1 in ["fl > 16777217", "d > 9007199254740993"] {
        let parsed = ParsedFilter::parse(bad_s1).unwrap();
        let pred = Predicate::from_parsed(&parsed, &schema).unwrap();
        assert!(!pred.is_chunk_error_free_on(|c| source_json_safe(&snap.chunks, c)));
        assert!(
            snap.query_parallel(&parsed, &out_fields, Some(1), 0, &pool)
                .is_err()
        );
    }

    // 3) 错误块在第 5 块（索引 4 > PROBE_CHUNKS）时，即使第 0 块已凑够 `limit = 1` 也绝不能早停漏报！
    let deep = format!("{}{}", "[".repeat(9998), "]".repeat(9998));
    let mut err_snap = db.collection("", "q").unwrap().read().read_snapshot();
    {
        let data = Arc::make_mut(&mut err_snap.chunks[4].data);
        if let ColumnData::Json(v) = data.columns[9].values_mut() {
            v[0] = deep.into_bytes();
        }
        if let ColumnData::Int64(v) = data.columns[2].values_mut() {
            v[0] = 1_i64 << 54;
        }
    }
    for (expr, want_err) in [
        (
            r#"j["k"] >= 0 and tag >= 0"#,
            "maximum recursion depth exceeded",
        ),
        ("tag > 1.0", "not in range"),
        ("tag > 1.0 or tag == 0", "not in range"),
    ] {
        let parsed = ParsedFilter::parse(expr).unwrap();
        let pred = Predicate::from_parsed(&parsed, &schema).unwrap();
        assert!(
            !pred.is_chunk_error_free_on(|c| source_json_safe(&err_snap.chunks, c)),
            "must disable early stop: {expr}"
        );
        let err = err_snap
            .query_parallel(&parsed, &out_fields, Some(1), 0, &pool)
            .unwrap_err()
            .to_string();
        assert!(err.contains(want_err), "{expr}: {err}");
        assert_eq!(pool.serial_filter_count(), 0);
    }
    db.close();
}
