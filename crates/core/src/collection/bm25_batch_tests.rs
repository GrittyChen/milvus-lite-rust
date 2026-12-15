//! BM25 批量与单条检索精确上界剪枝与自适应调度（0049）的组件测试：
//! 逐位对照原 TAAT 路线、已提交段全死块 df 补查、单线程/大 `take`/空查询调度边界、
//! 普通稀疏 IP 全存活快路径，以及多线程 `shared_thresholds` 混入坏块并发对拍。

use std::num::NonZeroUsize;
use std::sync::Arc;

use serde_json::{Map, Value};

use super::*;
use crate::data::sparse;
use crate::data::{InputValues, InsertBatch};
use crate::db::Db;
use crate::index::IndexRequest;
use crate::schema::{FUNCTION_BM25, Function};
use crate::{Compute, DataDir};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next() as usize) % upper
    }
}

fn compute(threads: usize) -> Compute {
    Compute::new(NonZeroUsize::new(threads).unwrap()).unwrap()
}

fn open_db(path: &std::path::Path, threads: usize) -> Arc<Db> {
    Db::new(DataDir::open(path).unwrap(), compute(threads)).unwrap()
}

fn pack(pairs: &[(u32, f32)]) -> Vec<u8> {
    pairs
        .iter()
        .flat_map(|(d, w)| d.to_le_bytes().into_iter().chain(w.to_le_bytes()))
        .collect()
}

fn bm25_schema() -> CollectionSchema {
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let tag = FieldSchema::new("tag", DataType::Int64);
    let mut txt = FieldSchema::new("txt", DataType::VarChar);
    txt.max_length = Some(1024);
    txt.enable_analyzer = true;
    let mut sp = FieldSchema::new("sp", DataType::SparseFloatVector);
    sp.is_function_output = true;
    CollectionSchema {
        fields: vec![id, tag, txt, sp],
        enable_dynamic_field: false,
        properties: Vec::new(),
        functions: vec![Function {
            name: "bm".into(),
            function_type: FUNCTION_BM25,
            input_field_names: vec!["txt".into()],
            output_field_names: vec!["sp".into()],
            params: Map::new(),
        }],
    }
}

fn sparse_ip_schema() -> CollectionSchema {
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let tag = FieldSchema::new("tag", DataType::Int64);
    let sp = FieldSchema::new("sp", DataType::SparseFloatVector);
    CollectionSchema {
        fields: vec![id, tag, sp],
        enable_dynamic_field: false,
        properties: Vec::new(),
        functions: Vec::new(),
    }
}

fn bm25_index_req(k1: f64, b: f64) -> IndexRequest {
    let mut params = Map::new();
    params.insert("bm25_k1".into(), Value::from(k1));
    params.insert("bm25_b".into(), Value::from(b));
    IndexRequest {
        index_type: "SPARSE_INVERTED_INDEX".into(),
        metric_type: Some("BM25".into()),
        params,
        search_params: Map::new(),
    }
}

fn bm25_batch(ids: Vec<i64>, tags: Vec<i64>, texts: Vec<String>) -> InsertBatch {
    let num_rows = ids.len();
    InsertBatch {
        columns: vec![
            ("id".into(), InputValues::Int(ids)),
            ("tag".into(), InputValues::Int(tags)),
            ("txt".into(), InputValues::Str(texts)),
        ],
        num_rows,
    }
}

fn bm25_req(queries: Vec<String>, limit: usize) -> SearchRequest {
    SearchRequest {
        anns_field: Some("sp".into()),
        vectors: QueryVectors::Text(queries),
        metric_type: Some("BM25".into()),
        limit,
        offset: 0,
        output_fields: vec!["id".into()],
        params: Map::new(),
        negative_top_k: false,
    }
}

fn sparse_req(queries: Vec<Vec<(u32, f32)>>, limit: usize) -> SearchRequest {
    SearchRequest {
        anns_field: Some("sp".into()),
        vectors: QueryVectors::Sparse(queries),
        metric_type: Some("IP".into()),
        limit,
        offset: 0,
        output_fields: vec!["id".into()],
        params: Map::new(),
        negative_top_k: false,
    }
}

/// 生成幂律分布英文文本：头词 `w0`–`w2` 覆盖率极高，尾词 `w3`–`w39` 稀疏，触发 MaxScore 与块剪枝。
fn gen_doc(rng: &mut Rng) -> String {
    if rng.range(16) == 0 {
        return String::new();
    }
    let mut words = Vec::new();
    if rng.range(100) < 92 {
        words.push("w0");
    }
    if rng.range(100) < 78 {
        words.push("w1");
    }
    if rng.range(100) < 60 {
        words.push("w2");
    }
    let count = 1 + rng.range(6);
    let mut out = words.join(" ");
    for _ in 0..count {
        let w = 3 + rng.range(37);
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&format!("w{w}"));
    }
    out
}

fn gen_query(rng: &mut Rng) -> String {
    match rng.range(10) {
        0 => String::new(),
        1 => "oov_term_xyz".into(),
        2 => format!("w{} w{}", rng.range(3), rng.range(3)), // 全高频稠密查询
        _ => {
            let n = 1 + rng.range(5);
            let mut parts = Vec::with_capacity(n);
            for _ in 0..n {
                let id = if rng.range(3) == 0 {
                    rng.range(3)
                } else {
                    3 + rng.range(37)
                };
                parts.push(format!("w{id}"));
            }
            parts.join(" ")
        }
    }
}

/// 逐位比较 0049 路线与原 TAAT 基准路线的结果（含 NaN 位模式宽容但次序与行号逐位一致）。
#[allow(clippy::too_many_arguments)]
fn assert_matches_taat(
    snap: &ReadSnapshot,
    req: &SearchRequest,
    fast_compute: &Compute,
    ref_compute: &Compute,
    field_pos: usize,
    expr: &str,
    take: usize,
    force_memtable_fallback: bool,
) {
    let tz = crate::timezone::TimezoneSource::none();
    let fast = snap
        .rank_sparse_impl(
            req,
            fast_compute,
            field_pos,
            expr,
            &tz,
            take,
            FilterGrain::SERVICE,
            force_memtable_fallback,
        )
        .unwrap();
    let expected = snap
        .rank_sparse_taat_reference(
            req,
            ref_compute,
            field_pos,
            expr,
            &tz,
            take,
            FilterGrain::SERVICE,
            force_memtable_fallback,
        )
        .unwrap();
    assert_eq!(fast.len(), expected.len(), "query count mismatch");
    for (q, (tf, te)) in fast.into_iter().zip(expected).enumerate() {
        let vf = tf.finish();
        let ve = te.finish();
        assert_eq!(
            vf.len(),
            ve.len(),
            "query {q} hit len mismatch for expr={expr:?}, take={take}"
        );
        for (rank, ((df, rf), (de, re))) in vf.iter().zip(&ve).enumerate() {
            if de.is_nan() {
                assert!(df.is_nan(), "query {q} rank {rank}: expected NaN, got {df}");
                assert_eq!(rf.source_rank, re.source_rank);
                assert_eq!(rf.first_hit, re.first_hit);
                assert_eq!(rf.at, re.at);
            } else {
                assert_eq!(
                    df.to_bits(),
                    de.to_bits(),
                    "query {q} rank {rank} distance bits mismatch: {df} vs {de} (expr={expr:?}, take={take})"
                );
                assert_eq!(
                    rf, re,
                    "query {q} rank {rank} RankedRow mismatch (expr={expr:?}, take={take})"
                );
            }
        }
    }
}

fn patch_chunk_sparse_row(
    snap: &mut ReadSnapshot,
    chunk_idx: usize,
    field_pos: usize,
    target_row: usize,
    replacement: Vec<u8>,
) {
    let data = Arc::make_mut(&mut snap.chunks[chunk_idx].data);
    // 重置缓存，确保本次测试从篡改后的字节重建倒排。
    data.sparse = SparseCache::default();
    let col = &mut Arc::make_mut(&mut data.decoded).columns[field_pos];
    let ColumnData::SparseFloatVector(existing) = col.values() else {
        panic!("expected sparse vector column");
    };
    let mut rows: Vec<Vec<u8>> = existing.rows().map(|r| r.to_vec()).collect();
    rows[target_row] = replacement;
    let new_sparse = ColumnData::SparseFloatVector(sparse::SparseData::from_rows(rows));
    *col = match col {
        ColumnData::Nullable { validity, .. } => ColumnData::Nullable {
            values: Box::new(new_sparse),
            validity: validity.clone(),
        },
        _ => new_sparse,
    };
}

/// 1. 多段、活跃/冻结 MemTable、删除覆盖、多分区、过滤与多组 k1/b/take/nq 的随机逐位对拍。
#[test]
fn random_bm25_match_taat_reference_across_segments_memtable_deletes_partitions_and_filters() {
    let comp_fast = compute(4);
    let comp_ref = compute(2);
    let mut rng = Rng(0x0049_b250_2026_1214);

    for (k1, b) in [(1.5, 0.75), (1.2, 0.0), (2.0, 1.0)] {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(dir.path(), 4);
        db.create_collection("", "c", bm25_schema()).unwrap();
        db.create_index("", "c", "sp", bm25_index_req(k1, b))
            .unwrap();
        db.create_partition("", "c", "p1").unwrap();
        let handle = db.collection("", "c").unwrap();
        db.load_collection(&handle).unwrap();

        let mut next_id = 1_i64;
        // 段 1（_default）
        let mut ids = Vec::new();
        let mut tags = Vec::new();
        let mut texts = Vec::new();
        for i in 0..160 {
            ids.push(next_id);
            next_id += 1;
            tags.push((i % 5) as i64);
            texts.push(gen_doc(&mut rng));
        }
        db.insert_partition_with_pk_type("", "c", bm25_batch(ids, tags, texts), "_default")
            .unwrap();
        db.flush_collection("", "c").unwrap();

        // 段 2（p1）
        let mut ids = Vec::new();
        let mut tags = Vec::new();
        let mut texts = Vec::new();
        for i in 0..140 {
            ids.push(next_id);
            next_id += 1;
            tags.push((i % 5) as i64);
            texts.push(gen_doc(&mut rng));
        }
        db.insert_partition_with_pk_type("", "c", bm25_batch(ids, tags, texts), "p1")
            .unwrap();
        db.flush_collection("", "c").unwrap();

        // 段 3（_default，含跨段覆盖）
        let mut ids = Vec::new();
        let mut tags = Vec::new();
        let mut texts = Vec::new();
        for i in 0..120 {
            let id = if i < 20 { 1 + i as i64 } else { next_id };
            if i >= 20 {
                next_id += 1;
            }
            ids.push(id);
            tags.push((i % 5) as i64);
            texts.push(gen_doc(&mut rng));
        }
        db.insert_partition_with_pk_type("", "c", bm25_batch(ids, tags, texts), "_default")
            .unwrap();
        db.flush_collection("", "c").unwrap();

        // 留在 MemTable 的多批写入 + 删除覆盖
        for _ in 0..3 {
            let mut ids = Vec::new();
            let mut tags = Vec::new();
            let mut texts = Vec::new();
            for i in 0..45 {
                let id = if i < 5 {
                    50 + i as i64
                } else {
                    let cur = next_id;
                    next_id += 1;
                    cur
                };
                ids.push(id);
                tags.push((i % 5) as i64);
                texts.push(gen_doc(&mut rng));
            }
            db.insert_partition_with_pk_type("", "c", bm25_batch(ids, tags, texts), "_default")
                .unwrap();
        }
        db.delete(
            "",
            "c",
            &[
                Pk::Int64(10),
                Pk::Int64(11),
                Pk::Int64(12),
                Pk::Int64(170),
                Pk::Int64(171),
                Pk::Int64(350),
            ],
        )
        .unwrap();

        let snap_all = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
        let snap_p1 = handle
            .read()
            .read_search_snapshot(&["p1".to_owned()], Some("sp"))
            .unwrap();

        for nq in [1usize, 2, 4, 16, 32] {
            let queries: Vec<String> = (0..nq).map(|_| gen_query(&mut rng)).collect();
            for take in [0usize, 1, 5, 10, 100] {
                let req = bm25_req(queries.clone(), take.max(1));
                for expr in ["", "tag >= 2", "tag == 4", "id > 100000"] {
                    assert_matches_taat(
                        &snap_all, &req, &comp_fast, &comp_ref, 3, expr, take, false,
                    );
                }
                // 同时覆盖 MemoryFallback 混合段路线。
                if nq <= 4 && take == 10 {
                    assert_matches_taat(
                        &snap_all, &req, &comp_fast, &comp_ref, 3, "tag >= 1", take, true,
                    );
                    assert_matches_taat(&snap_p1, &req, &comp_fast, &comp_ref, 3, "", take, false);
                }
            }
        }
    }
}

/// 2. 已提交 segment 内部分块因过滤全死时，dead_blocks 仍必须计入 segment df（检出变异 7）。
#[test]
fn segment_dead_blocks_still_contribute_to_bm25_idf() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path(), 4);
    db.create_collection("", "c", bm25_schema()).unwrap();
    db.create_index("", "c", "sp", bm25_index_req(1.5, 0.75))
        .unwrap();
    let handle = db.collection("", "c").unwrap();
    db.load_collection(&handle).unwrap();

    // 插入超过 2 个 CHUNK_ROWS 的行再 flush 为单个 segment，使同一 segment 拆成至少 3 个块：
    // 块 0 与块 1 全部 tag=0（过滤后全死），块 2 有 tag=1（存活），且三块共享词项。
    let dead_rows = CHUNK_ROWS * 2;
    let live_rows = 40usize;
    let total = dead_rows + live_rows;
    let mut ids = Vec::with_capacity(total);
    let mut tags = Vec::with_capacity(total);
    let mut texts = Vec::with_capacity(total);
    for i in 0..total {
        ids.push((i + 1) as i64);
        if i < dead_rows {
            tags.push(0);
            // 放入大量共享词与不同词，使全死块 df 显著影响 IDF，同时支持触发并行 dead_blocks 路径。
            texts.push(format!("alpha beta t{}", i % 160));
        } else {
            tags.push(1);
            texts.push(format!("alpha beta gamma t{}", i % 40));
        }
    }
    db.insert_partition_with_pk_type("", "c", bm25_batch(ids, tags, texts), "_default")
        .unwrap();
    db.flush_collection("", "c").unwrap();

    let snap = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    assert!(
        snap.chunks.len() >= 3,
        "单个 segment 应包含至少 3 个块以便构造 dead_blocks，实际 {}",
        snap.chunks.len()
    );
    let comp_fast = compute(4);
    let comp_ref = compute(2);

    // 串行 dead_blocks 路径（少量唯一词）。
    let req_small = bm25_req(vec!["alpha beta gamma".into(), "alpha t3".into()], 10);
    assert_matches_taat(
        &snap, &req_small, &comp_fast, &comp_ref, 3, "tag == 1", 10, false,
    );

    // 并行 dead_blocks 路径（150 个唯一词 × 2 个 dead_blocks = 300 >= 256）。
    let big_queries: Vec<String> = (0..30)
        .map(|q| {
            let base = q * 5;
            format!(
                "alpha t{} t{} t{} t{} t{}",
                base,
                base + 1,
                base + 2,
                base + 3,
                base + 4
            )
        })
        .collect();
    let req_big = bm25_req(big_queries, 10);
    assert_matches_taat(
        &snap, &req_big, &comp_fast, &comp_ref, 3, "tag == 1", 10, false,
    );
}

/// 3. 调度与容量边界：单线程 Compute(1)、超大批量 nq > threads*4、take = usize::MAX / 0、空/OOV 批。
#[test]
fn scheduling_edge_cases_single_thread_large_take_and_empty_batches() {
    // 3a. TopK::tighten_prune_threshold 与 current_prune_threshold 容量与数值边界。
    let row = |id: usize| {
        RankedRow::dense(
            0,
            RowRef {
                order: id as u64,
                chunk: 0,
                row: id,
            },
        )
    };
    let mut top0 = TopK::new(Metric::Bm25, 0);
    assert_eq!(top0.current_prune_threshold(), 0.0);
    assert_eq!(top0.tighten_prune_threshold(true), 0.0);
    assert_eq!(top0.tighten_prune_threshold(false), 0.0);

    // take = usize::MAX 不得溢出 panic。
    let mut top_max = TopK::new(Metric::Bm25, usize::MAX);
    assert!(top_max.push(-3.5, || row(0)));
    assert_eq!(top_max.tighten_prune_threshold(true), 0.0);
    assert_eq!(top_max.tighten_prune_threshold(false), 0.0);

    // take = 1 / 2 在凑满 take 条时立即定界，并在 NaN / +inf / <= 0 时返回 0.0。
    let mut top1 = TopK::new(Metric::Bm25, 1);
    assert!(top1.push(f32::NAN, || row(0)));
    assert_eq!(top1.tighten_prune_threshold(true), 0.0);
    assert!(top1.push(-f32::INFINITY, || row(1)));
    assert_eq!(top1.tighten_prune_threshold(true), 0.0);

    let mut top2 = TopK::new(Metric::Bm25, 2);
    assert!(top2.push(0.0, || row(0)));
    assert_eq!(top2.tighten_prune_threshold(true), 0.0);
    assert!(top2.push(-2.0, || row(1)));
    // 已有 2 条，第 2 名分数为 0.0（dist=0.0），不可剪枝。
    assert_eq!(top2.tighten_prune_threshold(true), 0.0);
    // 推入第 3 条正分后 eager=true 立即收紧，第 2 名分数抬升至 2.0。
    assert!(top2.push(-5.0, || row(2)));
    assert_eq!(top2.tighten_prune_threshold(true), 2.0);
    // 严格更差的分数返回 false。
    assert!(!top2.push(-1.0, || panic!("worse score must not read position")));

    // 3b. 单线程计算池 Compute(1)、nq > threads*4、全空/全 OOV 批、多块组 0 预热。
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path(), 2);
    db.create_collection("", "c", bm25_schema()).unwrap();
    db.create_index("", "c", "sp", bm25_index_req(1.5, 0.75))
        .unwrap();
    let handle = db.collection("", "c").unwrap();
    db.load_collection(&handle).unwrap();
    let mut rng = Rng(0x0049_ed9e_0001);
    for seg in 0..5 {
        let base = seg * 30;
        let ids: Vec<i64> = (base..base + 30).map(|i| (i + 1) as i64).collect();
        let tags: Vec<i64> = (0..30).map(|i| (i % 3) as i64).collect();
        let texts: Vec<String> = (0..30).map(|_| gen_doc(&mut rng)).collect();
        db.insert_partition_with_pk_type("", "c", bm25_batch(ids, tags, texts), "_default")
            .unwrap();
        db.flush_collection("", "c").unwrap();
    }
    let snap = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    let comp1 = compute(1);
    let comp2 = compute(2);

    // 单线程 Compute(1)，覆盖 nq = 1, 2, 16。
    for nq in [1usize, 2, 16] {
        let queries: Vec<String> = (0..nq).map(|_| gen_query(&mut rng)).collect();
        let req = bm25_req(queries, 5);
        assert_matches_taat(&snap, &req, &comp1, &comp1, 3, "", 5, false);
    }

    // 超大批量 nq = 20 > threads * 4（threads = 2 -> 8），无保底切分仍逐位一致。
    let many_queries: Vec<String> = (0..20).map(|_| gen_query(&mut rng)).collect();
    let req_many = bm25_req(many_queries, 5);
    assert_matches_taat(&snap, &req_many, &comp2, &comp1, 3, "", 5, false);

    // 全空与全 OOV 批查询。
    let req_empty = bm25_req(vec!["".into(), "   ".into(), "totally_oov_token".into()], 5);
    assert_matches_taat(&snap, &req_empty, &comp2, &comp1, 3, "", 5, false);
}

/// 4. 普通稀疏 IP 在 MemTable `built.included() == Some(&chunk.live)` 与部分失效下的全存活快路径对拍。
#[test]
fn sparse_ip_memtable_all_live_included_matches_reference() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path(), 4);
    db.create_collection("", "c", sparse_ip_schema()).unwrap();
    let handle = db.collection("", "c").unwrap();

    let batch = InsertBatch {
        columns: vec![
            ("id".into(), InputValues::Int((1..=60).collect())),
            (
                "tag".into(),
                InputValues::Int((0..60).map(|i| i % 4).collect()),
            ),
            (
                "sp".into(),
                InputValues::SparseFloatVector(
                    (0..60)
                        .map(|i| {
                            vec![
                                (1 + (i % 5) as u32, 1.0 + (i % 3) as f32),
                                (10 + (i % 7) as u32, 0.5 + (i % 4) as f32),
                            ]
                        })
                        .collect(),
                ),
            ),
        ],
        num_rows: 60,
    };
    db.insert_partition_with_pk_type("", "c", batch, "_default")
        .unwrap();
    // 首次建倒排前先删几行：chunk.live.all_live() == false，但建后 built.included() == Some(&chunk.live)！
    db.delete("", "c", &[Pk::Int64(2), Pk::Int64(5), Pk::Int64(19)])
        .unwrap();

    let comp4 = compute(4);
    let comp1 = compute(1);
    let queries = vec![
        vec![(1, 2.0), (10, 1.5)],
        vec![(3, 1.0), (12, 0.5), (99, 3.0)],
        vec![(2, 1.0)],
    ];
    let req = sparse_req(queries, 10);

    // 触发构建缓存并走 included == live 的全存活快路径。
    let snap1 = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    assert!(!snap1.chunks[0].live.all_live());
    assert_matches_taat(&snap1, &req, &comp4, &comp1, 2, "", 10, false);
    assert_eq!(
        snap1.chunks[0]
            .data
            .sparse
            .get(2)
            .and_then(|p| p.included().cloned()),
        Some(snap1.chunks[0].live.clone())
    );
    // 再次查询命中缓存且仍为全存活快路径，带过滤则切回逐行位图路径。
    assert_matches_taat(&snap1, &req, &comp4, &comp1, 2, "", 10, false);
    assert_matches_taat(&snap1, &req, &comp4, &comp1, 2, "tag >= 2", 10, false);

    // 继续删除一行，使 included != chunk.live，验证非全存活路径逐位一致。
    db.delete("", "c", &[Pk::Int64(10)]).unwrap();
    let snap2 = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    assert_matches_taat(&snap2, &req, &comp4, &comp1, 2, "", 10, false);

    // Flush 为已提交段后覆盖 segment all_live=true 与 all_live=false。
    db.flush_collection("", "c").unwrap();
    let snap3 = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    assert!(snap3.chunks[0].live.all_live());
    assert_matches_taat(&snap3, &req, &comp4, &comp1, 2, "", 10, false);
    assert_matches_taat(&snap3, &req, &comp4, &comp1, 2, "tag == 1", 10, false);
}

/// 5. 多线程 `shared_thresholds` 竞争与混入坏块（负 tf / 次正规 tf / NaN / Inf）并发对拍（200 轮定向重复目标）。
#[test]
fn shared_thresholds_concurrent_and_mixed_bad_blocks_match_taat_bitwise() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path(), 8);
    db.create_collection("", "c", bm25_schema()).unwrap();
    db.create_index("", "c", "sp", bm25_index_req(1.5, 0.75))
        .unwrap();
    let handle = db.collection("", "c").unwrap();
    db.load_collection(&handle).unwrap();

    let mut rng = Rng(0x0049_c0ac_beef_4242);
    let mut next_id = 1_i64;
    // 在 16 个分区中各落盘 1 个已提交段，避免后台 compaction 合并，确保至少 16 个块激烈竞争 shared_thresholds。
    for p in 0..16 {
        let part = format!("p{p}");
        db.create_partition("", "c", &part).unwrap();
        let n = 48;
        let ids: Vec<i64> = (0..n)
            .map(|_| {
                let id = next_id;
                next_id += 1;
                id
            })
            .collect();
        let tags: Vec<i64> = (0..n).map(|i| (i % 5) as i64).collect();
        let texts: Vec<String> = (0..n).map(|_| gen_doc(&mut rng)).collect();
        db.insert_partition_with_pk_type("", "c", bm25_batch(ids, tags, texts), &part)
            .unwrap();
        db.flush_collection("", "c").unwrap();
    }
    for _ in 0..2 {
        let n = 32;
        let ids: Vec<i64> = (0..n)
            .map(|_| {
                let id = next_id;
                next_id += 1;
                id
            })
            .collect();
        let tags: Vec<i64> = (0..n).map(|i| (i % 5) as i64).collect();
        let texts: Vec<String> = (0..n).map(|_| gen_doc(&mut rng)).collect();
        db.insert_partition_with_pk_type("", "c", bm25_batch(ids, tags, texts), "_default")
            .unwrap();
    }

    let clean_snap = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    assert!(clean_snap.chunks.len() >= 16);

    // 构造混入坏块的快照：篡改块 3（负 tf + 0 tf）与块 9（次正规 tf + NaN + Inf）。
    let (term_dim_w0, term_dim_w5) = {
        let guard = handle.read();
        let analyzer = &guard.bm25[0].analyzer;
        (
            analyzer.term_frequencies("w0")[0].0,
            analyzer.term_frequencies("w5")[0].0,
        )
    };
    let mut mixed_snap = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    patch_chunk_sparse_row(
        &mut mixed_snap,
        3,
        3,
        0,
        pack(&[(term_dim_w0, -3.0), (term_dim_w5, 0.0)]),
    );
    patch_chunk_sparse_row(
        &mut mixed_snap,
        9,
        3,
        0,
        pack(&[(term_dim_w0, f32::from_bits(3)), (term_dim_w5, f32::NAN)]),
    );
    patch_chunk_sparse_row(
        &mut mixed_snap,
        9,
        3,
        1,
        pack(&[(term_dim_w5, f32::INFINITY)]),
    );

    let comp_fast = compute(8);
    let comp_ref = compute(1);
    let queries_32: Vec<String> = (0..32).map(|_| gen_query(&mut rng)).collect();
    let queries_2 = vec!["w0 w1 w5 w12".to_owned(), "w0 w2 w7".to_owned()];
    let queries_1 = vec!["w0 w1 w5".to_owned()];

    // 并发多个调用线程同时通过同一 Compute(8) 检索干净快照与坏块混合快照，均须与串行 TAAT 逐位一致。
    std::thread::scope(|s| {
        for worker in 0..4 {
            let clean = &clean_snap;
            let mixed = &mixed_snap;
            let cf = &comp_fast;
            let cr = &comp_ref;
            let q32 = &queries_32;
            let q2 = &queries_2;
            let q1 = &queries_1;
            s.spawn(move || {
                let target = if worker % 2 == 0 { clean } else { mixed };
                for take in [1usize, 5, 10] {
                    assert_matches_taat(
                        target,
                        &bm25_req(q1.clone(), take),
                        cf,
                        cr,
                        3,
                        "",
                        take,
                        false,
                    );
                    assert_matches_taat(
                        target,
                        &bm25_req(q2.clone(), take),
                        cf,
                        cr,
                        3,
                        "",
                        take,
                        false,
                    );
                    assert_matches_taat(
                        target,
                        &bm25_req(q32.clone(), take),
                        cf,
                        cr,
                        3,
                        if worker >= 2 { "tag >= 1" } else { "" },
                        take,
                        false,
                    );
                }
            });
        }
    });
}
