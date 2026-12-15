//! MemTable 稀疏与 BM25 倒排按块缓存（0048）的组件测试：
//! 逐位对照原路线、BM25 统计与整数条件、收录行与子集检查、错误先后、缓存生命周期与尾合并上限。

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use serde_json::{Map, Value};

use super::*;
use crate::data::sparse;
use crate::data::{InputValues, InsertBatch, Validity};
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

fn open_db(path: &std::path::Path) -> Arc<Db> {
    Db::new(DataDir::open(path).unwrap(), compute(2)).unwrap()
}

fn pack(pairs: &[(u32, f32)]) -> Vec<u8> {
    pairs
        .iter()
        .flat_map(|(d, w)| d.to_le_bytes().into_iter().chain(w.to_le_bytes()))
        .collect()
}

fn sparse_schema(nullable: bool) -> CollectionSchema {
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let tag = FieldSchema::new("tag", DataType::Int64);
    let mut sp = FieldSchema::new("sp", DataType::SparseFloatVector);
    sp.nullable = nullable;
    CollectionSchema {
        fields: vec![id, tag, sp],
        enable_dynamic_field: true,
        properties: Vec::new(),
        functions: Vec::new(),
    }
}

fn bm25_schema() -> CollectionSchema {
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let tag = FieldSchema::new("tag", DataType::Int64);
    let mut txt = FieldSchema::new("txt", DataType::VarChar);
    txt.max_length = Some(512);
    txt.enable_analyzer = true;
    let mut sp = FieldSchema::new("sp", DataType::SparseFloatVector);
    sp.is_function_output = true;
    CollectionSchema {
        fields: vec![id, tag, txt, sp],
        enable_dynamic_field: true,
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

fn sparse_index_req(metric: &str) -> IndexRequest {
    IndexRequest {
        index_type: "SPARSE_INVERTED_INDEX".into(),
        metric_type: Some(metric.into()),
        params: Map::new(),
        search_params: Map::new(),
    }
}

fn sparse_req(queries: Vec<Vec<(u32, f32)>>, limit: usize, negative_top_k: bool) -> SearchRequest {
    SearchRequest {
        anns_field: Some("sp".into()),
        vectors: QueryVectors::Sparse(queries),
        metric_type: Some("IP".into()),
        limit,
        offset: 0,
        output_fields: vec!["id".into()],
        params: Map::new(),
        negative_top_k,
    }
}

fn bm25_req(queries: Vec<String>, limit: usize, negative_top_k: bool) -> SearchRequest {
    SearchRequest {
        anns_field: Some("sp".into()),
        vectors: QueryVectors::Text(queries),
        metric_type: Some("BM25".into()),
        limit,
        offset: 0,
        output_fields: vec!["id".into()],
        params: Map::new(),
        negative_top_k,
    }
}

/// 逐位比较新路线与原路线返回的 TopK（分数位模式、次序与完整 `RankedRow`）。
fn assert_rank_matches_fallback(
    snap: &ReadSnapshot,
    req: &SearchRequest,
    compute: &Compute,
    field_pos: usize,
    expr: &str,
    take: usize,
) {
    assert_rank_matches_fallback_with_grain(
        snap,
        req,
        compute,
        field_pos,
        expr,
        take,
        FilterGrain::SERVICE,
    );
}

fn assert_rank_matches_fallback_with_grain(
    snap: &ReadSnapshot,
    req: &SearchRequest,
    compute: &Compute,
    field_pos: usize,
    expr: &str,
    take: usize,
    grain: FilterGrain,
) {
    let tz = crate::timezone::TimezoneSource::none();
    let cached = snap.rank_sparse_impl(req, compute, field_pos, expr, &tz, take, grain, false);
    let fallback = snap.rank_sparse_impl(req, compute, field_pos, expr, &tz, take, grain, true);
    match (cached, fallback) {
        (Ok(a), Ok(b)) => {
            assert_eq!(a.len(), b.len(), "query count mismatch for expr={expr:?}");
            for (q, (ta, tb)) in a.into_iter().zip(b).enumerate() {
                let va: Vec<(u32, RankedRow)> = ta
                    .finish()
                    .into_iter()
                    .map(|(d, r)| (d.to_bits(), r))
                    .collect();
                let vb: Vec<(u32, RankedRow)> = tb
                    .finish()
                    .into_iter()
                    .map(|(d, r)| (d.to_bits(), r))
                    .collect();
                assert_eq!(va, vb, "query {q} mismatch for expr={expr:?}");
            }
        }
        (Err(ea), Err(eb)) => {
            assert_eq!(
                std::mem::discriminant(&ea),
                std::mem::discriminant(&eb),
                "error kind mismatch: {ea:?} vs {eb:?}"
            );
            assert_eq!(ea.to_string(), eb.to_string(), "error message mismatch");
        }
        (Ok(_), Err(eb)) => panic!("cached ok but fallback err for expr={expr:?}: {eb:?}"),
        (Err(ea), Ok(_)) => panic!("cached err but fallback ok for expr={expr:?}: {ea:?}"),
    }
}

fn make_sparse_batch(
    ids: Vec<i64>,
    tags: Vec<i64>,
    vecs: Vec<Option<Vec<(u32, f32)>>>,
    nullable: bool,
    dyn_vals: Vec<Map<String, Value>>,
) -> InsertBatch {
    let num_rows = ids.len();
    let sp = if nullable {
        let valid: Vec<bool> = vecs.iter().map(Option::is_some).collect();
        let raw: Vec<Vec<(u32, f32)>> = vecs.into_iter().map(Option::unwrap_or_default).collect();
        InputValues::Nullable {
            values: Box::new(InputValues::SparseFloatVector(raw)),
            validity: Validity::from_bools(&valid),
        }
    } else {
        InputValues::SparseFloatVector(vecs.into_iter().map(Option::unwrap_or_default).collect())
    };
    let meta = InputValues::Json(
        dyn_vals
            .into_iter()
            .map(|m| serde_json::to_vec(&Value::Object(m)).unwrap())
            .collect(),
    );
    InsertBatch {
        columns: vec![
            ("id".into(), InputValues::Int(ids)),
            ("tag".into(), InputValues::Int(tags)),
            ("sp".into(), sp),
            ("$meta".into(), meta),
        ],
        num_rows,
    }
}

fn make_bm25_batch(
    ids: Vec<i64>,
    tags: Vec<i64>,
    texts: Vec<String>,
    dyn_vals: Vec<Map<String, Value>>,
) -> InsertBatch {
    let num_rows = ids.len();
    let meta = InputValues::Json(
        dyn_vals
            .into_iter()
            .map(|m| serde_json::to_vec(&Value::Object(m)).unwrap())
            .collect(),
    );
    InsertBatch {
        columns: vec![
            ("id".into(), InputValues::Int(ids)),
            ("tag".into(), InputValues::Int(tags)),
            ("txt".into(), InputValues::Str(texts)),
            ("$meta".into(), meta),
        ],
        num_rows,
    }
}

fn dyn_map(k: i64, s: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("dk".into(), Value::from(k));
    m.insert("ds".into(), Value::from(s));
    m
}

/// 替换读快照中指定块、指定行的原始稀疏字节，用于构造来自外部 WAL 的坏行或非整数 BM25 词频。
fn patch_chunk_sparse_row(
    snap: &mut ReadSnapshot,
    chunk_idx: usize,
    field_pos: usize,
    target_row: usize,
    replacement: Vec<u8>,
) {
    let data = Arc::make_mut(&mut snap.chunks[chunk_idx].data);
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

/// 随机逐位对照：IP 稀疏与 BM25 在写入、覆盖、删除、冻结代与活跃代并存、已提交段并存、指定分区、
/// 空值行与空行、带与不带过滤下的全部候选与原路线逐位一致。
#[test]
fn random_memtable_sparse_and_bm25_match_fallback_bitwise() {
    let comp = compute(4);
    let mut rng = Rng(0x0048_1234_5678);

    // 1. 持久化分区集合（IP 稀疏，nullable）：同时构造已提交段、冻结代与活跃代并存。
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path());
    db.create_collection("", "sp", sparse_schema(true)).unwrap();
    db.create_index("", "sp", "sp", sparse_index_req("IP"))
        .unwrap();
    db.create_partition("", "sp", "p1").unwrap();
    db.create_partition("", "sp", "p2").unwrap();
    let handle = db.collection("", "sp").unwrap();
    db.load_collection(&handle).unwrap();

    let gen_sparse_vec = |rng: &mut Rng| -> Option<Vec<(u32, f32)>> {
        if rng.range(7) == 0 {
            return None; // 空值行
        }
        let terms = 1 + rng.range(5);
        let mut pairs = Vec::with_capacity(terms);
        for _ in 0..terms {
            let dim = rng.range(24) as u32;
            let w = ((rng.range(20) + 1) as f32) * 0.25;
            pairs.push((dim, w));
        }
        Some(pairs)
    };

    let parts = ["_default", "p1", "p2"];
    for (idx, part) in parts.iter().enumerate() {
        db.insert_partition_with_pk_type(
            "",
            "sp",
            make_sparse_batch(
                vec![(500 + idx) as i64],
                vec![5],
                vec![Some(vec![(0, 1.0), (1, 1.0)])],
                true,
                vec![dyn_map(1, "a")],
            ),
            part,
        )
        .unwrap();
    }
    for step in 0..18 {
        let part = parts[rng.range(parts.len())];
        let count = 1 + rng.range(12);
        let mut ids = Vec::with_capacity(count);
        let mut tags = Vec::with_capacity(count);
        let mut vecs = Vec::with_capacity(count);
        let mut dyns = Vec::with_capacity(count);
        for _ in 0..count {
            let id = rng.range(60) as i64;
            ids.push(id);
            tags.push(rng.range(10) as i64);
            vecs.push(gen_sparse_vec(&mut rng));
            dyns.push(dyn_map(
                rng.range(10) as i64,
                if rng.range(2) == 0 { "a" } else { "b" },
            ));
        }
        db.insert_partition_with_pk_type(
            "",
            "sp",
            make_sparse_batch(ids, tags, vecs, true, dyns),
            part,
        )
        .unwrap();
        if step == 4 {
            // 落盘一部分形成已提交 segment，之后继续写入 memtable。
            db.flush_collection("", "sp").unwrap();
        }
        if step % 3 == 2 {
            let del: Vec<Pk> = (0..4).map(|_| Pk::Int64(rng.range(60) as i64)).collect();
            db.delete("", "sp", &del).unwrap();
        }
    }

    let queries = vec![
        vec![(0, 1.0), (5, 0.5), (12, 2.0)],
        vec![(3, 1.5), (7, 1.0), (0, 0.25)],
        vec![], // 空查询
        vec![(99, 1.0)],
        vec![(1, 1.0), (2, 1.0), (3, 1.0), (4, 1.0)],
    ];
    let exprs = [
        "",
        "tag >= 5",
        "dk < 4 and ds == 'a'",
        "tag == 999", // 过滤后为空
    ];

    // 通过冻结活跃代制造「冻结代 + 活跃代」并存的快照。
    {
        let mut col = handle.write();
        if let Some(p) = col.persistent.as_mut() {
            let _ = p.freeze_active(false);
        }
    }
    // 再往新活跃代写一批并删几行。
    db.insert_partition_with_pk_type(
        "",
        "sp",
        make_sparse_batch(
            vec![1, 2, 70, 71, 72],
            vec![6, 2, 7, 8, 9],
            vec![
                Some(vec![(0, 2.0), (3, 1.0)]),
                None,
                Some(vec![(5, 3.0), (12, 0.5)]),
                Some(vec![(8, 0.5)]),
                Some(vec![(1, 1.0), (2, 2.0)]),
            ],
            true,
            (0..5).map(|i| dyn_map(i, "a")).collect(),
        ),
        "p1",
    )
    .unwrap();
    db.delete("", "sp", &[Pk::Int64(71)]).unwrap();

    let part_sets: &[&[&str]] = &[&[], &["p1"], &["p2"], &["_default", "p2"]];
    for &ps in part_sets {
        let names: Vec<String> = ps.iter().map(|s| (*s).to_owned()).collect();
        let mut snap = handle
            .read()
            .read_search_snapshot(&names, Some("sp"))
            .unwrap();
        // 确认测试覆盖到了多代 memtable 与已提交段并存，并把一条存活 memtable 行改为空行（0 字节）。
        if ps.is_empty() {
            assert!(snap.chunks.iter().any(|c| c.generation == 0));
            assert!(snap.chunks.iter().filter(|c| c.generation != 0).count() >= 2);
        }
        if let Some((ci, ri)) = snap.chunks.iter().enumerate().find_map(|(ci, c)| {
            (c.generation != 0)
                .then(|| c.live.live_rows().next().map(|r| (ci, r)))
                .flatten()
        }) {
            patch_chunk_sparse_row(&mut snap, ci, 2, ri, Vec::new());
        }
        for expr in exprs {
            for limit in [0, 3, 25] {
                let req = sparse_req(queries.clone(), limit, false);
                assert_rank_matches_fallback(&snap, &req, &comp, 2, expr, limit);
            }
        }
    }

    // 2. 持久化分区集合（BM25）：已提交段 + 冻结代 + 活跃代 + 覆盖/删除 + 空文档 + 分区 + 多查询含重复词。
    db.create_collection("", "bm", bm25_schema()).unwrap();
    db.create_index("", "bm", "sp", sparse_index_req("BM25"))
        .unwrap();
    db.create_partition("", "bm", "p1").unwrap();
    let bm_handle = db.collection("", "bm").unwrap();
    db.load_collection(&bm_handle).unwrap();

    let vocab = [
        "rust", "milvus", "sparse", "bm25", "vector", "search", "cache", "memtable",
    ];
    let gen_doc = |rng: &mut Rng| -> String {
        if rng.range(7) == 0 {
            return String::new(); // 空文档
        }
        let len = 1 + rng.range(8);
        (0..len)
            .map(|_| vocab[rng.range(vocab.len())])
            .collect::<Vec<_>>()
            .join(" ")
    };

    for step in 0..14 {
        let part = if step % 2 == 0 { "_default" } else { "p1" };
        let count = 1 + rng.range(10);
        let mut ids = Vec::with_capacity(count);
        let mut tags = Vec::with_capacity(count);
        let mut texts = Vec::with_capacity(count);
        let mut dyns = Vec::with_capacity(count);
        for _ in 0..count {
            ids.push(rng.range(50) as i64);
            tags.push(rng.range(10) as i64);
            texts.push(gen_doc(&mut rng));
            dyns.push(dyn_map(
                rng.range(10) as i64,
                if rng.range(2) == 0 { "x" } else { "y" },
            ));
        }
        db.insert_partition_with_pk_type("", "bm", make_bm25_batch(ids, tags, texts, dyns), part)
            .unwrap();
        if step == 3 {
            db.flush_collection("", "bm").unwrap();
        }
        if step % 3 == 1 {
            let del: Vec<Pk> = (0..3).map(|_| Pk::Int64(rng.range(50) as i64)).collect();
            db.delete("", "bm", &del).unwrap();
        }
    }

    {
        let mut col = bm_handle.write();
        if let Some(p) = col.persistent.as_mut() {
            let _ = p.freeze_active(false);
        }
    }
    db.insert_partition_with_pk_type(
        "",
        "bm",
        make_bm25_batch(
            vec![1, 60, 61, 62],
            vec![7, 8, 2, 9],
            vec![
                "rust sparse cache".into(),
                "milvus bm25 search".into(),
                String::new(),
                "rust rust vector".into(),
            ],
            (0..4).map(|i| dyn_map(i, "x")).collect(),
        ),
        "p1",
    )
    .unwrap();
    db.delete("", "bm", &[Pk::Int64(60)]).unwrap();

    let bm_queries = vec![
        "rust sparse".into(),
        "milvus bm25 rust".into(), // 与第一条共享词 rust
        String::new(),             // 空查询
        "nonexistent".into(),
        "search cache memtable".into(),
    ];
    for &ps in &[&[][..], &["p1"][..], &["_default"][..]] {
        let names: Vec<String> = ps.iter().map(|s| (*s).to_owned()).collect();
        let snap = bm_handle
            .read()
            .read_search_snapshot(&names, Some("sp"))
            .unwrap();
        for expr in ["", "tag >= 5", "dk <= 2 and ds == 'x'", "tag == 999"] {
            for limit in [0, 3, 20] {
                let req = bm25_req(bm_queries.clone(), limit, false);
                assert_rank_matches_fallback(&snap, &req, &comp, 3, expr, limit);
            }
        }
    }
    db.close();
}

/// BM25 统计与整数条件：掩码全满、部分失效、过滤为空；非整数、超过 2²⁴、含负词频。
#[test]
fn bm25_stats_and_exact_int_fallback() {
    let comp = compute(2);
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path());
    db.create_collection("", "bm", bm25_schema()).unwrap();
    db.create_index("", "bm", "sp", sparse_index_req("BM25"))
        .unwrap();
    let handle = db.collection("", "bm").unwrap();
    db.load_collection(&handle).unwrap();

    // 写入多批（单批超过 CHUNK_ROWS 不会与下一批尾合并）。
    let big = CHUNK_ROWS + 2;
    let ids1: Vec<i64> = (0..big as i64).collect();
    let tags1: Vec<i64> = ids1.iter().map(|i| i % 4).collect();
    let texts1: Vec<String> = ids1
        .iter()
        .map(|i| {
            if i % 3 == 0 {
                "alpha beta".into()
            } else {
                "beta gamma".into()
            }
        })
        .collect();
    let dyns1: Vec<Map<String, Value>> = ids1.iter().map(|i| dyn_map(*i, "x")).collect();
    db.insert("", "bm", make_bm25_batch(ids1, tags1, texts1, dyns1))
        .unwrap();
    db.insert(
        "",
        "bm",
        make_bm25_batch(
            vec![100_000, 100_001, 100_002, 100_003],
            vec![1, 77, 77, 1],
            vec![
                "alpha gamma".into(),
                "alpha alpha".into(),
                "alpha beta".into(),
                "beta gamma".into(),
            ],
            vec![
                dyn_map(1, "x"),
                dyn_map(2, "x"),
                dyn_map(3, "x"),
                dyn_map(4, "x"),
            ],
        ),
    )
    .unwrap();
    assert_eq!(handle.read().chunks.len(), 2);

    let req = bm25_req(vec!["alpha beta".into(), "gamma".into()], 10, false);

    // 掩码全满
    let snap_full = handle.read().read_snapshot();
    assert_rank_matches_fallback(&snap_full, &req, &comp, 3, "", 10);
    // 过滤为空
    assert_rank_matches_fallback(&snap_full, &req, &comp, 3, "tag == 999", 10);
    // 部分失效（删除几行）
    db.delete("", "bm", &[Pk::Int64(0), Pk::Int64(1), Pk::Int64(100_000)])
        .unwrap();
    let snap_partial = handle.read().read_snapshot();
    assert_rank_matches_fallback(&snap_partial, &req, &comp, 3, "", 10);
    assert_rank_matches_fallback(&snap_partial, &req, &comp, 3, "tag == 2", 10);

    let (term_alpha, term_beta) = {
        let col = handle.read();
        let analyzer = &col.bm25[0].analyzer;
        (
            analyzer.term_frequencies("alpha")[0].0,
            analyzer.term_frequencies("beta")[0].0,
        )
    };

    // 1) 非整数词频（1e7 + 0.5 在 f32 中舍入为 1e7）：过滤 tag == 77 后 chunk 1 仅留行 1 与行 2（与 included 不同，
    //    若去掉整数条件会经 doc_len 累加得 total = 0.0 -> avgdl = 1.0，与原路线 total = 0.5 -> avgdl = 0.25 失配）。
    let mut snap_frac = handle.read().read_snapshot();
    patch_chunk_sparse_row(
        &mut snap_frac,
        1,
        3,
        1,
        pack(&[(term_alpha, 10_000_000.0), (term_beta, 0.5)]),
    );
    patch_chunk_sparse_row(
        &mut snap_frac,
        1,
        3,
        2,
        pack(&[(term_alpha, -10_000_000.0)]),
    );
    assert_rank_matches_fallback(&snap_frac, &req, &comp, 3, "tag == 77", 10);
    assert_eq!(
        snap_frac.chunks[1]
            .data
            .sparse
            .get(3)
            .unwrap()
            .bm25_exact_abs_total(),
        None
    );

    // 2) 单行长度超过 2^24（16_777_216 + 1 在 f32 中舍入为 16_777_216）：过滤 tag == 77 后同上，
    //    原路线 total = 1.0 -> avgdl = 0.5，去掉整数条件会得 total = 0.0 -> avgdl = 1.0 而失配。
    let mut snap_over = handle.read().read_snapshot();
    patch_chunk_sparse_row(
        &mut snap_over,
        1,
        3,
        1,
        pack(&[(term_alpha, 16_777_216.0), (term_beta, 1.0)]),
    );
    patch_chunk_sparse_row(
        &mut snap_over,
        1,
        3,
        2,
        pack(&[(term_alpha, -16_777_216.0)]),
    );
    assert_rank_matches_fallback(&snap_over, &req, &comp, 3, "tag == 77", 10);
    assert_eq!(
        snap_over.chunks[1]
            .data
            .sparse
            .get(3)
            .unwrap()
            .bm25_exact_abs_total(),
        None
    );

    // 3) 含负词频（小整数）：满足整数条件且走缓存路线，结果与原路线逐位一致。
    let mut snap_neg = handle.read().read_snapshot();
    patch_chunk_sparse_row(
        &mut snap_neg,
        1,
        3,
        1,
        pack(&[(term_alpha, 5.0), (term_beta, -2.0)]),
    );
    assert_rank_matches_fallback(&snap_neg, &req, &comp, 3, "tag == 77", 10);
    assert!(
        snap_neg.chunks[1]
            .data
            .sparse
            .get(3)
            .unwrap()
            .bm25_exact_abs_total()
            .is_some()
    );
    db.close();
}

/// 收录行与子集检查：
/// 1) 先按指定分区检索建缓存（收录全局存活行），再全量与另一分区复用同一缓存且结果一致；
/// 2) 较新快照建缓存后，较早快照因有效位不是收录行子集而走原路线、不改动缓存、结果一致。
#[test]
fn included_rows_partition_then_full_and_older_snapshot_fallback() {
    let comp = compute(2);
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path());
    db.create_collection("", "sp", sparse_schema(false))
        .unwrap();
    db.create_index("", "sp", "sp", sparse_index_req("IP"))
        .unwrap();
    db.create_partition("", "sp", "p1").unwrap();
    let handle = db.collection("", "sp").unwrap();
    db.load_collection(&handle).unwrap();

    // 在 _default 和 p1 各写一批（都在 memtable 中）。
    db.insert_partition_with_pk_type(
        "",
        "sp",
        make_sparse_batch(
            vec![1, 2],
            vec![1, 2],
            vec![Some(vec![(1, 1.0)]), Some(vec![(1, 2.0)])],
            false,
            vec![dyn_map(1, "a"), dyn_map(2, "a")],
        ),
        "_default",
    )
    .unwrap();
    db.insert_partition_with_pk_type(
        "",
        "sp",
        make_sparse_batch(
            vec![3, 4],
            vec![3, 4],
            vec![Some(vec![(1, 3.0)]), Some(vec![(1, 4.0)])],
            false,
            vec![dyn_map(3, "a"), dyn_map(4, "a")],
        ),
        "p1",
    )
    .unwrap();

    let req = sparse_req(vec![vec![(1, 1.0)]], 10, false);

    // 1) 先只查 p1，触发缓存按全局存活行建立。
    let snap_p1 = handle
        .read()
        .read_search_snapshot(&["p1".into()], Some("sp"))
        .unwrap();
    assert_rank_matches_fallback(&snap_p1, &req, &comp, 2, "", 10);
    let p1_block = snap_p1
        .chunks
        .iter()
        .find(|c| c.live.any_live())
        .expect("p1 block");
    let cached_after_p1 = p1_block.data.sparse.get(2).expect("cached after p1 search");
    assert_eq!(cached_after_p1.included(), Some(p1_block.global_live()));

    // 再全量检索：验证复用同一缓存指针，且结果与原路线逐位一致（不会漏掉 _default 中的行）。
    let snap_all = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    assert_rank_matches_fallback(&snap_all, &req, &comp, 2, "", 10);
    for c in &snap_all.chunks {
        if Arc::ptr_eq(&c.data, &p1_block.data) {
            let cached_after_all = c.data.sparse.get(2).unwrap();
            assert!(Arc::ptr_eq(&cached_after_p1, &cached_after_all));
        }
    }

    // 2) 较新快照建缓存后，较早快照走原路线、不改动缓存。
    handle.write().release();
    db.load_collection(&handle).unwrap();
    let older_snap = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    db.delete("", "sp", &[Pk::Int64(1), Pk::Int64(3)]).unwrap();
    let newer_snap = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    assert_rank_matches_fallback(&newer_snap, &req, &comp, 2, "", 10);
    let newer_ptrs: Vec<Option<Arc<crate::sparse_index::Postings>>> = newer_snap
        .chunks
        .iter()
        .map(|c| c.data.sparse.get(2))
        .collect();
    assert!(newer_ptrs.iter().any(Option::is_some));

    // 旧快照包含已删的 id=1/3，不是新缓存收录行的子集 → 走原路线，返回 4 条且不改动缓存。
    assert_rank_matches_fallback(&older_snap, &req, &comp, 2, "", 10);
    let older_hits = older_snap
        .rank_sparse(
            &req,
            &comp,
            2,
            "",
            &crate::timezone::TimezoneSource::none(),
            10,
        )
        .unwrap()
        .pop()
        .unwrap()
        .finish();
    assert_eq!(older_hits.len(), 4);
    for (c, old_ptr) in newer_snap.chunks.iter().zip(&newer_ptrs) {
        match (c.data.sparse.get(2), old_ptr) {
            (Some(a), Some(b)) => assert!(Arc::ptr_eq(&a, b)),
            (None, None) => {}
            other => panic!("older snapshot altered cache: {other:?}"),
        }
    }
    db.close();
}

/// 错误先后：存活坏行、已失效坏行、未选分区坏行、坏行与过滤错误并存、负 top_k、已提交 segment 错误优先。
#[test]
fn error_precedence_matches_fallback() {
    let comp = compute(2);
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path());
    db.create_collection("", "sp", sparse_schema(false))
        .unwrap();
    db.create_index("", "sp", "sp", sparse_index_req("IP"))
        .unwrap();
    db.create_partition("", "sp", "p1").unwrap();
    let handle = db.collection("", "sp").unwrap();
    db.load_collection(&handle).unwrap();

    // 先写一个已提交段，再写 memtable（_default 与 p1）。
    db.insert_partition_with_pk_type(
        "",
        "sp",
        make_sparse_batch(
            vec![1],
            vec![1],
            vec![Some(vec![(1, 1.0)])],
            false,
            vec![dyn_map(1, "a")],
        ),
        "_default",
    )
    .unwrap();
    db.flush_collection("", "sp").unwrap();

    db.insert_partition_with_pk_type(
        "",
        "sp",
        make_sparse_batch(
            vec![2, 3],
            vec![2, 3],
            vec![Some(vec![(1, 2.0)]), Some(vec![(1, 3.0)])],
            false,
            vec![dyn_map(2, "a"), dyn_map(3, "a")],
        ),
        "_default",
    )
    .unwrap();
    db.insert_partition_with_pk_type(
        "",
        "sp",
        make_sparse_batch(
            vec![4],
            vec![4],
            vec![Some(vec![(1, 4.0)])],
            false,
            vec![dyn_map(4, "a")],
        ),
        "p1",
    )
    .unwrap();
    // 删除 id=2，使其成为已失效行。
    db.delete("", "sp", &[Pk::Int64(2)]).unwrap();

    let req = sparse_req(vec![vec![(1, 1.0)]], 10, false);
    let neg_req = sparse_req(vec![vec![(1, 1.0)]], 0, true);

    // 1) 已失效的坏行（id=2 已被删）：块构建只收录存活行，不解码失效行 → 成功且写入缓存。
    let mut snap_dead_bad = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
    let mem_idx = snap_dead_bad
        .chunks
        .iter()
        .position(|c| c.generation != 0 && !c.live.get(0))
        .expect("chunk containing deleted id=2");
    patch_chunk_sparse_row(&mut snap_dead_bad, mem_idx, 2, 0, vec![0; 5]);
    assert_rank_matches_fallback(&snap_dead_bad, &req, &comp, 2, "", 10);
    assert!(snap_dead_bad.chunks[mem_idx].data.sparse.get(2).is_some());

    // 2) 存活的坏行（负权重 & 非 8 字节倍数）：不写入缓存，按原路线报错；
    //    同时在 id=3 的动态字段注入 [1]，以 `"dk in [1, 2]"` 真实验证「解码错先于过滤错、过滤错先于规范化错」。
    for (bad_bytes, expect_filter_err) in [(pack(&[(1, -1.0)]), true), (vec![0; 5], false)] {
        let mut snap = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
        let (ci, ri) = snap
            .chunks
            .iter()
            .enumerate()
            .find_map(|(ci, c)| {
                (c.generation != 0).then(|| {
                    c.live
                        .live_rows()
                        .find(|&r| pk_at(&c.columns[0], r) == Pk::Int64(3))
                        .map(|r| (ci, r))
                })?
            })
            .unwrap();
        Arc::make_mut(&mut snap.chunks[ci].data).sparse = SparseCache::default();
        if let Some(meta) = Arc::make_mut(&mut Arc::make_mut(&mut snap.chunks[ci].data).decoded)
            .meta
            .as_mut()
        {
            meta[ri].insert("dk".into(), Value::Array(vec![Value::from(1)]));
        }
        patch_chunk_sparse_row(&mut snap, ci, 2, ri, bad_bytes);
        assert_rank_matches_fallback(&snap, &req, &comp, 2, "", 10);
        assert_rank_matches_fallback(&snap, &req, &comp, 2, "dk in [1, 2]", 10);
        let err = snap
            .rank_sparse(
                &req,
                &comp,
                2,
                "dk in [1, 2]",
                &crate::timezone::TimezoneSource::none(),
                10,
            )
            .err()
            .expect("must report error");
        if expect_filter_err {
            assert!(
                err.to_string().contains("unhashable type: 'list'"),
                "filter error must precede normalize error, got: {err}"
            );
        } else {
            assert!(
                err.to_string().contains("multiple of 8"),
                "decode error must precede filter error, got: {err}"
            );
        }
        assert_rank_matches_fallback(&snap, &neg_req, &comp, 2, "", 0);
        assert!(
            snap.chunks[ci].data.sparse.get(2).is_none(),
            "failed memtable build must not populate cache"
        );
    }

    // 3) 未选分区中的坏行（把 _default 的 id=3 改成坏字节，只查 p1）：
    //    块构建因 global_live 含 id=3 失败不写缓存，回退原路线只解码 p1 → 成功返回 id=4。
    {
        let mut snap = handle
            .read()
            .read_search_snapshot(&["p1".into()], Some("sp"))
            .unwrap();
        let (ci, ri) = snap
            .chunks
            .iter()
            .enumerate()
            .find_map(|(ci, c)| {
                (c.generation != 0).then(|| {
                    c.global_live()
                        .live_rows()
                        .find(|&r| pk_at(&c.columns[0], r) == Pk::Int64(3))
                        .map(|r| (ci, r))
                })?
            })
            .unwrap();
        Arc::make_mut(&mut snap.chunks[ci].data).sparse = SparseCache::default();
        patch_chunk_sparse_row(&mut snap, ci, 2, ri, vec![0; 5]);
        assert_rank_matches_fallback(&snap, &req, &comp, 2, "", 10);
        let hits = snap
            .rank_sparse(
                &req,
                &comp,
                2,
                "",
                &crate::timezone::TimezoneSource::none(),
                10,
            )
            .unwrap()
            .pop()
            .unwrap()
            .finish();
        assert_eq!(hits.len(), 1);
        assert!(
            snap.chunks[ci].data.sparse.get(2).is_none(),
            "failed build on unselected-partition bad row must not populate cache"
        );
    }

    // 4) 负 top_k 及已提交 segment 错误先于 memtable（两边同时注入可区分文案的坏行）。
    {
        let snap = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
        assert_rank_matches_fallback(&snap, &neg_req, &comp, 2, "", 0);
        let mut snap_both_bad = handle.read().read_search_snapshot(&[], Some("sp")).unwrap();
        let seg_i = snap_both_bad
            .chunks
            .iter()
            .position(|c| c.generation == 0)
            .unwrap();
        let (mem_ci, mem_ri) = snap_both_bad
            .chunks
            .iter()
            .enumerate()
            .find_map(|(ci, c)| {
                (c.generation != 0)
                    .then(|| c.live.live_rows().next().map(|r| (ci, r)))
                    .flatten()
            })
            .unwrap();
        Arc::make_mut(&mut snap_both_bad.chunks[seg_i].data).sparse = SparseCache::default();
        Arc::make_mut(&mut snap_both_bad.chunks[mem_ci].data).sparse = SparseCache::default();
        patch_chunk_sparse_row(&mut snap_both_bad, seg_i, 2, 0, vec![0; 3]);
        patch_chunk_sparse_row(&mut snap_both_bad, mem_ci, 2, mem_ri, vec![0; 5]);
        assert_rank_matches_fallback(&snap_both_bad, &req, &comp, 2, "", 10);
        assert_rank_matches_fallback(&snap_both_bad, &neg_req, &comp, 2, "", 0);
        let err = snap_both_bad
            .rank_sparse(
                &req,
                &comp,
                2,
                "",
                &crate::timezone::TimezoneSource::none(),
                10,
            )
            .err()
            .expect("segment bad row must fail");
        assert!(
            err.to_string().contains("length 3"),
            "expected segment error before memtable error, got: {err}"
        );
    }

    // 5) 过滤求值出错回退原路线：多块 MemTable 中稀疏向量全部合法，chunk 1 覆盖 chunk 0 的旧主键
    //    以持有更小的 row_order；chunk 0 与 chunk 1 分别触发不同过滤错误，验证新路线回退后从干净
    //    self.chunks 按行位次报出 chunk 1 的首个错误，且后续复用同一快照无过滤检索结果完整。
    {
        db.create_collection("", "sp_filt", sparse_schema(false))
            .unwrap();
        db.create_index("", "sp_filt", "sp", sparse_index_req("IP"))
            .unwrap();
        let fhandle = db.collection("", "sp_filt").unwrap();
        db.load_collection(&fhandle).unwrap();

        let n1 = CHUNK_ROWS + 2;
        let ids1: Vec<i64> = (1..=n1 as i64).collect();
        // id=2（在 chunk 0，较大 order）tag=0、dk=[1]，求值 `dk in [1, 2]` 报 unhashable type: 'list'。
        let tags1: Vec<i64> = ids1.iter().map(|&id| if id == 2 { 0 } else { 5 }).collect();
        let dyns1: Vec<Map<String, Value>> = ids1
            .iter()
            .map(|&id| {
                if id == 2 {
                    let mut m = Map::new();
                    m.insert("dk".into(), Value::Array(vec![Value::from(1)]));
                    m.insert("ds".into(), Value::from("ok"));
                    m
                } else {
                    dyn_map(id, "ok")
                }
            })
            .collect();
        db.insert(
            "",
            "sp_filt",
            make_sparse_batch(ids1, tags1, vec![Some(vec![(1, 1.0)]); n1], false, dyns1),
        )
        .unwrap();

        // 第 2 批覆写 id=1（复用更小的 row_order），给它的动态字段 dk 放对象，求值 `dk in [1, 2]`
        // 报 unhashable type: 'dict'。
        let mut bad_dyn = Map::new();
        let mut inner = Map::new();
        inner.insert("a".into(), Value::from(1));
        bad_dyn.insert("dk".into(), Value::Object(inner));
        bad_dyn.insert("ds".into(), Value::from("ok"));
        db.insert(
            "",
            "sp_filt",
            make_sparse_batch(
                vec![1, 999_999],
                vec![5, 5],
                vec![Some(vec![(1, 2.0)]), Some(vec![(1, 3.0)])],
                false,
                vec![bad_dyn, dyn_map(99, "ok")],
            ),
        )
        .unwrap();
        assert_eq!(fhandle.read().chunks.len(), 2);

        let snap = fhandle.read().read_snapshot();
        // chunk 0 先按块序遇到 id=2 报 unhashable 'list'，回退原路线后按 row_order 先求值 chunk 1 的 id=1 报 'dict'。
        let expr_order = "dk in [1, 2]";
        assert_rank_matches_fallback(&snap, &req, &comp, 2, expr_order, 10);
        let err = snap
            .rank_sparse(
                &req,
                &comp,
                2,
                expr_order,
                &crate::timezone::TimezoneSource::none(),
                10,
            )
            .err()
            .expect("filter error must propagate");
        assert!(
            err.to_string().contains("unhashable type: 'dict'"),
            "must report smallest row_order error ('dict') from chunk 1, not chunk 0 ('list'): {err}"
        );

        // chunk 0 正常过滤清掉 id=2（tag=0 跳过右支）、chunk 1 过滤报错：验证回退读取干净 self.chunks 且快照不受污染。
        let expr_second_chunk = "tag == 5 and dk in [1, 2]";
        assert_rank_matches_fallback(&snap, &req, &comp, 2, expr_second_chunk, 10);
        let err2 = snap
            .rank_sparse(
                &req,
                &comp,
                2,
                expr_second_chunk,
                &crate::timezone::TimezoneSource::none(),
                10,
            )
            .err()
            .expect("second-chunk filter error must propagate");
        assert!(err2.to_string().contains("unhashable type: 'dict'"));
        let hits = snap
            .rank_sparse(
                &req,
                &comp,
                2,
                "",
                &crate::timezone::TimezoneSource::none(),
                n1 + 2,
            )
            .unwrap()
            .pop()
            .unwrap()
            .finish();
        assert_eq!(hits.len(), n1 + 1);
    }
    db.close();
}

/// 缓存生命周期：第二次检索不重建、新增不合并的写入只为新块建、尾合并后重建、
/// release / create_index / drop_index 交错时作废的倒排不写回。
#[test]
fn cache_reuse_invalidation_and_tail_merge_rebuild() {
    let comp = compute(2);
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path());
    db.create_collection("", "sp", sparse_schema(false))
        .unwrap();
    db.create_index("", "sp", "sp", sparse_index_req("IP"))
        .unwrap();
    let handle = db.collection("", "sp").unwrap();
    db.load_collection(&handle).unwrap();

    // 第 1 块写入 > CHUNK_ROWS 行，避免后续写入与它尾合并。
    let n1 = CHUNK_ROWS + 1;
    db.insert(
        "",
        "sp",
        make_sparse_batch(
            (0..n1 as i64).collect(),
            vec![1; n1],
            vec![Some(vec![(1, 1.0)]); n1],
            false,
            vec![dyn_map(1, "a"); n1],
        ),
    )
    .unwrap();
    let req = sparse_req(vec![vec![(1, 1.0)]], 5, false);
    let tz = crate::timezone::TimezoneSource::none();

    // 首次检索建立缓存，第二次检索复用同一 Arc。
    let s1 = handle.read().read_snapshot();
    assert!(s1.chunks[0].data.sparse.get(2).is_none());
    s1.rank_sparse(&req, &comp, 2, "", &tz, 5).unwrap();
    let p1 = s1.chunks[0]
        .data
        .sparse
        .get(2)
        .expect("cached on first search");
    let s2 = handle.read().read_snapshot();
    s2.rank_sparse(&req, &comp, 2, "", &tz, 5).unwrap();
    let p2 = s2.chunks[0].data.sparse.get(2).unwrap();
    assert!(Arc::ptr_eq(&p1, &p2));

    // 新写入 2 行（与第 1 块不合并）→ 旧块缓存不变，新块构建缓存。
    db.insert(
        "",
        "sp",
        make_sparse_batch(
            vec![100_000, 100_001],
            vec![1, 1],
            vec![Some(vec![(2, 1.0)]), Some(vec![(2, 2.0)])],
            false,
            vec![dyn_map(1, "a"); 2],
        ),
    )
    .unwrap();
    assert_eq!(handle.read().chunks.len(), 2);
    let s3 = handle.read().read_snapshot();
    assert!(s3.chunks[1].data.sparse.get(2).is_none());
    s3.rank_sparse(&req, &comp, 2, "", &tz, 5).unwrap();
    assert!(Arc::ptr_eq(&p1, &s3.chunks[0].data.sparse.get(2).unwrap()));
    let p_tail = s3.chunks[1].data.sparse.get(2).expect("new block cached");

    // 再写 2 行触发与第 2 块的尾合并（2 + 2 <= CHUNK_ROWS）→ 产生新 ChunkData，缓存清空并在下次检索重建。
    db.insert(
        "",
        "sp",
        make_sparse_batch(
            vec![100_002, 100_003],
            vec![1, 1],
            vec![Some(vec![(2, 3.0)]), Some(vec![(2, 4.0)])],
            false,
            vec![dyn_map(1, "a"); 2],
        ),
    )
    .unwrap();
    assert_eq!(handle.read().chunks.len(), 2);
    let s4 = handle.read().read_snapshot();
    assert!(s4.chunks[1].data.sparse.get(2).is_none());
    s4.rank_sparse(&req, &comp, 2, "", &tz, 5).unwrap();
    let p_merged = s4.chunks[1].data.sparse.get(2).unwrap();
    assert!(!Arc::ptr_eq(&p_tail, &p_merged));

    // 交错作废：release / drop_index / create_index 递增 sparse_epoch 并清空缓存，
    // 在作废之前取得的旧快照随后执行检索时，不得把作废的倒排写回槽位。
    for action in ["release", "drop_index", "create_index"] {
        handle.write().release();
        db.load_collection(&handle).unwrap();
        let stale_snap = handle.read().read_snapshot();
        assert!(stale_snap.chunks[0].data.sparse.get(2).is_none());
        match action {
            "release" => {
                handle.write().release();
                db.load_collection(&handle).unwrap();
            }
            "drop_index" => {
                handle.write().release();
                db.drop_index("", "sp", "sp", "sp_idx").unwrap();
                db.create_index("", "sp", "sp", sparse_index_req("IP"))
                    .unwrap();
                db.load_collection(&handle).unwrap();
            }
            "create_index" => {
                // 在标量字段上建新索引同样递增 sparse_epoch 并清空缓存。
                db.create_index(
                    "",
                    "sp",
                    "tag",
                    IndexRequest {
                        index_type: "INVERTED".into(),
                        metric_type: None,
                        params: Map::new(),
                        search_params: Map::new(),
                    },
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        stale_snap.rank_sparse(&req, &comp, 2, "", &tz, 5).unwrap();
        assert!(
            stale_snap.chunks[0].data.sparse.get(2).is_none(),
            "stale postings must not publish after {action}"
        );
    }
    db.close();
}

/// 尾合并上限：
/// 1) 含稀疏字段时尾合并产生的读块不超过 `CHUNK_ROWS`，写入后与重开活跃 WAL 后都成立；
/// 2) 单次写入超过 `CHUNK_ROWS` 行仍保持单块（写入后与重开后都如此）；
/// 3) 不含稀疏字段的集合不受 `CHUNK_ROWS` 限制；
/// 4) flush 与分区 flush 的落盘 Parquet 文件逐字节不变。
#[test]
fn tail_merge_limit_for_sparse_and_flush_byte_identical() {
    let half = (CHUNK_ROWS / 2).max(1);

    // 1) 含稀疏字段（无稠密字段）：连写 3 批 half 行，前两批合并为 2*half <= CHUNK_ROWS，第三批不得并入。
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open_db(dir.path());
        db.create_collection("", "sp", sparse_schema(false))
            .unwrap();
        db.create_index("", "sp", "sp", sparse_index_req("IP"))
            .unwrap();
        let handle = db.collection("", "sp").unwrap();
        db.load_collection(&handle).unwrap();

        for b in 0..3 {
            let start = (b * half) as i64;
            let ids: Vec<i64> = (start..start + half as i64).collect();
            db.insert(
                "",
                "sp",
                make_sparse_batch(
                    ids,
                    vec![b as i64; half],
                    vec![Some(vec![(1, 1.0)]); half],
                    false,
                    vec![dyn_map(b as i64, "a"); half],
                ),
            )
            .unwrap();
        }
        let lengths: Vec<usize> = handle.read().chunks.values().map(|c| c.live.len).collect();
        assert_eq!(lengths, vec![2 * half, half]);
        assert!(lengths.iter().all(|&n| n <= CHUNK_ROWS));

        // 单次写入超过 CHUNK_ROWS 行仍保持单块。
        let over = CHUNK_ROWS + 3;
        let base = 1_000_000_i64;
        db.insert(
            "",
            "sp",
            make_sparse_batch(
                (base..base + over as i64).collect(),
                vec![9; over],
                vec![Some(vec![(2, 1.0)]); over],
                false,
                vec![dyn_map(9, "a"); over],
            ),
        )
        .unwrap();
        let lengths: Vec<usize> = handle.read().chunks.values().map(|c| c.live.len).collect();
        assert_eq!(lengths, vec![2 * half, half, over]);
        // 复制数据目录（不含 LOCK）模拟未 flush 的活跃 WAL 重开（`MemTable::merge_tail` → `from_recovered`）。
        fn copy_dir_without_lock(src: &std::path::Path, dst: &std::path::Path) {
            std::fs::create_dir_all(dst).unwrap();
            for entry in std::fs::read_dir(src).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() == "LOCK" {
                    continue;
                }
                let from = entry.path();
                let to = dst.join(entry.file_name());
                if from.is_dir() {
                    copy_dir_without_lock(&from, &to);
                } else {
                    std::fs::copy(&from, &to).unwrap();
                }
            }
        }
        let crashed_copy = tempfile::tempdir().unwrap();
        copy_dir_without_lock(dir.path(), crashed_copy.path());
        db.close();

        let reopened = open_db(crashed_copy.path());
        let handle = reopened.collection("", "sp").unwrap();
        let lengths: Vec<usize> = handle.read().chunks.values().map(|c| c.live.len).collect();
        assert_eq!(lengths, vec![2 * half, half, CHUNK_ROWS + 3]);
        reopened.close();
    }

    // 2) 不含稀疏字段的低维稠密集合（dim=2，尾合并上限 BLOCK_ELEMS / 2 = 524288 > CHUNK_ROWS）：
    //    同样连写 3 批 half 行，合并成单块 3*half > CHUNK_ROWS。
    let mut dense_id = FieldSchema::new("id", DataType::Int64);
    dense_id.is_primary = true;
    let mut vec_field = FieldSchema::new("vec", DataType::FloatVector);
    vec_field.dim = Some(2);
    let dense_schema = CollectionSchema {
        fields: vec![dense_id, vec_field],
        enable_dynamic_field: false,
        properties: Vec::new(),
        functions: Vec::new(),
    };
    let mut dense_col = Collection::new("dc", dense_schema).unwrap();
    for b in 0..3 {
        let start = (b * half) as i64;
        dense_col
            .insert(InsertBatch {
                columns: vec![
                    (
                        "id".into(),
                        InputValues::Int((start..start + half as i64).collect()),
                    ),
                    (
                        "vec".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0; half * 2],
                        },
                    ),
                ],
                num_rows: half,
            })
            .unwrap();
    }
    let sc_lengths: Vec<usize> = dense_col.chunks.values().map(|c| c.live.len).collect();
    assert_eq!(sc_lengths, vec![3 * half]);
    assert!(sc_lengths[0] > CHUNK_ROWS);

    // 3) flush 与分区 flush 的落盘 Parquet 文件逐字节不变。
    fn collect_parquet(
        root: &std::path::Path,
        base: &std::path::Path,
        out: &mut BTreeMap<String, Vec<u8>>,
    ) {
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_parquet(&path, base, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("parquet") {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }

    let run_flush_bytes = |batch_sizes: &[usize]| -> BTreeMap<String, Vec<u8>> {
        let d = tempfile::tempdir().unwrap();
        let db = open_db(d.path());
        db.create_collection("", "sp", sparse_schema(false))
            .unwrap();
        let mut cursor = 0_usize;
        for &sz in batch_sizes {
            let ids: Vec<i64> = (cursor..cursor + sz).map(|i| i as i64).collect();
            let tags: Vec<i64> = ids.iter().map(|i| i % 7).collect();
            let vecs: Vec<Option<Vec<(u32, f32)>>> = ids
                .iter()
                .map(|i| Some(vec![((i % 13) as u32, (*i % 5 + 1) as f32)]))
                .collect();
            let dyns: Vec<Map<String, Value>> = ids.iter().map(|i| dyn_map(*i, "a")).collect();
            db.insert("", "sp", make_sparse_batch(ids, tags, vecs, false, dyns))
                .unwrap();
            cursor += sz;
        }
        db.flush_collection("", "sp").unwrap();
        let mut files = BTreeMap::new();
        collect_parquet(d.path(), d.path(), &mut files);
        db.close();
        files
    };

    let total = CHUNK_ROWS + 5;
    let a = run_flush_bytes(&[total]);
    let b = run_flush_bytes(&[half, half, total - 2 * half]);
    assert!(!a.is_empty());
    assert_eq!(a, b);

    let run_part_flush_bytes = |split: usize| -> BTreeMap<String, Vec<u8>> {
        let d = tempfile::tempdir().unwrap();
        let db = open_db(d.path());
        db.create_collection("", "sp", sparse_schema(false))
            .unwrap();
        db.create_partition("", "sp", "p1").unwrap();
        let insert_range = |range: std::ops::Range<usize>, part: &str| {
            let ids: Vec<i64> = range.map(|i| i as i64).collect();
            let tags = ids.clone();
            let vecs: Vec<_> = ids
                .iter()
                .map(|i| Some(vec![((i % 11) as u32, 1.0)]))
                .collect();
            let dyns: Vec<_> = ids.iter().map(|i| dyn_map(*i, "a")).collect();
            db.insert_partition_with_pk_type(
                "",
                "sp",
                make_sparse_batch(ids, tags, vecs, false, dyns),
                part,
            )
            .unwrap();
        };
        insert_range(0..split, "_default");
        insert_range(split..total, "_default");
        insert_range(total..total + split, "p1");
        insert_range(total + split..2 * total, "p1");
        db.flush_collection("", "sp").unwrap();
        let mut files = BTreeMap::new();
        collect_parquet(d.path(), d.path(), &mut files);
        db.close();
        files
    };
    let pa = run_part_flush_bytes(half);
    let pb = run_part_flush_bytes(1);
    assert_eq!(pa.len(), 2);
    assert_eq!(pa, pb);

    // 4) tail_merge_limit 直接覆盖无稠密、高维稠密、超大维度与无稀疏四种情形。
    assert_eq!(tail_merge_limit(&sparse_schema(false)), CHUNK_ROWS);
    let make_mixed = |dim: i64| {
        let mut s = sparse_schema(false);
        let mut v = FieldSchema::new("vec", DataType::FloatVector);
        v.dim = Some(dim);
        s.fields.push(v);
        s
    };
    assert_eq!(
        tail_merge_limit(&make_mixed(256)),
        (BLOCK_ELEMS / 256).min(CHUNK_ROWS)
    );
    assert_eq!(tail_merge_limit(&make_mixed((BLOCK_ELEMS * 2) as i64)), 1);
    let mut dense_only_id = FieldSchema::new("id", DataType::Int64);
    dense_only_id.is_primary = true;
    let mut dense_only_vec = FieldSchema::new("vec", DataType::FloatVector);
    dense_only_vec.dim = Some(2);
    let dense_only = CollectionSchema {
        fields: vec![dense_only_id, dense_only_vec],
        enable_dynamic_field: false,
        properties: Vec::new(),
        functions: Vec::new(),
    };
    assert_eq!(tail_merge_limit(&dense_only), BLOCK_ELEMS / 2);
}

/// 0048 第 2 步：逐行过滤分段并行、并发准入与 serial_filter 计数、多段同时出错报出位次最小行。
#[test]
fn parallel_row_filter_segments_admission_and_error_order() {
    let comp = compute(4);
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path());
    db.create_collection("", "sp", sparse_schema(false))
        .unwrap();
    db.create_index("", "sp", "sp", sparse_index_req("IP"))
        .unwrap();
    let handle = db.collection("", "sp").unwrap();
    db.load_collection(&handle).unwrap();

    // 构造多块 MemTable（chunk 0 > CHUNK_ROWS，chunk 1 > CHUNK_ROWS，chunk 2 覆写早期主键以持有最小位次）。
    let n1 = CHUNK_ROWS + 4;
    let ids1: Vec<i64> = (1..=n1 as i64).collect();
    let tags1: Vec<i64> = ids1.iter().map(|i| i % 5).collect();
    let vecs1: Vec<_> = ids1
        .iter()
        .map(|i| Some(vec![((i % 7) as u32, (i % 4 + 1) as f32)]))
        .collect();
    let dyns1: Vec<_> = ids1
        .iter()
        .map(|i| dyn_map(i % 10, if i % 2 == 0 { "a" } else { "b" }))
        .collect();
    db.insert(
        "",
        "sp",
        make_sparse_batch(ids1, tags1, vecs1, false, dyns1),
    )
    .unwrap();

    let n2 = CHUNK_ROWS + 3;
    let ids2: Vec<i64> = (100_000..100_000 + n2 as i64).collect();
    let tags2: Vec<i64> = ids2.iter().map(|i| i % 5).collect();
    let vecs2: Vec<_> = ids2
        .iter()
        .map(|i| Some(vec![((i % 7) as u32, (i % 3 + 1) as f32)]))
        .collect();
    let dyns2: Vec<_> = ids2
        .iter()
        .map(|i| dyn_map(i % 10, if i % 2 == 0 { "a" } else { "b" }))
        .collect();
    db.insert(
        "",
        "sp",
        make_sparse_batch(ids2, tags2, vecs2, false, dyns2),
    )
    .unwrap();

    // 删除一部分行，并插入第 3 块覆盖 id=1（最小 order）与新增若干行。
    db.delete("", "sp", &[Pk::Int64(3), Pk::Int64(100_002)])
        .unwrap();
    db.insert(
        "",
        "sp",
        make_sparse_batch(
            vec![1, 200_001, 200_002, 200_003],
            vec![4, 2, 3, 4],
            vec![
                Some(vec![(0, 9.0), (1, 1.0)]),
                Some(vec![(1, 2.0)]),
                Some(vec![(2, 3.0)]),
                Some(vec![(0, 4.0)]),
            ],
            false,
            vec![
                dyn_map(4, "a"),
                dyn_map(2, "b"),
                dyn_map(3, "a"),
                dyn_map(4, "a"),
            ],
        ),
    )
    .unwrap();
    assert_eq!(handle.read().chunks.len(), 3);

    let snap = handle.read().read_snapshot();
    let req = sparse_req(vec![vec![(0, 1.0), (1, 0.5), (2, 2.0)]], 15, false);
    let tz = crate::timezone::TimezoneSource::none();

    // 1) 不同段长（块内小段、中等跨块段、大于单块的跨块段）并行过滤与原路线逐位一致，
    //    且名额持有到结束、并行采用不计入串行计数。
    let total_live: usize = snap.chunks.iter().map(|c| c.live.count_live()).sum();
    let mut seen_seg_rows = Vec::new();
    for (python_segments_per_thread, min_python_rows) in [
        (8, 1),
        (2, 1),
        (1, (CHUNK_ROWS + 1).min(total_live / 2).max(1)),
    ] {
        let grain = FilterGrain {
            leaves_per_thread: 2,
            min_leaf_rows: 1,
            min_rows: 1,
            min_leaves: 2,
            batch_rows: 1 << 20,
            max_requests: 1,
            python_segments_per_thread,
            min_python_rows,
        };
        let seg_rows = grain.python_rows(total_live, comp.threads()).max(1);
        assert!(total_live.div_ceil(seg_rows) >= grain.min_leaves);
        seen_seg_rows.push(seg_rows);
        ADMISSION_HELD_AT_END.with(|h| h.set(false));
        SERIAL_COUNTED.with(|n| n.set(None));
        snap.rank_sparse_impl(
            &req,
            &comp,
            2,
            "tag >= 2 and ds == 'a'",
            &tz,
            15,
            grain,
            false,
        )
        .unwrap();
        assert!(
            ADMISSION_HELD_AT_END.with(|h| h.get()),
            "parallel admission must be held until completion (seg_rows={seg_rows})"
        );
        assert_eq!(
            SERIAL_COUNTED.with(|n| n.get()),
            None,
            "adopted parallel filter must not increment serial_filters"
        );
        assert_rank_matches_fallback_with_grain(
            &snap,
            &req,
            &comp,
            2,
            "tag >= 2 and ds == 'a'",
            15,
            grain,
        );
    }
    seen_seg_rows.sort_unstable();
    seen_seg_rows.dedup();
    assert_eq!(seen_seg_rows.len(), 3, "three distinct segment sizes");

    // 2) 不足门槛（min_rows 很大）或取不到并行名额时，走串行并计入 Compute::serial_filter。
    let high_threshold = FilterGrain {
        min_rows: usize::MAX,
        ..FilterGrain::SERVICE
    };
    SERIAL_COUNTED.with(|n| n.set(None));
    snap.rank_sparse_impl(&req, &comp, 2, "tag >= 2", &tz, 15, high_threshold, false)
        .unwrap();
    assert_eq!(SERIAL_COUNTED.with(|n| n.get()), Some(1));
    assert_eq!(comp.serial_filter_count(), 0);
    assert_rank_matches_fallback_with_grain(&snap, &req, &comp, 2, "tag >= 2", 15, high_threshold);

    let parallel_grain = FilterGrain {
        leaves_per_thread: 2,
        min_leaf_rows: 1,
        min_rows: 1,
        min_leaves: 2,
        batch_rows: 1 << 20,
        max_requests: 1,
        python_segments_per_thread: 8,
        min_python_rows: 2,
    };
    {
        let _occupied = comp.admit_filter(1).expect("acquire admission slot");
        SERIAL_COUNTED.with(|n| n.set(None));
        ADMISSION_HELD_AT_END.with(|h| h.set(false));
        snap.rank_sparse_impl(
            &req,
            &comp,
            2,
            "tag >= 2 and ds == 'a'",
            &tz,
            15,
            parallel_grain,
            false,
        )
        .unwrap();
        assert_eq!(SERIAL_COUNTED.with(|n| n.get()), Some(1));
        assert!(!ADMISSION_HELD_AT_END.with(|h| h.get()));
        assert_rank_matches_fallback_with_grain(
            &snap,
            &req,
            &comp,
            2,
            "tag >= 2 and ds == 'a'",
            15,
            parallel_grain,
        );
    }
    assert_eq!(comp.serial_filter_count(), 0);
    assert!(comp.admit_filter(1).is_some());

    // 3) 多段同时出错时报出 row_order 最小的那一行，且回退原路线时计入 serial_filter 并归还名额。
    let mut err_snap = handle.read().read_snapshot();
    for (target_id, val) in [
        (2_i64, Value::Array(vec![Value::from(1)])),
        (100_000_i64, Value::Array(vec![Value::from(1)])),
        (1_i64, {
            let mut m = Map::new();
            m.insert("a".into(), Value::from(1));
            Value::Object(m)
        }),
    ] {
        let (ci, ri) = err_snap
            .chunks
            .iter()
            .enumerate()
            .find_map(|(ci, c)| {
                c.live
                    .live_rows()
                    .find(|&r| pk_at(&c.columns[0], r) == Pk::Int64(target_id))
                    .map(|r| (ci, r))
            })
            .unwrap();
        if let Some(meta) = Arc::make_mut(&mut Arc::make_mut(&mut err_snap.chunks[ci].data).decoded)
            .meta
            .as_mut()
        {
            meta[ri].insert("dk".into(), val);
        }
    }
    SERIAL_COUNTED.with(|n| n.set(None));
    let err = err_snap
        .rank_sparse_impl(
            &req,
            &comp,
            2,
            "dk in [1, 2]",
            &tz,
            15,
            parallel_grain,
            false,
        )
        .err()
        .expect("multi-segment filter error must propagate");
    assert!(
        err.to_string().contains("unhashable type: 'dict'"),
        "expected smallest row_order error ('dict') from last chunk, got: {err}"
    );
    assert_eq!(
        SERIAL_COUNTED.with(|n| n.get()),
        Some(1),
        "fallback serial re-evaluation must count as serial_filter"
    );
    assert_eq!(comp.serial_filter_count(), 0);
    assert!(comp.admit_filter(1).is_some());
    assert_rank_matches_fallback_with_grain(
        &err_snap,
        &req,
        &comp,
        2,
        "dk in [1, 2]",
        15,
        parallel_grain,
    );

    // 4) BM25 多块场景在默认构建下同样走分段并行过滤：部分命中、全空与多段出错回退。
    db.create_collection("", "bm_par", bm25_schema()).unwrap();
    db.create_index("", "bm_par", "sp", sparse_index_req("BM25"))
        .unwrap();
    let bm_handle = db.collection("", "bm_par").unwrap();
    db.load_collection(&bm_handle).unwrap();
    let bm_n1 = CHUNK_ROWS + 3;
    db.insert(
        "",
        "bm_par",
        make_bm25_batch(
            (1..=bm_n1 as i64).collect(),
            (1..=bm_n1 as i64).map(|i| i % 4).collect(),
            (1..=bm_n1 as i64)
                .map(|i| {
                    if i % 3 == 0 {
                        "rust sparse cache".into()
                    } else {
                        "milvus bm25 search".into()
                    }
                })
                .collect(),
            (1..=bm_n1 as i64).map(|i| dyn_map(i % 5, "a")).collect(),
        ),
    )
    .unwrap();
    db.insert(
        "",
        "bm_par",
        make_bm25_batch(
            vec![1, 500_000, 500_001],
            vec![2, 2, 3],
            vec![
                "rust milvus cache".into(),
                "bm25 sparse".into(),
                "search rust".into(),
            ],
            vec![dyn_map(2, "a"), dyn_map(3, "a"), dyn_map(4, "b")],
        ),
    )
    .unwrap();
    let bm_snap = bm_handle.read().read_snapshot();
    let b_req = bm25_req(vec!["rust cache".into(), "bm25 search".into()], 10, false);
    for expr in ["tag == 2 and ds == 'a'", "tag == 999"] {
        ADMISSION_HELD_AT_END.with(|h| h.set(false));
        assert_rank_matches_fallback_with_grain(
            &bm_snap,
            &b_req,
            &comp,
            3,
            expr,
            10,
            parallel_grain,
        );
        assert!(ADMISSION_HELD_AT_END.with(|h| h.get()));
    }
    let mut bm_err_snap = bm_handle.read().read_snapshot();
    for (target_id, val) in [
        (2_i64, Value::Array(vec![Value::from(1)])),
        (1_i64, {
            let mut m = Map::new();
            m.insert("k".into(), Value::from(1));
            Value::Object(m)
        }),
    ] {
        let (ci, ri) = bm_err_snap
            .chunks
            .iter()
            .enumerate()
            .find_map(|(ci, c)| {
                c.live
                    .live_rows()
                    .find(|&r| pk_at(&c.columns[0], r) == Pk::Int64(target_id))
                    .map(|r| (ci, r))
            })
            .unwrap();
        if let Some(meta) =
            Arc::make_mut(&mut Arc::make_mut(&mut bm_err_snap.chunks[ci].data).decoded)
                .meta
                .as_mut()
        {
            meta[ri].insert("dk".into(), val);
        }
    }
    let bm_err = bm_err_snap
        .rank_sparse_impl(
            &b_req,
            &comp,
            3,
            "dk in [1, 2]",
            &tz,
            10,
            parallel_grain,
            false,
        )
        .err()
        .expect("BM25 multi-segment filter error must propagate");
    assert!(bm_err.to_string().contains("unhashable type: 'dict'"));
    assert_rank_matches_fallback_with_grain(
        &bm_err_snap,
        &b_req,
        &comp,
        3,
        "dk in [1, 2]",
        10,
        parallel_grain,
    );

    // 5) 并发多个带过滤检索请求在 max_requests = 1 下全部与原路线逐位一致且无名额/计数泄漏。
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                assert_rank_matches_fallback_with_grain(
                    &snap,
                    &req,
                    &comp,
                    2,
                    "tag >= 2 and ds == 'a'",
                    15,
                    parallel_grain,
                );
            });
        }
    });
    assert_eq!(comp.serial_filter_count(), 0);
    assert!(comp.admit_filter(1).is_some());
    db.close();
}

/// 0050 支柱 4：未 flush MemTable 的列式 `RecordFilter` 快路径与无缝回落 Python 时的守卫释放验证。
/// 覆盖：
/// 1) `PythonEquiv` 标量过滤（并行与串行粒度）与 `build_memtable_fallback` 逐位一致；
/// 2) `Int64 > 2^53` 与浮点比较、可空 `In` 含 null 块在列式快路径返回 `None` 后，先释放 `_admission`/`_serial`
///    守卫再无缝落回 Python 下半段（不触发 `build_memtable_fallback`），断言并行下半段拿到唯一准入名额
///    （`ADMISSION_HELD_AT_END == true`、`SERIAL_COUNTED == None`）、串行下半段 `SERIAL_COUNTED == Some(1)`（非 2）、
///    结束后 `serial_filter_count() == 0` 且 `admit_filter(1).is_some()`。
#[test]
fn memtable_columnar_record_filter_and_fallback_guard_release() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_db(dir.path());
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut ni = FieldSchema::new("ni", DataType::Int64);
    ni.nullable = true;
    let mut txt = FieldSchema::new("txt", DataType::VarChar);
    txt.max_length = Some(65535);
    txt.enable_analyzer = true;
    let mut sp = FieldSchema::new("sp", DataType::SparseFloatVector);
    sp.is_function_output = true;
    let schema = CollectionSchema {
        functions: vec![Function {
            name: "bm".into(),
            function_type: FUNCTION_BM25,
            input_field_names: vec!["txt".into()],
            output_field_names: vec!["sp".into()],
            params: Map::new(),
        }],
        fields: vec![id, FieldSchema::new("tag", DataType::Int64), ni, txt, sp],
        enable_dynamic_field: false,
        properties: Vec::new(),
    };
    db.create_collection("", "bm_col", schema.clone()).unwrap();
    db.create_index("", "bm_col", "sp", sparse_index_req("BM25"))
        .unwrap();
    let handle = db.collection("", "bm_col").unwrap();
    db.load_collection(&handle).unwrap();

    // 写入 2 个独立 MemTable 块（第 1 块 CHUNK_ROWS + 2 行，第 2 块 16 行含 `tag = 2^54` 与 `ni = NULL`）。
    let n1 = CHUNK_ROWS + 2;
    db.insert(
        "",
        "bm_col",
        InsertBatch {
            num_rows: n1,
            columns: vec![
                ("id".into(), InputValues::Int((1..=n1 as i64).collect())),
                (
                    "tag".into(),
                    InputValues::Int((0..n1 as i64).map(|i| i % 20).collect()),
                ),
                (
                    "ni".into(),
                    InputValues::Int((0..n1 as i64).map(|i| i % 5).collect()),
                ),
                (
                    "txt".into(),
                    InputValues::Str(
                        (0..n1)
                            .map(|i| {
                                if i % 3 == 0 {
                                    "rust columnar filter".into()
                                } else {
                                    "milvus sparse search".into()
                                }
                            })
                            .collect(),
                    ),
                ),
            ],
        },
    )
    .unwrap();
    let n2 = 16_usize;
    db.insert(
        "",
        "bm_col",
        InsertBatch {
            num_rows: n2,
            columns: vec![
                (
                    "id".into(),
                    InputValues::Int((100_000..100_000 + n2 as i64).collect()),
                ),
                (
                    "tag".into(),
                    InputValues::Int(
                        (0..n2)
                            .map(|i| if i == 3 { 1_i64 << 54 } else { (i % 10) as i64 })
                            .collect(),
                    ),
                ),
                (
                    "ni".into(),
                    InputValues::Nullable {
                        values: Box::new(InputValues::Int((0..n2 as i64).map(|i| i % 5).collect())),
                        validity: crate::data::Validity::from_bools(
                            &(0..n2).map(|i| i != 4).collect::<Vec<_>>(),
                        ),
                    },
                ),
                (
                    "txt".into(),
                    InputValues::Str(vec!["rust sparse search".into(); n2]),
                ),
            ],
        },
    )
    .unwrap();

    let snap = handle.read().read_snapshot();
    assert_eq!(snap.chunks.len(), 2);
    let comp = compute(2);
    let tz = crate::timezone::TimezoneSource::none();
    let req = bm25_req(
        vec!["rust filter".into(), "sparse search".into()],
        10,
        false,
    );
    let par_grain = FilterGrain {
        min_rows: 1,
        min_leaves: 2,
        min_leaf_rows: 1,
        min_python_rows: 1,
        leaves_per_thread: 4,
        python_segments_per_thread: 4,
        batch_rows: usize::MAX,
        max_requests: 1,
    };
    let ser_grain = FilterGrain {
        min_rows: usize::MAX,
        ..par_grain
    };

    // 1) 列式快路径直接成功（并行 & 串行）。
    for expr in ["tag < 5", "tag in [1, 3, 5]", "ni is null or tag == 2"] {
        ADMISSION_HELD_AT_END.with(|h| h.set(false));
        SERIAL_COUNTED.with(|n| n.set(None));
        let _ = snap
            .rank_sparse_impl(&req, &comp, 4, expr, &tz, 10, par_grain, false)
            .unwrap();
        assert!(ADMISSION_HELD_AT_END.with(|h| h.get()), "{expr}");
        assert_eq!(SERIAL_COUNTED.with(|n| n.get()), None, "{expr}");
        assert_eq!(comp.serial_filter_count(), 0);

        ADMISSION_HELD_AT_END.with(|h| h.set(false));
        SERIAL_COUNTED.with(|n| n.set(None));
        let _ = snap
            .rank_sparse_impl(&req, &comp, 4, expr, &tz, 10, ser_grain, false)
            .unwrap();
        assert_eq!(SERIAL_COUNTED.with(|n| n.get()), Some(1), "{expr}");
        assert_eq!(comp.serial_filter_count(), 0);

        assert_rank_matches_fallback_with_grain(&snap, &req, &comp, 4, expr, 10, par_grain);
        assert_rank_matches_fallback_with_grain(&snap, &req, &comp, 4, expr, 10, ser_grain);
    }

    // 2) 列式快路径在块 1 返回 `None`（`tag = 2^54` vs `1.5`；可空 `ni not in [1]` 含 null）→
    //    必须先释放列式守卫再落回 Python 下半段，返回 `true`（不触发 `build_memtable_fallback`）。
    let mem_active = vec![0_usize, 1];
    for expr in ["tag > 1.5", "ni not in [1]"] {
        let parsed = crate::filter::ParsedFilter::parse_with(expr, &tz).unwrap();
        let rf = crate::filter::RecordFilter::compile(&parsed, &schema)
            .unwrap()
            .unwrap();
        assert!(rf.supports_columnar(), "{expr}");
        assert!(
            rf.evaluate_chunk(&snap.chunks[1].columns, &snap.chunks[1].live)
                .is_none(),
            "chunk 1 must reject columnar for {expr}"
        );

        // 并行：列式快路径失败前释放 `_admission`，Python 下半段成功拿到唯一 `max_requests = 1` 名额，且无残留 `SERIAL_COUNTED`。
        let mut par_chunks = snap.chunks.clone();
        ADMISSION_HELD_AT_END.with(|h| h.set(false));
        SERIAL_COUNTED.with(|n| n.set(None));
        assert!(
            filter_memtable_blocks(&mut par_chunks, &mem_active, &rf, &comp, par_grain),
            "parallel fallback must adopt Python half without triggering build_memtable_fallback: {expr}"
        );
        assert!(ADMISSION_HELD_AT_END.with(|h| h.get()), "{expr}");
        assert_eq!(SERIAL_COUNTED.with(|n| n.get()), None, "{expr}");
        assert_eq!(comp.serial_filter_count(), 0);
        assert!(comp.admit_filter(1).is_some());

        // 串行：列式快路径失败前释放 `_serial`，Python 下半段计入 `SERIAL_COUNTED == Some(1)`（绝不为 2！）。
        let mut ser_chunks = snap.chunks.clone();
        ADMISSION_HELD_AT_END.with(|h| h.set(false));
        SERIAL_COUNTED.with(|n| n.set(None));
        assert!(
            filter_memtable_blocks(&mut ser_chunks, &mem_active, &rf, &comp, ser_grain),
            "serial fallback must adopt Python half: {expr}"
        );
        assert_eq!(SERIAL_COUNTED.with(|n| n.get()), Some(1), "{expr}");
        assert_eq!(comp.serial_filter_count(), 0);

        // 端到端对拍 `build_memtable_fallback`。
        assert_rank_matches_fallback_with_grain(&snap, &req, &comp, 4, expr, 10, par_grain);
        assert_rank_matches_fallback_with_grain(&snap, &req, &comp, 4, expr, 10, ser_grain);
    }
    db.close();
}
