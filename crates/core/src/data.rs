//! 列式数据：写入输入、存储列与读取结果。

use serde_json::{Map, Value};

use crate::error::{EngineError, Result, py_repr};
use crate::schema::{DataType, FieldSchema};
use crate::storage::visibility::SourceBits;

pub(crate) mod array;
mod float_buf;
pub mod sparse;
pub use array::ArrayData;
pub use float_buf::FloatBuf;
pub use sparse::SparseData;

/// 列空值独立于行的删除有效位；全部有效的列不持有此对象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Validity(SourceBits);

impl Validity {
    pub fn from_bools(values: &[bool]) -> Self {
        Self(SourceBits::from_live(values))
    }

    pub fn len(&self) -> usize {
        self.0.len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, row: usize) -> bool {
        self.0.get(row)
    }

    pub(crate) fn bits(&self) -> &SourceBits {
        &self.0
    }
}

/// 主键值。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Pk {
    Int64(i64),
    VarChar(String),
}

/// 借用列中主键的查找键：逐行更新大表时不复制字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PkRef<'a> {
    Int64(i64),
    VarChar(&'a str),
}

impl PkRef<'_> {
    pub(crate) fn to_pk(self) -> Pk {
        match self {
            Self::Int64(k) => Pk::Int64(k),
            Self::VarChar(k) => Pk::VarChar(k.to_owned()),
        }
    }
}

/// 写入时一列的原始值。按值的种类区分（对应 3.x 解码后的 Python 值类型），
/// 字段类型的检查与转换在引擎里做，与 3.x 的 `validate_record` 一致。
#[derive(Debug, Clone, PartialEq)]
pub enum InputValues {
    /// 每个父行是一个标量元素列；None 是父 null，子列自己的有效位表示元素 null。
    Array(Vec<Option<InputValues>>),
    Null(usize),
    JsonValues(Vec<Value>),
    Nullable {
        values: Box<InputValues>,
        validity: Validity,
    },
    Bool(Vec<bool>),
    /// proto 的 int_data / long_data。
    Int(Vec<i64>),
    /// proto 的 float_data（已扩展为 f64）/ double_data。
    Float(Vec<f64>),
    Str(Vec<String>),
    /// proto 的 json_data：每行一段 JSON 文本。
    Json(Vec<Vec<u8>>),
    FloatVector {
        dim: usize,
        values: Vec<f32>,
    },
    /// 每行解码后的 `(维度, 权重)`，按 3.x `bytes_to_sparse` 的 dict 语义，尚未校验。
    SparseFloatVector(Vec<Vec<(u32, f32)>>),
}

impl InputValues {
    pub fn values(&self) -> &Self {
        match self {
            Self::Nullable { values, .. } => values,
            _ => self,
        }
    }

    pub fn is_null(&self, row: usize) -> bool {
        match self {
            Self::Array(rows) => rows[row].is_none(),
            Self::Null(_) => true,
            Self::Nullable { validity, .. } => !validity.get(row),
            _ => false,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Array(rows) => rows.len(),
            Self::Null(n) => *n,
            Self::JsonValues(values) => values.len(),
            Self::Nullable { values, .. } => values.len(),
            Self::Bool(v) => v.len(),
            Self::Int(v) => v.len(),
            Self::Float(v) => v.len(),
            Self::Str(v) => v.len(),
            Self::Json(v) => v.len(),
            Self::FloatVector { dim, values } => values.len().checked_div(*dim).unwrap_or(0),
            Self::SparseFloatVector(rows) => rows.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 名为 `$meta` 的列承载动态字段（每行一个 JSON 对象）；动态 collection 中不在 schema 里的
/// 其他列也作为动态字段。列按请求中的顺序排列：同名动态 key 以后出现者为准，与 3.x 一致。
pub const META_FIELD: &str = "$meta";

#[derive(Debug, Clone, PartialEq)]
pub struct InsertBatch {
    pub num_rows: usize,
    pub columns: Vec<(String, InputValues)>,
}

/// 条目是否少于容量的四分之一：值得收缩，且收缩后不会马上再满足。
pub(crate) fn is_sparse<K, V>(map: &std::collections::HashMap<K, V>) -> bool {
    map.len() < map.capacity() / 4
}

/// 按主键类型保存键，避免 Int64 条目承担 String 变体的空间；不改变两类键的区分。
#[derive(Debug, Clone)]
pub(crate) struct PkMap<V> {
    ints: std::collections::HashMap<i64, V>,
    strings: std::collections::HashMap<String, V>,
}

impl<V> Default for PkMap<V> {
    fn default() -> Self {
        Self {
            ints: std::collections::HashMap::new(),
            strings: std::collections::HashMap::new(),
        }
    }
}

impl<V> PkMap<V> {
    pub(crate) fn clear(&mut self) {
        self.ints.clear();
        self.strings.clear();
    }
    pub(crate) fn get(&self, key: &Pk) -> Option<&V> {
        match key {
            Pk::Int64(k) => self.ints.get(k),
            Pk::VarChar(k) => self.strings.get(k.as_str()),
        }
    }
    pub(crate) fn get_mut(&mut self, key: &Pk) -> Option<&mut V> {
        match key {
            Pk::Int64(k) => self.ints.get_mut(k),
            Pk::VarChar(k) => self.strings.get_mut(k.as_str()),
        }
    }
    pub(crate) fn insert(&mut self, key: Pk, value: V) -> Option<V> {
        match key {
            Pk::Int64(k) => self.ints.insert(k, value),
            Pk::VarChar(k) => self.strings.insert(k, value),
        }
    }
    pub(crate) fn remove(&mut self, key: &Pk) -> Option<V> {
        match key {
            Pk::Int64(k) => self.ints.remove(k),
            Pk::VarChar(k) => self.strings.remove(k.as_str()),
        }
    }
    pub(crate) fn get_ref(&self, key: PkRef<'_>) -> Option<&V> {
        match key {
            PkRef::Int64(k) => self.ints.get(&k),
            PkRef::VarChar(k) => self.strings.get(k),
        }
    }
    pub(crate) fn get_mut_ref(&mut self, key: PkRef<'_>) -> Option<&mut V> {
        match key {
            PkRef::Int64(k) => self.ints.get_mut(&k),
            PkRef::VarChar(k) => self.strings.get_mut(k),
        }
    }
    pub(crate) fn remove_ref(&mut self, key: PkRef<'_>) -> Option<V> {
        match key {
            PkRef::Int64(k) => self.ints.remove(&k),
            PkRef::VarChar(k) => self.strings.remove(k),
        }
    }
    pub(crate) fn len(&self) -> usize {
        self.ints.len() + self.strings.len()
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.ints.is_empty() && self.strings.is_empty()
    }
    pub(crate) fn is_sparse(&self) -> bool {
        is_sparse(&self.ints) || is_sparse(&self.strings)
    }
    /// 空置时收缩到条目数；哈希表移除条目后不会自己归还空间。
    pub(crate) fn shrink_sparse(&mut self) {
        if self.is_sparse() {
            self.ints.shrink_to_fit();
            self.strings.shrink_to_fit();
        }
    }
    #[cfg(all(test, feature = "fault-injection"))]
    pub(crate) fn capacity(&self) -> usize {
        self.ints.capacity() + self.strings.capacity()
    }
    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.ints.values().chain(self.strings.values())
    }
    pub(crate) fn into_entries(self) -> impl Iterator<Item = (Pk, V)> {
        self.ints
            .into_iter()
            .map(|(key, value)| (Pk::Int64(key), value))
            .chain(
                self.strings
                    .into_iter()
                    .map(|(key, value)| (Pk::VarChar(key), value)),
            )
    }
    pub(crate) fn reserve(&mut self, kind: DataType, additional: usize) {
        match kind {
            DataType::Int64 => self.ints.reserve(additional),
            DataType::VarChar => self.strings.reserve(additional),
            // 仅在 CollectionSchema 校验主键类型之后调用。
            _ => unreachable!("validated primary key is Int64 or VarChar"),
        }
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = (PkRef<'_>, &V)> {
        self.ints
            .iter()
            .map(|(key, value)| (PkRef::Int64(*key), value))
            .chain(
                self.strings
                    .iter()
                    .map(|(key, value)| (PkRef::VarChar(key.as_str()), value)),
            )
    }
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&V) -> bool) {
        self.ints.retain(|_, value| keep(value));
        self.strings.retain(|_, value| keep(value));
    }
    /// 满足条件的条目按主键类型分别复制出来；Int64 条目 16 字节，不按 `Pk` 的 24 字节占位。
    pub(crate) fn select(&self, pick: impl Fn(&V) -> bool) -> PkEntries<V>
    where
        V: Copy,
    {
        PkEntries {
            ints: self
                .ints
                .iter()
                .filter(|(_, value)| pick(value))
                .map(|(key, value)| (*key, *value))
                .collect(),
            strings: self
                .strings
                .iter()
                .filter(|(_, value)| pick(value))
                .map(|(key, value)| (key.clone(), *value))
                .collect(),
        }
    }
    /// 两张哈希表自身的字节数（桶数组与控制字节）加上键字符串的堆空间，不含分配器的取整。
    pub fn table_bytes(&self) -> usize {
        hash_table_bytes::<i64, V>(self.ints.capacity())
            + hash_table_bytes::<String, V>(self.strings.capacity())
            + self.strings.keys().map(String::capacity).sum::<usize>()
    }
}

impl PkMap<u64> {
    /// 按序号取大并入一条。
    pub(crate) fn insert_max(&mut self, key: &Pk, seq: u64) {
        let slot = match key {
            Pk::Int64(k) => self.ints.entry(*k).or_insert(seq),
            Pk::VarChar(k) => match self.strings.get_mut(k.as_str()) {
                Some(slot) => slot,
                None => {
                    self.strings.insert(k.clone(), seq);
                    return;
                }
            },
        };
        *slot = (*slot).max(seq);
    }

    /// 按序号取大并入整张表，键按值移入、不复制；本表为空时直接接过对方的表。
    pub(crate) fn merge_max(&mut self, other: PkMap<u64>) {
        if self.is_empty() {
            *self = other;
            return;
        }
        self.ints.reserve(other.ints.len());
        self.strings.reserve(other.strings.len());
        for (key, seq) in other.ints {
            let slot = self.ints.entry(key).or_insert(seq);
            *slot = (*slot).max(seq);
        }
        for (key, seq) in other.strings {
            let slot = self.strings.entry(key).or_insert(seq);
            *slot = (*slot).max(seq);
        }
    }
}

/// 标准库哈希表（hashbrown）在给定容量下申请的字节数：桶数是 2 的幂，桶数不少于 8 时装载上限为 7/8，
/// 每个桶一个条目加一个控制字节，另有一组尾部控制字节（按 SSE2 的 16 字节计，其他平台为 8，相差可忽略）。
pub fn hash_table_bytes<K, V>(capacity: usize) -> usize {
    if capacity == 0 {
        return 0;
    }
    let buckets = if capacity < 8 {
        (capacity + 1).next_power_of_two()
    } else {
        (capacity * 8 / 7).next_power_of_two()
    };
    buckets * std::mem::size_of::<(K, V)>() + buckets + 16
}

/// [`PkMap::select`] 的结果：按主键类型分开存放，分批处理时逐批取用。
#[derive(Debug, Default)]
pub(crate) struct PkEntries<V> {
    pub(crate) ints: Vec<(i64, V)>,
    pub(crate) strings: Vec<(String, V)>,
}

/// [`PkEntries`] 的一批。
#[derive(Debug, Clone, Copy)]
pub(crate) enum PkEntriesBatch<'a, V> {
    Ints(&'a [(i64, V)]),
    Strings(&'a [(String, V)]),
}

impl<V> PkEntries<V> {
    pub(crate) fn len(&self) -> usize {
        self.ints.len() + self.strings.len()
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.ints.is_empty() && self.strings.is_empty()
    }
    /// 暂存占用的字节（向量容量加主键字符串的堆空间），用于诊断挑选阶段的瞬时内存。
    pub(crate) fn staged_bytes(&self) -> usize {
        self.ints.capacity() * std::mem::size_of::<(i64, V)>()
            + self.strings.capacity() * std::mem::size_of::<(String, V)>()
            + self
                .strings
                .iter()
                .map(|(key, _)| key.capacity())
                .sum::<usize>()
    }
    pub(crate) fn batches(&self, size: usize) -> impl Iterator<Item = PkEntriesBatch<'_, V>> {
        self.ints
            .chunks(size)
            .map(PkEntriesBatch::Ints)
            .chain(self.strings.chunks(size).map(PkEntriesBatch::Strings))
    }
}

impl<V: Copy> PkEntriesBatch<'_, V> {
    pub(crate) fn iter(&self) -> Box<dyn Iterator<Item = (PkRef<'_>, V)> + '_> {
        match self {
            Self::Ints(entries) => Box::new(
                entries
                    .iter()
                    .map(|(key, value)| (PkRef::Int64(*key), *value)),
            ),
            Self::Strings(entries) => Box::new(
                entries
                    .iter()
                    .map(|(key, value)| (PkRef::VarChar(key.as_str()), *value)),
            ),
        }
    }
}

/// 按字段类型存储的一列。
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnData {
    Array(ArrayData),
    Nullable {
        values: Box<ColumnData>,
        validity: Validity,
    },
    Bool(Vec<bool>),
    Int8(Vec<i8>),
    Int16(Vec<i16>),
    Int32(Vec<i32>),
    Int64(Vec<i64>),
    Float(Vec<f32>),
    Double(Vec<f64>),
    VarChar(Vec<String>),
    /// 校验过的 JSON 文本；持久化读取视图与 Arrow 批使用同一文本（0007）。
    Json(Vec<Vec<u8>>),
    /// 已提交源的各块共享源的连续缓冲区（见 [`FloatBuf`]）。
    FloatVector {
        dim: usize,
        values: FloatBuf,
    },
    /// 每行原样的打包字节（见 [`sparse`]）。
    SparseFloatVector(SparseData),
}

impl ColumnData {
    /// 主键列第 `row` 行的查找键；不是主键类型或越界时为 `None`。
    pub(crate) fn pk_ref(&self, row: usize) -> Option<PkRef<'_>> {
        match self {
            Self::Int64(v) => v.get(row).copied().map(PkRef::Int64),
            Self::VarChar(v) => v.get(row).map(|s| PkRef::VarChar(s)),
            _ => None,
        }
    }

    pub fn values(&self) -> &Self {
        match self {
            Self::Nullable { values, .. } => values,
            _ => self,
        }
    }

    pub fn validity(&self) -> Option<&Validity> {
        match self {
            Self::Nullable { validity, .. } => Some(validity),
            _ => None,
        }
    }

    pub(crate) fn values_mut(&mut self) -> &mut Self {
        match self {
            Self::Nullable { values, .. } => values,
            _ => self,
        }
    }

    pub(crate) fn nulls(field: &FieldSchema, n: usize) -> Self {
        let values = match field.data_type {
            DataType::Bool => Self::Bool(vec![false; n]),
            DataType::Int8 => Self::Int8(vec![0; n]),
            DataType::Int16 => Self::Int16(vec![0; n]),
            DataType::Int32 => Self::Int32(vec![0; n]),
            DataType::Int64 | DataType::Timestamptz => Self::Int64(vec![0; n]),
            DataType::Float => Self::Float(vec![0.0; n]),
            DataType::Double => Self::Double(vec![0.0; n]),
            DataType::VarChar | DataType::Geometry => Self::VarChar(vec![String::new(); n]),
            DataType::Json => Self::Json(vec![b"null".to_vec(); n]),
            DataType::Array => Self::Array(ArrayData::empty_rows(field, n)),
            // nullable 向量的空行与 boost 剥掉同名字段时的输出占位（0026）都走这里。空行的值槽填零：
            // 扫描与范数按行号直接定位，3.x 读 WAL 时也按 n × dim 重塑（0038）。
            DataType::FloatVector => {
                let dim = field_dim(field);
                Self::FloatVector {
                    dim,
                    values: vec![0.0; dim.saturating_mul(n)].into(),
                }
            }
            DataType::SparseFloatVector => Self::SparseFloatVector(SparseData::empty_rows(n)),
        };
        values.with_validity(&vec![false; n])
    }

    pub fn is_null(&self, row: usize) -> bool {
        self.validity().is_some_and(|valid| !valid.get(row))
    }

    pub(crate) fn with_validity(self, valid: &[bool]) -> Self {
        if valid.iter().all(|&value| value) {
            self
        } else {
            Self::Nullable {
                values: Box::new(self),
                validity: Validity::from_bools(valid),
            }
        }
    }

    /// 把 `blank` 为真的行换成空值占位，其余行复制（HybridSearch 里只有经过 boost 的那些路剥掉同名字段）。
    pub(crate) fn blank_rows(&self, field: &FieldSchema, blank: &[bool]) -> Self {
        let mut out = Self::Nullable {
            values: Box::new(Self::empty(field)),
            validity: Validity::from_bools(&[]),
        };
        let null = Self::nulls(field, 1);
        for (row, &b) in blank.iter().enumerate() {
            if b {
                out.push_row(&null, 0);
            } else {
                out.push_row(self, row);
            }
        }
        out
    }

    pub(crate) fn with_capacity(field: &FieldSchema, rows: usize) -> Self {
        match field.data_type {
            DataType::Bool => Self::Bool(Vec::with_capacity(rows)),
            DataType::Int8 => Self::Int8(Vec::with_capacity(rows)),
            DataType::Int16 => Self::Int16(Vec::with_capacity(rows)),
            DataType::Int32 => Self::Int32(Vec::with_capacity(rows)),
            DataType::Int64 | DataType::Timestamptz => Self::Int64(Vec::with_capacity(rows)),
            DataType::Float => Self::Float(Vec::with_capacity(rows)),
            DataType::Double => Self::Double(Vec::with_capacity(rows)),
            DataType::VarChar | DataType::Geometry => Self::VarChar(Vec::with_capacity(rows)),
            DataType::Json => Self::Json(Vec::with_capacity(rows)),
            DataType::Array => Self::Array(ArrayData::with_capacity(field, rows)),
            DataType::FloatVector => Self::FloatVector {
                dim: field_dim(field),
                values: FloatBuf::default(),
            },
            DataType::SparseFloatVector => Self::SparseFloatVector(SparseData::default()),
        }
    }

    pub(crate) fn empty(field: &FieldSchema) -> Self {
        match field.data_type {
            DataType::Bool => Self::Bool(Vec::new()),
            DataType::Int8 => Self::Int8(Vec::new()),
            DataType::Int16 => Self::Int16(Vec::new()),
            DataType::Int32 => Self::Int32(Vec::new()),
            DataType::Int64 | DataType::Timestamptz => Self::Int64(Vec::new()),
            DataType::Float => Self::Float(Vec::new()),
            DataType::Double => Self::Double(Vec::new()),
            DataType::VarChar | DataType::Geometry => Self::VarChar(Vec::new()),
            DataType::Json => Self::Json(Vec::new()),
            DataType::Array => Self::Array(ArrayData::empty_rows(field, 0)),
            DataType::FloatVector => Self::FloatVector {
                dim: field_dim(field),
                values: FloatBuf::default(),
            },
            DataType::SparseFloatVector => Self::SparseFloatVector(SparseData::default()),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Array(values) => values.len(),
            Self::Nullable { values, .. } => values.len(),
            Self::Bool(v) => v.len(),
            Self::Int8(v) => v.len(),
            Self::Int16(v) => v.len(),
            Self::Int32(v) => v.len(),
            Self::Int64(v) => v.len(),
            Self::Float(v) => v.len(),
            Self::Double(v) => v.len(),
            Self::VarChar(v) => v.len(),
            Self::Json(v) => v.len(),
            Self::FloatVector { dim, values } => values.len().checked_div(*dim).unwrap_or(0),
            Self::SparseFloatVector(rows) => rows.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 供 flush 直接构建提交块 `Piece`（非向量列）：空行按 `decode_column` 写入规范零值占位，
    /// 非空 `Array` 行内空子元素同样规范零值填充；`canonicalize_json` 为真时对非空 JSON 行执行规范化（0051）。
    pub(crate) fn push_row_canonical(
        &mut self,
        field: &FieldSchema,
        src: &ColumnData,
        row: usize,
        canonicalize_json: bool,
    ) -> std::result::Result<(), crate::storage::arrow_data::ArrowDataError> {
        if src.is_null(row) {
            if !matches!(self, Self::Nullable { .. }) {
                let n = self.len();
                let previous = std::mem::replace(self, Self::Bool(Vec::new()));
                *self = Self::Nullable {
                    values: Box::new(previous),
                    validity: Validity::from_bools(&vec![true; n]),
                };
            }
            let Self::Nullable { values, validity } = self else {
                unreachable!("converted to Nullable above");
            };
            match values.as_mut() {
                Self::Array(dst) => dst.push_empty_row(),
                Self::Bool(d) => d.push(false),
                Self::Int8(d) => d.push(0),
                Self::Int16(d) => d.push(0),
                Self::Int32(d) => d.push(0),
                Self::Int64(d) => d.push(0),
                Self::Float(d) => d.push(0.0),
                Self::Double(d) => d.push(0.0),
                Self::VarChar(d) => d.push(String::new()),
                Self::Json(d) => d.push(b"null".to_vec()),
                Self::SparseFloatVector(d) => d.push(&[]),
                Self::FloatVector { .. } | Self::Nullable { .. } => {
                    unreachable!(
                        "non-vector canonical push excludes dense vector and nested nullable"
                    )
                }
            }
            validity.0.push(false);
            return Ok(());
        }
        let dst = match self {
            Self::Nullable { values, validity } => {
                validity.0.push(true);
                values.as_mut()
            }
            other => other,
        };
        let src = src.values();
        match (dst, src) {
            (Self::Array(dst), Self::Array(source)) => dst.push_row_canonical(source, row)?,
            (Self::Bool(d), Self::Bool(s)) => d.push(s[row]),
            (Self::Int8(d), Self::Int8(s)) => d.push(s[row]),
            (Self::Int16(d), Self::Int16(s)) => d.push(s[row]),
            (Self::Int32(d), Self::Int32(s)) => d.push(s[row]),
            (Self::Int64(d), Self::Int64(s)) => d.push(s[row]),
            (Self::Float(d), Self::Float(s)) => d.push(s[row]),
            (Self::Double(d), Self::Double(s)) => d.push(s[row]),
            (Self::VarChar(d), Self::VarChar(s)) => d.push(s[row].clone()),
            (Self::Json(d), Self::Json(s)) => {
                if canonicalize_json {
                    d.push(crate::storage::arrow_data::canonicalize_json_bytes(
                        &field.name,
                        &s[row],
                    )?);
                } else {
                    d.push(s[row].clone());
                }
            }
            (Self::SparseFloatVector(d), Self::SparseFloatVector(s)) => d.push(s.row(row)),
            _ => unreachable!("non-vector canonical push received mismatched or vector column"),
        }
        Ok(())
    }

    /// 把 `src` 的第 `row` 行追加到本列。两列来自同一 schema 字段，变体必然相同。
    pub(crate) fn push_row(&mut self, src: &ColumnData, row: usize) {
        if let Self::Nullable { values, validity } = self {
            values.push_row(src.values(), row);
            validity.0.push(!src.is_null(row));
            return;
        }
        if src.is_null(row) {
            let mut valid: Vec<bool> = (0..self.len()).map(|i| !self.is_null(i)).collect();
            valid.push(!src.is_null(row));
            let empty = match self.values() {
                Self::Array(values) => Self::Array(values.empty_like()),
                Self::Bool(_) => Self::Bool(Vec::new()),
                Self::Int8(_) => Self::Int8(Vec::new()),
                Self::Int16(_) => Self::Int16(Vec::new()),
                Self::Int32(_) => Self::Int32(Vec::new()),
                Self::Int64(_) => Self::Int64(Vec::new()),
                Self::Float(_) => Self::Float(Vec::new()),
                Self::Double(_) => Self::Double(Vec::new()),
                Self::VarChar(_) => Self::VarChar(Vec::new()),
                Self::Json(_) => Self::Json(Vec::new()),
                Self::SparseFloatVector(_) => Self::SparseFloatVector(SparseData::default()),
                Self::FloatVector { dim, .. } => Self::FloatVector {
                    dim: *dim,
                    values: FloatBuf::default(),
                },
                Self::Nullable { .. } => unreachable!("nullable column nests another nullable"),
            };
            let previous = std::mem::replace(self, empty);
            let mut values = match previous {
                Self::Nullable { values, .. } => *values,
                values => values,
            };
            values.push_row(src.values(), row);
            *self = values.with_validity(&valid);
            return;
        }
        let src = src.values();
        match (self, src) {
            (Self::Array(dst), Self::Array(source)) => dst.push_row(source, row),
            (Self::Bool(d), Self::Bool(s)) => d.push(s[row]),
            (Self::Int8(d), Self::Int8(s)) => d.push(s[row]),
            (Self::Int16(d), Self::Int16(s)) => d.push(s[row]),
            (Self::Int32(d), Self::Int32(s)) => d.push(s[row]),
            (Self::Int64(d), Self::Int64(s)) => d.push(s[row]),
            (Self::Float(d), Self::Float(s)) => d.push(s[row]),
            (Self::Double(d), Self::Double(s)) => d.push(s[row]),
            (Self::VarChar(d), Self::VarChar(s)) => d.push(s[row].clone()),
            (Self::Json(d), Self::Json(s)) => d.push(s[row].clone()),
            (Self::FloatVector { dim, values: d }, Self::FloatVector { values: s, .. }) => {
                d.extend_from_slice(&s[row * *dim..(row + 1) * *dim])
            }
            (Self::SparseFloatVector(d), Self::SparseFloatVector(s)) => d.push(s.row(row)),
            // 同一字段的存储列与输出列都由 ColumnData::empty(field) 创建，变体一致。
            _ => unreachable!("column type mismatch within one schema field"),
        }
    }

    /// 同一 schema 的相邻块只拼接，保留失效行与物理行号。
    pub(crate) fn append_column(&mut self, src: &ColumnData) {
        if self.validity().is_some() || src.validity().is_some() {
            // 与逐行 push_row 结果相同：只有确实出现空行才转成 Nullable，全部有效时保持原变体，
            // 写盘时才不会给全有效的列附上空值位图（0038）。值整列拼接，不按行分配。
            let src_nulls = src
                .validity()
                .is_some_and(|v| (0..v.len()).any(|row| !v.get(row)));
            if !matches!(self, Self::Nullable { .. }) {
                if !src_nulls {
                    return self.append_column(src.values());
                }
                let n = self.len();
                let previous = std::mem::replace(self, Self::Bool(Vec::new()));
                *self = Self::Nullable {
                    values: Box::new(previous),
                    validity: Validity::from_bools(&vec![true; n]),
                };
            }
            let Self::Nullable { values, validity } = self else {
                unreachable!("converted to Nullable above");
            };
            values.append_column(src.values());
            for row in 0..src.len() {
                validity.0.push(!src.is_null(row));
            }
            return;
        }
        macro_rules! append {
            ($($variant:ident),*) => {
                match (self, src) {
                    (Self::Array(dst), Self::Array(source)) => {
                        for row in 0..source.len() { dst.push_row(source, row); }
                    }
                    $((Self::$variant(dst), Self::$variant(source)) => dst.extend_from_slice(source),)*
                    (Self::FloatVector { dim, values: dst }, Self::FloatVector { dim: other, values: source }) => {
                        assert_eq!(dim, other, "columns of one field have the same dimension");
                        dst.extend_from_slice(source);
                    }
                    (Self::SparseFloatVector(dst), Self::SparseFloatVector(source)) => dst.extend(source),
                    _ => unreachable!("columns of one field have the same type"),
                }
            };
        }
        append!(
            Bool, Int8, Int16, Int32, Int64, Float, Double, VarChar, Json
        );
    }
}

/// 校验通过的 schema 中 FLOAT_VECTOR 的 dim 必为正数。
pub(crate) fn field_dim(field: &FieldSchema) -> usize {
    field.dim.and_then(|d| usize::try_from(d).ok()).unwrap_or(0)
}

/// 所有 FLOAT_VECTOR 字段的最大维度，用于约束内存块的元素数；没有向量字段时为 1。
pub(crate) fn max_vector_dim(schema: &crate::schema::CollectionSchema) -> usize {
    schema
        .fields
        .iter()
        .filter(|f| f.data_type == DataType::FloatVector)
        .map(field_dim)
        .max()
        .unwrap_or(1)
        .max(1)
}

/// 读取结果：主键列、按 schema 顺序的字段列，以及开启动态字段时每行的动态字段。
#[derive(Debug, Clone, PartialEq)]
pub struct Rows {
    pub pks: Vec<Pk>,
    pub fields: Vec<(String, ColumnData)>,
    /// 开启动态字段时每行一个对象（按投影过滤后，可能为空对象）；未开启时为 None。
    pub meta: Option<Vec<Map<String, Value>>>,
    /// rerank 链写进 `$meta` 的浮点 key（decay 的 `_decay_score`）与每行的值。`meta` 里同名 key 只占位置
    /// （3.x 的 dict 赋值：原有 key 原位替换，否则追加在末尾），值在输出时按 `json.dumps` 的浮点规则写出：
    /// `serde_json` 的数字表示不了 NaN。
    pub meta_float: Option<(String, Vec<f64>)>,
}

impl Rows {
    pub fn len(&self) -> usize {
        self.pks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pks.is_empty()
    }
}

/// 3.x 在解码 FieldData 时的行数检查（`translators/records.py`）。
pub fn check_column_len(name: &str, values: &InputValues, n: usize) -> Result<()> {
    if let InputValues::Nullable {
        values: inner,
        validity,
    } = values
    {
        if validity.len() != n
            || matches!(
                inner.as_ref(),
                InputValues::Nullable { .. } | InputValues::Null(_)
            )
        {
            return Err(EngineError::schema(format!(
                "invalid nullable input for field {}",
                py_repr(name)
            )));
        }
        return check_column_len(name, inner, n);
    }
    if let InputValues::Array(rows) = values {
        // Rust 引擎入口可直接提供元素有效位；不能只校验 gRPC 能携带的父列掩码。
        for items in rows.iter().flatten() {
            check_column_len(name, items, items.len())?;
        }
    }
    if let InputValues::FloatVector { dim, values } = values {
        let expected = n.saturating_mul(*dim);
        if *dim == 0 || values.len() != expected {
            return Err(EngineError::schema(format!(
                "FieldData {} float_vector data has {} elements, expected num_rows({n}) * dim({dim}) = {expected}",
                py_repr(name),
                values.len()
            )));
        }
        return Ok(());
    }
    if values.len() != n {
        return Err(EngineError::schema(format!(
            "FieldData {} has {} rows, expected {n}",
            py_repr(name),
            values.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_max_keeps_the_larger_seq_per_key() {
        let s = |k: &str| Pk::VarChar(k.to_string());
        let mut other = PkMap::default();
        other.insert(Pk::Int64(1), 5);
        other.insert(s("a"), 7);
        let mut empty = PkMap::default();
        empty.merge_max(other);
        assert_eq!(empty.get(&Pk::Int64(1)), Some(&5));
        assert_eq!(empty.get(&s("a")), Some(&7));

        let mut other = PkMap::default();
        other.insert(Pk::Int64(1), 3);
        other.insert(Pk::Int64(2), 9);
        other.insert(s("a"), 8);
        other.insert(s("b"), 1);
        empty.merge_max(other);
        let mut got: Vec<_> = empty.into_entries().collect();
        got.sort_by_key(|(pk, _)| format!("{pk:?}"));
        assert_eq!(
            got,
            vec![
                (Pk::Int64(1), 5),
                (Pk::Int64(2), 9),
                (s("a"), 8),
                (s("b"), 1)
            ]
        );
    }

    #[test]
    fn array_child_validity_is_checked_before_conversion() {
        let items = InputValues::Nullable {
            values: Box::new(InputValues::Int(vec![1, 2])),
            validity: Validity::from_bools(&[true]),
        };
        let input = InputValues::Array(vec![None, Some(items)]);
        assert_eq!(
            check_column_len("x", &input, 2).unwrap_err().to_string(),
            "invalid nullable input for field 'x'"
        );
        let items = InputValues::Nullable {
            values: Box::new(InputValues::Int(vec![1, 2])),
            validity: Validity::from_bools(&[false, true]),
        };
        assert!(check_column_len("x", &InputValues::Array(vec![None, Some(items)]), 2).is_ok());
    }

    #[test]
    fn nullable_gather_append_and_old_clone_keep_word_boundaries() {
        let field = FieldSchema::new("x", DataType::Int64);
        let valid: Vec<_> = (0..130).map(|row| !matches!(row, 63 | 64 | 129)).collect();
        let source = ColumnData::Int64((0..130).collect()).with_validity(&valid);
        let mut gathered = ColumnData::empty(&field);
        for row in 0..130 {
            gathered.push_row(&source, row);
        }
        assert_eq!(gathered, source);
        let old = gathered.clone();
        gathered.append_column(&ColumnData::Int64(vec![999]));
        assert_eq!(old.len(), 130);
        assert_eq!(gathered.len(), 131);
        for (row, valid) in valid.iter().enumerate() {
            assert_eq!(gathered.is_null(row), !valid);
            assert_eq!(old.is_null(row), !valid);
        }
        assert!(!gathered.is_null(130));
        let mut all_valid = ColumnData::empty(&field);
        for row in [0, 1, 128, 130] {
            all_valid.push_row(&gathered, row);
        }
        assert_eq!(all_valid, ColumnData::Int64(vec![0, 1, 128, 999]));
        assert!(all_valid.validity().is_none());
    }
    /// nullable 向量经逐行收集（compaction、gather、partition key 重组）与整列拼接后保持空行与零值槽，
    /// 范数按解开包装后的值计算（0038）。
    #[test]
    fn nullable_vectors_survive_push_append_and_norms() {
        let mut field = FieldSchema::new("v", DataType::FloatVector);
        field.dim = Some(2);
        field.nullable = true;
        let source = ColumnData::FloatVector {
            dim: 2,
            values: vec![3.0, 4.0, 0.0, 0.0, 6.0, 8.0].into(),
        }
        .with_validity(&[true, false, true]);
        let mut gathered = ColumnData::empty(&field);
        for row in [0, 1, 2] {
            gathered.push_row(&source, row);
        }
        assert_eq!(gathered, source);
        let mut only_valid = ColumnData::empty(&field);
        only_valid.push_row(&source, 2);
        assert!(only_valid.validity().is_none());

        let mut appended = ColumnData::FloatVector {
            dim: 2,
            values: vec![1.0, 0.0].into(),
        };
        appended.append_column(&source);
        assert_eq!(appended.len(), 4);
        assert_eq!(
            (0..4).map(|row| appended.is_null(row)).collect::<Vec<_>>(),
            [false, false, true, false]
        );
        let ColumnData::FloatVector { values, .. } = appended.values() else {
            panic!("vector column lost its type");
        };
        assert_eq!(&**values, &[1.0, 0.0, 3.0, 4.0, 0.0, 0.0, 6.0, 8.0]);
        let mut no_nulls = ColumnData::FloatVector {
            dim: 2,
            values: vec![1.0, 0.0].into(),
        };
        no_nulls.append_column(&only_valid);
        assert!(no_nulls.validity().is_none());

        let blanked = source.blank_rows(&field, &[false, false, true]);
        assert_eq!(
            (0..3).map(|row| blanked.is_null(row)).collect::<Vec<_>>(),
            [false, true, true]
        );
        assert_eq!(crate::flat::row_norms(&[source]), vec![5.0, 0.0, 10.0]);
    }

    use std::collections::HashMap;

    #[test]
    fn typed_primary_map_matches_enum_keyed_map_for_mixed_keys_and_mutations() {
        let keys = [
            Pk::Int64(i64::MIN),
            Pk::Int64(-1),
            Pk::Int64(0),
            Pk::Int64(7),
            Pk::Int64(i64::MAX),
            Pk::VarChar(String::new()),
            Pk::VarChar("0".into()),
            Pk::VarChar("7".into()),
            Pk::VarChar("é/東京".into()),
            Pk::VarChar("a".repeat(1000)),
        ];
        let mut actual = PkMap::default();
        let mut expected = HashMap::new();
        let mut seed = 0x91f0_u64;
        for step in 0..2000_i64 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let key = &keys[((seed >> 16) as usize) % keys.len()];
            match (seed >> 32) % 4 {
                0 => assert_eq!(
                    actual.insert(key.clone(), step),
                    expected.insert(key.clone(), step)
                ),
                1 => assert_eq!(actual.remove(key), expected.remove(key)),
                2 => assert_eq!(
                    actual.get_mut(key).map(|v| {
                        *v += 1;
                        *v
                    }),
                    expected.get_mut(key).map(|v| {
                        *v += 1;
                        *v
                    }),
                ),
                _ => {
                    let mut clone = actual.clone();
                    assert_eq!(clone.remove(key), expected.get(key).copied());
                    assert_eq!(clone.get(key), None);
                }
            }
            assert_eq!(actual.len(), expected.len());
            for key in &keys {
                assert_eq!(actual.get(key), expected.get(key));
            }
        }
    }

    #[test]
    fn primary_reservation_selects_one_key_table_and_strings_move_without_copy() {
        let mut ints = PkMap::<usize>::default();
        ints.reserve(DataType::Int64, 100);
        assert!(ints.ints.capacity() >= 100);
        assert_eq!(ints.strings.capacity(), 0);
        let mut strings = PkMap::<usize>::default();
        strings.reserve(DataType::VarChar, 100);
        assert!(strings.strings.capacity() >= 100);
        assert_eq!(strings.ints.capacity(), 0);
        let key = "é/東京".to_owned();
        let original = key.as_ptr();
        strings.insert(Pk::VarChar(key), 3);
        assert_eq!(strings.strings.keys().next().unwrap().as_ptr(), original);
        assert_eq!(strings.get(&Pk::VarChar("é/東京".into())), Some(&3));
        assert!(std::mem::size_of::<(i64, usize)>() < std::mem::size_of::<(Pk, usize)>());
    }
}
