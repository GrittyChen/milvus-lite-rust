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

/// 轻量 flush 规划中的单条存活数据行引用（16 字节/行，替代整代列数据物化，0051）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlannedRow {
    pub(crate) batch: u32,
    pub(crate) row: u32,
    pub(crate) seq: u64,
}

#[derive(Debug)]
pub(crate) struct PlannedPartition {
    pub(crate) entries: Vec<PlannedRow>,
    pub(crate) data_range: Option<(u64, u64)>,
    pub(crate) tombstones: Vec<(Pk, u64)>,
    pub(crate) delta_range: Option<(u64, u64)>,
}

#[derive(Debug)]
pub(crate) struct FlushPlan {
    pub(crate) partition: PlannedPartition,
    pub(crate) mapping: Vec<Option<usize>>,
}

#[derive(Debug)]
pub(crate) struct PartitionFlushPlan {
    pub(crate) partitions: std::collections::BTreeMap<u32, PlannedPartition>,
    pub(crate) mapping: Vec<Option<(u32, usize)>>,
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
    pub(crate) fn delete_entries(&self) -> impl Iterator<Item = (&Pk, u64)> + Clone {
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

    pub(crate) fn plan(&self, schema: &CollectionSchema) -> Result<FlushPlan, MemTableError> {
        self.memtable.plan_with(schema, &self.live_at_freeze)
    }

    pub(crate) fn plan_partitions(
        &self,
        schema: &CollectionSchema,
        known: &[u32],
    ) -> Result<PartitionFlushPlan, MemTableError> {
        self.memtable
            .plan_partitions_with(schema, &self.live_at_freeze, known)
    }

    /// 抽取单一片存活行并编码为 data `RecordBatch`，供流式 `SegmentWriter` 写盘后立即释放（0051）。
    pub(crate) fn encode_data_slice(
        &self,
        schema: &CollectionSchema,
        entries: &[PlannedRow],
    ) -> Result<RecordBatch, MemTableError> {
        let mut columns: Vec<ColumnData> = schema
            .fields
            .iter()
            .map(|field| {
                if field.data_type == DataType::FloatVector {
                    let dim = field.dim.and_then(|d| usize::try_from(d).ok()).unwrap_or(0);
                    ColumnData::FloatVector {
                        dim,
                        values: Vec::with_capacity(dim.saturating_mul(entries.len())).into(),
                    }
                } else {
                    ColumnData::with_capacity(field, entries.len())
                }
            })
            .collect();
        let mut seqs = Vec::with_capacity(entries.len());
        let mut meta = schema
            .enable_dynamic_field
            .then(|| Vec::with_capacity(entries.len()));
        for entry in entries {
            let batch = &self.memtable.batches[entry.batch as usize];
            let row = entry.row as usize;
            seqs.push(entry.seq);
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
        Ok(arrow_data::data_batch_for_flush(
            schema,
            &seqs,
            &columns,
            meta.as_deref(),
            self.memtable.json_normalized,
        )?)
    }

    /// 抽取单一片删除记录并编码为 delta `RecordBatch`（0051）。
    pub(crate) fn encode_delta_slice(
        schema: &CollectionSchema,
        tombstones: &[(Pk, u64)],
    ) -> Result<RecordBatch, MemTableError> {
        let pks: Vec<Pk> = tombstones.iter().map(|(pk, _)| pk.clone()).collect();
        let seqs: Vec<u64> = tombstones.iter().map(|(_, seq)| *seq).collect();
        Ok(arrow_data::delta_batch(schema, &pks, &seqs)?)
    }

    /// 直接从冻结批次按 [`crate::collection::CHUNK_ROWS`] 构造已提交块，跳过整代 Arrow 编解码往返（0051）。
    /// 同源稠密向量由 `SourceVectors::reserve` 一次精确预留并连续存放（0047 第 1b 步）。
    pub(crate) fn build_pieces(
        &self,
        schema: &CollectionSchema,
        entries: &[PlannedRow],
    ) -> Result<Vec<crate::collection::Piece>, MemTableError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let chunk_rows = crate::collection::CHUNK_ROWS;
        let mut sink = arrow_data::SourceVectors::reserve(schema, entries.len())?;
        let mut vector_count = 0_usize;
        let slots: Vec<Option<usize>> = schema
            .fields
            .iter()
            .map(|field| {
                (field.data_type == DataType::FloatVector).then(|| {
                    let slot = vector_count;
                    vector_count += 1;
                    slot
                })
            })
            .collect();
        let canonicalize_json = !self.memtable.json_normalized;
        let mut parts = Vec::with_capacity(entries.len().div_ceil(chunk_rows));
        for slice in entries.chunks(chunk_rows) {
            let mut columns: Vec<ColumnData> = schema
                .fields
                .iter()
                .map(|field| ColumnData::with_capacity(field, slice.len()))
                .collect();
            let mut seqs = Vec::with_capacity(slice.len());
            let mut meta = schema
                .enable_dynamic_field
                .then(|| Vec::with_capacity(slice.len()));
            let mut valid = vec![Vec::with_capacity(slice.len()); vector_count];
            for entry in slice {
                let batch = &self.memtable.batches[entry.batch as usize];
                let row = entry.row as usize;
                seqs.push(entry.seq);
                for (((dst, field), src), slot) in columns
                    .iter_mut()
                    .zip(&schema.fields)
                    .zip(&batch.columns)
                    .zip(&slots)
                {
                    if let Some(k) = *slot {
                        let ColumnData::FloatVector { dim, values } = src.values() else {
                            return Err(MemTableError::Column(field.name.clone()));
                        };
                        let is_valid = !src.is_null(row);
                        if is_valid {
                            let vec_slice = values
                                .get(row * dim..(row + 1) * dim)
                                .ok_or_else(|| MemTableError::Column(field.name.clone()))?;
                            sink.field(k).extend_from_slice(vec_slice);
                        } else {
                            // 0038：nullable 向量空行在同源连续缓冲区中必须填零。
                            let dst_vec = sink.field(k);
                            dst_vec.resize(dst_vec.len() + *dim, 0.0);
                        }
                        valid[k].push(is_valid);
                    } else {
                        dst.push_row_canonical(field, src, row, canonicalize_json)?;
                    }
                }
                if let Some(meta) = &mut meta {
                    let map = batch
                        .meta
                        .as_ref()
                        .and_then(|all| all.get(row))
                        .ok_or(MemTableError::Meta)?;
                    meta.push(arrow_data::canonicalize_meta_map(map)?);
                }
            }
            for ((column, field), slot) in columns.iter_mut().zip(&schema.fields).zip(&slots) {
                if let Some(k) = *slot {
                    *column = ColumnData::empty(field).with_validity(&valid[k]);
                } else if let ColumnData::Array(array) = column.values_mut() {
                    // PyArrow 15/25 Parquet compliant nested type 子字段名，与 decode_batch (!has_partition) 对齐（0015 / 0051）。
                    array.element_name = "element".into();
                }
            }
            parts.push(DecodedData {
                seqs,
                columns,
                meta,
            });
        }
        let norms = sink.freeze(None, parts.iter_mut())?;
        Ok(parts
            .into_iter()
            .zip(norms)
            .map(|(data, norms)| crate::collection::Piece { data, norms })
            .collect())
    }
}

impl MemTable {
    pub(crate) fn delete_entries(&self) -> impl Iterator<Item = (&Pk, u64)> + Clone {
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

    fn validate_planned_data(
        &self,
        schema: &CollectionSchema,
        entries: &[PlannedRow],
    ) -> Result<(), MemTableError> {
        if entries.is_empty() {
            return Ok(());
        }
        arrow_data::data_schema(schema)?;
        let json_fields: Vec<(usize, &str)> = if self.json_normalized {
            Vec::new()
        } else {
            schema
                .fields
                .iter()
                .enumerate()
                .filter(|(_, field)| field.data_type == DataType::Json)
                .map(|(index, field)| (index, field.name.as_str()))
                .collect()
        };
        if !schema.enable_dynamic_field && json_fields.is_empty() {
            return Ok(());
        }
        for entry in entries {
            let batch = &self.batches[entry.batch as usize];
            let row = entry.row as usize;
            if schema.enable_dynamic_field {
                let map = batch
                    .meta
                    .as_ref()
                    .and_then(|all| all.get(row))
                    .ok_or(MemTableError::Meta)?;
                arrow_data::validate_meta_map(map)?;
            }
            for &(col_idx, name) in &json_fields {
                let ColumnData::Json(values) = batch
                    .columns
                    .get(col_idx)
                    .ok_or_else(|| MemTableError::Column(name.to_owned()))?
                    .values()
                else {
                    return Err(MemTableError::Column(name.to_owned()));
                };
                let raw = values
                    .get(row)
                    .ok_or_else(|| MemTableError::Column(name.to_owned()))?;
                // 含被 validity 掩码遮住的空行：与 arrow_data::json_array 同口径校验（0051）。
                arrow_data::validate_json_bytes(name, raw)?;
            }
        }
        Ok(())
    }

    fn validate_planned_delta<'a>(
        schema: &CollectionSchema,
        pks: impl IntoIterator<Item = &'a Pk>,
    ) -> Result<(), MemTableError> {
        let mut iter = pks.into_iter().peekable();
        if iter.peek().is_none() {
            return Ok(());
        }
        arrow_data::delta_schema(schema)?;
        let pk_pos = schema
            .primary_position()
            .ok_or(arrow_data::ArrowDataError::ColumnCount)?;
        let pk_field = &schema.fields[pk_pos];
        for pk in iter {
            let matches = matches!(
                (pk_field.data_type, pk),
                (DataType::Int64, Pk::Int64(_)) | (DataType::VarChar, Pk::VarChar(_))
            );
            if !matches {
                return Err(arrow_data::ArrowDataError::TypeMismatch {
                    name: pk_field.name.clone(),
                }
                .into());
            }
        }
        Ok(())
    }

    /// 轻量规划单分区 flush 并在任何破坏性副作用前完成全部确定性校验（0051）。
    fn plan_with(
        &self,
        schema: &CollectionSchema,
        live_at_freeze: &VisibilitySnapshot,
    ) -> Result<FlushPlan, MemTableError> {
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
        let mut entries = Vec::with_capacity(active.len());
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
            let new_row = entries.len();
            mapping[global_row] = Some(new_row);
            entries.push(PlannedRow {
                batch: entry.batch,
                row: entry.row,
                seq: entry.seq,
            });
        }
        self.validate_planned_data(schema, &entries)?;
        Self::validate_planned_delta(schema, self.tombstones.keys())?;
        let mut tombstones: Vec<_> = self.tombstones.iter().collect();
        tombstones.sort_by_key(|(_, tombstone)| (tombstone.target.is_none(), tombstone.position));
        let tombstones: Vec<(Pk, u64)> = tombstones
            .into_iter()
            .map(|(pk, tombstone)| (pk.clone(), tombstone.seq))
            .collect();
        // 覆盖写入继承旧 position 但带更大 seq，必须全量扫描求 (min, max)。
        let data_range = seq_min_max(entries.iter().map(|entry| entry.seq));
        let delta_range = seq_min_max(tombstones.iter().map(|(_, seq)| *seq));
        Ok(FlushPlan {
            partition: PlannedPartition {
                entries,
                data_range,
                tombstones,
                delta_range,
            },
            mapping,
        })
    }

    /// 轻量规划多分区分组 flush 并在任何破坏性副作用前完成全部确定性校验（0051）。
    fn plan_partitions_with(
        &self,
        schema: &CollectionSchema,
        live: &VisibilitySnapshot,
        known: &[u32],
    ) -> Result<PartitionFlushPlan, MemTableError> {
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
        let mut partitions = std::collections::BTreeMap::new();
        for (partition, mut group) in groups {
            if !known.contains(&partition) {
                return Err(MemTableError::Column("unknown frozen partition".into()));
            }
            group.sort_by_key(|entry| entry.position);
            let mut entries = Vec::with_capacity(group.len());
            for entry in group {
                let target = entries.len();
                mapping[entry.global_row as usize] = Some((partition, target));
                entries.push(PlannedRow {
                    batch: entry.batch,
                    row: entry.row,
                    seq: entry.seq,
                });
            }
            self.validate_planned_data(schema, &entries)?;
            let data_range = seq_min_max(entries.iter().map(|entry| entry.seq));
            partitions.insert(
                partition,
                PlannedPartition {
                    entries,
                    data_range,
                    tombstones: Vec::new(),
                    delta_range: None,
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
        Self::validate_planned_delta(schema, self.tombstones.keys())?;
        all.sort_by_key(|(_, entry)| entry.position);
        // 3.x 先输出显式目标，再追加 _all；不能按全局 tombstone 位次混排两组。
        for &partition in known {
            let mut entries = explicit.remove(&partition).unwrap_or_default();
            entries.sort_by_key(|(_, entry)| entry.position);
            entries.extend(all.iter().copied());
            if entries.is_empty() {
                continue;
            }
            let tombstones: Vec<(Pk, u64)> = entries
                .into_iter()
                .map(|(pk, entry)| (pk.clone(), entry.seq))
                .collect();
            let delta_range = seq_min_max(tombstones.iter().map(|(_, seq)| *seq));
            let planned = partitions.entry(partition).or_insert(PlannedPartition {
                entries: Vec::new(),
                data_range: None,
                tombstones: Vec::new(),
                delta_range: None,
            });
            planned.tombstones = tombstones;
            planned.delta_range = delta_range;
        }
        Ok(PartitionFlushPlan {
            partitions,
            mapping,
        })
    }
}

fn seq_min_max(seqs: impl Iterator<Item = u64>) -> Option<(u64, u64)> {
    let mut iter = seqs;
    let first = iter.next()?;
    let (mut min, mut max) = (first, first);
    for seq in iter {
        min = min.min(seq);
        max = max.max(seq);
    }
    Some((min, max))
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

    fn all_types_schema() -> CollectionSchema {
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let nullable = |name: &str, dt: DataType| FieldSchema {
            nullable: true,
            ..FieldSchema::new(name, dt)
        };
        let mut arr_i32 = nullable("arr_i32", DataType::Array);
        arr_i32.element_type = Some(DataType::Int32);
        let mut arr_str = nullable("arr_str", DataType::Array);
        arr_str.element_type = Some(DataType::VarChar);
        let mut v1 = FieldSchema::new("v1", DataType::FloatVector);
        v1.dim = Some(4);
        let mut v2 = nullable("v2", DataType::FloatVector);
        v2.dim = Some(3);
        CollectionSchema {
            functions: Vec::new(),
            fields: vec![
                pk,
                nullable("b", DataType::Bool),
                nullable("i8", DataType::Int8),
                nullable("i16", DataType::Int16),
                nullable("i32", DataType::Int32),
                nullable("i64", DataType::Int64),
                nullable("f32", DataType::Float),
                nullable("f64", DataType::Double),
                nullable("s", DataType::VarChar),
                nullable("ts", DataType::Timestamptz),
                nullable("geo", DataType::Geometry),
                nullable("j", DataType::Json),
                arr_i32,
                arr_str,
                v1,
                v2,
                nullable("sv", DataType::SparseFloatVector),
            ],
            enable_dynamic_field: true,
            properties: Vec::new(),
        }
    }

    fn build_all_types_batch(
        ids: &[i64],
        seqs: &[u64],
        all_valid: bool,
        all_null_nullable: bool,
        unnormalized_json: bool,
    ) -> DecodedData {
        use crate::data::{ArrayData, SparseData, Validity};

        let n = ids.len();
        let valid_at = |i: usize| -> bool {
            if all_valid {
                true
            } else if all_null_nullable {
                false
            } else {
                i % 3 != 1
            }
        };
        let mask: Vec<bool> = (0..n).map(valid_at).collect();
        let has_null = mask.iter().any(|&v| !v);
        let wrap = |col: ColumnData| {
            if has_null {
                col.with_validity(&mask)
            } else {
                col
            }
        };

        // 故意在被 validity 掩码遮住的空行放入非零脏槽，检验 build_pieces 规范零值填充。
        let b = wrap(ColumnData::Bool(
            (0..n)
                .map(|i| if valid_at(i) { i % 2 == 0 } else { true })
                .collect(),
        ));
        let i8c = wrap(ColumnData::Int8(
            (0..n)
                .map(|i| if valid_at(i) { (i % 100) as i8 } else { 77 })
                .collect(),
        ));
        let i16c = wrap(ColumnData::Int16(
            (0..n)
                .map(|i| if valid_at(i) { (i % 1000) as i16 } else { 777 })
                .collect(),
        ));
        let i32c = wrap(ColumnData::Int32(
            (0..n)
                .map(|i| if valid_at(i) { i as i32 } else { 7777 })
                .collect(),
        ));
        let i64c = wrap(ColumnData::Int64(
            (0..n)
                .map(|i| if valid_at(i) { ids[i] * 10 } else { 99999 })
                .collect(),
        ));
        let f32c = wrap(ColumnData::Float(
            (0..n)
                .map(|i| if valid_at(i) { (i as f32) * 0.25 } else { 42.5 })
                .collect(),
        ));
        let f64c = wrap(ColumnData::Double(
            (0..n)
                .map(|i| {
                    if valid_at(i) {
                        (i as f64) * 0.125
                    } else {
                        -99.25
                    }
                })
                .collect(),
        ));
        let s = wrap(ColumnData::VarChar(
            (0..n)
                .map(|i| {
                    if valid_at(i) {
                        format!("str_{}_{}", ids[i], i)
                    } else {
                        "DIRTY_STR".into()
                    }
                })
                .collect(),
        ));
        let ts = wrap(ColumnData::Int64(
            (0..n)
                .map(|i| {
                    if valid_at(i) {
                        1_700_000_000_000_000 + i as i64
                    } else {
                        12345
                    }
                })
                .collect(),
        ));
        let geo = wrap(ColumnData::VarChar(
            (0..n)
                .map(|i| {
                    if valid_at(i) {
                        format!("POINT ({} {})", i % 180, i % 90)
                    } else {
                        "POINT (9 9)".into()
                    }
                })
                .collect(),
        ));
        let j = wrap(ColumnData::Json(
            (0..n)
                .map(|i| {
                    if !valid_at(i) {
                        if unnormalized_json {
                            br#" { "dirty_masked" : 1E2 } "#.to_vec()
                        } else {
                            br#"{"dirty_masked": 100.0}"#.to_vec()
                        }
                    } else if unnormalized_json {
                        format!(r#" {{ "z" : 1E2 , "u" : "中文{i}" , "neg" : -0 }} "#).into_bytes()
                    } else {
                        format!(r#"{{"z": 100.0, "u": "中文{i}", "neg": 0}}"#).into_bytes()
                    }
                })
                .collect(),
        ));

        // ARRAY<Int32>：包含空父行、空数组、以及非空行内的空子元素（带脏值槽 555）。
        let mut a_offsets = Vec::with_capacity(n + 1);
        a_offsets.push(0);
        let mut a_vals = Vec::new();
        let mut a_elem_valid = Vec::new();
        for i in 0..n {
            if valid_at(i) {
                match i % 4 {
                    0 => {} // 空数组
                    1 | 3 => {
                        a_vals.push(i as i32);
                        a_elem_valid.push(true);
                        a_vals.push(555); // 空子元素的脏值槽
                        a_elem_valid.push(false);
                        a_vals.push(-(i as i32));
                        a_elem_valid.push(true);
                    }
                    _ => {
                        a_vals.push(i as i32 * 2);
                        a_elem_valid.push(true);
                    }
                }
            }
            a_offsets.push(a_vals.len());
        }
        let a_values = if a_elem_valid.iter().any(|&v| !v) {
            ColumnData::Int32(a_vals).with_validity(&a_elem_valid)
        } else {
            ColumnData::Int32(a_vals)
        };
        let arr_i32 = wrap(ColumnData::Array(ArrayData {
            element_type: DataType::Int32,
            element_name: "item".into(),
            offsets: a_offsets,
            values: Box::new(a_values),
        }));

        // ARRAY<VarChar>：含脏字符串槽的空子元素。
        let mut as_offsets = Vec::with_capacity(n + 1);
        as_offsets.push(0);
        let mut as_vals = Vec::new();
        let mut as_elem_valid = Vec::new();
        for i in 0..n {
            if valid_at(i) && i % 2 == 0 {
                as_vals.push(format!("e{i}"));
                as_elem_valid.push(true);
                as_vals.push("DIRTY_CHILD".into());
                as_elem_valid.push(false);
            }
            as_offsets.push(as_vals.len());
        }
        let as_values = if as_elem_valid.iter().any(|&v| !v) {
            ColumnData::VarChar(as_vals).with_validity(&as_elem_valid)
        } else {
            ColumnData::VarChar(as_vals)
        };
        let arr_str = wrap(ColumnData::Array(ArrayData {
            element_type: DataType::VarChar,
            element_name: "item".into(),
            offsets: as_offsets,
            values: Box::new(as_values),
        }));

        let v1_vals: Vec<f32> = (0..n)
            .flat_map(|i| {
                let base = (i % 97) as f32 * 0.1;
                [base + 1.0, base + 0.5, base + 0.25, 1.0]
            })
            .collect();
        let v1 = ColumnData::FloatVector {
            dim: 4,
            values: v1_vals.into(),
        };
        // nullable FloatVector：故意在空行写入非零脏向量 [9.0, 8.0, 7.0]，验证 0038 填零。
        let v2_vals: Vec<f32> = (0..n)
            .flat_map(|i| {
                if valid_at(i) {
                    [(i % 13) as f32 + 0.5, 1.0, -0.5]
                } else {
                    [9.0, 8.0, 7.0]
                }
            })
            .collect();
        let v2 = if has_null {
            ColumnData::Nullable {
                values: Box::new(ColumnData::FloatVector {
                    dim: 3,
                    values: v2_vals.into(),
                }),
                validity: Validity::from_bools(&mask),
            }
        } else {
            ColumnData::FloatVector {
                dim: 3,
                values: v2_vals.into(),
            }
        };

        let mut sparse = SparseData::default();
        for i in 0..n {
            if valid_at(i) {
                let mut bytes = Vec::with_capacity(8);
                bytes.extend_from_slice(&((i % 50) as u32).to_le_bytes());
                bytes.extend_from_slice(&1.5_f32.to_le_bytes());
                sparse.push(&bytes);
            } else {
                // 空行放入非空脏字节，验证规范清空。
                sparse.push(&[1, 0, 0, 0, 0, 0, 128, 63]);
            }
        }
        let sv = wrap(ColumnData::SparseFloatVector(sparse));

        // $meta：交替放入空对象与含乱序嵌套键、1E2、-0、1e-999 的非规范对象。
        let meta: Vec<Map<String, Value>> = (0..n)
            .map(|i| {
                if i % 5 == 0 {
                    Map::new()
                } else {
                    let text =
                        format!(r#"{{"z": 1E2, "nested": {{"b": -0, "a": 1e-999}}, "a": {i}}}"#);
                    let Value::Object(map) = crate::json_text::value_str(&text).unwrap() else {
                        unreachable!()
                    };
                    map
                }
            })
            .collect();

        DecodedData {
            seqs: seqs.to_vec(),
            columns: vec![
                ColumnData::Int64(ids.to_vec()),
                b,
                i8c,
                i16c,
                i32c,
                i64c,
                f32c,
                f64c,
                s,
                ts,
                geo,
                j,
                arr_i32,
                arr_str,
                v1,
                v2,
                sv,
            ],
            meta: Some(meta),
        }
    }

    fn assert_pieces_bit_equal(
        expected: &[crate::collection::Piece],
        actual: &[crate::collection::Piece],
    ) {
        assert_eq!(actual.len(), expected.len(), "piece count mismatch");
        for (idx, (exp, act)) in expected.iter().zip(actual).enumerate() {
            assert_eq!(act.data.seqs, exp.data.seqs, "piece {idx} seqs mismatch");
            assert_eq!(
                act.norms.as_slice(),
                exp.norms.as_slice(),
                "piece {idx} norms mismatch"
            );
            assert!(
                act.norms.same_buffer(&actual[0].norms),
                "piece {idx} norms must share single source FloatBuf"
            );
            assert_eq!(
                act.data.columns.len(),
                exp.data.columns.len(),
                "piece {idx} column count mismatch"
            );
            for (c_idx, (ec, ac)) in exp.data.columns.iter().zip(&act.data.columns).enumerate() {
                assert_eq!(ac, ec, "piece {idx} column {c_idx} mismatch");
                if let ColumnData::Array(arr) = ac.values() {
                    assert_eq!(
                        arr.element_name, "element",
                        "piece {idx} col {c_idx} ARRAY element_name must be 'element'"
                    );
                }
                if let ColumnData::FloatVector { dim, values } = ac.values() {
                    let ColumnData::FloatVector {
                        values: first_vals, ..
                    } = actual[0].data.columns[c_idx].values()
                    else {
                        unreachable!()
                    };
                    assert!(
                        values.same_buffer(first_vals),
                        "piece {idx} vector col {c_idx} must share single source FloatBuf"
                    );
                    if let Some(validity) = ac.validity() {
                        for row in 0..ac.len() {
                            if !validity.get(row) {
                                assert_eq!(
                                    &values[row * dim..(row + 1) * dim],
                                    &vec![0.0_f32; *dim][..],
                                    "nullable vector null row must be zero-filled (0038)"
                                );
                            }
                        }
                    }
                }
            }
            match (&exp.data.meta, &act.data.meta) {
                (Some(em), Some(am)) => {
                    assert_eq!(am.len(), em.len());
                    for (r, (e_map, a_map)) in em.iter().zip(am).enumerate() {
                        // 逐键比较顺序与 arbitrary_precision 数字文本，确保与 decode_pieces 逐位等价。
                        let e_keys: Vec<_> = e_map.keys().collect();
                        let a_keys: Vec<_> = a_map.keys().collect();
                        assert_eq!(a_keys, e_keys, "piece {idx} row {r} meta key order");
                        assert_eq!(
                            serde_json::to_string(a_map).unwrap(),
                            serde_json::to_string(e_map).unwrap(),
                            "piece {idx} row {r} meta exact JSON"
                        );
                    }
                }
                (None, None) => {}
                _ => panic!("piece {idx} meta presence mismatch"),
            }
        }
    }

    #[test]
    fn streamed_flush_matches_materialize_parquet_and_pieces_bit_for_bit() {
        use crate::storage::{flush::FLUSH_WRITE_ROWS, parquet_file};

        let schema = all_types_schema();
        let root = tempfile::tempdir().unwrap();

        for normalized in [true, false] {
            let mut vis = Visibility::default();
            vis.add_source(SourceId(1), 0).unwrap();
            let mut mem = MemTable::new(SourceId(1));

            // 分 3 批写入共 20000 行（跨 FLUSH_WRITE_ROWS=8192 -> 8192+8192+3616）：
            // 片 1 全有效、片 2 混合空行与脏占位、片 3 全空 nullable，再叠加覆盖与删除产生非单调 seq。
            let mut next_seq = 1_u64;
            let specs = [
                (0_i64..8192_i64, true, false),
                (8192_i64..16384_i64, false, false),
                (16384_i64..20000_i64, false, true),
            ];
            for (range, all_valid, all_null) in specs {
                let ids: Vec<i64> = range.collect();
                let seqs: Vec<u64> = (next_seq..next_seq + ids.len() as u64).collect();
                next_seq += ids.len() as u64;
                let batch = build_all_types_batch(&ids, &seqs, all_valid, all_null, !normalized);
                if normalized {
                    let norm = arrow_data::normalize_data_json(&schema, batch.columns)
                        .unwrap()
                        .into_decoded(batch.seqs, batch.meta);
                    mem.apply_normalized_partition_data(&schema, norm, &mut vis, &[0])
                        .unwrap();
                } else {
                    mem.apply_data(&schema, batch, &mut vis).unwrap();
                }
            }
            // 覆盖早期主键 id=0、id=5000（使其 position 靠前但 seq 最大，验证全量扫描 data_range）
            let ov_ids = [0_i64, 5000_i64, 15000_i64];
            let ov_seqs = [next_seq, next_seq + 1, next_seq + 2];
            next_seq += 3;
            let ov_batch = build_all_types_batch(&ov_ids, &ov_seqs, false, false, !normalized);
            if normalized {
                let norm = arrow_data::normalize_data_json(&schema, ov_batch.columns)
                    .unwrap()
                    .into_decoded(ov_batch.seqs, ov_batch.meta);
                mem.apply_normalized_partition_data(&schema, norm, &mut vis, &[0])
                    .unwrap();
            } else {
                mem.apply_data(&schema, ov_batch, &mut vis).unwrap();
            }
            // 写入 > FLUSH_WRITE_ROWS 条删除（10000 条）并在末尾覆盖旧 tombstone 制造非单调 delta seq。
            let del_pks: Vec<Pk> = (100_000_i64..110_000_i64).map(Pk::Int64).collect();
            mem.apply_delete(&del_pks, next_seq, &mut vis).unwrap();
            next_seq += 1;
            mem.apply_delete(&[Pk::Int64(100_000), Pk::Int64(1)], next_seq, &mut vis)
                .unwrap();

            assert_eq!(mem.json_normalized(), normalized);
            let frozen = mem.freeze(&vis);

            // 旧路径：整代 materialize + write_new + decode_pieces
            let mat = frozen.materialize(&schema).unwrap();
            let old_data_path = root.path().join(format!("old_data_{normalized}.parquet"));
            let old_delta_path = root.path().join(format!("old_delta_{normalized}.parquet"));
            parquet_file::write_new(&old_data_path, mat.data.as_ref().unwrap()).unwrap();
            parquet_file::write_new(&old_delta_path, mat.delta.as_ref().unwrap()).unwrap();
            let old_pieces =
                crate::collection::decode_pieces(&schema, mat.data.as_ref().unwrap()).unwrap();

            // 新路径：plan + FLUSH_WRITE_ROWS 流式 SegmentWriter + build_pieces
            let plan = frozen.plan(&schema).unwrap();
            assert_eq!(plan.mapping, mat.mapping);
            assert_eq!(plan.partition.entries.len(), 19999);
            assert_eq!(plan.partition.data_range, Some((3, ov_seqs[2])));
            assert_eq!(plan.partition.delta_range, Some((next_seq - 1, next_seq)));

            let new_data_path = root.path().join(format!("new_data_{normalized}.parquet"));
            {
                let mut writer = parquet_file::SegmentWriter::create(
                    &new_data_path,
                    Arc::new(arrow_data::data_schema(&schema).unwrap()),
                )
                .unwrap();
                for slice in plan.partition.entries.chunks(FLUSH_WRITE_ROWS) {
                    let batch = frozen.encode_data_slice(&schema, slice).unwrap();
                    writer.write(&batch).unwrap();
                }
                writer.finish().unwrap();
            }
            let new_delta_path = root.path().join(format!("new_delta_{normalized}.parquet"));
            {
                let mut writer = parquet_file::SegmentWriter::create(
                    &new_delta_path,
                    Arc::new(arrow_data::delta_schema(&schema).unwrap()),
                )
                .unwrap();
                for slice in plan.partition.tombstones.chunks(FLUSH_WRITE_ROWS) {
                    let batch = FrozenMemTable::encode_delta_slice(&schema, slice).unwrap();
                    writer.write(&batch).unwrap();
                }
                writer.finish().unwrap();
            }

            assert_eq!(
                std::fs::read(&new_data_path).unwrap(),
                std::fs::read(&old_data_path).unwrap(),
                "streamed data Parquet must be byte-for-byte identical (normalized={normalized})"
            );
            assert_eq!(
                std::fs::read(&new_delta_path).unwrap(),
                std::fs::read(&old_delta_path).unwrap(),
                "streamed delta Parquet must be byte-for-byte identical (normalized={normalized})"
            );

            let new_pieces = frozen
                .build_pieces(&schema, &plan.partition.entries)
                .unwrap();
            assert_pieces_bit_equal(&old_pieces, &new_pieces);
        }

        // 纯删除代与空代等价校验。
        let mut vis_del = Visibility::default();
        vis_del.add_source(SourceId(1), 0).unwrap();
        let mut mem_del = MemTable::new(SourceId(1));
        mem_del
            .apply_delete(&[Pk::Int64(10), Pk::Int64(20)], 7, &mut vis_del)
            .unwrap();
        let frozen_del = mem_del.freeze(&vis_del);
        let plan_del = frozen_del.plan(&schema).unwrap();
        assert!(plan_del.partition.entries.is_empty());
        assert_eq!(plan_del.partition.data_range, None);
        assert_eq!(plan_del.partition.delta_range, Some((7, 7)));
        assert!(
            frozen_del
                .build_pieces(&schema, &plan_del.partition.entries)
                .unwrap()
                .is_empty()
        );

        let mut vis_empty = Visibility::default();
        vis_empty.add_source(SourceId(1), 0).unwrap();
        let frozen_empty = MemTable::new(SourceId(1)).freeze(&vis_empty);
        let plan_empty = frozen_empty.plan(&schema).unwrap();
        assert!(plan_empty.partition.entries.is_empty());
        assert_eq!(plan_empty.partition.data_range, None);
        assert_eq!(plan_empty.partition.delta_range, None);
    }

    #[test]
    fn streamed_partitioned_flush_matches_materialize_partitions_bit_for_bit() {
        use crate::storage::{flush::FLUSH_WRITE_ROWS, parquet_file};

        let schema = all_types_schema();
        let root = tempfile::tempdir().unwrap();
        let mut vis = Visibility::new_partitioned();
        vis.add_source(SourceId(1), 0).unwrap();
        let mut mem = MemTable::new(SourceId(1));
        let known = [0_u32, 1, 2];

        // 向 3 个分区写入未规范 JSON 与多类型数据，叠加覆盖与显式/_all 删除。
        let b1 = build_all_types_batch(&[1, 2, 3, 4], &[1, 2, 3, 4], false, false, true);
        mem.apply_partition_data(&schema, b1, &mut vis, &[0, 1, 2, 1])
            .unwrap();
        let b2 = build_all_types_batch(&[2, 5], &[5, 6], true, false, true);
        mem.apply_partition_data(&schema, b2, &mut vis, &[1, 0])
            .unwrap();
        // 先施加 _all 删除（position 0），再施加显式分区删除（position 1），反证 3.x「显式目标先于 _all」顺序。
        mem.apply_partition_delete(&[Pk::Int64(3)], 7, None, &mut vis)
            .unwrap();
        mem.apply_partition_delete(&[Pk::Int64(99)], 8, Some(2), &mut vis)
            .unwrap();

        let frozen = mem.freeze(&vis);
        let mat = frozen.materialize_partitions(&schema, &known).unwrap();
        let plan = frozen.plan_partitions(&schema, &known).unwrap();
        assert_eq!(plan.mapping, mat.mapping);
        assert_eq!(
            plan.partitions.keys().copied().collect::<Vec<_>>(),
            mat.batches.keys().copied().collect::<Vec<_>>()
        );

        for (&pid, planned) in &plan.partitions {
            let old_part = &mat.batches[&pid];
            assert_eq!(planned.data_range.is_some(), old_part.data.is_some());
            assert_eq!(planned.delta_range.is_some(), old_part.delta.is_some());
            if let Some(old_data) = &old_part.data {
                let old_path = root.path().join(format!("p{pid}_old_data.parquet"));
                let new_path = root.path().join(format!("p{pid}_new_data.parquet"));
                parquet_file::write_new(&old_path, old_data).unwrap();
                let mut writer = parquet_file::SegmentWriter::create(
                    &new_path,
                    Arc::new(arrow_data::data_schema(&schema).unwrap()),
                )
                .unwrap();
                for slice in planned.entries.chunks(FLUSH_WRITE_ROWS) {
                    let batch = frozen.encode_data_slice(&schema, slice).unwrap();
                    writer.write(&batch).unwrap();
                }
                writer.finish().unwrap();
                assert_eq!(
                    std::fs::read(&new_path).unwrap(),
                    std::fs::read(&old_path).unwrap(),
                    "partition {pid} data Parquet must be byte-for-byte identical"
                );
                let old_pieces = crate::collection::decode_pieces(&schema, old_data).unwrap();
                let new_pieces = frozen.build_pieces(&schema, &planned.entries).unwrap();
                assert_pieces_bit_equal(&old_pieces, &new_pieces);
            }
            if let Some(old_delta) = &old_part.delta {
                let old_path = root.path().join(format!("p{pid}_old_delta.parquet"));
                let new_path = root.path().join(format!("p{pid}_new_delta.parquet"));
                parquet_file::write_new(&old_path, old_delta).unwrap();
                let mut writer = parquet_file::SegmentWriter::create(
                    &new_path,
                    Arc::new(arrow_data::delta_schema(&schema).unwrap()),
                )
                .unwrap();
                for slice in planned.tombstones.chunks(FLUSH_WRITE_ROWS) {
                    let batch = FrozenMemTable::encode_delta_slice(&schema, slice).unwrap();
                    writer.write(&batch).unwrap();
                }
                writer.finish().unwrap();
                assert_eq!(
                    std::fs::read(&new_path).unwrap(),
                    std::fs::read(&old_path).unwrap(),
                    "partition {pid} delta Parquet must be byte-for-byte identical"
                );
            }
        }

        // 空分区代规划结果为空表（由 flush_one_partitioned 补 _default 空计划）。
        let mut vis_empty = Visibility::new_partitioned();
        vis_empty.add_source(SourceId(1), 0).unwrap();
        let plan_empty = MemTable::new(SourceId(1))
            .freeze(&vis_empty)
            .plan_partitions(&schema, &known)
            .unwrap();
        assert!(plan_empty.partitions.is_empty());
    }

    #[test]
    fn streamed_flush_crosses_row_group_boundary_byte_for_byte() {
        use crate::storage::{flush::FLUSH_WRITE_ROWS, parquet_file};
        use parquet::file::reader::{FileReader, SerializedFileReader};

        // 10000 行 × 1024 维不可压缩 float32 + 变长 VarChar（前 4096 行短、后段长），
        // 跨越 Parquet 32 MiB 行组上限，验证 FLUSH_WRITE_ROWS 与 WRITE_SLICE_ROWS 对齐时行组边界逐字节一致。
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut vf = FieldSchema::new("v", DataType::FloatVector);
        vf.dim = Some(1024);
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, FieldSchema::new("s", DataType::VarChar), vf],
            enable_dynamic_field: false,
            properties: Vec::new(),
        };
        let n = 10_000_usize;
        let ids: Vec<i64> = (1..=n as i64).collect();
        let seqs: Vec<u64> = (1..=n as u64).collect();
        // 生成不可字典压缩的有限浮点与变长字符串，确保跨行组时行宽均值随切片位置敏感。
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
        let mut vis = Visibility::default();
        vis.add_source(SourceId(1), 0).unwrap();
        let mut mem = MemTable::new(SourceId(1));
        mem.apply_data(
            &schema,
            DecodedData {
                seqs,
                columns: vec![
                    ColumnData::Int64(ids),
                    ColumnData::VarChar(strings),
                    ColumnData::FloatVector {
                        dim: 1024,
                        values: values.into(),
                    },
                ],
                meta: None,
            },
            &mut vis,
        )
        .unwrap();
        let frozen = mem.freeze(&vis);
        let root = tempfile::tempdir().unwrap();
        let mat = frozen.materialize(&schema).unwrap();
        let old_path = root.path().join("old_rg.parquet");
        parquet_file::write_new(&old_path, mat.data.as_ref().unwrap()).unwrap();

        let plan = frozen.plan(&schema).unwrap();
        let new_path = root.path().join("new_rg.parquet");
        let mut writer = parquet_file::SegmentWriter::create(
            &new_path,
            Arc::new(arrow_data::data_schema(&schema).unwrap()),
        )
        .unwrap();
        for slice in plan.partition.entries.chunks(FLUSH_WRITE_ROWS) {
            let batch = frozen.encode_data_slice(&schema, slice).unwrap();
            writer.write(&batch).unwrap();
        }
        writer.finish().unwrap();
        let reader = SerializedFileReader::new(std::fs::File::open(&new_path).unwrap()).unwrap();
        assert!(
            reader.metadata().num_row_groups() >= 2,
            "test data must cross at least one Parquet row-group boundary"
        );
        assert_eq!(
            std::fs::read(&new_path).unwrap(),
            std::fs::read(&old_path).unwrap(),
            "multi-row-group streamed Parquet must be byte-for-byte identical"
        );
    }
}
