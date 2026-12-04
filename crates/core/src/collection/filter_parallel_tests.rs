//! 过滤的块级并行（0045 第 1 步）与串行路径（逐源 `filter_source`）的集合层对拍：随机块布局、随机布尔树，
//! 位图与报错都须完全相同。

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
        // 不能逐块求值的谓词不进叶子：进了必然失败，白算一遍再串行重跑。
        if !(predicate.requires_source_rows() && predicate.chunk_local()) {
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

/// 引用 JSON 列的树需要整源推断，不能逐块求值：不进叶子，直接由串行路径求值。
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
    };
    assert_eq!(grain.leaf_rows(1_000_000, 16), 31_250);
    assert_eq!(grain.leaf_rows(10_000_000, 16), 312_500);
    assert_eq!(grain.leaf_rows(10_000, 16), 2048);
    assert_eq!(grain.leaf_rows(0, 16), 2048);
    let min = FilterGrain {
        leaves_per_thread: usize::MAX,
        min_leaf_rows: 1,
        min_rows: 0,
        min_leaves: 1,
    };
    assert_eq!(min.leaf_rows(1_000_000, 16), 1);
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
            g.min_leaves
        ),
        (2, 2048, 16384, 2)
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
