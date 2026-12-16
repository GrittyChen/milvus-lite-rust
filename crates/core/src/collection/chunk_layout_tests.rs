//! 已提交块按 [`CHUNK_ROWS`] 切分（0047）：切片解码与整批解码逐项相同；flush、分区 flush、compaction 与
//! 重开之后，块的布局满足不变量 1–3，主键引用都指向主键相同的存活行。

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::data::{InputValues, InsertBatch, Validity};
use crate::db::Db;
use crate::{Compute, DataDir};

fn field(name: &str, data_type: DataType, nullable: bool) -> FieldSchema {
    FieldSchema {
        nullable,
        ..FieldSchema::new(name, data_type)
    }
}

/// 覆盖全部列类型：可空标量、JSON、两种元素的 ARRAY、TIMESTAMPTZ、GEOMETRY、可空稀疏、
/// 两个稠密向量（其一可空，范数按行交错两列）与动态字段。
fn every_type_schema() -> CollectionSchema {
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut v = FieldSchema::new("v", DataType::FloatVector);
    v.dim = Some(2);
    let mut w = field("w", DataType::FloatVector, true);
    w.dim = Some(3);
    let mut s = field("s", DataType::VarChar, true);
    s.max_length = Some(32);
    let mut arr = field("arr", DataType::Array, true);
    arr.element_type = Some(DataType::Int64);
    arr.max_capacity = Some(4);
    let mut arrs = field("arrs", DataType::Array, true);
    arrs.element_type = Some(DataType::VarChar);
    arrs.max_capacity = Some(4);
    arrs.max_length = Some(8);
    CollectionSchema {
        functions: Vec::new(),
        fields: vec![
            id,
            v,
            w,
            field("b", DataType::Bool, true),
            field("i8", DataType::Int8, true),
            field("i16", DataType::Int16, true),
            field("i32", DataType::Int32, true),
            field("i64", DataType::Int64, true),
            field("f", DataType::Float, true),
            field("d", DataType::Double, true),
            s,
            field("j", DataType::Json, true),
            arr,
            arrs,
            field("ts", DataType::Timestamptz, true),
            field("geo", DataType::Geometry, true),
            field("sp", DataType::SparseFloatVector, true),
        ],
        enable_dynamic_field: true,
        properties: Vec::new(),
    }
}

fn nullable(values: InputValues, valid: &[bool]) -> InputValues {
    InputValues::Nullable {
        values: Box::new(values),
        validity: Validity::from_bools(valid),
    }
}

fn every_type_batch(ids: std::ops::Range<i64>) -> InsertBatch {
    let ids: Vec<i64> = ids.collect();
    let n = ids.len();
    let valid = |k: i64| ids.iter().map(|i| i % k != 0).collect::<Vec<_>>();
    let ints = |f: fn(i64) -> i64| InputValues::Int(ids.iter().map(|&i| f(i)).collect());
    let columns = vec![
        ("id".to_owned(), InputValues::Int(ids.clone())),
        (
            "v".to_owned(),
            InputValues::FloatVector {
                dim: 2,
                values: ids.iter().flat_map(|&i| [i as f32, 1.0]).collect(),
            },
        ),
        (
            "w".to_owned(),
            nullable(
                InputValues::FloatVector {
                    dim: 3,
                    values: ids.iter().flat_map(|&i| [1.0, i as f32, 2.0]).collect(),
                },
                &valid(3),
            ),
        ),
        (
            "b".to_owned(),
            nullable(
                InputValues::Bool(ids.iter().map(|i| i % 2 == 0).collect()),
                &valid(5),
            ),
        ),
        ("i8".to_owned(), nullable(ints(|i| i % 100), &valid(7))),
        ("i16".to_owned(), nullable(ints(|i| i % 1000), &valid(4))),
        ("i32".to_owned(), nullable(ints(|i| i * 3), &valid(6))),
        ("i64".to_owned(), nullable(ints(|i| i * 1000), &valid(9))),
        (
            "f".to_owned(),
            nullable(
                InputValues::Float(ids.iter().map(|&i| i as f64 + 0.5).collect()),
                &valid(8),
            ),
        ),
        (
            "d".to_owned(),
            nullable(
                InputValues::Float(ids.iter().map(|&i| i as f64 / 3.0).collect()),
                &valid(10),
            ),
        ),
        (
            "s".to_owned(),
            nullable(
                InputValues::Str(ids.iter().map(|i| format!("s{i}")).collect()),
                &valid(11),
            ),
        ),
        (
            "j".to_owned(),
            nullable(
                InputValues::Json(
                    ids.iter()
                        .map(|i| format!(r#"{{"k": {i}, "a": [{i}, "x"]}}"#).into_bytes())
                        .collect(),
                ),
                &valid(12),
            ),
        ),
        (
            "arr".to_owned(),
            InputValues::Array(
                ids.iter()
                    .map(|&i| (i % 13 != 0).then(|| InputValues::Int((0..i % 4).collect())))
                    .collect(),
            ),
        ),
        (
            "arrs".to_owned(),
            InputValues::Array(
                ids.iter()
                    .map(|&i| {
                        (i % 14 != 0).then(|| {
                            InputValues::Str((0..i % 3).map(|k| format!("e{k}")).collect())
                        })
                    })
                    .collect(),
            ),
        ),
        (
            "ts".to_owned(),
            nullable(ints(|i| 1_700_000_000_000_000 + i), &valid(15)),
        ),
        (
            "geo".to_owned(),
            nullable(
                InputValues::Str(ids.iter().map(|i| format!("POINT({i} 1)")).collect()),
                &valid(16),
            ),
        ),
        (
            "sp".to_owned(),
            nullable(
                InputValues::SparseFloatVector(
                    ids.iter()
                        .map(|&i| vec![((i % 50) as u32, 1.0), (100, i as f32)])
                        .collect(),
                ),
                &valid(17),
            ),
        ),
        (
            "$meta".to_owned(),
            InputValues::Json(
                ids.iter()
                    .map(|i| {
                        json!({"dyn": i, "tag": format!("t{}", i % 5)})
                            .to_string()
                            .into_bytes()
                    })
                    .collect(),
            ),
        ),
    ];
    InsertBatch {
        num_rows: n,
        columns,
    }
}

/// 切片解码与整批解码逐项相同：列（含有效位、ARRAY 偏移、稀疏字节与 JSON 文本）、`_seq`、动态字段与范数。
#[test]
fn pieces_decode_like_the_whole_batch() {
    let schema = every_type_schema();
    let mut collection = Collection::new("c", schema.clone()).unwrap();
    collection.insert(every_type_batch(0..37)).unwrap();
    let chunks: Vec<_> = collection.chunks.values().collect();
    assert_eq!(chunks.len(), 1);
    let chunk = chunks[0];
    let schema = collection.schema().clone();
    let batch = crate::storage::arrow_data::data_batch(
        &schema,
        &chunk.seqs,
        &chunk.columns,
        chunk.meta.as_deref(),
    )
    .unwrap();
    let whole = crate::storage::arrow_data::decode_data_batch(&schema, &batch).unwrap();
    let whole_norms = flat::row_norms(&whole.columns);
    assert_eq!(whole_norms.len(), 37 * 2);
    for rows in [1, 2, 5, 8, 36, 37, 64] {
        let pieces = decode_slices(&schema, &batch, rows).unwrap();
        assert_eq!(pieces.len(), 37_usize.div_ceil(rows), "{rows}");
        let mut columns: Vec<_> = schema.fields.iter().map(ColumnData::empty).collect();
        let mut seqs = Vec::new();
        let mut meta = Vec::new();
        let mut norms = Vec::new();
        for (index, piece) in pieces.iter().enumerate() {
            let expected = if index + 1 < pieces.len() {
                rows
            } else {
                37 - rows * index
            };
            assert_eq!(piece.rows(), expected, "{rows}");
            for (dst, src) in columns.iter_mut().zip(&piece.data.columns) {
                dst.append_column(src);
            }
            seqs.extend_from_slice(&piece.data.seqs);
            meta.extend_from_slice(piece.data.meta.as_ref().unwrap());
            norms.extend_from_slice(&piece.norms);
        }
        assert_eq!(columns, whole.columns, "{rows}");
        assert_eq!(seqs, whole.seqs, "{rows}");
        assert_eq!(&meta, whole.meta.as_ref().unwrap(), "{rows}");
        assert_eq!(norms, whole_norms, "{rows}");
    }
    // 空批也产生一片，由发布校验拒绝。
    let empty = decode_pieces(&schema, &batch.slice(0, 0)).unwrap();
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0].rows(), 0);
    assert!(piece_rows(&empty).is_err());
}

#[test]
fn piece_rows_enforce_the_block_size() {
    let schema = every_type_schema();
    let mut collection = Collection::new("c", schema.clone()).unwrap();
    let total = CHUNK_ROWS * 2 + 3;
    collection
        .insert(every_type_batch(0..total as i64))
        .unwrap();
    let chunk = collection.chunks.values().next().unwrap();
    let schema = collection.schema().clone();
    let batch = crate::storage::arrow_data::data_batch(
        &schema,
        &chunk.seqs,
        &chunk.columns,
        chunk.meta.as_deref(),
    )
    .unwrap();
    let pieces = decode_pieces(&schema, &batch).unwrap();
    assert_eq!(
        pieces.iter().map(Piece::rows).collect::<Vec<_>>(),
        [CHUNK_ROWS, CHUNK_ROWS, 3]
    );
    assert_eq!(piece_rows(&pieces).unwrap(), total);
    assert_eq!(piece_of(CHUNK_ROWS + 1), (1, 1));
    // 非末片不足一块、末片超过一块、范数缺失都拒绝。
    let short = decode_slices(&schema, &batch, CHUNK_ROWS - 1).unwrap();
    assert!(piece_rows(&short).is_err());
    let long = decode_slices(&schema, &batch, CHUNK_ROWS + 1).unwrap();
    assert!(piece_rows(&long).is_err());
    let mut pieces = pieces;
    let norms = pieces[2].norms.clone();
    pieces[2].norms = norms.slice(0..norms.len() - 1);
    assert!(piece_rows(&pieces).is_err());
    pieces[2].norms = norms;
    assert!(piece_rows(&pieces).is_ok());
    // 没有换上视图的向量占位列拒绝。
    for column in &mut pieces[2].data.columns {
        if let ColumnData::FloatVector { values, .. } = column.values_mut() {
            *values = FloatBuf::default();
            break;
        }
    }
    assert!(piece_rows(&pieces).is_err());
}

impl Collection {
    /// 0047 的布局不变量与主键引用（测试专用）：已提交块（代号 0）不超过 [`CHUNK_ROWS`] 行；同源已提交块按
    /// 块 ID 顺序首尾相接、从 0 开始，除最后一块外都恰为 [`CHUNK_ROWS`] 行，每个向量字段与范数都落在源的
    /// 同一个连续缓冲区上（[`source_view`]）；每个主键引用指向主键相同、位次相同的存活行，存活行都有引用。
    pub(super) fn check_layout(&self) {
        let mut sources: BTreeMap<SourceId, Vec<(usize, &Chunk)>> = BTreeMap::new();
        for (&id, chunk) in &self.chunks {
            assert_eq!(chunk.seqs.len(), chunk.live.len);
            assert_eq!(chunk.orders.len(), chunk.live.len);
            assert_eq!(
                chunk.norms.len(),
                chunk.live.len * self.schema.vector_count()
            );
            if chunk.generation == 0 {
                sources.entry(chunk.source).or_default().push((id, chunk));
            }
        }
        for (source, chunks) in &sources {
            let mut start = 0;
            for (index, (_, chunk)) in chunks.iter().enumerate() {
                assert_eq!(chunk.row_start, start, "{source:?}");
                assert!(chunk.live.len > 0 && chunk.live.len <= CHUNK_ROWS);
                if index + 1 < chunks.len() {
                    assert_eq!(chunk.live.len, CHUNK_ROWS, "{source:?}");
                }
                start += chunk.live.len;
            }
            for (pos, field) in self.schema.fields.iter().enumerate() {
                if field.data_type == DataType::FloatVector {
                    let view = source_view(
                        chunks.iter().map(|(_, c)| (c.row_start, &*c.data)),
                        pos,
                        self.schema.vector_count(),
                    )
                    .unwrap_or_else(|| panic!("{source:?} {}", field.name));
                    assert_eq!(view.values.len(), start * view.dim);
                }
            }
        }
        let mut live = 0;
        for (&id, chunk) in &self.chunks {
            for row in chunk.live.live_rows() {
                live += 1;
                let pk = pk_at(&chunk.columns[self.pk_pos], row);
                let at = self.pk_index.get(&pk).expect("live row has a reference");
                assert_eq!((at.chunk, at.row), (id, row), "{pk:?}");
                assert_eq!(at.order, chunk.orders[row], "{pk:?}");
            }
        }
        assert_eq!(self.pk_index.len(), live);
    }

    /// 存活行的 id → (`i64` 列, `_seq`)，供与模型对照。
    fn live_rows(&self) -> BTreeMap<i64, (Option<i64>, u64)> {
        let i64_pos = self
            .schema
            .fields
            .iter()
            .position(|f| f.name == "i64")
            .unwrap();
        let mut rows = BTreeMap::new();
        for chunk in self.chunks.values() {
            for row in chunk.live.live_rows() {
                let Pk::Int64(id) = pk_at(&chunk.columns[self.pk_pos], row) else {
                    panic!("int64 primary key");
                };
                let column = &chunk.columns[i64_pos];
                let value =
                    column
                        .validity()
                        .is_none_or(|v| v.get(row))
                        .then(|| match column.values() {
                            ColumnData::Int64(values) => values[row],
                            other => panic!("{other:?}"),
                        });
                rows.insert(id, (value, chunk.seqs[row]));
            }
        }
        rows
    }
}

fn open(path: &std::path::Path) -> Arc<Db> {
    Db::new(
        DataDir::open(path).unwrap(),
        Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
    )
    .unwrap()
}

fn check(db: &Db, model: &BTreeMap<i64, Option<i64>>) -> BTreeMap<i64, (Option<i64>, u64)> {
    let handle = db.collection("", "c").unwrap();
    let collection = handle.read();
    collection.check_layout();
    let rows = collection.live_rows();
    assert_eq!(
        rows.iter()
            .map(|(&id, &(v, _))| (id, v))
            .collect::<BTreeMap<_, _>>(),
        *model
    );
    rows
}

fn expected(ids: std::ops::Range<i64>) -> impl Iterator<Item = (i64, Option<i64>)> {
    ids.map(|i| (i, (i % 9 != 0).then_some(i * 1000)))
}

/// 跨越多块的写入经 flush、删除与 upsert、分区 flush、compaction 与重开，块布局与主键引用都成立，
/// 存活行与模型一致，重开前后的 `_seq` 相同。
#[test]
fn committed_blocks_keep_the_layout_through_every_publication() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    db.create_collection("", "c", every_type_schema()).unwrap();
    // `_default` 的四个段行数相同（各跨三块），compaction 按文件大小分档时落在同一档、至少四个才合并。
    let span = (CHUNK_ROWS * 2 + 5) as i64;
    let mut model: BTreeMap<i64, Option<i64>> = BTreeMap::new();
    let delete = |db: &Db, model: &mut BTreeMap<i64, Option<i64>>, ids: Vec<i64>| {
        let pks: Vec<Pk> = ids.iter().copied().map(Pk::Int64).collect();
        db.delete("", "c", &pks).unwrap();
        for id in ids {
            model.remove(&id);
        }
    };

    // 一次写入跨三块，flush 成第一个段。
    db.insert("", "c", every_type_batch(0..span)).unwrap();
    model.extend(expected(0..span));
    check(&db, &model);
    db.flush_collection("", "c").unwrap();
    check(&db, &model);

    // 删除与跨块的 upsert 落在已提交块上，再 flush 成第二个段。
    delete(&db, &mut model, (0..span).step_by(7).collect());
    let upsert = span / 2..span / 2 + span;
    let mut batch = every_type_batch(upsert.clone());
    let (_, i64_values) = batch.columns.iter_mut().find(|(n, _)| n == "i64").unwrap();
    *i64_values = InputValues::Int(upsert.clone().map(|i| -i).collect());
    db.upsert_with_pk_type("", "c", batch).unwrap();
    model.extend(upsert.map(|i| (i, Some(-i))));
    check(&db, &model);
    db.flush_collection("", "c").unwrap();
    check(&db, &model);

    // 两个分区后 flush 走分区路径，每个分区各自切块。
    db.create_partition("", "c", "p1").unwrap();
    db.upsert_partition_with_pk_type("", "c", every_type_batch(2 * span..3 * span), "p1")
        .unwrap();
    db.insert("", "c", every_type_batch(3 * span..4 * span))
        .unwrap();
    model.extend(expected(2 * span..4 * span));
    check(&db, &model);
    db.flush_collection("", "c").unwrap();
    check(&db, &model);

    // 第四个 `_default` 段，同时删掉前几个段里的行。
    db.insert("", "c", every_type_batch(4 * span..5 * span))
        .unwrap();
    model.extend(expected(4 * span..5 * span));
    delete(&db, &mut model, (1..2 * span).step_by(5).collect());
    db.flush_collection("", "c").unwrap();
    check(&db, &model);

    // compaction 由维护线程在 flush 后执行（与它并发地另行合并，后发布的一方会因输入已变而被拒绝），
    // 等它把 `_default` 的段合并成按块切好的输出。
    let handle = db.collection("", "c").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let files = handle.read().persistent().unwrap().manifest.partitions["_default"]
            .data_files
            .len();
        if files == 1 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{files} data files");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    drop(handle);
    let before = check(&db, &model);
    db.close();

    // 恢复不漏出占位列：每批的向量列与范数都覆盖本批的行，同一段的各批共享源缓冲区。
    let recovered =
        crate::storage::recovery::load_committed(&root.path().join("collections/c")).unwrap();
    let vectors = recovered.schema.vector_count();
    for segment in &recovered.segments {
        assert_eq!(segment.norms.len(), segment.batches.len());
        for (batch, norms) in segment.batches.iter().zip(&segment.norms) {
            let n = batch.seqs.len();
            assert_eq!(norms.len(), n * vectors);
            assert!(norms.same_buffer(&segment.norms[0]));
            for column in &batch.columns {
                if let ColumnData::FloatVector { dim, values } = column.values() {
                    assert_eq!(values.len(), n * dim);
                }
            }
        }
    }
    drop(recovered);

    // 重开后按读批切块，内容与 `_seq` 不变。
    let db = open(root.path());
    let after = check(&db, &model);
    assert_eq!(after, before);
    db.close();
}

// ---- 同源向量连续存放（0047 第 1b 步） ----

/// 主键、一个非 nullable 向量 `a`（3 维）与一个 nullable 向量 `v`（4 维，每 13 行一个空行）：
/// 范数按行交错两列，`v` 的范数在第 1 列，错位会在 COSINE 下暴露。
fn two_vector_batch(n: usize) -> (CollectionSchema, arrow_array::RecordBatch) {
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut a = FieldSchema::new("a", DataType::FloatVector);
    a.dim = Some(3);
    let mut v = field("v", DataType::FloatVector, true);
    v.dim = Some(4);
    let schema = CollectionSchema {
        functions: Vec::new(),
        fields: vec![id, a, v],
        enable_dynamic_field: false,
        properties: Vec::new(),
    };
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((state >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    };
    let a_values: Vec<f32> = (0..n * 3).map(|_| next()).collect();
    let valid: Vec<bool> = (0..n).map(|row| row % 13 != 5).collect();
    let v_values: Vec<f32> = (0..n)
        .flat_map(|row| {
            let values: [f32; 4] = std::array::from_fn(|_| next());
            if valid[row] { values } else { [0.0; 4] }
        })
        .collect();
    let columns = vec![
        ColumnData::Int64((0..n as i64).collect()),
        ColumnData::FloatVector {
            dim: 3,
            values: a_values.into(),
        },
        ColumnData::FloatVector {
            dim: 4,
            values: v_values.into(),
        }
        .with_validity(&valid),
    ];
    let seqs: Vec<u64> = (1..=n as u64).collect();
    let batch = crate::storage::arrow_data::data_batch(&schema, &seqs, &columns, None).unwrap();
    (schema, batch)
}

fn source_chunks(pieces: Vec<Piece>) -> Vec<Chunk> {
    let mut row_start = 0;
    pieces
        .into_iter()
        .map(|piece| {
            let n = piece.rows();
            let chunk = committed_chunk(
                piece,
                (row_start as u64..(row_start + n) as u64).collect(),
                SourceBits::from_live(&vec![true; n]),
                SourceId(1),
                row_start,
            );
            row_start += n;
            chunk
        })
        .collect()
}

fn graph_task(
    metric: crate::index::Metric,
    epoch: &Arc<std::sync::atomic::AtomicU64>,
) -> crate::graph_build::GraphTask {
    crate::graph_build::GraphTask {
        collection: std::sync::Weak::new(),
        chunks: Vec::new(),
        epoch: Arc::clone(epoch),
        seen: 0,
        field_pos: 2,
        field_name: "v".into(),
        metric,
        dim: 4,
        norm_stride: 2,
        norm_offset: 1,
        params: crate::hnsw::Params {
            m: 8,
            ef_construction: 32,
        },
        indexes_dir: std::path::PathBuf::from("indexes"),
        segment_path: std::path::PathBuf::from("data_1.parquet"),
        attempts: 0,
        not_before: None,
    }
}

fn build_graph(
    task: &crate::graph_build::GraphTask,
    chunks: &[Chunk],
) -> Result<Option<crate::hnsw::Graph>> {
    let chunks: Vec<(usize, Arc<ChunkData>)> = chunks
        .iter()
        .map(|c| (c.row_start, Arc::clone(&c.data)))
        .collect();
    crate::graph_build::build(
        task,
        &chunks,
        &std::sync::atomic::AtomicBool::new(false),
        &|| 2,
    )
}

/// 改一块的向量与范数视图。
type EditViews = fn(&mut FloatBuf, &mut FloatBuf);

/// 用 `edit` 改一块的向量 `v` 与范数的视图。
fn edit_views(chunk: &mut Chunk, edit: EditViews) {
    let mut data = (*chunk.data).clone();
    let decoded = Arc::make_mut(&mut data.decoded);
    if let ColumnData::FloatVector { values, .. } = decoded.columns[2].values_mut() {
        edit(values, &mut data.norms);
    }
    chunk.data = Arc::new(data);
}

/// 把一块的向量 `v` 换成独占的副本：值不变，只是不再落在源缓冲区上。
fn detach_vectors(chunk: &mut Chunk) {
    edit_views(chunk, |values, _| *values = values.to_vec().into());
}

/// 布局核对的每一项各由一种错误布局守住：向量或范数不在同一缓冲区、起点错位（长度仍相符）、没有覆盖
/// 整个源。
#[test]
fn source_view_rejects_detached_misplaced_and_partial_views() {
    let n = CHUNK_ROWS * 2 + 5;
    let (schema, batch) = two_vector_batch(n);
    let layout = || source_chunks(decode_pieces(&schema, &batch).unwrap());
    let view = |chunks: &[Chunk]| {
        source_view(chunks.iter().map(|c| (c.row_start, &*c.data)), 2, 2).is_some()
    };
    assert!(view(&layout()));
    // 起点与长度都不变，只换成另一个内容相同的缓冲区。
    fn elsewhere(view: &FloatBuf) -> FloatBuf {
        let copy = FloatBuf::from(view.whole().to_vec());
        copy.slice(view.offset()..view.offset() + view.len())
    }
    let broken: [(&str, EditViews); 4] = [
        ("detached vectors", |v, _| *v = elsewhere(v)),
        ("detached norms", |_, n| *n = elsewhere(n)),
        ("misplaced vectors", |v, _| *v = v.whole().slice(0..v.len())),
        ("misplaced norms", |_, n| *n = n.whole().slice(0..n.len())),
    ];
    for (name, edit) in broken {
        for index in [1, 2] {
            let mut chunks = layout();
            edit_views(&mut chunks[index], edit);
            assert!(!view(&chunks), "{name} in block {index}");
        }
    }
    assert!(!view(&layout()[..2]), "missing last block");
    assert!(!view(&[]));
}

/// 解码出的各片、换上视图后的各块，向量与范数都落在同一个源缓冲区上，首尾相接；源缓冲区恰为整源。
#[test]
fn decoded_pieces_share_one_source_buffer() {
    let n = CHUNK_ROWS * 2 + 5;
    let (schema, batch) = two_vector_batch(n);
    let pieces = decode_pieces(&schema, &batch).unwrap();
    assert_eq!(pieces.len(), 3);
    let chunks = source_chunks(pieces);
    for field_pos in [1, 2] {
        let view = source_view(chunks.iter().map(|c| (c.row_start, &*c.data)), field_pos, 2)
            .expect("contiguous source view");
        assert_eq!(view.values.len(), n * view.dim);
        assert_eq!(view.norms.len(), n * 2);
        for chunk in &chunks {
            let (dim, values, _) = vector_values(&chunk.columns[field_pos]);
            assert!(std::ptr::eq(
                values.as_ptr(),
                view.values[chunk.row_start * dim..].as_ptr()
            ));
        }
    }
    // 值与整批解码逐位相同。
    let whole = crate::storage::arrow_data::decode_data_batch(&schema, &batch).unwrap();
    let view = source_view(chunks.iter().map(|c| (c.row_start, &*c.data)), 2, 2).unwrap();
    assert_eq!(&*view.values, vector_values(&whole.columns[2]).1);
    assert_eq!(&*view.norms, flat::row_norms(&whole.columns).as_slice());
}

/// 多块的段与同样数据放在一段独立的连续内存里（切块之前的布局）时建出同一张图，检索结果逐位相同
/// （L2 与 COSINE）；向量视图不相接、块长不规则或超过 [`CHUNK_ROWS`] 时建图报错。
#[test]
fn a_multi_block_segment_builds_and_searches_like_one_buffer() {
    use crate::index::Metric;
    let n = CHUNK_ROWS + 300;
    let (schema, batch) = two_vector_batch(n);
    let decoded = crate::storage::arrow_data::decode_data_batch(&schema, &batch).unwrap();
    let ColumnData::FloatVector { values, .. } = decoded.columns[2].values() else {
        panic!("vector column");
    };
    let values = values.to_vec();
    let norms = flat::row_norms(&decoded.columns);
    let present = |row: u32| !decoded.columns[2].is_null(row as usize);
    let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
    for metric in [Metric::L2, Metric::Cosine] {
        let task = graph_task(metric, &epoch);
        let multi = source_chunks(decode_pieces(&schema, &batch).unwrap());
        assert!(multi.len() > 1);
        let graph = build_graph(&task, &multi).unwrap().expect("built");
        let alone = crate::hnsw::Vectors::new(&values, &norms, 4, 2, 1).unwrap();
        let expected = crate::hnsw::Graph::build(
            metric,
            alone,
            task.params,
            task.seed().unwrap(),
            &present,
            &|| false,
            &|| 2,
        )
        .expect("built");
        assert_eq!(graph, expected, "{metric:?}");
        let view = source_view(multi.iter().map(|c| (c.row_start, &*c.data)), 2, 2).unwrap();
        let shared = crate::hnsw::Vectors::new(&view.values, &view.norms, 4, 2, 1).unwrap();
        let q = [0.25, -0.5, 0.75, 0.1];
        let query = flat::Query::new(metric, &q);
        let [a, b] = [shared, alone].map(|vectors| {
            match graph.search(
                &query,
                vectors,
                10,
                32,
                None,
                None,
                &mut crate::hnsw::Scratch::new(),
            ) {
                crate::hnsw::Search::Hits(hits) => hits
                    .into_iter()
                    .map(|(score, row)| (score.to_bits(), row))
                    .collect::<Vec<_>>(),
                crate::hnsw::Search::OverBudget => panic!("no budget was set"),
            }
        });
        assert_eq!(a.len(), 10);
        assert_eq!(a, b, "{metric:?}");

        let mut detached = multi;
        detach_vectors(&mut detached[1]);
        assert!(build_graph(&task, &detached).is_err());
        let irregular = source_chunks(decode_slices(&schema, &batch, CHUNK_ROWS - 1).unwrap());
        assert!(build_graph(&task, &irregular).is_err());
        let oversized = source_chunks(decode_slices(&schema, &batch, n).unwrap());
        assert!(build_graph(&task, &oversized).is_err());
    }
}

/// 检索时 graph_plan 先核对布局：块长不规则（不变量 2）或向量视图不相接的段即使挂着图也不走图，
/// 改走 FLAT，结果与没有图时相同；布局正确的同一份数据走图。
#[test]
fn graph_plan_skips_segments_whose_layout_fails_the_check() {
    use crate::index::Metric;
    // 有效行须多于 ef × GRAPH_FLAT_FACTOR（ef 10）才走图。
    let n = (CHUNK_ROWS + 300).max(10 * GRAPH_FLAT_FACTOR + 100);
    let (schema, batch) = two_vector_batch(n);
    let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let task = graph_task(Metric::L2, &epoch);
    let regular = source_chunks(decode_pieces(&schema, &batch).unwrap());
    let graph = Arc::new(build_graph(&task, &regular).unwrap().expect("built"));
    let mut detached = source_chunks(decode_pieces(&schema, &batch).unwrap());
    detach_vectors(detached.last_mut().unwrap());
    let irregular = source_chunks(decode_slices(&schema, &batch, CHUNK_ROWS - 1).unwrap());
    let indexes = [IndexSpec {
        field_name: "v".into(),
        index_type: "HNSW".into(),
        metric_type: "L2".into(),
        params: Map::new(),
        search_params: Map::new(),
    }];
    let params: Map<String, Value> = [("ef".to_owned(), json!(10))].into_iter().collect();
    for (chunks, uses_graph) in [(&regular, true), (&detached, false), (&irregular, false)] {
        assert!(
            chunks[0]
                .data
                .graphs
                .publish(2, Arc::clone(&graph), &epoch, 0)
        );
        let plan = graph_plan(
            &indexes,
            chunks,
            &schema.fields[2],
            2,
            2,
            Metric::L2,
            &params,
            10,
        );
        assert_eq!(plan.segments.len(), usize::from(uses_graph));
        assert_eq!(plan.excluded.iter().any(|&e| e), uses_graph);
        if uses_graph {
            continue;
        }
        let search = |indexes: &[IndexSpec]| {
            let mut collection = Collection::new("c", schema.clone()).unwrap();
            collection.chunks = chunks.iter().cloned().enumerate().collect();
            collection.next_chunk = chunks.len();
            collection.indexes = indexes.to_vec();
            collection.load_state = LoadState::Loaded;
            let request = SearchRequest {
                anns_field: Some("v".into()),
                vectors: QueryVectors::Dense(vec![vec![0.25, -0.5, 0.75, 0.1]]),
                metric_type: Some("L2".into()),
                limit: 10,
                offset: 0,
                output_fields: Vec::new(),
                params: params.clone(),
                negative_top_k: false,
            };
            collection
                .search(
                    request,
                    &Compute::new(std::num::NonZeroUsize::new(2).unwrap()).unwrap(),
                )
                .unwrap()
        };
        let (with_graph, flat) = (search(&indexes), search(&[]));
        assert_eq!(with_graph.hits.len(), 1);
        assert_eq!(with_graph.hits, flat.hits);
    }
}

/// 0053：graph_plan 同样为 AUTOINDEX 走图，且对其余非 HNSW 定义（FLAT / HNSW_SQ / IVF_FLAT）保持不走图。
#[test]
fn graph_plan_accepts_autoindex_and_rejects_flat() {
    use crate::index::Metric;
    let n = (CHUNK_ROWS + 300).max(10 * GRAPH_FLAT_FACTOR + 100);
    let (schema, batch) = two_vector_batch(n);
    let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let task = graph_task(Metric::L2, &epoch);
    let regular = source_chunks(decode_pieces(&schema, &batch).unwrap());
    let graph = Arc::new(build_graph(&task, &regular).unwrap().expect("built"));
    assert!(regular[0].data.graphs.publish(2, graph, &epoch, 0));
    let params: Map<String, Value> = [("ef".to_owned(), json!(10))].into_iter().collect();

    for (kind, uses_graph) in [
        ("AUTOINDEX", true),
        ("HNSW", true),
        ("FLAT", false),
        ("HNSW_SQ", false),
        ("IVF_FLAT", false),
    ] {
        let indexes = [IndexSpec {
            field_name: "v".into(),
            index_type: kind.into(),
            metric_type: "L2".into(),
            params: Map::new(),
            search_params: Map::new(),
        }];
        let plan = graph_plan(
            &indexes,
            &regular,
            &schema.fields[2],
            2,
            2,
            Metric::L2,
            &params,
            10,
        );
        assert_eq!(
            plan.segments.len(),
            usize::from(uses_graph),
            "kind={kind} segments={}",
            plan.segments.len()
        );
        if uses_graph {
            assert!(
                plan.excluded.iter().all(|&e| e),
                "kind={kind} should exclude all chunks of the graph segment"
            );
        } else {
            assert!(
                !plan.excluded.iter().any(|&e| e),
                "kind={kind} should not exclude any chunks"
            );
        }
    }
}

fn vector_schema(partition_key: bool) -> CollectionSchema {
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut v = FieldSchema::new("v", DataType::FloatVector);
    v.dim = Some(2);
    let mut fields = vec![id, v];
    if partition_key {
        let mut k = FieldSchema::new("k", DataType::Int64);
        k.is_partition_key = true;
        fields.push(k);
    }
    CollectionSchema {
        functions: Vec::new(),
        fields,
        enable_dynamic_field: false,
        properties: Vec::new(),
    }
}

fn vector_rows(ids: std::ops::Range<i64>, partition_key: bool) -> InsertBatch {
    let n = ids.clone().count();
    let mut columns = vec![
        ("id".into(), InputValues::Int(ids.clone().collect())),
        (
            "v".into(),
            InputValues::FloatVector {
                dim: 2,
                values: ids.clone().flat_map(|i| [i as f32, -(i as f32)]).collect(),
            },
        ),
    ];
    if partition_key {
        // 同一次写入的各桶依次进块与 memtable，相邻桶随即尾合并；只用一个桶，写入后的共享才看得到。
        columns.push(("k".into(), InputValues::Int(ids.map(|_| 7).collect())));
    }
    InsertBatch {
        num_rows: n,
        columns,
    }
}

fn vector_buf(column: &ColumnData) -> &FloatBuf {
    match column.values() {
        ColumnData::FloatVector { values, .. } => values,
        other => panic!("{other:?}"),
    }
}

/// 每行的 id 与向量首值。
type VectorRows = Vec<(i64, f32)>;

/// 写入块与 memtable 批的向量，按块 ID 与批的次序。
fn written_vectors(c: &Collection) -> (VectorRows, VectorRows) {
    let rows = |columns: &[ColumnData]| {
        let ColumnData::Int64(ids) = &columns[0] else {
            panic!("int64 ids");
        };
        let values = vector_buf(&columns[1]);
        ids.iter()
            .enumerate()
            .map(|(row, &id)| (id, values[row * 2]))
            .collect::<Vec<_>>()
    };
    let chunks = c
        .chunks
        .values()
        .filter(|chunk| chunk.generation != 0)
        .flat_map(|chunk| rows(&chunk.columns))
        .collect();
    let batches = c
        .persistent()
        .unwrap()
        .active
        .read_batches()
        .iter()
        .flat_map(|batch| rows(&batch.columns))
        .collect();
    (chunks, batches)
}

/// 写入（普通集合与 partition key 集合）时块与 memtable 的批共享同一份向量；任一侧尾合并之后，
/// 两边的值仍与写入的相同，互不影响。
#[test]
fn writes_share_vectors_with_the_memtable_until_a_tail_merge() {
    for partition_key in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = open(root.path());
        db.create_collection("", "c", vector_schema(partition_key))
            .unwrap();
        db.insert("", "c", vector_rows(0..3, partition_key))
            .unwrap();
        let handle = db.collection("", "c").unwrap();
        {
            let c = handle.read();
            let batches = c.persistent().unwrap().active.read_batches();
            for chunk in c.chunks.values().filter(|chunk| chunk.generation != 0) {
                let values = vector_buf(&chunk.columns[1]);
                assert!(
                    batches
                        .iter()
                        .any(|batch| vector_buf(&batch.columns[1]).same_buffer(values)),
                    "partition key {partition_key}"
                );
            }
        }
        db.insert("", "c", vector_rows(3..5, partition_key))
            .unwrap();
        db.insert("", "c", vector_rows(5..6, partition_key))
            .unwrap();
        let (mut chunks, mut batches) = written_vectors(&handle.read());
        chunks.sort_by_key(|row| row.0);
        batches.sort_by_key(|row| row.0);
        let expected: Vec<(i64, f32)> = (0..6).map(|i| (i, i as f32)).collect();
        assert_eq!(chunks, expected, "partition key {partition_key}");
        assert_eq!(batches, expected, "partition key {partition_key}");
        drop(handle);
        db.close();
    }
}

/// 等某个源缓冲区释放：维护线程可能还短暂持有刚退役的块。
fn wait_released(weak: &std::sync::Weak<Vec<f32>>, what: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while weak.upgrade().is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "{what} buffer is still alive"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// 源缓冲区随块退役释放：flush 退役写入块与 memtable，compaction 退役输入段，drop 退役输出段。
#[test]
fn source_buffers_are_released_with_their_blocks() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    db.create_collection("", "c", vector_schema(false)).unwrap();
    let span = (CHUNK_ROWS + 5) as i64;
    let first_weak = |db: &Db, generation_zero: bool| {
        let handle = db.collection("", "c").unwrap();
        let c = handle.read();
        let chunk = c
            .chunks
            .values()
            .find(|chunk| (chunk.generation == 0) == generation_zero)
            .unwrap();
        vector_buf(&chunk.columns[1]).weak()
    };
    db.insert("", "c", vector_rows(0..span, false)).unwrap();
    let written = first_weak(&db, false);
    db.flush_collection("", "c").unwrap();
    wait_released(&written, "written");
    let segment = first_weak(&db, true);
    // 四个行数相同的段落在同一档，由维护线程合并。
    for k in 1..4 {
        db.insert("", "c", vector_rows(k * span..(k + 1) * span, false))
            .unwrap();
        db.flush_collection("", "c").unwrap();
    }
    let handle = db.collection("", "c").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while handle.read().persistent().unwrap().manifest.partitions["_default"]
        .data_files
        .len()
        != 1
    {
        assert!(
            std::time::Instant::now() < deadline,
            "compaction did not run"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    drop(handle);
    wait_released(&segment, "compaction input");
    let output = first_weak(&db, true);
    assert!(output.upgrade().is_some());
    db.drop_collection("", "c").unwrap();
    wait_released(&output, "compaction output");
    db.close();
}
