use super::*;

/// 0031：函数输出由写入生成，不经过稀疏值校验，FNV 哈希可以是 2^32-1；普通稀疏字段照常拒绝。
#[test]
fn function_outputs_skip_sparse_normalization() {
    let values = InputValues::SparseFloatVector(vec![vec![(5, 1.0), (u32::MAX, 2.0)]]);
    let mut field = FieldSchema::new("sp", DataType::SparseFloatVector);
    assert!(convert_nonnull(&field, &values).is_err());
    field.is_function_output = true;
    let ColumnData::SparseFloatVector(rows) = convert_nonnull(&field, &values).unwrap() else {
        panic!("sparse column lost its type");
    };
    assert_eq!(
        rows.row(0),
        crate::data::sparse::encode(&[(5, 1.0), (u32::MAX, 2.0)])
    );
    assert_eq!(
        crate::data::sparse::output_dim(rows.row(0)).unwrap(),
        1 << 32
    );
}

/// 0026：Search + boost 的引擎路径。1 维向量 `[i]`，查询 `[0]`：L2 的内部距离就是 `i`，对外分数是 `i²`。
mod boosted {
    use super::*;
    use crate::rerank::boost::{BoostFunction, BoostSpec, Mode};
    use crate::timezone::TimezoneSource;

    fn schema(dynamic: bool, extra: Vec<FieldSchema>) -> CollectionSchema {
        let mut fields = vec![
            FieldSchema {
                is_primary: true,
                ..FieldSchema::new("id", DataType::Int64)
            },
            FieldSchema {
                dim: Some(1),
                ..FieldSchema::new("v", DataType::FloatVector)
            },
            FieldSchema::new("cat", DataType::Int64),
        ];
        fields.extend(extra);
        CollectionSchema {
            functions: Vec::new(),
            fields,
            enable_dynamic_field: dynamic,
            properties: Vec::new(),
        }
    }

    fn loaded(
        schema: CollectionSchema,
        rows: usize,
        extra: Vec<(String, InputValues)>,
    ) -> Collection {
        let mut c = Collection::new("c", schema).unwrap();
        let mut columns = vec![
            (
                "id".to_owned(),
                InputValues::Int((0..rows as i64).collect()),
            ),
            (
                "v".to_owned(),
                InputValues::FloatVector {
                    dim: 1,
                    values: (0..rows).map(|i| i as f32).collect(),
                },
            ),
            (
                "cat".to_owned(),
                InputValues::Int((0..rows as i64).map(|i| i % 3).collect()),
            ),
        ];
        columns.extend(extra);
        c.insert(InsertBatch {
            num_rows: rows,
            columns,
        })
        .unwrap();
        c.load().unwrap();
        c
    }

    fn weight(weight: f64, filter: Option<&str>) -> BoostFunction {
        BoostFunction {
            weight,
            filter: filter.map(str::to_owned),
            random_score: false,
        }
    }

    fn plan(functions: Vec<BoostFunction>, keep: usize) -> BoostPlan {
        BoostPlan {
            spec: BoostSpec {
                functions,
                boost_mode: Mode::Multiply,
                function_mode: Mode::Multiply,
            },
            keep,
            chained: false,
        }
    }

    struct Call {
        limit: usize,
        offset: usize,
        group: Option<GroupBy>,
        range: Option<SearchRange>,
        output: Vec<String>,
        metric: &'static str,
    }

    impl Default for Call {
        fn default() -> Self {
            Self {
                limit: 3,
                offset: 0,
                group: None,
                range: None,
                output: Vec::new(),
                metric: "L2",
            }
        }
    }

    fn search(c: &Collection, plan: &BoostPlan, call: Call) -> Result<SearchResult> {
        let compute = Compute::new(std::num::NonZeroUsize::MIN).unwrap();
        c.read_snapshot().search_boosted_in(
            SearchRequest {
                anns_field: None,
                vectors: QueryVectors::Dense(vec![vec![0.0]]),
                metric_type: Some(call.metric.to_owned()),
                limit: call.limit,
                offset: call.offset,
                output_fields: call.output,
                params: Default::default(),
                negative_top_k: false,
            },
            &compute,
            BoostedFilter {
                expr: "",
                range: call.range,
                group: call.group,
                timezone: &TimezoneSource::none(),
            },
            plan,
        )
    }

    fn ids(result: &SearchResult) -> Vec<i64> {
        result.hits[0]
            .rows
            .pks
            .iter()
            .map(|pk| match pk {
                Pk::Int64(i) => *i,
                Pk::VarChar(_) => panic!("varchar"),
            })
            .collect()
    }

    #[test]
    fn l2_weight_multiplies_the_square_root_and_converts_once() {
        let c = loaded(schema(false, vec![]), 8, vec![]);
        let result = search(
            &c,
            &plan(vec![weight(0.5, Some("id > 1"))], 3),
            Call::default(),
        )
        .unwrap();
        // 内部距离 0, 1, 1(=2·0.5), 1.5(=3·0.5)：平局按 $id。
        assert_eq!(ids(&result), [0, 1, 2]);
        let hits = &result.hits[0];
        assert_eq!(hits.public_scores.as_deref(), Some(&[0.0, 1.0, 1.0][..]));
        assert_eq!(hits.scores, [0.0, 1.0, 1.0]);
        assert!(hits.id_overrides.is_none());
    }

    #[test]
    fn window_is_ten_times_the_end() {
        let c = loaded(schema(false, vec![]), 30, vec![]);
        // 权重 0 把第 19 名（id=19）提到最前：limit=2 的窗口是 20，第 20 名（id=20）不在窗口内。
        let inside = plan(vec![weight(0.0, Some("id == 19"))], 2);
        let call = || Call {
            limit: 2,
            ..Call::default()
        };
        assert_eq!(ids(&search(&c, &inside, call()).unwrap()), [0, 19]);
        let outside = plan(vec![weight(0.0, Some("id == 20"))], 2);
        assert_eq!(ids(&search(&c, &outside, call()).unwrap()), [0, 1]);
        // offset 计入窗口。
        let with_offset = plan(vec![weight(0.0, Some("id == 20"))], 2);
        let result = search(
            &c,
            &with_offset,
            Call {
                limit: 2,
                offset: 1,
                ..Call::default()
            },
        )
        .unwrap();
        assert_eq!(ids(&result), [20, 1]);
    }

    #[test]
    fn keep_is_independent_of_limit_plus_offset() {
        let c = loaded(schema(false, vec![]), 30, vec![]);
        // 负 offset：`limit` 已缩小为 top_k + offset，窗口按它算，返回数仍按 top_k。
        let result = search(
            &c,
            &plan(vec![weight(1.0, None)], 4),
            Call {
                limit: 3,
                ..Call::default()
            },
        )
        .unwrap();
        assert_eq!(ids(&result), [0, 1, 2, 3]);
        // 窗口为 0 时没有候选。
        let result = search(
            &c,
            &plan(vec![weight(1.0, None)], 4),
            Call {
                limit: 0,
                ..Call::default()
            },
        )
        .unwrap();
        assert!(ids(&result).is_empty());
    }

    #[test]
    fn grouping_happens_after_boost_and_flattened_hits_are_cut_to_keep() {
        let c = loaded(schema(false, vec![]), 30, vec![]);
        let group = |size| GroupBy {
            field: "cat".to_owned(),
            size,
            strict: false,
        };
        // boost 改变分组前的顺序：id=2、5 的距离变成 0，与 id=0 并列，按 $id 排序后 cat=2 成为第二组。
        let boosted = |keep| plan(vec![weight(0.0, Some("id in [2, 5]"))], keep);
        let call = || Call {
            limit: 2,
            group: Some(group(3)),
            ..Call::default()
        };
        let result = search(&c, &boosted(6), call()).unwrap();
        assert_eq!(ids(&result), [0, 3, 6, 2, 5, 8]);
        // 展平后再按 hits[:top_k] 截断（3.x 同）。
        let result = search(&c, &boosted(2), call()).unwrap();
        assert_eq!(ids(&result), [0, 3]);
        assert_eq!(
            result.hits[0].group_values,
            Some(ColumnData::Int64(vec![0, 0]))
        );
        // offset 为正时切展平后的命中。
        let result = search(
            &c,
            &plan(vec![weight(1.0, None)], 2),
            Call {
                limit: 2,
                offset: 1,
                group: Some(group(2)),
                ..Call::default()
            },
        )
        .unwrap();
        assert_eq!(ids(&result), [3, 1]);
        // 负 group_size：每组留不下命中。
        let result = search(
            &c,
            &plan(vec![weight(1.0, None)], 2),
            Call {
                limit: 2,
                group: Some(group(-1)),
                ..Call::default()
            },
        )
        .unwrap();
        assert!(ids(&result).is_empty());
    }

    #[test]
    fn same_named_fields_override_then_get_stripped() {
        let extra = vec![
            FieldSchema::new("$distance", DataType::Int64),
            FieldSchema::new("$id", DataType::Int64),
        ];
        let c = loaded(
            schema(false, extra),
            4,
            vec![
                (
                    "$distance".to_owned(),
                    InputValues::Int(vec![30, 20, 10, 40]),
                ),
                ("$id".to_owned(), InputValues::Int(vec![100, 100, 200, 300])),
            ],
        );
        let result = search(
            &c,
            &plan(vec![weight(2.0, Some("id == 3"))], 4),
            Call {
                limit: 4,
                output: vec!["$distance".to_owned(), "cat".to_owned()],
                ..Call::default()
            },
        )
        .unwrap();
        let hits = &result.hits[0];
        // 距离来自同名字段；过滤里的主键同样是盖掉后的值，`id == 3` 不命中。
        assert_eq!(ids(&result), [2, 1, 0, 3]);
        assert_eq!(
            hits.public_scores.as_deref(),
            Some(&[100.0, 400.0, 900.0, 1600.0][..])
        );
        assert_eq!(
            hits.id_overrides,
            Some(vec![
                PyVal::Int(200),
                PyVal::Int(100),
                PyVal::Int(100),
                PyVal::Int(300)
            ])
        );
        // 输出里同名字段是空值占位，其余字段不受影响。
        let distance = &hits
            .rows
            .fields
            .iter()
            .find(|(n, _)| n == "$distance")
            .unwrap()
            .1;
        assert!((0..4).all(|row| distance.is_null(row)));
        let cat = &hits.rows.fields.iter().find(|(n, _)| n == "cat").unwrap().1;
        assert!(!cat.is_null(0));
    }

    #[test]
    fn engine_group_on_stripped_fields_is_one_null_group() {
        let c = loaded(
            schema(false, vec![FieldSchema::new("$id", DataType::Int64)]),
            4,
            vec![("$id".to_owned(), InputValues::Int(vec![7, 8, 9, 10]))],
        );
        let result = search(
            &c,
            &plan(vec![weight(1.0, None)], 4),
            Call {
                limit: 4,
                group: Some(GroupBy {
                    field: "$id".to_owned(),
                    size: 1,
                    strict: false,
                }),
                ..Call::default()
            },
        )
        .unwrap();
        let hits = &result.hits[0];
        assert_eq!(hits.id_overrides, Some(vec![PyVal::Int(7)]));
        let values = hits.group_values.as_ref().unwrap();
        assert_eq!(values.len(), 1);
        assert!(values.is_null(0));
    }

    #[test]
    fn dynamic_keys_override_only_inside_the_projection() {
        let c = loaded(
            schema(true, vec![]),
            3,
            vec![(
                META_FIELD.to_owned(),
                InputValues::Json(vec![
                    br#"{"$distance":5,"x":1}"#.to_vec(),
                    br#"{"$distance":1,"x":2}"#.to_vec(),
                    br#"{"$distance":3,"x":3}"#.to_vec(),
                ]),
            )],
        );
        let boost = plan(vec![weight(1.0, Some("dyn_key > 0"))], 3);
        // 默认投影含全部动态键：距离被盖掉，输出时键被剥掉。
        let result = search(
            &c,
            &boost,
            Call {
                metric: "IP",
                ..Call::default()
            },
        )
        .unwrap();
        assert_eq!(ids(&result), [1, 2, 0]);
        assert_eq!(
            result.hits[0].public_scores.as_deref(),
            Some(&[-1.0, -3.0, -5.0][..])
        );
        let meta = result.hits[0].rows.meta.as_ref().unwrap();
        assert!(meta.iter().all(|m| !m.contains_key("$distance")));
        assert!(meta.iter().all(|m| m.contains_key("x")));
        // 投影外的动态键不覆盖。
        let result = search(
            &c,
            &boost,
            Call {
                metric: "L2",
                output: vec!["cat".to_owned()],
                ..Call::default()
            },
        )
        .unwrap();
        assert_eq!(ids(&result), [0, 1, 2]);
        assert_eq!(
            result.hits[0].public_scores.as_deref(),
            Some(&[0.0, 1.0, 4.0][..])
        );
    }

    #[test]
    fn filter_errors_are_reported_even_without_candidates() {
        let c = loaded(schema(false, vec![]), 3, vec![]);
        let boost = plan(vec![weight(1.0, Some("nosuch > 1"))], 0);
        let error = search(
            &c,
            &boost,
            Call {
                limit: 0,
                ..Call::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(&error, EngineError::SchemaValidation(m) if m.contains("unknown field 'nosuch'")),
            "{error}"
        );
        // 空结果时 random_score 用不到，不报 UNIMPLEMENTED。
        let mut random = weight(1.0, None);
        random.random_score = true;
        let empty = search(
            &c,
            &plan(vec![random.clone()], 0),
            Call {
                limit: 0,
                ..Call::default()
            },
        )
        .unwrap();
        assert!(ids(&empty).is_empty());
        // 过滤不命中时同样用不到；命中才报。
        random.filter = Some("id > 100".to_owned());
        assert!(search(&c, &plan(vec![random.clone()], 3), Call::default()).is_ok());
        random.filter = Some("id == 1".to_owned());
        assert!(matches!(
            search(&c, &plan(vec![random], 3), Call::default()),
            Err(EngineError::Unsupported { .. })
        ));
    }

    #[test]
    fn range_filter_keeps_the_boost_window() {
        let c = loaded(schema(false, vec![]), 30, vec![]);
        // 范围内 id <= 12；3.x 按窗口（limit=2 时 20）而不是 limit 截断范围结果。
        let result = search(
            &c,
            &plan(vec![weight(0.0, Some("id == 12"))], 2),
            Call {
                limit: 2,
                range: Some(SearchRange {
                    radius: Some(150.0),
                    range_filter: None,
                }),
                ..Call::default()
            },
        )
        .unwrap();
        assert_eq!(ids(&result), [0, 12]);
    }

    #[test]
    fn plain_search_does_not_report_rerank_fields() {
        let c = loaded(schema(false, vec![]), 3, vec![]);
        let compute = Compute::new(std::num::NonZeroUsize::MIN).unwrap();
        let result = c
            .read_snapshot()
            .search(
                SearchRequest {
                    anns_field: None,
                    vectors: QueryVectors::Dense(vec![vec![0.0]]),
                    metric_type: Some("L2".to_owned()),
                    limit: 2,
                    offset: 0,
                    output_fields: Vec::new(),
                    params: Default::default(),
                    negative_top_k: false,
                },
                &compute,
            )
            .unwrap();
        assert!(result.hits[0].public_scores.is_none());
        assert!(result.hits[0].id_overrides.is_none());
    }
}

#[test]
fn creation_reads_the_database_zone_once_for_validation_and_normalization() {
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut vector = FieldSchema::new("v", DataType::FloatVector);
    vector.dim = Some(2);
    let mut ts = FieldSchema::new("ts", DataType::Timestamptz);
    ts.nullable = true;
    ts.default_value = Some(serde_json::json!("2025-07-01T12:00:00"));
    let schema = CollectionSchema {
        functions: Vec::new(),
        fields: vec![id, vector, ts],
        enable_dynamic_field: false,
        properties: Vec::new(),
    };
    let reads = std::cell::Cell::new(0);
    // 每次读取返回不同的时区：校验与归一化若各读一次，会看到并发改动前后的两个值。
    let database = || {
        reads.set(reads.get() + 1);
        Ok(Some(
            if reads.get() == 1 {
                "UTC"
            } else {
                "Asia/Shanghai"
            }
            .to_owned(),
        ))
    };
    let collection = Collection::new_in("c", schema, &database).unwrap();
    assert_eq!(reads.get(), 1);
    assert_eq!(
        collection.schema().fields[2].default_value,
        Some(serde_json::json!(1_751_371_200_000_000_i64))
    );
}

#[test]
fn persistent_json_default_keeps_normalized_wal_bytes() {
    use crate::{Compute, DataDir, Db};
    for key in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
        )
        .unwrap();
        db.create_collection(
            "",
            "c",
            CollectionSchema {
                fields: vec![
                    FieldSchema {
                        is_primary: true,
                        ..FieldSchema::new("id", DataType::Int64)
                    },
                    FieldSchema {
                        is_partition_key: key,
                        ..FieldSchema::new("k", DataType::Int64)
                    },
                    FieldSchema {
                        dim: Some(2),
                        ..FieldSchema::new("v", DataType::FloatVector)
                    },
                    FieldSchema {
                        default_value: Some(
                            crate::json_text::value_str(r#"{"z":1E2,"a":"中文"}"#).unwrap(),
                        ),
                        ..FieldSchema::new("j", DataType::Json)
                    },
                ],
                ..Default::default()
            },
        )
        .unwrap();
        crate::storage::arrow_data::take_json_encoding_count();
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: 2,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1, 2])),
                    ("k".into(), InputValues::Int(vec![0, 1])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.; 4],
                        },
                    ),
                ],
            },
        )
        .unwrap();
        assert_eq!(crate::storage::arrow_data::take_json_encoding_count(), 2);
        let wal = crate::storage::wal::read_prefix(
            &root.path().join("collections/c/wal/wal_data_000001.arrow"),
        )
        .unwrap();
        assert_eq!(
            wal.batches
                .iter()
                .map(arrow_array::RecordBatch::num_rows)
                .sum::<usize>(),
            2
        );
        for batch in wal.batches {
            let column = batch
                .column(5)
                .as_any()
                .downcast_ref::<arrow_array::StringArray>()
                .unwrap();
            for row in 0..batch.num_rows() {
                assert_eq!(
                    column.value(row).as_bytes(),
                    r#"{"z": 100.0, "a": "中文"}"#.as_bytes()
                );
            }
        }
        db.close();
    }
}

#[test]
fn persistent_json_write_normalizes_once_for_insert_and_upsert_in_every_bucket() {
    use crate::storage::arrow_data::take_json_encoding_count;
    use crate::{Compute, DataDir, Db};
    for key in [false, true] {
        for nullable in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let db = Db::new(
                DataDir::open(root.path()).unwrap(),
                Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
            )
            .unwrap();
            let schema = CollectionSchema {
                fields: vec![
                    FieldSchema {
                        is_primary: true,
                        ..FieldSchema::new("id", DataType::Int64)
                    },
                    FieldSchema {
                        is_partition_key: key,
                        ..FieldSchema::new("k", DataType::Int64)
                    },
                    FieldSchema {
                        dim: Some(2),
                        ..FieldSchema::new("v", DataType::FloatVector)
                    },
                    FieldSchema {
                        nullable,
                        ..FieldSchema::new("j", DataType::Json)
                    },
                ],
                ..Default::default()
            };
            db.create_collection("", "c", schema).unwrap();
            let mut json = InputValues::Json(vec![
                br#" {"z":1E2,"a":2} "#.to_vec(),
                br#"{"k":[1,2.5]}"#.to_vec(),
                br#"{"last":true}"#.to_vec(),
            ]);
            if nullable {
                json = InputValues::Nullable {
                    values: Box::new(json),
                    validity: crate::data::Validity::from_bools(&[true, false, true]),
                };
            }
            let batch = InsertBatch {
                num_rows: 3,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1, 2, 1])),
                    ("k".into(), InputValues::Int(vec![0, 1, 11])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.; 6],
                        },
                    ),
                    ("j".into(), json),
                ],
            };
            take_json_encoding_count();
            db.insert("", "c", batch.clone()).unwrap();
            assert_eq!(
                take_json_encoding_count(),
                3,
                "insert key={key} nullable={nullable}"
            );
            db.upsert_with_pk_type("", "c", batch.clone()).unwrap();
            assert_eq!(
                take_json_encoding_count(),
                3,
                "upsert key={key} nullable={nullable}"
            );
            let handle = db.collection("", "c").unwrap();
            let next_seq = handle.read().next_seq;
            let wal_dir = root.path().join("collections/c/wal");
            let files = || {
                std::fs::read_dir(&wal_dir)
                    .unwrap()
                    .map(|entry| {
                        let path = entry.unwrap().path();
                        (
                            path.file_name().unwrap().to_owned(),
                            std::fs::read(path).unwrap(),
                        )
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let before = files();
            let mut bad = batch;
            bad.columns[3].1 = InputValues::Json(vec![
                b"{}".to_vec(),
                br#"{"bad":1e999}"#.to_vec(),
                b"{}".to_vec(),
            ]);
            assert!(db.insert("", "c", bad.clone()).is_err());
            assert_eq!(handle.read().next_seq, next_seq);
            assert_eq!(files(), before);
            assert!(db.upsert_with_pk_type("", "c", bad).is_err());
            assert_eq!(handle.read().next_seq, next_seq);
            assert_eq!(files(), before);
            db.close();
        }
    }
}

#[test]
fn selected_visibility_reuses_columns_and_old_vector_snapshot_after_mask_update() {
    use crate::storage::visibility::partitions::{PartitionRow, PartitionVisibility, SourceKind};
    use crate::storage::visibility::{RowLocation, SourceId};
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut vector = FieldSchema::new("v", DataType::FloatVector);
    vector.dim = Some(2);
    let mut collection = Collection::new(
        "c",
        CollectionSchema {
            functions: Vec::new(),
            fields: vec![id, vector],
            enable_dynamic_field: false,
            properties: vec![],
        },
    )
    .unwrap();
    collection
        .insert(InsertBatch {
            num_rows: 2,
            columns: vec![
                ("id".into(), InputValues::Int(vec![1, 2])),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: vec![1., 0., 2., 0.],
                    },
                ),
            ],
        })
        .unwrap();
    let mut visibility = PartitionVisibility::default();
    visibility
        .register_source(SourceId(1), 2, SourceKind::Active)
        .unwrap();
    for row in 0..2 {
        visibility
            .insert(
                Pk::Int64(row + 1),
                PartitionRow {
                    partition: row as u32,
                    location: RowLocation {
                        source: SourceId(1),
                        row: row as usize,
                        seq: row as u64 + 1,
                    },
                },
            )
            .unwrap();
    }
    let snapshot = collection
        .read_snapshot_with_visibility(&visibility.snapshot(Some(&[0])))
        .unwrap();
    assert!(Arc::ptr_eq(
        &snapshot.chunks[0].data,
        &collection.chunks.values().next().unwrap().data
    ));
    visibility.committed_delete(Pk::Int64(1), 3).unwrap();
    assert_eq!(
        snapshot
            .query("", &["v".into()], None, 0)
            .unwrap()
            .rows
            .fields[0]
            .1,
        ColumnData::FloatVector {
            dim: 2,
            values: vec![1., 0.].into()
        }
    );
    assert_eq!(
        collection
            .read_snapshot_with_visibility(&visibility.snapshot(Some(&[0])))
            .unwrap()
            .count_filtered("")
            .unwrap(),
        0
    );
    let mut wrong = PartitionVisibility::default();
    wrong
        .register_source(SourceId(1), 1, SourceKind::Active)
        .unwrap();
    assert!(
        collection
            .read_snapshot_with_visibility(&wrong.snapshot(None))
            .is_err()
    );
    assert_eq!(collection.count(), 2);
}

#[test]
fn descending_key_orders_negative_scores() {
    let values = [f64::INFINITY, 3.5, 1.0, 0.0, -0.5, -2.0, f64::NEG_INFINITY];
    let keys: Vec<u64> = values.iter().map(|v| descending_key(*v)).collect();
    assert!(keys.windows(2).all(|w| w[0] < w[1]), "{keys:?}");
}

/// BM25 的对外距离是负数，range 按 L2 一侧比较（3.x `_apply_range_filter` 的 else 分支，不平方）：
/// `radius=-0.3, range_filter=-3` 命中 -1，反过来写一条都不命中。
#[test]
fn bm25_range_compares_negative_distances_like_l2() {
    let range = |radius, range_filter| SearchRange {
        radius: Some(radius),
        range_filter: Some(range_filter),
    };
    assert!(range(-0.3, -3.0).contains(Metric::Bm25, -1.0));
    assert!(range(-0.3, -3.0).contains(Metric::Bm25, -3.0));
    // 边界值取 float32 能精确表示的数：`d < radius` 是开区间。
    assert!(!range(-0.5, -3.0).contains(Metric::Bm25, -0.5));
    assert!(!range(-3.0, -0.3).contains(Metric::Bm25, -1.0));
    assert!(!Metric::Bm25.higher_is_better());
    assert_eq!(Metric::Bm25.public_f64(-1.5), -1.5);
    assert_eq!(Metric::Bm25.internal(-1.5), -1.5);
    assert_eq!(Metric::Bm25.public_from_internal(-1.5), -1.5);
}

#[test]
fn active_range_rejects_nan_scores_and_nan_bounds() {
    for metric in [Metric::L2, Metric::Ip, Metric::Cosine, Metric::Bm25] {
        for range in [
            SearchRange {
                radius: Some(10.),
                range_filter: None,
            },
            SearchRange {
                radius: None,
                range_filter: Some(10.),
            },
        ] {
            assert!(!range.contains(metric, f32::NAN));
        }
        assert!(
            !SearchRange {
                radius: Some(f64::NAN),
                range_filter: None
            }
            .contains(metric, 1.)
        );
        assert!(
            !SearchRange {
                radius: None,
                range_filter: Some(f64::NAN)
            }
            .contains(metric, 1.)
        );
    }
}

#[test]
fn json_null_probe_matches_parser_and_rejects_non_json_whitespace() {
    let check = |text: &[u8]| {
        let expected = crate::json_text::value(text).is_ok_and(|value| value.is_null());
        assert_eq!(json_text_is_null(text), expected, "{text:?}");
    };
    // 覆盖全部字节边界，防止 trim_ascii 扩大 JSON 空白集合或 UTF-8 解码改变语义。
    for prefix in 0..=u8::MAX {
        for suffix in 0..=u8::MAX {
            check(&[prefix, b'n', b'u', b'l', b'l', suffix]);
        }
    }
    for text in [
        &b"null"[..],
        b" \t\n\rnull\r\n\t ",
        b"",
        b" \t\r\n",
        b"n ull",
        b"nu\nll",
        b"null null",
        b"null0",
        b"\x0cnull",
        b"null\x0b",
        b"\xef\xbb\xbfnull",
        b"\xc2\xa0null",
        b"null\0",
        b"\"null\"",
        b"[null]",
        b"{\"x\":null}",
        b"false",
        b"0",
        b"{}",
        b"[]",
        b"NULL",
        b"nul",
        b"null\xff",
    ] {
        check(text);
    }
}

#[test]
fn zero_row_source_skips_sidecar_metadata() {
    use crate::{DataDir, Db};
    let root = tempfile::tempdir().unwrap();
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut v = FieldSchema::new("v", DataType::FloatVector);
    v.dim = Some(2);
    let db = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    db.create_collection(
        "",
        "c",
        CollectionSchema {
            functions: Vec::new(),
            fields: vec![id, v],
            enable_dynamic_field: false,
            properties: vec![],
        },
    )
    .unwrap();
    let handle = db.collection("", "c").unwrap();
    {
        let mut c = handle.write();
        c.indexes.push(IndexSpec {
            field_name: "v".into(),
            index_type: "HNSW".into(),
            metric_type: "NONE".into(),
            params: Map::new(),
            search_params: Map::new(),
        });
        c.release();
        let p = c.persistent_mut().unwrap();
        // 零行数据文件在恢复入口已拒绝；直接验证 load 原语对零行来源的跳过边界。
        p.data_sources.insert(
            ("_default".into(), "data/zero.parquet".into()),
            p.active.source,
        );
        let parent = p.dir.join("partitions/_default");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::write(parent.join("indexes"), b"stat would fail").unwrap();
        c.load().unwrap();
        assert_eq!(c.load_state(), LoadState::Loaded);
    }
    db.close();
}

#[test]
fn recovered_segments_move_buffers_into_read_blocks_while_wal_keeps_its_batch() {
    use crate::storage::recovery::load_committed;
    use crate::{DataDir, Db};
    let root = tempfile::tempdir().unwrap();
    let mut id = FieldSchema::new("id", DataType::Int64);
    id.is_primary = true;
    let mut vector = FieldSchema::new("v", DataType::FloatVector);
    vector.dim = Some(2);
    let mut tag = FieldSchema::new("tag", DataType::VarChar);
    tag.max_length = Some(100);
    let schema = CollectionSchema {
        functions: Vec::new(),
        fields: vec![id, vector, tag, FieldSchema::new("json", DataType::Json)],
        enable_dynamic_field: true,
        properties: vec![],
    };
    let db = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    db.create_collection("", "c", schema).unwrap();
    for ids in [vec![1, 2], vec![3, 4]] {
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: 2,
                columns: vec![
                    ("id".into(), InputValues::Int(ids)),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0, 0.0, 2.0, 0.0],
                        },
                    ),
                    (
                        "tag".into(),
                        InputValues::Str(vec!["中文".into(), "é".into()]),
                    ),
                    (
                        "json".into(),
                        InputValues::Json(vec![br#"{"wide":9007199254740993}"#.to_vec(); 2]),
                    ),
                    (
                        "$meta".into(),
                        InputValues::Json(vec![br#"{"x":"dynamic"}"#.to_vec(); 2]),
                    ),
                ],
            },
        )
        .unwrap();
        db.flush_collection("", "c").unwrap();
    }
    db.close();
    let dir = root.path().join("collections/c");
    let mut recovered = load_committed(&dir).unwrap();
    fn addresses(
        columns: &[ColumnData],
        seqs: &[u64],
        meta: &Option<Vec<Map<String, Value>>>,
    ) -> [usize; 5] {
        let ColumnData::FloatVector { values, .. } = &columns[1] else {
            panic!("vector")
        };
        let ColumnData::VarChar(tags) = &columns[2] else {
            panic!("tag")
        };
        let ColumnData::Json(json) = &columns[3] else {
            panic!("json")
        };
        [
            values.as_ptr() as usize,
            tags[0].as_ptr() as usize,
            json[0].as_ptr() as usize,
            seqs.as_ptr() as usize,
            meta.as_ref().unwrap().as_ptr() as usize,
        ]
    }
    let original = recovered
        .segments
        .iter()
        .flat_map(|s| &s.batches)
        .map(|b| addresses(&b.columns, &b.seqs, &b.meta))
        .collect::<Vec<_>>();
    assert_eq!(original.len(), 2);
    let mut wal = recovered.segments[0].batches[0].clone();
    wal.seqs = vec![5, 6];
    wal.columns[0] = ColumnData::Int64(vec![5, 6]);
    recovered
        .active_memtable
        .apply_data(&recovered.schema, wal, &mut recovered.visibility)
        .unwrap();
    recovered.next_seq = 7;
    let active = Arc::clone(&recovered.active_memtable.read_batches()[0]);
    let active_addresses = addresses(&active.columns, &active.seqs, &active.meta);
    let c = Collection::from_recovered("c", recovered, dir).unwrap();
    for (chunk, expected) in c
        .chunks
        .values()
        .filter(|c| c.generation == 0)
        .zip(&original)
    {
        assert_eq!(
            addresses(&chunk.columns, &chunk.seqs, &chunk.meta),
            *expected
        );
        assert_eq!(
            chunk.norms,
            FloatBuf::from(vec![flat::norm(&[1.0, 0.0]), flat::norm(&[2.0, 0.0])])
        );
    }
    assert_eq!(
        c.chunks.values().filter(|c| c.generation == 0).count(),
        original.len()
    );
    let retained = &c.persistent().unwrap().active.read_batches()[0];
    assert!(Arc::ptr_eq(&active, retained));
    assert_eq!(
        addresses(&retained.columns, &retained.seqs, &retained.meta),
        active_addresses
    );
    // 活跃 WAL 的块直接共享 memtable 的不可变 Arc<DecodedData>（0051）。
    let wal_chunk = c.chunks.values().find(|c| c.generation != 0).unwrap();
    assert!(Arc::ptr_eq(&wal_chunk.decoded, retained));
    let wal_addresses = addresses(&wal_chunk.columns, &wal_chunk.seqs, &wal_chunk.meta);
    assert_eq!(wal_addresses, active_addresses);
    assert_eq!(c.count(), 6);
    assert_eq!(
        c.get(&[Pk::Int64(1), Pk::Int64(5)], &["tag".into()])
            .unwrap()
            .rows
            .pks,
        vec![Pk::Int64(1), Pk::Int64(5)]
    );
}

#[test]
fn recovery_requires_a_position_for_live_rows_but_allows_dead_row_placeholders() {
    use crate::storage::recovery::load_committed;
    use crate::{DataDir, Db};
    for force_live in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut rng = Rng(3);
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        db.create_collection("", "c", collection(&mut rng, 2).schema.clone())
            .unwrap();
        db.close();
        let dir = root.path().join("collections/c");
        let mut recovered = load_committed(&dir).unwrap();
        let source = recovered.active_memtable.source;
        recovered.visibility.apply_delete(Pk::Int64(1), 5).unwrap();
        recovered
            .active_memtable
            .apply_data(
                &recovered.schema,
                DecodedData {
                    seqs: vec![1],
                    columns: vec![
                        ColumnData::Int64(vec![1]),
                        ColumnData::FloatVector {
                            dim: 2,
                            values: vec![1.0, 0.0].into(),
                        },
                    ],
                    meta: None,
                },
                &mut recovered.visibility,
            )
            .unwrap();
        // 构造不一致的恢复对象：位图声称有效，但 memtable 未保留这行的位次。
        if force_live {
            recovered
                .visibility
                .apply_row(Pk::Int64(1), 6, source, 0)
                .unwrap();
        }
        let result = Collection::from_recovered("c", recovered, dir);
        if force_live {
            assert!(
                matches!(result, Err(EngineError::Storage(message)) if message.contains("has no memtable position"))
            );
        } else {
            assert_eq!(result.unwrap().count(), 0);
        }
    }
}

#[cfg(feature = "fault-injection")]
#[test]
fn publication_poison_after_committed_manifest_recovers_without_replaying_retained_wal() {
    use crate::storage::{fs_commit, runtime};
    use crate::{DataDir, Db};
    let root = tempfile::tempdir().unwrap();
    let mut rng = Rng(9);
    let db = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    db.create_collection("", "c", collection(&mut rng, 2).schema.clone())
        .unwrap();
    db.insert(
        "",
        "c",
        InsertBatch {
            num_rows: 2,
            columns: vec![
                ("id".into(), InputValues::Int(vec![1, 2])),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: vec![1.0, 0.0, 2.0, 0.0],
                    },
                ),
            ],
        },
    )
    .unwrap();
    let handle = db.collection("", "c").unwrap();
    let mut c = handle.write();
    c.persistent_mut().unwrap().freeze_active(false).unwrap();
    let persistent = c.persistent().unwrap();
    let work = persistent.front().unwrap();
    let dir = persistent.dir.clone();
    let manifest = persistent.manifest.clone();
    let schema = c.schema().clone();
    drop(c);
    fs_commit::inject_manifest_dir_sync_failure_once();
    let outcome = runtime::flush_one(&dir, &manifest, &work, &schema, true).unwrap();
    assert!(matches!(
        outcome.post_commit_error,
        Some(runtime::PostCommitError::Durability(_))
    ));
    assert_eq!(std::fs::read_dir(dir.join("wal")).unwrap().count(), 1);
    let mut mapping = outcome.mapping;
    mapping[0] = None;
    assert!(
        handle
            .write()
            .publish_generation(&work, outcome.manifest, &mapping, outcome.pieces, true)
            .is_err()
    );
    assert!(matches!(
        db.collection("", "c"),
        Err(EngineError::Storage(_))
    ));
    db.close();
    let reopened = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    let recovered = reopened.collection("", "c").unwrap();
    assert_storage_mapping(&recovered.read());
    assert_eq!(recovered.read().count(), 2);
    assert_eq!(
        recovered
            .read()
            .get(&[Pk::Int64(1), Pk::Int64(2)], &[])
            .unwrap()
            .rows
            .pks,
        [Pk::Int64(1), Pk::Int64(2)]
    );
    reopened.close();
}

#[test]
fn committed_ties_use_source_rank_then_original_parquet_row() {
    use crate::{DataDir, Db};
    let root = tempfile::tempdir().unwrap();
    let mut rng = Rng(6);
    let db = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    db.create_collection("", "c", collection(&mut rng, 2).schema.clone())
        .unwrap();
    let rows = |ids: &[i64]| InsertBatch {
        num_rows: ids.len(),
        columns: vec![
            ("id".into(), InputValues::Int(ids.to_vec())),
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 2,
                    values: [1.0, 0.0].repeat(ids.len()),
                },
            ),
        ],
    };
    db.insert("", "c", rows(&[1, 2, 3])).unwrap();
    db.flush_collection("", "c").unwrap();
    db.delete("", "c", &[Pk::Int64(1), Pk::Int64(2)]).unwrap();
    db.insert("", "c", rows(&[4, 5])).unwrap();
    db.flush_collection("", "c").unwrap();
    let handle = db.collection("", "c").unwrap();
    let c = handle.read();
    assert_storage_mapping(&c);
    let first = c.chunks.first_key_value().unwrap().1;
    assert_eq!(first.live.len, 3);
    assert_eq!(
        (first.live.get(0), first.live.get(1), first.live.get(2)),
        (false, false, true)
    );
    let req = SearchRequest {
        anns_field: None,
        vectors: QueryVectors::Dense(vec![vec![1.0, 0.0]]),
        metric_type: Some("L2".into()),
        limit: 10,
        offset: 0,
        output_fields: vec![],
        params: Default::default(),
        negative_top_k: false,
    };
    assert_eq!(
        c.search(req, db.compute()).unwrap().hits[0].rows.pks,
        [Pk::Int64(3), Pk::Int64(4), Pk::Int64(5)]
    );
    drop(c);
    db.close();
}

fn assert_storage_mapping(c: &Collection) {
    let persistent = c.persistent().unwrap();
    let visibility = persistent.visibility.snapshot();
    let mut physical_rows = HashMap::<SourceId, usize>::new();
    let mut live_count = 0;
    for (&id, chunk) in &c.chunks {
        let cursor = physical_rows.entry(chunk.source).or_default();
        assert_eq!(chunk.row_start, *cursor);
        *cursor += chunk.live.len;
        assert_eq!(chunk.seqs.len(), chunk.live.len);
        assert_eq!(chunk.orders.len(), chunk.live.len);
        for row in 0..chunk.live.len {
            assert_eq!(
                visibility.is_live(chunk.source, chunk.row_start + row),
                Some(chunk.live.get(row))
            );
            if chunk.live.get(row) {
                live_count += 1;
                let pk = pk_at(&chunk.columns[c.pk_pos], row);
                let at = *c.pk_index.get(&pk).unwrap();
                assert_eq!((at.chunk, at.row), (id, row));
                let stored = persistent.visibility.latest_data(&pk).unwrap();
                assert_eq!(
                    (stored.source, stored.row, stored.seq),
                    (chunk.source, chunk.row_start + row, chunk.seqs[row])
                );
            }
        }
    }
    assert_eq!(live_count, c.count());
    assert_eq!(live_count, visibility.live_count);
    let committed_sources = c
        .chunks
        .values()
        .filter(|c| c.generation == 0)
        .map(|c| c.source)
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        committed_sources.len(),
        persistent.manifest.partitions["_default"].data_files.len()
    );
}

#[test]
fn row_model_matches_blocks_primary_references_and_storage_after_each_publication() {
    use crate::{DataDir, Db};
    let root = tempfile::tempdir().unwrap();
    let mut rng = Rng(19);
    let template = collection(&mut rng, 2);
    let db = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    db.create_collection("", "c", template.schema.clone())
        .unwrap();
    let handle = db.collection("", "c").unwrap();
    let mut model = HashMap::new();
    let mut previous_snapshots = Vec::new();
    let req = SearchRequest {
        anns_field: None,
        vectors: QueryVectors::Dense(vec![vec![0.0, 0.0]]),
        metric_type: Some("L2".into()),
        limit: 100,
        offset: 0,
        output_fields: vec!["*".into()],
        params: Default::default(),
        negative_top_k: false,
    };
    for step in 0..180 {
        let pk = rng.below(13) as i64;
        if step % 7 == 0 {
            db.delete("", "c", &[Pk::Int64(pk)]).unwrap();
            model.remove(&pk);
        } else {
            let value = step as f32;
            let batch = InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![pk])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![value, 0.0],
                        },
                    ),
                ],
            };
            if step % 3 == 0 {
                db.upsert_with_pk_type("", "c", batch).unwrap();
            } else {
                db.insert("", "c", batch).unwrap();
            }
            model.insert(pk, value);
        }
        if step % 11 == 0 {
            let snapshot = handle.read().read_snapshot();
            let expected = snapshot.search(req.clone(), db.compute()).unwrap();
            previous_snapshots.push((snapshot, expected));
            db.flush_collection("", "c").unwrap();
        }
        let c = handle.read();
        assert_storage_mapping(&c);
        assert_eq!(c.count(), model.len());
        let mut ids: Vec<_> = model.keys().copied().collect();
        ids.sort();
        let pks: Vec<_> = ids.iter().map(|id| Pk::Int64(*id)).collect();
        let actual = c.get(&pks, &["v".into()]).unwrap();
        assert_eq!(actual.rows.pks, pks);
        assert_eq!(
            actual.rows.fields[0].1,
            ColumnData::FloatVector {
                dim: 2,
                values: ids
                    .iter()
                    .flat_map(|id| [model[id], 0.0])
                    .collect::<Vec<f32>>()
                    .into(),
            }
        );
        drop(c);
        for (snapshot, expected) in &previous_snapshots {
            assert_eq!(
                &snapshot.search(req.clone(), db.compute()).unwrap(),
                expected
            );
        }
    }
    db.close();
    let reopened = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    assert_storage_mapping(&reopened.collection("", "c").unwrap().read());
    reopened.close();
}

#[test]
fn bounded_tail_merges_keep_old_blocks_and_do_not_filter_dead_rows() {
    let dim = 32768;
    let mut rng = Rng(11);
    let schema = collection(&mut rng, 2).schema.clone();
    let mut schema = schema;
    schema.fields[1].dim = Some(dim as i64);
    let mut c = Collection::new("c", schema).unwrap();
    let mut snapshots = Vec::new();
    for step in 0..80 {
        c.insert(InsertBatch {
            num_rows: 1,
            columns: vec![
                ("id".into(), InputValues::Int(vec![step % 3])),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim,
                        values: vec![step as f32; dim],
                    },
                ),
            ],
        })
        .unwrap();
        let snapshot = c.read_snapshot();
        assert!(snapshot.chunks.iter().all(|chunk| chunk.live.len <= 32));
        assert_eq!(
            snapshot
                .chunks
                .iter()
                .map(|chunk| chunk.live.len)
                .sum::<usize>(),
            step as usize + 1
        );
        assert!(snapshot.chunks.len() <= (step as usize + 1).div_ceil(32) + 5);
        snapshots.push(snapshot);
    }
    for (step, snapshot) in snapshots.iter().enumerate() {
        assert_eq!(
            snapshot
                .chunks
                .iter()
                .map(|chunk| chunk.live.len)
                .sum::<usize>(),
            step + 1
        );
        assert_eq!(
            snapshot
                .chunks
                .iter()
                .map(|chunk| (0..chunk.live.len)
                    .filter(|&row| chunk.live.get(row))
                    .count())
                .sum::<usize>(),
            (step + 1).min(3)
        );
    }
}

#[test]
fn invalid_publication_mapping_rejects_cached_reads_and_writes_before_changing_sources() {
    use crate::{DataDir, Db};
    for mode in 0..6 {
        let root = tempfile::tempdir().unwrap();
        let mut rng = Rng(5);
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap();
        db.create_collection("", "c", collection(&mut rng, 2).schema.clone())
            .unwrap();
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: 2,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1, 2])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0, 0.0, 2.0, 0.0],
                        },
                    ),
                ],
            },
        )
        .unwrap();
        let handle = db.collection("", "c").unwrap();
        let mut c = handle.write();
        c.persistent_mut().unwrap().freeze_active(false).unwrap();
        let work = c.persistent().unwrap().front().unwrap();
        let materialized = work.table.materialize(c.schema()).unwrap();
        let mut pieces =
            super::decode_pieces(c.schema(), materialized.data.as_ref().unwrap()).unwrap();
        let mut mapping = materialized.mapping;
        match mode {
            0 => mapping.swap(0, 1),
            1 => mapping[0] = Some(8),
            2 => mapping[0] = None,
            3 => {
                mapping.pop();
            }
            4 => pieces[0].norms = FloatBuf::default(),
            _ => pieces[0].data.seqs[0] += 1,
        }
        let manifest = c.persistent().unwrap().manifest.clone();
        let sources: Vec<_> = c.chunks.values().map(|c| c.source).collect();
        let seq = c.next_seq;
        assert!(
            c.publish_generation(&work, manifest.clone(), &mapping, pieces, false)
                .is_err()
        );
        assert_eq!(c.persistent().unwrap().manifest, manifest);
        assert_eq!(
            c.chunks.values().map(|c| c.source).collect::<Vec<_>>(),
            sources
        );
        assert!(matches!(c.require_loaded(), Err(EngineError::Storage(_))));
        drop(c);
        assert!(matches!(
            db.collection("", "c"),
            Err(EngineError::Storage(_))
        ));
        assert!(matches!(
            db.delete("", "c", &[Pk::Int64(1)]),
            Err(EngineError::Storage(_))
        ));
        assert_eq!(handle.read().next_seq, seq);
        db.close();
    }
}

#[test]
fn snapshots_share_columns_and_only_pin_get_matches() {
    let mut rng = Rng(7);
    let mut c = collection(&mut rng, 2);
    let snapshot = c.read_snapshot();
    assert_eq!(snapshot.chunks.len(), c.chunks.len());
    for (old, current) in snapshot.chunks.iter().zip(c.chunks.values()) {
        assert!(Arc::ptr_eq(&old.data, &current.data));
    }
    let at = *c.pk_index.get(&Pk::Int64(1)).unwrap();
    let get = c
        .prepare_get(&[Pk::Int64(1), Pk::Int64(1), Pk::Int64(-1)], &[])
        .unwrap();
    assert_eq!(get.snapshot.chunks.len(), 1);
    assert_eq!(get.refs.len(), 2);
    assert!(Arc::ptr_eq(
        &get.snapshot.chunks[0].data,
        &c.chunks[&at.chunk].data
    ));
    c.delete_at_seq(&[Pk::Int64(1)], c.next_seq, None).unwrap();
    assert!(!c.chunks[&at.chunk].live.get(at.row));
    assert!(snapshot.chunks[at.chunk].live.get(at.row));
    assert!(Arc::ptr_eq(
        &snapshot.chunks[at.chunk].data,
        &c.chunks[&at.chunk].data
    ));
    assert_eq!(get.read().rows.pks, [Pk::Int64(1), Pk::Int64(1)]);
    assert!(
        c.prepare_get(&[Pk::Int64(-1)], &[])
            .unwrap()
            .snapshot
            .chunks
            .is_empty()
    );
}

use std::num::NonZeroUsize;

use crate::data::{InputValues, InsertBatch};
use crate::schema::FieldSchema;

struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        self.next() as usize % n
    }
}

fn collection(rng: &mut Rng, dim: usize) -> Collection {
    let schema = CollectionSchema {
        functions: Vec::new(),
        fields: vec![
            FieldSchema {
                is_primary: true,
                ..FieldSchema::new("id", DataType::Int64)
            },
            FieldSchema {
                dim: Some(dim as i64),
                ..FieldSchema::new("v", DataType::FloatVector)
            },
        ],
        enable_dynamic_field: false,
        properties: Vec::new(),
    };
    let mut c = Collection::new("c", schema).unwrap();
    let insert = |c: &mut Collection, rng: &mut Rng, pks: Vec<i64>| {
        // 取值很少的分量制造大量并列，偶尔插入 NaN、±inf 与 ±0 分量。
        let values = (0..pks.len() * dim)
            .map(|_| special_or(rng, 40, |r| (r % 4) as f32 - 1.5))
            .collect();
        c.insert(InsertBatch {
            num_rows: pks.len(),
            columns: vec![
                ("id".to_owned(), InputValues::Int(pks)),
                ("v".to_owned(), InputValues::FloatVector { dim, values }),
            ],
        })
        .unwrap();
    };
    // 第一批随后被整批覆盖：行块中可能没有任何存活行。
    insert(&mut c, rng, (0..20).collect());
    insert(&mut c, rng, (0..20).collect());
    for _ in 0..rng.below(8) {
        let n = rng.below(40);
        let pks = (0..n).map(|_| rng.below(200) as i64).collect::<Vec<_>>();
        let mut seen = std::collections::HashSet::new();
        let pks = pks.into_iter().filter(|p| seen.insert(*p)).collect();
        insert(&mut c, rng, pks);
    }
    c
}

/// 每个分量只取一次随机数：前 5 个取值依次给 NaN（带 payload）、±inf、±0，其余由 `finite`
/// 给出有限值。随机数的消耗与只生成有限值时相同，共用本辅助函数的用例的数据布局不变。
fn special_or(rng: &mut Rng, range: usize, finite: impl Fn(usize) -> f32) -> f32 {
    match rng.below(range) {
        0 => f32::from_bits(0x7fc0_0123),
        1 => f32::INFINITY,
        2 => f32::NEG_INFINITY,
        3 => -0.0,
        4 => 0.0,
        r => finite(r),
    }
}

/// 与独立参照比较时的分数键：NaN 的符号与 payload 不受保证（见 flat 模块说明），
/// 只要求仍是 NaN；其余分数逐位比较。
fn nan_equivalent(score: f32) -> u32 {
    if score.is_nan() {
        f32::NAN.to_bits()
    } else {
        score.to_bits()
    }
}

/// 独立的参照：每个存活行逐个打分，按名次稳定排序（扫描顺序即位置顺序）。
fn reference(c: &Collection, req: &SearchRequest, metric: Metric) -> Vec<Vec<(u32, Pk)>> {
    let QueryVectors::Dense(vectors) = &req.vectors else {
        unreachable!()
    };
    vectors
        .iter()
        .map(|v| {
            let q = flat::Query::new(metric, v);
            let mut scored = Vec::new();
            for chunk in c.chunks.values() {
                let (dim, values, _) = vector_values(&chunk.columns[c.vector_pos.unwrap()]);
                for row in 0..chunk.live.len {
                    if chunk.live.get(row) {
                        let cand = &values[row * dim..(row + 1) * dim];
                        let pk = pk_at(&chunk.columns[c.pk_pos], row);
                        scored.push((q.score(cand, flat::norm(cand)), chunk.orders[row], pk));
                    }
                }
            }
            scored.sort_by(|a, b| flat::rank(metric, a.0, b.0).then(a.1.cmp(&b.1)));
            scored
                .into_iter()
                .take(req.limit.saturating_add(req.offset))
                .skip(req.offset)
                .map(|(s, _, pk)| (nan_equivalent(s), pk))
                .collect()
        })
        .collect()
}

/// 布尔树的按块求值（`filter_source`）：同源多块中只要一块出错就整体回到整源路径，报错与整源遍历顺序下
/// 的第一个越界值相同，不会只报某一块、也不会把其余块的部分结果当作成功；越界值只在已删除的行上时成功。
#[test]
fn chunked_filter_falls_back_to_source_order_when_any_chunk_fails() {
    let schema = CollectionSchema {
        functions: Vec::new(),
        fields: vec![
            FieldSchema {
                is_primary: true,
                ..FieldSchema::new("id", DataType::Int64)
            },
            FieldSchema {
                dim: Some(1),
                ..FieldSchema::new("v", DataType::FloatVector)
            },
            FieldSchema::new("age", DataType::Int64),
        ],
        enable_dynamic_field: false,
        properties: Vec::new(),
    };
    // 2^53 + 1 与 2^53 + 3 都不能精确转成 double，与浮点字面量比较时报出该值。
    let build = |batches: &[&[(i64, i64)]]| {
        let mut c = Collection::new("c", schema.clone()).unwrap();
        for rows in batches {
            c.insert(InsertBatch {
                num_rows: rows.len(),
                columns: vec![
                    (
                        "id".to_owned(),
                        InputValues::Int(rows.iter().map(|r| r.0).collect()),
                    ),
                    (
                        "v".to_owned(),
                        InputValues::FloatVector {
                            dim: 1,
                            values: vec![0.0; rows.len()],
                        },
                    ),
                    (
                        "age".to_owned(),
                        InputValues::Int(rows.iter().map(|r| r.1).collect()),
                    ),
                ],
            })
            .unwrap();
        }
        c
    };
    let first: &[(i64, i64)] = &[(1, 1), (2, 9_007_199_254_740_995), (3, 3)];
    let second: &[(i64, i64)] = &[(4, 4), (5, 9_007_199_254_740_993), (6, 6)];
    let expr = "age > 0.5 or age == 1";
    let split = build(&[first, second])
        .read_snapshot()
        .query(expr, &[], None, 0)
        .unwrap_err();
    let whole = build(&[&[first, second].concat()])
        .read_snapshot()
        .query(expr, &[], None, 0)
        .unwrap_err();
    assert_eq!(split.to_string(), whole.to_string());
    assert!(split.to_string().contains("9007199254740995"), "{split}");
    // 越界值只在第二块：第一块单独成功，结果仍是整源的报错。
    let late = build(&[&[(1, 1), (3, 3)], second])
        .read_snapshot()
        .query(expr, &[], None, 0)
        .unwrap_err();
    assert!(late.to_string().contains("9007199254740993"), "{late}");
    let mut dead = build(&[first, second]);
    dead.delete_from_db(&[Pk::Int64(2), Pk::Int64(5)]).unwrap();
    assert_eq!(
        dead.read_snapshot()
            .query(expr, &[], None, 0)
            .unwrap()
            .rows
            .pks,
        [Pk::Int64(1), Pk::Int64(3), Pk::Int64(4), Pk::Int64(6)]
    );
}

/// Query 有 limit 时的快路径：`presorted` 成立的块序下，按收集顺序取前 end 条与原先「稳定排序再截断」
/// 逐位相同；随机块里有乱序、重叠、相接与非原始代，判定两种结果都要出现。
#[test]
fn presorted_chunks_take_the_same_rows_as_a_stable_sort() {
    let mut rng = Rng(0x2468_ace1);
    let (mut fast, mut slow) = (0, 0);
    for _ in 0..2000 {
        let mut spans = Vec::new();
        let mut start: usize = 0;
        for _ in 0..rng.below(5) {
            // 多数相接递增，少数回退或重叠，偶尔换源名次或非原始代。
            start = match rng.below(6) {
                0 => start.saturating_sub(rng.below(8)),
                _ => start + rng.below(3),
            };
            let rows = rng.below(70);
            spans.push((rng.below(4) / 3, u64::from(rng.below(10) == 0), start, rows));
            start += rows;
        }
        let mut refs = Vec::new();
        for (chunk, &(_, generation, start, rows)) in spans.iter().enumerate() {
            for row in 0..rows {
                if rng.below(3) == 0 {
                    continue;
                }
                // 非原始代的位次来自 `orders`，与行号无关。
                let order = if generation == 0 {
                    start + row
                } else {
                    rng.below(300)
                };
                refs.push(RowRef {
                    order: order as u64,
                    chunk,
                    row,
                });
            }
        }
        if !presorted(spans.iter().copied()) {
            slow += 1;
            continue;
        }
        fast += 1;
        let mut expected = refs.clone();
        expected.sort_by_key(|r| (spans[r.chunk].0, r.order));
        for end in [
            1,
            2,
            refs.len().max(1),
            refs.len() + 1,
            1 + rng.below(refs.len().max(1)),
        ] {
            let pos = |v: &[RowRef]| {
                v.iter()
                    .take(end)
                    .map(|r| (r.chunk, r.row))
                    .collect::<Vec<_>>()
            };
            assert_eq!(pos(&refs), pos(&expected), "spans={spans:?} end={end}");
        }
    }
    assert!(fast > 100 && slow > 100, "fast={fast} slow={slow}");
}

/// 0005「验证」：行块边界落在 chunk 内部、行块中没有存活行、各种查询条数与 limit / offset、
/// 并列、±0、±inf 与 NaN 下，各行块划分与线程数的结果与串行、与逐条打分的独立参照都逐位相同。
/// NaN 只要求同为 NaN（[`nan_equivalent`]）：一片查询的条数决定走哪个批量核，随切片而变，
/// 而 NaN 的符号与 payload 随代码生成而变，对外不作保证（flat.rs 模块说明）。
#[test]
fn parallel_search_matches_serial_reference() {
    let mut rng = Rng(0x1234_5678);
    let pools = [1, 3].map(|n| Compute::new(NonZeroUsize::new(n).unwrap()).unwrap());
    for case in 0..400 {
        // 33 维有两段完整的 16 路累加，单条核与批量核的 NaN 位模式可在此分叉。
        let dim = [1, 3, 17, 33][case % 4];
        let c = collection(&mut rng, dim);
        let metric = [Metric::L2, Metric::Ip, Metric::Cosine][rng.below(3)];
        // 70 条：固定块长时每波 MIN_WAVE_GROUPS 组、分多波，最后一波带不满一组的余数；
        // Auto 时一波放下全部查询。
        // 70 条配 limit 500 或 offset 500 时，候选数与查询数 × take 达到 PARALLEL_MERGE_MIN，
        // 覆盖并行合并与并行收尾；其余组合走串行合并与收尾。
        let nq = [1, 3, 4, 5, 9, 70][rng.below(6)];
        let (limit, offset) =
            [(0, 0), (1, 0), (5, 2), (10, 0), (3, 40), (500, 0), (7, 500)][rng.below(7)];
        let vectors = (0..nq)
            .map(|_| {
                (0..dim)
                    .map(|_| special_or(&mut rng, 20, |r| (r % 4) as f32 - 1.5))
                    .collect()
            })
            .collect();
        let req = SearchRequest {
            anns_field: None,
            vectors: QueryVectors::Dense(vectors),
            metric_type: Some(metric.as_str().to_owned()),
            limit,
            offset,
            output_fields: Vec::new(),
            params: Default::default(),
            negative_top_k: false,
        };
        let expected = reference(&c, &req, metric);
        let run = |pool, blocking| -> Vec<Vec<(u32, Pk)>> {
            c.search_in_blocks(req.clone(), pool, blocking)
                .unwrap()
                .hits
                .iter()
                .map(|h| {
                    h.scores
                        .iter()
                        .map(|s| nan_equivalent(*s))
                        .zip(h.rows.pks.iter().cloned())
                        .collect()
                })
                .collect()
        };
        // 单线程、单个行块即串行计算。
        let serial = run(&pools[0], Blocking::Fixed(usize::MAX));
        assert_eq!(serial, expected, "case {case}, serial");
        // Auto 用很小的基础块长，让测试规模的集合也经过 scoped_rows_per_block 的放大与块数下限。
        let blockings = [1, 2, 7, 64, 10_000]
            .map(Blocking::Fixed)
            .into_iter()
            .chain([1, 3].map(Blocking::Auto));
        for blocking in blockings {
            for pool in &pools {
                let got = run(pool, blocking);
                assert_eq!(got, serial, "case {case}, {blocking:?}");
            }
        }
    }
}

/// 0005「top-k 的范围」：小 take 不改变切分；大 take 时块至少是 take 的 64 倍，
/// 但查询组少时仍保留足以填满计算池的块数。
#[test]
fn scoped_rows_per_block_grows_with_take_but_keeps_the_pool_busy() {
    let base = BLOCK_ELEMS / 128;
    // 128 维、100 万行、16 线程：limit 10 / 100 不变。
    assert_eq!(scoped_rows_per_block(base, 10, 1_000_000, 16, 1000), base);
    assert_eq!(scoped_rows_per_block(base, 100, 1_000_000, 16, 1000), base);
    // limit 1000：块为 64 000 行；nq 1 时块数不少于线程数（62 500 行，16 块）。
    assert_eq!(
        scoped_rows_per_block(base, 1000, 1_000_000, 16, 1000),
        64_000
    );
    assert_eq!(scoped_rows_per_block(base, 1000, 1_000_000, 16, 1), 62_500);
    // 10 万行：nq 1000 时 2 块，由查询切片填满计算池；nq 8（2 组）时至少 8 块。
    assert_eq!(scoped_rows_per_block(base, 1000, 100_000, 16, 1000), 64_000);
    assert_eq!(scoped_rows_per_block(base, 1000, 100_000, 16, 8), 12_500);
    // 行数少于基础块时不变；极大的 take 不溢出。
    assert_eq!(scoped_rows_per_block(base, 1000, 5_000, 16, 1), base);
    assert_eq!(
        scoped_rows_per_block(base, usize::MAX, 1_000_000, 1, 1),
        1_000_000
    );
}

/// 0005「查询组分波提交」：每波的查询组数只由线程数与块数决定，同时存活的候选数与查询条数无关。
#[test]
fn groups_per_wave_fills_the_pool_without_depending_on_nq() {
    // 小 limit：在候选预算内放到上限。
    assert_eq!(groups_per_wave(10, 123, 10, 4), 4);
    assert_eq!(groups_per_wave(10, 13, 10, 4), 4);
    assert_eq!(groups_per_wave(1, 0, 10, 4), 4);
    // 预算只够几组时按预算。
    assert_eq!(groups_per_wave(10, 123, 1024, 4), 1);
    assert_eq!(groups_per_wave(10, 13, 1024, 4), 4);
    // 大 limit：预算不够一组，退回只填满计算池。
    assert_eq!(groups_per_wave(10, 123, 16384, 4), 1);
    assert_eq!(groups_per_wave(10, 3, 16384, 4), 4);
    assert_eq!(groups_per_wave(10, 1, 16384, 4), 10);
    assert_eq!(groups_per_wave(10, 1, usize::MAX, 4), 10);
    // 工作量允许更多组时仍受候选预算约束。
    assert_eq!(groups_per_wave(16, 4, 10, 80), 80);
    assert_eq!(groups_per_wave(16, 4, 10, usize::MAX), 512);
}

/// 一波的工作量有上限：大集合维持原来的组数，数据少或维度低时放大；维度很低时按下限计。
#[test]
fn a_wave_grows_until_it_holds_enough_work() {
    assert_eq!(max_wave_groups(16, 1_000_000, 128), MIN_WAVE_GROUPS);
    assert_eq!(max_wave_groups(16, 1_000_000, 768), MIN_WAVE_GROUPS);
    assert_eq!(max_wave_groups(16, 1_000_000, 32), 8);
    assert_eq!(max_wave_groups(16, 100_000, 32), 83);
    assert_eq!(max_wave_groups(16, 100_000, 8), 83);
    // 随线程数成比例：一波的时长不随线程数变化。
    assert_eq!(max_wave_groups(8, 100_000, 32), 41);
    assert_eq!(max_wave_groups(1, 100_000, 32), 5);
    assert_eq!(
        max_wave_groups(1, 0, 8),
        WAVE_ELEMS / (flat::BATCH * DIM_FLOOR)
    );
    assert_eq!(max_wave_groups(16, usize::MAX, 8), MIN_WAVE_GROUPS);
}

/// 块长按维度定，维度很低时按下限计：否则 10 万行 8 维只有一块，查询少时填不满计算池。
#[test]
fn low_dimensions_do_not_make_longer_blocks() {
    let mut rng = Rng(0x5eed_0010);
    for (dim, rows) in [(1, 32_768), (8, 32_768), (32, 32_768), (33, 31_775)] {
        let blocking = collection(&mut rng, dim).read_snapshot().blocking(None);
        assert!(
            matches!(blocking, Blocking::Auto(r) if r == rows),
            "{dim}: {blocking:?}"
        );
    }
}

/// 均分不改变块数，各块相差不到一块的零头。
#[test]
fn even_blocks_keep_the_count_and_drop_the_tiny_tail() {
    assert_eq!(even_blocks(100_000, 32_768), 25_000);
    assert_eq!(even_blocks(1, 32_768), 1);
    assert_eq!(even_blocks(0, 32_768), 1);
    for scanned in [1, 7, 8192, 99_999, 1_000_000] {
        for rows in [1, 3, 8192, 32_768, usize::MAX] {
            let even = even_blocks(scanned, rows);
            assert!(even <= rows.max(1));
            assert_eq!(
                scanned.div_ceil(even),
                scanned.div_ceil(rows),
                "{scanned} {rows}"
            );
        }
    }
}

/// 整组拒绝只在每个分数都严格更差时成立：并列、NaN、±0 与尚无门槛都交给逐个判定。
#[test]
fn a_group_is_rejected_only_when_every_score_is_strictly_worse() {
    for (metric, better, worse) in [(Metric::L2, 1.0, 3.0), (Metric::Ip, 3.0, 1.0)] {
        let mut top = TopK::new(metric, 1);
        assert!(!top.rejects_all(&[worse; flat::PACK]));
        let at = |row| {
            RankedRow::dense(
                0,
                RowRef {
                    order: row as u64,
                    chunk: 0,
                    row,
                },
            )
        };
        for row in 0..64 {
            top.push(2.0, || at(row));
        }
        assert!(top.rejects_all(&[worse; flat::PACK]));
        for i in 0..flat::PACK {
            for odd in [better, 2.0, f32::NAN] {
                let mut scores = [worse; flat::PACK];
                scores[i] = odd;
                assert!(!top.rejects_all(&scores), "{metric:?} {i} {odd}");
            }
        }
    }
    let mut top = TopK::new(Metric::L2, 1);
    for row in 0..64 {
        top.push(0.0, || {
            RankedRow::dense(
                0,
                RowRef {
                    order: row as u64,
                    chunk: 0,
                    row,
                },
            )
        });
    }
    assert!(!top.rejects_all(&[-0.0; flat::PACK]));
}

/// 一波中同时存活的候选数不超过 max(只填满计算池时的数量, WAVE_CANDIDATES)，与 nq 无关。
#[test]
fn wave_candidates_stay_within_the_budget() {
    for threads in [1usize, 2, 4, 10, 16, 64] {
        for blocks in [1usize, 2, 3, 13, 48, 123, 1221] {
            for take in [0usize, 1, 10, 100, 1000, 16384, 1 << 20] {
                let keep = (take * 2).max(64);
                let fill = threads.div_ceil(blocks);
                let per_wave = groups_per_wave(threads, blocks, take, usize::MAX);
                assert!(per_wave >= fill, "{threads} {blocks} {take}");
                let alive = per_wave * flat::BATCH * blocks * keep;
                let bound = (fill * flat::BATCH * blocks * keep).max(WAVE_CANDIDATES);
                assert!(
                    alive <= bound,
                    "{threads} {blocks} {take}: {alive} > {bound}"
                );
            }
        }
    }
}

/// 图检索一波中同时存活的候选数不超过 max(只填满计算池时的数量, WAVE_CANDIDATES)，与 nq 无关（0005）。
#[test]
fn graph_wave_candidates_stay_within_the_budget() {
    for threads in [1usize, 2, 4, 10, 16, 64] {
        for segments in [1usize, 2, 3, 13, 48, 1221] {
            for take in [0usize, 1, 10, 100, 999, 16384, 1 << 20] {
                let keep = (take * 2).max(64);
                let fill = threads.div_ceil(segments);
                let per_wave = graph_queries_per_wave(threads, segments, take);
                assert!(per_wave >= fill, "{threads} {segments} {take}");
                let alive = per_wave * segments * keep;
                let bound = (fill * segments * keep).max(WAVE_CANDIDATES);
                assert!(
                    alive <= bound,
                    "{threads} {segments} {take}: {alive} > {bound}"
                );
            }
        }
    }
    // 评审举的例子：10 段、take 999，一波不再是全部查询。
    assert_eq!(graph_queries_per_wave(10, 10, 999), 26);
}

/// 片按顺序覆盖整波、起点对齐到 BATCH；块数少于线程数时叶子数（片数 × 块数）填满计算池。
#[test]
fn wave_slices_fill_the_pool_when_blocks_are_few() {
    for threads in [1usize, 2, 10, 16, 64] {
        for blocks in [1usize, 2, 3, 13, 48] {
            for (start, len) in [
                (0usize, 1usize),
                (0, 4),
                (0, 5),
                (8, 16),
                (16, 70),
                (0, 1000),
            ] {
                let wave = start..start + len;
                let slices: Vec<_> = wave_slices(wave.clone(), threads, blocks).collect();
                let mut next = wave.start;
                for slice in &slices {
                    assert_eq!(slice.start, next);
                    assert_eq!(slice.start % flat::BATCH, 0);
                    assert!(!slice.is_empty());
                    next = slice.end;
                }
                assert_eq!(next, wave.end);
                let groups = len.div_ceil(flat::BATCH);
                let want = (groups * blocks).min((2 * threads).max(blocks));
                assert!(
                    slices.len() * blocks >= want,
                    "{threads} {blocks} {len}: {} slices",
                    slices.len()
                );
                assert!(slices.len() <= groups);
            }
        }
    }
}

/// TopK 与「对全部分数按名次稳定排序、取前 take 个」逐位相同：并列、±0、±inf、NaN（含负 NaN）都覆盖。
#[test]
fn top_k_matches_stable_sort() {
    let mut x = 0x9e37_79b9_u32;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    let palette = [
        0.0,
        -0.0,
        1.0,
        1.0,
        2.5,
        -3.0,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        -f32::NAN,
    ];
    for case in 0..3000 {
        let metric = [Metric::L2, Metric::Ip, Metric::Cosine][case % 3];
        let n = (next() % 300) as usize;
        let scored: Vec<(f32, RankedRow)> = (0..n)
            .map(|i| {
                let r = next();
                let score = if r % 4 == 0 {
                    palette[(r / 4) as usize % palette.len()]
                } else {
                    (r % 17) as f32 / 4.0
                };
                (
                    score,
                    RankedRow {
                        source_rank: 0,
                        exact: 0,
                        first_hit: 0,
                        at: RowRef {
                            order: i as u64,
                            chunk: i / 50,
                            row: i % 50,
                        },
                    },
                )
            })
            .collect();
        let take = match case % 5 {
            0 => 0,
            1 => n,
            2 => n + 3,
            _ => (next() % 80) as usize,
        };
        let mut expected = scored.clone();
        expected.sort_by(|a, b| flat::rank(metric, a.0, b.0));
        expected.truncate(take);
        let mut top = TopK::new(metric, take);
        for (s, pos) in &scored {
            top.push(*s, || *pos);
        }
        let got = top.finish();
        let bits =
            |v: &[(f32, RankedRow)]| v.iter().map(|(s, p)| (s.to_bits(), *p)).collect::<Vec<_>>();
        assert_eq!(bits(&got), bits(&expected), "case {case}");
    }
}

#[test]
fn top_k_reads_position_only_when_score_can_reach_the_bound() {
    let position = |source_rank, order| RankedRow {
        source_rank,
        exact: 0,
        first_hit: 0,
        at: RowRef {
            order,
            chunk: 1,
            row: 2,
        },
    };
    let bound_pos = position(3, 9);
    let earlier = position(2, 99);
    let later = position(4, 0);
    for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
        let (better, worse) = if metric.higher_is_better() {
            (2.0, 0.0)
        } else {
            (0.0, 2.0)
        };
        for (bound, score, pos, reads, accepted) in [
            (1.0, worse, earlier, false, false),
            (1.0, better, later, true, true),
            (1.0, 1.0, earlier, true, true),
            (1.0, 1.0, bound_pos, true, false),
            (1.0, 1.0, later, true, false),
            (0.0, -0.0, earlier, true, true),
            (-0.0, 0.0, later, true, false),
            (1.0, f32::NAN, earlier, false, false),
            (f32::NAN, 1.0, later, true, true),
            (f32::NAN, -f32::NAN, earlier, true, true),
            (f32::NAN, f32::NAN, later, true, false),
            (f32::INFINITY, f32::INFINITY, earlier, true, true),
        ] {
            let mut top = TopK::new(metric, 1);
            top.candidates.push((bound, bound_pos));
            top.bound = Some((bound, bound_pos));
            let called = std::cell::Cell::new(false);
            top.push(score, || {
                called.set(true);
                pos
            });
            assert_eq!(called.get(), reads, "{metric:?}: {score} / {bound}");
            assert_eq!(top.candidates.len(), 1 + usize::from(accepted));
        }
        TopK::new(metric, 0).push(1.0, || panic!("zero take must not read a position"));
        let mut unbounded = TopK::new(metric, 1);
        unbounded.push(f32::NAN, || earlier);
        assert_eq!(unbounded.candidates[0].1, earlier);
    }
}

#[test]
fn top_k_keeps_full_source_and_position_order_with_lazy_candidates() {
    let mut rng = Rng(0x8765_4321);
    for metric in [Metric::L2, Metric::Ip, Metric::Cosine] {
        for take in [0, 1, 10, 65, 500] {
            let palette = [
                0.0,
                -0.0,
                1.0,
                -1.0,
                f32::INFINITY,
                f32::NEG_INFINITY,
                f32::NAN,
                -f32::NAN,
            ];
            let scored: Vec<_> = (0..300)
                .map(|row| {
                    (
                        palette[rng.below(palette.len())],
                        RankedRow {
                            source_rank: rng.below(5),
                            exact: 0,
                            first_hit: 0,
                            at: RowRef {
                                order: rng.below(20) as u64,
                                chunk: rng.below(4),
                                row,
                            },
                        },
                    )
                })
                .collect();
            let mut expected = scored.clone();
            // 保留原先的完整比较，避免模型复用被优化的推入或懒比较。
            expected.sort_by(|a, b| flat::rank(metric, a.0, b.0).then(a.1.cmp(&b.1)));
            expected.truncate(take);
            let mut top = TopK::new(metric, take);
            for (score, pos) in scored {
                top.push(score, || pos);
            }
            let bits = |rows: &[(f32, RankedRow)]| {
                rows.iter()
                    .map(|(s, p)| (s.to_bits(), *p))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                bits(&top.finish()),
                bits(&expected),
                "{metric:?}, take={take}"
            );
        }
    }
}

/// 0030：已提交块的倒排在首次检索时缓存；release、create_index、drop_index 后清空并重建。
/// 作废前取的快照晚到的构建结果不写回槽位（代号已变）。
/// rerank 链的入口只对 BM25 取负（3.x `hit_score_for_chain`）：BM25 的对外距离是 `-score`，链要正分；
/// IP 的对外分数原样进入链。同一组行、同一组正分，两种度量进入链后的分数与次序相同。
#[test]
fn chain_input_negates_only_bm25_distances() {
    use crate::rerank::chain::{L2Function, Tail};
    let mut c = Collection::new(
        "c",
        CollectionSchema {
            fields: vec![
                FieldSchema {
                    is_primary: true,
                    ..FieldSchema::new("id", DataType::Int64)
                },
                FieldSchema {
                    dim: Some(1),
                    ..FieldSchema::new("v", DataType::FloatVector)
                },
            ],
            ..Default::default()
        },
    )
    .unwrap();
    c.insert(InsertBatch {
        num_rows: 2,
        columns: vec![
            ("id".into(), InputValues::Int(vec![1, 2])),
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 1,
                    values: vec![1.0, 2.0],
                },
            ),
        ],
    })
    .unwrap();
    let compute = Compute::new(std::num::NonZeroUsize::MIN).unwrap();
    let snapshot = c.read_snapshot();
    let ip = snapshot
        .rank_route(
            SearchRequest {
                anns_field: None,
                vectors: QueryVectors::Dense(vec![vec![1.0]]),
                metric_type: Some("IP".into()),
                limit: 10,
                offset: 0,
                output_fields: Vec::new(),
                params: Map::new(),
                negative_top_k: false,
            },
            &compute,
            RouteFilter {
                expr: "",
                timezone: &crate::timezone::TimezoneSource::none(),
                boost: None,
            },
        )
        .unwrap();
    assert_eq!(ip.0.queries[0].scores, vec![2.0, 1.0]);
    let mut bm25 = RouteRanking(Ranking {
        projection: ip.0.projection.clone(),
        metric: Some(Metric::Bm25),
        queries: ip
            .0
            .queries
            .iter()
            .map(|q| Ranked {
                refs: q.refs.clone(),
                scores: q.scores.iter().map(|s| -s).collect(),
                group_values: None,
                public: None,
                ids: None,
            })
            .collect(),
        boosted: false,
    });
    let merged = |route: &RouteRanking, normalize: bool| {
        let result = hybrid_merge(
            &snapshot.schema,
            &[(&snapshot, route)],
            HybridMerge::Function(&L2Function::Weighted {
                weights: vec![1.0],
                normalize,
            }),
            Tail {
                limit: 10,
                offset: 0,
                group: None,
            },
            &[],
        )
        .unwrap();
        let hits = &result.hits[0];
        (hits.rows.pks.clone(), hits.public_scores.clone().unwrap())
    };
    let (pks, scores) = merged(&bm25, false);
    assert_eq!(pks, vec![Pk::Int64(2), Pk::Int64(1)]);
    assert_eq!(scores, vec![2.0, 1.0]);
    assert_eq!(merged(&ip, false), (pks.clone(), scores));
    // 归一化：BM25 是 `2·atan(x)/π`，IP 是 `0.5 + atan(x)/π`。
    let pi = std::f64::consts::PI;
    assert_eq!(
        merged(&bm25, true).1,
        vec![2.0 * 2f64.atan() / pi, 2.0 * 1f64.atan() / pi]
    );
    assert_eq!(
        merged(&ip, true).1,
        vec![0.5 + 2f64.atan() / pi, 0.5 + 1f64.atan() / pi]
    );
    // 有 boost 时链读 `public`（已是对外距离），同样取负。
    bm25.0.queries[0].public = Some(vec![-4.0, -3.0]);
    assert_eq!(merged(&bm25, false).1, vec![4.0, 3.0]);
}

#[test]
fn sparse_postings_cache_follows_release_and_index_changes() {
    use crate::{Compute, DataDir, Db};
    let root = tempfile::tempdir().unwrap();
    let db = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
    )
    .unwrap();
    db.create_collection(
        "",
        "c",
        CollectionSchema {
            fields: vec![
                FieldSchema {
                    is_primary: true,
                    ..FieldSchema::new("id", DataType::Int64)
                },
                FieldSchema::new("sp", DataType::SparseFloatVector),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    for id in [1, 2] {
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![id])),
                    (
                        "sp".into(),
                        InputValues::SparseFloatVector(vec![vec![(1, id as f32)]]),
                    ),
                ],
            },
        )
        .unwrap();
        db.flush_collection("", "c").unwrap();
    }
    let handle = db.collection("", "c").unwrap();
    let search = |snapshot: &ReadSnapshot| {
        let result = snapshot
            .search(
                SearchRequest {
                    anns_field: Some("sp".into()),
                    vectors: QueryVectors::Sparse(vec![vec![(1, 1.0)]]),
                    metric_type: None,
                    limit: 10,
                    offset: 0,
                    output_fields: Vec::new(),
                    params: Map::new(),
                    negative_top_k: false,
                },
                db.compute(),
            )
            .unwrap();
        result.hits[0].scores.clone()
    };
    let cached = || {
        handle
            .read()
            .chunks
            .values()
            .filter(|chunk| chunk.data.sparse.get(1).is_some())
            .count()
    };
    let index = || IndexRequest {
        index_type: "SPARSE_INVERTED_INDEX".into(),
        metric_type: Some("IP".into()),
        params: Map::new(),
        search_params: Map::new(),
    };
    assert_eq!(cached(), 0);
    assert_eq!(search(&handle.read().read_snapshot()), vec![2.0, 1.0]);
    assert_eq!(cached(), 2);
    // 命中缓存的检索结果不变。
    assert_eq!(search(&handle.read().read_snapshot()), vec![2.0, 1.0]);

    db.create_index("", "c", "sp", index()).unwrap();
    assert_eq!(cached(), 0);
    assert_eq!(search(&handle.read().read_snapshot()), vec![2.0, 1.0]);
    assert_eq!(cached(), 2);

    handle.write().release();
    assert_eq!(cached(), 0);
    db.drop_index("", "c", "sp", "").unwrap();
    assert_eq!(cached(), 0);
    handle.write().load().unwrap();
    // 作废之前取的快照：它的构建结果不写回。
    let stale = handle.read().read_snapshot();
    handle.write().release();
    assert_eq!(search(&stale), vec![2.0, 1.0]);
    assert_eq!(cached(), 0);
    assert_eq!(search(&handle.read().read_snapshot()), vec![2.0, 1.0]);
    assert_eq!(cached(), 2);
    db.close();
}

#[test]
fn active_chunks_share_decoded_arc_across_cascade_merges_and_drop_old_batches() {
    use crate::{Compute, DataDir, Db};
    let root = tempfile::tempdir().unwrap();
    let db = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    let mut pk = FieldSchema::new("id", DataType::Int64);
    pk.is_primary = true;
    let mut vec_f = FieldSchema::new("v", DataType::FloatVector);
    vec_f.dim = Some(2);
    let schema = CollectionSchema {
        fields: vec![
            pk,
            vec_f,
            FieldSchema::new("tag", DataType::VarChar),
            FieldSchema::new("j", DataType::Json),
        ],
        enable_dynamic_field: true,
        ..Default::default()
    };
    db.create_collection("", "c", schema).unwrap();
    let handle = db.collection("", "c").unwrap();
    let make_batch = |ids: &[i64], tags: &[&str], json_vals: &[&[u8]], ver: i64| InsertBatch {
        num_rows: ids.len(),
        columns: vec![
            ("id".into(), InputValues::Int(ids.to_vec())),
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 2,
                    values: ids.iter().flat_map(|&i| [i as f32, ver as f32]).collect(),
                },
            ),
            (
                "tag".into(),
                InputValues::Str(tags.iter().map(|s| (*s).to_owned()).collect()),
            ),
            (
                "j".into(),
                InputValues::Json(json_vals.iter().map(|b| (*b).to_vec()).collect()),
            ),
            (
                "dyn_k".into(),
                InputValues::Int(ids.iter().map(|i| i * 100 + ver).collect()),
            ),
        ],
    };
    let assert_shared = |col: &Collection| {
        let p = col.persistent().unwrap();
        let active_source = p.active.source;
        let active_chunks: Vec<_> = col
            .chunks
            .values()
            .filter(|c| c.source == active_source)
            .collect();
        let mem_batches = p.active.read_batches();
        assert_eq!(active_chunks.len(), mem_batches.len());
        for (chunk, batch) in active_chunks.iter().zip(mem_batches) {
            assert!(Arc::ptr_eq(&chunk.data.decoded, batch));
        }
    };

    // 触发 2 + 2 -> 4，再 4 + 4 -> 8，以及 2 + 2 + 4 级联尾合并。
    db.insert(
        "",
        "c",
        make_batch(
            &[1, 2],
            &["t1_v1", "t2_v1"],
            &[br#"{"a": 1}"#, br#"{"a": 2}"#],
            1,
        ),
    )
    .unwrap();
    let w1 = {
        let col = handle.read();
        assert_shared(&col);
        // 预热 JsonSafeCache（旧块仅含安全 JSON），后续尾合并写入含大整数 JSON 须重置缓存（0050）。
        let pre = col
            .read_snapshot()
            .query("j[\"a\"] == 1", &["id".into()], Some(10), 0)
            .unwrap();
        assert_eq!(pre.rows.pks, vec![Pk::Int64(1)]);
        Arc::downgrade(&col.persistent().unwrap().active.read_batches()[0])
    };
    db.insert(
        "",
        "c",
        make_batch(
            &[3, 4],
            &["t3_v2", "t4_v2"],
            &[br#"{"a": 1, "big": 9007199254740993}"#, br#"{"a": 4}"#],
            2,
        ),
    )
    .unwrap();
    let w2 = {
        let col = handle.read();
        assert_shared(&col);
        assert!(
            w1.upgrade().is_none(),
            "merged old decoded batch must be dropped immediately"
        );
        // 验证共享尾合并后 JsonSafeCache 正确失效，能按大整数精确语义命中 id=3。
        let after_merge = col
            .read_snapshot()
            .query(
                "j[\"big\"] == 9007199254740993",
                &["id".into()],
                Some(10),
                0,
            )
            .unwrap();
        assert_eq!(after_merge.rows.pks, vec![Pk::Int64(3)]);
        Arc::downgrade(&col.persistent().unwrap().active.read_batches()[0])
    };
    // 混合覆盖：同批既覆盖 left_id 原有旧行 (id=2)，又含同批重复主键 (id=5 出现两次且值不同)，同时触发 4 + 4 合并。
    db.insert(
        "",
        "c",
        make_batch(
            &[2, 5, 6, 5],
            &["t2_v3", "t5_first_loser", "t6_v3", "t5_second_winner"],
            &[
                br#"{"a": 20}"#,
                br#"{"a": 50}"#,
                br#"{"a": 60}"#,
                br#"{"a": 55}"#,
            ],
            3,
        ),
    )
    .unwrap();
    {
        let col = handle.read();
        assert_shared(&col);
        assert!(w2.upgrade().is_none());
        assert_eq!(col.count(), 6);
        let result = col
            .read_snapshot()
            .query(
                "",
                &["id".into(), "tag".into(), "dyn_k".into()],
                Some(20),
                0,
            )
            .unwrap();
        assert_eq!(result.rows.pks.len(), 6);
        // id=2 覆盖旧行保持原位次，id=5 同批重复仅保留最后一条。
        assert_eq!(
            result.rows.pks,
            vec![
                Pk::Int64(1),
                Pk::Int64(2),
                Pk::Int64(3),
                Pk::Int64(4),
                Pk::Int64(5),
                Pk::Int64(6),
            ]
        );
        let tag_col = result
            .rows
            .fields
            .iter()
            .find(|(name, _)| name == "tag")
            .unwrap();
        assert_eq!(
            tag_col.1,
            ColumnData::VarChar(vec![
                "t1_v1".into(),
                "t2_v3".into(),
                "t3_v2".into(),
                "t4_v2".into(),
                "t5_second_winner".into(),
                "t6_v3".into(),
            ])
        );
        let dyn_vals: Vec<i64> = result
            .rows
            .meta
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m["dyn_k"].as_i64().unwrap())
            .collect();
        assert_eq!(dyn_vals, vec![101, 203, 302, 402, 503, 603]);
    }
    // 多级级联：当前为 8 行块；先写 2 行得 [8, 2]（8-2=6 > 2 不合并），再写 2 行触发 2+2->4 再 8+4->12
    // 一次性吞并全部 2 个已有尾块，同时覆盖右侧被吞并块 id=8 与 left_id 原有旧行 id=1。
    db.insert(
        "",
        "c",
        make_batch(
            &[7, 8],
            &["t7_v4", "t8_v4_loser"],
            &[br#"{"a": 7}"#, br#"{"a": 8}"#],
            4,
        ),
    )
    .unwrap();
    let old_weaks: Vec<_> = {
        let col = handle.read();
        assert_shared(&col);
        assert_eq!(col.persistent().unwrap().active.read_batches().len(), 2);
        col.persistent()
            .unwrap()
            .active
            .read_batches()
            .iter()
            .map(Arc::downgrade)
            .collect()
    };
    db.insert(
        "",
        "c",
        make_batch(
            &[8, 1],
            &["t8_v5_winner", "t1_v5_winner"],
            &[br#"{"a": 85}"#, br#"{"a": 15}"#],
            5,
        ),
    )
    .unwrap();
    {
        let col = handle.read();
        assert_shared(&col);
        assert_eq!(col.persistent().unwrap().active.read_batches().len(), 1);
        for weak in old_weaks {
            assert!(
                weak.upgrade().is_none(),
                "cascaded merged old batch must be dropped immediately"
            );
        }
        assert_eq!(col.count(), 8);
        let got = col
            .get(&[Pk::Int64(1), Pk::Int64(7), Pk::Int64(8)], &["tag".into()])
            .unwrap();
        assert_eq!(got.rows.pks, vec![Pk::Int64(1), Pk::Int64(7), Pk::Int64(8)]);
        let tag_col = got
            .rows
            .fields
            .iter()
            .find(|(name, _)| name == "tag")
            .unwrap();
        assert_eq!(
            tag_col.1,
            ColumnData::VarChar(vec![
                "t1_v5_winner".into(),
                "t7_v4".into(),
                "t8_v5_winner".into(),
            ])
        );
    }
    // 不 flush 直接关闭重开：验证未刷盘活跃 WAL 恢复后共享 Arc，且继续写入触发共享尾合并仍保持 Arc::ptr_eq。
    db.close();
    let reopened_wal = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    {
        let h = reopened_wal.collection("", "c").unwrap();
        let col = h.read();
        assert_shared(&col);
        assert_eq!(col.count(), 8);
    }
    // 原恢复块为 12 行，先写 6 行（12-6=6 <= 6）直接触发共享尾合并为 18 行，覆盖 id=7 并新增 9..=13。
    reopened_wal
        .insert(
            "",
            "c",
            make_batch(
                &[7, 9, 10, 11, 12, 13],
                &["t7_v6", "t9_v6", "t10_v6", "t11_v6", "t12_v6", "t13_v6"],
                &[br#"{"a": 76}"#.as_slice(); 6],
                6,
            ),
        )
        .unwrap();
    {
        let h = reopened_wal.collection("", "c").unwrap();
        let col = h.read();
        assert_shared(&col);
        assert_eq!(col.persistent().unwrap().active.read_batches().len(), 1);
        assert_eq!(col.count(), 13);
        let got = col.get(&[Pk::Int64(7)], &["tag".into()]).unwrap();
        assert_eq!(
            got.rows.fields.iter().find(|(n, _)| n == "tag").unwrap().1,
            ColumnData::VarChar(vec!["t7_v6".into()])
        );
    }
    reopened_wal.flush_collection("", "c").unwrap();
    assert_eq!(reopened_wal.collection("", "c").unwrap().read().count(), 13);
    reopened_wal.close();
    let reopened = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    assert_eq!(reopened.collection("", "c").unwrap().read().count(), 13);
    reopened.close();
}

#[test]
fn partition_key_and_public_append_keep_shared_and_json_normalized_contracts() {
    use crate::{Compute, DataDir, Db};
    let root = tempfile::tempdir().unwrap();
    let db = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::for_host().unwrap(),
    )
    .unwrap();
    let mut pk = FieldSchema::new("id", DataType::Int64);
    pk.is_primary = true;
    let mut key = FieldSchema::new("k", DataType::VarChar);
    key.is_partition_key = true;
    let mut vec_f = FieldSchema::new("v", DataType::FloatVector);
    vec_f.dim = Some(2);
    let schema = CollectionSchema {
        fields: vec![pk, key, vec_f, FieldSchema::new("j", DataType::Json)],
        ..Default::default()
    };
    db.create_collection("", "pkc", schema.clone()).unwrap();
    let handle = db.collection("", "pkc").unwrap();
    for batch_i in 0..4_i64 {
        let base = batch_i * 4;
        // 单批写入跨越多个 partition key 桶，验证按桶预构并连续发布后仍与 MemTable 共享 Arc。
        db.insert(
            "",
            "pkc",
            InsertBatch {
                num_rows: 4,
                columns: vec![
                    (
                        "id".into(),
                        InputValues::Int(vec![base + 1, base + 2, base + 3, base + 4]),
                    ),
                    (
                        "k".into(),
                        InputValues::Str(vec![
                            "bucket_alpha".into(),
                            "bucket_beta".into(),
                            "bucket_gamma".into(),
                            "bucket_alpha".into(),
                        ]),
                    ),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0, 0.0, 2.0, 0.0, 3.0, 0.0, 4.0, 0.0],
                        },
                    ),
                    (
                        "j".into(),
                        InputValues::Json(vec![
                            br#"{"x": 1}"#.to_vec(),
                            br#"{"x": 2}"#.to_vec(),
                            br#"{"x": 3}"#.to_vec(),
                            br#"{"x": 4}"#.to_vec(),
                        ]),
                    ),
                ],
            },
        )
        .unwrap();
    }
    {
        let col = handle.read();
        let p = col.persistent().unwrap();
        assert!(p.active.json_normalized());
        let active_chunks: Vec<_> = col
            .chunks
            .values()
            .filter(|c| c.source == p.active.source)
            .collect();
        assert_eq!(active_chunks.len(), p.active.read_batches().len());
        for (chunk, batch) in active_chunks.iter().zip(p.active.read_batches()) {
            assert!(Arc::ptr_eq(&chunk.data.decoded, batch));
        }
        assert_eq!(col.count(), 16);
    }
    db.flush_collection("", "pkc").unwrap();
    assert_eq!(handle.read().count(), 16);
    // 公开的 PersistentCollection::append 写入未规范 JSON 后，json_normalized 必须粘性置 false。
    let dir2 = root.path().join("raw_append");
    std::fs::create_dir_all(&dir2).unwrap();
    let mut persistent = PersistentCollection::new(dir2).unwrap();
    persistent
        .append(
            &schema,
            &[1],
            &[
                ColumnData::Int64(vec![1]),
                ColumnData::VarChar(vec!["a".into()]),
                ColumnData::FloatVector {
                    dim: 2,
                    values: vec![1.0, 0.0].into(),
                },
                ColumnData::Json(vec![br#"{"b":   1}"#.to_vec()]),
            ],
            None,
        )
        .unwrap();
    assert!(!persistent.active.json_normalized());
    db.close();
}

#[cfg(feature = "fault-injection")]
#[test]
fn shared_tail_merge_stays_aligned_after_concurrent_flush_appends_committed_chunks() {
    use crate::{Compute, DataDir, Db};
    use std::sync::mpsc;
    use std::time::Duration;
    let root = tempfile::tempdir().unwrap();
    let db = Arc::new(
        Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::for_host().unwrap(),
        )
        .unwrap(),
    );
    let mut pk = FieldSchema::new("id", DataType::Int64);
    pk.is_primary = true;
    let mut vec_f = FieldSchema::new("v", DataType::FloatVector);
    vec_f.dim = Some(2);
    db.create_collection(
        "",
        "c",
        CollectionSchema {
            fields: vec![pk, vec_f],
            ..Default::default()
        },
    )
    .unwrap();
    let mk = |ids: &[i64]| InsertBatch {
        num_rows: ids.len(),
        columns: vec![
            ("id".into(), InputValues::Int(ids.to_vec())),
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 2,
                    values: ids.iter().flat_map(|&i| [i as f32, 1.0]).collect(),
                },
            ),
        ],
    };
    // 第 1 代数据
    db.insert("", "c", mk(&[1, 2])).unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let flusher = Arc::clone(&db);
    let flush_thread = std::thread::spawn(move || {
        crate::storage::runtime::pause_flush_before_commit_once(entered_tx, resume_rx);
        flusher.flush_collection("", "c").unwrap();
    });
    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // 代 1 冻结且正在 flush 时，向代 2 写入第 1 批（2 行）。
    db.insert("", "c", mk(&[3, 4])).unwrap();
    // 放行代 1 flush 完成：已提交块被插入到 self.chunks 全局末尾，排在代 2 活跃块之后！
    resume_tx.send(()).unwrap();
    flush_thread.join().unwrap();
    let handle = db.collection("", "c").unwrap();
    {
        let col = handle.read();
        let last = col.chunks.last_key_value().unwrap().1;
        assert_eq!(
            last.generation, 0,
            "committed chunk should be at global tail"
        );
    }
    // 继续向代 2 写入 2 行触发尾合并：按 source 过滤仍命中共享（且覆盖已提交 id=1 与代 2 旧行 id=3）。
    db.insert("", "c", mk(&[1, 3])).unwrap();
    {
        let col = handle.read();
        let p = col.persistent().unwrap();
        let active_chunks: Vec<_> = col
            .chunks
            .values()
            .filter(|c| c.source == p.active.source)
            .collect();
        assert_eq!(active_chunks.len(), 1);
        assert_eq!(p.active.read_batches().len(), 1);
        assert!(Arc::ptr_eq(
            &active_chunks[0].data.decoded,
            &p.active.read_batches()[0]
        ));
        assert_eq!(col.count(), 4);
        let result = col
            .read_snapshot()
            .query("", &["id".into()], Some(10), 0)
            .unwrap();
        assert_eq!(result.rows.pks.len(), 4);
    }
    db.flush_collection("", "c").unwrap();
    assert_eq!(handle.read().count(), 4);

    // 后台 compaction 同样会在 self.chunks 全局末尾追加已提交块：
    // 当前已有 2 个已提交段，再写 1 段凑到 3 段（不足 4 段不触发合并），挂上 BeforeCommit 暂停后再写第 4 段
    // 触发合并；合并暂停期间向当前活跃代写 2 行，放行 compaction 发布后再写 2 行触发尾合并，确认按 source 过滤仍命中共享。
    db.insert("", "c", mk(&[10])).unwrap();
    db.flush_collection("", "c").unwrap();
    db.wait_for_maintenance("", "c", Duration::from_secs(10))
        .unwrap();
    let (c_entered_tx, c_entered_rx) = mpsc::channel();
    let (c_resume_tx, c_resume_rx) = mpsc::channel();
    db.pause_compaction_once(
        crate::maintenance::CompactionPausePoint::BeforeCommit,
        c_entered_tx,
        c_resume_rx,
    );
    db.insert("", "c", mk(&[20])).unwrap();
    db.flush_collection("", "c").unwrap();
    c_entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // compaction 准备就绪待提交期间，向活跃代写 2 行。
    db.insert("", "c", mk(&[100, 101])).unwrap();
    // 放行 compaction 完成发布：合并出的已提交块排在活跃代块之后。
    c_resume_tx.send(()).unwrap();
    let report = db
        .wait_for_maintenance("", "c", Duration::from_secs(10))
        .unwrap();
    assert!(report.last_input_rows > 0, "expected compaction to run");
    {
        let col = handle.read();
        let last = col.chunks.last_key_value().unwrap().1;
        assert_eq!(
            last.generation, 0,
            "compacted chunk should be at global tail"
        );
    }
    // 继续向同一活跃代写 2 行触发尾合并：仍与 MemTable 共享同一 Arc<DecodedData>。
    db.insert("", "c", mk(&[102, 100])).unwrap();
    {
        let col = handle.read();
        let p = col.persistent().unwrap();
        let active_chunks: Vec<_> = col
            .chunks
            .values()
            .filter(|c| c.source == p.active.source)
            .collect();
        assert_eq!(active_chunks.len(), 1);
        assert_eq!(p.active.read_batches().len(), 1);
        assert!(Arc::ptr_eq(
            &active_chunks[0].data.decoded,
            &p.active.read_batches()[0]
        ));
        assert_eq!(col.count(), 9);
    }
    db.close();
}
