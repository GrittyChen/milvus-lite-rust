//! 按选择集增量维护可见性；只保存主键位置，列与向量由引擎既有读块持有。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use super::{RowLocation, SourceBits, SourceId, VisibilitySnapshot, committed_mut};
use crate::data::{Pk, PkMap, PkRef};
use crate::schema::DataType;

pub type PartitionId = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Immutable(PartitionId),
    Active,
    Frozen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartitionRow {
    pub partition: PartitionId,
    pub location: RowLocation,
}

#[derive(Debug, Clone)]
struct Source {
    kind: SourceKind,
    rank: usize,
    candidates: usize,
    row_partitions: Option<Vec<PartitionId>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Winner {
    row: PartitionRow,
    rank: usize,
}

impl Winner {
    fn priority(self) -> (u64, std::cmp::Reverse<usize>, std::cmp::Reverse<usize>) {
        (
            self.row.location.seq,
            std::cmp::Reverse(self.rank),
            std::cmp::Reverse(self.row.location.row),
        )
    }
}

#[derive(Debug, thiserror::Error)]
#[error("invalid partition visibility operation: {0}")]
pub struct PartitionVisibilityError(String);

type Result<T> = std::result::Result<T, PartitionVisibilityError>;
type SparseWords = BTreeMap<usize, u64>;

#[derive(Debug, Clone)]
struct LocalBits {
    bitmap: SourceBits,
    live: usize,
}

#[derive(Debug, Clone, Default)]
pub struct PartitionVisibility {
    pub(super) global: VisibilitySnapshot,
    sources: BTreeMap<SourceId, Source>,
    data: PkMap<RowLocation>,
    extra: PkMap<Vec<RowLocation>>,
    active: Option<SourceId>,
    pending_deletes: BTreeMap<SourceId, PkMap<u64>>,
    committed_deletes: Arc<PkMap<u64>>,
    local: BTreeMap<(SourceId, PartitionId), LocalBits>,
    shadows: BTreeMap<(SourceId, PartitionId), Arc<SparseWords>>,
    stats: PartitionVisibilityStats,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PartitionVisibilityStats {
    pub keys: usize,
    pub relations: usize,
    pub shadow_words: usize,
    pub local_masks: usize,
    pub relation_edits: u64,
    pub version_comparisons: u64,
}

pub struct SourceReplacement {
    pub source: SourceId,
    pub rows: Vec<(Pk, usize, Option<RowLocation>)>,
}

#[derive(Clone, Copy)]
pub enum Removal {
    Replace,
    DropPartition(PartitionId),
}

impl PartitionVisibility {
    pub(super) fn check_active(&self, source: SourceId) -> Result<()> {
        if self.active == Some(source) {
            Ok(())
        } else {
            Err(error("source is not active"))
        }
    }
    /// 首次启用分区：复用非分区可见性的位置表容量，并整体接过已提交删除表。已提交删除先于候选行就位，
    /// 载入候选行时的判定就已包含它们。
    pub(crate) fn with_reused_index(
        index: PkMap<RowLocation>,
        committed_deletes: Arc<PkMap<u64>>,
    ) -> Self {
        Self {
            data: index,
            committed_deletes,
            ..Self::default()
        }
    }

    fn locations<'a>(&'a self, pk: &'a Pk) -> impl Iterator<Item = RowLocation> + 'a {
        self.data
            .get(pk)
            .copied()
            .into_iter()
            .chain(self.extra.get(pk).into_iter().flatten().copied())
    }

    fn locations_ref<'a>(&'a self, pk: PkRef<'a>) -> impl Iterator<Item = RowLocation> + 'a {
        self.data
            .get_ref(pk)
            .copied()
            .into_iter()
            .chain(self.extra.get_ref(pk).into_iter().flatten().copied())
    }
    pub(super) fn source_partition(&self, id: SourceId) -> Option<PartitionId> {
        match self.sources.get(&id)?.kind {
            SourceKind::Immutable(part) => Some(part),
            _ => None,
        }
    }

    pub(super) fn source_row_seq(&self, pk: &Pk, source: SourceId, row: usize) -> Option<u64> {
        self.locations(pk)
            .find(|at| at.source == source && at.row == row)
            .map(|at| at.seq)
    }

    pub(super) fn latest_delete(&self, pk: &Pk) -> Option<u64> {
        self.deleted(pk)
    }

    pub(super) fn committed_deletes(&self) -> &Arc<PkMap<u64>> {
        &self.committed_deletes
    }

    pub(super) fn committed_deletes_mut(&mut self) -> &mut Arc<PkMap<u64>> {
        &mut self.committed_deletes
    }

    pub(super) fn pending_deletes(&self) -> &BTreeMap<SourceId, PkMap<u64>> {
        &self.pending_deletes
    }

    pub(crate) fn load_pending_delete(&mut self, source: SourceId, pk: Pk, seq: u64) -> Result<()> {
        if self
            .sources
            .get(&source)
            .is_none_or(|meta| matches!(meta.kind, SourceKind::Immutable(_)))
        {
            return Err(error("pending delete source missing"));
        }
        let old = self.data_rows(&pk);
        let old_delete = self.deleted(&pk);
        self.pending_deletes
            .entry(source)
            .or_default()
            .insert(pk.clone(), seq);
        self.update(&pk, old.clone(), old, old_delete)
    }

    pub(crate) fn load_candidate(&mut self, pk: Pk, row: PartitionRow) -> Result<()> {
        self.insert_impl(pk, row, true)
    }
    pub fn reserve(&mut self, kind: DataType, keys: usize) {
        self.data.reserve(kind, keys);
    }

    pub fn register_source(&mut self, id: SourceId, rows: usize, kind: SourceKind) -> Result<()> {
        if self.sources.contains_key(&id) {
            return Err(error("duplicate source"));
        }
        if kind == SourceKind::Active && self.active.is_some() {
            return Err(error("active source already exists"));
        }
        if kind == SourceKind::Active {
            self.active = Some(id);
        }
        self.sources.insert(
            id,
            Source {
                kind,
                rank: self.global.source_order.len(),
                candidates: 0,
                row_partitions: None,
            },
        );
        self.global.source_order.push(id);
        self.global.sources.insert(id, SourceBits::new(rows));
        Ok(())
    }

    pub fn extend_source(&mut self, id: SourceId, rows: usize) -> Result<()> {
        let bits = self
            .global
            .sources
            .get_mut(&id)
            .ok_or_else(|| error("unknown source"))?;
        if rows < bits.len {
            return Err(error("source cannot shrink"));
        }
        Arc::make_mut(&mut bits.bits).resize(rows.div_ceil(64), 0);
        bits.len = rows;
        if let Some(parts) = self
            .sources
            .get_mut(&id)
            .and_then(|source| source.row_partitions.as_mut())
        {
            parts.resize(rows, 0);
        }
        for (_, local) in self.local.range_mut((id, 0)..=(id, u32::MAX)) {
            Arc::make_mut(&mut local.bitmap.bits).resize(rows.div_ceil(64), 0);
            local.bitmap.len = rows;
        }
        Ok(())
    }

    fn check(&self, row: PartitionRow) -> Result<()> {
        let source = self
            .sources
            .get(&row.location.source)
            .ok_or_else(|| error("unknown source"))?;
        if row.location.row >= self.global.sources[&row.location.source].len {
            return Err(error("row out of range"));
        }
        if matches!(source.kind, SourceKind::Immutable(partition) if partition != row.partition) {
            return Err(error("source partition differs"));
        }
        Ok(())
    }

    fn winners(&self, rows: &[PartitionRow]) -> Vec<Winner> {
        self.winners_with_rank(rows, |id| self.sources[&id].rank)
    }

    fn winners_with_ranks(
        &self,
        rows: &[PartitionRow],
        ranks: &HashMap<SourceId, usize>,
    ) -> Vec<Winner> {
        self.winners_with_rank(rows, |id| ranks[&id])
    }

    fn winners_with_rank(
        &self,
        rows: &[PartitionRow],
        rank_of: impl Fn(SourceId) -> usize,
    ) -> Vec<Winner> {
        let mut result = BTreeMap::<PartitionId, Winner>::new();
        for &row in rows {
            let winner = Winner {
                row,
                rank: rank_of(row.location.source),
            };
            if let Some(old) = result.get_mut(&row.partition) {
                if winner.priority() > old.priority() {
                    *old = winner;
                }
            } else {
                result.insert(row.partition, winner);
            }
        }
        result.into_values().collect()
    }

    fn deleted(&self, pk: &Pk) -> Option<u64> {
        self.committed_deletes
            .get(pk)
            .copied()
            .into_iter()
            .chain(
                self.pending_deletes
                    .values()
                    .filter_map(|map| map.get(pk).copied()),
            )
            .max()
    }

    fn data_rows(&self, pk: &Pk) -> Vec<PartitionRow> {
        self.locations(pk)
            .map(|location| PartitionRow {
                location,
                partition: self.row_partition(location),
            })
            .collect()
    }

    fn row_partition(&self, row: RowLocation) -> PartitionId {
        let source = &self.sources[&row.source];
        match source.kind {
            SourceKind::Immutable(partition) => partition,
            _ => source
                .row_partitions
                .as_ref()
                .map_or(0, |parts| parts[row.row]),
        }
    }

    fn shadow(&mut self, row: PartitionRow, other: PartitionId, set: bool) {
        let key = (row.location.source, other);
        let word = row.location.row / 64;
        let bit = 1 << (row.location.row % 64);
        if set {
            let words = self.shadows.entry(key).or_default();
            *Arc::make_mut(words).entry(word).or_default() |= bit;
        } else if let Some(words) = self.shadows.get_mut(&key) {
            let words = Arc::make_mut(words);
            if let Some(value) = words.get_mut(&word) {
                *value &= !bit;
                if *value == 0 {
                    words.remove(&word);
                }
            }
            if words.is_empty() {
                self.shadows.remove(&key);
            }
        }
        self.stats.relation_edits += 1;
    }

    fn local_bit(&mut self, row: PartitionRow, live: bool) {
        let key = (row.location.source, row.partition);
        if live {
            let len = self.global.sources[&row.location.source].len;
            self.local.entry(key).or_insert_with(|| LocalBits {
                bitmap: SourceBits::new(len),
                live: 0,
            });
            if let Some(local) = self.local.get_mut(&key)
                && !local.bitmap.get(row.location.row)
            {
                local.bitmap.set(row.location.row, true);
                local.live += 1;
            }
        } else if let Some(bits) = self.local.get_mut(&key)
            && bits.bitmap.get(row.location.row)
        {
            if bits.live == 1 {
                self.local.remove(&key);
            } else {
                bits.bitmap.set(row.location.row, false);
                bits.live -= 1;
            }
        }
    }

    fn global_bit(&mut self, row: PartitionRow, live: bool) -> Result<()> {
        let bits = self
            .global
            .sources
            .get_mut(&row.location.source)
            .ok_or_else(|| error("global source missing"))?;
        let old = bits.get(row.location.row);
        if old != live {
            bits.set(row.location.row, live);
            if live {
                self.global.live_count += 1;
            } else {
                self.global.live_count -= 1;
            }
        }
        Ok(())
    }

    fn update(
        &mut self,
        pk: &Pk,
        old: Vec<PartitionRow>,
        new: Vec<PartitionRow>,
        old_delete: Option<u64>,
    ) -> Result<()> {
        let old_winners = self.winners(&old);
        self.publish_update(pk, old, new, old_winners, old_delete)
    }

    fn publish_update(
        &mut self,
        pk: &Pk,
        old: Vec<PartitionRow>,
        new: Vec<PartitionRow>,
        old_winners: Vec<Winner>,
        old_delete: Option<u64>,
    ) -> Result<()> {
        let new_winners = self.winners(&new);
        let new_delete = self.deleted(pk);
        let mut changed: Vec<_> = old_winners
            .iter()
            .chain(&new_winners)
            .map(|w| w.row.partition)
            .collect();
        changed.sort_unstable();
        changed.dedup();
        changed.retain(|part| {
            old_winners
                .binary_search_by_key(part, |w| w.row.partition)
                .ok()
                .map(|i| old_winners[i].row)
                != new_winners
                    .binary_search_by_key(part, |w| w.row.partition)
                    .ok()
                    .map(|i| new_winners[i].row)
        });
        for old in &old_winners {
            if changed.contains(&old.row.partition) {
                self.local_bit(old.row, false);
                for other in &old_winners {
                    if other.row.partition != old.row.partition {
                        self.shadow(old.row, other.row.partition, false);
                    }
                }
            } else {
                for &part in &changed {
                    self.shadow(old.row, part, false);
                }
            }
        }
        for new in &new_winners {
            if changed.contains(&new.row.partition) || old_delete != new_delete {
                self.local_bit(
                    new.row,
                    new_delete.is_none_or(|seq| seq <= new.row.location.seq),
                );
            }
        }
        for (i, new) in new_winners.iter().enumerate() {
            if !changed.contains(&new.row.partition) {
                continue;
            }
            for (j, other) in new_winners.iter().enumerate() {
                if i == j || (j < i && changed.contains(&other.row.partition)) {
                    continue;
                }
                self.stats.version_comparisons += 1;
                if new.priority() > other.priority() {
                    self.shadow(other.row, new.row.partition, true);
                } else {
                    self.shadow(new.row, other.row.partition, true);
                }
            }
        }
        let old_live = old_winners
            .iter()
            .max_by_key(|w| w.priority())
            .filter(|w| old_delete.is_none_or(|seq| seq <= w.row.location.seq))
            .map(|w| w.row);
        let new_live = new_winners
            .iter()
            .max_by_key(|w| w.priority())
            .filter(|w| new_delete.is_none_or(|seq| seq <= w.row.location.seq))
            .map(|w| w.row);
        if old_live != new_live {
            if let Some(old) = old_live {
                self.global_bit(old, false)?;
            }
            if let Some(new) = new_live {
                self.global_bit(new, true)?;
            }
        }
        for row in &old {
            self.sources
                .get_mut(&row.location.source)
                .ok_or_else(|| error("candidate source missing"))?
                .candidates -= 1;
        }
        for row in &new {
            self.sources
                .get_mut(&row.location.source)
                .ok_or_else(|| error("candidate source missing"))?
                .candidates += 1;
        }
        if let Some(winner) = new_winners.iter().max_by_key(|winner| winner.priority()) {
            self.data.insert(pk.clone(), winner.row.location);
            let extra: Vec<_> = new
                .into_iter()
                .map(|row| row.location)
                .filter(|row| *row != winner.row.location)
                .collect();
            if extra.is_empty() {
                self.extra.remove(pk);
            } else {
                self.extra.insert(pk.clone(), extra);
            }
        } else {
            self.data.remove(pk);
            self.extra.remove(pk);
        }
        Ok(())
    }

    pub fn insert(&mut self, pk: Pk, row: PartitionRow) -> Result<()> {
        self.insert_impl(pk, row, false)
    }

    fn insert_impl(&mut self, pk: Pk, row: PartitionRow, loading: bool) -> Result<()> {
        self.check(row)?;
        if !loading && self.sources[&row.location.source].kind == SourceKind::Frozen {
            return Err(error("cannot append to frozen source"));
        }
        let old = self.data_rows(&pk);
        let active = self.sources[&row.location.source].kind == SourceKind::Active;
        if active
            && self
                .pending_deletes
                .get(&row.location.source)
                .and_then(|map| map.get(&pk))
                .is_some_and(|seq| *seq >= row.location.seq)
        {
            return Ok(());
        }
        if old
            .iter()
            .find(|old| old.location.source == row.location.source)
            .is_some_and(|old| {
                old.location.seq > row.location.seq
                    || (old.location.seq == row.location.seq
                        && old.location.row <= row.location.row)
            })
        {
            return Ok(());
        }
        let old_delete = self.deleted(&pk);
        let mut new = old.clone();
        new.retain(|old| old.location.source != row.location.source);
        new.push(row);
        let len = self.global.sources[&row.location.source].len;
        let source = self
            .sources
            .get_mut(&row.location.source)
            .ok_or_else(|| error("source missing"))?;
        if !matches!(source.kind, SourceKind::Immutable(_))
            && (row.partition != 0 || source.row_partitions.is_some())
        {
            source.row_partitions.get_or_insert_with(|| vec![0; len])[row.location.row] =
                row.partition;
        }
        if active && let Some(deletes) = self.pending_deletes.get_mut(&row.location.source) {
            deletes.remove(&pk);
        }
        self.update(&pk, old, new, old_delete)?;
        Ok(())
    }

    pub fn delete(&mut self, source: SourceId, pk: Pk, seq: u64) -> Result<()> {
        if self.active != Some(source) {
            return Err(error("delete source is not active"));
        }
        let old = self.data_rows(&pk);
        if old
            .iter()
            .any(|row| row.location.source == source && row.location.seq >= seq)
            || self
                .pending_deletes
                .get(&source)
                .and_then(|map| map.get(&pk))
                .is_some_and(|old| *old >= seq)
        {
            return Ok(());
        }
        let old_delete = self.deleted(&pk);
        self.pending_deletes
            .entry(source)
            .or_default()
            .insert(pk.clone(), seq);
        let new = old
            .iter()
            .filter(|row| row.location.source != source)
            .copied()
            .collect();
        self.update(&pk, old, new, old_delete)?;
        Ok(())
    }

    pub fn committed_delete(&mut self, pk: Pk, seq: u64) -> Result<()> {
        if self
            .committed_deletes
            .get(&pk)
            .is_some_and(|old| *old >= seq)
        {
            return Ok(());
        }
        let old = self.data_rows(&pk);
        let old_delete = self.deleted(&pk);
        committed_mut(&mut self.committed_deletes).insert(pk.clone(), seq);
        self.update(&pk, old.clone(), old, old_delete)
    }

    pub fn freeze(&mut self, source: SourceId) -> Result<()> {
        if self.active != Some(source) {
            return Err(error("freeze source is not active"));
        }
        self.sources
            .get_mut(&source)
            .ok_or_else(|| error("unknown source"))?
            .kind = SourceKind::Frozen;
        self.active = None;
        Ok(())
    }

    /// 见 [`super::Visibility::commit_deletes`]：未提交表作废，已提交表按这一代的 tombstone 并入。
    pub fn commit_deletes<'a>(
        &mut self,
        source: SourceId,
        tombstones: impl Iterator<Item = (&'a Pk, u64)> + Clone,
    ) -> Result<()> {
        if self
            .sources
            .get(&source)
            .is_none_or(|meta| meta.kind != SourceKind::Frozen)
        {
            return Err(error("commit source is not frozen"));
        }
        let pending = self.pending_deletes.get(&source);
        let mut matched = 0;
        let mut same = true;
        for (pk, seq) in tombstones.clone() {
            if pending.and_then(|map| map.get(pk)) == Some(&seq) {
                matched += 1;
            } else {
                same = false;
            }
        }
        same &= matched == pending.map_or(0, PkMap::len);
        // 两者通常一致：并入不改变任何主键的最大删除序号。不一致时先记下各主键并入前的判定输入，改完再逐个
        // 经 update 重新判定（不同主键互相独立），不依赖「两者一致」的推理。
        let affected: Vec<_> = if same {
            Vec::new()
        } else {
            let keys: HashSet<Pk> = tombstones
                .clone()
                .map(|(pk, _)| pk.clone())
                .chain(
                    pending
                        .into_iter()
                        .flat_map(|map| map.iter().map(|(pk, _)| pk.to_pk())),
                )
                .collect();
            keys.into_iter()
                .map(|pk| {
                    let rows = self.data_rows(&pk);
                    let deleted = self.deleted(&pk);
                    (pk, rows, deleted)
                })
                .collect()
        };
        let pending = self.pending_deletes.remove(&source);
        let committed = committed_mut(&mut self.committed_deletes);
        // 一致时未提交表与 tombstone 是同一组条目，整表移入，不逐条复制主键。
        match pending {
            Some(pending) if same => committed.merge_max(pending),
            _ => {
                for (pk, seq) in tombstones {
                    committed.insert_max(pk, seq);
                }
            }
        }
        for (pk, rows, old_delete) in affected {
            if self.deleted(&pk) != old_delete {
                self.update(&pk, rows.clone(), rows, old_delete)?;
            }
        }
        Ok(())
    }

    /// 物理行映射由持有原列的发布者提供；候选计数确保隐身的分区版本也没有遗漏。
    pub fn replace_sources(
        &mut self,
        inputs: &[SourceReplacement],
        outputs: &[(SourceId, usize, SourceKind)],
        order: &[SourceId],
        removal: Removal,
    ) -> Result<()> {
        let mut input_index = HashMap::with_capacity(inputs.len());
        for (idx, input) in inputs.iter().enumerate() {
            if input_index.insert(input.source, idx).is_some() {
                return Err(error("duplicate replacement source"));
            }
        }
        let mut targets = HashMap::with_capacity(outputs.len());
        let mut total_outputs = 0usize;
        for (out_idx, &(id, rows, kind)) in outputs.iter().enumerate() {
            if targets.insert(id, (out_idx, rows, kind)).is_some()
                || self.sources.contains_key(&id)
                || !matches!(kind, SourceKind::Immutable(_))
            {
                return Err(error("invalid replacement target source"));
            }
            total_outputs = total_outputs
                .checked_add(rows)
                .ok_or_else(|| error("replacement target rows overflow"))?;
        }
        let expected: HashSet<_> = self
            .sources
            .keys()
            .filter(|id| !input_index.contains_key(*id))
            .chain(targets.keys())
            .copied()
            .collect();
        if order.len() != expected.len()
            || order.iter().copied().collect::<HashSet<_>>() != expected
        {
            return Err(error("incomplete replacement order"));
        }
        let old_remaining: Vec<_> = self
            .global
            .source_order
            .iter()
            .filter(|id| !input_index.contains_key(*id))
            .collect();
        let new_remaining: Vec<_> = order
            .iter()
            .filter(|id| !targets.contains_key(id))
            .collect();
        if old_remaining != new_remaining {
            return Err(error("replacement reorders unchanged sources"));
        }
        // 0052 支柱 1.1：用紧凑定长数组、位图与借用主键集合取代 BTreeMap / HashSet<(SourceId, usize)> /
        // HashSet<Pk> / before 整批快照，将校验与更新的临时内存峰值降百 MiB 以上；校验全置变更之前保持原子性。
        let mut input_maps: Vec<Vec<Option<RowLocation>>> = Vec::with_capacity(inputs.len());
        let mut used_bits: Vec<Vec<u64>> = outputs
            .iter()
            .map(|&(_, rows, _)| vec![0u64; rows.div_ceil(64)])
            .collect();
        let mut used_count = 0usize;
        let mut affected: HashSet<&Pk> = HashSet::new();
        for input in inputs {
            let meta = self
                .sources
                .get(&input.source)
                .ok_or_else(|| error("unknown replacement source"))?;
            if meta.kind == SourceKind::Active || self.pending_deletes.contains_key(&input.source) {
                return Err(error("replacement source has uncommitted state"));
            }
            if matches!(removal, Removal::DropPartition(part) if meta.kind != SourceKind::Immutable(part))
            {
                return Err(error("drop source partition differs"));
            }
            let len = self.global.sources[&input.source].len;
            if input.rows.len() != len {
                return Err(error("incomplete physical mapping"));
            }
            let mut mapped = vec![None; len];
            let mut seen = vec![0u64; len.div_ceil(64)];
            let mut candidates = 0;
            for (pk, row, target) in &input.rows {
                if *row >= len {
                    return Err(error("duplicate or invalid input row"));
                }
                let word = *row / 64;
                let bit = 1u64 << (*row % 64);
                if seen[word] & bit != 0 {
                    return Err(error("duplicate or invalid input row"));
                }
                seen[word] |= bit;
                mapped[*row] = *target;
                if let Some(target) = target {
                    let &(out_idx, rows, _) = targets
                        .get(&target.source)
                        .ok_or_else(|| error("unknown mapped target"))?;
                    if target.row >= rows {
                        return Err(error("invalid mapped target"));
                    }
                    let tword = target.row / 64;
                    let tbit = 1u64 << (target.row % 64);
                    if used_bits[out_idx][tword] & tbit != 0 {
                        return Err(error("invalid mapped target"));
                    }
                    used_bits[out_idx][tword] |= tbit;
                    used_count += 1;
                }
                if let Some(candidate) = self
                    .locations(pk)
                    .find(|candidate| candidate.source == input.source && candidate.row == *row)
                {
                    let candidate = PartitionRow {
                        location: candidate,
                        partition: self.row_partition(candidate),
                    };
                    candidates += 1;
                    affected.insert(pk);
                    if let Some(target) = target {
                        if target.seq != candidate.location.seq
                            || targets[&target.source].2
                                != SourceKind::Immutable(candidate.partition)
                        {
                            return Err(error("replacement changes row identity"));
                        }
                    } else if matches!(removal, Removal::Replace)
                        && self
                            .winners(&self.data_rows(pk))
                            .iter()
                            .any(|winner| winner.row == candidate)
                        && self
                            .committed_deletes
                            .get(pk)
                            .is_none_or(|seq| *seq <= candidate.location.seq)
                    {
                        return Err(error("replacement omits an undeleted partition winner"));
                    }
                }
            }
            if candidates != meta.candidates {
                return Err(error("replacement misses candidate primary keys"));
            }
            input_maps.push(mapped);
        }
        drop(used_bits);
        if used_count != total_outputs {
            return Err(error("replacement target rows are incomplete"));
        }
        // register_source 与更新 rank 不修改 data / extra / deletes / row_partitions，且 publish_update 对
        // 不同主键独立；仅快照旧 rank 即可逐主键流式计算 old_winners 并更新，与旧 before 整批物化等价。
        let old_ranks: HashMap<SourceId, usize> = self
            .sources
            .iter()
            .map(|(&id, source)| (id, source.rank))
            .collect();
        for &(id, rows, kind) in outputs {
            self.register_source(id, rows, kind)?;
        }
        for (rank, id) in order.iter().enumerate() {
            self.sources
                .get_mut(id)
                .ok_or_else(|| error("replacement source missing"))?
                .rank = rank;
        }
        for pk in affected {
            let old = self.data_rows(pk);
            let winners = self.winners_with_ranks(&old, &old_ranks);
            let delete = self.deleted(pk);
            let mut new = Vec::with_capacity(old.len());
            for candidate in &old {
                if let Some(&idx) = input_index.get(&candidate.location.source) {
                    if let Some(location) = input_maps[idx][candidate.location.row] {
                        new.push(PartitionRow {
                            location,
                            partition: candidate.partition,
                        });
                    }
                } else {
                    new.push(*candidate);
                }
            }
            self.publish_update(pk, old, new, winners, delete)?;
        }
        for id in input_index.keys().copied() {
            self.global.sources.remove(&id);
            self.sources.remove(&id);
            self.local.retain(|(source, _), _| *source != id);
            self.shadows.retain(|(source, _), _| *source != id);
        }
        self.global.source_order = order.to_vec();
        Ok(())
    }

    /// [`super::Visibility::reclaimed`] 的分区形态。新来源沿用旧来源的名次与行的相对次序，每个主键的
    /// 各分区赢家因此不变：先按旧来源去掉被回收的行，再整体换名并压缩各位图，不逐主键重新判定。
    pub(super) fn reclaim_source<'a>(
        &mut self,
        old: SourceId,
        new: Option<SourceId>,
        rows: impl Iterator<Item = PkRef<'a>> + Clone,
        mapping: &crate::storage::reclaim::Mapping,
    ) -> Result<()> {
        let crate::storage::reclaim::Mapping { target, kept } = mapping;
        let source = self
            .sources
            .get(&old)
            .ok_or_else(|| error("unknown reclaim source"))?;
        if !matches!(source.kind, SourceKind::Immutable(_))
            || self.pending_deletes.contains_key(&old)
        {
            return Err(error("reclaim source has uncommitted state"));
        }
        if self.global.sources[&old].len != target.len() || new.is_some() == kept.is_empty() {
            return Err(error("reclaim mapping is incomplete"));
        }
        if new.is_some_and(|id| self.sources.contains_key(&id)) {
            return Err(error("reclaim target source already exists"));
        }
        for ((row, pk), _) in rows
            .clone()
            .enumerate()
            .zip(target.iter())
            .filter(|(_, target)| target.is_none())
        {
            let here = |at: &RowLocation| at.source == old && at.row == row;
            if self.extra.get_ref(pk).is_none() {
                // 该主键只有这一个位置：已被已提交删除隐藏，没有有效位，也没有与其他分区的遮蔽关系。
                if self.data.get_ref(pk).is_some_and(here) {
                    self.data.remove_ref(pk);
                    if let Some(source) = self.sources.get_mut(&old) {
                        source.candidates -= 1;
                    }
                }
                continue;
            }
            let pk = pk.to_pk();
            let before = self.data_rows(&pk);
            let mut after = before.clone();
            after.retain(|candidate| !here(&candidate.location));
            if after.len() != before.len() {
                let delete = self.deleted(&pk);
                self.update(&pk, before, after, delete)?;
            }
        }
        let bits = &self.global.sources[&old];
        let picked = bits.pick(kept);
        if picked.count_live() != bits.count_live() {
            return Err(error("reclaim omits a live row"));
        }
        let mut renamed = 0;
        if let Some(id) = new {
            for ((row, pk), target) in rows.enumerate().zip(target.iter()) {
                let Some(target) = target else {
                    continue;
                };
                let here = |at: &&mut RowLocation| at.source == old && at.row == row;
                let at = match self.data.get_mut_ref(pk).filter(here) {
                    Some(at) => Some(at),
                    None => self
                        .extra
                        .get_mut_ref(pk)
                        .and_then(|rows| rows.iter_mut().find(here)),
                };
                if let Some(at) = at {
                    at.source = id;
                    at.row = target;
                    renamed += 1;
                }
            }
        }
        let source = self
            .sources
            .remove(&old)
            .ok_or_else(|| error("unknown reclaim source"))?;
        if renamed != source.candidates {
            return Err(error("reclaim misses candidate primary keys"));
        }
        self.global.sources.remove(&old);
        let locals: Vec<_> = self
            .local
            .range((old, 0)..=(old, PartitionId::MAX))
            .map(|(key, _)| *key)
            .collect();
        for key in locals {
            let Some(local) = self.local.remove(&key) else {
                continue;
            };
            let bitmap = local.bitmap.pick(kept);
            if bitmap.count_live() != local.live {
                return Err(error("reclaim omits a partition-live row"));
            }
            if let Some(id) = new {
                let live = local.live;
                self.local.insert((id, key.1), LocalBits { bitmap, live });
            }
        }
        let shadows: Vec<_> = self
            .shadows
            .range((old, 0)..=(old, PartitionId::MAX))
            .map(|(key, _)| *key)
            .collect();
        for key in shadows {
            let Some(words) = self.shadows.remove(&key) else {
                continue;
            };
            let mut moved = SparseWords::new();
            for (&word, &bits) in words.iter() {
                let mut rest = bits;
                while rest != 0 {
                    let row = word * 64 + rest.trailing_zeros() as usize;
                    rest &= rest - 1;
                    let target = target
                        .get(row)
                        .ok_or_else(|| error("reclaim drops a shadowed row"))?;
                    *moved.entry(target / 64).or_default() |= 1 << (target % 64);
                }
            }
            if let Some(id) = new {
                self.shadows.insert((id, key.1), Arc::new(moved));
            }
        }
        if let Some(id) = new {
            self.sources.insert(id, source);
            self.global.sources.insert(id, picked);
        }
        super::replace_in_order(&mut self.global.source_order, old, new);
        for (rank, id) in self.global.source_order.iter().enumerate() {
            self.sources
                .get_mut(id)
                .ok_or_else(|| error("replacement source missing"))?
                .rank = rank;
        }
        Ok(())
    }

    pub(super) fn is_sparse(&self) -> bool {
        self.data.is_sparse() || self.extra.is_sparse() || self.committed_deletes.is_sparse()
    }

    pub(super) fn shrink_sparse(&mut self) {
        self.data.shrink_sparse();
        self.extra.shrink_sparse();
        if self.committed_deletes.is_sparse() {
            committed_mut(&mut self.committed_deletes).shrink_sparse();
        }
    }

    #[cfg(all(test, feature = "fault-injection"))]
    pub(super) fn index_capacity(&self) -> usize {
        self.data.capacity()
    }

    pub fn gc_committed_before(&mut self, minimum: Option<u64>) -> Result<()> {
        let removed = self
            .committed_deletes
            .select(|seq| minimum.is_none_or(|min| *seq < min));
        for batch in removed.batches(usize::MAX) {
            self.forget_deletes(batch)?;
        }
        // 删除重负载后不能让已过期表长期保留峰值桶容量。
        if self.committed_deletes.is_sparse() {
            committed_mut(&mut self.committed_deletes).shrink_sparse();
        }
        Ok(())
    }

    /// 移除已提交的删除记录；序号已变的不动。
    pub(crate) fn forget_deletes(
        &mut self,
        removed: crate::data::PkEntriesBatch<'_, u64>,
    ) -> Result<()> {
        for (pk, seq) in removed.iter() {
            if self.locations_ref(pk).any(|row| row.seq < seq) {
                return Err(error("delete GC could revive a physical candidate"));
            }
        }
        for (pk, seq) in removed.iter() {
            if self.committed_deletes.get_ref(pk) != Some(&seq) {
                continue;
            }
            // 已没有任何数据行的主键不影响有效位，不必逐个走更新。
            if self.data.get_ref(pk).is_none() {
                committed_mut(&mut self.committed_deletes).remove_ref(pk);
                continue;
            }
            let pk = pk.to_pk();
            let old = self.data_rows(&pk);
            let old_delete = self.deleted(&pk);
            committed_mut(&mut self.committed_deletes).remove(&pk);
            self.update(&pk, old.clone(), old, old_delete)?;
        }
        Ok(())
    }

    pub fn latest_data(&self, pk: &Pk) -> Option<RowLocation> {
        self.data.get(pk).copied()
    }

    pub fn visible_data(&self, pk: &Pk, selected: Option<&[PartitionId]>) -> Option<RowLocation> {
        let winner = self
            .winners(&self.data_rows(pk))
            .into_iter()
            .filter(|winner| selected.is_none_or(|parts| parts.contains(&winner.row.partition)))
            .max_by_key(|winner| winner.priority())?;
        self.deleted(pk)
            .is_none_or(|seq| seq <= winner.row.location.seq)
            .then_some(winner.row.location)
    }

    pub fn snapshot(&self, selected: Option<&[PartitionId]>) -> VisibilitySnapshot {
        let Some(selected) = selected else {
            return self.global.clone();
        };
        if selected.is_empty() {
            return VisibilitySnapshot {
                sources: BTreeMap::new(),
                empty_sources: self
                    .global
                    .sources
                    .iter()
                    .map(|(id, bits)| (*id, bits.len))
                    .collect(),
                source_order: self.global.source_order.clone(),
                live_count: 0,
            };
        }
        let mut result = VisibilitySnapshot {
            sources: BTreeMap::new(),
            empty_sources: BTreeMap::new(),
            source_order: self.global.source_order.clone(),
            live_count: 0,
        };
        for &source in &self.global.source_order {
            if selected.len() == 1 {
                if let Some(bits) = self.local.get(&(source, selected[0])) {
                    result.live_count += bits.live;
                    result.sources.insert(source, bits.bitmap.clone());
                } else {
                    result
                        .empty_sources
                        .insert(source, self.global.sources[&source].len);
                }
                continue;
            }
            let mut bits = SourceBits::new(self.global.sources[&source].len);
            for ((_, part), local) in self.local.range((source, 0)..=(source, u32::MAX)) {
                if selected.contains(part) {
                    for (word, local) in Arc::make_mut(&mut bits.bits)
                        .iter_mut()
                        .zip(local.bitmap.bits.iter())
                    {
                        *word |= local;
                    }
                }
            }
            for ((_, part), shadow) in self.shadows.range((source, 0)..=(source, u32::MAX)) {
                if selected.contains(part) {
                    for (&word, &shadow) in shadow.iter() {
                        Arc::make_mut(&mut bits.bits)[word] &= !shadow;
                    }
                }
            }
            result.live_count += bits.count_live();
            result.sources.insert(source, bits);
        }
        result
    }

    /// 3.x `_search_sparse` 的分区语义（0030），与上面的稠密语义不同：先在全部分区上判版本（全局有效位），
    /// 再按选择集剪枝，所以被其他分区新版本遮住的旧版本不露出。选中分区的已提交 segment 即使没有有效行
    /// 也保留，3.x 照样为它建倒排并校验其中的行；未选中分区的 segment 不建。
    pub fn sparse_snapshot(&self, selected: &[PartitionId]) -> VisibilitySnapshot {
        let mut result = VisibilitySnapshot {
            sources: BTreeMap::new(),
            empty_sources: BTreeMap::new(),
            source_order: self.global.source_order.clone(),
            live_count: 0,
        };
        for &source in &self.global.source_order {
            let global = &self.global.sources[&source];
            let bits = match self.source_partition(source) {
                Some(part) if !selected.contains(&part) => {
                    result.empty_sources.insert(source, global.len);
                    continue;
                }
                Some(_) => global.clone(),
                // MemTable 的一个源含多个分区的行：全局赢家一定也是它所在分区内的赢家。
                None => {
                    let mut bits = SourceBits::new(global.len);
                    for ((_, part), local) in self.local.range((source, 0)..=(source, u32::MAX)) {
                        if selected.contains(part) {
                            for (word, local) in Arc::make_mut(&mut bits.bits)
                                .iter_mut()
                                .zip(local.bitmap.bits.iter())
                            {
                                *word |= local;
                            }
                        }
                    }
                    bits.intersect(global);
                    bits
                }
            };
            result.live_count += bits.count_live();
            result.sources.insert(source, bits);
        }
        result
    }

    pub fn stats(&self) -> PartitionVisibilityStats {
        PartitionVisibilityStats {
            keys: self.data.len(),
            relations: self.shadows.len(),
            shadow_words: self.shadows.values().map(|words| words.len()).sum(),
            local_masks: self.local.len(),
            ..self.stats
        }
    }
}

fn error(message: &str) -> PartitionVisibilityError {
    PartitionVisibilityError(message.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(source: SourceId, row: usize, seq: u64, partition: PartitionId) -> PartitionRow {
        PartitionRow {
            partition,
            location: RowLocation { source, row, seq },
        }
    }

    /// 0052 支柱 1.1（变异检查 1）：跨源同 `_seq` 平局依赖旧 rank 决定 old_winners；
    /// 替换后未改动源的 rank 前移导致胜负翻转时，必须按 old_ranks 清理旧全局位与 shadow 关系。
    #[test]
    fn replace_sources_uses_old_ranks_for_duplicate_seq_ties() {
        let mut vis = PartitionVisibility::default();
        let s0 = SourceId(1);
        let s1 = SourceId(2);
        let s2 = SourceId(3);
        vis.register_source(s0, 2, SourceKind::Immutable(1))
            .unwrap();
        vis.register_source(s1, 2, SourceKind::Immutable(2))
            .unwrap();
        let pk = Pk::Int64(42);
        // s0 (rank 0, row 1) 与 s1 (rank 1, row 0) 同 seq=10：旧 rank 下 s0 胜出。
        // 若误用更新后的 rank（s1 变为 rank 0）计算 old_winners，会因 row 0 < row 1 误判 s1 原先就是
        // 全局赢家，导致 s1 的全局位永不置 1 且 shadow 残留。
        vis.insert(pk.clone(), row(s0, 1, 10, 1)).unwrap();
        vis.insert(pk.clone(), row(s1, 0, 10, 2)).unwrap();

        let snap_before = vis.snapshot(None);
        assert_eq!(snap_before.live_count, 1);
        assert!(snap_before.sources[&s0].get(1));
        assert!(!snap_before.sources[&s1].get(0));
        let both_before = vis.snapshot(Some(&[1, 2]));
        assert_eq!(both_before.live_count, 1);
        assert!(both_before.sources[&s0].get(1));
        assert!(!both_before.sources[&s1].get(0));

        // 用 s2 替换 s0，并把 s2 排在 s1 之后：新 rank 为 s1=0, s2=1，胜负翻转为 s1 胜出。
        vis.replace_sources(
            &[SourceReplacement {
                source: s0,
                rows: vec![
                    (Pk::Int64(999), 0, None),
                    (
                        pk.clone(),
                        1,
                        Some(RowLocation {
                            source: s2,
                            row: 0,
                            seq: 10,
                        }),
                    ),
                ],
            }],
            &[(s2, 1, SourceKind::Immutable(1))],
            &[s1, s2],
            Removal::Replace,
        )
        .unwrap();

        let snap_after = vis.snapshot(None);
        assert_eq!(snap_after.live_count, 1);
        assert!(!snap_after.sources.contains_key(&s0));
        assert!(snap_after.sources[&s1].get(0));
        assert!(!snap_after.sources[&s2].get(0));
        assert_eq!(
            vis.visible_data(&pk, None),
            Some(RowLocation {
                source: s1,
                row: 0,
                seq: 10,
            })
        );
        // 单分区 1 选择集仍可见 s2[0]；跨分区 [1, 2] 选择集仅见 s1[0]，s2[0] 被阴影屏蔽。
        let only_p1 = vis.snapshot(Some(&[1]));
        assert_eq!(only_p1.live_count, 1);
        assert!(only_p1.sources[&s2].get(0));
        let both_after = vis.snapshot(Some(&[1, 2]));
        assert_eq!(both_after.live_count, 1);
        assert!(both_after.sources[&s1].get(0));
        assert!(!both_after.sources[&s2].get(0));
    }

    /// 0052 支柱 1.1：各类非法输入均在变更前拒绝，PartitionVisibility 状态一字未改。
    #[test]
    fn replace_sources_rejects_invalid_inputs_atomically() {
        let mut vis = PartitionVisibility::default();
        let s0 = SourceId(1);
        let s1 = SourceId(2);
        let out = SourceId(3);
        vis.register_source(s0, 2, SourceKind::Immutable(1))
            .unwrap();
        vis.register_source(s1, 1, SourceKind::Immutable(2))
            .unwrap();
        let pk_a = Pk::VarChar("a".into());
        let pk_b = Pk::VarChar("b".into());
        vis.insert(pk_a.clone(), row(s0, 0, 1, 1)).unwrap();
        vis.insert(pk_b.clone(), row(s0, 1, 2, 1)).unwrap();
        vis.insert(pk_a.clone(), row(s1, 0, 3, 2)).unwrap();

        type SnapState = (
            usize,
            Vec<SourceId>,
            BTreeMap<SourceId, (usize, Vec<u64>)>,
            BTreeMap<SourceId, usize>,
        );
        fn snap_state(s: VisibilitySnapshot) -> SnapState {
            let bits = s
                .sources
                .into_iter()
                .map(|(id, b)| (id, (b.len, (*b.bits).clone())))
                .collect();
            (s.live_count, s.source_order, bits, s.empty_sources)
        }

        let before_global = snap_state(vis.snapshot(None));
        let before_p1 = snap_state(vis.snapshot(Some(&[1])));
        let before_p2 = snap_state(vis.snapshot(Some(&[2])));
        let before_stats = vis.stats();

        type Case = (
            Vec<SourceReplacement>,
            Vec<(SourceId, usize, SourceKind)>,
            Vec<SourceId>,
        );
        let cases: Vec<Case> = vec![
            // 重复输入行
            (
                vec![SourceReplacement {
                    source: s0,
                    rows: vec![
                        (
                            pk_a.clone(),
                            0,
                            Some(RowLocation {
                                source: out,
                                row: 0,
                                seq: 1,
                            }),
                        ),
                        (
                            pk_b.clone(),
                            0,
                            Some(RowLocation {
                                source: out,
                                row: 1,
                                seq: 2,
                            }),
                        ),
                    ],
                }],
                vec![(out, 2, SourceKind::Immutable(1))],
                vec![out, s1],
            ),
            // 重复目标行
            (
                vec![SourceReplacement {
                    source: s0,
                    rows: vec![
                        (
                            pk_a.clone(),
                            0,
                            Some(RowLocation {
                                source: out,
                                row: 0,
                                seq: 1,
                            }),
                        ),
                        (
                            pk_b.clone(),
                            1,
                            Some(RowLocation {
                                source: out,
                                row: 0,
                                seq: 2,
                            }),
                        ),
                    ],
                }],
                vec![(out, 2, SourceKind::Immutable(1))],
                vec![out, s1],
            ),
            // 目标行未覆盖全量输出行
            (
                vec![SourceReplacement {
                    source: s0,
                    rows: vec![
                        (
                            pk_a.clone(),
                            0,
                            Some(RowLocation {
                                source: out,
                                row: 0,
                                seq: 1,
                            }),
                        ),
                        (
                            pk_b.clone(),
                            1,
                            Some(RowLocation {
                                source: out,
                                row: 1,
                                seq: 2,
                            }),
                        ),
                    ],
                }],
                vec![(out, 3, SourceKind::Immutable(1))],
                vec![out, s1],
            ),
            // 遗漏未删除的分区赢家
            (
                vec![SourceReplacement {
                    source: s0,
                    rows: vec![
                        (
                            pk_a.clone(),
                            0,
                            Some(RowLocation {
                                source: out,
                                row: 0,
                                seq: 1,
                            }),
                        ),
                        (pk_b.clone(), 1, None),
                    ],
                }],
                vec![(out, 1, SourceKind::Immutable(1))],
                vec![out, s1],
            ),
            // 改变行身份（seq 不符）
            (
                vec![SourceReplacement {
                    source: s0,
                    rows: vec![
                        (
                            pk_a.clone(),
                            0,
                            Some(RowLocation {
                                source: out,
                                row: 0,
                                seq: 99,
                            }),
                        ),
                        (
                            pk_b.clone(),
                            1,
                            Some(RowLocation {
                                source: out,
                                row: 1,
                                seq: 2,
                            }),
                        ),
                    ],
                }],
                vec![(out, 2, SourceKind::Immutable(1))],
                vec![out, s1],
            ),
            // 漏报候选主键
            (
                vec![SourceReplacement {
                    source: s0,
                    rows: vec![
                        (
                            Pk::VarChar("wrong".into()),
                            0,
                            Some(RowLocation {
                                source: out,
                                row: 0,
                                seq: 1,
                            }),
                        ),
                        (
                            pk_b.clone(),
                            1,
                            Some(RowLocation {
                                source: out,
                                row: 1,
                                seq: 2,
                            }),
                        ),
                    ],
                }],
                vec![(out, 2, SourceKind::Immutable(1))],
                vec![out, s1],
            ),
        ];

        for (i, (inputs, outputs, order)) in cases.iter().enumerate() {
            assert!(
                vis.replace_sources(inputs, outputs, order, Removal::Replace)
                    .is_err(),
                "case {i} must fail"
            );
            assert_eq!(
                snap_state(vis.snapshot(None)),
                before_global,
                "case {i} mutated global"
            );
            assert_eq!(
                snap_state(vis.snapshot(Some(&[1]))),
                before_p1,
                "case {i} mutated p1"
            );
            assert_eq!(
                snap_state(vis.snapshot(Some(&[2]))),
                before_p2,
                "case {i} mutated p2"
            );
            assert_eq!(vis.stats(), before_stats, "case {i} mutated stats");
        }
    }
}
