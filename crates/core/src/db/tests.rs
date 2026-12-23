use super::*;
use crate::data::InputValues;
use crate::schema::{DataType, FieldSchema};

#[test]
fn named_partition_writes_flush_and_reopen_preserve_both_reinsert_delete_branches() {
    for committed in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        for name in ["p1", "p2"] {
            db.create_partition("", "c", name).unwrap();
        }
        let batch = |value| InsertBatch {
            num_rows: 1,
            columns: vec![
                ("id".into(), InputValues::Int(vec![1])),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: vec![value, 0.],
                    },
                ),
            ],
        };
        let insert = |part: &str, value| {
            db.insert_partition_with_pk_type("", "c", batch(value), part)
                .unwrap()
        };
        insert("p1", 1.);
        insert("p2", 2.);
        let handle = db.collection("", "c").unwrap();
        let count = |part: &str| {
            let c = handle.read();
            let ids = c.resolve_partitions(&[part.into()]).unwrap();
            c.read_partition_snapshot(ids.as_deref())
                .unwrap()
                .count_filtered("")
                .unwrap()
        };
        assert_eq!(count("p1"), 0);
        db.flush_collection("", "c").unwrap();
        insert("p1", 3.);
        db.flush_collection("", "c").unwrap();
        assert_eq!(count("p1"), 1);
        assert_eq!(count("p2"), 1);
        assert_eq!(handle.read().count(), 1);
        db.delete("", "c", &[Pk::Int64(1)]).unwrap();
        if committed {
            db.flush_collection("", "c").unwrap();
        }
        insert("p2", 4.);
        assert_eq!(count("p1"), usize::from(!committed));
        db.close();
        drop(handle);
        drop(db);
        let reopened = test_db(root.path());
        let handle = reopened.collection("", "c").unwrap();
        let c = handle.read();
        let ids = c.resolve_partitions(&["p1".into()]).unwrap();
        assert_eq!(
            c.read_partition_snapshot(ids.as_deref())
                .unwrap()
                .count_filtered("")
                .unwrap(),
            usize::from(!committed)
        );
        assert_eq!(
            c.get(&[Pk::Int64(1)], &["v".into()]).unwrap().rows.fields[0].1,
            crate::ColumnData::FloatVector {
                dim: 2,
                values: vec![4., 0.].into()
            }
        );
        drop(c);
        reopened.close();
    }
}

#[test]
fn partition_namespace_waits_for_an_existing_shared_write_permit() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    for drop_partition in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        db.create_partition("", "c", "p").unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let writer_db = Arc::clone(&db);
        let writer = std::thread::spawn(move || {
            let _task = writer_db.enter().unwrap();
            writer_db
                .mutate("", "c", |_| {
                    entered_tx.send(()).unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    Ok(())
                })
                .unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let worker_db = Arc::clone(&db);
        let (done_tx, done_rx) = mpsc::channel();
        let namespace = std::thread::spawn(move || {
            let _task = worker_db.enter().unwrap();
            let result = if drop_partition {
                worker_db.drop_partition("", "c", "p")
            } else {
                worker_db.create_partition("", "c", "q")
            };
            done_tx.send(result).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while db.namespace_waiters.load(Ordering::Acquire) == 0 {
            assert!(
                Instant::now() < deadline,
                "namespace operation did not enter"
            );
            std::thread::yield_now();
        }
        // 已观测到命名空间请求，旧写者仍持共享许可，不能在其退出前完成变更。
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        resume_tx.send(()).unwrap();
        writer.join().unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        namespace.join().unwrap();
        db.close();
    }
}

#[test]
fn first_partition_activation_keeps_preexisting_frozen_default_generations_correct() {
    let put = |db: &Db, part: &str, id, value| {
        db.insert_partition_with_pk_type(
            "",
            "c",
            InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![id])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![value, 0.],
                        },
                    ),
                ],
            },
            part,
        )
        .unwrap();
    };
    let count = |db: &Db, part: &str| {
        db.collection("", "c")
            .unwrap()
            .read()
            .count_partition(part)
            .unwrap()
    };
    for frozen_delete in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        put(&db, "_default", 1, 1.);
        let handle = db.collection("", "c").unwrap();
        handle
            .write()
            .persistent_mut()
            .unwrap()
            .freeze_active(false)
            .unwrap();
        if frozen_delete {
            db.delete("", "c", &[Pk::Int64(1)]).unwrap();
            handle
                .write()
                .persistent_mut()
                .unwrap()
                .freeze_active(false)
                .unwrap();
        }
        let old = handle.read().read_snapshot();
        db.create_partition("", "c", "p").unwrap();
        put(&db, "p", 1, 2.);
        db.flush_collection("", "c").unwrap();
        assert_eq!(count(&db, "_default"), usize::from(!frozen_delete));
        assert_eq!(count(&db, "p"), 1);
        assert_eq!(old.count_filtered("").unwrap(), usize::from(!frozen_delete));
        db.close();
        std::mem::drop(handle);
        std::mem::drop(db);
        let db = test_db(root.path());
        assert_eq!(count(&db, "_default"), usize::from(!frozen_delete));
        assert_eq!(count(&db, "p"), 1);
        db.close();
    }
}

#[test]
fn partition_drop_unknown_has_no_flush_and_default_flushes_before_rejection() {
    let root = tempfile::tempdir().unwrap();
    let db = test_db(root.path());
    db.create_collection("", "c", basic_schema()).unwrap();
    db.insert(
        "",
        "c",
        InsertBatch {
            num_rows: 1,
            columns: vec![
                ("id".into(), InputValues::Int(vec![1])),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: vec![1., 0.],
                    },
                ),
            ],
        },
    )
    .unwrap();
    let collection = root.path().join("collections/c");
    let wal_bytes = || {
        fs::read_dir(collection.join("wal"))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                (
                    path.file_name().unwrap().to_os_string(),
                    fs::read(path).unwrap(),
                )
            })
            .collect::<BTreeMap<_, _>>()
    };
    let manifest_bytes = || match fs::read(collection.join("manifest.json")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("cannot inspect manifest: {error}"),
    };
    let before = manifest_bytes();
    let wal_before = wal_bytes();
    assert!(matches!(
        db.drop_partition("", "c", "missing"),
        Err(EngineError::PartitionNotFound(_))
    ));
    assert_eq!(manifest_bytes(), before);
    assert_eq!(wal_bytes(), wal_before);
    assert!(
        matches!(db.drop_partition("","c","_default"),Err(EngineError::SchemaValidation(reason)) if reason=="cannot remove default partition '_default'")
    );
    let manifest =
        crate::storage::manifest::Manifest::read(&collection.join("manifest.json")).unwrap();
    assert_eq!(manifest.current_seq, 1);
    assert_eq!(manifest.partitions["_default"].data_files.len(), 1);
    assert!(wal_bytes().is_empty());
    db.close();
    drop(db);
    let db = test_db(root.path());
    assert_eq!(db.collection("", "c").unwrap().read().count(), 1);
    db.close();
}

#[test]
fn partition_creation_registers_only_safe_prepared_directories_and_rejects_unowned_files() {
    let root = tempfile::tempdir().unwrap();
    let db = test_db(root.path());
    db.create_collection("", "c", basic_schema()).unwrap();
    db.create_partition("", "c", "p1").unwrap();
    assert!(db.has_partition("", "c", "p1").unwrap());
    assert_eq!(db.list_partitions("", "c").unwrap().0, ["_default", "p1"]);
    assert!(matches!(
        db.create_partition("", "c", "p1"),
        Err(EngineError::PartitionAlreadyExists(_))
    ));
    for name in ["", ".", "..", "_all", "../escape", "a/b", "a\\b", "a\0b"] {
        assert!(matches!(
            db.create_partition("", "c", name),
            Err(EngineError::SchemaValidation(_))
        ));
        assert!(!db.has_partition("", "c", name).unwrap());
    }
    let occupied = root.path().join("collections/c/partitions/occupied");
    fs::create_dir_all(&occupied).unwrap();
    fs::write(occupied.join("canary"), b"owned").unwrap();
    assert!(db.create_partition("", "c", "occupied").is_err());
    assert!(!db.has_partition("", "c", "occupied").unwrap());
    assert_eq!(fs::read(occupied.join("canary")).unwrap(), b"owned");
    db.close();
}

#[test]
fn partition_visibility_activation_keeps_real_columns_writes_flush_and_reopen_consistent() {
    let root = tempfile::tempdir().unwrap();
    let db = test_db(root.path());
    db.create_collection("", "c", basic_schema()).unwrap();
    let batch = |id, value| InsertBatch {
        num_rows: 1,
        columns: vec![
            ("id".into(), InputValues::Int(vec![id])),
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 2,
                    values: vec![value, 0.],
                },
            ),
        ],
    };
    db.insert("", "c", batch(1, 1.)).unwrap();
    db.flush_collection("", "c").unwrap();
    db.delete("", "c", &[Pk::Int64(1)]).unwrap();
    db.insert("", "c", batch(1, 3.)).unwrap();
    let handle = db.collection("", "c").unwrap();
    handle.write().enable_partition_visibility().unwrap();
    let old = handle.read().read_partition_snapshot(Some(&[0])).unwrap();
    assert_eq!(
        old.query("", &["v".into()], None, 0).unwrap().rows.fields[0].1,
        crate::ColumnData::FloatVector {
            dim: 2,
            values: vec![3., 0.].into()
        }
    );
    assert_eq!(
        handle
            .read()
            .read_partition_snapshot(Some(&[1]))
            .unwrap()
            .count_filtered("")
            .unwrap(),
        0
    );
    db.insert("", "c", batch(2, 2.)).unwrap();
    assert_eq!(old.count_filtered("").unwrap(), 1);
    db.flush_collection("", "c").unwrap();
    assert_eq!(
        handle
            .read()
            .read_partition_snapshot(None)
            .unwrap()
            .count_filtered("")
            .unwrap(),
        2
    );
    db.delete("", "c", &[Pk::Int64(1)]).unwrap();
    db.flush_collection("", "c").unwrap();
    db.insert("", "c", batch(1, 5.)).unwrap();
    db.flush_collection("", "c").unwrap();
    assert_eq!(handle.read().count(), 2);
    db.close();
    drop(handle);
    drop(db);
    let reopened = test_db(root.path());
    let handle = reopened.collection("", "c").unwrap();
    assert_eq!(handle.read().count(), 2);
    assert_eq!(
        handle
            .read()
            .get(&[Pk::Int64(1)], &["v".into()])
            .unwrap()
            .rows
            .fields[0]
            .1,
        crate::ColumnData::FloatVector {
            dim: 2,
            values: vec![5., 0.].into()
        }
    );
    reopened.close();
}

#[test]
fn failed_or_panicking_partition_index_transfer_blocks_service_and_preserves_wal() {
    for panic in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1., 0.],
                        },
                    ),
                ],
            },
        )
        .unwrap();
        let handle = db.collection("", "c").unwrap();
        let mut collection = handle.write();
        let persistent = collection.persistent_mut().unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            persistent.rebuild_partition_visibility(|_, _| {
                if panic {
                    panic!("controlled partition index transfer panic");
                }
                Err("controlled partition index transfer error".into())
            })
        }));
        if panic {
            assert!(outcome.is_err());
        } else {
            assert!(outcome.unwrap().is_err());
        }
        assert!(persistent.poisoned());
        drop(collection);
        assert!(db.collection("", "c").is_err());
        db.close();
        drop(handle);
        drop(db);
        let reopened = test_db(root.path());
        assert_eq!(reopened.collection("", "c").unwrap().read().count(), 1);
        reopened.close();
    }
}

#[test]
fn compaction_cleanup_does_not_delete_a_path_now_referenced_by_flush() {
    let root = tempfile::tempdir().unwrap();
    let db = test_db(root.path());
    db.create_collection("", "c", basic_schema()).unwrap();
    db.insert(
        "",
        "c",
        InsertBatch {
            num_rows: 1,
            columns: vec![
                ("id".into(), InputValues::Int(vec![1])),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: vec![1.0, 0.0],
                    },
                ),
            ],
        },
    )
    .unwrap();
    db.flush_collection("", "c").unwrap();
    let handle = db.collection("", "c").unwrap();
    let lock = handle.read().persistent().unwrap().flush_lock();
    let held = lock.lock();
    let path = {
        let mut collection = handle.write();
        let persistent = collection.persistent_mut().unwrap();
        let relative = persistent.manifest.partitions["_default"].data_files[0].clone();
        persistent
            .compaction_cleanup
            .push(PathBuf::from("_default").join(&relative));
        persistent.dir.join("partitions/_default").join(relative)
    };
    let before = fs::read(&path).unwrap();
    db.cleanup_compaction_files(&handle).unwrap();
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(handle.read().count(), 1);
    assert!(
        handle
            .read()
            .persistent()
            .unwrap()
            .compaction_cleanup
            .is_empty()
    );
    drop(held);
    db.close();
}

#[test]
fn aliases_leaf_lock_covers_real_read_modify_replace_transactions() {
    use std::sync::mpsc;
    use std::time::Duration;
    let root = tempfile::tempdir().unwrap();
    let db = Arc::new(test_db(root.path()));
    for name in ["a", "b", "live"] {
        db.create_collection("", name, basic_schema()).unwrap();
    }
    for (target, alias) in [("a", "aa"), ("b", "bb"), ("live", "keep")] {
        db.create_alias("", target, alias).unwrap();
    }
    let path = root.path().join("aliases.json");
    let bytes = std::fs::read(&path).unwrap();
    let state = db.database(DEFAULT_DATABASE).unwrap();
    let held = state.aliases.lock();
    let (tx, rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let mut workers = vec![];
    for name in ["a", "b"] {
        let db = Arc::clone(&db);
        let tx = tx.clone();
        let done = done_tx.clone();
        workers.push(std::thread::spawn(move || {
            tx.send(()).unwrap();
            remove_aliases_for(&db.database(DEFAULT_DATABASE).unwrap(), name).unwrap();
            done.send(()).unwrap();
        }));
    }
    for _ in 0..2 {
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert!(matches!(
        done_rx.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    drop(held);
    for worker in workers {
        worker.join().unwrap();
    }
    let aliases: serde_json::Value =
        crate::json_text::value(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(aliases, serde_json::json!({"keep":"live"}));
    db.close();
}

#[test]
fn maintenance_rounds_release_free_memory() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    let root = tempfile::tempdir().unwrap();
    let db = test_db(root.path());
    let before = crate::allocator::RELEASES.load(Ordering::Relaxed);
    db.create_collection("", "c", basic_schema()).unwrap();
    // 关闭排空时不交还，所以在关闭之前等建表排入的那一轮结束。
    let deadline = Instant::now() + Duration::from_secs(10);
    while crate::allocator::RELEASES.load(Ordering::Relaxed) == before {
        assert!(
            std::time::Instant::now() < deadline,
            "maintenance round did not release"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    db.close();
}

fn basic_schema() -> CollectionSchema {
    let mut pk = FieldSchema::new("id", DataType::Int64);
    pk.is_primary = true;
    let mut vector = FieldSchema::new("v", DataType::FloatVector);
    vector.dim = Some(2);
    CollectionSchema {
        functions: Vec::new(),
        fields: vec![pk, vector],
        enable_dynamic_field: false,
        properties: Vec::new(),
    }
}

fn key(name: &str) -> CollectionKey {
    CollectionKey {
        database: DEFAULT_DATABASE.to_owned(),
        name: name.to_owned(),
    }
}

fn test_db(path: &std::path::Path) -> Arc<Db> {
    Db::new(
        DataDir::open(path).unwrap(),
        Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
    )
    .unwrap()
}

#[cfg(unix)]
#[test]
fn all_close_paths_unlock_while_a_duplicated_descriptor_remains_open() {
    #[cfg(not(feature = "fault-injection"))]
    let modes = ["close", "nowait", "drop"];
    #[cfg(feature = "fault-injection")]
    let modes = ["close", "nowait", "drop", "spawn-failure"];
    for mode in modes {
        let root = tempfile::tempdir().unwrap();
        let dir = DataDir::open(root.path()).unwrap();
        // dup 与 fork 共享打开文件描述，保留这个引用能识别仅 close fd 的旧实现。
        let inherited = dir.duplicate_lock_for_test().unwrap();
        let db = Db::new(dir, Compute::new(std::num::NonZeroUsize::MIN).unwrap()).unwrap();
        assert!(matches!(
            DataDir::open(root.path()),
            Err(crate::data_dir::DataDirError::Locked { .. })
        ));
        match mode {
            "close" => db.close(),
            "nowait" => {
                db.close_nowait();
                db.close();
            }
            "drop" => drop(db),
            #[cfg(feature = "fault-injection")]
            "spawn-failure" => {
                inject_close_worker_spawn_failure_once();
                db.close_nowait();
                db.close();
            }
            _ => unreachable!(),
        }
        let reopened = DataDir::open(root.path()).unwrap_or_else(|e| panic!("{mode}: {e}"));
        assert!(inherited.metadata().is_ok());
        drop(reopened);
        drop(inherited);
    }
}

#[cfg(unix)]
#[test]
fn unlock_failure_is_reported_by_synchronous_and_asynchronous_close() {
    #[cfg(not(feature = "fault-injection"))]
    let modes = ["close", "nowait"];
    #[cfg(feature = "fault-injection")]
    let modes = ["close", "nowait", "spawn-failure"];
    for mode in modes {
        // 解锁失败后只能靠关闭全部描述符释放锁，与库内派生子进程互斥。
        let _spawn = crate::data_dir::SUBPROCESS_SPAWN.read();
        let root = tempfile::tempdir().unwrap();
        crate::data_dir::inject_unlock_failure_for_next_open();
        let dir = DataDir::open(root.path()).unwrap();
        let inherited = dir.duplicate_lock_for_test().unwrap();
        let db = Db::new(dir, Compute::new(std::num::NonZeroUsize::MIN).unwrap()).unwrap();
        match mode {
            "close" => db.close(),
            "nowait" => db.close_nowait(),
            #[cfg(feature = "fault-injection")]
            "spawn-failure" => {
                inject_close_worker_spawn_failure_once();
                db.close_nowait();
            }
            _ => unreachable!(),
        }
        db.close();
        assert!(db.shutdown_failed(), "{mode}");
        assert!(matches!(db.enter(), Err(EngineError::Closed)));
        assert!(matches!(
            DataDir::open(root.path()),
            Err(crate::data_dir::DataDirError::Locked { .. })
        ));
        drop(inherited);
        DataDir::open(root.path()).unwrap();
    }
}

#[test]
fn filter_delete_uses_one_handle_and_deletes_the_snapshot_keys_after_concurrent_overwrite() {
    use std::sync::mpsc;
    use std::time::Duration;
    let root = tempfile::tempdir().unwrap();
    let db = Arc::new(test_db(root.path()));
    db.create_collection("", "c", basic_schema()).unwrap();
    db.create_index(
        "",
        "c",
        "v",
        IndexRequest {
            index_type: "FLAT".into(),
            metric_type: Some("L2".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let batch = |ids: Vec<i64>| InsertBatch {
        num_rows: ids.len(),
        columns: vec![
            ("id".into(), InputValues::Int(ids.clone())),
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 2,
                    values: [1.0, 0.0].repeat(ids.len()),
                },
            ),
        ],
    };
    db.insert("", "c", batch(vec![1])).unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let reader = Arc::clone(&db);
    let worker = std::thread::spawn(move || {
        AFTER_DELETE_QUERY.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                ready_tx.send(()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            }))
        });
        reader.delete_expr("", "c", "id>=0", "").unwrap()
    });
    ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    db.upsert_with_pk_type("", "c", batch(vec![1, 2])).unwrap();
    db.collection("", "c").unwrap().write().release();
    resume_tx.send(()).unwrap();
    assert_eq!(worker.join().unwrap().0, [Pk::Int64(1)]);
    let handle = db.collection("", "c").unwrap();
    assert_eq!(handle.read().load_state(), LoadState::Released);
    handle.write().load().unwrap();
    assert_eq!(
        handle
            .read()
            .get(&[Pk::Int64(1), Pk::Int64(2)], &[])
            .unwrap()
            .rows
            .pks,
        [Pk::Int64(2)]
    );
    db.close();
}

fn seed_lazy_collections(path: &std::path::Path) {
    let db = test_db(path);
    for name in ["c", "other"] {
        db.create_collection("", name, basic_schema()).unwrap();
        db.insert(
            "",
            name,
            InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0, 0.0],
                        },
                    ),
                ],
            },
        )
        .unwrap();
    }
    db.close();
}

#[test]
fn empty_and_default_database_names_share_one_collection_identity() {
    let root = tempfile::tempdir().unwrap();
    let db = test_db(root.path());
    db.create_collection("default", "c", basic_schema())
        .unwrap();
    let by_empty = db.collection("", "c").unwrap();
    let by_default = db.collection("default", "c").unwrap();
    assert!(Arc::ptr_eq(&by_empty, &by_default));
    assert_eq!(
        db.collections.read().keys().cloned().collect::<Vec<_>>(),
        [key("c")]
    );
    assert!(Arc::ptr_eq(
        db.name_lease(&db.key("", "c").unwrap()).mutex(),
        db.name_lease(&db.key("default", "c").unwrap()).mutex()
    ));
    drop((by_empty, by_default));
    db.drop_collection("", "c").unwrap();
    assert!(db.collections.read().is_empty());
    assert!(matches!(
        db.collection("default", "c"),
        Err(EngineError::CollectionNotFound(_))
    ));
    db.close();
}

#[test]
fn name_lock_identity_survives_waiters_and_reclaims_unused_names() {
    let root = tempfile::tempdir().unwrap();
    let db = test_db(root.path());
    let first = db.name_lease(&key("c"));
    let second = db.name_lease(&key("c"));
    assert!(Arc::ptr_eq(first.mutex(), second.mutex()));
    drop(first);
    let third = db.name_lease(&key("c"));
    assert!(Arc::ptr_eq(second.mutex(), third.mutex()));
    let other = db.name_lease(&key("other"));
    assert!(!Arc::ptr_eq(other.mutex(), third.mutex()));
    drop((second, third, other));
    assert!(db.name_locks.lock().is_empty());
    for n in 0..100 {
        assert!(matches!(
            db.collection("", &format!("missing-{n}")),
            Err(EngineError::CollectionNotFound(_))
        ));
    }
    assert!(db.name_locks.lock().is_empty());
    assert!(db.open_failures.read().is_empty());
    db.close();
}

#[test]
fn name_lock_pairs_take_names_in_byte_order_from_either_side() {
    let root = tempfile::tempdir().unwrap();
    let db = test_db(root.path());
    let (b, a) = (db.name_lease(&key("b")), db.name_lease(&key("a")));
    for (x, y) in [(&a, &b), (&b, &a)] {
        let guards = NameLease::lock_pair(x, y);
        assert!(a.mutex().try_lock().is_none() && b.mutex().try_lock().is_none());
        drop(guards);
    }
    #[cfg(debug_assertions)]
    {
        let c = db.name_lease(&key("c"));
        let guards = NameLease::lock_pair(&a, &b);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(c.mutex().lock())))
                .is_err()
        );
        drop(guards);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(NameLease::lock_pair(&a, &a))
            }))
            .is_err()
        );
    }
    drop((a, b));
    assert!(db.name_locks.lock().is_empty());
    db.close();
}

#[test]
fn concurrent_name_lease_release_reclaims_the_last_weak_entry() {
    let root = tempfile::tempdir().unwrap();
    let db = Arc::new(test_db(root.path()));
    let (acquired_a, acquired_b) = name_lease_sync_pair(std::time::Duration::from_secs(5));
    let (releasing_a, releasing_b) = name_lease_sync_pair(std::time::Duration::from_secs(5));
    let mut threads = Vec::new();
    for (acquired, releasing) in [(acquired_a, releasing_a), (acquired_b, releasing_b)] {
        let db = Arc::clone(&db);
        threads.push(std::thread::spawn(move || {
            NAME_LEASE_DROP_SYNC.with(|slot| *slot.borrow_mut() = Some((releasing, None)));
            for _ in 0..20_000 {
                let lease = db.name_lease(&key("same-name"));
                {
                    let _name = lease.mutex().lock();
                }
                acquired.wait().unwrap();
                // 钉住两份引用，再强制两个析构体均返回到字段自动析构前的窗口。
                drop(lease);
                let failure =
                    NAME_LEASE_DROP_SYNC.with(|slot| slot.borrow_mut().as_mut().unwrap().1.take());
                assert!(
                    failure.is_none(),
                    "name lease drop synchronization failed: {failure:?}"
                );
            }
            NAME_LEASE_DROP_SYNC.with(|slot| *slot.borrow_mut() = None);
        }));
    }
    // 先收齐两个结果，避免第一个 panic 使另一线程留在后台继续持有数据库。
    let results: Vec<_> = threads.into_iter().map(|thread| thread.join()).collect();
    for result in results {
        result.unwrap();
    }
    assert!(db.name_locks.lock().is_empty());
    db.close();
}

fn name_lease_sync_pair(timeout: std::time::Duration) -> (NameLeaseTestSync, NameLeaseTestSync) {
    let (sent_a, ready_b) = std::sync::mpsc::channel();
    let (sent_b, ready_a) = std::sync::mpsc::channel();
    (
        NameLeaseTestSync {
            sent: sent_a,
            ready: ready_a,
            timeout,
        },
        NameLeaseTestSync {
            sent: sent_b,
            ready: ready_b,
            timeout,
        },
    )
}

#[test]
fn name_lease_drop_sync_reports_timeout_and_disconnect_outside_destructor() {
    use std::sync::mpsc::RecvTimeoutError;
    for disconnect in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let (sync, peer) = name_lease_sync_pair(std::time::Duration::from_millis(20));
        let peer = if disconnect {
            drop(peer);
            None
        } else {
            Some(peer)
        };
        NAME_LEASE_DROP_SYNC.with(|slot| *slot.borrow_mut() = Some((sync, None)));
        drop(db.name_lease(&key("c")));
        let failure = NAME_LEASE_DROP_SYNC.with(|slot| slot.borrow_mut().take().unwrap().1);
        assert_eq!(
            failure,
            Some(if disconnect {
                RecvTimeoutError::Disconnected
            } else {
                RecvTimeoutError::Timeout
            })
        );
        assert!(db.name_locks.lock().is_empty());
        drop(peer);
        db.close();
    }
}

#[test]
fn name_lease_unwind_skips_peer_wait_and_preserves_original_panic() {
    let root = tempfile::tempdir().unwrap();
    let db = test_db(root.path());
    let (sync, peer) = name_lease_sync_pair(std::time::Duration::from_millis(20));
    NAME_LEASE_DROP_SYNC.with(|slot| *slot.borrow_mut() = Some((sync, None)));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _lease = db.name_lease(&key("c"));
        panic!("original name lease test panic");
    }));
    assert_eq!(
        result.unwrap_err().downcast_ref::<&str>(),
        Some(&"original name lease test panic")
    );
    assert!(matches!(
        peer.ready.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    let failure = NAME_LEASE_DROP_SYNC.with(|slot| slot.borrow_mut().take().unwrap().1);
    assert!(failure.is_none());
    assert!(db.name_locks.lock().is_empty());
    db.close();
}

#[test]
fn deterministic_open_failures_keep_original_errors_until_drop_or_service_rebuild() {
    for kind in ["schema", "manifest", "snapshot", "missing-data", "parquet"] {
        let root = tempfile::tempdir().unwrap();
        seed_lazy_collections(root.path());
        let dir = root.path().join("collections/c");
        let manifest: serde_json::Value =
            crate::json_text::value(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        let data = dir.join("partitions/_default").join(
            manifest["partitions"]["_default"]["data_files"][0]
                .as_str()
                .unwrap(),
        );
        let damaged = match kind {
            "schema" => dir.join("schema.json"),
            "manifest" => dir.join("manifest.json"),
            "snapshot" => {
                let path = dir.join("snapshots/metadata/bad.json");
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, b"{").unwrap();
                path
            }
            _ => data,
        };
        let original = fs::read(&damaged).unwrap();
        if kind == "missing-data" {
            fs::remove_file(&damaged).unwrap();
        } else if kind == "schema" {
            let mut json: serde_json::Value = crate::json_text::value(&original).unwrap();
            json["future_key"] = true.into();
            fs::write(&damaged, serde_json::to_vec(&json).unwrap()).unwrap();
        } else {
            fs::write(&damaged, b"{").unwrap();
        }
        let orphan = dir.join("partitions/_default/data/orphan");
        fs::write(&orphan, b"keep").unwrap();
        let db = test_db(root.path());
        let first = db.collection("", "c").unwrap_err();
        assert!(
            db.open_failures.read().contains_key(&key("c")),
            "{kind}: {first}"
        );
        if kind == "snapshot" {
            fs::remove_file(&damaged).unwrap();
        } else {
            fs::write(&damaged, &original).unwrap();
        }
        let repeated = db.collection("", "c").unwrap_err();
        assert_eq!(
            std::mem::discriminant(&first),
            std::mem::discriminant(&repeated)
        );
        assert_eq!(first.to_string(), repeated.to_string());
        assert!(orphan.exists());
        assert_eq!(
            db.list_collections("").unwrap(),
            vec![
                ("c".into(), LoadState::Released),
                ("other".into(), LoadState::Loaded)
            ]
        );
        assert_eq!(db.collection("", "other").unwrap().read().count(), 1);
        if kind == "manifest" {
            db.close();
            let db = test_db(root.path());
            assert_eq!(db.collection("", "c").unwrap().read().count(), 1);
            assert!(!orphan.exists());
            db.close();
        } else {
            db.drop_collection("", "c").unwrap();
            assert!(!db.open_failures.read().contains_key(&key("c")));
            db.create_collection("", "c", basic_schema()).unwrap();
            assert_eq!(db.collection("", "c").unwrap().read().count(), 0);
            db.close();
        }
    }
}

#[test]
fn recovery_failure_cache_distinguishes_io_from_directory_damage() {
    use crate::storage::{
        manifest::ManifestError, parquet_file::ParquetFileError, schema_file::SchemaFileError,
        snapshot::SnapshotError, wal::WalError,
    };
    use recovery::RecoveryError;
    for kind in [
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::Other,
        std::io::ErrorKind::NotFound,
    ] {
        let io = || std::io::Error::from(kind);
        let path = || PathBuf::from("referenced");
        let failures = [
            RecoveryError::Io {
                path: path(),
                source: io(),
            },
            RecoveryError::Schema(SchemaFileError::Io {
                path: path(),
                source: io(),
            }),
            RecoveryError::Manifest(ManifestError::Io {
                path: path(),
                source: io(),
            }),
            RecoveryError::Snapshot(SnapshotError::Io {
                path: path(),
                source: io(),
            }),
            RecoveryError::Parquet(ParquetFileError::Io {
                path: path(),
                source: io(),
            }),
            RecoveryError::Parquet(ParquetFileError::Format {
                path: path(),
                source: parquet::errors::ParquetError::from(io()),
            }),
        ];
        for failure in failures {
            assert_eq!(
                cacheable_recovery_error(&failure),
                kind == std::io::ErrorKind::NotFound,
                "{failure}"
            );
        }
        assert!(!cacheable_recovery_error(&RecoveryError::Cleanup {
            path: path(),
            source: io()
        }));
        assert!(!cacheable_recovery_error(&RecoveryError::Wal(
            WalError::Io {
                path: path(),
                source: io()
            }
        )));
        assert!(cacheable_recovery_error(&RecoveryError::Wal(
            WalError::NullInRequiredColumn {
                path: path(),
                source: arrow_schema::ArrowError::InvalidArgumentError("null".to_owned()),
            }
        )));
    }
    use crate::storage::{
        arrow_data::ArrowDataError,
        memtable::MemTableError,
        visibility::{SourceId, VisibilityError},
    };
    let deterministic = [
        RecoveryError::Arrow(ArrowDataError::ColumnCount),
        RecoveryError::Arrow(ArrowDataError::VectorBuffer("broken layout".into())),
        RecoveryError::Visibility(VisibilityError::UnknownSource(SourceId(1))),
        RecoveryError::MemTable(MemTableError::PositionExhausted),
        RecoveryError::Unsupported("future content".into()),
        RecoveryError::EmptyReferencedFile {
            path: PathBuf::from("empty.parquet"),
            kind: "data",
        },
        RecoveryError::MemTable(MemTableError::Arrow(ArrowDataError::TypeMismatch {
            name: "id".into(),
        })),
    ];
    for failure in deterministic {
        assert!(cacheable_recovery_error(&failure), "{failure}");
    }
    let wrapped_io =
        RecoveryError::Arrow(ArrowDataError::Arrow(arrow_schema::ArrowError::IoError(
            "wrapped I/O".into(),
            std::io::ErrorKind::PermissionDenied.into(),
        )));
    assert!(!cacheable_recovery_error(&wrapped_io));
    let nested_io = RecoveryError::MemTable(MemTableError::Arrow(ArrowDataError::Arrow(
        arrow_schema::ArrowError::IoError("nested I/O".into(), std::io::ErrorKind::Other.into()),
    )));
    assert!(!cacheable_recovery_error(&nested_io));
    let out_of_memory = || ArrowDataError::VectorAllocation {
        values: usize::MAX,
        source: Vec::<f32>::new().try_reserve_exact(usize::MAX).unwrap_err(),
    };
    assert!(!cacheable_recovery_error(&RecoveryError::Arrow(
        out_of_memory()
    )));
    assert!(!cacheable_recovery_error(&RecoveryError::MemTable(
        MemTableError::Arrow(out_of_memory())
    )));
}

#[test]
fn cached_failure_does_not_hide_absent_or_moved_collection_directory() {
    for missing in ["moved", "deleted", "no-schema"] {
        let root = tempfile::tempdir().unwrap();
        seed_lazy_collections(root.path());
        let dir = root.path().join("collections/c");
        let manifest = dir.join("manifest.json");
        let healthy = fs::read(&manifest).unwrap();
        fs::write(&manifest, b"{").unwrap();
        let db = test_db(root.path());
        let original = db.collection("", "c").unwrap_err().to_string();
        let schema = fs::read(dir.join("schema.json")).unwrap();
        match missing {
            "moved" => fs::rename(&dir, root.path().join("saved")).unwrap(),
            "deleted" => fs::remove_dir_all(&dir).unwrap(),
            _ => fs::remove_file(dir.join("schema.json")).unwrap(),
        }
        assert!(matches!(
            db.collection("", "c"),
            Err(EngineError::CollectionNotFound(_))
        ));
        assert!(db.open_failures.read().contains_key(&key("c")));
        assert_eq!(
            db.list_collections("").unwrap(),
            vec![("other".into(), LoadState::Loaded)]
        );
        if missing == "moved" {
            fs::rename(root.path().join("saved"), &dir).unwrap();
            fs::write(&manifest, healthy).unwrap();
            assert_eq!(db.collection("", "c").unwrap_err().to_string(), original);
        } else if missing == "no-schema" {
            fs::write(dir.join("schema.json"), schema).unwrap();
            assert_eq!(db.collection("", "c").unwrap_err().to_string(), original);
        }
        assert_eq!(db.collection("", "other").unwrap().read().count(), 1);
        db.drop_collection("", "c").unwrap();
        assert!(!db.open_failures.read().contains_key(&key("c")));
        db.create_collection("", "c", basic_schema()).unwrap();
        assert_eq!(db.collection("", "c").unwrap().read().count(), 0);
        db.close();
    }
}

#[cfg(feature = "fault-injection")]
#[test]
fn lazy_open_is_shared_by_same_name_and_parallel_across_names() {
    use std::sync::mpsc;
    use std::time::Duration;
    let root = tempfile::tempdir().unwrap();
    seed_lazy_collections(root.path());
    let db = Arc::new(test_db(root.path()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let opener = Arc::clone(&db);
    let opening = std::thread::spawn(move || {
        let _flight = opener.enter().unwrap();
        pause_open_cleanup_once(entered_tx, resume_rx);
        opener.collection("", "c").unwrap()
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let sibling = Arc::clone(&db);
    let (other_tx, other_rx) = mpsc::channel();
    let independent = std::thread::spawn(move || {
        let _flight = sibling.enter().unwrap();
        other_tx
            .send(sibling.collection("", "other").unwrap())
            .unwrap();
    });
    assert_eq!(
        other_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .read()
            .count(),
        1
    );
    independent.join().unwrap();
    let sibling = Arc::clone(&db);
    let (same_tx, same_rx) = mpsc::channel();
    let waiting = std::thread::spawn(move || {
        let _flight = sibling.enter().unwrap();
        same_tx.send(sibling.collection("", "c").unwrap()).unwrap();
    });
    assert!(matches!(
        same_rx.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    resume_tx.send(()).unwrap();
    let first = opening.join().unwrap();
    let same = same_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    waiting.join().unwrap();
    assert!(Arc::ptr_eq(&first, &same));
    assert!(db.name_locks.lock().is_empty());
    // 若重复恢复并清理，同名第二次访问会误删这份新放入的孤儿。
    let orphan = root
        .path()
        .join("collections/c/partitions/_default/data/late-orphan");
    fs::write(&orphan, b"keep").unwrap();
    assert!(Arc::ptr_eq(&first, &db.collection("", "c").unwrap()));
    assert!(orphan.exists());
    db.close();
}

#[cfg(feature = "fault-injection")]
#[test]
fn interrupted_cleanup_is_not_cached_and_name_lock_is_released() {
    use std::sync::mpsc;
    let root = tempfile::tempdir().unwrap();
    seed_lazy_collections(root.path());
    let db = test_db(root.path());
    let (entered_tx, _entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    drop(resume_tx);
    pause_open_cleanup_once(entered_tx, resume_rx);
    assert!(db.collection("", "c").is_err());
    assert!(db.open_failures.read().is_empty());
    assert!(db.name_locks.lock().is_empty());
    assert_eq!(db.collection("", "c").unwrap().read().count(), 1);
    db.close();
}

#[cfg(feature = "fault-injection")]
#[test]
fn lazy_open_close_waits_for_registration_before_releasing_lock() {
    use std::sync::mpsc;
    use std::time::Duration;
    let root = tempfile::tempdir().unwrap();
    seed_lazy_collections(root.path());
    let db = Arc::new(test_db(root.path()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let opener = Arc::clone(&db);
    let opening = std::thread::spawn(move || {
        let _flight = opener.enter().unwrap();
        pause_open_cleanup_once(entered_tx, resume_rx);
        opener.collection("", "c").unwrap()
    });
    entered_rx
        .recv_timeout(crate::data_dir::CLOSE_HANG_LIMIT)
        .unwrap();
    let closer = Arc::clone(&db);
    let (closed_tx, closed_rx) = mpsc::channel();
    let closing = std::thread::spawn(move || {
        closer.close();
        closed_tx.send(()).unwrap();
    });
    let waiting = matches!(
        closed_rx.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    let locked = matches!(
        DataDir::open(root.path()),
        Err(crate::data_dir::DataDirError::Locked { .. })
    );
    resume_tx.send(()).unwrap();
    opening.join().unwrap();
    closed_rx
        .recv_timeout(crate::data_dir::CLOSE_HANG_LIMIT)
        .unwrap();
    closing.join().unwrap();
    assert!(waiting);
    assert!(locked);
    assert!(matches!(db.enter(), Err(EngineError::Closed)));
    assert_eq!(
        test_db(root.path())
            .collection("", "c")
            .unwrap()
            .read()
            .count(),
        1
    );
}

#[cfg(feature = "fault-injection")]
#[test]
fn lazy_open_and_same_name_drop_recreate_do_not_share_old_handle() {
    use std::sync::mpsc;
    use std::time::Duration;
    let root = tempfile::tempdir().unwrap();
    seed_lazy_collections(root.path());
    let db = Arc::new(test_db(root.path()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let opener = Arc::clone(&db);
    let opening = std::thread::spawn(move || {
        let _flight = opener.enter().unwrap();
        pause_open_cleanup_once(entered_tx, resume_rx);
        opener.collection("", "c").unwrap()
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let changer = Arc::clone(&db);
    let (done_tx, done_rx) = mpsc::channel();
    let changing = std::thread::spawn(move || {
        let _flight = changer.enter().unwrap();
        changer.drop_collection("", "c").unwrap();
        changer.create_collection("", "c", basic_schema()).unwrap();
        done_tx.send(changer.collection("", "c").unwrap()).unwrap();
    });
    let waiting = matches!(
        done_rx.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    resume_tx.send(()).unwrap();
    let old = opening.join().unwrap();
    let new = done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    changing.join().unwrap();
    assert!(waiting);
    assert!(old.read().is_deleted());
    assert!(!Arc::ptr_eq(&old, &new));
    assert_eq!(new.read().count(), 0);
    assert!(matches!(
        db.flush_handle(&old, true),
        Err(EngineError::CollectionNotFound(_))
    ));
    assert_eq!(db.collection("", "other").unwrap().read().count(), 1);
    db.close();
}

#[cfg(feature = "fault-injection")]
#[test]
fn failure_cache_changes_at_directory_commit_even_when_sync_fails() {
    for creating in [true, false] {
        for point in [
            DirectoryPoint::BeforeRename,
            DirectoryPoint::CollectionsSync,
        ] {
            let root = tempfile::tempdir().unwrap();
            seed_lazy_collections(root.path());
            let manifest = root.path().join("collections/c/manifest.json");
            let healthy_manifest = fs::read(&manifest).unwrap();
            fs::write(&manifest, b"{").unwrap();
            let db = test_db(root.path());
            let original = db.collection("", "c").unwrap_err().to_string();
            if creating {
                // 外部移走目录后直接 create，专门检查成功提交是否清除旧判定。
                fs::rename(root.path().join("collections/c"), root.path().join("saved")).unwrap();
            }
            inject_directory_fault_once(
                if creating {
                    DirectoryOperation::Create
                } else {
                    DirectoryOperation::Drop
                },
                point,
                DirectoryFault::Error,
            );
            let error = if creating {
                db.create_collection("", "c", basic_schema())
            } else {
                db.drop_collection("", "c")
            }
            .unwrap_err();
            if point == DirectoryPoint::BeforeRename {
                assert!(
                    error
                        .to_string()
                        .contains("injected directory lifecycle failure")
                );
                // 再次读取损坏文件会重新缓存，掩盖提交点之前提前清除判定的错误。
                assert!(db.open_failures.read().contains_key(&key("c")));
                if !creating {
                    fs::write(&manifest, &healthy_manifest).unwrap();
                }
                if creating {
                    assert!(matches!(
                        db.collection("", "c"),
                        Err(EngineError::CollectionNotFound(_))
                    ));
                    db.create_collection("", "c", basic_schema()).unwrap();
                } else {
                    assert_eq!(db.collection("", "c").unwrap_err().to_string(), original);
                    db.drop_collection("", "c").unwrap();
                }
            } else {
                assert!(error.to_string().contains("durability is unconfirmed"));
                assert!(*db.write_gate.read());
                if creating {
                    assert_eq!(db.collection("", "c").unwrap().read().count(), 0);
                } else {
                    assert!(!db.collections.read().contains_key(&key("c")));
                }
            }
            assert!(!db.open_failures.read().contains_key(&key("c")));
            assert!(db.name_locks.lock().is_empty());
            db.close();
        }
    }
    let root = tempfile::tempdir().unwrap();
    seed_lazy_collections(root.path());
    fs::write(root.path().join("collections/c/manifest.json"), b"{").unwrap();
    let db = test_db(root.path());
    db.collection("", "c").unwrap_err();
    fs::remove_dir_all(root.path().join("collections/c")).unwrap();
    db.drop_collection("", "c").unwrap();
    assert!(!db.open_failures.read().contains_key(&key("c")));
    db.create_collection("", "c", basic_schema()).unwrap();
    assert_eq!(db.collection("", "c").unwrap().read().count(), 0);
    db.close();
}

#[test]
fn blocked_close_only_syncs_wal_and_leaves_manifest_untouched() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("blocked.db");
    let compute = || Compute::new(std::num::NonZeroUsize::MIN).unwrap();
    let db = Db::new(DataDir::open(&path).unwrap(), compute()).unwrap();
    db.create_collection("", "c", basic_schema()).unwrap();
    db.insert(
        "",
        "c",
        InsertBatch {
            num_rows: 1,
            columns: vec![
                ("id".to_owned(), InputValues::Int(vec![1])),
                (
                    "v".to_owned(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: vec![1.0, 0.0],
                    },
                ),
            ],
        },
    )
    .unwrap();
    *db.write_gate.write() = true;
    db.close();
    assert!(db.shutdown_failed());
    assert!(!path.join("collections/c/manifest.json").exists());
    assert!(
        path.join("collections/c/wal/wal_data_000001.arrow")
            .exists()
    );
    let reopened = Db::new(DataDir::open(&path).unwrap(), compute()).unwrap();
    assert_eq!(reopened.collection("", "c").unwrap().read().count(), 1);
    reopened.close();
}

#[cfg(feature = "fault-injection")]
#[test]
fn blocked_close_reports_failure_with_or_without_pending_maintenance() {
    use std::time::{Duration, Instant};

    for pending in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        let before = db
            .wait_for_maintenance("", "c", Duration::from_secs(10))
            .unwrap();
        assert_eq!(before.accepted, before.completed);
        assert_eq!(before.failed, 0);
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: 1,
                columns: vec![
                    ("id".into(), InputValues::Int(vec![1])),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0, 0.0],
                        },
                    ),
                ],
            },
        )
        .unwrap();
        let wal = root.path().join("collections/c/wal/wal_data_000001.arrow");
        let wal_before = fs::read(&wal).unwrap();
        let handle = db.collection("", "c").unwrap();
        // 维护不能越过闸门；关闭开始后才放行，固定积压任务的失败时机。
        let mut blocked = db.write_gate.write();
        *blocked = true;
        if pending {
            db.maintenance.enqueue(&handle).unwrap();
        }
        let closing = Arc::clone(&db);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            closing.close();
            done_tx.send(()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !db.gate.lock().cleanup_started {
            assert!(Instant::now() < deadline, "close did not start");
            std::thread::yield_now();
        }
        drop(blocked);
        done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        worker.join().unwrap();
        assert!(db.shutdown_failed(), "pending={pending}");
        let after = db
            .wait_for_maintenance("", "c", Duration::from_secs(10))
            .unwrap();
        assert_eq!(after.accepted, before.accepted + u64::from(pending));
        assert_eq!(after.completed, after.accepted);
        assert_eq!(after.failed, u64::from(pending));
        assert!(!root.path().join("collections/c/manifest.json").exists());
        assert_eq!(fs::read(&wal).unwrap(), wal_before);
        let reopened = test_db(root.path());
        assert_eq!(reopened.collection("", "c").unwrap().read().count(), 1);
        reopened.close();
        assert!(!reopened.shutdown_failed());
    }
}

#[test]
fn stale_handle_cannot_flush_after_drop_moved_its_directory() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("stale.db");
    let compute = Compute::new(std::num::NonZeroUsize::MIN).unwrap();
    let db = Db::new(DataDir::open(&path).unwrap(), compute).unwrap();
    db.create_collection("", "c", basic_schema()).unwrap();
    let stale = db.collection("", "c").unwrap();
    db.drop_collection("", "c").unwrap();
    assert!(matches!(
        db.flush_handle(&stale, true),
        Err(EngineError::CollectionNotFound(_))
    ));
    assert!(!path.join("collections/c").exists());
    db.close();
}
#[cfg(feature = "fault-injection")]
#[test]
fn lazy_cleanup_holds_shared_write_permission_before_name_lock() {
    use std::sync::mpsc;
    use std::time::Duration;
    let root = tempfile::tempdir().unwrap();
    let db = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
    )
    .unwrap();
    db.create_collection("", "c", basic_schema()).unwrap();
    db.close();
    let db = Db::new(
        DataDir::open(root.path()).unwrap(),
        Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
    )
    .unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let opener = Arc::clone(&db);
    let opening = std::thread::spawn(move || {
        pause_open_cleanup_once(entered_tx, resume_rx);
        opener.collection("", "c").unwrap();
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!db.write_gate.available());
    assert!(db.namespace.available());
    let lease = db.name_lease(&key("c"));
    assert!(lease.mutex().try_lock().is_none());
    resume_tx.send(()).unwrap();
    opening.join().unwrap();
    db.close();
}
#[cfg(feature = "fault-injection")]
#[test]
fn directory_changes_wait_for_an_unrelated_writer_before_taking_namespace() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    for creating in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
        )
        .unwrap();
        db.create_collection("", "writer", basic_schema()).unwrap();
        db.create_collection("", "victim", basic_schema()).unwrap();
        // 建表会排入后台维护，维护轮次也短暂持有写入许可；先等它们结束，下面观察到的
        // 许可占用才能归因于插入线程。
        let statuses = ["writer", "victim"].map(|name| {
            db.wait_for_maintenance("", name, Duration::from_secs(5))
                .unwrap();
            let handle = db.collection("", name).unwrap();
            Arc::clone(&handle.read().persistent().unwrap().maintenance_status)
        });
        let handle = db.collection("", "writer").unwrap();
        let state = handle.write();
        let writer = Arc::clone(&db);
        let writing = std::thread::spawn(move || {
            writer.insert(
                "",
                "writer",
                InsertBatch {
                    num_rows: 1,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![1])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1.0, 0.0],
                            },
                        ),
                    ],
                },
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while db.write_gate.available() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        // 主线程持有 writer 的状态写锁，不能再经 Db 取读锁；用事先取得的维护状态核对。
        for status in &statuses {
            assert!(
                status.wait(Duration::ZERO).is_ok(),
                "a maintenance round may hold the write permission"
            );
        }
        let changer = Arc::clone(&db);
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let changing = std::thread::spawn(move || {
            inject_directory_fault_once(
                if creating {
                    DirectoryOperation::Create
                } else {
                    DirectoryOperation::Drop
                },
                DirectoryPoint::CollectionsSync,
                DirectoryFault::Error,
            );
            started_tx.send(()).unwrap();
            let result = if creating {
                changer.create_collection("", "new", basic_schema())
            } else {
                changer.drop_collection("", "victim")
            };
            done_tx.send(result).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            done_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(db.namespace.available());
        drop(state);
        writing.join().unwrap().unwrap();
        assert!(
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("durability is unconfirmed")
        );
        changing.join().unwrap();
        assert_eq!(handle.read().count(), 1);
        assert!(
            db.flush_collection("", "writer")
                .unwrap_err()
                .to_string()
                .contains("blocked")
        );
        db.close();
    }
}
#[cfg(feature = "fault-injection")]
#[test]
fn metadata_writes_wait_for_an_in_flight_writer_and_hold_the_exclusive_permit() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    type Change = fn(&Db) -> Result<()>;
    let changes: [(Change, Change); 2] = [
        (
            |db| db.create_alias("", "writer", "a"),
            |db| {
                assert_eq!(db.describe_alias("", "a").unwrap(), "writer");
                assert_eq!(db.collection("", "a").unwrap().read().count(), 1);
                Ok(())
            },
        ),
        (
            |db| db.alter_collection("", "writer", &[("k".into(), "v".into())], &[]),
            |db| {
                let handle = db.collection("", "writer").unwrap();
                let collection = handle.read();
                assert_eq!(collection.schema().properties, [("k".into(), "v".into())]);
                assert_eq!(collection.count(), 1);
                Ok(())
            },
        ),
    ];
    for (change, check) in changes {
        let root = tempfile::tempdir().unwrap();
        let db = Db::new(
            DataDir::open(root.path()).unwrap(),
            Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
        )
        .unwrap();
        db.create_collection("", "writer", basic_schema()).unwrap();
        db.wait_for_maintenance("", "writer", Duration::from_secs(5))
            .unwrap();
        let handle = db.collection("", "writer").unwrap();
        let state = handle.write();
        let writer = Arc::clone(&db);
        let writing = std::thread::spawn(move || {
            writer.insert(
                "",
                "writer",
                InsertBatch {
                    num_rows: 1,
                    columns: vec![
                        ("id".into(), InputValues::Int(vec![1])),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: vec![1.0, 0.0],
                            },
                        ),
                    ],
                },
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while db.write_gate.available() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        let changer = Arc::clone(&db);
        let (done_tx, done_rx) = mpsc::channel();
        let changing = std::thread::spawn(move || {
            done_tx.send(change(&changer)).unwrap();
        });
        // 写入者持共享许可期间元数据写入不能开始，叶子锁也未被占住，读请求照常解析。
        assert!(matches!(
            done_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(db.database(DEFAULT_DATABASE).unwrap().aliases.available());
        drop(state);
        writing.join().unwrap().unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        changing.join().unwrap();
        check(&db).unwrap();
        db.close();
    }
}

/// 提交前重验独立于选取：映射去掉仍可见的行、没有更大序号的已提交删除的行，或输入块已被换掉时都拒绝，
/// 这时 manifest 还没有替换。
#[test]
fn the_recheck_rejects_rows_without_a_newer_committed_delete() {
    let root = tempfile::tempdir().unwrap();
    let db = test_db(root.path());
    db.create_collection("", "c", basic_schema()).unwrap();
    let batch = |ids: Vec<i64>| InsertBatch {
        num_rows: ids.len(),
        columns: vec![
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 2,
                    values: vec![1.0; ids.len() * 2],
                },
            ),
            ("id".into(), InputValues::Int(ids)),
        ],
    };
    db.insert("", "c", batch((0..6).collect())).unwrap();
    db.flush_collection("", "c").unwrap();
    db.delete("", "c", &[Pk::Int64(0), Pk::Int64(1)]).unwrap();
    db.flush_collection("", "c").unwrap();
    // 行 2 只被 upsert 覆盖，行 3 只有未提交的删除：都不可回收。
    db.insert("", "c", batch(vec![2])).unwrap();
    db.delete("", "c", &[Pk::Int64(3)]).unwrap();
    let handle = db.collection("", "c").unwrap();
    let view = handle.read().reclaim_view().unwrap().unwrap();
    let input = view.inputs[0].clone();
    let check = |gone: &[usize]| {
        let dropped: Vec<bool> = (0..6).map(|row| gone.contains(&row)).collect();
        let (prepared, mapping) = crate::storage::reclaim::prepare(
            &view.dir,
            &view.schema,
            input.clone(),
            &dropped,
            || false,
        )
        .unwrap();
        handle
            .read()
            .check_reclaim(&prepared.inputs[0], &mapping, 0..6)
            .map_err(|error| error.to_string())
    };
    assert_eq!(check(&[0, 1]), Ok(()));
    assert_eq!(check(&[0]), Ok(()));
    for row in [2, 3, 4] {
        assert!(
            check(&[0, row]).unwrap_err().contains("committed delete"),
            "row {row}"
        );
    }
    // 同一来源号下的块已不是准备时的那些：块数不同，或块数与行数相同但不是同一份数据。
    db.create_collection("", "d", basic_schema()).unwrap();
    db.insert("", "d", batch((0..6).collect())).unwrap();
    db.flush_collection("", "d").unwrap();
    let other = db.collection("", "d").unwrap();
    let other = other.read().reclaim_view().unwrap().unwrap();
    let (_, mapping) = crate::storage::reclaim::prepare(
        &view.dir,
        &view.schema,
        input.clone(),
        &[true, true, false, false, false, false],
        || false,
    )
    .unwrap();
    for chunks in [Vec::new(), other.inputs[0].chunks.clone()] {
        let replaced = crate::storage::compaction::Input {
            chunks,
            ..input.clone()
        };
        let error = handle.read().check_reclaim(&replaced, &mapping, 0..6);
        assert!(error.unwrap_err().to_string().contains("blocks changed"));
    }
    db.close();
}

/// 最后一个候选回收之后，主键表不再按删除前的行数占用空间；之后的写入照常。
#[cfg(feature = "fault-injection")]
#[test]
fn reclaiming_releases_the_spare_capacity_of_the_primary_key_tables() {
    for partitioned in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.set_reclaim_policy(30, 100);
        db.create_collection("", "c", basic_schema()).unwrap();
        if partitioned {
            db.create_partition("", "c", "p").unwrap();
        }
        let insert = |ids: std::ops::Range<i64>| {
            let n = ids.clone().count();
            let batch = InsertBatch {
                num_rows: n,
                columns: vec![
                    ("id".into(), InputValues::Int(ids.collect())),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: vec![1.0; n * 2],
                        },
                    ),
                ],
            };
            db.insert("", "c", batch).unwrap();
        };
        insert(0..8000);
        db.flush_collection("", "c").unwrap();
        // 另一个文件只有 upsert 的旧版本：粗查一直当它是候选，最后一轮因此没有重写任何文件。
        insert(8000..8400);
        db.flush_collection("", "c").unwrap();
        insert(8000..8300);
        let handle = db.collection("", "c").unwrap();
        assert!(handle.read().index_capacities().iter().all(|c| *c >= 8000));
        let pks: Vec<_> = (0..7500).map(Pk::Int64).collect();
        db.delete("", "c", &pks).unwrap();
        db.flush_collection("", "c").unwrap();
        let report = db
            .wait_for_reclaim("", "c", std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(report.reclaimed, 1);
        let capacities = handle.read().index_capacities();
        assert!(capacities.iter().all(|c| *c < 2000), "{capacities:?}");
        insert(7000..7600);
        assert_eq!(handle.read().count(), 1400);
        db.close();
    }
}

/// 删除记录分批移除，批次之间前台照常写入；重新插入的行与更新的删除不受影响，关闭时提前结束也不改变结果。
#[cfg(feature = "fault-injection")]
#[test]
fn delete_records_are_forgotten_in_batches_that_let_writes_through() {
    const WAIT: std::time::Duration = std::time::Duration::from_secs(60);
    const ROWS: i64 = 20_000;
    let batch = |ids: &[i64]| InsertBatch {
        num_rows: ids.len(),
        columns: vec![
            ("id".into(), InputValues::Int(ids.to_vec())),
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 2,
                    values: vec![1.0; ids.len() * 2],
                },
            ),
        ],
    };
    let keys = |ids: &[i64]| ids.iter().copied().map(Pk::Int64).collect::<Vec<_>>();
    // 哈希次序决定哪些主键在第一批，取遍整个范围才能同时覆盖已移除与未移除的记录。
    let again: Vec<_> = (0..ROWS).step_by(100).collect();
    let (gone, kept) = again.split_at(50);
    for (partitioned, closing) in [(false, false), (true, false), (false, true), (true, true)] {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(test_db(root.path()));
        db.set_reclaim_policy(30, 100);
        db.create_collection("", "c", basic_schema()).unwrap();
        if partitioned {
            db.create_partition("", "c", "p").unwrap();
        }
        let all: Vec<_> = (0..ROWS).collect();
        db.insert("", "c", batch(&all)).unwrap();
        db.flush_collection("", "c").unwrap();
        let (entered, arrived) = std::sync::mpsc::channel();
        let (resume, continued) = std::sync::mpsc::channel();
        db.pause_compaction_once(
            crate::CompactionPausePoint::BetweenForgetBatches,
            entered,
            continued,
        );
        db.delete("", "c", &keys(&all)).unwrap();
        db.flush_collection("", "c").unwrap();
        arrived.recv_timeout(WAIT).unwrap();
        let handle = db.collection("", "c").unwrap();
        // （已提交删除的条数，`again` 中仍有已提交删除的个数，`again` 中仍有任一删除的个数）。
        let records = || {
            let collection = handle.read();
            let visibility = &collection.persistent().unwrap().visibility;
            // 锁外挑选时的那份引用已经放掉，批次之间的修改不会复制整张表（0057）。
            assert_eq!(Arc::strong_count(visibility.committed_deletes()), 1);
            let count = |deleted: &dyn Fn(&Pk) -> bool| {
                again.iter().filter(|id| deleted(&Pk::Int64(**id))).count()
            };
            (
                visibility.committed_deletes().len(),
                count(&|pk| visibility.committed_delete_seq(pk).is_some()),
                count(&|pk| visibility.latest_delete(pk).is_some()),
            )
        };
        let (committed, present, _) = records();
        assert_eq!(
            committed,
            ROWS as usize - crate::storage::reclaim::CHECK_ROWS
        );
        assert!(present > 0 && present < again.len());
        db.insert("", "c", batch(&again)).unwrap();
        db.delete("", "c", &keys(gone)).unwrap();
        assert_eq!(handle.read().count(), kept.len());
        if closing {
            let target = Arc::clone(&db);
            let closer = std::thread::spawn(move || target.close());
            let until = std::time::Instant::now() + WAIT;
            while !db.is_closing() {
                assert!(std::time::Instant::now() < until);
                std::thread::yield_now();
            }
            resume.send(()).unwrap();
            closer.join().unwrap();
            assert!(!db.shutdown_failed());
            // 剩下的批次被放弃，关闭不等它们做完。
            assert!(records().0 > crate::storage::reclaim::CHECK_ROWS);
        } else {
            resume.send(()).unwrap();
            let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
            assert_eq!((report.reclaimed, report.reclaim_failed), (1, 0));
            // 只剩前台新写的那些删除。
            let (committed, _, deleted) = records();
            assert_eq!((committed, deleted), (0, gone.len()));
            // 移除结束后收缩，已提交表不保留峰值容量。
            assert_eq!(
                handle
                    .read()
                    .persistent()
                    .unwrap()
                    .visibility
                    .delete_table_stats()
                    .committed_bytes,
                0
            );
            assert_eq!(handle.read().count(), kept.len());
            db.close();
        }
        drop(handle);
        drop(db);
        let db = test_db(root.path());
        let handle = db.collection("", "c").unwrap();
        assert_eq!(handle.read().count(), kept.len());
        drop(handle);
        db.close();
    }
}

/// 0057：已提交删除表与可见结果逐步对照一个独立的参照模型。模型不取自实现：已提交删除取自每次 flush 时这一代
/// 留下的 tombstone（同一代内被后来的插入覆盖的删除不留），与 delta 文件同源；可见判定取所有删除的最大序号。
/// 合并与回收的 GC 只会让表变小，有害的移除由逐键的可见判定（包括重开之后）发现。
#[cfg(feature = "fault-injection")]
#[test]
fn committed_deletes_follow_a_reference_model() {
    use std::collections::HashMap;
    const WAIT: std::time::Duration = std::time::Duration::from_secs(60);
    const KEYS: i64 = 64;
    const STEPS: usize = 220;
    let mut reclaimed = 0;
    let mut compacted = 0;
    // （初始即有分区，主键为 VARCHAR）的四种组合；不带初始分区的两种在中途首次启用分区。
    for (partitioned, varchar) in [(false, false), (true, false), (false, true), (true, true)] {
        let root = tempfile::tempdir().unwrap();
        let schema = {
            let mut schema = basic_schema();
            if varchar {
                schema.fields[0] = FieldSchema::new("id", DataType::VarChar);
                schema.fields[0].is_primary = true;
                schema.fields[0].max_length = Some(32);
            }
            schema
        };
        let pk = |id: i64| {
            if varchar {
                Pk::VarChar(format!("doc-{id:04}"))
            } else {
                Pk::Int64(id)
            }
        };
        let batch = |ids: &[i64]| InsertBatch {
            num_rows: ids.len(),
            columns: vec![
                (
                    "id".into(),
                    if varchar {
                        InputValues::Str(ids.iter().map(|id| format!("doc-{id:04}")).collect())
                    } else {
                        InputValues::Int(ids.to_vec())
                    },
                ),
                (
                    "v".into(),
                    InputValues::FloatVector {
                        dim: 2,
                        values: vec![1.0; ids.len() * 2],
                    },
                ),
            ],
        };
        let mut db = test_db(root.path());
        db.set_reclaim_policy(30, 4);
        db.create_collection("", "c", schema).unwrap();
        // 后一半主键只写进分区 p，前一半只写进 _default：同一主键不跨分区，模型无需分区语义。
        let mut has_partition = partitioned;
        if partitioned {
            db.create_partition("", "c", "p").unwrap();
        }
        let mut rng = 0x5eed_u64 ^ u64::from(partitioned) << 1 ^ u64::from(varchar);
        let mut next = |bound: u64| {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (rng >> 33) % bound
        };
        // 模型：主键 → 最后一次插入的序号；所有删除的最大序号；这一代的 tombstone；已提交删除。
        let mut inserted: HashMap<i64, u64> = HashMap::new();
        let mut deleted: HashMap<i64, u64> = HashMap::new();
        let mut generation: HashMap<i64, u64> = HashMap::new();
        let mut committed: HashMap<i64, u64> = HashMap::new();
        let mut handle = db.collection("", "c").unwrap();
        for step in 0..STEPS {
            let choice = next(100);
            let ids: Vec<i64> = {
                let n = 1 + next(8) as usize;
                let mut ids: Vec<i64> = (0..n).map(|_| next(KEYS as u64) as i64).collect();
                ids.sort_unstable();
                ids.dedup();
                ids
            };
            let latest = |handle: &CollectionHandle, id: i64| {
                handle
                    .read()
                    .persistent()
                    .unwrap()
                    .visibility
                    .latest_delete(&pk(id))
            };
            if choice < 40 {
                let (low, high): (Vec<_>, Vec<_>) = ids.into_iter().partition(|id| *id < KEYS / 2);
                let high: Vec<_> = if has_partition { high } else { Vec::new() };
                for (ids, partition) in [(low, "_default"), (high, "p")] {
                    if ids.is_empty() {
                        continue;
                    }
                    db.insert_partition_with_pk_type("", "c", batch(&ids), partition)
                        .unwrap();
                    let seq = handle.read().persistent().unwrap().active.max_seq();
                    for id in ids {
                        inserted.insert(id, seq);
                        generation.remove(&id);
                    }
                }
            } else if choice < 75 {
                let pks: Vec<_> = ids.iter().map(|id| pk(*id)).collect();
                db.delete("", "c", &pks).unwrap();
                for id in ids {
                    // 插入与删除都在同一代、序号更大时 tombstone 才会出现；从实现读出这次删除的序号。
                    let seq = latest(&handle, id).unwrap();
                    if inserted.get(&id).is_none_or(|at| *at < seq) {
                        deleted.insert(id, seq);
                        generation.insert(id, seq);
                    }
                }
            } else if choice < 90 {
                db.flush_collection("", "c").unwrap();
                for (id, seq) in generation.drain() {
                    let at = committed.entry(id).or_insert(seq);
                    *at = (*at).max(seq);
                }
                let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
                assert_eq!((report.failed, report.reclaim_failed), (0, 0));
            } else if choice < 96 {
                let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
                reclaimed += report.reclaimed;
                compacted += report.completed;
                drop(handle);
                // 正常关闭先 flush，这一代的 tombstone 同样成为已提交删除；关闭时崩溃则只同步 WAL，重开时回放，
                // 这一代的删除仍未提交。
                let crash = next(2) == 0;
                if crash {
                    inject_close_finish_panic_once();
                }
                db.close();
                if !crash {
                    for (id, seq) in generation.drain() {
                        let at = committed.entry(id).or_insert(seq);
                        *at = (*at).max(seq);
                    }
                }
                drop(db);
                db = test_db(root.path());
                db.set_reclaim_policy(30, 4);
                handle = db.collection("", "c").unwrap();
                // 打开会调度维护；等它做完，下面才能断言没有别的已提交表引用。
                db.wait_for_reclaim("", "c", WAIT).unwrap();
            } else if !has_partition {
                // 首次启用分区：已提交、冻结代与活跃代的删除都要原样移交。
                db.create_partition("", "c", "p").unwrap();
                has_partition = true;
            }
            let collection = handle.read();
            let p = collection.persistent().unwrap();
            let table = p.visibility.committed_deletes();
            assert_eq!(Arc::strong_count(table), 1, "step {step}");
            for id in 0..KEYS {
                let key = pk(id);
                let live = inserted
                    .get(&id)
                    .is_some_and(|at| deleted.get(&id).is_none_or(|d| d < at));
                assert_eq!(
                    p.visibility.visible_data(&key, None).is_some(),
                    live,
                    "step {step} key {id}"
                );
                // 实现的已提交表是模型的子集，序号相同；缺的只能是 GC 移除的。
                if let Some(seq) = p.visibility.committed_delete_seq(&key) {
                    assert_eq!(committed.get(&id), Some(&seq), "step {step} key {id}");
                }
            }
            let expected = (0..KEYS)
                .filter(|id| {
                    inserted
                        .get(id)
                        .is_some_and(|at| deleted.get(id).is_none_or(|d| d < at))
                })
                .count();
            assert_eq!(p.visibility.live_count(), expected, "step {step}");
            assert_eq!(
                collection.count(),
                (0..KEYS)
                    .filter(|id| inserted
                        .get(id)
                        .is_some_and(|at| deleted.get(id).is_none_or(|d| d < at)))
                    .count(),
                "step {step}"
            );
        }
        let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
        reclaimed += report.reclaimed;
        compacted += report.completed;
        drop(handle);
        db.close();
    }
    // 随机序列确实走到了合并与回收（以及它们的 GC 与分批移除）。
    assert!(reclaimed > 0 && compacted > 0, "{reclaimed} {compacted}");
}

/// 0041 第 3 步：HNSW 图的后台构建、落盘、重开读入、损坏重建与清理。
mod graphs {
    use super::*;
    use std::time::Duration;

    const ROWS: usize = crate::graph_build::MIN_GRAPH_ROWS;
    /// 等后台建图的上限只用来发现挂起，不是性能断言。debug 构建的建图很慢：4 核机器上只有 1 个建图线程，
    /// 又与其他用例并行，依次建出的 2 万至 4 万行合并段加上被合并段上白做的构建，一次等待可达两分钟以上。
    /// 小于 CI `rust` job 的 20 分钟时限，真挂起时先在这里报出诊断信息。
    const BUILD_WAIT: Duration = Duration::from_secs(600);

    fn hnsw_collection(db: &Db) -> CollectionHandle {
        hnsw_rows(db, ROWS)
    }

    fn hnsw_rows(db: &Db, rows: usize) -> CollectionHandle {
        db.create_collection("", "c", basic_schema()).unwrap();
        db.create_index(
            "",
            "c",
            "v",
            IndexRequest {
                index_type: "HNSW".into(),
                metric_type: Some("L2".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let ids: Vec<i64> = (0..rows as i64).collect();
        let values: Vec<f32> = (0..rows)
            .flat_map(|i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
            .collect();
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: rows,
                columns: vec![
                    ("id".into(), InputValues::Int(ids)),
                    ("v".into(), InputValues::FloatVector { dim: 2, values }),
                ],
            },
        )
        .unwrap();
        db.flush_collection("", "c").unwrap();
        let handle = db.collection("", "c").unwrap();
        db.schedule_graphs(&handle);
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        handle
    }

    fn indexes(root: &std::path::Path) -> Vec<String> {
        let dir = root.join("collections/c/partitions/_default/indexes");
        let mut names: Vec<String> = match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect(),
            Err(_) => Vec::new(),
        };
        names.sort();
        names
    }

    fn graph_file(root: &std::path::Path) -> std::path::PathBuf {
        let names = indexes(root);
        let name = names
            .iter()
            .find(|n| n.ends_with(".v.hnsw.mlrs"))
            .unwrap_or_else(|| panic!("no graph file in {names:?}"));
        root.join("collections/c/partitions/_default/indexes")
            .join(name)
    }

    #[test]
    fn a_flushed_segment_gets_a_graph_file_and_reopen_reads_it_without_rebuilding() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        assert_eq!(handle.read().graph_count(), 1);
        let path = graph_file(root.path());
        let bytes = std::fs::read(&path).unwrap();
        drop(handle);
        db.close();
        drop(db);

        let db = test_db(root.path());
        let handle = db.collection("", "c").unwrap();
        handle.write().release();
        db.load_collection(&handle).unwrap();
        // 读入在 load 内同步完成，不等后台构建。
        assert_eq!(handle.read().graph_count(), 1);
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "not rebuilt");
        db.close();
    }

    /// 打开集合排的维护轮在 compaction 之后无条件 `schedule_graphs`；它可能落在 `load_collection` 已置为
    /// loaded、还没把读入的图挂上之间。这时排出的任务不能把磁盘上有效的图从头再建一遍。重建出的图与原文件
    /// 逐字节相同，只能从文件被换掉（inode 变化）看出来。
    #[cfg(unix)]
    #[test]
    fn a_graph_task_queued_while_load_reads_files_reuses_the_valid_file() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        drop(hnsw_collection(&db));
        let path = graph_file(root.path());
        let inode = std::fs::metadata(&path).unwrap().ino();
        db.close();
        drop(db);

        let db = test_db(root.path());
        // 打开排的维护轮落在 load 之前时不排任务（未 loaded），落在之后时与下面手动排的一样。
        let handle = db.collection("", "c").unwrap();
        // `load_collection` 的第一步：已 loaded，图还没读入。此刻维护轮排任务。
        handle.write().load().unwrap();
        db.schedule_graphs(&handle);
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 1);
        assert_eq!(
            std::fs::metadata(&path).unwrap().ino(),
            inode,
            "valid graph file was rebuilt and replaced"
        );
        db.close();
    }

    /// 索引定义变更清空全部字段的图槽位（0041 第 3 步设计第 1 条）。DropIndex 只能在 release 之后执行，
    /// 再次 load 时其余 HNSW 字段读入自己仍然有效的图文件；loaded 状态下的 CreateIndex 清空后重新排队，
    /// 其余字段同样读入原文件。两种情形都不从头重建（文件不被换掉）。
    #[cfg(unix)]
    #[test]
    fn index_changes_keep_the_other_hnsw_fields_graph_files() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let mut schema = basic_schema();
        let mut second = FieldSchema::new("w", DataType::FloatVector);
        second.dim = Some(2);
        schema.fields.push(second);
        db.create_collection("", "c", schema).unwrap();
        let hnsw = || IndexRequest {
            index_type: "HNSW".into(),
            metric_type: Some("L2".into()),
            ..Default::default()
        };
        db.create_index("", "c", "v", hnsw()).unwrap();
        db.create_index("", "c", "w", hnsw()).unwrap();
        let ids: Vec<i64> = (0..ROWS as i64).collect();
        let values: Vec<f32> = (0..ROWS)
            .flat_map(|i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
            .collect();
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: ROWS,
                columns: vec![
                    ("id".into(), InputValues::Int(ids)),
                    (
                        "v".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: values.clone(),
                        },
                    ),
                    ("w".into(), InputValues::FloatVector { dim: 2, values }),
                ],
            },
        )
        .unwrap();
        db.flush_collection("", "c").unwrap();
        let handle = db.collection("", "c").unwrap();
        db.schedule_graphs(&handle);
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 2);
        let graph = |field: &str| {
            let names: Vec<_> = indexes(root.path())
                .into_iter()
                .filter(|name| name.ends_with(&format!(".{field}.hnsw.mlrs")))
                .collect();
            assert!(names.len() <= 1, "{names:?}");
            names.first().map(|name| {
                root.path()
                    .join("collections/c/partitions/_default/indexes")
                    .join(name)
            })
        };
        let kept = graph("w").expect("graph file for w");
        let inode = std::fs::metadata(&kept).unwrap().ino();

        assert!(
            db.drop_index("", "c", "v", "").is_err(),
            "loaded collection"
        );
        handle.write().release();
        db.drop_index("", "c", "v", "").unwrap();
        db.load_collection(&handle).unwrap();
        assert_eq!(handle.read().graph_count(), 1, "w lost its graph");
        assert!(graph("v").is_none(), "{:?}", indexes(root.path()));
        assert_eq!(
            std::fs::metadata(&kept).unwrap().ino(),
            inode,
            "w was rebuilt"
        );

        // loaded 状态下重新建 v：v 从头建图，w 仍读入原文件。
        db.create_index("", "c", "v", hnsw()).unwrap();
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 2);
        assert!(graph("v").is_some());
        assert_eq!(
            std::fs::metadata(&kept).unwrap().ino(),
            inode,
            "w was rebuilt"
        );
        db.close();
    }

    /// 回收重写出的文件自动排队建图，旧文件的图文件随旧文件删除；过滤与检索走新图。
    #[cfg(feature = "fault-injection")]
    #[test]
    fn a_reclaimed_file_gets_its_own_graph_and_the_old_graph_file_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_rows(&db, ROWS + ROWS / 2);
        let old = graph_file(root.path());
        db.set_reclaim_policy(30, ROWS / 2);
        let pks: Vec<_> = (0..ROWS as i64 / 2).map(Pk::Int64).collect();
        db.delete("", "c", &pks).unwrap();
        db.flush_collection("", "c").unwrap();
        let report = db.wait_for_reclaim("", "c", BUILD_WAIT).unwrap();
        assert_eq!(report.reclaimed, 1);
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 1);
        let new = graph_file(root.path());
        assert_ne!(new, old);
        assert!(!old.exists());
        assert_eq!(handle.read().count(), ROWS);
        db.close();
    }

    #[test]
    fn a_corrupt_graph_file_is_rebuilt_without_an_error() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        let path = graph_file(root.path());
        let good = std::fs::read(&path).unwrap();
        drop(handle);
        db.close();
        drop(db);
        let mut bad = good.clone();
        let mid = bad.len() / 2;
        bad[mid] ^= 0x55;
        std::fs::write(&path, &bad).unwrap();

        let db = test_db(root.path());
        let handle = db.collection("", "c").unwrap();
        handle.write().release();
        db.load_collection(&handle).unwrap();
        assert_eq!(handle.read().graph_count(), 0, "invalid file is not used");
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 1);
        // 同一段、同一种子：重建结果与原文件逐字节相同。
        assert_eq!(std::fs::read(&path).unwrap(), good);
        db.close();
    }

    #[test]
    fn release_drops_graphs_and_drop_index_deletes_the_file() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        handle.write().release();
        assert_eq!(handle.read().graph_count(), 0);
        db.load_collection(&handle).unwrap();
        assert_eq!(handle.read().graph_count(), 1);
        handle.write().release();
        db.drop_index("", "c", "v", "").unwrap();
        assert!(
            !indexes(root.path()).iter().any(|n| n.contains(".mlrs")),
            "{:?}",
            indexes(root.path())
        );
        db.close();
    }

    #[test]
    fn opening_removes_temp_files_and_graphs_of_unknown_segments() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        let dir = graph_file(root.path()).parent().unwrap().to_path_buf();
        drop(handle);
        db.close();
        drop(db);
        std::fs::write(dir.join("data_9.v.hnsw.mlrs.tmp-3"), b"partial").unwrap();
        std::fs::write(dir.join("data_999999.v.hnsw.mlrs"), b"orphan").unwrap();

        let db = test_db(root.path());
        db.collection("", "c").unwrap();
        let names = indexes(root.path());
        assert_eq!(
            names.iter().filter(|n| n.contains(".mlrs")).count(),
            1,
            "{names:?}"
        );
        db.close();
    }

    #[test]
    fn segments_below_the_threshold_get_no_graph() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
        db.create_index(
            "",
            "c",
            "v",
            IndexRequest {
                index_type: "HNSW".into(),
                metric_type: Some("L2".into()),
                ..Default::default()
            },
        )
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
                            values: vec![0.0, 1.0, 1.0, 0.0],
                        },
                    ),
                ],
            },
        )
        .unwrap();
        db.flush_collection("", "c").unwrap();
        let handle = db.collection("", "c").unwrap();
        db.schedule_graphs(&handle);
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 0);
        db.close();
    }

    fn search(
        handle: &CollectionHandle,
        db: &Db,
        q: [f32; 2],
        limit: usize,
        ef: Option<&str>,
    ) -> Vec<(i64, u32)> {
        let mut params = serde_json::Map::new();
        if let Some(ef) = ef {
            params.insert("ef".into(), serde_json::Value::String(ef.into()));
        }
        let req = crate::collection::SearchRequest {
            anns_field: None,
            vectors: crate::collection::QueryVectors::Dense(vec![q.to_vec()]),
            metric_type: Some("L2".into()),
            limit,
            offset: 0,
            output_fields: vec![],
            params,
            negative_top_k: false,
        };
        let hits = handle
            .read()
            .search(req, db.compute())
            .unwrap()
            .hits
            .remove(0);
        hits.rows
            .pks
            .iter()
            .zip(&hits.scores)
            .map(|(pk, s)| match pk {
                Pk::Int64(i) => (*i, s.to_bits()),
                _ => unreachable!(),
            })
            .collect()
    }

    fn queries() -> Vec<[f32; 2]> {
        (0..40)
            .map(|i| [(i as f32 * 0.71) % 7.0, (i as f32 * 0.29) % 5.0])
            .collect()
    }

    /// 有图时检索走图：返回的每个分数与 FLAT 对同一主键逐位相同，召回达标。
    #[test]
    fn search_uses_the_graph_and_scores_match_flat() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        let before = crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed);
        let mut hit = 0;
        for q in queries() {
            let graph = search(&handle, &db, q, 10, Some("10"));
            // ef 无法解析时不用图，等同 FLAT。
            let flat = search(&handle, &db, q, 10, Some("not a number"));
            assert_eq!(graph.len(), 10);
            for (pk, bits) in &graph {
                if let Some((_, want)) = flat.iter().find(|(p, _)| p == pk) {
                    assert_eq!(bits, want);
                }
            }
            hit += graph
                .iter()
                .filter(|g| flat.iter().any(|f| f.0 == g.0))
                .count();
        }
        assert!(crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed) >= before + 40);
        assert!(hit as f64 / 400.0 >= 0.95, "recall {}", hit as f64 / 400.0);
        db.close();
    }

    #[test]
    fn deleted_rows_are_never_returned_by_the_graph() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        // 留下的有效行仍多于 GRAPH_FLAT_FACTOR × 10，检索走图。
        let gone: Vec<Pk> = (0..1000).map(Pk::Int64).collect();
        db.delete("", "c", &gone).unwrap();
        let before = crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed);
        for q in queries() {
            let graph = search(&handle, &db, q, 10, Some("10"));
            let flat = search(&handle, &db, q, 10, Some("x"));
            assert_eq!(graph.len(), 10);
            assert!(graph.iter().all(|(pk, _)| *pk >= 1000), "{graph:?}");
            for (pk, bits) in &graph {
                if let Some((_, want)) = flat.iter().find(|(p, _)| p == pk) {
                    assert_eq!(bits, want);
                }
            }
        }
        assert!(crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed) >= before + 40);
        db.close();
    }

    /// 窗口使有效行不足实际 ef 的 GRAPH_FLAT_FACTOR 倍时走 FLAT，结果与 FLAT 完全相同。
    #[test]
    fn a_large_window_falls_back_to_exact_flat() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        for q in queries().into_iter().take(5) {
            assert_eq!(
                search(&handle, &db, q, 500, None),
                search(&handle, &db, q, 500, Some("x"))
            );
        }
        db.close();
    }

    /// 图返回不足前 take 名（这里让入口不可达）时该段改为扫描，结果与 FLAT 完全相同。
    #[test]
    fn a_graph_that_finds_too_few_rows_falls_back_to_flat() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        handle.read().make_graphs_unreachable();
        for q in queries().into_iter().take(5) {
            let got = search(&handle, &db, q, 10, Some("10"));
            assert_eq!(got.len(), 10);
            assert_eq!(got, search(&handle, &db, q, 10, Some("x")));
        }
        db.close();
    }

    /// 查询多于一波（单段、take 10 时每波 8192 条）时分波提交，每条的结果与单独检索逐位相同。
    #[test]
    fn many_queries_are_searched_in_waves() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        let qs: Vec<[f32; 2]> = (0..20_000)
            .map(|i| [(i as f32 * 0.0039) % 7.0, (i as f32 * 0.0021) % 5.0])
            .collect();
        let before = crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed);
        let req = crate::collection::SearchRequest {
            anns_field: None,
            vectors: crate::collection::QueryVectors::Dense(
                qs.iter().map(|q| q.to_vec()).collect(),
            ),
            metric_type: Some("L2".into()),
            limit: 10,
            offset: 0,
            output_fields: vec![],
            params: serde_json::Map::from_iter([("ef".into(), "10".into())]),
            negative_top_k: false,
        };
        let all = handle.read().search(req, db.compute()).unwrap().hits;
        assert!(crate::collection::GRAPH_SEARCHES.load(Ordering::Relaxed) >= before + 19_000);
        assert_eq!(all.len(), qs.len());
        for i in (0..qs.len()).step_by(997) {
            let got: Vec<(i64, u32)> = all[i]
                .rows
                .pks
                .iter()
                .zip(&all[i].scores)
                .map(|(pk, s)| match pk {
                    Pk::Int64(id) => (*id, s.to_bits()),
                    _ => unreachable!(),
                })
                .collect();
            assert_eq!(got.len(), 10);
            assert_eq!(
                got,
                search(&handle, &db, qs[i], 10, Some("10")),
                "query {i}"
            );
        }
        db.close();
    }

    /// 建图中途 panic：构建线程捕获后按退避重排，重建成功；关闭不挂住（0041 第 6 步「取消、关闭与失败」）。
    #[test]
    fn a_panicking_build_is_retried_and_close_does_not_hang() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        let path = graph_file(root.path());
        handle.write().release();
        std::fs::remove_file(&path).unwrap();
        GRAPH_PANIC.lock().unwrap().push(root.path().to_path_buf());
        db.load_collection(&handle).unwrap();
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert!(GRAPH_PANIC.lock().unwrap().is_empty(), "the hook fired");
        assert_eq!(handle.read().graph_count(), 1);
        assert!(path.exists());
        db.close();
    }

    /// 让下一次构建停在发布的给定暂停点，返回（已暂停的通知，恢复发送端）。
    fn pause_next_publish_at(
        root: &std::path::Path,
        point: GraphPausePoint,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        GRAPH_PAUSE
            .lock()
            .unwrap()
            .push((root.to_path_buf(), point, paused_tx, resume_rx));
        (paused_rx, resume_tx)
    }

    /// 删除图文件后 release + load，使构建重新排队，停在发布的给定暂停点。
    fn rebuild_paused_at(
        db: &Arc<Db>,
        root: &std::path::Path,
        handle: &CollectionHandle,
        point: GraphPausePoint,
    ) -> std::sync::mpsc::Sender<()> {
        handle.write().release();
        std::fs::remove_file(graph_file(root)).unwrap();
        let (paused, resume) = pause_next_publish_at(root, point);
        db.load_collection(handle).unwrap();
        paused.recv_timeout(BUILD_WAIT).unwrap();
        resume
    }

    /// 停在写完临时文件、取 flush 锁之前。
    fn rebuild_paused(
        db: &Arc<Db>,
        root: &std::path::Path,
        handle: &CollectionHandle,
    ) -> std::sync::mpsc::Sender<()> {
        rebuild_paused_at(db, root, handle, GraphPausePoint::Publish)
    }

    /// 报告失败并排队重试的、属于本用例目录的构建数。
    fn failed_builds(root: &std::path::Path) -> usize {
        crate::graph_build::FAILED_BUILDS
            .lock()
            .unwrap()
            .iter()
            .filter(|dir| dir.starts_with(root))
            .count()
    }

    /// 构建停在发布的给定暂停点时，再写三批同样大小的段并合并，直到暂停中的段被合并掉、文件已删除；然后
    /// 放行。这一轮作废，不报失败、不重试，不留临时文件，合并出的新段另建图。
    fn replaced_while_paused_at(point: GraphPausePoint) {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        let resume = rebuild_paused_at(&db, root.path(), &handle, point);
        let data_dir = root.path().join("collections/c/partitions/_default/data");
        let before: Vec<_> = std::fs::read_dir(&data_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(before.len(), 1);
        for round in 1..4 {
            let start = (round * ROWS) as i64;
            let ids: Vec<i64> = (start..start + ROWS as i64).collect();
            let values: Vec<f32> = ids
                .iter()
                .flat_map(|&i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
                .collect();
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: ROWS,
                    columns: vec![
                        ("id".into(), InputValues::Int(ids)),
                        ("v".into(), InputValues::FloatVector { dim: 2, values }),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", "c").unwrap();
        }
        // 合并由维护线程在 flush 后发起，这里同时直接调用；两者都在 flush 锁内提交，谁先做都一样。
        let deadline = std::time::Instant::now() + BUILD_WAIT;
        while before[0].exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the paused build's segment was never merged"
            );
            let _ = db.compact_handle(&handle);
            std::thread::sleep(Duration::from_millis(50));
        }
        resume.send(()).unwrap();
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(failed_builds(root.path()), 0, "{point:?}");
        db.schedule_graphs(&handle);
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        let names = indexes(root.path());
        assert!(!names.iter().any(|n| n.contains(".tmp-")), "{names:?}");
        assert_eq!(handle.read().graph_count(), 1);
        db.close();
    }

    /// 发布前在锁外读旧段文件长度会读到 ENOENT，曾被当作失败打印并按退避重排。
    #[test]
    fn a_segment_replaced_before_publish_is_dropped_without_a_failure() {
        replaced_while_paused_at(GraphPausePoint::Prepare);
    }

    /// 第一次复核之后才被替换：目录还在，临时文件照常写出，第二次复核时丢弃并删除。
    #[test]
    fn a_segment_replaced_after_the_first_check_is_dropped_without_a_failure() {
        replaced_while_paused_at(GraphPausePoint::Write);
    }

    /// 孤儿清理有告警没做完时，由持共享许可的前台 flush 或后台维护重试（这里直接调用，不取独占许可）；
    /// 重试可能落在构建线程写完临时文件、还没取 flush 锁改名之间：它不把在途发布的临时文件当作孤儿删掉，
    /// 发布照常改名成功，不报失败。
    #[test]
    fn pending_partition_cleanup_keeps_the_temp_file_of_a_publish_in_flight() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        let resume = rebuild_paused(&db, root.path(), &handle);
        assert!(indexes(root.path()).iter().any(|n| n.contains(".tmp-")));
        handle.write().persistent_mut().unwrap().partition_cleanup = true;
        db.cleanup_partition_files(&handle).unwrap();
        assert!(!handle.read().persistent().unwrap().partition_cleanup);
        assert!(indexes(root.path()).iter().any(|n| n.contains(".tmp-")));
        resume.send(()).unwrap();
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(failed_builds(root.path()), 0);
        assert_eq!(handle.read().graph_count(), 1);
        assert!(graph_file(root.path()).exists());
        assert!(!indexes(root.path()).iter().any(|n| n.contains(".tmp-")));
        db.close();
    }

    /// 段仍是当前段时写临时文件失败是真故障：照常报告并按退避重试，恢复后重建成功。
    #[test]
    fn a_write_failure_of_a_current_segment_is_reported_and_retried() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        let resume = rebuild_paused_at(&db, root.path(), &handle, GraphPausePoint::Write);
        let dir = root
            .path()
            .join("collections/c/partitions/_default/indexes");
        let aside = root.path().join("indexes-aside");
        std::fs::rename(&dir, &aside).unwrap();
        std::fs::write(&dir, b"not a directory").unwrap();
        let (paused, again) = pause_next_publish_at(root.path(), GraphPausePoint::Prepare);
        resume.send(()).unwrap();
        paused.recv_timeout(BUILD_WAIT).unwrap();
        assert_eq!(failed_builds(root.path()), 1);
        std::fs::remove_file(&dir).unwrap();
        std::fs::rename(&aside, &dir).unwrap();
        again.send(()).unwrap();
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 1);
        assert!(graph_file(root.path()).exists());
        db.close();
    }

    #[test]
    fn drop_index_while_a_build_waits_to_publish_leaves_no_graph() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        let resume = rebuild_paused(&db, root.path(), &handle);
        handle.write().release();
        db.drop_index("", "c", "v", "").unwrap();
        resume.send(()).unwrap();
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 0);
        assert!(
            !indexes(root.path()).iter().any(|n| n.contains(".mlrs")),
            "{:?}",
            indexes(root.path())
        );
        db.close();
    }

    #[test]
    fn release_while_a_build_waits_to_publish_discards_it() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        let resume = rebuild_paused(&db, root.path(), &handle);
        handle.write().release();
        resume.send(()).unwrap();
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 0);
        assert!(
            !indexes(root.path()).iter().any(|n| n.contains(".mlrs")),
            "{:?}",
            indexes(root.path())
        );
        db.close();
    }

    /// drop、清空与改名要取独占许可，等发布结束才执行；之后旧图不会出现在新目录里。
    #[test]
    fn namespace_changes_wait_for_the_publish_and_never_resurrect_a_graph() {
        for op in ["drop", "truncate", "rename"] {
            let root = tempfile::tempdir().unwrap();
            let db = test_db(root.path());
            let handle = hnsw_collection(&db);
            let resume = rebuild_paused(&db, root.path(), &handle);
            // 停在发布前的段槽位为空，这里拿到的是同一轮的任务；操作完成后它们都应已取消。
            let tasks = handle.read().graph_tasks(&Arc::downgrade(&handle));
            assert!(!tasks.is_empty() && !tasks.iter().any(|t| t.cancelled()));
            drop(handle);
            let worker = {
                let db = Arc::clone(&db);
                std::thread::spawn(move || match op {
                    "drop" => db.drop_collection("", "c"),
                    "truncate" => db.truncate_collection("", "c"),
                    _ => db.rename_collection("", "c", "d", ""),
                })
            };
            std::thread::sleep(Duration::from_millis(200));
            assert!(
                !worker.is_finished(),
                "{op} must wait for the shared permit"
            );
            resume.send(()).unwrap();
            worker.join().unwrap().unwrap();
            assert!(tasks.iter().all(|t| t.cancelled()), "{op}");
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            match op {
                "drop" => assert!(!root.path().join("collections/c").exists()),
                "truncate" => {
                    assert!(
                        !indexes(root.path()).iter().any(|n| n.contains(".mlrs")),
                        "{op}"
                    )
                }
                _ => {
                    let dir = root
                        .path()
                        .join("collections/d/partitions/_default/indexes");
                    let names: Vec<_> = std::fs::read_dir(&dir)
                        .unwrap()
                        .map(|e| e.unwrap().file_name().into_string().unwrap())
                        .collect();
                    assert!(!names.iter().any(|n| n.contains(".tmp-")), "{names:?}");
                    assert!(!root.path().join("collections/c").exists());
                }
            }
            db.close();
        }
    }

    #[test]
    fn blocked_database_writes_keep_the_graph_in_memory_only() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        handle.write().release();
        std::fs::remove_file(graph_file(root.path())).unwrap();
        *db.write_gate.write() = true;
        db.load_collection(&handle).unwrap();
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 1);
        assert!(!indexes(root.path()).iter().any(|n| n.contains(".mlrs")));
        *db.write_gate.write() = false;
        db.close();
    }

    #[test]
    fn compaction_replaces_the_graphs_of_merged_segments() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        for round in 1..4 {
            let start = (round * ROWS) as i64;
            let ids: Vec<i64> = (start..start + ROWS as i64).collect();
            let values: Vec<f32> = ids
                .iter()
                .flat_map(|&i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
                .collect();
            db.insert(
                "",
                "c",
                InsertBatch {
                    num_rows: ROWS,
                    columns: vec![
                        ("id".into(), InputValues::Int(ids)),
                        ("v".into(), InputValues::FloatVector { dim: 2, values }),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", "c").unwrap();
        }
        let data_dir = root.path().join("collections/c/partitions/_default/data");
        let deadline = std::time::Instant::now() + BUILD_WAIT;
        loop {
            db.schedule_graphs(&handle);
            db.wait_graph_builds(BUILD_WAIT).unwrap();
            let data: Vec<String> = std::fs::read_dir(&data_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            let graphs: Vec<String> = indexes(root.path())
                .into_iter()
                .filter(|n| n.ends_with(".mlrs"))
                .collect();
            if data.len() == 1 && graphs.len() == 1 {
                let stem = data[0].trim_end_matches(".parquet");
                assert!(
                    graphs[0].starts_with(&format!("{stem}.")),
                    "{graphs:?} vs {data:?}"
                );
                assert_eq!(handle.read().graph_count(), 1);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "data {data:?} graphs {graphs:?}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        db.close();
    }

    #[test]
    fn close_waits_for_the_builders_before_unlocking() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let handle = hnsw_collection(&db);
        handle.write().release();
        // 删掉图文件，load 后排队重建；不等它完成就关闭。
        std::fs::remove_file(graph_file(root.path())).unwrap();
        db.load_collection(&handle).unwrap();
        drop(handle);
        db.close();
        drop(db);
        // LOCK 已释放，且没有残留的临时文件。
        let reopened = DataDir::open(root.path()).unwrap();
        drop(reopened);
        assert!(!indexes(root.path()).iter().any(|n| n.contains(".tmp-")));
    }

    fn high_dim_schema(dim: usize) -> CollectionSchema {
        let mut id = FieldSchema::new("id", DataType::Int64);
        id.is_primary = true;
        let mut v = FieldSchema::new("v", DataType::FloatVector);
        v.dim = Some(dim as i64);
        CollectionSchema {
            functions: Vec::new(),
            fields: vec![id, v],
            enable_dynamic_field: false,
            properties: vec![],
        }
    }

    fn prng_vectors(rows: usize, dim: usize, mut seed: u64) -> Vec<f32> {
        let mut out = Vec::with_capacity(rows * dim);
        for _ in 0..(rows * dim) {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            out.push(((seed >> 40) as f32) / ((1u64 << 24) as f32));
        }
        out
    }

    fn search_vec(
        handle: &CollectionHandle,
        db: &Db,
        q: Vec<f32>,
        limit: usize,
        ef: Option<&str>,
    ) -> Vec<(i64, u32)> {
        let mut params = serde_json::Map::new();
        if let Some(ef) = ef {
            params.insert("ef".into(), serde_json::Value::String(ef.into()));
        }
        let req = crate::collection::SearchRequest {
            anns_field: None,
            vectors: crate::collection::QueryVectors::Dense(vec![q]),
            metric_type: Some("L2".into()),
            limit,
            offset: 0,
            output_fields: vec![],
            params,
            negative_top_k: false,
        };
        let hits = handle
            .read()
            .search(req, db.compute())
            .unwrap()
            .hits
            .remove(0);
        hits.rows
            .pks
            .iter()
            .zip(&hits.scores)
            .map(|(pk, s)| match pk {
                Pk::Int64(i) => (*i, s.to_bits()),
                _ => unreachable!(),
            })
            .collect()
    }

    /// 0053：AUTOINDEX 与显式 HNSW 产出逐字节相同的图文件、重开同步读入不重建、走图检索与 HNSW 逐条一致，
    /// 且在 16 维小 ef 下与 FLAT 存在确定性近似差异（免疫全局计数器并发干扰）。
    #[test]
    fn autoindex_builds_reopens_and_searches_with_graph_matching_hnsw() {
        const DIM: usize = 16;
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let values = prng_vectors(ROWS, DIM, 0x9e37_79b9_7f4a_7c15);
        let ids: Vec<i64> = (0..ROWS as i64).collect();
        for (name, kind) in [
            ("auto_c", "AUTOINDEX"),
            ("hnsw_c", "HNSW"),
            ("flat_c", "FLAT"),
        ] {
            db.create_collection("", name, high_dim_schema(DIM))
                .unwrap();
            db.create_index(
                "",
                name,
                "v",
                IndexRequest {
                    index_type: kind.into(),
                    metric_type: Some("L2".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            db.insert(
                "",
                name,
                InsertBatch {
                    num_rows: ROWS,
                    columns: vec![
                        ("id".into(), InputValues::Int(ids.clone())),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: DIM,
                                values: values.clone(),
                            },
                        ),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", name).unwrap();
            let handle = db.collection("", name).unwrap();
            db.schedule_graphs(&handle);
        }
        db.wait_graph_builds(BUILD_WAIT).unwrap();

        let auto_h = db.collection("", "auto_c").unwrap();
        let hnsw_h = db.collection("", "hnsw_c").unwrap();
        let flat_h = db.collection("", "flat_c").unwrap();
        assert_eq!(auto_h.read().graph_count(), 1);
        assert_eq!(hnsw_h.read().graph_count(), 1);
        assert_eq!(flat_h.read().graph_count(), 0);

        let read_mlrs = |col: &str| {
            let dir = root
                .path()
                .join(format!("collections/{col}/partitions/_default/indexes"));
            let mut found: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.ends_with(".v.hnsw.mlrs"))
                })
                .collect();
            found.sort();
            assert_eq!(found.len(), 1, "{col}: {found:?}");
            (found[0].clone(), std::fs::read(&found[0]).unwrap())
        };
        let (auto_path, auto_bytes) = read_mlrs("auto_c");
        let (_, hnsw_bytes) = read_mlrs("hnsw_c");
        assert_eq!(auto_bytes, hnsw_bytes);

        // 10,000 行 > 800 * ef (ef=4 → 3,200)，检索走图。
        let query_vals = prng_vectors(40, DIM, 0xbf58_476d_1ce4_e5b9);
        let mut differed_from_flat = 0usize;
        for q in query_vals.as_chunks::<DIM>().0 {
            let auto_hits = search_vec(&auto_h, &db, q.to_vec(), 4, Some("4"));
            let hnsw_hits = search_vec(&hnsw_h, &db, q.to_vec(), 4, Some("4"));
            let flat_hits = search_vec(&flat_h, &db, q.to_vec(), 4, None);
            assert_eq!(auto_hits, hnsw_hits);
            for (pk, bits) in &auto_hits {
                if let Some((_, want)) = flat_hits.iter().find(|(p, _)| p == pk) {
                    assert_eq!(bits, want);
                }
            }
            if auto_hits != flat_hits {
                differed_from_flat += 1;
            }
        }
        assert!(
            differed_from_flat > 0,
            "16-dim ef=4 HNSW search must exhibit approximate difference from FLAT"
        );

        drop((auto_h, hnsw_h, flat_h));
        db.close();
        drop(db);

        // 重开后 load 同步读入已有 .hnsw.mlrs，不重写。
        let db = test_db(root.path());
        let auto_h = db.collection("", "auto_c").unwrap();
        auto_h.write().release();
        db.load_collection(&auto_h).unwrap();
        assert_eq!(auto_h.read().graph_count(), 1);
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(std::fs::read(&auto_path).unwrap(), auto_bytes);
        db.close();
    }

    /// 0053：AUTOINDEX 透传 M / efConstruction 参数；非法参数时跳过建图回退 FLAT 且不报错。
    #[test]
    fn autoindex_forwards_params_and_falls_back_on_invalid_params() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let ids: Vec<i64> = (0..ROWS as i64).collect();
        let values: Vec<f32> = (0..ROWS)
            .flat_map(|i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
            .collect();
        let make = |name: &str, kind: &str, params: serde_json::Map<String, serde_json::Value>| {
            db.create_collection("", name, basic_schema()).unwrap();
            db.create_index(
                "",
                name,
                "v",
                IndexRequest {
                    index_type: kind.into(),
                    metric_type: Some("L2".into()),
                    params,
                    ..Default::default()
                },
            )
            .unwrap();
            db.insert(
                "",
                name,
                InsertBatch {
                    num_rows: ROWS,
                    columns: vec![
                        ("id".into(), InputValues::Int(ids.clone())),
                        (
                            "v".into(),
                            InputValues::FloatVector {
                                dim: 2,
                                values: values.clone(),
                            },
                        ),
                    ],
                },
            )
            .unwrap();
            db.flush_collection("", name).unwrap();
            let handle = db.collection("", name).unwrap();
            db.schedule_graphs(&handle);
            handle
        };
        let custom: serde_json::Map<_, _> = [
            ("M".to_owned(), serde_json::json!(8)),
            ("efConstruction".to_owned(), serde_json::json!(40)),
        ]
        .into_iter()
        .collect();
        let invalid: serde_json::Map<_, _> = [("M".to_owned(), serde_json::json!("abc"))]
            .into_iter()
            .collect();

        let default_auto = make("default_auto", "AUTOINDEX", serde_json::Map::new());
        let custom_auto = make("custom_auto", "AUTOINDEX", custom.clone());
        let custom_hnsw = make("custom_hnsw", "HNSW", custom);
        let bad_auto = make("bad_auto", "AUTOINDEX", invalid);
        db.wait_graph_builds(BUILD_WAIT).unwrap();

        assert_eq!(default_auto.read().graph_count(), 1);
        assert_eq!(custom_auto.read().graph_count(), 1);
        assert_eq!(custom_hnsw.read().graph_count(), 1);
        assert_eq!(bad_auto.read().graph_count(), 0);

        let read_mlrs = |col: &str| {
            let dir = root
                .path()
                .join(format!("collections/{col}/partitions/_default/indexes"));
            let mut found: Vec<_> = match std::fs::read_dir(&dir) {
                Ok(entries) => entries
                    .map(|e| e.unwrap().path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|n| n.ends_with(".v.hnsw.mlrs"))
                    })
                    .collect(),
                Err(_) => Vec::new(),
            };
            found.sort();
            found
        };
        assert!(read_mlrs("bad_auto").is_empty());
        let default_bytes = std::fs::read(&read_mlrs("default_auto")[0]).unwrap();
        let custom_auto_bytes = std::fs::read(&read_mlrs("custom_auto")[0]).unwrap();
        let custom_hnsw_bytes = std::fs::read(&read_mlrs("custom_hnsw")[0]).unwrap();
        assert_eq!(custom_auto_bytes, custom_hnsw_bytes);
        assert_ne!(custom_auto_bytes, default_bytes);

        // 非法参数集合仍可正常按 FLAT 检索。
        let hits = search(&bad_auto, &db, [1.0, 2.0], 5, None);
        assert_eq!(hits.len(), 5);
        db.close();
    }

    /// 0053：DropIndex(AUTOINDEX) 同时删除 3.x `.autoindex.idx` 与本实现 `.hnsw.mlrs`，
    /// 且多向量字段定向删除不误删其他 HNSW 字段的图。
    #[test]
    fn drop_index_on_autoindex_deletes_both_reference_sidecar_and_mlrs_and_isolates_fields() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        let mut id = FieldSchema::new("id", DataType::Int64);
        id.is_primary = true;
        let mut v1 = FieldSchema::new("v1", DataType::FloatVector);
        v1.dim = Some(2);
        let mut v2 = FieldSchema::new("v2", DataType::FloatVector);
        v2.dim = Some(2);
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![id, v1, v2],
            enable_dynamic_field: false,
            properties: vec![],
        };
        db.create_collection("", "c", schema).unwrap();
        db.create_index(
            "",
            "c",
            "v1",
            IndexRequest {
                index_type: "AUTOINDEX".into(),
                metric_type: Some("L2".into()),
                ..Default::default()
            },
        )
        .unwrap();
        db.create_index(
            "",
            "c",
            "v2",
            IndexRequest {
                index_type: "HNSW".into(),
                metric_type: Some("L2".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let ids: Vec<i64> = (0..ROWS as i64).collect();
        let values: Vec<f32> = (0..ROWS)
            .flat_map(|i| [(i as f32 * 0.37) % 7.0, (i as f32 * 1.13) % 5.0])
            .collect();
        db.insert(
            "",
            "c",
            InsertBatch {
                num_rows: ROWS,
                columns: vec![
                    ("id".into(), InputValues::Int(ids)),
                    (
                        "v1".into(),
                        InputValues::FloatVector {
                            dim: 2,
                            values: values.clone(),
                        },
                    ),
                    ("v2".into(), InputValues::FloatVector { dim: 2, values }),
                ],
            },
        )
        .unwrap();
        db.flush_collection("", "c").unwrap();
        let handle = db.collection("", "c").unwrap();
        db.schedule_graphs(&handle);
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(handle.read().graph_count(), 2);

        let idx_dir = root
            .path()
            .join("collections/c/partitions/_default/indexes");
        let v1_mlrs = idx_dir.join(
            indexes(root.path())
                .into_iter()
                .find(|n| n.ends_with(".v1.hnsw.mlrs"))
                .unwrap(),
        );
        let v2_mlrs = idx_dir.join(
            indexes(root.path())
                .into_iter()
                .find(|n| n.ends_with(".v2.hnsw.mlrs"))
                .unwrap(),
        );
        let stem = v1_mlrs
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches(".v1.hnsw.mlrs");
        let v1_ref = idx_dir.join(format!("{stem}.v1.autoindex.idx"));
        let v2_ref = idx_dir.join(format!("{stem}.v2.hnsw.idx"));
        std::fs::write(&v1_ref, b"3x autoindex").unwrap();
        std::fs::write(&v2_ref, b"3x hnsw").unwrap();
        let v2_bytes = std::fs::read(&v2_mlrs).unwrap();

        handle.write().release();
        db.drop_index("", "c", "v1", "").unwrap();
        assert!(!v1_mlrs.exists(), "AUTOINDEX .hnsw.mlrs must be deleted");
        assert!(!v1_ref.exists(), "3.x .autoindex.idx must be deleted");
        assert!(v2_mlrs.exists(), "other field HNSW .hnsw.mlrs must survive");
        assert!(v2_ref.exists(), "other field .hnsw.idx must survive");

        // 重开后 v2 照常复用原图，不重建。
        db.load_collection(&handle).unwrap();
        assert_eq!(handle.read().graph_count(), 1);
        db.wait_graph_builds(BUILD_WAIT).unwrap();
        assert_eq!(std::fs::read(&v2_mlrs).unwrap(), v2_bytes);
        db.close();
    }

    /// 0053：磁盘残留该字段的旧 `.hnsw.mlrs`（如降级或 3.x DropIndex 后残留）时，
    /// CreateIndex(AUTOINDEX) 在提交前将其清理。
    #[test]
    fn create_index_autoindex_cleans_stale_mlrs_left_on_disk() {
        let root = tempfile::tempdir().unwrap();
        let db = test_db(root.path());
        db.create_collection("", "c", basic_schema()).unwrap();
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
                            values: vec![0.0, 1.0, 1.0, 0.0],
                        },
                    ),
                ],
            },
        )
        .unwrap();
        db.flush_collection("", "c").unwrap();
        let handle = db.collection("", "c").unwrap();
        handle.write().release();

        let data_dir = root.path().join("collections/c/partitions/_default/data");
        let data_file = std::fs::read_dir(&data_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name()
            .into_string()
            .unwrap();
        let stem = data_file.trim_end_matches(".parquet");
        let idx_dir = root
            .path()
            .join("collections/c/partitions/_default/indexes");
        std::fs::create_dir_all(&idx_dir).unwrap();
        let stale = idx_dir.join(format!("{stem}.v.hnsw.mlrs"));
        std::fs::write(&stale, b"stale graph left after downgrade").unwrap();

        db.create_index(
            "",
            "c",
            "v",
            IndexRequest {
                index_type: "AUTOINDEX".into(),
                metric_type: Some("L2".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            !stale.exists(),
            "CreateIndex(AUTOINDEX) must delete stale .hnsw.mlrs before commit"
        );
        db.close();
    }
}
