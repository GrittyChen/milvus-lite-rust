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
    assert!(piece_rows(&empty, schema.vector_count()).is_err());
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
    let vectors = schema.vector_count();
    let pieces = decode_pieces(&schema, &batch).unwrap();
    assert_eq!(
        pieces.iter().map(Piece::rows).collect::<Vec<_>>(),
        [CHUNK_ROWS, CHUNK_ROWS, 3]
    );
    assert_eq!(piece_rows(&pieces, vectors).unwrap(), total);
    assert_eq!(piece_of(CHUNK_ROWS + 1), (1, 1));
    // 非末片不足一块、末片超过一块、范数缺失都拒绝。
    let short = decode_slices(&schema, &batch, CHUNK_ROWS - 1).unwrap();
    assert!(piece_rows(&short, vectors).is_err());
    let long = decode_slices(&schema, &batch, CHUNK_ROWS + 1).unwrap();
    assert!(piece_rows(&long, vectors).is_err());
    let mut pieces = pieces;
    pieces[2].norms.pop();
    assert!(piece_rows(&pieces, vectors).is_err());
}

impl Collection {
    /// 0047 的布局不变量与主键引用（测试专用）：已提交块（代号 0）不超过 [`CHUNK_ROWS`] 行；同源已提交块按
    /// 块 ID 顺序首尾相接、从 0 开始，除最后一块外都恰为 [`CHUNK_ROWS`] 行；每个主键引用指向主键相同、
    /// 位次相同的存活行，存活行都有引用。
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

    // 重开后按读批切块，内容与 `_seq` 不变。
    let db = open(root.path());
    let after = check(&db, &model);
    assert_eq!(after, before);
    db.close();
}
