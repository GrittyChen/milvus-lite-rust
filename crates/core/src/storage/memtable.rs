//! 活跃/冻结代的列式 memtable：不可变 batch、主键位次与 tombstone 顺序。

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::RecordBatch;
use serde_json::{Map, Value};

use crate::data::{ColumnData, Pk, PkMap};
use crate::schema::{CollectionSchema, DataType};
use crate::storage::arrow_data::{self, DecodedData, NormalizedDecoded};
use crate::storage::visibility::{SourceId, Visibility, VisibilitySnapshot};

#[derive(Debug, thiserror::Error)]
pub enum MemTableError {
    #[error("Arrow data error: {0}")]
    Arrow(#[from] arrow_data::ArrowDataError),
    #[error("visibility error: {0}")]
    Visibility(#[from] crate::storage::visibility::VisibilityError),
    #[error("memtable position space exhausted")]
    PositionExhausted,
    #[error("row {row} has no valid primary key")]
    PrimaryKey { row: usize },
    #[error("decoded data does not match field {0:?}")]
    Column(String),
    #[error("decoded data has missing or mismatched $meta rows")]
    Meta,
    #[error("frozen visibility has no row {row} in source {source_id:?}")]
    MissingFrozenRow { source_id: SourceId, row: usize },
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    seq: u64,
    position: u64,
    partition: u32,
    batch: u32,
    row: u32,
    global_row: u32,
}

/// 写入并完成尾合并后的活跃批次，供 `Collection` 直接共享同一 `Arc<DecodedData>`（0051）。
#[derive(Debug)]
pub(crate) struct AppliedBatch {
    pub(crate) batch: Arc<DecodedData>,
    /// 本次尾合并吞并的「已有」尾块数量（0 表示未发生合并，k > 0 表示将原最后 k 个批与本批合为 `batch`）。
    pub(crate) merged_tail: usize,
}

#[derive(Debug, Clone, Copy)]
struct Tombstone {
    target: Option<u32>,
    seq: u64,
    position: u64,
}

#[derive(Debug)]
pub struct Materialized {
    pub data: Option<RecordBatch>,
    pub delta: Option<RecordBatch>,
    /// 原 source 行号 → data Parquet 行号；发布时转换有效位图与主键引用。
    pub mapping: Vec<Option<usize>>,
}

pub struct PartitionBatch {
    pub data: Option<RecordBatch>,
    pub delta: Option<RecordBatch>,
}
pub struct MaterializedPartitions {
    pub batches: std::collections::BTreeMap<u32, PartitionBatch>,
    pub mapping: Vec<Option<(u32, usize)>>,
}

#[derive(Debug)]
pub struct MemTable {
    pub source: SourceId,
    batches: Vec<Arc<DecodedData>>,
    physical_rows: usize,
    active: PkMap<Entry>,
    tombstones: HashMap<Pk, Tombstone>,
    next_position: u64,
    next_tombstone_position: u64,
    max_seq: u64,
    /// flush 预算的估算：保留批次（含已被覆盖的行）的 Arrow 缓冲区字节，加当前 tombstone 的估算。
    retained_bytes: u64,
    /// 本代所有写入是否均来自 `NormalizedDecoded`；粘性标志，一旦经非规范化入口进入即永不翻回 `true`（0051）。
    json_normalized: bool,
}

/// 3.x `_delete_entry_bytes` 按 CPython 对象大小估算一条 tombstone：二元组、`_seq` 整数与 `_all` 字符串。
/// 取相同的量级，重复删除时才能与 3.x 在相近的位置 flush。
const TOMBSTONE_ENTRY_BYTES: u64 = 56 + 32 + 45;

fn tombstone_bytes(pk: &Pk) -> u64 {
    TOMBSTONE_ENTRY_BYTES
        + match pk {
            Pk::Int64(_) => 32,
            Pk::VarChar(value) => 41 + value.len() as u64,
        }
}

/// 冻结时固定的行可见性；新一代写入只改变全局位图，不改变这一代写出的数据。
#[derive(Debug)]
pub struct FrozenMemTable {
    memtable: MemTable,
    live_at_freeze: VisibilitySnapshot,
}

impl FrozenMemTable {
    pub fn materialize_partitions(
        &self,
        schema: &CollectionSchema,
        known: &[u32],
    ) -> Result<MaterializedPartitions, MemTableError> {
        self.memtable
            .materialize_partitions(schema, &self.live_at_freeze, known)
    }
    pub(crate) fn position(&self, pk: &Pk, row: usize) -> Option<u64> {
        self.memtable.position(pk, row)
    }
    pub(crate) fn delete_entries(&self) -> impl Iterator<Item = (&Pk, u64)> {
        self.memtable
            .tombstones
            .iter()
            .map(|(pk, delete)| (pk, delete.seq))
    }
    pub(crate) fn size(&self) -> usize {
        self.memtable.size()
    }
    pub(crate) fn has_legacy_operations(&self, committed: u64) -> bool {
        self.memtable.has_legacy_operations(committed)
    }
    pub fn max_seq(&self) -> u64 {
        self.memtable.max_seq
    }

    pub fn source(&self) -> SourceId {
        self.memtable.source
    }

    #[cfg(test)]
    pub(crate) fn json_normalized(&self) -> bool {
        self.memtable.json_normalized
    }

    pub fn materialize(&self, schema: &CollectionSchema) -> Result<Materialized, MemTableError> {
        self.memtable.materialize_with(schema, &self.live_at_freeze)
    }
}

impl MemTable {
    pub(crate) fn delete_entries(&self) -> impl Iterator<Item = (&Pk, u64)> {
        self.tombstones
            .iter()
            .map(|(pk, tombstone)| (pk, tombstone.seq))
    }
    pub(crate) fn has_legacy_operations(&self, committed: u64) -> bool {
        self.batches
            .iter()
            .any(|batch| batch.seqs.iter().any(|seq| *seq <= committed))
            || self
                .tombstones
                .values()
                .any(|delete| delete.seq <= committed)
    }
    pub fn new(source: SourceId) -> Self {
        Self {
            source,
            batches: Vec::new(),
            physical_rows: 0,
            active: PkMap::default(),
            tombstones: HashMap::new(),
            next_position: 0,
            next_tombstone_position: 0,
            max_seq: 0,
            retained_bytes: 0,
            json_normalized: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn json_normalized(&self) -> bool {
        self.json_normalized
    }

    pub fn size(&self) -> usize {
        self.active.len() + self.tombstones.len()
    }

    pub(crate) fn retained_bytes(&self) -> u64 {
        self.retained_bytes
    }

    /// 由持有 WAL batch 的调用方记入；批次保留到 flush，被覆盖的行也不减。
    pub(crate) fn add_insert_bytes(&mut self, bytes: u64) {
        self.retained_bytes += bytes;
    }

    pub fn physical_rows(&self) -> usize {
        self.physical_rows
    }

    pub(crate) fn read_batches(&self) -> &[Arc<DecodedData>] {
        &self.batches
    }

    pub(crate) fn position(&self, pk: &Pk, global_row: usize) -> Option<u64> {
        self.active
            .get(pk)
            .filter(|entry| entry.global_row as usize == global_row)
            .map(|entry| entry.position)
    }

    pub(crate) fn next_position(&self) -> u64 {
        self.next_position
    }

    pub fn max_seq(&self) -> u64 {
        self.max_seq
    }

    pub fn freeze(self, visibility: &Visibility) -> FrozenMemTable {
        FrozenMemTable {
            memtable: self,
            live_at_freeze: visibility.snapshot(),
        }
    }

    /// 调用方先追加 WAL；这里之后只更新内存。重复或旧 seq 的物理行不进入主键表。
    pub fn apply_data(
        &mut self,
        schema: &CollectionSchema,
        decoded: DecodedData,
        visibility: &mut Visibility,
    ) -> Result<(), MemTableError> {
        self.apply_partition_data(schema, decoded, visibility, &[0])
    }

    pub fn apply_partition_data(
        &mut self,
        schema: &CollectionSchema,
        decoded: DecodedData,
        visibility: &mut Visibility,
        partitions: &[u32],
    ) -> Result<(), MemTableError> {
        self.apply_partition_data_inner(schema, decoded, visibility, partitions, false)?;
        Ok(())
    }

    /// 仅接受已由 [`arrow_data::normalize_data_json`] 规范化的数据批，保持 `json_normalized` 粘性语义（0051）。
    pub(crate) fn apply_normalized_partition_data(
        &mut self,
        schema: &CollectionSchema,
        decoded: NormalizedDecoded,
        visibility: &mut Visibility,
        partitions: &[u32],
    ) -> Result<AppliedBatch, MemTableError> {
        self.apply_partition_data_inner(
            schema,
            decoded.into_decoded(),
            visibility,
            partitions,
            true,
        )
    }

    fn apply_partition_data_inner(
        &mut self,
        schema: &CollectionSchema,
        decoded: DecodedData,
        visibility: &mut Visibility,
        partitions: &[u32],
        normalized: bool,
    ) -> Result<AppliedBatch, MemTableError> {
        let n = decoded.seqs.len();
        if partitions.len() != 1 && partitions.len() != n {
            return Err(MemTableError::Column("partition count".into()));
        }
        if !visibility.is_partitioned()
            && let Some(&part) = partitions.iter().find(|&&part| part != 0)
        {
            return Err(
                crate::storage::visibility::VisibilityError::PartitionModeRequired(part).into(),
            );
        }
        visibility.check_active_source(self.source)?;
        validate_decoded(schema, &decoded)?;
        self.next_position
            .checked_add(u64::try_from(n).map_err(|_| MemTableError::PositionExhausted)?)
            .ok_or(MemTableError::PositionExhausted)?;
        let pks = (0..n)
            .map(|row| primary_key(schema, &decoded.columns, row))
            .collect::<Result<Vec<_>, _>>()?;
        let new_len = self
            .physical_rows
            .checked_add(n)
            .ok_or(MemTableError::PositionExhausted)?;
        u32::try_from(new_len).map_err(|_| MemTableError::PositionExhausted)?;
        let batch_index =
            u32::try_from(self.batches.len()).map_err(|_| MemTableError::PositionExhausted)?;
        visibility.extend_source(self.source, new_len)?;
        if !normalized {
            self.json_normalized = false;
        }
        for (row, pk) in pks.into_iter().enumerate() {
            let seq = decoded.seqs[row];
            let global_row = self.physical_rows + row;
            let old_seq = visibility.latest_data(&pk).map(|entry| entry.seq);
            let deleted_seq = visibility.latest_delete(&pk);
            // 同号的本地删除先到时必须拦截；已提交 delta 同号仍按跨源严格大于放行。
            let locally_deleted_at_same_seq = self
                .tombstones
                .get(&pk)
                .is_some_and(|tombstone| tombstone.seq >= seq);
            if old_seq.is_some_and(|old| old >= seq)
                || deleted_seq.is_some_and(|deleted| deleted > seq)
                || locally_deleted_at_same_seq
            {
                continue;
            }
            let position = if let Some(old) = self.active.get(&pk) {
                old.position
            } else {
                let position = self.next_position;
                self.next_position = self
                    .next_position
                    .checked_add(1)
                    .ok_or(MemTableError::PositionExhausted)?;
                position
            };
            if self.tombstones.remove(&pk).is_some() {
                self.retained_bytes = self.retained_bytes.saturating_sub(tombstone_bytes(&pk));
            }
            let partition = partitions[if partitions.len() == 1 { 0 } else { row }];
            visibility.apply_partition_row(pk.clone(), seq, self.source, global_row, partition)?;
            self.max_seq = self.max_seq.max(seq);
            self.active.insert(
                pk,
                Entry {
                    seq,
                    position,
                    partition,
                    batch: batch_index,
                    row: row as u32,
                    global_row: global_row as u32,
                },
            );
        }
        self.physical_rows = new_len;
        self.batches.push(Arc::new(decoded));
        let merged_tail = self.merge_tail(schema)?;
        let batch = Arc::clone(
            self.batches
                .last()
                .ok_or(MemTableError::PositionExhausted)?,
        );
        Ok(AppliedBatch { batch, merged_tail })
    }

    fn merge_tail(&mut self, schema: &CollectionSchema) -> Result<usize, MemTableError> {
        let limit = crate::collection::tail_merge_limit(schema);
        let mut merged_tail = 0_usize;
        while self.batches.len() >= 2 {
            let right = self.batches.len() - 1;
            let left = right - 1;
            let a = self.batches[left].seqs.len();
            let b = self.batches[right].seqs.len();
            if !mergeable(a, b, limit) {
                break;
            }
            let total = a.checked_add(b).ok_or(MemTableError::PositionExhausted)?;
            u32::try_from(total).map_err(|_| MemTableError::PositionExhausted)?;
            let mut merged = (*self.batches[left]).clone();
            merged.seqs.extend_from_slice(&self.batches[right].seqs);
            for (dst, src) in merged.columns.iter_mut().zip(&self.batches[right].columns) {
                dst.append_column(src);
            }
            if let (Some(dst), Some(src)) = (&mut merged.meta, &self.batches[right].meta) {
                dst.extend_from_slice(src);
            }
            // 所有可能失败的主键提取先完成，随后才修改引用，避免留下半合并状态；
            // 仅扫描右块对应区间 `a..total`（左块引用本就位于 `left`，不需重映射）。
            let pks = (a..merged.seqs.len())
                .map(|row| primary_key(schema, &merged.columns, row))
                .collect::<Result<Vec<_>, _>>()?;
            let left_u32 = left as u32;
            let right_u32 = right as u32;
            let a_u32 = a as u32;
            for pk in pks {
                if let Some(entry) = self.active.get_mut(&pk)
                    && entry.batch == right_u32
                {
                    entry.batch = left_u32;
                    entry.row += a_u32;
                }
            }
            self.batches.pop();
            self.batches[left] = Arc::new(merged);
            merged_tail += 1;
        }
        Ok(merged_tail)
    }

    pub fn apply_delete(
        &mut self,
        pks: &[Pk],
        seq: u64,
        visibility: &mut Visibility,
    ) -> Result<(), MemTableError> {
        self.apply_partition_delete(pks, seq, None, visibility)
    }

    pub fn apply_partition_delete(
        &mut self,
        pks: &[Pk],
        seq: u64,
        target: Option<u32>,
        visibility: &mut Visibility,
    ) -> Result<(), MemTableError> {
        if pks.is_empty() {
            return Ok(());
        }
        visibility.check_active_source(self.source)?;
        if !visibility.is_partitioned()
            && let Some(part) = target.filter(|part| *part != 0)
        {
            return Err(
                crate::storage::visibility::VisibilityError::PartitionModeRequired(part).into(),
            );
        }
        self.next_tombstone_position
            .checked_add(u64::try_from(pks.len()).map_err(|_| MemTableError::PositionExhausted)?)
            .ok_or(MemTableError::PositionExhausted)?;
        for pk in pks {
            if self.active.get(pk).is_some_and(|entry| entry.seq >= seq)
                || self
                    .tombstones
                    .get(pk)
                    .is_some_and(|tombstone| tombstone.seq >= seq)
            {
                continue;
            }
            let position = if let Some(old) = self.tombstones.get(pk) {
                old.position
            } else {
                let position = self.next_tombstone_position;
                self.next_tombstone_position = self
                    .next_tombstone_position
                    .checked_add(1)
                    .ok_or(MemTableError::PositionExhausted)?;
                position
            };
            self.active.remove(pk);
            visibility.apply_local_delete(self.source, pk.clone(), seq)?;
            self.max_seq = self.max_seq.max(seq);
            if self
                .tombstones
                .insert(
                    pk.clone(),
                    Tombstone {
                        seq,
                        position,
                        target,
                    },
                )
                .is_none()
            {
                self.retained_bytes += tombstone_bytes(pk);
            }
        }
        Ok(())
    }

    /// 冻结时按 Python dict 的位次输出；冻结后发生的新覆盖只会改变发布时的位图。
    fn materialize_with(
        &self,
        schema: &CollectionSchema,
        live_at_freeze: &VisibilitySnapshot,
    ) -> Result<Materialized, MemTableError> {
        if self.active.values().any(|entry| entry.partition != 0)
            || self
                .tombstones
                .values()
                .any(|entry| entry.target.is_some_and(|part| part != 0))
        {
            return Err(MemTableError::Column(
                "non-default partitions require partition materialization".into(),
            ));
        }
        let mut active: Vec<_> = self.active.values().collect();
        active.sort_by_key(|entry| entry.position);
        let mut columns: Vec<ColumnData> = schema.fields.iter().map(ColumnData::empty).collect();
        let mut seqs = Vec::new();
        let mut meta: Option<Vec<Map<String, Value>>> = schema.enable_dynamic_field.then(Vec::new);
        let mut mapping = vec![None; self.physical_rows];
        for entry in active {
            let global_row = entry.global_row as usize;
            match live_at_freeze.is_live(self.source, global_row) {
                Some(false) => continue,
                Some(true) => {}
                None => {
                    return Err(MemTableError::MissingFrozenRow {
                        source_id: self.source,
                        row: global_row,
                    });
                }
            }
            let batch = &self.batches[entry.batch as usize];
            let row = entry.row as usize;
            let new_row = seqs.len();
            seqs.push(entry.seq);
            mapping[global_row] = Some(new_row);
            for (dst, src) in columns.iter_mut().zip(&batch.columns) {
                dst.push_row(src, row);
            }
            if let Some(meta) = &mut meta {
                let value = batch
                    .meta
                    .as_ref()
                    .and_then(|all| all.get(row))
                    .ok_or(MemTableError::Meta)?;
                meta.push(value.clone());
            }
        }
        let data = if seqs.is_empty() {
            None
        } else {
            Some(arrow_data::data_batch(
                schema,
                &seqs,
                &columns,
                meta.as_deref(),
            )?)
        };
        let mut tombstones: Vec<_> = self.tombstones.iter().collect();
        tombstones.sort_by_key(|(_, tombstone)| (tombstone.target.is_none(), tombstone.position));
        let delta = if tombstones.is_empty() {
            None
        } else {
            let pks = tombstones
                .iter()
                .map(|(pk, _)| (*pk).clone())
                .collect::<Vec<_>>();
            let seqs = tombstones
                .iter()
                .map(|(_, tombstone)| tombstone.seq)
                .collect::<Vec<_>>();
            Some(arrow_data::delta_batch(schema, &pks, &seqs)?)
        };
        Ok(Materialized {
            data,
            delta,
            mapping,
        })
    }

    fn materialize_partitions(
        &self,
        schema: &CollectionSchema,
        live: &VisibilitySnapshot,
        known: &[u32],
    ) -> Result<MaterializedPartitions, MemTableError> {
        if !known.contains(&0)
            || known
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != known.len()
        {
            return Err(MemTableError::Column("invalid frozen partition set".into()));
        }
        let mut groups = std::collections::BTreeMap::<u32, Vec<&Entry>>::new();
        for entry in self.active.values() {
            let global_row = entry.global_row as usize;
            match live.is_live(self.source, global_row) {
                Some(true) => groups.entry(entry.partition).or_default().push(entry),
                Some(false) => {}
                None => {
                    return Err(MemTableError::MissingFrozenRow {
                        source_id: self.source,
                        row: global_row,
                    });
                }
            }
        }
        let mut mapping = vec![None; self.physical_rows];
        let mut batches = std::collections::BTreeMap::new();
        for (partition, mut entries) in groups {
            if !known.contains(&partition) {
                return Err(MemTableError::Column("unknown frozen partition".into()));
            }
            entries.sort_by_key(|entry| entry.position);
            let mut columns: Vec<_> = schema.fields.iter().map(ColumnData::empty).collect();
            let mut seqs = Vec::with_capacity(entries.len());
            let mut metas = schema.enable_dynamic_field.then(Vec::new);
            for entry in entries {
                let batch = &self.batches[entry.batch as usize];
                let row = entry.row as usize;
                let target = seqs.len();
                seqs.push(entry.seq);
                mapping[entry.global_row as usize] = Some((partition, target));
                for (dst, src) in columns.iter_mut().zip(&batch.columns) {
                    dst.push_row(src, row);
                }
                if let Some(metas) = &mut metas {
                    metas.push(
                        batch
                            .meta
                            .as_ref()
                            .and_then(|values| values.get(row))
                            .ok_or(MemTableError::Meta)?
                            .clone(),
                    );
                }
            }
            batches.insert(
                partition,
                PartitionBatch {
                    data: Some(arrow_data::data_batch(
                        schema,
                        &seqs,
                        &columns,
                        metas.as_deref(),
                    )?),
                    delta: None,
                },
            );
        }
        let mut all = Vec::new();
        let mut explicit = std::collections::BTreeMap::<u32, Vec<(&Pk, &Tombstone)>>::new();
        for (pk, entry) in &self.tombstones {
            if let Some(partition) = entry.target {
                if !known.contains(&partition) {
                    return Err(MemTableError::Column("unknown delete partition".into()));
                }
                explicit.entry(partition).or_default().push((pk, entry));
            } else {
                all.push((pk, entry));
            }
        }
        all.sort_by_key(|(_, entry)| entry.position);
        // 3.x 先输出显式目标，再追加 _all；不能按全局 tombstone 位次混排两组。
        for &partition in known {
            let mut entries = explicit.remove(&partition).unwrap_or_default();
            entries.sort_by_key(|(_, entry)| entry.position);
            entries.extend(all.iter().copied());
            if entries.is_empty() {
                continue;
            }
            let pks: Vec<_> = entries.iter().map(|(pk, _)| (*pk).clone()).collect();
            let seqs: Vec<_> = entries.iter().map(|(_, entry)| entry.seq).collect();
            let delta = arrow_data::delta_batch(schema, &pks, &seqs)?;
            batches
                .entry(partition)
                .or_insert(PartitionBatch {
                    data: None,
                    delta: None,
                })
                .delta = Some(delta);
        }
        Ok(MaterializedPartitions { batches, mapping })
    }
}

/// 大小相近的尾块逐级拼接，单次复制的向量不超过计算行块。
pub(crate) fn mergeable(left: usize, right: usize, limit: usize) -> bool {
    left > 0
        && right > 0
        && left.abs_diff(right) <= left.min(right)
        && left.checked_add(right).is_some_and(|sum| sum <= limit)
}

fn primary_key(
    schema: &CollectionSchema,
    columns: &[ColumnData],
    row: usize,
) -> Result<Pk, MemTableError> {
    let pos = schema
        .primary_position()
        .ok_or(MemTableError::PrimaryKey { row })?;
    match columns.get(pos).ok_or(MemTableError::PrimaryKey { row })? {
        ColumnData::Int64(values) => values
            .get(row)
            .copied()
            .map(Pk::Int64)
            .ok_or(MemTableError::PrimaryKey { row }),
        ColumnData::VarChar(values) => values
            .get(row)
            .cloned()
            .map(Pk::VarChar)
            .ok_or(MemTableError::PrimaryKey { row }),
        _ => Err(MemTableError::PrimaryKey { row }),
    }
}

fn validate_decoded(schema: &CollectionSchema, decoded: &DecodedData) -> Result<(), MemTableError> {
    if decoded.columns.len() != schema.fields.len() {
        return Err(MemTableError::Column("field count".to_owned()));
    }
    let n = decoded.seqs.len();
    for (field, column) in schema.fields.iter().zip(&decoded.columns) {
        if let Some(validity) = column.validity()
            && (!field.nullable
                || validity.len() != n
                || matches!(column.values(), ColumnData::Nullable { .. }))
        {
            return Err(MemTableError::Column(field.name.clone()));
        }
        let matches_type = matches!(
            (field.data_type, column.values()),
            (DataType::Bool, ColumnData::Bool(_))
                | (DataType::Int8, ColumnData::Int8(_))
                | (DataType::Int16, ColumnData::Int16(_))
                | (DataType::Int32, ColumnData::Int32(_))
                | (
                    DataType::Int64 | DataType::Timestamptz,
                    ColumnData::Int64(_)
                )
                | (DataType::Float, ColumnData::Float(_))
                | (DataType::Double, ColumnData::Double(_))
                | (
                    DataType::VarChar | DataType::Geometry,
                    ColumnData::VarChar(_)
                )
                | (DataType::Json, ColumnData::Json(_))
                | (DataType::Array, ColumnData::Array(_))
                | (DataType::FloatVector, ColumnData::FloatVector { .. })
                | (
                    DataType::SparseFloatVector,
                    ColumnData::SparseFloatVector(_)
                )
        );
        if !matches_type || column.len() != n {
            return Err(MemTableError::Column(field.name.clone()));
        }
        if let ColumnData::Array(array) = column.values()
            && !field
                .element_type
                .is_some_and(|element| array.valid(element))
        {
            return Err(MemTableError::Column(field.name.clone()));
        }
        if let ColumnData::FloatVector { dim, .. } = column.values()
            && field.dim != i64::try_from(*dim).ok()
        {
            return Err(MemTableError::Column(field.name.clone()));
        }
    }
    if schema.enable_dynamic_field != decoded.meta.is_some()
        || decoded.meta.as_ref().is_some_and(|meta| meta.len() != n)
    {
        return Err(MemTableError::Meta);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::schema::{DataType, FieldSchema};

    use super::*;

    #[test]
    fn failed_key_extraction_during_merge_does_not_remap_any_entry() {
        let schema = schema();
        let mut visibility = Visibility::default();
        visibility.add_source(SourceId(1), 0).unwrap();
        let mut mem = MemTable::new(SourceId(1));
        mem.apply_data(&schema, data(&[1], &[1]), &mut visibility)
            .unwrap();
        // 跳过入口校验构造损坏尾块，验证后段提取错误不会留下先改过的引用。
        let mut malformed = data(&[2], &[2, 3]);
        malformed.columns[1] = ColumnData::FloatVector {
            dim: 2,
            values: vec![1.0, 0.0, 1.0, 0.0].into(),
        };
        mem.batches.push(Arc::new(malformed));
        mem.active.insert(
            Pk::Int64(2),
            Entry {
                partition: 0,
                batch: 1,
                row: 0,
                global_row: 1,
                seq: 2,
                position: 1,
            },
        );
        let before = mem.batches.clone();
        assert!(matches!(
            mem.merge_tail(&schema),
            Err(MemTableError::PrimaryKey { row: 2 })
        ));
        assert_eq!(
            (
                mem.active.get(&Pk::Int64(2)).unwrap().batch,
                mem.active.get(&Pk::Int64(2)).unwrap().row
            ),
            (1, 0)
        );
        assert_eq!(mem.batches.len(), before.len());
        for (a, b) in mem.batches.iter().zip(before) {
            assert!(Arc::ptr_eq(a, &b));
        }
    }

    fn schema() -> CollectionSchema {
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut vector = FieldSchema::new("vector", DataType::FloatVector);
        vector.dim = Some(2);
        CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, vector],
            enable_dynamic_field: false,
            properties: Vec::new(),
        }
    }

    fn data(ids: &[i64], seqs: &[u64]) -> DecodedData {
        DecodedData {
            seqs: seqs.to_vec(),
            columns: vec![
                ColumnData::Int64(ids.to_vec()),
                ColumnData::FloatVector {
                    dim: 2,
                    values: [1.0, 2.0].repeat(ids.len()).into(),
                },
            ],
            meta: None,
        }
    }

    #[test]
    fn tail_merge_keeps_physical_rows_and_remaps_entries_without_mutating_old_batches() {
        let schema = schema();
        let mut vis = Visibility::default();
        vis.add_source(SourceId(1), 0).unwrap();
        let mut mem = MemTable::new(SourceId(1));
        mem.apply_data(&schema, data(&[1], &[1]), &mut vis).unwrap();
        let old = mem.batches[0].clone();
        for seq in 2..=1024 {
            mem.apply_data(&schema, data(&[1], &[seq]), &mut vis)
                .unwrap();
        }
        assert_eq!(old.seqs, [1]);
        // 合同允许大小相近而非严格等长的拼接，不承诺最终只剩一个块。
        assert!(mem.batches.len() <= 11);
        assert_eq!(
            mem.batches
                .iter()
                .map(|batch| batch.seqs.len())
                .sum::<usize>(),
            1024
        );
        assert_eq!(mem.physical_rows(), 1024);
        assert_eq!(mem.active.get(&Pk::Int64(1)).unwrap().global_row, 1023);
        let entry = *mem.active.get(&Pk::Int64(1)).unwrap();
        assert_eq!(
            mem.batches[entry.batch as usize].seqs[entry.row as usize],
            1024
        );
        let materialized = mem.freeze(&vis).materialize(&schema).unwrap();
        assert_eq!(materialized.mapping.len(), 1024);
        assert!(materialized.mapping[..1023].iter().all(Option::is_none));
        assert_eq!(materialized.mapping[1023], Some(0));
        assert_eq!(
            arrow_data::decode_data_batch(&schema, materialized.data.as_ref().unwrap())
                .unwrap()
                .seqs,
            [1024]
        );
    }

    #[test]
    fn overwrite_keeps_position_and_reinsert_moves_to_end() {
        let schema = schema();
        let mut vis = Visibility::default();
        vis.add_source(SourceId(1), 0).unwrap();
        let mut mem = MemTable::new(SourceId(1));
        mem.apply_data(&schema, data(&[1, 2, 3], &[1, 2, 3]), &mut vis)
            .unwrap();
        mem.apply_data(&schema, data(&[1], &[4]), &mut vis).unwrap();
        mem.apply_delete(&[Pk::Int64(2)], 5, &mut vis).unwrap();
        mem.apply_data(&schema, data(&[2], &[6]), &mut vis).unwrap();
        assert_eq!(mem.size(), 3);
        let materialized = mem.freeze(&vis).materialize(&schema).unwrap();
        let data = materialized.data.unwrap();
        let decoded = arrow_data::decode_data_batch(&schema, &data).unwrap();
        assert_eq!(decoded.columns[0], ColumnData::Int64(vec![1, 3, 2]));
        assert_eq!(decoded.seqs, [4, 3, 6]);
        assert!(materialized.delta.is_none());
    }

    #[test]
    fn delete_nonexistent_counts_tombstone_but_empty_delete_does_not() {
        let schema = schema();
        let mut vis = Visibility::default();
        vis.add_source(SourceId(1), 0).unwrap();
        let mut mem = MemTable::new(SourceId(1));
        mem.apply_delete(&[], 1, &mut vis).unwrap();
        assert_eq!(mem.size(), 0);
        mem.apply_delete(&[Pk::Int64(99)], 2, &mut vis).unwrap();
        assert_eq!(mem.size(), 1);
        let mat = mem.freeze(&vis).materialize(&schema).unwrap();
        let delta = mat.delta.unwrap();
        let decoded = arrow_data::decode_delta_batch(&schema, &delta).unwrap();
        assert_eq!(decoded.pks, [Pk::Int64(99)]);
        assert_eq!(decoded.seqs, [2]);
    }

    #[test]
    fn missing_freeze_source_is_an_error_not_an_empty_file() {
        let schema = schema();
        let mut vis = Visibility::default();
        vis.add_source(SourceId(1), 0).unwrap();
        let mut mem = MemTable::new(SourceId(1));
        mem.apply_data(&schema, data(&[1], &[1]), &mut vis).unwrap();
        let wrong = Visibility::default();
        assert!(matches!(
            mem.freeze(&wrong).materialize(&schema),
            Err(MemTableError::MissingFrozenRow {
                source_id: SourceId(1),
                row: 0
            })
        ));
    }

    #[test]
    fn equal_seq_in_one_memtable_preserves_first_operation() {
        let schema = schema();
        for delete_first in [false, true] {
            let mut visibility = Visibility::default();
            visibility.add_source(SourceId(1), 0).unwrap();
            let mut memtable = MemTable::new(SourceId(1));
            if delete_first {
                memtable
                    .apply_delete(&[Pk::Int64(1)], 7, &mut visibility)
                    .unwrap();
            }
            memtable
                .apply_data(&schema, data(&[1], &[7]), &mut visibility)
                .unwrap();
            if !delete_first {
                memtable
                    .apply_delete(&[Pk::Int64(1)], 7, &mut visibility)
                    .unwrap();
            }
            assert_eq!(visibility.live_count(), usize::from(!delete_first));
            assert_eq!(memtable.size(), 1);
        }
    }

    #[test]
    fn committed_delta_at_equal_seq_does_not_hide_replayed_data() {
        let schema = schema();
        let mut visibility = Visibility::default();
        visibility.add_source(SourceId(1), 0).unwrap();
        visibility.apply_delete(Pk::Int64(1), 7).unwrap();
        let mut memtable = MemTable::new(SourceId(1));
        memtable
            .apply_data(&schema, data(&[1], &[7]), &mut visibility)
            .unwrap();
        assert_eq!(visibility.live_count(), 1);
    }

    #[test]
    fn normalized_flag_is_sticky_false_after_unnormalized_write() {
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, FieldSchema::new("j", DataType::Json)],
            enable_dynamic_field: false,
            properties: Vec::new(),
        };
        let mut vis = Visibility::default();
        vis.add_source(SourceId(1), 0).unwrap();
        let mut mem = MemTable::new(SourceId(1));
        assert!(mem.json_normalized());

        let cols = vec![
            ColumnData::Int64(vec![1]),
            ColumnData::Json(vec![br#"{"b": 1, "a": 2}"#.to_vec()]),
        ];
        let norm = arrow_data::normalize_data_json(&schema, cols)
            .unwrap()
            .into_decoded(vec![1], None);
        let applied = mem
            .apply_normalized_partition_data(&schema, norm, &mut vis, &[0])
            .unwrap();
        assert_eq!(applied.merged_tail, 0);
        assert!(mem.json_normalized());

        // 公开非规范化写入入口使标志粘性置 false。
        mem.apply_data(
            &schema,
            DecodedData {
                seqs: vec![2],
                columns: vec![
                    ColumnData::Int64(vec![2]),
                    ColumnData::Json(vec![br#"{"c":   3}"#.to_vec()]),
                ],
                meta: None,
            },
            &mut vis,
        )
        .unwrap();
        assert!(!mem.json_normalized());

        // 后续再次经规范化入口写入，绝不能翻回 true。
        let cols3 = vec![
            ColumnData::Int64(vec![3]),
            ColumnData::Json(vec![br#"{"d": 4}"#.to_vec()]),
        ];
        let norm3 = arrow_data::normalize_data_json(&schema, cols3)
            .unwrap()
            .into_decoded(vec![3], None);
        mem.apply_normalized_partition_data(&schema, norm3, &mut vis, &[0])
            .unwrap();
        assert!(!mem.json_normalized());
        let frozen = mem.freeze(&vis);
        assert!(!frozen.json_normalized());
    }

    #[test]
    fn merge_tail_remaps_only_right_entries_with_cross_and_in_batch_overwrites() {
        let schema = schema();
        let mut vis = Visibility::default();
        vis.add_source(SourceId(1), 0).unwrap();
        let mut mem = MemTable::new(SourceId(1));
        mem.apply_data(&schema, data(&[1, 2], &[1, 2]), &mut vis)
            .unwrap();
        // 右块同时覆盖左块键 2、同批重复键 2 并追加新键 3，触发尾合并。
        mem.apply_data(&schema, data(&[2, 3, 2], &[3, 4, 5]), &mut vis)
            .unwrap();
        assert_eq!(mem.batches.len(), 1);
        let e1 = mem.active.get(&Pk::Int64(1)).unwrap();
        let e2 = mem.active.get(&Pk::Int64(2)).unwrap();
        let e3 = mem.active.get(&Pk::Int64(3)).unwrap();
        assert_eq!((e1.batch, e1.row, e1.seq), (0, 0, 1));
        assert_eq!((e2.batch, e2.row, e2.seq), (0, 4, 5));
        assert_eq!((e3.batch, e3.row, e3.seq), (0, 3, 4));
        let mat = mem.freeze(&vis).materialize(&schema).unwrap();
        let decoded = arrow_data::decode_data_batch(&schema, mat.data.as_ref().unwrap()).unwrap();
        assert_eq!(decoded.columns[0], ColumnData::Int64(vec![1, 2, 3]));
        assert_eq!(decoded.seqs, [1, 5, 4]);
    }
}
