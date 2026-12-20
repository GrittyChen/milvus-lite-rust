//! 已提交数据的有界合并；选择、物理行映射与提交协议见决策 0010。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::collection::{CHUNK_ROWS, Chunk, Piece};
use crate::data::{ColumnData, Pk};
use crate::error::{EngineError, Result};
use crate::schema::CollectionSchema;
use crate::storage::arrow_data::{self, DecodedData};
use crate::storage::visibility::SourceId;
use crate::storage::{fs_commit, manifest::Manifest, parquet_file, snapshot::PinnedFiles};

pub(crate) struct View {
    pub dir: PathBuf,
    pub schema: CollectionSchema,
    pub manifest: Manifest,
    pub pins: PinnedFiles,
    pub inputs: Vec<Input>,
    pub sync_inherited: bool,
}

const INPUT_ROWS: usize = 200_000;
const OUTPUT_ROWS: usize = 100_000;
static TEMP_NUMBER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub(crate) struct Input {
    pub partition: String,
    pub relative: String,
    pub source: SourceId,
    pub rank: usize,
    pub chunks: Vec<Chunk>,
}

impl Input {
    pub fn rows(&self) -> usize {
        self.chunks.iter().map(|c| c.seqs.len()).sum()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Target {
    pub output: usize,
    pub row: usize,
}

#[derive(Debug)]
pub(crate) struct Output {
    /// 按 [`CHUNK_ROWS`] 切好的块（0047）；`Target::row` 是输出内的行号，不按块重新编号。
    pub pieces: Vec<Piece>,
    pub temp: PathBuf,
    pub relative: Option<String>,
}

impl Output {
    pub fn rows(&self) -> usize {
        self.pieces.iter().map(Piece::rows).sum()
    }
}

#[derive(Debug)]
pub(crate) struct Prepared {
    pub partition: String,
    pub inputs: Vec<Input>,
    /// 普通合并的逐行映射；回收另用紧凑的 [`super::reclaim::Mapping`]，这里为空。
    pub mapping: Vec<Vec<Option<Target>>>,
    pub outputs: Vec<Output>,
    pub input_rows: usize,
    /// 回收（0056）：唯一的输入在 manifest 与来源次序中原位换成输出（没有剩余行时只移除）；
    /// 普通合并则移除各输入、把输出追加到末尾。
    pub in_place: bool,
}

/// 保留行：`_seq`、输入序号、块序号、块内行号、输入内的物理行号。
pub(crate) type Retained = (u64, usize, usize, usize, usize);

impl Drop for Prepared {
    fn drop(&mut self) {
        // 最终名可能已提交或被后续 flush 使用；此处只清理不会被复用的临时名。
        for output in &self.outputs {
            if let Err(error) = fs::remove_file(&output.temp)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!(
                    "cannot remove compaction temporary file {:?}: {error}",
                    output.temp
                );
            }
        }
    }
}

fn storage(reason: impl std::fmt::Display) -> EngineError {
    EngineError::Storage(reason.to_string())
}

fn bucket(size: u64) -> usize {
    [1_000_000, 10_000_000, 100_000_000]
        .iter()
        .position(|bound| size < *bound)
        .unwrap_or(3)
}

fn cap(candidates: &[usize], counts: &[usize]) -> Vec<usize> {
    let mut selected = Vec::new();
    let mut rows = 0;
    for &index in candidates {
        let n = counts[index];
        if n >= INPUT_ROWS {
            continue;
        }
        if n > INPUT_ROWS - rows {
            break;
        }
        selected.push(index);
        rows += n;
    }
    selected
}

pub(crate) fn select(dir: &Path, inputs: Vec<Input>) -> Result<Vec<Input>> {
    let mut groups = std::collections::BTreeMap::<String, Vec<Input>>::new();
    for input in inputs {
        groups
            .entry(input.partition.clone())
            .or_default()
            .push(input);
    }
    for inputs in groups.into_values() {
        let selected = select_partition(dir, inputs)?;
        if !selected.is_empty() {
            return Ok(selected);
        }
    }
    Ok(Vec::new())
}

fn select_partition(dir: &Path, inputs: Vec<Input>) -> Result<Vec<Input>> {
    if inputs.len() < 4 {
        return Ok(Vec::new());
    }
    let mut buckets: [Vec<usize>; 4] = std::array::from_fn(|_| Vec::new());
    for (index, input) in inputs.iter().enumerate() {
        let path = dir
            .join("partitions")
            .join(&input.partition)
            .join(&input.relative);
        let meta = fs::symlink_metadata(&path).map_err(storage)?;
        if !meta.file_type().is_file() {
            return Err(storage("compaction input is not a regular file"));
        }
        let (min, max) = sequence_range(&input.relative)?;
        if input
            .chunks
            .iter()
            .flat_map(|c| &c.seqs)
            .any(|seq| *seq < min || *seq > max)
        {
            return Err(storage(
                "compaction input filename does not cover its content",
            ));
        }
        buckets[bucket(meta.len())].push(index);
    }
    let counts: Vec<_> = inputs.iter().map(Input::rows).collect();
    let mut selected = Vec::new();
    for entries in &buckets {
        if entries.len() >= 4 {
            let picked = cap(entries, &counts);
            if picked.len() >= 4 {
                selected = picked;
                break;
            }
        }
    }
    if selected.is_empty() && inputs.len() > 32 {
        let all: Vec<_> = buckets.into_iter().flatten().collect();
        let picked = cap(&all, &counts);
        if picked.len() >= 2 {
            selected = picked;
        }
    }
    Ok(selected.into_iter().map(|i| inputs[i].clone()).collect())
}

pub(crate) fn primary(chunk: &Chunk, pk_pos: usize, row: usize) -> Result<Pk> {
    match chunk.columns.get(pk_pos) {
        Some(ColumnData::Int64(v)) => v.get(row).copied().map(Pk::Int64),
        Some(ColumnData::VarChar(v)) => v.get(row).cloned().map(Pk::VarChar),
        _ => None,
    }
    .ok_or_else(|| storage("compaction row has no primary key"))
}

pub(crate) fn reject_external_sequence_ties(
    all: &[Input],
    selected: &[Input],
    pk_pos: usize,
) -> Result<()> {
    let mut winners = HashMap::<Pk, u64>::new();
    for input in selected {
        for chunk in &input.chunks {
            for row in 0..chunk.seqs.len() {
                let pk = primary(chunk, pk_pos, row)?;
                let seq = chunk.seqs[row];
                winners
                    .entry(pk)
                    .and_modify(|old| *old = (*old).max(seq))
                    .or_insert(seq);
            }
        }
    }
    for input in all
        .iter()
        .filter(|input| !selected.iter().any(|s| s.source == input.source))
    {
        for chunk in &input.chunks {
            for row in 0..chunk.seqs.len() {
                let pk = primary(chunk, pk_pos, row)?;
                if winners.get(&pk) == Some(&chunk.seqs[row]) {
                    return Err(storage(
                        "compaction deferred: equal primary sequence in an unselected source",
                    ));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn prepare(
    dir: &Path,
    schema: &CollectionSchema,
    inputs: Vec<Input>,
    deletes: &HashMap<Pk, u64>,
    cancelled: impl Fn() -> bool,
) -> Result<Prepared> {
    let partition = inputs
        .first()
        .ok_or_else(|| storage("no compaction inputs"))?
        .partition
        .clone();
    if inputs.iter().any(|input| input.partition != partition) {
        return Err(storage("compaction inputs span partitions"));
    }
    let pk_pos = schema
        .primary_position()
        .ok_or_else(|| storage("compaction schema has no primary key"))?;
    let mut winners: HashMap<Pk, (u64, usize, usize, usize, usize)> = HashMap::new();
    for (i, input) in inputs.iter().enumerate() {
        let mut physical = 0;
        for (b, chunk) in input.chunks.iter().enumerate() {
            if cancelled() {
                return Err(EngineError::Closed);
            }
            if chunk.row_start != physical {
                return Err(storage("compaction input blocks are not contiguous"));
            }
            for row in 0..chunk.seqs.len() {
                let pk = primary(chunk, pk_pos, row)?;
                let value = (chunk.seqs[row], i, b, row, physical + row);
                let replace = winners.get(&pk).is_none_or(|old| {
                    value.0 > old.0
                        || (value.0 == old.0 && (input.rank, value.4) < (inputs[old.1].rank, old.4))
                });
                if replace {
                    winners.insert(pk, value);
                }
            }
            physical += chunk.seqs.len();
        }
    }
    let mut retained: Vec<_> = winners
        .into_iter()
        .filter(|(pk, row)| deletes.get(pk).is_none_or(|seq| *seq <= row.0))
        .map(|(_, row)| row)
        .collect();
    retained.sort_by_key(|r| (r.0, inputs[r.1].rank, r.4));
    materialize(
        dir,
        schema,
        inputs,
        &retained,
        OUTPUT_ROWS,
        false,
        cancelled,
    )
}

/// 按 `retained` 的次序写出并构造输出，每个输出至多 `output_rows` 行。
pub(crate) fn materialize(
    dir: &Path,
    schema: &CollectionSchema,
    inputs: Vec<Input>,
    retained: &[Retained],
    output_rows: usize,
    in_place: bool,
    cancelled: impl Fn() -> bool,
) -> Result<Prepared> {
    let partition = inputs
        .first()
        .ok_or_else(|| storage("no compaction inputs"))?
        .partition
        .clone();
    let input_rows = inputs.iter().map(Input::rows).sum();
    let mut prepared = Prepared {
        partition: partition.clone(),
        mapping: if in_place {
            Vec::new()
        } else {
            inputs
                .iter()
                .map(|input| vec![None; input.rows()])
                .collect()
        },
        inputs,
        outputs: Vec::with_capacity(retained.len().div_ceil(output_rows)),
        input_rows,
        in_place,
    };
    let vectors = schema.vector_count();
    // 每个 FLOAT_VECTOR 字段在源缓冲区中的序号；其余字段为 None。
    let mut ordinal = 0;
    let slots: Vec<Option<usize>> = schema
        .fields
        .iter()
        .map(|field| {
            (field.data_type == crate::schema::DataType::FloatVector).then(|| {
                ordinal += 1;
                ordinal - 1
            })
        })
        .collect();

    // 阶段 B1（0052 支柱 1.2）：先规划映射并按固定 FLUSH_WRITE_ROWS 流式落盘全部输出 Parquet，
    // 写完立即释放 ArrowWriter，不与阶段 B2 的 Vec<Piece> 同时存活。
    for (output, rows) in retained.chunks(output_rows).enumerate() {
        if cancelled() {
            return Err(EngineError::Closed);
        }
        if !in_place {
            for (target_row, &(_, i, _, _, physical)) in rows.iter().enumerate() {
                prepared.mapping[i][physical] = Some(Target {
                    output,
                    row: target_row,
                });
            }
        }
        let temp = dir
            .join("partitions")
            .join(&partition)
            .join("data")
            .join(format!(
                ".compaction-{}-{}.tmp",
                std::process::id(),
                TEMP_NUMBER.fetch_add(1, Ordering::Relaxed)
            ));
        // 先登记再创建文件：中途失败或取消时由 Prepared 的 Drop 清理临时名。
        prepared.outputs.push(Output {
            pieces: Vec::new(),
            temp,
            relative: None,
        });
        write_output_streamed(
            schema,
            &prepared.inputs,
            &slots,
            rows,
            &prepared.outputs[output].temp,
            &cancelled,
        )?;
    }

    if retained.len() >= crate::storage::flush::FLUSH_WRITE_ROWS {
        crate::allocator::release_free_memory();
    }

    // 阶段 B2（0052 支柱 1.2）：ArrowWriter 全部释放后按 CHUNK_ROWS 构造各输出 Vec<Piece>，
    // 保持同源连续向量布局（0047 第 1b 步）与精确容量预留。
    for (output, rows) in retained.chunks(output_rows).enumerate() {
        if cancelled() {
            return Err(EngineError::Closed);
        }
        let mut sink = arrow_data::SourceVectors::reserve(schema, rows.len()).map_err(storage)?;
        let mut norms = Vec::new();
        norms
            .try_reserve_exact(
                rows.len()
                    .checked_mul(vectors)
                    .ok_or_else(|| storage("compaction vector norms overflow"))?,
            )
            .map_err(storage)?;
        let mut parts = Vec::with_capacity(rows.len().div_ceil(CHUNK_ROWS));
        for chunk_rows in rows.chunks(CHUNK_ROWS) {
            if cancelled() {
                return Err(EngineError::Closed);
            }
            let mut data = DecodedData {
                columns: schema
                    .fields
                    .iter()
                    .map(|field| ColumnData::with_capacity(field, chunk_rows.len()))
                    .collect(),
                seqs: Vec::with_capacity(chunk_rows.len()),
                meta: schema
                    .enable_dynamic_field
                    .then(|| Vec::with_capacity(chunk_rows.len())),
            };
            let mut valid = vec![Vec::with_capacity(chunk_rows.len()); vectors];
            for &(seq, i, block, row, _) in chunk_rows {
                let chunk = &prepared.inputs[i].chunks[block];
                for ((dst, src), slot) in data.columns.iter_mut().zip(&chunk.columns).zip(&slots) {
                    let Some(k) = *slot else {
                        dst.push_row(src, row);
                        continue;
                    };
                    let ColumnData::FloatVector { dim, values } = src.values() else {
                        return Err(storage("compaction input vector column has another type"));
                    };
                    sink.field(k).extend_from_slice(
                        values
                            .get(row * dim..(row + 1) * dim)
                            .ok_or_else(|| storage("compaction vector value missing"))?,
                    );
                    valid[k].push(!src.is_null(row));
                }
                data.seqs.push(seq);
                norms.extend_from_slice(
                    chunk
                        .norms
                        .get(row * vectors..(row + 1) * vectors)
                        .ok_or_else(|| storage("compaction vector norm missing"))?,
                );
                if let Some(meta) = &mut data.meta {
                    meta.push(
                        chunk
                            .meta
                            .as_ref()
                            .and_then(|v| v.get(row))
                            .ok_or_else(|| storage("compaction meta missing"))?
                            .clone(),
                    );
                }
            }
            // 与逐行 push_row 相同：片内确有空行才带有效位（0038）。
            for ((column, field), slot) in data.columns.iter_mut().zip(&schema.fields).zip(&slots) {
                if let Some(k) = *slot {
                    *column = ColumnData::empty(field).with_validity(&valid[k]);
                }
            }
            parts.push(data);
        }
        let norms = sink
            .freeze(Some(norms), parts.iter_mut())
            .map_err(storage)?;
        prepared.outputs[output].pieces = parts
            .into_iter()
            .zip(norms)
            .map(|(data, norms)| Piece { data, norms })
            .collect();
        if cancelled() {
            return Err(EngineError::Closed);
        }
    }
    Ok(prepared)
}

/// 按固定 `FLUSH_WRITE_ROWS`（8192，即 `2 * WRITE_SLICE_ROWS`）直接从输入块流式编码写出单个输出
/// Parquet 文件；与 `CHUNK_ROWS` 解耦，在所有构建（含 `--features filter-parallel-test`）下与整批
/// `parquet_file::write_new` 逐字节一致，返回前完成 Parquet 收尾与文件 fsync 并释放 `ArrowWriter`。
fn write_output_streamed(
    schema: &CollectionSchema,
    inputs: &[Input],
    slots: &[Option<usize>],
    rows: &[Retained],
    temp: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let arrow_schema = std::sync::Arc::new(arrow_data::data_schema(schema).map_err(storage)?);
    let mut writer = parquet_file::SegmentWriter::create(temp, arrow_schema).map_err(storage)?;
    for slice in rows.chunks(crate::storage::flush::FLUSH_WRITE_ROWS) {
        if cancelled() {
            return Err(EngineError::Closed);
        }
        let mut columns: Vec<ColumnData> = schema
            .fields
            .iter()
            .map(|field| {
                if field.data_type == crate::schema::DataType::FloatVector {
                    let dim = field.dim.and_then(|d| usize::try_from(d).ok()).unwrap_or(0);
                    ColumnData::FloatVector {
                        dim,
                        values: Vec::with_capacity(dim.saturating_mul(slice.len())).into(),
                    }
                } else {
                    ColumnData::with_capacity(field, slice.len())
                }
            })
            .collect();
        let mut seqs = Vec::with_capacity(slice.len());
        let mut meta = schema
            .enable_dynamic_field
            .then(|| Vec::with_capacity(slice.len()));
        for &(seq, i, block, row, _) in slice {
            let chunk = &inputs[i].chunks[block];
            for ((dst, src), slot) in columns.iter_mut().zip(&chunk.columns).zip(slots) {
                if slot.is_some() {
                    let ColumnData::FloatVector { dim, values } = src.values() else {
                        return Err(storage("compaction input vector column has another type"));
                    };
                    if values.get(row * dim..(row + 1) * dim).is_none() {
                        return Err(storage("compaction vector value missing"));
                    }
                }
                dst.push_row(src, row);
            }
            seqs.push(seq);
            if let Some(meta) = &mut meta {
                meta.push(
                    chunk
                        .meta
                        .as_ref()
                        .and_then(|v| v.get(row))
                        .ok_or_else(|| storage("compaction meta missing"))?
                        .clone(),
                );
            }
        }
        let batch =
            arrow_data::data_batch(schema, &seqs, &columns, meta.as_deref()).map_err(storage)?;
        writer.write(&batch).map_err(storage)?;
    }
    writer.finish().map_err(storage)
}

pub(crate) fn sequence_range(relative: &str) -> Result<(u64, u64)> {
    let name = Path::new(relative)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| storage("invalid segment filename"))?;
    let stem = name
        .strip_suffix(".parquet")
        .ok_or_else(|| storage("invalid segment filename"))?;
    let mut parts = stem.split('_');
    let kind = parts.next();
    let min = parts.next().and_then(|s| s.parse::<u64>().ok());
    let max = parts.next().and_then(|s| s.parse::<u64>().ok());
    match (kind, min, max, parts.next()) {
        (Some("data" | "delta"), Some(min), Some(max), None) if min <= max => Ok((min, max)),
        _ => Err(storage("invalid segment sequence range")),
    }
}

pub(crate) fn promote(dir: &Path, prepared: &mut Prepared, pins: &PinnedFiles) -> Result<()> {
    let partition = dir.join("partitions").join(&prepared.partition);
    for output in &mut prepared.outputs {
        // 回收保持原物理行序，不按 `_seq` 递增，范围须取全部行的最小与最大值（0002 约束 2）。
        let seqs = || output.pieces.iter().flat_map(|piece| &piece.data.seqs);
        let min = *seqs()
            .min()
            .ok_or_else(|| storage("compaction output is empty"))?;
        let mut max = *seqs()
            .max()
            .ok_or_else(|| storage("compaction output is empty"))?;
        let mut chosen = None;
        for _ in 0..10_000 {
            let relative = format!("data/data_{min:06}_{max:06}.parquet");
            let path = partition.join(&relative);
            let exists = match fs::symlink_metadata(&path) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(storage(error)),
            };
            if !exists
                && !pins
                    .data
                    .contains(&(prepared.partition.clone(), relative.clone()))
                && !super::flush::has_index_sidecar(
                    &partition.join("data"),
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .ok_or_else(|| storage("invalid output stem"))?,
                )
                .map_err(storage)?
            {
                fs::rename(&output.temp, &path).map_err(storage)?;
                // 后续输出或同步失败时，调用方仍须知道此文件已成为最终名孤儿。
                output.relative = Some(relative);
                #[cfg(feature = "fault-injection")]
                fs_commit::record_fs(fs_commit::FsAction::Rename, &path);
                chosen = Some(());
                break;
            }
            max = max
                .checked_add(1)
                .ok_or_else(|| storage("compaction filename sequence exhausted"))?;
        }
        chosen.ok_or_else(|| storage("compaction filename attempts exhausted"))?;
    }
    if !prepared.outputs.is_empty() {
        fs_commit::sync_dir(&partition.join("data")).map_err(storage)?;
    }
    Ok(())
}

pub(crate) fn candidate(
    current: &Manifest,
    prepared: &Prepared,
    pins: &PinnedFiles,
    gc: bool,
) -> Result<(Manifest, Option<u64>, Vec<PathBuf>)> {
    let mut next = current.clone();
    next.version = next
        .version
        .checked_add(1)
        .ok_or_else(|| storage("manifest version exhausted"))?;
    let files = next
        .partitions
        .get_mut(&prepared.partition)
        .ok_or_else(|| storage("default partition missing"))?;
    for input in &prepared.inputs {
        if !files.data_files.contains(&input.relative) {
            return Err(storage("compaction input is no longer referenced"));
        }
    }
    let mut obsolete = Vec::new();
    let position = match prepared.inputs.as_slice() {
        [input] if prepared.in_place => files.data_files.iter().position(|f| *f == input.relative),
        _ => None,
    };
    files.data_files.retain(|relative| {
        let remove = prepared
            .inputs
            .iter()
            .any(|input| input.relative == *relative);
        if remove
            && !pins
                .data
                .contains(&(prepared.partition.clone(), relative.clone()))
        {
            obsolete.push(PathBuf::from(&prepared.partition).join(relative));
        }
        !remove
    });
    let outputs = prepared
        .outputs
        .iter()
        .map(|output| {
            output
                .relative
                .clone()
                .ok_or_else(|| storage("compaction output has no final name"))
        })
        .collect::<Result<Vec<_>>>()?;
    let at = position.unwrap_or(files.data_files.len());
    files.data_files.splice(at..at, outputs);
    let threshold = next
        .partitions
        .values()
        .flat_map(|files| &files.data_files)
        .map(|name| sequence_range(name).map(|range| range.0))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .min();
    // 阈值 0 不低于任何序号，什么都不回收。
    let threshold = if gc { threshold } else { Some(0) };
    for (name, files) in &mut next.partitions {
        let mut delta = Vec::new();
        for relative in &files.delta_files {
            let max = sequence_range(relative)?.1;
            if threshold.is_none_or(|t| max < t)
                && !pins.delta.contains(&(name.clone(), relative.clone()))
            {
                obsolete.push(PathBuf::from(name).join(relative));
            } else {
                delta.push(relative.clone());
            }
        }
        files.delta_files = delta;
    }
    Ok((next, threshold, obsolete))
}

pub(crate) fn cleanup(
    dir: &Path,
    obsolete: &[PathBuf],
    pins: &PinnedFiles,
    cancelled: impl Fn() -> bool,
) -> Result<bool> {
    // 清理路径相对 partitions/，必须包含分区名，防止不同分区同名文件混淆。
    let mut groups = std::collections::BTreeMap::<String, Vec<PathBuf>>::new();
    for path in obsolete {
        let mut components = path.components();
        let Some(std::path::Component::Normal(name)) = components.next() else {
            return Err(storage("invalid obsolete partition path"));
        };
        let name = name
            .to_str()
            .ok_or_else(|| storage("invalid partition name"))?;
        if !super::partition_paths::valid_name(name) {
            return Err(storage("unsafe partition name"));
        }
        let relative = components.as_path();
        if !super::manifest::safe_relative_path(
            relative
                .to_str()
                .ok_or_else(|| storage("invalid obsolete file"))?,
        ) {
            return Err(storage("invalid obsolete file"));
        }
        groups
            .entry(name.into())
            .or_default()
            .push(relative.to_owned());
    }
    let mut paths = Vec::new();
    for (name, obsolete) in groups {
        let partition = dir.join("partitions").join(&name);
        let index_dir = partition.join("indexes");
        // 第一项删除前验证完整目录链，不能跟随链接清理外部文件。
        for path in [dir.join("partitions"), partition.clone(), index_dir.clone()] {
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_dir() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage(error)),
                Ok(_) => {
                    return Err(storage(
                        "compaction cleanup directory is not a regular directory",
                    ));
                }
            }
        }
        for path in &obsolete {
            let kind = path
                .parent()
                .ok_or_else(|| storage("obsolete file parent missing"))?;
            match fs::symlink_metadata(partition.join(kind)) {
                Ok(meta) if meta.file_type().is_dir() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage(error)),
                Ok(_) => {
                    return Err(storage(
                        "compaction cleanup parent is not a regular directory",
                    ));
                }
            }
            let relative = path
                .to_str()
                .ok_or_else(|| storage("invalid obsolete file"))?;
            if !pins.data.contains(&(name.clone(), relative.into()))
                && !pins.delta.contains(&(name.clone(), relative.into()))
            {
                paths.push(partition.join(path));
            }
        }
        match fs::read_dir(&index_dir) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry.map_err(storage)?.path();
                    let Some(file) = path.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    if !file.ends_with(".idx")
                        && !file.ends_with(".sidx")
                        && !crate::graph_build::is_graph_file(file)
                    {
                        continue;
                    }
                    if obsolete.iter().filter(|p| p.starts_with("data")).any(|p| {
                        p.file_stem()
                            .and_then(|s| s.to_str())
                            .is_some_and(|stem| file.starts_with(&format!("{stem}.")))
                    }) && !pins
                        .index
                        .contains(&(name.clone(), format!("indexes/{file}")))
                    {
                        paths.push(path);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(storage(error)),
        }
    }
    // 先验证完整集合，类型损坏不触发前半段的破坏性清理。
    for path in &paths {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err(storage("compaction cleanup path is not a regular file")),
            Err(error) => return Err(storage(error)),
        }
    }
    for path in paths {
        if cancelled() {
            return Ok(false);
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                #[cfg(feature = "fault-injection")]
                fs_commit::record_fs(fs_commit::FsAction::Unlink, &path);
                fs_commit::sync_dir(
                    path.parent()
                        .ok_or_else(|| storage("cleanup path has no parent"))?,
                )
                .map_err(storage)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(storage(error)),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_promotion_retains_every_owned_final_path_for_retry_cleanup() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("partitions/_default/data")).unwrap();
        let first = root.path().join("partitions/_default/data/.first.tmp");
        fs::write(&first, b"owned file").unwrap();
        let mut prepared = Prepared {
            partition: "_default".into(),
            inputs: Vec::new(),
            mapping: Vec::new(),
            input_rows: 2,
            in_place: false,
            outputs: vec![
                Output {
                    pieces: vec![Piece {
                        data: DecodedData {
                            columns: Vec::new(),
                            meta: None,
                            seqs: vec![1],
                        },
                        norms: Default::default(),
                    }],
                    temp: first.clone(),
                    relative: None,
                },
                Output {
                    pieces: vec![Piece {
                        data: DecodedData {
                            columns: Vec::new(),
                            meta: None,
                            seqs: vec![2],
                        },
                        norms: Default::default(),
                    }],
                    temp: root.path().join("missing.tmp"),
                    relative: None,
                },
            ],
        };
        assert!(promote(root.path(), &mut prepared, &PinnedFiles::default()).is_err());
        let final_path = root
            .path()
            .join("partitions/_default")
            .join(prepared.outputs[0].relative.as_ref().unwrap());
        assert!(prepared.outputs[1].relative.is_none());
        assert_eq!(fs::read(&final_path).unwrap(), b"owned file");
        assert!(!first.exists());
        drop(prepared);
        assert!(final_path.exists());
    }

    #[test]
    fn row_budget_skips_terminal_files_and_stops_at_the_first_oversized_prefix() {
        assert_eq!(cap(&[0, 1, 2, 3], &[50_000; 4]), vec![0, 1, 2, 3]);
        assert_eq!(cap(&[0, 1, 2, 3], &[200_000, 199_999, 1, 1]), vec![1, 2]);
        assert_eq!(cap(&[0, 1, 2], &[199_999, 2, 1]), vec![0]);
    }

    #[test]
    fn buckets_and_sequence_ranges_keep_strict_boundaries() {
        assert_eq!(
            [999_999, 1_000_000, 10_000_000, 100_000_000].map(bucket),
            [0, 1, 2, 3]
        );
        assert_eq!(
            sequence_range("data/data_000003_000007.parquet").unwrap(),
            (3, 7)
        );
        assert!(sequence_range("data/data_7_3.parquet").is_err());
        assert!(sequence_range("delta/delta_1_2_extra.parquet").is_err());
    }

    fn rich_compaction_schema() -> CollectionSchema {
        use crate::schema::{DataType, FieldSchema};
        let mut id = FieldSchema::new("id", DataType::Int64);
        id.is_primary = true;
        let mut s = FieldSchema::new("s", DataType::VarChar);
        s.max_length = Some(64);
        s.nullable = true;
        let mut b = FieldSchema::new("b", DataType::Bool);
        b.nullable = true;
        let mut j = FieldSchema::new("j", DataType::Json);
        j.nullable = true;
        let mut arr = FieldSchema::new("arr", DataType::Array);
        arr.element_type = Some(DataType::VarChar);
        arr.max_capacity = Some(8);
        arr.max_length = Some(16);
        arr.nullable = true;
        let mut vec = FieldSchema::new("vec", DataType::FloatVector);
        vec.dim = Some(16);
        vec.nullable = true;
        let mut sp = FieldSchema::new("sp", DataType::SparseFloatVector);
        sp.nullable = true;
        CollectionSchema {
            functions: Vec::new(),
            fields: vec![id, s, b, j, arr, vec, sp],
            enable_dynamic_field: true,
            properties: Vec::new(),
        }
    }

    fn make_rich_input(
        schema: &CollectionSchema,
        source: SourceId,
        rank: usize,
        ids: &[i64],
        seqs: &[u64],
    ) -> Input {
        use crate::data::{ArrayData, SparseData, sparse};
        use crate::schema::DataType;
        use crate::storage::visibility::SourceBits;
        let n = ids.len();
        let dim = 16;
        let mut s_vals = Vec::with_capacity(n);
        let mut s_valid = Vec::with_capacity(n);
        let mut b_vals = Vec::with_capacity(n);
        let mut b_valid = Vec::with_capacity(n);
        let mut j_vals = Vec::with_capacity(n);
        let mut j_valid = Vec::with_capacity(n);
        let mut arr_offsets = Vec::with_capacity(n + 1);
        arr_offsets.push(0usize);
        let mut arr_items = Vec::new();
        let mut arr_valid = Vec::with_capacity(n);
        let mut vec_vals = Vec::with_capacity(n * dim);
        let mut vec_valid = Vec::with_capacity(n);
        let mut sp_data = SparseData::default();
        let mut sp_valid = Vec::with_capacity(n);
        let mut meta = Vec::with_capacity(n);

        for (idx, (&id, &seq)) in ids.iter().zip(seqs).enumerate() {
            let is_null = idx % 17 == 3;
            s_vals.push(if is_null {
                String::new()
            } else {
                format!("tag-{id}-{seq}")
            });
            s_valid.push(!is_null);

            b_vals.push(idx % 2 == 0);
            b_valid.push(idx % 11 != 0);

            j_vals.push(if idx % 13 == 0 {
                b"null".to_vec()
            } else {
                format!(r#"{{"k":{id},"s":{seq}}}"#).into_bytes()
            });
            j_valid.push(idx % 13 != 0);

            if idx % 19 == 0 {
                arr_offsets.push(arr_items.len());
                arr_valid.push(false);
            } else {
                arr_items.push(format!("e{idx}"));
                if idx % 3 == 0 {
                    arr_items.push(format!("f{id}"));
                }
                arr_offsets.push(arr_items.len());
                arr_valid.push(true);
            }

            if idx % 23 == 5 {
                vec_vals.extend(std::iter::repeat_n(0.0f32, dim));
                vec_valid.push(false);
            } else {
                for d in 0..dim {
                    vec_vals.push(((id as f32) * 0.01) + (d as f32) * 0.1);
                }
                vec_valid.push(true);
            }

            if idx % 7 == 0 {
                sp_data.push(&[]);
                sp_valid.push(false);
            } else {
                let packed = sparse::encode(&[(idx as u32 % 100, 1.5f32)]);
                sp_data.push(&packed);
                sp_valid.push(true);
            }

            let mut m = serde_json::Map::new();
            m.insert("dyn".into(), serde_json::Value::from(id));
            meta.push(m);
        }

        let columns = vec![
            ColumnData::Int64(ids.to_vec()),
            ColumnData::VarChar(s_vals).with_validity(&s_valid),
            ColumnData::Bool(b_vals).with_validity(&b_valid),
            ColumnData::Json(j_vals).with_validity(&j_valid),
            ColumnData::Array(ArrayData {
                element_type: DataType::VarChar,
                element_name: "element".into(),
                offsets: arr_offsets,
                values: Box::new(ColumnData::VarChar(arr_items)),
            })
            .with_validity(&arr_valid),
            ColumnData::FloatVector {
                dim,
                values: vec_vals.into(),
            }
            .with_validity(&vec_valid),
            ColumnData::SparseFloatVector(sp_data).with_validity(&sp_valid),
        ];
        let norms = crate::flat::row_norms(&columns);
        let piece = Piece {
            data: DecodedData {
                columns,
                seqs: seqs.to_vec(),
                meta: Some(meta),
            },
            norms: norms.into(),
        };
        let chunk = crate::collection::committed_chunk(
            piece,
            (0..n as u64).collect(),
            SourceBits::from_live(&vec![true; n]),
            source,
            0,
        );
        let _ = schema;
        Input {
            partition: "_default".into(),
            relative: format!(
                "data/data_{:06}_{:06}.parquet",
                seqs.iter().copied().min().unwrap_or(0),
                seqs.iter().copied().max().unwrap_or(0)
            ),
            source,
            rank,
            chunks: vec![chunk],
        }
    }

    /// 0052 支柱 1.2（变异检查 2）：B1→trim→B2 错峰 compaction 在默认构建与
    /// `--features filter-parallel-test` 下写出的 Parquet 与整批 `parquet_file::write_new`
    /// 逐字节一致，且内存 Piece 布局、范数、同源向量连续性与阈值 trim 全部正确。
    #[test]
    fn prepare_streamed_parquet_matches_write_new_byte_for_byte_and_honors_trim_threshold() {
        let schema = rich_compaction_schema();
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("partitions/_default/data")).unwrap();

        // 1. 超过 FLUSH_WRITE_ROWS（8192）行：跨 2 片（8192 + 1308 = 9500 保留行），含覆盖主键与删除。
        let ids0: Vec<i64> = (1..=6000).collect();
        let seqs0: Vec<u64> = (1..=6000).collect();
        // 输入 1 覆盖 5001..=6000 并追加 6001..=10000，其中 1..=500 被 deletes 删掉。
        let ids1: Vec<i64> = (5001..=10000).collect();
        let seqs1: Vec<u64> = (6001..=11000).collect();
        let in0 = make_rich_input(&schema, SourceId(1), 0, &ids0, &seqs0);
        let in1 = make_rich_input(&schema, SourceId(2), 1, &ids1, &seqs1);
        let mut deletes = HashMap::new();
        for id in 1..=500 {
            deletes.insert(Pk::Int64(id), 20_000);
        }

        let before_trim = crate::allocator::thread_releases();
        let prepared = prepare(root.path(), &schema, vec![in0, in1], &deletes, || false).unwrap();
        let trim_delta = crate::allocator::thread_releases() - before_trim;
        assert_eq!(trim_delta, 1, "retained >= FLUSH_WRITE_ROWS must trim once");
        assert_eq!(prepared.outputs.len(), 1);
        assert_eq!(prepared.outputs[0].rows(), 9500);
        assert_eq!(
            prepared.outputs[0].pieces.len(),
            9500usize.div_ceil(CHUNK_ROWS)
        );
        // 核对同源向量连续存放（0047 第 1b 步）。
        if prepared.outputs[0].pieces.len() >= 2 {
            let ColumnData::FloatVector { values: v0, .. } =
                prepared.outputs[0].pieces[0].data.columns[5].values()
            else {
                panic!("expected vector column");
            };
            let ColumnData::FloatVector { values: v1, .. } =
                prepared.outputs[0].pieces[1].data.columns[5].values()
            else {
                panic!("expected vector column");
            };
            assert!(
                v0.same_buffer(v1),
                "output pieces must share contiguous SourceVectors"
            );
        }

        // 用全部 output.pieces 拼成整批 RecordBatch 并经 parquet_file::write_new 写盘作逐字节对照。
        let mut all_cols: Vec<ColumnData> = schema.fields.iter().map(ColumnData::empty).collect();
        let mut all_seqs = Vec::with_capacity(9500);
        let mut all_meta = Vec::with_capacity(9500);
        for piece in &prepared.outputs[0].pieces {
            for row in 0..piece.rows() {
                all_seqs.push(piece.data.seqs[row]);
                for (dst, src) in all_cols.iter_mut().zip(&piece.data.columns) {
                    dst.push_row(src, row);
                }
                all_meta.push(piece.data.meta.as_ref().unwrap()[row].clone());
            }
        }
        let whole_batch =
            arrow_data::data_batch(&schema, &all_seqs, &all_cols, Some(&all_meta)).unwrap();
        let ref_path = root.path().join("ref_write_new.parquet");
        parquet_file::write_new(&ref_path, &whole_batch).unwrap();
        let got_bytes = fs::read(&prepared.outputs[0].temp).unwrap();
        let ref_bytes = fs::read(&ref_path).unwrap();
        assert_eq!(
            got_bytes, ref_bytes,
            "streamed compaction Parquet must match parquet_file::write_new byte-for-byte"
        );
        drop(prepared);

        // 2. 低于 FLUSH_WRITE_ROWS 行不触发 B1→B2 trim。
        let small_ids: Vec<i64> = (1..=100).collect();
        let small_seqs: Vec<u64> = (1..=100).collect();
        let small_in = make_rich_input(&schema, SourceId(3), 0, &small_ids, &small_seqs);
        let before_small = crate::allocator::thread_releases();
        let small = prepare(
            root.path(),
            &schema,
            vec![small_in],
            &HashMap::new(),
            || false,
        )
        .unwrap();
        assert_eq!(
            crate::allocator::thread_releases() - before_small,
            0,
            "retained < FLUSH_WRITE_ROWS must not trim"
        );
        assert_eq!(small.outputs[0].rows(), 100);
    }

    /// 0052 支柱 1.2（变异检查 2）：跨 32 MiB 不可压缩变长多行组边界时，B1 必须按 `FLUSH_WRITE_ROWS`
    ///（`2 * WRITE_SLICE_ROWS`）分片喂入 `SegmentWriter`，才能与 `parquet_file::write_new` 逐字节一致；
    /// 改为非 4096 倍数（包括破坏 `write_batch_size` 对齐的 `5000` 与对齐 `1024` 的 `5120`）会改变行组
    /// 切分点并在此测试中立即暴露。
    #[test]
    fn prepare_streamed_parquet_crosses_row_group_boundary_byte_for_byte() {
        use crate::schema::{DataType, FieldSchema};
        use crate::storage::visibility::SourceBits;
        use parquet::file::reader::{FileReader, SerializedFileReader};

        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut s = FieldSchema::new("s", DataType::VarChar);
        s.max_length = Some(8192);
        let mut vf = FieldSchema::new("v", DataType::FloatVector);
        vf.dim = Some(1024);
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, s, vf],
            enable_dynamic_field: false,
            properties: Vec::new(),
        };

        let n = 10_000usize;
        let ids: Vec<i64> = (1..=n as i64).collect();
        let seqs: Vec<u64> = (1..=n as u64).collect();
        // 不可压缩伪随机 float32 与前短后长变长伪随机字符串，确保 SNAPPY 压缩后稳超 32 MiB 且行宽随切片变化。
        let mut state = 0x1234_5678_9abc_def0_u64;
        let mut next_u64 = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state
        };
        let mut values = Vec::with_capacity(n * 1024);
        for _ in 0..n * 1024 {
            let mantissa = (next_u64() >> 41) as u32;
            values.push(f32::from_bits(0x3f80_0000_u32 | mantissa));
        }
        let strings: Vec<String> = (0..n)
            .map(|i| {
                if i < parquet_file::WRITE_SLICE_ROWS {
                    String::new()
                } else {
                    let mut buf = String::with_capacity(4096);
                    for _ in 0..512 {
                        let w = next_u64();
                        for shift in (0..64).step_by(8) {
                            buf.push((b'a' + (((w >> shift) as u8) % 26)) as char);
                        }
                    }
                    buf
                }
            })
            .collect();
        let columns = vec![
            ColumnData::Int64(ids),
            ColumnData::VarChar(strings),
            ColumnData::FloatVector {
                dim: 1024,
                values: values.into(),
            },
        ];
        let norms = crate::flat::row_norms(&columns);
        let piece = Piece {
            data: DecodedData {
                columns: columns.clone(),
                seqs: seqs.clone(),
                meta: None,
            },
            norms: norms.into(),
        };
        let chunk = crate::collection::committed_chunk(
            piece,
            (0..n as u64).collect(),
            SourceBits::from_live(&vec![true; n]),
            SourceId(1),
            0,
        );
        let input = Input {
            partition: "_default".into(),
            relative: "data/data_000001_010000.parquet".into(),
            source: SourceId(1),
            rank: 0,
            chunks: vec![chunk],
        };

        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("partitions/_default/data")).unwrap();
        let prepared =
            prepare(root.path(), &schema, vec![input], &HashMap::new(), || false).unwrap();
        assert_eq!(prepared.outputs.len(), 1);
        assert_eq!(prepared.outputs[0].rows(), n);

        let reader =
            SerializedFileReader::new(fs::File::open(&prepared.outputs[0].temp).unwrap()).unwrap();
        assert!(
            reader.metadata().num_row_groups() >= 2,
            "compaction test data must cross at least one Parquet 32 MiB row-group boundary"
        );

        let whole = arrow_data::data_batch(&schema, &seqs, &columns, None).unwrap();
        let ref_path = root.path().join("ref_multi_rg.parquet");
        parquet_file::write_new(&ref_path, &whole).unwrap();
        let got_bytes = fs::read(&prepared.outputs[0].temp).unwrap();
        let ref_bytes = fs::read(&ref_path).unwrap();
        assert_eq!(
            got_bytes, ref_bytes,
            "multi-row-group streamed compaction Parquet must match write_new byte-for-byte"
        );
    }

    #[test]
    fn prepare_cancellation_cleans_up_temporary_files() {
        let schema = rich_compaction_schema();
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("partitions/_default/data");
        fs::create_dir_all(&data_dir).unwrap();

        let ids: Vec<i64> = (1..=300).collect();
        let seqs: Vec<u64> = (1..=300).collect();
        let input = make_rich_input(&schema, SourceId(1), 0, &ids, &seqs);

        // 触发 B1 创建临时文件后的取消（覆盖 B1 取消与 B2 取消）。
        for cancel_at in [3_usize, 4_usize] {
            let calls = std::cell::Cell::new(0usize);
            let res = prepare(
                root.path(),
                &schema,
                vec![input.clone()],
                &HashMap::new(),
                || {
                    let c = calls.get() + 1;
                    calls.set(c);
                    c >= cancel_at
                },
            );
            assert!(
                matches!(res, Err(EngineError::Closed)),
                "cancel_at={cancel_at}"
            );
            let leftover: Vec<_> = fs::read_dir(&data_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");
        }
    }
}
