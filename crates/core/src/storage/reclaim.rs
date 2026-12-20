//! 大量删除后单个数据文件的原位回收：阈值、可回收行的判定、保序重写的准备与校验（决策 0056）。

use std::path::Path;

use crate::collection::Chunk;
use crate::data::Pk;
use crate::error::{EngineError, Result};
use crate::schema::CollectionSchema;
use crate::storage::compaction::{self, Input, Prepared, primary};

/// 每取一次状态读锁核对的行数：读锁期间写入要等待，分批使单次持锁保持在毫秒以内。
pub(crate) const CHECK_ROWS: usize = 8192;

/// 入选阈值：可回收行同时达到文件行数的 `percent`% 与 `min_rows`。只有测试构建会改它。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Policy {
    pub percent: usize,
    pub min_rows: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            percent: 30,
            min_rows: 10_000,
        }
    }
}

impl Policy {
    pub fn reached(self, reclaimable: usize, rows: usize) -> bool {
        reclaimable > 0
            && reclaimable >= self.min_rows
            && reclaimable.saturating_mul(100) >= rows.saturating_mul(self.percent)
    }
}

fn storage(reason: &str) -> EngineError {
    EngineError::Storage(reason.to_owned())
}

/// 失效行数：可回收行必然失效，所以它是可回收行数的上界。
pub(crate) fn dead_rows<'a>(chunks: impl Iterator<Item = &'a Chunk>) -> (usize, usize) {
    chunks.fold((0, 0), |(dead, rows), chunk| {
        let n = chunk.data.seqs.len();
        (dead + n - chunk.live_rows(), rows + n)
    })
}

/// 待核对的一行：物理行号、主键、`_seq`。
pub(crate) type Row = (usize, Pk, u64);

/// 逐行判定 `input` 的失效行能否回收；`deleted` 回答一批行是否各有序号更大的已提交删除。
/// 返回各物理行是否去掉；达不到阈值时为 `None`，并在剩余行全部可回收也不够时提前停止。
pub(crate) fn reclaimable(
    input: &Input,
    pk_pos: usize,
    policy: Policy,
    cancelled: impl Fn() -> bool,
    mut deleted: impl FnMut(&[Row]) -> Result<Vec<bool>>,
) -> Result<Option<Vec<bool>>> {
    let (mut undecided, rows) = dead_rows(input.chunks.iter());
    if !policy.reached(undecided, rows) {
        return Ok(None);
    }
    let mut dropped = vec![false; rows];
    let mut found = 0;
    let mut batch: Vec<Row> = Vec::with_capacity(CHECK_ROWS);
    let mut settle = |batch: &mut Vec<Row>, dropped: &mut Vec<bool>| -> Result<bool> {
        if cancelled() {
            return Err(EngineError::Closed);
        }
        for ((row, _, _), hit) in batch.iter().zip(deleted(batch)?) {
            dropped[*row] = hit;
            found += usize::from(hit);
        }
        undecided -= batch.len();
        batch.clear();
        Ok(policy.reached(found + undecided, rows))
    };
    let mut physical = 0;
    for chunk in &input.chunks {
        if chunk.row_start != physical {
            return Err(storage("reclaim input blocks are not contiguous"));
        }
        for (row, &seq) in chunk.data.seqs.iter().enumerate() {
            if chunk.is_live(row) {
                continue;
            }
            batch.push((physical + row, primary(chunk, pk_pos, row)?, seq));
            if batch.len() == CHECK_ROWS && !settle(&mut batch, &mut dropped)? {
                return Ok(None);
            }
        }
        physical += chunk.data.seqs.len();
    }
    Ok(settle(&mut batch, &mut dropped)?.then_some(dropped))
}

/// 文件名的 `_seq` 范围须覆盖内容（0002 约束 2）；不覆盖的文件不回收。
pub(crate) fn name_covers(input: &Input) -> bool {
    compaction::sequence_range(&input.relative).is_ok_and(|(min, max)| {
        input
            .chunks
            .iter()
            .flat_map(|chunk| &chunk.data.seqs)
            .all(|seq| (min..=max).contains(seq))
    })
}

/// 各物理行在输出中的行号。按 4 字节存：它与输出同时存活，大文件上 `Option<usize>` 会明显抬高峰值内存。
#[derive(Debug, Default)]
pub(crate) struct Targets(Vec<u32>);

impl Targets {
    const DROPPED: u32 = u32::MAX;

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn get(&self, row: usize) -> Option<usize> {
        self.0
            .get(row)
            .filter(|target| **target != Self::DROPPED)
            .map(|target| *target as usize)
    }

    pub fn iter(&self) -> impl Iterator<Item = Option<usize>> + '_ {
        (0..self.len()).map(|row| self.get(row))
    }
}

/// 只由不可变输入推出的行映射：各物理行在输出中的行号，以及它的逆映射（升序的物理行号）。
#[derive(Debug)]
pub(crate) struct Mapping {
    pub target: Targets,
    pub kept: Vec<u32>,
}

/// 按原物理行序写出未去掉的行，至多一个输出；并在锁外校验输出与输入逐行一致。
pub(crate) fn prepare(
    dir: &Path,
    schema: &CollectionSchema,
    input: Input,
    dropped: &[bool],
    cancelled: impl Fn() -> bool,
) -> Result<(Prepared, Mapping)> {
    let pk_pos = schema
        .primary_position()
        .ok_or_else(|| storage("reclaim schema has no primary key"))?;
    if input.rows() != dropped.len() {
        return Err(storage("reclaim input row count changed"));
    }
    // 行号都小于总行数，总行数能放进 u32 且不等于哨兵时各行号也是。
    if dropped.len() >= Targets::DROPPED as usize {
        return Err(storage("reclaim input has too many rows"));
    }
    let count = dropped.iter().filter(|dropped| !**dropped).count();
    let mut mapping = Mapping {
        target: Targets(Vec::with_capacity(dropped.len())),
        kept: Vec::with_capacity(count),
    };
    let mut retained = Vec::with_capacity(count);
    for (block, chunk) in input.chunks.iter().enumerate() {
        for (row, &seq) in chunk.data.seqs.iter().enumerate() {
            let physical = mapping.target.len();
            if dropped[physical] {
                mapping.target.0.push(Targets::DROPPED);
                continue;
            }
            mapping.target.0.push(mapping.kept.len() as u32);
            mapping.kept.push(physical as u32);
            retained.push((seq, 0, block, row, physical));
        }
    }
    let prepared = compaction::materialize(
        dir,
        schema,
        vec![input],
        &retained,
        retained.len().max(1),
        true,
        cancelled,
    )?;
    verify(&prepared, &retained, pk_pos)?;
    Ok((prepared, mapping))
}

fn verify(prepared: &Prepared, retained: &[compaction::Retained], pk_pos: usize) -> Result<()> {
    let [input] = prepared.inputs.as_slice() else {
        return Err(storage("reclaim expects one input"));
    };
    let outputs = prepared
        .outputs
        .iter()
        .flat_map(|output| &output.pieces)
        .flat_map(|piece| {
            let key = piece.data.columns.get(pk_pos);
            piece
                .data
                .seqs
                .iter()
                .enumerate()
                .map(move |(row, seq)| (*seq, key.and_then(|column| column.pk_ref(row))))
        });
    let mut rows = 0;
    for ((seq, pk), &(from, _, block, row, _)) in outputs.zip(retained) {
        let source = input.chunks[block]
            .data
            .columns
            .get(pk_pos)
            .and_then(|column| column.pk_ref(row));
        if pk.is_none() || pk != source || seq != from {
            return Err(storage("reclaim output differs from input"));
        }
        rows += 1;
    }
    let total: usize = prepared.outputs.iter().map(|output| output.rows()).sum();
    if rows != retained.len() || total != retained.len() {
        return Err(storage("reclaim output row count differs"));
    }
    Ok(())
}
