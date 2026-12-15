//! 一个冻结 WAL 代的同步 flush 原语。调用方须按代串行提交，并负责失败后的内存状态。

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use arrow_array::{Array, RecordBatch, UInt64Array};

use crate::storage::fs_commit::{self, CommitPhase};
use crate::storage::manifest::Manifest;
use crate::storage::parquet_file;
use crate::storage::snapshot;

#[cfg(feature = "fault-injection")]
thread_local! {
    static FAIL_NEXT_WAL_UNLINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static INHERITED_SYNC_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EXIT_AFTER_NEXT_WAL_UNLINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PANIC_NEXT_WAL_UNLINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FLUSH_WORKER_PANIC: std::cell::Cell<Option<CommitPhase>> = const { std::cell::Cell::new(None) };
}

#[cfg(feature = "fault-injection")]
pub fn inject_flush_worker_panic_once(phase: CommitPhase) {
    FLUSH_WORKER_PANIC.with(|slot| slot.set(Some(phase)));
}
#[cfg(feature = "fault-injection")]
fn panic_at_flush_boundary(phase: CommitPhase) {
    if FLUSH_WORKER_PANIC.with(|slot| {
        if slot.get() == Some(phase) {
            slot.set(None);
            true
        } else {
            false
        }
    }) {
        panic!("injected flush worker panic: {phase:?}");
    }
}

#[cfg(feature = "fault-injection")]
pub fn inject_wal_unlink_panic_once() {
    PANIC_NEXT_WAL_UNLINK.with(|slot| slot.set(true));
}

#[cfg(feature = "fault-injection")]
pub fn inject_wal_unlink_failure_once() {
    FAIL_NEXT_WAL_UNLINK.with(|flag| flag.set(true));
}

/// 仅测试子进程使用：首个 unlink 已同步后立即退出，留下同编号的另一类 WAL。
#[cfg(feature = "fault-injection")]
pub fn inject_wal_process_exit_after_unlink_once() {
    EXIT_AFTER_NEXT_WAL_UNLINK.with(|flag| flag.set(true));
}

#[cfg(feature = "fault-injection")]
pub fn inherited_sync_count() -> usize {
    INHERITED_SYNC_CALLS.with(std::cell::Cell::get)
}

#[derive(Debug, thiserror::Error)]
#[error("flush failed at {path:?} ({phase:?}): {reason}")]
pub struct FlushError {
    pub path: PathBuf,
    pub phase: CommitPhase,
    pub reason: String,
    /// replace 已成功时带上新 manifest，调用方不得把它当作未提交重做。
    pub committed_manifest: Option<Box<Manifest>>,
    /// manifest 已完整提交；失败只发生在后续 WAL 清理。
    pub cleanup_failed: bool,
}

impl FlushError {
    fn before(path: &Path, reason: impl ToString) -> Self {
        Self {
            path: path.to_path_buf(),
            phase: CommitPhase::BeforeReplace,
            reason: reason.to_string(),
            committed_manifest: None,
            cleanup_failed: false,
        }
    }

    fn after(path: &Path, reason: impl ToString, manifest: Manifest) -> Self {
        Self {
            path: path.to_path_buf(),
            phase: CommitPhase::AfterReplace,
            reason: reason.to_string(),
            committed_manifest: Some(Box::new(manifest)),
            cleanup_failed: false,
        }
    }

    fn cleanup(path: &Path, reason: impl ToString, manifest: Manifest) -> Self {
        Self {
            path: path.to_path_buf(),
            phase: CommitPhase::AfterReplace,
            reason: reason.to_string(),
            committed_manifest: Some(Box::new(manifest)),
            cleanup_failed: true,
        }
    }
}

/// `data` 与 `delta` 的 Arrow schema 分别是 3.x 的 data / delta Parquet schema。
/// 只在 manifest 提交前写新文件；提交后才清 WAL。重试时的孤儿文件由上层先按 snapshot 钉住集合清理。
pub fn flush_generation(
    collection_dir: &Path,
    old_manifest: &Manifest,
    generation: u64,
    frozen_max_seq: u64,
    data: Option<&RecordBatch>,
    delta: Option<&RecordBatch>,
) -> Result<Manifest, FlushError> {
    flush_generation_with_inherited_sync(
        collection_dir,
        old_manifest,
        generation,
        frozen_max_seq,
        data,
        delta,
        true,
    )
}

pub(crate) fn flush_generation_with_inherited_sync(
    collection_dir: &Path,
    old_manifest: &Manifest,
    generation: u64,
    frozen_max_seq: u64,
    data: Option<&RecordBatch>,
    delta: Option<&RecordBatch>,
    sync_inherited_files: bool,
) -> Result<Manifest, FlushError> {
    let plan = [PartitionFlush {
        name: "_default",
        data,
        delta,
    }];
    flush_partitions_generation(
        collection_dir,
        old_manifest,
        generation,
        frozen_max_seq,
        &plan,
        sync_inherited_files,
    )
}

/// 流式写 Parquet 的固定单片行数，与受 `filter-parallel-test` 影响的 `CHUNK_ROWS` 解耦（0051）。
/// 恒为 `parquet_file::WRITE_SLICE_ROWS`（4096）的整数倍，保证流式写出的 Parquet 文件与整批 `write_new` 逐字节一致。
pub(crate) const FLUSH_WRITE_ROWS: usize = 2 * parquet_file::WRITE_SLICE_ROWS;
const _: () = assert!(FLUSH_WRITE_ROWS.is_multiple_of(parquet_file::WRITE_SLICE_ROWS));

pub(crate) struct PartitionFlush<'a> {
    pub name: &'a str,
    pub data: Option<&'a RecordBatch>,
    pub delta: Option<&'a RecordBatch>,
}

pub(crate) struct FlushSpec<'a> {
    pub collection_dir: &'a Path,
    pub old_manifest: &'a Manifest,
    pub generation: u64,
    pub frozen_max_seq: u64,
    pub sync_inherited_files: bool,
}

pub(crate) struct StreamedPartition<'a> {
    pub id: u32,
    pub name: &'a str,
    pub data_range: Option<(u64, u64)>,
    pub delta_range: Option<(u64, u64)>,
}

pub(crate) enum StreamedFlushOutcome<T> {
    Committed { manifest: Manifest, built: T },
    AfterReplace { error: FlushError, built: T },
}

pub(crate) fn flush_partitions_generation(
    collection_dir: &Path,
    old_manifest: &Manifest,
    generation: u64,
    frozen_max_seq: u64,
    plans: &[PartitionFlush<'_>],
    sync_inherited_files: bool,
) -> Result<Manifest, FlushError> {
    let mut streamed = Vec::with_capacity(plans.len());
    for (index, plan) in plans.iter().enumerate() {
        let data_range = plan
            .data
            .filter(|batch| batch.num_rows() > 0)
            .map(|batch| seq_range(batch, "_seq"))
            .transpose()?;
        let delta_range = plan
            .delta
            .filter(|batch| batch.num_rows() > 0)
            .map(|batch| seq_range(batch, "_seq"))
            .transpose()?;
        let id = u32::try_from(index)
            .map_err(|_| FlushError::before(collection_dir, "too many flush partitions"))?;
        streamed.push(StreamedPartition {
            id,
            name: plan.name,
            data_range,
            delta_range,
        });
    }
    let spec = FlushSpec {
        collection_dir,
        old_manifest,
        generation,
        frozen_max_seq,
        sync_inherited_files,
    };
    match flush_partitions_streamed(
        &spec,
        &streamed,
        |id, path| {
            let batch = plans[id as usize]
                .data
                .ok_or_else(|| "flush data batch missing".to_owned())?;
            parquet_file::write_new(path, batch).map_err(|error| error.to_string())
        },
        |id, path| {
            let batch = plans[id as usize]
                .delta
                .ok_or_else(|| "flush delta batch missing".to_owned())?;
            parquet_file::write_new(path, batch).map_err(|error| error.to_string())
        },
        || Ok(()),
    )? {
        StreamedFlushOutcome::Committed { manifest, .. } => Ok(manifest),
        StreamedFlushOutcome::AfterReplace { error, .. } => Err(error),
    }
}

/// 错峰流式提交原语（0051）：
/// 1. 阶段 B1 逐分区流式写出 Parquet 并立即释放 `ArrowWriter`；
/// 2. 阶段 B2 在 `commit_manifest` 原子提交点之前调用 `build_pieces` 并存入 `catch_unwind` 外侧的 `built`；
/// 3. 阶段 B3 提交 manifest 并清理 WAL；即使发生 `AfterReplace` 错误或 panic，也完整交回 `built` 供上层发布。
pub(crate) fn flush_partitions_streamed<T>(
    spec: &FlushSpec<'_>,
    plans: &[StreamedPartition<'_>],
    mut write_data: impl FnMut(u32, &Path) -> Result<(), String>,
    mut write_delta: impl FnMut(u32, &Path) -> Result<(), String>,
    build_pieces: impl FnOnce() -> Result<T, String>,
) -> Result<StreamedFlushOutcome<T>, FlushError> {
    let collection_dir = spec.collection_dir;
    let old_manifest = spec.old_manifest;
    let generation = spec.generation;
    let frozen_max_seq = spec.frozen_max_seq;
    let mut committed = None;
    let mut built: Option<T> = None;
    let mut cleanup_started = false;
    // 锁外任何一步 unwind 都必须按实际提交点分类，日志或第三方写入器也不能绕过发布。
    let attempted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(feature = "fault-injection")]
        panic_at_flush_boundary(CommitPhase::BeforeReplace);
        let next_wal = generation
            .checked_add(1)
            .ok_or_else(|| FlushError::before(collection_dir, "WAL number space exhausted"))?;
        for plan in plans {
            if !super::partition_paths::valid_name(plan.name)
                || !old_manifest.partitions.contains_key(plan.name)
            {
                return Err(FlushError::before(
                    collection_dir,
                    "flush partition is not registered",
                ));
            }
            if plan
                .data_range
                .is_some_and(|(min, max)| min > max || max > frozen_max_seq)
                || plan
                    .delta_range
                    .is_some_and(|(min, max)| min > max || max > frozen_max_seq)
            {
                return Err(FlushError::before(
                    collection_dir,
                    "frozen max_seq is below a row written by this generation",
                ));
            }
        }
        if plans
            .iter()
            .any(|plan| plan.data_range.is_some() || plan.delta_range.is_some())
            && collect_wal(&collection_dir.join("wal"), generation)
                .map_err(|error| FlushError::before(collection_dir, error))?
                .is_empty()
        {
            return Err(FlushError::before(
                collection_dir,
                "nonempty flush has no WAL for recovery",
            ));
        }
        let pinned = snapshot::load_pins(collection_dir)
            .map_err(|error| FlushError::before(collection_dir, error))?;
        let names: Vec<_> = plans.iter().map(|plan| plan.name).collect();
        super::partition_paths::prepare_flush(collection_dir, old_manifest, &pinned, &names)
            .map_err(|error| FlushError::before(collection_dir, error))?;
        if spec.sync_inherited_files {
            sync_inherited(collection_dir, old_manifest)?;
        }
        let mut candidate = old_manifest.clone();
        for plan in plans {
            let partition = collection_dir.join("partitions").join(plan.name);
            let data_dir = partition.join("data");
            let delta_dir = partition.join("delta");
            let files = candidate
                .partitions
                .get_mut(plan.name)
                .ok_or_else(|| FlushError::before(collection_dir, "flush partition missing"))?;
            if let Some((min, max)) = plan.data_range {
                let name = output_name(
                    &data_dir,
                    "data",
                    min,
                    max,
                    &files.data_files,
                    &pinned.data,
                    plan.name,
                )?;
                let path = data_dir.join(&name);
                write_data(plan.id, &path).map_err(|error| FlushError::before(&path, error))?;
                files.data_files.push(format!("data/{name}"));
            }
            if let Some((min, max)) = plan.delta_range {
                let name = output_name(
                    &delta_dir,
                    "delta",
                    min,
                    max,
                    &files.delta_files,
                    &pinned.delta,
                    plan.name,
                )?;
                let path = delta_dir.join(&name);
                write_delta(plan.id, &path).map_err(|error| FlushError::before(&path, error))?;
                files.delta_files.push(format!("delta/{name}"));
            }
            fs_commit::sync_dir(&data_dir).map_err(|error| FlushError::before(&data_dir, error))?;
            fs_commit::sync_dir(&delta_dir)
                .map_err(|error| FlushError::before(&delta_dir, error))?;
        }
        // 所有 Parquet 写入器已释放；在原子提交点之前构建读块，OOM 等失败仍可无损重试。
        built = Some(build_pieces().map_err(|error| FlushError::before(collection_dir, error))?);
        candidate.current_seq = old_manifest.current_seq.max(frozen_max_seq);
        candidate.active_wal_number = Some(next_wal);
        candidate.version = candidate.version.checked_add(1).ok_or_else(|| {
            FlushError::before(collection_dir, "manifest version space exhausted")
        })?;
        match fs_commit::commit_manifest(collection_dir, &candidate) {
            Ok(report) => {
                committed = Some(candidate.clone());
                if let Some(error) = report.prev_copy_error {
                    // `.prev` 不是真值；调用方必须记录这项非致命 I/O 故障。
                    eprintln!("manifest backup copy failed for {collection_dir:?}: {error}");
                }
            }
            Err(error) if error.phase == CommitPhase::BeforeReplace => {
                return Err(FlushError::before(&error.path, error.source));
            }
            Err(error) => {
                committed = Some(candidate.clone());
                let reason = match sync_retained_wal(&collection_dir.join("wal"), generation) {
                    Ok(()) => error.source.to_string(),
                    Err(wal_error) => {
                        format!("{}; retained WAL sync failed: {wal_error}", error.source)
                    }
                };
                return Err(FlushError::after(&error.path, reason, candidate));
            }
        }
        #[cfg(feature = "fault-injection")]
        panic_at_flush_boundary(CommitPhase::AfterReplace);
        cleanup_started = true;
        if let Err(error) = cleanup_wal(&collection_dir.join("wal"), generation) {
            return Err(FlushError::cleanup(collection_dir, error, candidate));
        }
        Ok(candidate)
    }));
    match attempted {
        Ok(Ok(manifest)) => match built {
            Some(built) => Ok(StreamedFlushOutcome::Committed { manifest, built }),
            None => Err(FlushError::after(
                collection_dir,
                "flush pieces missing after commit",
                manifest,
            )),
        },
        Ok(Err(error)) if error.phase == CommitPhase::AfterReplace => match built {
            Some(built) => Ok(StreamedFlushOutcome::AfterReplace { error, built }),
            None => Err(error),
        },
        Ok(Err(error)) => Err(error),
        Err(payload) => {
            let reason = format!(
                "flush worker panicked: {}",
                crate::error::panic_description(payload.as_ref())
            );
            match (committed, built) {
                (None, _) => Err(FlushError::before(collection_dir, reason)),
                (Some(manifest), Some(built)) => {
                    let error = if cleanup_started {
                        FlushError::cleanup(collection_dir, reason, manifest)
                    } else {
                        FlushError::after(collection_dir, reason, manifest)
                    };
                    Ok(StreamedFlushOutcome::AfterReplace { error, built })
                }
                (Some(manifest), None) => Err(if cleanup_started {
                    FlushError::cleanup(collection_dir, reason, manifest)
                } else {
                    FlushError::after(collection_dir, reason, manifest)
                }),
            }
        }
    }
}

pub(crate) fn output_name(
    dir: &Path,
    prefix: &str,
    seq_min: u64,
    seq_max: u64,
    referenced: &[String],
    pinned: &std::collections::HashSet<(String, String)>,
    partition_name: &str,
) -> Result<String, FlushError> {
    let mut upper = seq_max;
    loop {
        let name = format!("{prefix}_{seq_min:06}_{upper:06}.parquet");
        let relative = format!("{prefix}/{name}");
        let path = dir.join(&name);
        if referenced.contains(&relative) || pinned.contains(&(partition_name.to_owned(), relative))
        {
            upper = upper
                .checked_add(1)
                .ok_or_else(|| FlushError::before(&path, "segment filename sequence exhausted"))?;
            continue;
        }
        if has_index_sidecar(dir, name.trim_end_matches(".parquet"))? {
            // 3.x 会按 data 文件的 stem 加载侧车索引；复用孤儿 Parquet 的名字会加载旧索引。
            upper = upper
                .checked_add(1)
                .ok_or_else(|| FlushError::before(&path, "segment filename sequence exhausted"))?;
            continue;
        }
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(name),
            Err(error) => return Err(FlushError::before(&path, error)),
            Ok(meta) if !meta.file_type().is_file() => {
                return Err(FlushError::before(
                    &path,
                    "output path is not a regular file",
                ));
            }
            Ok(_) => {
                // 上一次提交前失败留下的孤儿。已验证所有 snapshot 元数据，故可删后重写。
                fs::remove_file(&path).map_err(|error| FlushError::before(&path, error))?;
                return Ok(name);
            }
        }
    }
}

pub(crate) fn has_index_sidecar(data_or_delta_dir: &Path, stem: &str) -> Result<bool, FlushError> {
    let partition = data_or_delta_dir.parent().ok_or_else(|| {
        FlushError::before(
            data_or_delta_dir,
            "segment directory has no partition parent",
        )
    })?;
    let index_dir = partition.join("indexes");
    let meta = match fs::symlink_metadata(&index_dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(FlushError::before(&index_dir, error)),
    };
    if !meta.file_type().is_dir() {
        return Err(FlushError::before(
            &index_dir,
            "indexes path is not a regular directory",
        ));
    }
    let prefix = format!("{stem}.");
    for entry in fs::read_dir(&index_dir).map_err(|error| FlushError::before(&index_dir, error))? {
        let entry = entry.map_err(|error| FlushError::before(&index_dir, error))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // 本实现的图文件也算：复用残留图的 stem 时，行数与大小恰好相同的旧图会被当作有效（0041）。
        if name.starts_with(&prefix)
            && (name.ends_with(".idx")
                || name.ends_with(".sidx")
                || crate::graph_build::is_graph_file(name))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn seq_range(batch: &RecordBatch, name: &str) -> Result<(u64, u64), FlushError> {
    let index = batch
        .schema()
        .index_of(name)
        .map_err(|error| FlushError::before(Path::new(name), error))?;
    let seqs = batch
        .column(index)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .ok_or_else(|| FlushError::before(Path::new(name), "_seq is not uint64"))?;
    if seqs.null_count() != 0 || seqs.is_empty() {
        return Err(FlushError::before(
            Path::new(name),
            "_seq is empty or nullable",
        ));
    }
    let min = seqs
        .values()
        .iter()
        .copied()
        .min()
        .ok_or_else(|| FlushError::before(Path::new(name), "_seq is empty"))?;
    let max = seqs
        .values()
        .iter()
        .copied()
        .max()
        .ok_or_else(|| FlushError::before(Path::new(name), "_seq is empty"))?;
    Ok((min, max))
}

pub(crate) fn sync_inherited(collection_dir: &Path, manifest: &Manifest) -> Result<(), FlushError> {
    #[cfg(feature = "fault-injection")]
    INHERITED_SYNC_CALLS.with(|count| count.set(count.get() + 1));
    super::partition_paths::validate(
        collection_dir,
        manifest,
        &snapshot::PinnedFiles::default(),
        None,
    )
    .map_err(|error| FlushError::before(collection_dir, error))?;
    for (name, files) in &manifest.partitions {
        let partition = collection_dir.join("partitions").join(name);
        for relative in files.data_files.iter().chain(&files.delta_files) {
            if !crate::storage::manifest::safe_relative_path(relative) {
                return Err(FlushError::before(
                    collection_dir,
                    format!("unsafe manifest path {relative:?}"),
                ));
            }
            let path = partition.join(relative);
            let meta =
                fs::symlink_metadata(&path).map_err(|error| FlushError::before(&path, error))?;
            if !meta.file_type().is_file() {
                return Err(FlushError::before(&path, "referenced file is not regular"));
            }
            File::open(&path)
                .and_then(|file| fs_commit::sync_file(&file, &path))
                .map_err(|error| FlushError::before(&path, error))?;
        }
    }
    let schema = collection_dir.join("schema.json");
    let meta = fs::symlink_metadata(&schema).map_err(|error| FlushError::before(&schema, error))?;
    if !meta.file_type().is_file() {
        return Err(FlushError::before(&schema, "schema is not a regular file"));
    }
    File::open(&schema)
        .and_then(|file| fs_commit::sync_file(&file, &schema))
        .map_err(|error| FlushError::before(&schema, error))?;
    // 3.x 不同步 Parquet 及多层目录；第一次由本实现提交前须从数据目录根的上级补齐。
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut current = Some(collection_dir);
    for _ in 0..4 {
        if let Some(dir) = current {
            if dir.as_os_str().is_empty() {
                dirs.push(PathBuf::from("."));
                break;
            }
            dirs.push(dir.to_path_buf());
            current = dir.parent();
        }
    }
    dirs.reverse();
    for dir in dirs {
        fs_commit::sync_dir(&dir).map_err(|error| FlushError::before(&dir, error))?;
    }
    // 3.x 按文件种类懒建目录：只插入时 delta 可不存在，不能让 data 引用
    // 把未使用的 delta 目录变成必需项。存在的路径仍确认类型并同步，真实 I/O 不跳过。
    let required = manifest
        .partitions
        .values()
        .any(|files| !files.data_files.is_empty() || !files.delta_files.is_empty());
    let mut inherited = vec![(collection_dir.join("partitions"), required)];
    for (name, files) in &manifest.partitions {
        let partition = collection_dir.join("partitions").join(name);
        let has_data = !files.data_files.is_empty();
        let has_delta = !files.delta_files.is_empty();
        inherited.extend([
            (partition.clone(), has_data || has_delta),
            (partition.join("data"), has_data),
            (partition.join("delta"), has_delta),
        ]);
    }
    for (dir, required) in inherited {
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(FlushError::before(
                    &dir,
                    "inherited path is not a directory",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && !required => {
                continue;
            }
            Err(error) => return Err(FlushError::before(&dir, error)),
        }
        fs_commit::sync_dir(&dir).map_err(|error| FlushError::before(&dir, error))?;
    }
    Ok(())
}

/// 一趟升序删除已提交代的 WAL；每个 unlink 后同步目录，断电时仍保留编号后缀。
pub fn cleanup_wal(wal_dir: &Path, up_to: u64) -> io::Result<()> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cleanup_wal_inner(wal_dir, up_to)
    })) {
        Ok(result) => result,
        Err(payload) => Err(io::Error::other(format!(
            "WAL cleanup panicked: {}",
            crate::error::panic_description(payload.as_ref())
        ))),
    }
}

fn cleanup_wal_inner(wal_dir: &Path, up_to: u64) -> io::Result<()> {
    for path in collect_wal(wal_dir, up_to)? {
        fs_commit::sync_file(&File::open(&path)?, &path)?;
        #[cfg(feature = "fault-injection")]
        if FAIL_NEXT_WAL_UNLINK.with(|flag| flag.replace(false)) {
            return Err(io::Error::other("injected WAL unlink failure"));
        }
        fs::remove_file(&path)?;
        #[cfg(feature = "fault-injection")]
        fs_commit::record_fs(fs_commit::FsAction::Unlink, &path);
        fs_commit::sync_dir(wal_dir)?;
        #[cfg(feature = "fault-injection")]
        if PANIC_NEXT_WAL_UNLINK.with(|slot| slot.replace(false)) {
            panic!("injected WAL unlink panic");
        }
        #[cfg(feature = "fault-injection")]
        if EXIT_AFTER_NEXT_WAL_UNLINK.with(|flag| flag.replace(false)) {
            std::process::exit(87);
        }
    }
    Ok(())
}

fn sync_retained_wal(wal_dir: &Path, up_to: u64) -> io::Result<()> {
    for path in collect_wal(wal_dir, up_to)? {
        fs_commit::sync_file(&File::open(&path)?, &path)?;
    }
    if wal_dir.is_dir() {
        fs_commit::sync_dir(wal_dir)?;
    }
    Ok(())
}

fn collect_wal(wal_dir: &Path, up_to: u64) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(wal_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".arrow") else {
            continue;
        };
        let (order, number) = if let Some(number) = stem.strip_prefix("wal_data_") {
            (0_u8, number)
        } else if let Some(number) = stem.strip_prefix("wal_delta_") {
            (1_u8, number)
        } else {
            continue;
        };
        let Ok(number) = number.parse::<u64>() else {
            continue;
        };
        let canonical = if order == 0 {
            format!("wal_data_{number:06}.arrow")
        } else {
            format!("wal_delta_{number:06}.arrow")
        };
        if name != canonical {
            continue;
        }
        if number <= up_to {
            files.push((number, order, entry.path()));
        }
    }
    files.sort_by_key(|(number, order, _)| (*number, *order));
    let mut paths = Vec::with_capacity(files.len());
    for (_, _, path) in files {
        let meta = fs::symlink_metadata(&path)?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "WAL is not a regular file",
            ));
        }
        paths.push(path);
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use arrow_array::{Int64Array, UInt64Array};
    use arrow_schema::{DataType, Field, Schema};

    use crate::storage::recovery::load_committed;

    use super::*;

    #[cfg(feature = "fault-injection")]
    #[test]
    fn inherited_sync_accepts_sparse_data_and_delta_directory_layouts_without_creating_them() {
        use crate::storage::fs_commit::{FsAction, begin_fs_trace, finish_fs_trace};

        for (data, delta) in [(false, false), (true, false), (false, true), (true, true)] {
            let root = tempfile::tempdir().unwrap();
            let collection = root.path().join("sparse.db/collections/c");
            fs::create_dir_all(&collection).unwrap();
            fs::write(
                collection.join("schema.json"),
                include_bytes!("../../tests/fixtures/schema_3x.json"),
            )
            .unwrap();
            let partition = collection.join("partitions/_default");
            let mut manifest = Manifest::default();
            let files = manifest.partitions.get_mut("_default").unwrap();
            for (present, kind, name, bytes, references) in [
                (
                    data,
                    "data",
                    "data_000001_000002.parquet",
                    include_bytes!("../../tests/fixtures/data_3x.parquet").as_slice(),
                    &mut files.data_files,
                ),
                (
                    delta,
                    "delta",
                    "delta_000003_000003.parquet",
                    include_bytes!("../../tests/fixtures/delta_3x.parquet").as_slice(),
                    &mut files.delta_files,
                ),
            ] {
                if present {
                    fs::create_dir_all(partition.join(kind)).unwrap();
                    fs::write(partition.join(kind).join(name), bytes).unwrap();
                    references.push(format!("{kind}/{name}"));
                }
            }
            begin_fs_trace();
            sync_inherited(&collection, &manifest).unwrap();
            let events = finish_fs_trace();
            for (present, kind) in [(data, "data"), (delta, "delta")] {
                assert_eq!(partition.join(kind).exists(), present);
                assert_eq!(
                    events.iter().any(|event| event.action == FsAction::SyncDir
                        && event.path == partition.join(kind)),
                    present
                );
            }
            if data || delta {
                for dir in [collection.join("partitions"), partition.clone()] {
                    assert!(
                        events
                            .iter()
                            .any(|event| event.action == FsAction::SyncDir && event.path == dir)
                    );
                }
                let kind = if data { "data" } else { "delta" };
                let name = manifest.partitions["_default"]
                    .data_files
                    .iter()
                    .chain(&manifest.partitions["_default"].delta_files)
                    .next()
                    .unwrap();
                fs::remove_file(partition.join(name)).unwrap();
                fs::remove_dir(partition.join(kind)).unwrap();
                let error = sync_inherited(&collection, &manifest).unwrap_err();
                assert_eq!(error.phase, CommitPhase::BeforeReplace);
                assert!(!partition.join(kind).exists());
            }
        }
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn inherited_layout_syncs_every_directory_that_owns_a_referenced_entry() {
        use crate::storage::fs_commit::{FsAction, begin_fs_trace, finish_fs_trace};

        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("inherited.db");
        let collection = database.join("collections/c");
        let partition = collection.join("partitions/_default");
        // 参照实现已创建各级目录；不能依赖它曾经同步过父目录项。
        std::fs::create_dir_all(partition.join("data")).unwrap();
        std::fs::create_dir_all(partition.join("delta")).unwrap();
        std::fs::write(
            collection.join("schema.json"),
            include_bytes!("../../tests/fixtures/schema_3x.json"),
        )
        .unwrap();
        begin_fs_trace();
        super::sync_inherited(&collection, &super::Manifest::default()).unwrap();
        let events = finish_fs_trace();
        for directory in [
            root.path().to_path_buf(),
            database.clone(),
            database.join("collections"),
            collection.clone(),
            collection.join("partitions"),
            partition.clone(),
            partition.join("data"),
            partition.join("delta"),
        ] {
            assert!(
                events
                    .iter()
                    .any(|event| event.action == FsAction::SyncDir && event.path == directory),
                "inherited directory entry has no durability boundary: {directory:?}; {events:?}"
            );
        }
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn inherited_relative_root_syncs_the_current_directory_and_wrong_directory_types_fail() {
        use crate::storage::fs_commit::{FsAction, begin_fs_trace, finish_fs_trace};

        let cwd = std::env::current_dir().unwrap();
        let root = tempfile::tempdir_in(&cwd).unwrap();
        let collection = PathBuf::from(root.path().file_name().unwrap()).join("collections/c");
        let partition = collection.join("partitions/_default");
        fs::create_dir_all(partition.join("data")).unwrap();
        fs::create_dir_all(partition.join("delta")).unwrap();
        fs::write(
            collection.join("schema.json"),
            include_bytes!("../../tests/fixtures/schema_3x.json"),
        )
        .unwrap();
        begin_fs_trace();
        sync_inherited(&collection, &Manifest::default()).unwrap();
        assert!(
            finish_fs_trace()
                .iter()
                .any(|event| { event.action == FsAction::SyncDir && event.path == Path::new(".") })
        );
        fs::remove_dir(partition.join("data")).unwrap();
        fs::write(partition.join("data"), b"not a directory").unwrap();
        begin_fs_trace();
        let error = sync_inherited(&collection, &Manifest::default()).unwrap_err();
        assert_eq!(error.phase, CommitPhase::BeforeReplace);
        assert_eq!(error.path, collection);
        assert!(
            error
                .reason
                .contains(&format!("{:?}", partition.join("data")))
        );
        // 0017 的完整目录预检先于任何文件或目录同步，仍须明确指出损坏的子路径。
        assert!(finish_fs_trace().is_empty());
    }
    #[test]
    fn flush_data_and_delete_then_recover() {
        let root = tempfile::tempdir().unwrap();
        let collection = root.path().join("x.db/collections/c");
        fs_commit::create_dir_synced(&collection).unwrap();
        fs_commit::write_new_schema(
            &collection.join("schema.json"),
            include_bytes!("../../tests/fixtures/schema_3x.json"),
        )
        .unwrap();
        let source = crate::storage::parquet_file::read_all(
            &{
                let path = root.path().join("source.parquet");
                fs::write(
                    &path,
                    include_bytes!("../../tests/fixtures/data_3x.parquet"),
                )
                .unwrap();
                path
            },
            None,
        )
        .unwrap();
        let data = source[0].clone();
        let delta_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("_seq", DataType::UInt64, false),
        ]));
        let delta = RecordBatch::try_new(
            delta_schema,
            vec![
                Arc::new(Int64Array::from(vec![10])),
                Arc::new(UInt64Array::from(vec![3])),
            ],
        )
        .unwrap();
        let wal_dir = collection.join("wal");
        fs_commit::create_dir_synced(&wal_dir).unwrap();
        fs::write(
            wal_dir.join("wal_data_000001.arrow"),
            include_bytes!("../../tests/fixtures/wal_data_3x.arrow"),
        )
        .unwrap();
        let manifest = flush_generation(
            &collection,
            &Manifest::default(),
            1,
            3,
            Some(&data),
            Some(&delta),
        )
        .unwrap();
        assert_eq!(manifest.current_seq, 3);
        assert!(!wal_dir.join("wal_data_000001.arrow").exists());
        let recovered = load_committed(&collection).unwrap();
        assert_eq!(recovered.visibility.live_count(), 1);
        assert_eq!(recovered.next_seq, 4);
    }

    #[cfg(unix)]
    #[test]
    fn pre_replace_error_keeps_wal_recoverable() {
        let root = tempfile::tempdir().unwrap();
        let collection = root.path().join("x.db/collections/c");
        fs_commit::create_dir_synced(&collection).unwrap();
        fs_commit::write_new_schema(
            &collection.join("schema.json"),
            include_bytes!("../../tests/fixtures/schema_3x.json"),
        )
        .unwrap();
        let wal_dir = collection.join("wal");
        fs_commit::create_dir_synced(&wal_dir).unwrap();
        let wal_path = wal_dir.join("wal_data_000001.arrow");
        fs::write(
            &wal_path,
            include_bytes!("../../tests/fixtures/wal_data_3x.arrow"),
        )
        .unwrap();
        let outside = root.path().join("outside");
        fs::write(&outside, b"unchanged").unwrap();
        std::os::unix::fs::symlink(&outside, collection.join("manifest.json.tmp")).unwrap();
        let error =
            flush_generation(&collection, &Manifest::default(), 1, 0, None, None).unwrap_err();
        assert_eq!(error.phase, CommitPhase::BeforeReplace);
        assert!(error.committed_manifest.is_none());
        assert!(wal_path.exists());
        assert_eq!(fs::read(outside).unwrap(), b"unchanged");
        assert_eq!(
            load_committed(&collection).unwrap().visibility.live_count(),
            2
        );
    }

    #[test]
    fn snapshot_pinned_name_is_never_reused() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("_default/data");
        fs::create_dir_all(&data_dir).unwrap();
        let old = data_dir.join("data_000001_000001.parquet");
        fs::write(&old, b"pinned").unwrap();
        let mut pins = HashSet::new();
        pins.insert((
            "_default".to_owned(),
            "data/data_000001_000001.parquet".to_owned(),
        ));
        let new_name = output_name(&data_dir, "data", 1, 1, &[], &pins, "_default").unwrap();
        assert_eq!(new_name, "data_000001_000002.parquet");
        assert_eq!(fs::read(old).unwrap(), b"pinned");
    }

    #[test]
    fn unreferenced_orphan_can_be_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("_default/data");
        fs::create_dir_all(&data_dir).unwrap();
        let orphan = data_dir.join("data_000001_000001.parquet");
        fs::write(&orphan, b"orphan").unwrap();
        let name = output_name(&data_dir, "data", 1, 1, &[], &HashSet::new(), "_default").unwrap();
        assert_eq!(name, "data_000001_000001.parquet");
        assert!(!orphan.exists());
    }

    #[test]
    fn stale_index_sidecar_prevents_reusing_orphan_stem() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("_default/data");
        let index_dir = root.path().join("_default/indexes");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&index_dir).unwrap();
        let orphan = data_dir.join("data_000001_000001.parquet");
        fs::write(&orphan, b"old data").unwrap();
        fs::write(
            index_dir.join("data_000001_000001.vector.hnsw.idx"),
            b"old index",
        )
        .unwrap();
        let name = output_name(&data_dir, "data", 1, 1, &[], &HashSet::new(), "_default").unwrap();
        assert_eq!(name, "data_000001_000002.parquet");
        assert_eq!(fs::read(orphan).unwrap(), b"old data");
    }

    #[test]
    fn nonempty_flush_without_wal_is_rejected_before_writing_files() {
        let root = tempfile::tempdir().unwrap();
        let collection = root.path().join("x.db/collections/c");
        fs_commit::create_dir_synced(&collection).unwrap();
        fs_commit::write_new_schema(
            &collection.join("schema.json"),
            include_bytes!("../../tests/fixtures/schema_3x.json"),
        )
        .unwrap();
        let fixture = root.path().join("source.parquet");
        fs::write(
            &fixture,
            include_bytes!("../../tests/fixtures/data_3x.parquet"),
        )
        .unwrap();
        let data = crate::storage::parquet_file::read_all(&fixture, None).unwrap();
        let error = flush_generation(
            &collection,
            &Manifest::default(),
            1,
            2,
            Some(&data[0]),
            None,
        )
        .unwrap_err();
        assert_eq!(error.phase, CommitPhase::BeforeReplace);
        assert!(!collection.join("manifest.json").exists());
    }

    #[test]
    fn manifest_uses_frozen_max_seq_not_output_file_max() {
        let root = tempfile::tempdir().unwrap();
        let collection = root.path().join("x.db/collections/c");
        fs_commit::create_dir_synced(&collection).unwrap();
        fs_commit::write_new_schema(
            &collection.join("schema.json"),
            include_bytes!("../../tests/fixtures/schema_3x.json"),
        )
        .unwrap();
        let wal_dir = collection.join("wal");
        fs_commit::create_dir_synced(&wal_dir).unwrap();
        fs::write(
            wal_dir.join("wal_data_000001.arrow"),
            include_bytes!("../../tests/fixtures/wal_data_3x.arrow"),
        )
        .unwrap();
        let fixture = root.path().join("source.parquet");
        fs::write(
            &fixture,
            include_bytes!("../../tests/fixtures/data_3x.parquet"),
        )
        .unwrap();
        let data = crate::storage::parquet_file::read_all(&fixture, None).unwrap();
        let too_low = flush_generation(
            &collection,
            &Manifest::default(),
            1,
            1,
            Some(&data[0]),
            None,
        )
        .unwrap_err();
        assert_eq!(too_low.phase, CommitPhase::BeforeReplace);
        assert!(!collection.join("manifest.json").exists());
        let committed = flush_generation(
            &collection,
            &Manifest::default(),
            1,
            9,
            Some(&data[0]),
            None,
        )
        .unwrap();
        assert_eq!(committed.current_seq, 9);
        assert_eq!(load_committed(&collection).unwrap().next_seq, 10);
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn post_replace_failure_keeps_wal_until_full_recommit() {
        let root = tempfile::tempdir().unwrap();
        let collection = root.path().join("x.db/collections/c");
        fs_commit::create_dir_synced(&collection).unwrap();
        fs_commit::write_new_schema(
            &collection.join("schema.json"),
            include_bytes!("../../tests/fixtures/schema_3x.json"),
        )
        .unwrap();
        let wal_dir = collection.join("wal");
        fs_commit::create_dir_synced(&wal_dir).unwrap();
        let wal_path = wal_dir.join("wal_data_000001.arrow");
        fs::write(
            &wal_path,
            include_bytes!("../../tests/fixtures/wal_data_3x.arrow"),
        )
        .unwrap();
        let fixture = root.path().join("source.parquet");
        fs::write(
            &fixture,
            include_bytes!("../../tests/fixtures/data_3x.parquet"),
        )
        .unwrap();
        let data = crate::storage::parquet_file::read_all(&fixture, None).unwrap();

        fs_commit::inject_manifest_dir_sync_failure_once();
        let error = flush_generation(
            &collection,
            &Manifest::default(),
            1,
            2,
            Some(&data[0]),
            None,
        )
        .unwrap_err();
        assert_eq!(error.phase, CommitPhase::AfterReplace);
        assert!(wal_path.exists());
        let mut committed = *error.committed_manifest.unwrap();
        assert_eq!(
            Manifest::read(&collection.join("manifest.json")).unwrap(),
            committed
        );
        assert_eq!(
            load_committed(&collection).unwrap().visibility.live_count(),
            2
        );

        committed.version += 1;
        fs_commit::commit_manifest(&collection, &committed).unwrap();
        cleanup_wal(&wal_dir, 1).unwrap();
        assert!(!wal_path.exists());
        assert_eq!(
            load_committed(&collection).unwrap().visibility.live_count(),
            2
        );
    }
}
