//! 大量删除的数据文件原位回收（0056）：判定、结果不变、调度与故障。
#![cfg(feature = "fault-injection")]
#![allow(clippy::unwrap_used)]

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use milvus_lite_core::db::{
    DirectoryFault, DirectoryOperation, DirectoryPoint, inject_directory_fault_once,
};
use milvus_lite_core::storage::fs_commit;
use milvus_lite_core::{
    CollectionSchema, CompactionFault as F, CompactionPausePoint, Compute, DataDir, DataType, Db,
    FieldSchema, InputValues, InsertBatch, Pk,
};

const WAIT: Duration = Duration::from_secs(20);

fn open(path: &Path) -> Arc<Db> {
    Db::new(
        DataDir::open(path).unwrap(),
        Compute::new(std::num::NonZeroUsize::MIN).unwrap(),
    )
    .unwrap()
}

/// 打开并把阈值降到小数据可触发；首次打开的触发尚未产生（集合在首次访问时才打开）。
fn open_small(path: &Path, percent: usize, rows: usize) -> Arc<Db> {
    let db = open(path);
    db.set_reclaim_policy(percent, rows);
    db
}

fn schema(pk: DataType) -> CollectionSchema {
    let mut id = FieldSchema::new("id", pk);
    id.is_primary = true;
    id.max_length = (pk == DataType::VarChar).then_some(32);
    CollectionSchema {
        functions: Vec::new(),
        fields: vec![
            id,
            FieldSchema {
                dim: Some(2),
                ..FieldSchema::new("v", DataType::FloatVector)
            },
            FieldSchema::new("n", DataType::Int64),
        ],
        enable_dynamic_field: false,
        properties: Vec::new(),
    }
}

fn key(pk: DataType, id: i64) -> Pk {
    match pk {
        DataType::Int64 => Pk::Int64(id),
        _ => Pk::VarChar(format!("key-{id}")),
    }
}

fn batch(pk: DataType, ids: &[i64], version: i64) -> InsertBatch {
    let keys = match pk {
        DataType::Int64 => InputValues::Int(ids.to_vec()),
        _ => InputValues::Str(ids.iter().map(|id| format!("key-{id}")).collect()),
    };
    InsertBatch {
        num_rows: ids.len(),
        columns: vec![
            ("id".into(), keys),
            (
                "v".into(),
                InputValues::FloatVector {
                    dim: 2,
                    // 大量同分，检索次序由来源次序与行序决定。
                    values: ids.iter().flat_map(|id| [(id % 3) as f32, 1.0]).collect(),
                },
            ),
            ("n".into(), InputValues::Int(vec![version; ids.len()])),
        ],
    }
}

fn insert(db: &Db, ids: &[i64]) {
    db.insert("", "c", batch(DataType::Int64, ids, 0)).unwrap();
}
fn delete(db: &Db, ids: impl IntoIterator<Item = i64>) {
    let pks: Vec<_> = ids.into_iter().map(Pk::Int64).collect();
    db.delete("", "c", &pks).unwrap();
}
fn flush(db: &Db) {
    db.flush_collection("", "c").unwrap();
}

fn files(path: &Path) -> Vec<(String, String)> {
    let manifest = milvus_lite_core::storage::manifest::Manifest::read(
        &path.join("collections/c/manifest.json"),
    )
    .unwrap();
    manifest
        .partitions
        .iter()
        .flat_map(|(name, files)| files.data_files.iter().map(|f| (name.clone(), f.clone())))
        .collect()
}

/// 完整结果：无序 Query（含次序与字段值）、分页、过滤、同分检索。
fn dump(db: &Db, partitions: &[&str]) -> String {
    let names: Vec<String> = partitions.iter().map(|p| (*p).to_owned()).collect();
    let handle = db.collection("", "c").unwrap();
    let snapshot = handle.read().read_named_snapshot(&names).unwrap();
    let compute = Compute::new(std::num::NonZeroUsize::MIN).unwrap();
    let mut out = String::new();
    for (expr, limit, offset) in [
        ("", None, 0),
        ("", Some(5), 3),
        ("n >= 2", None, 0),
        ("n >= 1", Some(4), 1),
    ] {
        let parsed = milvus_lite_core::filter::ParsedFilter::parse(expr).unwrap();
        let rows = snapshot
            .query_parallel(
                &parsed,
                &["id".into(), "v".into(), "n".into()],
                limit,
                offset,
                &compute,
            )
            .unwrap()
            .rows;
        out += &format!("{expr} {limit:?} {offset}: {rows:?}\n");
    }
    let hits = snapshot
        .search(
            milvus_lite_core::SearchRequest {
                anns_field: None,
                vectors: milvus_lite_core::QueryVectors::Dense(vec![vec![1.0, 1.0]]),
                metric_type: Some("L2".into()),
                limit: 17,
                offset: 0,
                output_fields: vec!["n".into()],
                params: Default::default(),
                negative_top_k: false,
            },
            &compute,
        )
        .unwrap();
    out + &format!("{:?}", hits.hits[0].rows)
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// 同样的随机写入、覆盖、删除与 flush 分别作用于回收与不回收的两个库，每步之后完整结果（含次序）相同，
/// 重开后仍相同。每个分区至多三个文件，普通合并不介入。
fn twin(pk: DataType, partitioned: bool, seed: u64) -> u64 {
    let roots = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let names: &[&str] = if partitioned {
        &["_default", "p1", "p2"]
    } else {
        &["_default"]
    };
    let mut dbs = [
        open_small(roots[0].path(), 10, 1),
        open_small(roots[1].path(), 1000, 1),
    ];
    for db in &dbs {
        db.create_collection("", "c", schema(pk)).unwrap();
        for name in &names[1..] {
            db.create_partition("", "c", name).unwrap();
        }
    }
    let selections: Vec<Vec<&str>> = if partitioned {
        vec![vec![], vec!["p1"], vec!["p2"], vec!["p1", "p2"]]
    } else {
        vec![vec![]]
    };
    let mut rng = Rng(seed);
    let mut reclaimed = 0;
    for round in 0..3 {
        for step in 0..6 {
            let part = names[rng.below(names.len() as u64) as usize];
            let mut seen = HashSet::new();
            let ids: Vec<i64> = (0..1 + rng.below(40))
                .map(|_| rng.below(60) as i64)
                .filter(|id| seen.insert(*id))
                .collect();
            let kind = rng.below(4);
            for db in &dbs {
                match kind {
                    0 | 1 => {
                        db.upsert_partition_with_pk_type(
                            "",
                            "c",
                            batch(pk, &ids, round * 10 + step),
                            part,
                        )
                        .unwrap();
                    }
                    2 => {
                        let keys: Vec<_> = ids.iter().map(|id| key(pk, *id)).collect();
                        db.delete("", "c", &keys).unwrap();
                    }
                    _ => {
                        db.insert_partition_with_pk_type(
                            "",
                            "c",
                            batch(pk, &ids, round * 10 + step),
                            part,
                        )
                        .unwrap();
                    }
                }
            }
        }
        for db in &dbs {
            db.flush_collection("", "c").unwrap();
            let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
            assert_eq!((report.failed, report.reclaim_failed), (0, 0), "{report:?}");
        }
        reclaimed = dbs[0].wait_for_reclaim("", "c", WAIT).unwrap().reclaimed;
        assert_eq!(dbs[1].wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 0);
        for selected in &selections {
            assert_eq!(
                dump(&dbs[0], selected),
                dump(&dbs[1], selected),
                "seed={seed} round={round} {selected:?}"
            );
        }
    }
    for (i, root) in roots.iter().enumerate() {
        dbs[i].close();
        dbs[i] = open_small(root.path(), 1000, 1);
    }
    for selected in &selections {
        assert_eq!(
            dump(&dbs[0], selected),
            dump(&dbs[1], selected),
            "reopened seed={seed} {selected:?}"
        );
    }
    // 重开后的后续操作仍一致：再写入、删除、flush 一轮。
    for db in &dbs {
        let ids: Vec<i64> = (0..30).collect();
        db.upsert_partition_with_pk_type("", "c", batch(pk, &ids, 99), names[0])
            .unwrap();
        let keys: Vec<_> = (10..45).map(|id| key(pk, id)).collect();
        db.delete("", "c", &keys).unwrap();
    }
    assert_eq!(dump(&dbs[0], &[]), dump(&dbs[1], &[]), "after seed={seed}");
    for db in &dbs {
        db.close();
    }
    reclaimed
}

#[test]
fn reclaiming_int_keys_never_changes_any_result() {
    let reclaimed: u64 = (1..=12)
        .map(|s| twin(DataType::Int64, false, s * 7919))
        .sum();
    assert!(reclaimed > 10, "{reclaimed}");
}

#[test]
fn reclaiming_varchar_keys_never_changes_any_result() {
    let reclaimed: u64 = (1..=8)
        .map(|s| twin(DataType::VarChar, false, s * 104_729))
        .sum();
    assert!(reclaimed > 5, "{reclaimed}");
}

#[test]
fn reclaiming_partitions_never_changes_any_result() {
    let reclaimed: u64 = (1..=16)
        .map(|s| twin(DataType::Int64, true, s * 15_485_863))
        .sum();
    assert!(reclaimed > 10, "{reclaimed}");
}

#[test]
fn both_thresholds_must_be_reached_and_the_file_keeps_its_place() {
    let root = tempfile::tempdir().unwrap();
    let db = open_small(root.path(), 30, 30);
    db.create_collection("", "c", schema(DataType::Int64))
        .unwrap();
    insert(&db, &(0..100).collect::<Vec<_>>());
    flush(&db);
    insert(&db, &(100..110).collect::<Vec<_>>());
    flush(&db);
    let before = files(root.path());
    delete(&db, 0..29);
    flush(&db);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 0);
    assert_eq!(files(root.path()), before);
    delete(&db, [29]);
    // 还在 memtable 里的删除不算。
    assert_eq!(files(root.path()), before);
    flush(&db);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 1);
    let after = files(root.path());
    assert_eq!(after.len(), 2);
    assert_ne!(after[0], before[0]);
    assert_eq!(after[1], before[1]);
    // 旧文件已删除。
    assert!(
        !root
            .path()
            .join("collections/c/partitions")
            .join(&before[0].0)
            .join(&before[0].1)
            .exists()
    );
    // 一个文件全部删除后直接移除。
    delete(&db, 30..100);
    flush(&db);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 2);
    assert_eq!(files(root.path()), before[1..]);
    db.close();
}

#[test]
fn files_made_stale_by_upserts_are_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let db = open_small(root.path(), 10, 1);
    db.create_collection("", "c", schema(DataType::Int64))
        .unwrap();
    let ids: Vec<_> = (0..50).collect();
    insert(&db, &ids);
    flush(&db);
    db.upsert_with_pk_type("", "c", batch(DataType::Int64, &ids, 1))
        .unwrap();
    flush(&db);
    let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
    assert_eq!((report.reclaimed, report.reclaim_failed), (0, 0));
    assert_eq!(files(root.path()).len(), 2);
    db.close();
}

#[test]
fn existing_directories_are_reclaimed_after_opening_without_any_write() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    db.create_collection("", "c", schema(DataType::Int64))
        .unwrap();
    for start in [0, 100, 200] {
        insert(&db, &(start..start + 100).collect::<Vec<_>>());
        flush(&db);
    }
    delete(&db, (0..300).filter(|i| i % 2 == 0));
    db.close();
    let db = open_small(root.path(), 30, 10);
    let before = dump(&db, &[]);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 3);
    assert_eq!(dump(&db, &[]), before);
    assert_eq!(files(root.path()).len(), 3);
    db.close();
}

fn half_deleted(path: &Path) -> (Arc<Db>, String) {
    let db = open(path);
    db.create_collection("", "c", schema(DataType::Int64))
        .unwrap();
    insert(&db, &(0..100).collect::<Vec<_>>());
    flush(&db);
    delete(&db, 0..50);
    flush(&db);
    db.wait_for_reclaim("", "c", WAIT).unwrap();
    let expected = dump(&db, &[]);
    db.close();
    (open_small(path, 30, 10), expected)
}

#[test]
fn faults_keep_the_commit_classification_and_results() {
    for fault in [
        F::PreparePanic,
        F::BeforeReplacePanic,
        F::AfterReplacePanic,
        F::DirectorySyncIo,
        F::PublishPanic,
        F::CleanupPanic,
    ] {
        let root = tempfile::tempdir().unwrap();
        let (db, expected) = half_deleted(root.path());
        let before = files(root.path());
        db.inject_compaction_fault_once(fault);
        let report = db.wait_for_reclaim("", "c", WAIT);
        if matches!(fault, F::PublishPanic) {
            // 已替换 manifest 而发布失败：集合不可用，重开恢复。
            assert!(db.collection("", "c").is_err());
        } else {
            let report = report.unwrap();
            assert_eq!(report.reclaim_failed, 1, "{fault:?}: {report:?}");
            assert_eq!(report.failed, 0, "{fault:?}: {report:?}");
            assert_eq!(dump(&db, &[]), expected, "{fault:?}");
        }
        let replaced = !matches!(fault, F::PreparePanic | F::BeforeReplacePanic);
        assert_eq!(files(root.path()) != before, replaced, "{fault:?}");
        // 失败不自动重试，下一次触发继续。
        if !matches!(fault, F::PublishPanic) {
            // 目录同步未确认时，显式 flush 先重新提交，之后才接受写入。
            flush(&db);
            insert(&db, &[1000]);
            flush(&db);
            assert_eq!(
                db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed,
                u64::from(!replaced),
                "{fault:?}"
            );
            delete(&db, [1000]);
            flush(&db);
        }
        db.close();
        let db = open_small(root.path(), 1000, 1);
        assert_eq!(dump(&db, &[]), expected, "reopened {fault:?}");
        db.close();
    }
}

/// 在指定位置暂停回收，执行 `during`，放行后返回统计。
fn paused(db: &Arc<Db>, point: CompactionPausePoint, during: impl FnOnce()) {
    let (entered, arrived) = mpsc::channel();
    let (resume, continued) = mpsc::channel();
    db.pause_compaction_once(point, entered, continued);
    db.collection("", "c").unwrap();
    arrived.recv_timeout(WAIT).unwrap();
    during();
    resume.send(()).unwrap();
}

#[test]
fn foreground_writes_and_flushes_during_preparation_are_preserved() {
    for point in [
        CompactionPausePoint::BeforePrepare,
        CompactionPausePoint::BeforeCommit,
    ] {
        for flushed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (db, _) = half_deleted(root.path());
            paused(&db, point, || {
                // 覆盖、删除保留行，重新插入已删除的主键，插入新主键。
                db.upsert_with_pk_type("", "c", batch(DataType::Int64, &[60, 61], 7))
                    .unwrap();
                delete(&db, [70, 71]);
                insert(&db, &[3, 500]);
                if flushed {
                    flush(&db);
                }
            });
            let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
            assert_eq!((report.reclaimed, report.reclaim_failed), (1, 0));
            let live = dump(&db, &[]);
            assert_eq!(db.collection("", "c").unwrap().read().count(), 50);
            db.close();
            let db = open_small(root.path(), 1000, 1);
            let reopened = dump(&db, &[]);
            // 未 flush 的行重开后在同一代重放，次序不变。
            assert_eq!(live, reopened, "{point:?} flushed={flushed}");
            db.close();
        }
    }
}

#[test]
fn an_old_snapshot_keeps_reading_across_publication() {
    let root = tempfile::tempdir().unwrap();
    let (db, _) = half_deleted(root.path());
    let mut old = None;
    paused(&db, CompactionPausePoint::BeforeCommit, || {
        old = Some(db.collection("", "c").unwrap().read().read_snapshot());
    });
    db.wait_for_reclaim("", "c", WAIT).unwrap();
    assert_eq!(old.unwrap().count_filtered("").unwrap(), 50);
    db.close();
}

#[test]
fn a_directory_change_cancels_the_round_and_it_resumes_by_itself() {
    let root = tempfile::tempdir().unwrap();
    let (db, expected) = half_deleted(root.path());
    let before = files(root.path());
    let mut worker = None;
    paused(&db, CompactionPausePoint::BeforeCommit, || {
        let creating = Arc::clone(&db);
        worker = Some(std::thread::spawn(move || {
            creating
                .create_collection("", "other", schema(DataType::Int64))
                .unwrap()
        }));
        let until = Instant::now() + WAIT;
        while db.pending_namespace_changes() == 0 {
            assert!(Instant::now() < until);
            std::thread::yield_now();
        }
    });
    worker.unwrap().join().unwrap();
    let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
    assert_eq!((report.reclaimed, report.reclaim_failed), (1, 0));
    assert_ne!(files(root.path()), before);
    assert_eq!(dump(&db, &[]), expected);
    db.close();
}

#[test]
fn closing_abandons_an_unsubmitted_round_and_the_next_open_continues() {
    let root = tempfile::tempdir().unwrap();
    let (db, expected) = half_deleted(root.path());
    let before = files(root.path());
    let mut closing = None;
    paused(&db, CompactionPausePoint::BeforeCommit, || {
        let target = Arc::clone(&db);
        closing = Some(std::thread::spawn(move || target.close()));
        let until = Instant::now() + WAIT;
        while db.enter().is_ok() {
            assert!(Instant::now() < until);
            std::thread::yield_now();
        }
    });
    closing.unwrap().join().unwrap();
    assert!(!db.shutdown_failed());
    assert_eq!(files(root.path()), before);
    drop(db);
    let db = open_small(root.path(), 30, 10);
    assert_eq!(dump(&db, &[]), expected);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 1);
    db.close();
}

#[test]
fn dropping_the_database_with_a_pending_mark_does_not_hang() {
    let root = tempfile::tempdir().unwrap();
    let (db, _) = half_deleted(root.path());
    db.collection("", "c").unwrap();
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        drop(db);
        done.send(()).unwrap();
    });
    finished.recv_timeout(WAIT).unwrap();
}

/// 门闩不满足时不空转；只经 manifest 重新提交解除、没有任何新写入，也会继续回收。
#[test]
fn a_blocked_check_continues_after_the_manifest_is_recommitted() {
    let root = tempfile::tempdir().unwrap();
    let db = open_small(root.path(), 30, 10);
    db.create_collection("", "c", schema(DataType::Int64))
        .unwrap();
    insert(&db, &(0..100).collect::<Vec<_>>());
    flush(&db);
    db.wait_for_reclaim("", "c", WAIT).unwrap();
    delete(&db, 0..50);
    fs_commit::inject_manifest_dir_sync_failure_once();
    assert!(db.flush_collection("", "c").is_err());
    let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
    assert_eq!((report.reclaimed, report.reclaim_failed), (0, 0));
    let completed = report.completed;
    flush(&db);
    let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
    assert_eq!((report.reclaimed, report.completed), (1, completed));
    db.close();
}

/// 清空在替换 manifest 之前失败：数据仍在，内部的 flush 已提交删除，这条路径不排普通维护。
#[test]
fn a_failed_truncation_still_schedules_the_check() {
    let root = tempfile::tempdir().unwrap();
    let db = open_small(root.path(), 30, 10);
    db.create_collection("", "c", schema(DataType::Int64))
        .unwrap();
    insert(&db, &(0..100).collect::<Vec<_>>());
    flush(&db);
    delete(&db, 0..50);
    inject_directory_fault_once(
        DirectoryOperation::Truncate,
        DirectoryPoint::Manifest,
        DirectoryFault::Error,
    );
    assert!(db.truncate_collection("", "c").is_err());
    let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
    assert_eq!(report.reclaimed, 1, "{report:?}");
    assert_eq!(db.collection("", "c").unwrap().read().count(), 50);
    db.close();
}

/// 按给定的物理行序写出一个故障 / 存量目录；`names` 非空时覆盖默认文件名。
fn fixture(
    path: &Path,
    files: &[Vec<(i64, u64)>],
    names: &[&str],
    deletes: &[(i64, u64)],
    partitioned: bool,
) {
    use milvus_lite_core::ColumnData;
    use milvus_lite_core::storage::{
        arrow_data, manifest::Manifest, parquet_file, schema_file::SchemaFile,
    };
    let collection = path.join("collections/c");
    for name in if partitioned {
        &["_default", "p"][..]
    } else {
        &["_default"]
    } {
        for kind in ["data", "delta"] {
            fs_commit::create_dir_synced(&collection.join("partitions").join(name).join(kind))
                .unwrap();
        }
    }
    let schema = schema(DataType::Int64);
    fs_commit::write_new_schema(
        &collection.join("schema.json"),
        &SchemaFile::from_core("c", &schema).to_bytes().unwrap(),
    )
    .unwrap();
    let mut manifest = Manifest::default();
    if partitioned {
        manifest.partitions.insert("p".into(), Default::default());
    }
    for (index, rows) in files.iter().enumerate() {
        let seqs: Vec<_> = rows.iter().map(|r| r.1).collect();
        let relative = names.get(index).map_or_else(
            || {
                let (min, max) = (seqs.iter().min().unwrap(), seqs.iter().max().unwrap());
                format!("data/data_{min:06}_{max:06}.parquet")
            },
            |name| (*name).to_owned(),
        );
        let columns = vec![
            ColumnData::Int64(rows.iter().map(|r| r.0).collect()),
            ColumnData::FloatVector {
                dim: 2,
                values: rows
                    .iter()
                    .flat_map(|r| [(r.0 % 3) as f32, index as f32])
                    .collect::<Vec<_>>()
                    .into(),
            },
            ColumnData::Int64(rows.iter().map(|r| r.1 as i64 % 5).collect()),
        ];
        let name = if partitioned && index > 0 {
            "p"
        } else {
            "_default"
        };
        parquet_file::write_new(
            &collection.join("partitions").join(name).join(&relative),
            &arrow_data::data_batch(&schema, &seqs, &columns, None).unwrap(),
        )
        .unwrap();
        let target = manifest.partitions.get_mut(name).unwrap();
        target.data_files.push(relative);
    }
    let pks: Vec<_> = deletes.iter().map(|r| Pk::Int64(r.0)).collect();
    let seqs: Vec<_> = deletes.iter().map(|r| r.1).collect();
    let (min, max) = (seqs.iter().min().unwrap(), seqs.iter().max().unwrap());
    let relative = format!("delta/delta_{min:06}_{max:06}.parquet");
    parquet_file::write_new(
        &collection.join("partitions/_default").join(&relative),
        &arrow_data::delta_batch(&schema, &pks, &seqs).unwrap(),
    )
    .unwrap();
    let target = manifest.partitions.get_mut("_default").unwrap();
    target.delta_files.push(relative);
    manifest.current_seq = files
        .iter()
        .flatten()
        .chain(deletes)
        .map(|r| r.1)
        .max()
        .unwrap();
    fs_commit::commit_manifest(&collection, &manifest).unwrap();
}

/// 物理行序不按 `_seq` 递增、跨文件同主键同 `_seq`、删除序号等于行序号：重写后次序与裁决不变，
/// 文件名取真实的最小与最大序号。
#[test]
fn unordered_rows_and_equal_sequences_keep_their_order_and_winner() {
    // 首末行都不是极值；被删的行穿插其间。
    let first: Vec<_> = (0..40)
        .map(|i| (i, 100 + (i as u64 * 17) % 40))
        .chain([(500, 90), (501, 160)])
        .chain([(502, 120), (700, 163), (503, 121)])
        .collect();
    let second = vec![(500, 90), (7, 170), (600, 171)];
    let mut deletes: Vec<_> = (0..20).map(|i| (i, 165)).collect();
    // 删除序号等于行序号时不算删除：502 仍可见；500 在两个文件里同序号，落败的一行已失效，也不得去掉。
    deletes.extend([(502, 120), (500, 90)]);
    // 原文件的最大序号属于被删的行，输出的上界因此降低，不会与旧文件重名。
    deletes.push((700, 165));
    for partitioned in [false, true] {
        let mut dumps = Vec::new();
        for percent in [1000, 30] {
            let root = tempfile::tempdir().unwrap();
            fixture(
                root.path(),
                &[first.clone(), second.clone()],
                &[],
                &deletes,
                partitioned,
            );
            let db = open_small(root.path(), percent, 1);
            let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
            assert_eq!(report.reclaimed, u64::from(percent == 30), "{report:?}");
            assert_eq!(report.reclaim_failed, 0, "{report:?}");
            let live = dump(&db, &[]);
            db.close();
            if percent == 30 {
                let kept: Vec<u64> = first
                    .iter()
                    .filter(|(id, _)| *id >= 20 && *id != 700)
                    .map(|r| r.1)
                    .collect();
                assert_eq!(
                    files(root.path())[0].1,
                    format!(
                        "data/data_{:06}_{:06}.parquet",
                        kept.iter().min().unwrap(),
                        kept.iter().max().unwrap()
                    )
                );
            }
            let db = open_small(root.path(), 1000, 1);
            assert_eq!(dump(&db, &[]), live);
            db.close();
            dumps.push(live);
        }
        assert!(dumps[0].contains("502"));
        assert_eq!(dumps[0], dumps[1]);
    }
}

#[test]
fn a_file_whose_name_does_not_cover_its_rows_is_skipped_without_blocking_others() {
    let root = tempfile::tempdir().unwrap();
    let rows = |start: i64, seq: u64| (0..20).map(|i| (start + i, seq + i as u64)).collect();
    fixture(
        root.path(),
        &[rows(0, 1), rows(100, 101)],
        &[
            "data/data_000005_000010.parquet",
            "data/data_000101_000120.parquet",
        ],
        &(0..15)
            .flat_map(|i| [(i, 200), (100 + i, 200)])
            .collect::<Vec<_>>(),
        false,
    );
    let db = open_small(root.path(), 30, 5);
    let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
    assert_eq!((report.reclaimed, report.reclaim_failed), (1, 0));
    let after = files(root.path());
    assert_eq!(after[0].1, "data/data_000005_000010.parquet");
    assert_eq!(after[1].1, "data/data_000116_000120.parquet");
    db.close();
}

/// 没有更早的数据行之后，删除记录与 delta 文件随回收一起移除，已删除的主键可以重新写入。
#[test]
fn delete_records_are_dropped_once_no_older_row_remains() {
    for partitioned in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = open_small(root.path(), 30, 10);
        db.create_collection("", "c", schema(DataType::Int64))
            .unwrap();
        if partitioned {
            db.create_partition("", "c", "p").unwrap();
        }
        insert(&db, &(0..100).collect::<Vec<_>>());
        flush(&db);
        delete(&db, 0..100);
        flush(&db);
        assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 1);
        let manifest = milvus_lite_core::storage::manifest::Manifest::read(
            &root.path().join("collections/c/manifest.json"),
        )
        .unwrap();
        assert!(
            manifest
                .partitions
                .values()
                .all(|files| files.data_files.is_empty() && files.delta_files.is_empty())
        );
        insert(&db, &[5, 6]);
        assert_eq!(db.collection("", "c").unwrap().read().count(), 2);
        let live = dump(&db, &[]);
        db.close();
        let db = open(root.path());
        assert_eq!(dump(&db, &[]), live);
        db.close();
    }
}

#[test]
fn a_file_pinned_by_a_snapshot_stays_on_disk() {
    let root = tempfile::tempdir().unwrap();
    let (db, expected) = half_deleted(root.path());
    db.close();
    drop(db);
    let collection = root.path().join("collections/c");
    let pinned = files(root.path())[0].1.clone();
    let metadata = collection.join("snapshots/metadata");
    std::fs::create_dir_all(&metadata).unwrap();
    std::fs::write(
        metadata.join("s.json"),
        serde_json::to_vec(&serde_json::json!({
            "snapshot_format_version": 1, "id": "s", "name": "s", "description": "",
            "collection_name": "c", "created_at": "2026-10-09T00:00:00+00:00", "created_seq": 100,
            "manifest_version": 1, "schema_file": "snapshots/manifests/s/schema.json",
            "manifest_file": "snapshots/manifests/s/manifest.json",
            "data_files": {"_default": [pinned]}, "delta_files": {}, "index_files": {}
        }))
        .unwrap(),
    )
    .unwrap();
    let db = open_small(root.path(), 30, 10);
    assert_eq!(dump(&db, &[]), expected);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 1);
    assert_ne!(files(root.path())[0].1, pinned);
    assert!(
        collection
            .join("partitions/_default")
            .join(&pinned)
            .is_file()
    );
    assert_eq!(dump(&db, &[]), expected);
    db.close();
}

#[test]
fn excluded_collections_are_never_rewritten() {
    // 稀疏向量（BM25 的输出字段也是稀疏向量）。
    let root = tempfile::tempdir().unwrap();
    let db = open_small(root.path(), 10, 1);
    let mut sparse = schema(DataType::Int64);
    sparse.fields[1] = FieldSchema::new("v", DataType::SparseFloatVector);
    db.create_collection("", "c", sparse).unwrap();
    let ids: Vec<i64> = (0..50).collect();
    db.insert(
        "",
        "c",
        InsertBatch {
            num_rows: 50,
            columns: vec![
                ("id".into(), InputValues::Int(ids)),
                (
                    "v".into(),
                    InputValues::SparseFloatVector(vec![vec![(1, 1.0)]; 50]),
                ),
                ("n".into(), InputValues::Int(vec![0; 50])),
            ],
        },
    )
    .unwrap();
    flush(&db);
    delete(&db, 0..40);
    flush(&db);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 0);
    db.close();

    // 3.x 无法构建的索引定义；去掉定义并 flush 之后开始回收。
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    db.create_collection("", "c", schema(DataType::Int64))
        .unwrap();
    db.create_index(
        "",
        "c",
        "v",
        milvus_lite_core::IndexRequest {
            index_type: "FLAT".into(),
            metric_type: Some("L2".into()),
            ..Default::default()
        },
    )
    .unwrap();
    insert(&db, &(0..50).collect::<Vec<_>>());
    flush(&db);
    delete(&db, 0..40);
    flush(&db);
    db.close();
    drop(db);
    let path = root.path().join("collections/c/manifest.json");
    let mut manifest: serde_json::Value =
        milvus_lite_core::json_text::value(&std::fs::read(&path).unwrap()).unwrap();
    manifest["index_specs"]["v"]["index_type"] = "DISKANN".into();
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let db = open_small(root.path(), 10, 1);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 0);
    db.drop_index("", "c", "v", "").unwrap();
    insert(&db, &[900]);
    flush(&db);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 1);
    db.close();
}

#[test]
fn the_default_policy_ignores_small_files() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    db.create_collection("", "c", schema(DataType::Int64))
        .unwrap();
    insert(&db, &(0..9_999).collect::<Vec<_>>());
    flush(&db);
    delete(&db, 0..9_998);
    flush(&db);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 0);
    db.close();
}

/// 清空、改名、删除分区、删除集合在准备途中到达：回收让路，之后的状态与没有回收时相同。
#[test]
fn exclusive_changes_during_preparation_win() {
    type Change = fn(&Db) -> milvus_lite_core::Result<()>;
    let cases: [(&str, Change); 4] = [
        ("truncate", |db| db.truncate_collection("", "c")),
        ("rename", |db| db.rename_collection("", "c", "d", "")),
        ("drop partition", |db| db.drop_partition("", "c", "p")),
        ("drop", |db| db.drop_collection("", "c")),
    ];
    for (label, change) in cases {
        let root = tempfile::tempdir().unwrap();
        let db = open(root.path());
        db.create_collection("", "c", schema(DataType::Int64))
            .unwrap();
        db.create_partition("", "c", "p").unwrap();
        db.insert_partition_with_pk_type(
            "",
            "c",
            batch(DataType::Int64, &(0..100).collect::<Vec<_>>(), 0),
            "p",
        )
        .unwrap();
        flush(&db);
        delete(&db, 0..50);
        flush(&db);
        db.close();
        drop(db);
        let db = open_small(root.path(), 30, 10);
        let mut worker = None;
        paused(&db, CompactionPausePoint::BeforeCommit, || {
            let target = Arc::clone(&db);
            worker = Some(std::thread::spawn(move || change(&target).unwrap()));
            let until = Instant::now() + WAIT;
            while db.pending_namespace_changes() == 0 {
                assert!(Instant::now() < until, "{label}");
                std::thread::yield_now();
            }
        });
        worker.unwrap().join().unwrap();
        let (name, rows) = match label {
            "rename" => ("d", 50),
            "drop" => ("", 0),
            _ => ("c", 0),
        };
        if !name.is_empty() {
            let report = db.wait_for_reclaim("", name, WAIT).unwrap();
            assert_eq!((report.failed, report.reclaim_failed), (0, 0), "{label}");
            assert_eq!(
                db.collection("", name).unwrap().read().count(),
                rows,
                "{label}"
            );
        }
        db.close();
        assert!(!db.shutdown_failed(), "{label}");
    }
}

/// 删除集合失败并恢复后，被它取消的回收仍自动继续。
#[test]
fn a_failed_drop_does_not_lose_the_pending_check() {
    let root = tempfile::tempdir().unwrap();
    let (db, expected) = half_deleted(root.path());
    let mut worker = None;
    paused(&db, CompactionPausePoint::BeforeCommit, || {
        let target = Arc::clone(&db);
        worker = Some(std::thread::spawn(move || {
            inject_directory_fault_once(
                DirectoryOperation::Drop,
                DirectoryPoint::BeforeRename,
                DirectoryFault::Error,
            );
            assert!(target.drop_collection("", "c").is_err());
        }));
        let until = Instant::now() + WAIT;
        while db.pending_namespace_changes() == 0 {
            assert!(Instant::now() < until);
            std::thread::yield_now();
        }
    });
    worker.unwrap().join().unwrap();
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 1);
    assert_eq!(dump(&db, &[]), expected);
    db.close();
}

#[test]
fn several_collections_are_reclaimed_to_completion() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    let names = ["a", "b", "c"];
    for name in names {
        db.create_collection("", name, schema(DataType::Int64))
            .unwrap();
        for start in [0, 100, 200] {
            let ids: Vec<_> = (start..start + 100).collect();
            db.insert("", name, batch(DataType::Int64, &ids, 0))
                .unwrap();
            db.flush_collection("", name).unwrap();
        }
        let pks: Vec<_> = (0..300).filter(|i| i % 2 == 0).map(Pk::Int64).collect();
        db.delete("", name, &pks).unwrap();
    }
    db.close();
    drop(db);
    let db = open_small(root.path(), 30, 10);
    for name in names {
        db.collection("", name).unwrap();
    }
    for name in names {
        let report = db.wait_for_reclaim("", name, WAIT).unwrap();
        // 打开只有一次触发；回收轮不计入完成数。
        assert_eq!((report.reclaimed, report.completed), (3, 1));
    }
    db.close();
}

#[test]
fn reclaim_process_child() {
    let Ok(root) = std::env::var("MLR_RECLAIM_CRASH_ROOT") else {
        return;
    };
    let fault = match std::env::var("MLR_RECLAIM_CRASH_PHASE").unwrap().as_str() {
        "before" => F::ExitBeforeReplace,
        _ => F::ExitAfterReplace,
    };
    let db = open_small(Path::new(&root), 30, 10);
    db.inject_compaction_fault_once(fault);
    db.collection("", "c").unwrap();
    std::thread::sleep(WAIT);
    panic!("crash point not reached");
}

#[test]
fn a_crash_around_the_manifest_replacement_keeps_every_row() {
    for phase in ["before", "after"] {
        let root = tempfile::tempdir().unwrap();
        let (db, expected) = half_deleted(root.path());
        db.close();
        drop(db);
        let before = files(root.path());
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "reclaim_process_child", "--nocapture"])
            .env("MLR_RECLAIM_CRASH_ROOT", root.path())
            .env("MLR_RECLAIM_CRASH_PHASE", phase)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(86),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(files(root.path()) == before, phase == "before");
        let db = open_small(root.path(), 30, 10);
        assert_eq!(dump(&db, &[]), expected, "{phase}");
        assert_eq!(
            db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed,
            u64::from(phase == "before")
        );
        assert_eq!(dump(&db, &[]), expected, "{phase}");
        db.close();
        // 重开清掉未引用的旧文件或孤儿输出。
        let data = root.path().join("collections/c/partitions/_default/data");
        assert_eq!(std::fs::read_dir(data).unwrap().count(), 1, "{phase}");
    }
}

/// 别的文件回收后 GC 阈值升到某个存量文件虚高的文件名下界：它已删除的行仍须保有删除记录，重开后不复活。
#[test]
fn delete_records_survive_when_another_file_name_overstates_its_lower_bound() {
    for partitioned in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let rows = |start: i64, seq: u64| (0..20).map(|i| (start + i, seq + i as u64)).collect();
        fixture(
            root.path(),
            &[rows(100, 101), rows(0, 1)],
            &[
                "data/data_000101_000120.parquet",
                "data/data_000500_000600.parquet",
            ],
            &(0..5)
                .map(|i| (i, 200))
                .chain((100..120).map(|i| (i, 200)))
                .collect::<Vec<_>>(),
            partitioned,
        );
        let db = open_small(root.path(), 30, 10);
        let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
        assert_eq!((report.reclaimed, report.reclaim_failed), (1, 0));
        let live = dump(&db, &[]);
        assert_eq!(db.collection("", "c").unwrap().read().count(), 15);
        db.close();
        let db = open(root.path());
        assert_eq!(db.collection("", "c").unwrap().read().count(), 15);
        assert_eq!(dump(&db, &[]), live);
        db.close();
    }
}

/// 准备期间的 flush 目录同步未确认：提交前才发现门闩不满足，不提交；确认之后自动继续。
#[test]
fn an_unconfirmed_flush_during_preparation_defers_the_commit() {
    let root = tempfile::tempdir().unwrap();
    let (db, _) = half_deleted(root.path());
    let before = files(root.path());
    paused(&db, CompactionPausePoint::BeforeCommit, || {
        insert(&db, &[500]);
        delete(&db, [70]);
        fs_commit::inject_manifest_dir_sync_failure_once();
        assert!(db.flush_collection("", "c").is_err());
    });
    let report = db.wait_for_reclaim("", "c", WAIT).unwrap();
    assert_eq!((report.reclaimed, report.reclaim_failed), (0, 0));
    assert_eq!(files(root.path())[0], before[0]);
    flush(&db);
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 1);
    assert_eq!(db.collection("", "c").unwrap().read().count(), 50);
    db.close();
}

/// 准备期间的 flush 已提交但旧 WAL 没删掉：回收提交之前先把它清掉。
#[test]
fn a_leftover_wal_is_removed_before_the_commit() {
    let root = tempfile::tempdir().unwrap();
    let (db, _) = half_deleted(root.path());
    let wal = root.path().join("collections/c/wal");
    let mut left = Vec::new();
    paused(&db, CompactionPausePoint::BeforeCommit, || {
        insert(&db, &[500]);
        milvus_lite_core::storage::flush::inject_wal_unlink_failure_once();
        assert!(db.flush_collection("", "c").is_err());
        left = std::fs::read_dir(&wal)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert!(!left.is_empty());
    });
    assert_eq!(db.wait_for_reclaim("", "c", WAIT).unwrap().reclaimed, 1);
    assert!(left.iter().all(|path| !path.exists()), "{left:?}");
    assert_eq!(db.collection("", "c").unwrap().read().count(), 51);
    db.close();
}
