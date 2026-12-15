//! M1 列式值到 3.x Arrow data / WAL schema 的转换；不负责写盘与提交。

use std::sync::Arc;

use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, FixedSizeListArray, Float32Array, Float64Array,
    Int8Array, Int16Array, Int32Array, Int64Array, ListArray, RecordBatch, StringArray,
    TimestampMicrosecondArray, UInt64Array,
};
use arrow_schema::{DataType as ArrowType, Field, Schema, TimeUnit};
use serde_json::{Map, Value};

use crate::data::{ArrayData, ColumnData, FloatBuf, Pk, Validity};
use crate::pyjson;
use crate::schema::{CollectionSchema, DataType, FieldSchema};

#[derive(Debug, thiserror::Error)]
pub enum ArrowDataError {
    #[error("column count does not match schema")]
    ColumnCount,
    #[error("column {name:?} has {actual} rows, expected {expected}")]
    RowCount {
        name: String,
        actual: usize,
        expected: usize,
    },
    #[error("field {name:?} vector dimension is invalid")]
    VectorDim { name: String },
    #[error("field {name:?} contains invalid JSON text: {source}")]
    JsonText {
        name: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("field {name:?} contains a JSON number outside the finite float64 range: {value}")]
    NonFiniteJsonNumber { name: String, value: String },
    #[error("field {name:?} has an incompatible Arrow type or null value")]
    TypeMismatch { name: String },
    #[error("Arrow column {position} is {actual:?}, expected {expected:?}")]
    ColumnName {
        position: usize,
        expected: String,
        actual: String,
    },
    #[error("$meta is not a JSON object: {0}")]
    InvalidMeta(String),
    #[error("Arrow batch error: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),
    #[error("source vector buffer: {0}")]
    VectorBuffer(String),
    /// 与 [`Self::VectorBuffer`] 分开：内存不足可随环境恢复，打开失败不能按目录损坏缓存。
    #[error("cannot reserve a source vector buffer of {values} values: {source}")]
    VectorAllocation {
        values: usize,
        #[source]
        source: std::collections::TryReserveError,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedData {
    pub seqs: Vec<u64>,
    pub columns: Vec<ColumnData>,
    pub meta: Option<Vec<Map<String, Value>>>,
}

/// 一个已提交源的向量缓冲区（0047「同源向量连续存放」）：每个 FLOAT_VECTOR 字段一段，按字段在 schema
/// 中的次序。解码或拼装时，各片的向量列只放占位（长度为 0 的视图），值追加到这里；全部写完后由
/// [`SourceVectors::freeze`] 冻结并给各片换上视图。占位列不越过调用 `freeze` 的函数。
pub(crate) struct SourceVectors {
    dims: Vec<usize>,
    values: Vec<Vec<f32>>,
}

impl SourceVectors {
    /// 按源的总行数一次预留，之后的追加不再扩容；溢出或分配失败作为错误返回，不 panic。
    pub(crate) fn reserve(schema: &CollectionSchema, rows: usize) -> Result<Self, ArrowDataError> {
        let dims: Vec<usize> = schema
            .fields
            .iter()
            .filter(|field| field.data_type == DataType::FloatVector)
            .map(crate::data::field_dim)
            .collect();
        let mut values = Vec::with_capacity(dims.len());
        for &dim in &dims {
            let len = rows.checked_mul(dim).ok_or_else(|| {
                ArrowDataError::VectorBuffer(format!("{rows} rows of dimension {dim} overflow"))
            })?;
            let mut buffer = Vec::new();
            buffer
                .try_reserve_exact(len)
                .map_err(|source| ArrowDataError::VectorAllocation {
                    values: len,
                    source,
                })?;
            values.push(buffer);
        }
        Ok(Self { dims, values })
    }

    /// 第 `ordinal` 个向量字段的缓冲区；`ordinal` 按 schema 中向量字段的次序数出，不会越界。
    pub(crate) fn field(&mut self, ordinal: usize) -> &mut Vec<f32> {
        &mut self.values[ordinal]
    }

    /// 冻结缓冲区，按 `parts` 的次序（源内行序）给各片的向量占位换上视图，返回各片的范数视图。
    /// `norms` 为空时在整源上计算（`行号 × 向量列数 + 向量列序号`），compaction 传入从输入复制来的范数。
    pub(crate) fn freeze<'a>(
        self,
        norms: Option<Vec<f32>>,
        parts: impl IntoIterator<Item = &'a mut DecodedData>,
    ) -> Result<Vec<FloatBuf>, ArrowDataError> {
        let broken = |what: &str| ArrowDataError::VectorBuffer(what.to_owned());
        let vectors = self.dims.len();
        let total = match self.dims.first() {
            Some(&dim) if dim > 0 => self.values[0].len() / dim,
            Some(_) => return Err(broken("vector dimension is zero")),
            None => 0,
        };
        for (dim, values) in self.dims.iter().zip(&self.values) {
            if total.checked_mul(*dim) != Some(values.len()) {
                return Err(broken("vector fields cover different row counts"));
            }
        }
        let norms = match norms {
            Some(norms) => norms,
            None => {
                let fields: Vec<(usize, &[f32])> = self
                    .dims
                    .iter()
                    .zip(&self.values)
                    .map(|(dim, values)| (*dim, values.as_slice()))
                    .collect();
                crate::flat::interleaved_norms(&fields, total)
            }
        };
        if Some(norms.len()) != total.checked_mul(vectors) {
            return Err(broken("vector norms do not cover the source"));
        }
        let wholes: Vec<FloatBuf> = self.values.into_iter().map(FloatBuf::from).collect();
        let norms = FloatBuf::from(norms);
        let mut out = Vec::new();
        let mut row = 0_usize;
        for part in parts {
            let n = part.seqs.len();
            let end = row
                .checked_add(n)
                .filter(|end| vectors == 0 || *end <= total)
                .ok_or_else(|| broken("decoded pieces exceed the source vectors"))?;
            let mut ordinal = 0;
            for column in &mut part.columns {
                if let ColumnData::FloatVector { dim, values } = column.values_mut() {
                    if ordinal == vectors || *dim != self.dims[ordinal] || !values.is_empty() {
                        return Err(broken("vector placeholder does not match the source"));
                    }
                    *values = wholes[ordinal].slice(row * *dim..end * *dim);
                    ordinal += 1;
                }
            }
            if ordinal != vectors {
                return Err(broken("vector placeholder does not match the source"));
            }
            out.push(norms.slice(row * vectors..end * vectors));
            row = end;
        }
        if vectors != 0 && row != total {
            return Err(broken("decoded pieces do not cover the source vectors"));
        }
        Ok(out)
    }
}

/// 与 pyarrow 的 `RecordBatch.get_total_buffer_size` 同口径：列的数据、偏移与有效位缓冲区字节。
pub(crate) fn batch_buffer_bytes(batch: &RecordBatch) -> Result<u64, arrow_schema::ArrowError> {
    batch.columns().iter().try_fold(0, |total, column| {
        Ok(total + column.to_data().get_slice_memory_size()? as u64)
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedDelta {
    pub pks: Vec<Pk>,
    pub seqs: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartitionLabels {
    Uniform(String),
    Rows(Vec<String>),
}

impl PartitionLabels {
    pub fn value(&self, row: usize) -> Option<&str> {
        match self {
            Self::Uniform(value) => Some(value),
            Self::Rows(values) => values.get(row).map(String::as_str),
        }
    }
}

fn partition_labels(batch: &RecordBatch, column: usize) -> Result<PartitionLabels, ArrowDataError> {
    let values = batch
        .column(column)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| ArrowDataError::TypeMismatch {
            name: "_partition".into(),
        })?;
    if values.null_count() != 0 {
        return Err(ArrowDataError::TypeMismatch {
            name: "_partition".into(),
        });
    }
    let first = if values.is_empty() {
        "_default"
    } else {
        values.value(0)
    };
    Ok(if (0..values.len()).all(|row| values.value(row) == first) {
        PartitionLabels::Uniform(first.to_owned())
    } else {
        PartitionLabels::Rows(
            (0..values.len())
                .map(|row| values.value(row).to_owned())
                .collect(),
        )
    })
}

fn canonicalize_json_string(name: &str, raw: &[u8]) -> Result<String, ArrowDataError> {
    let value = crate::json_text::value(raw).map_err(|source| ArrowDataError::JsonText {
        name: name.to_owned(),
        source,
    })?;
    check_finite_json_numbers(name, &value)?;
    Ok(pyjson::dumps_unicode(&value))
}

fn json_strings(name: &str, values: &[Vec<u8>]) -> Result<Vec<String>, ArrowDataError> {
    #[cfg(test)]
    JSON_ENCODED_VALUES.with(|count| count.set(count.get() + values.len()));
    values
        .iter()
        .map(|raw| canonicalize_json_string(name, raw))
        .collect()
}

/// 零整批分配的 JSON 语法与非有限浮点预检（用于 `!json_normalized` 的 flush 前置校验，含掩码行，0051）。
pub(crate) fn validate_json_bytes(name: &str, raw: &[u8]) -> Result<(), ArrowDataError> {
    let value = crate::json_text::value(raw).map_err(|source| ArrowDataError::JsonText {
        name: name.to_owned(),
        source,
    })?;
    check_finite_json_numbers(name, &value)
}

/// 单行 JSON 文本规范化（用于 `!json_normalized` 的 flush 直接构造 `Piece`，与 Parquet 写出逐字节一致，0051）。
pub(crate) fn canonicalize_json_bytes(name: &str, raw: &[u8]) -> Result<Vec<u8>, ArrowDataError> {
    canonicalize_json_string(name, raw).map(String::into_bytes)
}

/// 与 `serde_json` 默认 128 层容器递归上限对齐（允许 127 层容器，第 128 层拒绝）。
const MAX_META_CONTAINER_DEPTH: usize = 127;

/// 无整批分配地递归校验 `$meta` 对象：拒绝溢出为非有限的浮点，并守住 `serde_json` 128 层容器递归上限（0051）。
pub(crate) fn validate_meta_map(map: &Map<String, Value>) -> Result<(), ArrowDataError> {
    // 顶层 `$meta` 对象自身占 1 层容器。
    for value in map.values() {
        validate_meta_value(value, 1)?;
    }
    Ok(())
}

fn validate_meta_value(value: &Value, depth: usize) -> Result<(), ArrowDataError> {
    match value {
        Value::Number(number) => {
            let raw = number.to_string();
            if pyjson::json_float_text(&raw).is_some_and(|v| !v.is_finite()) {
                return Err(ArrowDataError::InvalidMeta(format!(
                    "non-finite number {raw}"
                )));
            }
        }
        Value::Array(values) => {
            let next = depth + 1;
            if next > MAX_META_CONTAINER_DEPTH {
                return Err(ArrowDataError::InvalidMeta(
                    "recursion limit exceeded".into(),
                ));
            }
            for item in values {
                validate_meta_value(item, next)?;
            }
        }
        Value::Object(map) => {
            let next = depth + 1;
            if next > MAX_META_CONTAINER_DEPTH {
                return Err(ArrowDataError::InvalidMeta(
                    "recursion limit exceeded".into(),
                ));
            }
            for item in map.values() {
                validate_meta_value(item, next)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// 单行 `$meta` 规范化，与 `data_batch`（`pyjson::dumps`）→ `decode_batch`（`json_text::value_str`）逐位等价（0051）。
pub(crate) fn canonicalize_meta_map(
    map: &Map<String, Value>,
) -> Result<Map<String, Value>, ArrowDataError> {
    if map.is_empty() {
        return Ok(Map::new());
    }
    let text = pyjson::dumps_map(map);
    let value: Value = crate::json_text::value_str(&text)
        .map_err(|source| ArrowDataError::InvalidMeta(source.to_string()))?;
    match value {
        Value::Object(canonical) => Ok(canonical),
        _ => Err(ArrowDataError::InvalidMeta("meta is not an object".into())),
    }
}

#[cfg(test)]
thread_local! {
    static JSON_ENCODED_VALUES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_json_encoding_count() -> usize {
    JSON_ENCODED_VALUES.with(|count| count.replace(0))
}

/// 独占所有权地封装已规范化的列，只能由 [`normalize_data_json`] 产出；
/// WAL 复用与移交 `MemTable` 期间外部无法再修改其中的 JSON 字节，严守 0018 冻结边界。
#[derive(Debug)]
pub(crate) struct NormalizedColumns<'a> {
    schema: &'a CollectionSchema,
    columns: Vec<ColumnData>,
}

/// 仅能由 [`NormalizedColumns::into_decoded`] 构造的已规范化数据批，供 `MemTable` 安全跳过重复 JSON 规范化。
#[derive(Debug)]
pub(crate) struct NormalizedDecoded {
    decoded: DecodedData,
}

impl NormalizedDecoded {
    pub(crate) fn as_decoded(&self) -> &DecodedData {
        &self.decoded
    }

    pub(crate) fn into_decoded(self) -> DecodedData {
        self.decoded
    }
}

impl<'a> NormalizedColumns<'a> {
    pub(crate) fn columns(&self) -> &[ColumnData] {
        &self.columns
    }

    pub(crate) fn schema(&self) -> &'a CollectionSchema {
        self.schema
    }

    pub(crate) fn wal_batch(
        &self,
        seqs: &[u64],
        partition: &str,
        meta: Option<&[Map<String, Value>]>,
    ) -> Result<RecordBatch, ArrowDataError> {
        build_batch(
            self.schema,
            seqs,
            Some(partition),
            &self.columns,
            meta,
            JsonEncoding::Normalized,
        )
    }

    pub(crate) fn into_decoded(
        self,
        seqs: Vec<u64>,
        meta: Option<Vec<Map<String, Value>>>,
    ) -> NormalizedDecoded {
        NormalizedDecoded {
            decoded: DecodedData {
                seqs,
                columns: self.columns,
                meta,
            },
        }
    }
}

fn check_finite_json_numbers(name: &str, value: &Value) -> Result<(), ArrowDataError> {
    match value {
        Value::Number(number) => {
            let raw = number.to_string();
            // 与 pyjson 的浮点分支使用同一判定；整数文本不能因超出 f64 而被拒绝。
            if pyjson::json_float_text(&raw).is_some_and(|v| v.is_infinite()) {
                return Err(ArrowDataError::NonFiniteJsonNumber {
                    name: name.to_owned(),
                    value: raw,
                });
            }
        }
        Value::Array(values) => {
            for value in values {
                check_finite_json_numbers(name, value)?;
            }
        }
        Value::Object(values) => {
            for value in values.values() {
                check_finite_json_numbers(name, value)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// 持久化读取视图与写出的 Arrow 批采用同一 JSON 文本，发布不改变读取字节。
pub(crate) fn normalize_data_json<'a>(
    schema: &'a CollectionSchema,
    mut columns: Vec<ColumnData>,
) -> Result<NormalizedColumns<'a>, ArrowDataError> {
    for (field, column) in schema.fields.iter().zip(columns.iter_mut()) {
        if let ColumnData::Json(values) = column.values_mut() {
            *values = json_strings(&field.name, values)?
                .into_iter()
                .map(String::into_bytes)
                .collect();
        }
    }
    Ok(NormalizedColumns { schema, columns })
}

pub fn data_schema(schema: &CollectionSchema) -> Result<Schema, ArrowDataError> {
    let mut fields = vec![Field::new("_seq", ArrowType::UInt64, false)];
    fields.extend(user_fields(schema)?);
    if schema.enable_dynamic_field {
        fields.push(Field::new("$meta", ArrowType::Utf8, true));
    }
    Ok(Schema::new(fields))
}

pub fn wal_data_schema(schema: &CollectionSchema) -> Result<Schema, ArrowDataError> {
    let mut fields = vec![
        Field::new("_seq", ArrowType::UInt64, false),
        Field::new("_partition", ArrowType::Utf8, false),
    ];
    fields.extend(user_fields(schema)?);
    if schema.enable_dynamic_field {
        fields.push(Field::new("$meta", ArrowType::Utf8, true));
    }
    Ok(Schema::new(fields))
}

pub fn delta_schema(schema: &CollectionSchema) -> Result<Schema, ArrowDataError> {
    let pk = schema
        .primary_position()
        .ok_or(ArrowDataError::ColumnCount)?;
    let field = &schema.fields[pk];
    let dtype = match field.data_type {
        DataType::Int64 => ArrowType::Int64,
        DataType::VarChar => ArrowType::Utf8,
        _ => {
            return Err(ArrowDataError::TypeMismatch {
                name: field.name.clone(),
            });
        }
    };
    Ok(Schema::new(vec![
        Field::new(&field.name, dtype, false),
        Field::new("_seq", ArrowType::UInt64, false),
    ]))
}

pub fn wal_delta_schema(schema: &CollectionSchema) -> Result<Schema, ArrowDataError> {
    let mut fields = delta_schema(schema)?
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect::<Vec<_>>();
    fields.push(Field::new("_partition", ArrowType::Utf8, false));
    Ok(Schema::new(fields))
}

pub fn delta_batch(
    schema: &CollectionSchema,
    pks: &[Pk],
    seqs: &[u64],
) -> Result<RecordBatch, ArrowDataError> {
    build_delta_batch(schema, pks, seqs, None)
}

pub fn wal_delta_batch(
    schema: &CollectionSchema,
    pks: &[Pk],
    seqs: &[u64],
    partition: &str,
) -> Result<RecordBatch, ArrowDataError> {
    build_delta_batch(schema, pks, seqs, Some(partition))
}

fn build_delta_batch(
    schema: &CollectionSchema,
    pks: &[Pk],
    seqs: &[u64],
    partition: Option<&str>,
) -> Result<RecordBatch, ArrowDataError> {
    if pks.len() != seqs.len() {
        return Err(ArrowDataError::RowCount {
            name: "_seq".to_owned(),
            actual: seqs.len(),
            expected: pks.len(),
        });
    }
    let pk_index = schema
        .primary_position()
        .ok_or(ArrowDataError::ColumnCount)?;
    let field = &schema.fields[pk_index];
    let pk_array: ArrayRef = match field.data_type {
        DataType::Int64 => Arc::new(Int64Array::from(
            pks.iter()
                .map(|pk| match pk {
                    Pk::Int64(value) => Ok(*value),
                    _ => Err(ArrowDataError::TypeMismatch {
                        name: field.name.clone(),
                    }),
                })
                .collect::<Result<Vec<_>, _>>()?,
        )),
        DataType::VarChar => Arc::new(StringArray::from_iter_values(
            pks.iter()
                .map(|pk| match pk {
                    Pk::VarChar(value) => Ok(value.as_str()),
                    _ => Err(ArrowDataError::TypeMismatch {
                        name: field.name.clone(),
                    }),
                })
                .collect::<Result<Vec<_>, _>>()?,
        )),
        _ => {
            return Err(ArrowDataError::TypeMismatch {
                name: field.name.clone(),
            });
        }
    };
    let mut arrays: Vec<ArrayRef> = vec![pk_array, Arc::new(UInt64Array::from(seqs.to_vec()))];
    if let Some(partition) = partition {
        arrays.push(Arc::new(StringArray::from_iter_values(
            std::iter::repeat_n(partition, pks.len()),
        )));
    }
    let arrow_schema = if partition.is_some() {
        wal_delta_schema(schema)?
    } else {
        delta_schema(schema)?
    };
    Ok(RecordBatch::try_new(Arc::new(arrow_schema), arrays)?)
}

pub fn decode_delta_batch(
    schema: &CollectionSchema,
    batch: &RecordBatch,
) -> Result<DecodedDelta, ArrowDataError> {
    decode_delta(schema, batch, false, false)
}

pub fn decode_wal_delta_batch(
    schema: &CollectionSchema,
    batch: &RecordBatch,
) -> Result<DecodedDelta, ArrowDataError> {
    decode_delta(schema, batch, true, false)
}

pub fn decode_partitioned_wal_delta(
    schema: &CollectionSchema,
    batch: &RecordBatch,
) -> Result<(DecodedDelta, PartitionLabels), ArrowDataError> {
    Ok((
        decode_delta(schema, batch, true, true)?,
        partition_labels(batch, 2)?,
    ))
}

fn decode_delta(
    schema: &CollectionSchema,
    batch: &RecordBatch,
    has_partition: bool,
    any_partition: bool,
) -> Result<DecodedDelta, ArrowDataError> {
    if batch.num_columns() != 2 + usize::from(has_partition) {
        return Err(ArrowDataError::ColumnCount);
    }
    let pk_index = schema
        .primary_position()
        .ok_or(ArrowDataError::ColumnCount)?;
    let field = &schema.fields[pk_index];
    require_name(batch, 0, &field.name)?;
    require_name(batch, 1, "_seq")?;
    if has_partition {
        require_name(batch, 2, "_partition")?;
    }
    let pk_array = batch.column(0);
    if pk_array.null_count() != 0 {
        return Err(ArrowDataError::TypeMismatch {
            name: field.name.clone(),
        });
    }
    let pks = match field.data_type {
        DataType::Int64 => {
            let values = pk_array
                .as_any()
                .downcast_ref::<Int64Array>()
                .ok_or_else(|| ArrowDataError::TypeMismatch {
                    name: field.name.clone(),
                })?;
            (0..values.len())
                .map(|i| Pk::Int64(values.value(i)))
                .collect()
        }
        DataType::VarChar => {
            let values = pk_array
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| ArrowDataError::TypeMismatch {
                    name: field.name.clone(),
                })?;
            (0..values.len())
                .map(|i| Pk::VarChar(values.value(i).to_owned()))
                .collect()
        }
        _ => {
            return Err(ArrowDataError::TypeMismatch {
                name: field.name.clone(),
            });
        }
    };
    let seqs = batch
        .column(1)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .ok_or_else(|| ArrowDataError::TypeMismatch {
            name: "_seq".to_owned(),
        })?;
    if seqs.null_count() != 0 {
        return Err(ArrowDataError::TypeMismatch {
            name: "_seq".to_owned(),
        });
    }
    if has_partition {
        let parts = batch
            .column(2)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| ArrowDataError::TypeMismatch {
                name: "_partition".to_owned(),
            })?;
        if parts.null_count() != 0
            || (!any_partition
                && (0..parts.len()).any(|i| !matches!(parts.value(i), "_default" | "_all")))
        {
            return Err(ArrowDataError::TypeMismatch {
                name: "_partition".to_owned(),
            });
        }
    }
    Ok(DecodedDelta {
        pks,
        seqs: seqs.values().to_vec(),
    })
}

/// 3.x 的 TIMESTAMPTZ 列类型：`timestamp[us, tz=UTC]`，值是 UTC Unix 微秒。
fn timestamptz_type() -> ArrowType {
    ArrowType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
}

fn user_fields(schema: &CollectionSchema) -> Result<Vec<Field>, ArrowDataError> {
    schema
        .fields
        .iter()
        .map(|field| {
            let dtype = match field.data_type {
                DataType::Bool => ArrowType::Boolean,
                DataType::Int8 => ArrowType::Int8,
                DataType::Int16 => ArrowType::Int16,
                DataType::Int32 => ArrowType::Int32,
                DataType::Int64 => ArrowType::Int64,
                DataType::Float => ArrowType::Float32,
                DataType::Double => ArrowType::Float64,
                DataType::VarChar | DataType::Json | DataType::Geometry => ArrowType::Utf8,
                DataType::Timestamptz => timestamptz_type(),
                DataType::Array => {
                    let element =
                        field
                            .element_type
                            .ok_or_else(|| ArrowDataError::TypeMismatch {
                                name: field.name.clone(),
                            })?;
                    let child = user_fields(&CollectionSchema {
                        fields: vec![FieldSchema {
                            nullable: true,
                            ..FieldSchema::new("item", element)
                        }],
                        ..Default::default()
                    })?;
                    ArrowType::List(Arc::new(child[0].clone()))
                }
                DataType::FloatVector => {
                    let dim = field
                        .dim
                        .and_then(|dim| i32::try_from(dim).ok())
                        .filter(|dim| *dim > 0)
                        .ok_or_else(|| ArrowDataError::VectorDim {
                            name: field.name.clone(),
                        })?;
                    ArrowType::FixedSizeList(
                        Arc::new(Field::new("item", ArrowType::Float32, true)),
                        dim,
                    )
                }
                DataType::SparseFloatVector => ArrowType::Binary,
            };
            Ok(Field::new(&field.name, dtype, field.nullable))
        })
        .collect()
}

pub fn data_batch(
    schema: &CollectionSchema,
    seqs: &[u64],
    columns: &[ColumnData],
    meta: Option<&[Map<String, Value>]>,
) -> Result<RecordBatch, ArrowDataError> {
    build_batch(
        schema,
        seqs,
        None,
        columns,
        meta,
        JsonEncoding::Canonicalize,
    )
}

/// 供 `MemTable` 流式写 Parquet 使用：仅当本代所有写入均来自 `NormalizedDecoded` 时走 `Normalized`（0051）。
pub(crate) fn data_batch_for_flush(
    schema: &CollectionSchema,
    seqs: &[u64],
    columns: &[ColumnData],
    meta: Option<&[Map<String, Value>]>,
    json_normalized: bool,
) -> Result<RecordBatch, ArrowDataError> {
    build_batch(
        schema,
        seqs,
        None,
        columns,
        meta,
        if json_normalized {
            JsonEncoding::Normalized
        } else {
            JsonEncoding::Canonicalize
        },
    )
}

pub fn wal_data_batch(
    schema: &CollectionSchema,
    seqs: &[u64],
    partition: &str,
    columns: &[ColumnData],
    meta: Option<&[Map<String, Value>]>,
) -> Result<RecordBatch, ArrowDataError> {
    build_batch(
        schema,
        seqs,
        Some(partition),
        columns,
        meta,
        JsonEncoding::Canonicalize,
    )
}

#[derive(Clone, Copy)]
enum JsonEncoding {
    Canonicalize,
    Normalized,
}

fn json_array(
    name: &str,
    values: &[Vec<u8>],
    validity: Option<&Validity>,
    encoding: JsonEncoding,
) -> Result<ArrayRef, ArrowDataError> {
    let owned;
    let strings: Vec<&str> = match encoding {
        JsonEncoding::Canonicalize => {
            owned = json_strings(name, values)?;
            owned.iter().map(String::as_str).collect()
        }
        JsonEncoding::Normalized => values
            .iter()
            .map(|raw| {
                std::str::from_utf8(raw)
                    .map_err(|_| ArrowDataError::TypeMismatch { name: name.into() })
            })
            .collect::<Result<_, _>>()?,
    };
    Ok(Arc::new(StringArray::from_iter(
        strings
            .into_iter()
            .enumerate()
            .map(|(row, value)| validity.is_none_or(|v| v.get(row)).then_some(value)),
    )))
}

fn build_batch(
    schema: &CollectionSchema,
    seqs: &[u64],
    partition: Option<&str>,
    columns: &[ColumnData],
    meta: Option<&[Map<String, Value>]>,
    json_encoding: JsonEncoding,
) -> Result<RecordBatch, ArrowDataError> {
    if columns.len() != schema.fields.len() {
        return Err(ArrowDataError::ColumnCount);
    }
    let n = seqs.len();
    let mut arrays: Vec<ArrayRef> = vec![Arc::new(UInt64Array::from(seqs.to_vec()))];
    if let Some(partition) = partition {
        arrays.push(Arc::new(StringArray::from_iter_values(
            std::iter::repeat_n(partition, n),
        )));
    }
    for (field, column) in schema.fields.iter().zip(columns) {
        if column.len() != n {
            return Err(ArrowDataError::RowCount {
                name: field.name.clone(),
                actual: column.len(),
                expected: n,
            });
        }
        let array: ArrayRef = match column {
            ColumnData::Array(array) => encode_array(array, None)?,
            ColumnData::Nullable { values, validity } => {
                nullable_array(field, values, validity, json_encoding)?
            }
            ColumnData::Bool(v) => Arc::new(BooleanArray::from(v.clone())),
            ColumnData::Int8(v) => Arc::new(Int8Array::from(v.clone())),
            ColumnData::Int16(v) => Arc::new(Int16Array::from(v.clone())),
            ColumnData::Int32(v) => Arc::new(Int32Array::from(v.clone())),
            ColumnData::Int64(v) if field.data_type == DataType::Timestamptz => {
                Arc::new(TimestampMicrosecondArray::from(v.clone()).with_timezone("UTC"))
            }
            ColumnData::Int64(v) => Arc::new(Int64Array::from(v.clone())),
            ColumnData::Float(v) => Arc::new(Float32Array::from(v.clone())),
            ColumnData::Double(v) => Arc::new(Float64Array::from(v.clone())),
            ColumnData::VarChar(v) => Arc::new(StringArray::from_iter_values(v)),
            ColumnData::Json(v) => json_array(&field.name, v, None, json_encoding)?,
            ColumnData::FloatVector { dim, values } => {
                let dim = i32::try_from(*dim)
                    .ok()
                    .filter(|dim| *dim > 0)
                    .ok_or_else(|| ArrowDataError::VectorDim {
                        name: field.name.clone(),
                    })?;
                Arc::new(FixedSizeListArray::try_new(
                    Arc::new(Field::new("item", ArrowType::Float32, true)),
                    dim,
                    Arc::new(Float32Array::from(values.to_vec())),
                    None,
                )?)
            }
            ColumnData::SparseFloatVector(rows) => {
                Arc::new(BinaryArray::from_iter_values(rows.rows()))
            }
        };
        arrays.push(array);
    }
    if schema.enable_dynamic_field {
        let values = meta.ok_or(ArrowDataError::ColumnCount)?;
        if values.len() != n {
            return Err(ArrowDataError::RowCount {
                name: "$meta".to_owned(),
                actual: values.len(),
                expected: n,
            });
        }
        let json: Vec<String> = values.iter().map(pyjson::dumps_map).collect();
        arrays.push(Arc::new(StringArray::from(json)));
    }
    let arrow_schema = if partition.is_some() {
        wal_data_schema(schema)?
    } else {
        data_schema(schema)?
    };
    Ok(RecordBatch::try_new(Arc::new(arrow_schema), arrays)?)
}

fn nullable_array(
    field: &FieldSchema,
    values: &ColumnData,
    validity: &Validity,
    json_encoding: JsonEncoding,
) -> Result<ArrayRef, ArrowDataError> {
    let name = field.name.as_str();
    if values.len() != validity.len() {
        return Err(ArrowDataError::RowCount {
            name: name.into(),
            actual: validity.len(),
            expected: values.len(),
        });
    }
    macro_rules! numbers {
        ($array:ident, $values:expr) => {
            Arc::new($array::from_iter(
                $values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| validity.get(i).then_some(*v)),
            )) as ArrayRef
        };
    }
    Ok(match values {
        ColumnData::Array(array) => encode_array(array, Some(validity))?,
        ColumnData::Bool(v) => numbers!(BooleanArray, v),
        ColumnData::Int8(v) => numbers!(Int8Array, v),
        ColumnData::Int16(v) => numbers!(Int16Array, v),
        ColumnData::Int32(v) => numbers!(Int32Array, v),
        ColumnData::Int64(v) if field.data_type == DataType::Timestamptz => Arc::new(
            TimestampMicrosecondArray::from_iter(
                v.iter()
                    .enumerate()
                    .map(|(i, v)| validity.get(i).then_some(*v)),
            )
            .with_timezone("UTC"),
        ) as ArrayRef,
        ColumnData::Int64(v) => numbers!(Int64Array, v),
        ColumnData::Float(v) => numbers!(Float32Array, v),
        ColumnData::Double(v) => numbers!(Float64Array, v),
        ColumnData::VarChar(v) => Arc::new(StringArray::from_iter(
            v.iter()
                .enumerate()
                .map(|(i, v)| validity.get(i).then_some(v.as_str())),
        )),
        ColumnData::Json(v) => json_array(name, v, Some(validity), json_encoding)?,
        ColumnData::SparseFloatVector(rows) => Arc::new(BinaryArray::from_iter(
            rows.rows()
                .enumerate()
                .map(|(i, row)| validity.get(i).then_some(row)),
        )),
        // 空行的子元素写成非 null 的零：3.x `_extract_vector_array` 按 n × dim 重塑值缓冲区。
        // pyarrow 低于 26 读不了含空行的定长列表 Parquet，只在确有空行时才走到这里（0038）。
        ColumnData::FloatVector { dim, values } => {
            let width = i32::try_from(*dim)
                .ok()
                .filter(|dim| *dim > 0)
                .ok_or_else(|| ArrowDataError::VectorDim { name: name.into() })?;
            let valid: Vec<bool> = (0..validity.len()).map(|row| validity.get(row)).collect();
            let mut values = values.to_vec();
            for (row, _) in valid.iter().enumerate().filter(|(_, v)| !**v) {
                values[row * dim..(row + 1) * dim].fill(0.0);
            }
            Arc::new(FixedSizeListArray::try_new(
                Arc::new(Field::new("item", ArrowType::Float32, true)),
                width,
                Arc::new(Float32Array::from(values)),
                Some(valid.into()),
            )?)
        }
        _ => return Err(ArrowDataError::TypeMismatch { name: name.into() }),
    })
}

fn encode_array(
    array: &ArrayData,
    validity: Option<&Validity>,
) -> Result<ArrayRef, ArrowDataError> {
    use arrow_array::builder::*;
    if !array.valid(array.element_type) {
        return Err(ArrowDataError::TypeMismatch {
            name: "ARRAY offset overflow".into(),
        });
    }
    macro_rules! list {
        ($builder:ident, $values:expr, $get:expr) => {{
            let values = $values;
            let mut builder = ListBuilder::new($builder::new());
            for row in 0..array.len() {
                for i in array.range(row) {
                    if array.values.is_null(i) {
                        builder.values().append_null();
                    } else {
                        builder.values().append_value(($get)(values, i));
                    }
                }
                builder.append(validity.is_none_or(|v| v.get(row)));
            }
            Arc::new(builder.finish()) as ArrayRef
        }};
    }
    Ok(match array.values.values() {
        ColumnData::Bool(v) => list!(BooleanBuilder, v, |v: &Vec<bool>, i| v[i]),
        ColumnData::Int8(v) => list!(Int8Builder, v, |v: &Vec<i8>, i| v[i]),
        ColumnData::Int16(v) => list!(Int16Builder, v, |v: &Vec<i16>, i| v[i]),
        ColumnData::Int32(v) => list!(Int32Builder, v, |v: &Vec<i32>, i| v[i]),
        ColumnData::Int64(v) => list!(Int64Builder, v, |v: &Vec<i64>, i| v[i]),
        ColumnData::Float(v) => list!(Float32Builder, v, |v: &Vec<f32>, i| v[i]),
        ColumnData::Double(v) => list!(Float64Builder, v, |v: &Vec<f64>, i| v[i]),
        ColumnData::VarChar(v) => list!(StringBuilder, v, |v: &Vec<String>, i: usize| v[i].clone()),
        _ => {
            return Err(ArrowDataError::TypeMismatch {
                name: "ARRAY child".into(),
            });
        }
    })
}

/// `sink` 给出时，向量值追加到源缓冲区，列中只放占位（见 [`SourceVectors`]）。
fn decode_column(
    field: &FieldSchema,
    array: &ArrayRef,
    sink: Option<&mut Vec<f32>>,
) -> Result<ColumnData, ArrowDataError> {
    let n = array.len();
    if array.null_count() != 0 && !field.nullable {
        return Err(ArrowDataError::TypeMismatch {
            name: field.name.clone(),
        });
    }
    let bad = || ArrowDataError::TypeMismatch {
        name: field.name.clone(),
    };
    let values = match field.data_type {
        DataType::Array => {
            let list = array.as_any().downcast_ref::<ListArray>().ok_or_else(bad)?;
            let element_type = field.element_type.ok_or_else(bad)?;
            let offsets = list
                .value_offsets()
                .iter()
                .map(|&i| usize::try_from(i).map_err(|_| bad()))
                .collect::<Result<Vec<_>, _>>()?;
            let start = *offsets.first().ok_or_else(bad)?;
            let end = *offsets.last().ok_or_else(bad)?;
            let length = end
                .checked_sub(start)
                .filter(|_| end <= list.values().len())
                .ok_or_else(bad)?;
            let child = FieldSchema {
                nullable: true,
                ..FieldSchema::new("item", element_type)
            };
            let values = decode_column(&child, &list.values().slice(start, length), None)?;
            let ArrowType::List(item) = array.data_type() else {
                return Err(bad());
            };
            ColumnData::Array(ArrayData {
                element_type,
                element_name: item.name().clone(),
                offsets: offsets.into_iter().map(|i| i - start).collect(),
                values: Box::new(values),
            })
        }
        DataType::Bool => ColumnData::Bool(
            array
                .as_any()
                .downcast_ref::<BooleanArray>()
                .ok_or_else(bad)?
                .values()
                .iter()
                .collect(),
        ),
        DataType::Int8 => ColumnData::Int8(
            array
                .as_any()
                .downcast_ref::<Int8Array>()
                .ok_or_else(bad)?
                .values()
                .to_vec(),
        ),
        DataType::Int16 => ColumnData::Int16(
            array
                .as_any()
                .downcast_ref::<Int16Array>()
                .ok_or_else(bad)?
                .values()
                .to_vec(),
        ),
        DataType::Int32 => ColumnData::Int32(
            array
                .as_any()
                .downcast_ref::<Int32Array>()
                .ok_or_else(bad)?
                .values()
                .to_vec(),
        ),
        DataType::Timestamptz => {
            if array.data_type() != &timestamptz_type() {
                return Err(bad());
            }
            ColumnData::Int64(
                array
                    .as_any()
                    .downcast_ref::<TimestampMicrosecondArray>()
                    .ok_or_else(bad)?
                    .values()
                    .to_vec(),
            )
        }
        DataType::Int64 => ColumnData::Int64(
            array
                .as_any()
                .downcast_ref::<Int64Array>()
                .ok_or_else(bad)?
                .values()
                .to_vec(),
        ),
        DataType::Float => ColumnData::Float(
            array
                .as_any()
                .downcast_ref::<Float32Array>()
                .ok_or_else(bad)?
                .values()
                .to_vec(),
        ),
        DataType::Double => ColumnData::Double(
            array
                .as_any()
                .downcast_ref::<Float64Array>()
                .ok_or_else(bad)?
                .values()
                .to_vec(),
        ),
        DataType::VarChar | DataType::Geometry => {
            let strings = array
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(bad)?;
            ColumnData::VarChar(
                (0..n)
                    .map(|row| {
                        if strings.is_null(row) {
                            String::new()
                        } else {
                            strings.value(row).to_owned()
                        }
                    })
                    .collect(),
            )
        }
        DataType::Json => {
            let strings = array
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(bad)?;
            ColumnData::Json(
                (0..n)
                    .map(|row| {
                        if strings.is_null(row) {
                            b"null".to_vec()
                        } else {
                            strings.value(row).as_bytes().to_vec()
                        }
                    })
                    .collect(),
            )
        }
        DataType::FloatVector => {
            let list = array
                .as_any()
                .downcast_ref::<FixedSizeListArray>()
                .ok_or_else(bad)?;
            let dim = usize::try_from(list.value_length()).map_err(|_| bad())?;
            if Some(dim as i64) != field.dim {
                return Err(bad());
            }
            // 父级空行只允许出现在 nullable 字段上（函数开头已检查）：3.x 不校验非首向量字段，
            // 非 nullable 字段上的空行由此拒绝（0028「与 3.x 的差异」）。
            // Parquet 读出的 list 子字段名可为 `element`，WAL 中为 `item`；只校验值的类型与维度。
            let floats = list.values();
            let floats = floats
                .as_any()
                .downcast_ref::<Float32Array>()
                .ok_or_else(bad)?;
            if floats.len() != n.checked_mul(dim).ok_or_else(bad)? {
                return Err(bad());
            }
            // Parquet 读回的空行子元素是 null，WAL 中是写入时的零；有效行内的子元素 null 是坏数据（0038）。
            if floats.null_count() != 0
                && (0..floats.len()).any(|i| floats.is_null(i) && list.is_valid(i / dim))
            {
                return Err(bad());
            }
            let fill = |values: &mut [f32]| {
                if array.null_count() != 0 {
                    for row in (0..n).filter(|row| list.is_null(*row)) {
                        values[row * dim..(row + 1) * dim].fill(0.0);
                    }
                }
            };
            let values = match sink {
                Some(sink) => {
                    let start = sink.len();
                    sink.extend_from_slice(floats.values());
                    fill(&mut sink[start..]);
                    FloatBuf::default()
                }
                None => {
                    let mut values = floats.values().to_vec();
                    fill(&mut values);
                    values.into()
                }
            };
            ColumnData::FloatVector { dim, values }
        }
        // 只读出原始字节，不解码：3.x 打开与计数都不解码，坏行在使用时才报错（0030）。
        DataType::SparseFloatVector => {
            let binary = array
                .as_any()
                .downcast_ref::<BinaryArray>()
                .ok_or_else(bad)?;
            ColumnData::SparseFloatVector(crate::data::SparseData::from_rows((0..n).map(|row| {
                if binary.is_null(row) {
                    &[][..]
                } else {
                    binary.value(row)
                }
            })))
        }
    };
    Ok(if array.null_count() == 0 {
        values
    } else {
        values.with_validity(&(0..n).map(|row| array.is_valid(row)).collect::<Vec<_>>())
    })
}

pub fn decode_data_batch(
    schema: &CollectionSchema,
    batch: &RecordBatch,
) -> Result<DecodedData, ArrowDataError> {
    decode_batch(schema, batch, false, false, None)
}

/// 已提交源的一片：向量追加到 `sink`，列中只放占位，由 [`SourceVectors::freeze`] 换成视图。
pub(crate) fn decode_data_batch_into(
    schema: &CollectionSchema,
    batch: &RecordBatch,
    sink: &mut SourceVectors,
) -> Result<DecodedData, ArrowDataError> {
    decode_batch(schema, batch, false, false, Some(sink))
}

pub fn decode_wal_data_batch(
    schema: &CollectionSchema,
    batch: &RecordBatch,
) -> Result<DecodedData, ArrowDataError> {
    decode_batch(schema, batch, true, false, None)
}

pub fn decode_partitioned_wal_data(
    schema: &CollectionSchema,
    batch: &RecordBatch,
) -> Result<(DecodedData, PartitionLabels), ArrowDataError> {
    Ok((
        decode_batch(schema, batch, true, true, None)?,
        partition_labels(batch, 1)?,
    ))
}

fn decode_batch(
    schema: &CollectionSchema,
    batch: &RecordBatch,
    has_partition: bool,
    any_partition: bool,
    mut sink: Option<&mut SourceVectors>,
) -> Result<DecodedData, ArrowDataError> {
    let n = batch.num_rows();
    let expected = 1
        + usize::from(has_partition)
        + schema.fields.len()
        + usize::from(schema.enable_dynamic_field);
    if batch.num_columns() != expected {
        return Err(ArrowDataError::ColumnCount);
    }
    require_name(batch, 0, "_seq")?;
    if has_partition {
        require_name(batch, 1, "_partition")?;
    }
    let seq_array = batch
        .column(0)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .ok_or_else(|| ArrowDataError::TypeMismatch {
            name: "_seq".to_owned(),
        })?;
    if seq_array.null_count() != 0 {
        return Err(ArrowDataError::TypeMismatch {
            name: "_seq".to_owned(),
        });
    }
    let seqs = seq_array.values().to_vec();
    let start = if has_partition {
        let partitions = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| ArrowDataError::TypeMismatch {
                name: "_partition".to_owned(),
            })?;
        if partitions.null_count() != 0
            || (!any_partition && (0..n).any(|row| partitions.value(row) != "_default"))
        {
            return Err(ArrowDataError::TypeMismatch {
                name: "_partition".to_owned(),
            });
        }
        2
    } else {
        1
    };
    let mut columns = Vec::with_capacity(schema.fields.len());
    let mut vector = 0;
    for (offset, field) in schema.fields.iter().enumerate() {
        require_name(batch, start + offset, &field.name)?;
        let array = batch.column(start + offset);
        let field_sink = match &mut sink {
            Some(sink) if field.data_type == DataType::FloatVector => {
                vector += 1;
                Some(sink.field(vector - 1))
            }
            _ => None,
        };
        let mut column = decode_column(field, array, field_sink)?;
        if !has_partition && let ColumnData::Array(array) = column.values_mut() {
            // PyArrow 15/25 的 Parquet 读取采用 compliant nested type 的子字段名。
            array.element_name = "element".into();
        }
        columns.push(column);
    }
    let meta = if schema.enable_dynamic_field {
        require_name(batch, start + schema.fields.len(), "$meta")?;
        let array = batch.column(start + schema.fields.len());
        let strings = array
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| ArrowDataError::TypeMismatch {
                name: "$meta".to_owned(),
            })?;
        let mut meta = Vec::with_capacity(n);
        for row in 0..n {
            if strings.is_null(row) {
                meta.push(Map::new());
                continue;
            }
            let value: Value = crate::json_text::value_str(strings.value(row))
                .map_err(|source| ArrowDataError::InvalidMeta(source.to_string()))?;
            let Value::Object(map) = value else {
                return Err(ArrowDataError::InvalidMeta(format!(
                    "row {row} is not an object"
                )));
            };
            meta.push(map);
        }
        Some(meta)
    } else {
        None
    };
    Ok(DecodedData {
        seqs,
        columns,
        meta,
    })
}

fn require_name(
    batch: &RecordBatch,
    position: usize,
    expected: &str,
) -> Result<(), ArrowDataError> {
    let batch_schema = batch.schema();
    let actual = batch_schema.field(position).name();
    if actual != expected {
        return Err(ArrowDataError::ColumnName {
            position,
            expected: expected.to_owned(),
            actual: actual.to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::schema::FieldSchema;

    use super::*;

    #[test]
    fn normalized_wal_keeps_exact_json_bytes_and_validity_with_one_encoding() {
        let raw = [
            r#" {"z":1E2,"a":"中文\u0000\t\n\"\\","wide":184467440737095516160} "#,
            r#"{"negative_zero":-0.0,"exponent":1e-12,"max":1.7976931348623157e308,"min":5e-324}"#,
            r#"{"underflow":-1e-999,"nested":[true,null,{},[1,2.5]],"text":"\ud83d\ude00"}"#,
            " null\t\r\n",
            "[1,2,3]",
            "{}",
            "0.1",
        ];
        for mask in [
            None,
            Some(vec![true; raw.len()]),
            Some(vec![false; raw.len()]),
            Some((0..raw.len()).map(|i| i % 2 == 0).collect()),
        ] {
            let mut field = FieldSchema::new("j", DataType::Json);
            field.nullable = mask.is_some();
            let schema = CollectionSchema {
                functions: Vec::new(),
                fields: vec![field],
                enable_dynamic_field: true,
                properties: vec![],
            };
            let mut column = ColumnData::Json(raw.iter().map(|s| s.as_bytes().to_vec()).collect());
            if let Some(mask) = mask {
                column = column.with_validity(&mask);
            }
            let columns = vec![column];
            let seqs: Vec<_> = (1..=raw.len() as u64).collect();
            let meta = vec![
                Map::from_iter([("unicode".into(), Value::String("中文".into()))]);
                raw.len()
            ];
            let original = wal_data_batch(&schema, &seqs, "_pk_10", &columns, Some(&meta)).unwrap();
            take_json_encoding_count();
            let normalized = normalize_data_json(&schema, columns).unwrap();
            assert_eq!(take_json_encoding_count(), raw.len());
            let repeated =
                wal_data_batch(&schema, &seqs, "_pk_10", normalized.columns(), Some(&meta))
                    .unwrap();
            assert_eq!(take_json_encoding_count(), raw.len());
            assert_eq!(original, repeated);
            let optimized = normalized.wal_batch(&seqs, "_pk_10", Some(&meta)).unwrap();
            assert_eq!(take_json_encoding_count(), 0);
            assert_eq!(original, optimized);
            let strings = optimized
                .column(2)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for row in 0..raw.len() {
                let original_strings = original
                    .column(2)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap();
                assert_eq!(strings.is_valid(row), original_strings.is_valid(row));
                assert_eq!(
                    strings.value(row).as_bytes(),
                    original_strings.value(row).as_bytes()
                );
                if strings.is_valid(row) {
                    let ColumnData::Json(values) = normalized.columns()[0].values() else {
                        panic!("JSON column")
                    };
                    assert_eq!(strings.value(row).as_bytes(), values[row]);
                }
            }
        }
    }

    #[test]
    fn normalized_wal_keeps_generic_rejection_including_masked_json() {
        let schema = CollectionSchema {
            fields: vec![FieldSchema {
                nullable: true,
                ..FieldSchema::new("j", DataType::Json)
            }],
            ..Default::default()
        };
        for raw in [b"{bad".as_slice(), b"{\"a\":1e999}", &[0xff, 0xfe]] {
            let columns = vec![ColumnData::Json(vec![raw.to_vec()]).with_validity(&[false])];
            assert!(data_batch(&schema, &[1], &columns, None).is_err());
            assert!(wal_data_batch(&schema, &[1], "_default", &columns, None).is_err());
            assert!(normalize_data_json(&schema, columns).is_err());
        }
    }

    #[test]
    fn json_overflow_rejects_nested_floats_but_keeps_wide_integers_and_literal_strings() {
        for raw in [r#"{"a":1e999}"#, r#"[0,{"a":-1e999}]"#, "1E999"] {
            assert!(matches!(
                json_strings("j", &[raw.as_bytes().to_vec()]),
                Err(ArrowDataError::NonFiniteJsonNumber { .. })
            ));
        }
        let cases = [
            (r#"{"a":1e5}"#, r#"{"a": 100000.0}"#),
            (r#"{"a":1e-999}"#, r#"{"a": 0.0}"#),
            (
                r#"{"a":9223372036854775808}"#,
                r#"{"a": 9223372036854775808}"#,
            ),
            (
                r#"{"a":"Infinity","b":"三"}"#,
                r#"{"a": "Infinity", "b": "三"}"#,
            ),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                json_strings("j", &[raw.as_bytes().to_vec()]).unwrap(),
                [expected]
            );
        }
        let huge_integer = "9".repeat(400);
        assert_eq!(
            json_strings("j", &[huge_integer.as_bytes().to_vec()]).unwrap(),
            [huge_integer]
        );
    }

    /// 3.x 的稀疏列是 `pa.binary()`；读取只取原始字节，不解码也不重排（坏行在使用时才报错，0030）。
    #[test]
    fn sparse_column_is_raw_nullable_binary() {
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut sparse = FieldSchema::new("sp", DataType::SparseFloatVector);
        sparse.nullable = true;
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, sparse],
            enable_dynamic_field: false,
            properties: Vec::new(),
        };
        // 乱序、重复与长度不是 8 的倍数的行原样保留。
        let unsorted: Vec<u8> = [(5u32, 1.0f32), (1, 2.0), (5, 3.0)]
            .iter()
            .flat_map(|(d, w)| d.to_le_bytes().into_iter().chain(w.to_le_bytes()))
            .collect();
        let rows = crate::data::SparseData::from_rows([unsorted.clone(), vec![], vec![1, 2, 3]]);
        let column = ColumnData::SparseFloatVector(rows).with_validity(&[true, false, true]);
        let batch = data_batch(
            &schema,
            &[1, 2, 3],
            &[ColumnData::Int64(vec![1, 2, 3]), column.clone()],
            None,
        )
        .unwrap();
        assert_eq!(batch.schema().field(2).data_type(), &ArrowType::Binary);
        assert!(batch.schema().field(2).is_nullable());
        let decoded = decode_data_batch(&schema, &batch).unwrap();
        assert_eq!(decoded.columns[1], column);
        let ColumnData::SparseFloatVector(rows) = decoded.columns[1].values() else {
            panic!("sparse column lost its type");
        };
        assert_eq!(rows.row(0), unsorted.as_slice());
        assert_eq!(rows.row(2), &[1, 2, 3]);
    }

    fn nullable_vector_schema(nullable: bool) -> CollectionSchema {
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut v = FieldSchema::new("v", DataType::FloatVector);
        v.dim = Some(2);
        v.nullable = nullable;
        CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, v],
            enable_dynamic_field: false,
            properties: Vec::new(),
        }
    }

    /// 空行写成父级 null、子元素为零（0038）；WAL 批与 Parquet 都读回同一列，Parquet 读出的空行子元素是
    /// null，读取时填零。
    #[test]
    fn nullable_vector_round_trips_through_batch_and_parquet() {
        let schema = nullable_vector_schema(true);
        let column = ColumnData::FloatVector {
            dim: 2,
            values: vec![1.0, 2.0, 0.0, 0.0, 3.0, 4.0].into(),
        }
        .with_validity(&[true, false, true]);
        let batch = data_batch(
            &schema,
            &[1, 2, 3],
            &[ColumnData::Int64(vec![1, 2, 3]), column.clone()],
            None,
        )
        .unwrap();
        let list = batch
            .column(2)
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .unwrap();
        assert_eq!(list.null_count(), 1);
        assert_eq!(list.values().null_count(), 0);
        assert_eq!(
            decode_data_batch(&schema, &batch).unwrap().columns[1],
            column
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.parquet");
        crate::storage::parquet_file::write_new(&path, &batch).unwrap();
        let read = crate::storage::parquet_file::read_all(&path, None).unwrap();
        let read_list = read[0]
            .column(2)
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .unwrap();
        assert_eq!(read_list.values().null_count(), 2);
        assert_eq!(
            decode_data_batch(&schema, &read[0]).unwrap().columns[1],
            column
        );

        // 全部有效的 nullable 列不带空值位图：pyarrow 15 / 25 的 3.x 照常能读。
        let plain = ColumnData::FloatVector {
            dim: 2,
            values: vec![1.0, 2.0].into(),
        }
        .with_validity(&[true]);
        let batch = data_batch(&schema, &[1], &[ColumnData::Int64(vec![1]), plain], None).unwrap();
        assert!(batch.column(2).nulls().is_none());
    }

    /// 有效行内的子元素 null、非 nullable 字段上的父级 null 都是坏数据。
    #[test]
    fn vector_nulls_outside_nullable_parent_rows_are_rejected() {
        let item = Arc::new(Field::new("item", ArrowType::Float32, true));
        let batch = |schema: &CollectionSchema, list: FixedSizeListArray| {
            RecordBatch::try_new(
                Arc::new(data_schema(schema).unwrap()),
                vec![
                    Arc::new(UInt64Array::from(vec![1_u64, 2])),
                    Arc::new(Int64Array::from(vec![1_i64, 2])),
                    Arc::new(list),
                ],
            )
            .unwrap()
        };
        let child_null = FixedSizeListArray::try_new(
            item.clone(),
            2,
            Arc::new(Float32Array::from(vec![
                Some(1.0),
                None,
                Some(0.0),
                Some(0.0),
            ])),
            None,
        )
        .unwrap();
        let schema = nullable_vector_schema(true);
        assert!(decode_data_batch(&schema, &batch(&schema, child_null)).is_err());

        let parent_null = FixedSizeListArray::try_new(
            item,
            2,
            Arc::new(Float32Array::from(vec![1.0, 2.0, 0.0, 0.0])),
            Some(vec![true, false].into()),
        )
        .unwrap();
        let strict = nullable_vector_schema(false);
        let mut lenient = strict.clone();
        lenient.fields[1].nullable = true;
        let rejected = batch(&lenient, parent_null);
        assert!(decode_data_batch(&strict, &rejected).is_err());
        assert!(decode_data_batch(&lenient, &rejected).is_ok());
    }

    #[test]
    fn m1_dense_schema_matches_3x_wal_columns() {
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut vector = FieldSchema::new("vector", DataType::FloatVector);
        vector.dim = Some(2);
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, vector],
            enable_dynamic_field: false,
            properties: Vec::new(),
        };
        let batch = wal_data_batch(
            &schema,
            &[1, 2],
            "_default",
            &[
                ColumnData::Int64(vec![10, 20]),
                ColumnData::FloatVector {
                    dim: 2,
                    values: vec![1.0, 2.0, 3.0, 4.0].into(),
                },
            ],
            None,
        )
        .unwrap();
        assert_eq!(batch.num_rows(), 2);
        assert_eq!(batch.schema().fields().len(), 4);
        assert_eq!(
            batch.schema().field(3).data_type(),
            &ArrowType::FixedSizeList(Arc::new(Field::new("item", ArrowType::Float32, true)), 2)
        );
    }

    #[test]
    fn json_field_preserves_key_order_and_meta_sorts_recursively() {
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut vector = FieldSchema::new("vector", DataType::FloatVector);
        vector.dim = Some(2);
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, vector, FieldSchema::new("j", DataType::Json)],
            enable_dynamic_field: true,
            properties: Vec::new(),
        };
        let Value::Object(meta) =
            crate::json_text::value_str(r#"{"z":{"b":1,"a":2},"a":"中文"}"#).unwrap()
        else {
            panic!("object fixture");
        };
        let batch = data_batch(
            &schema,
            &[1],
            &[
                ColumnData::Int64(vec![1]),
                ColumnData::FloatVector {
                    dim: 2,
                    values: vec![1.0, 2.0].into(),
                },
                ColumnData::Json(vec![
                    r#"{"z":1E2,"a":"中文","wide":184467440737095516160}"#
                        .as_bytes()
                        .to_vec(),
                ]),
            ],
            Some(&[meta]),
        )
        .unwrap();
        let json = batch
            .column(3)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(
            json.value(0),
            r#"{"z": 100.0, "a": "中文", "wide": 184467440737095516160}"#
        );
        let meta = batch
            .column(4)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(
            meta.value(0),
            r#"{"a": "\u4e2d\u6587", "z": {"a": 2, "b": 1}}"#
        );
    }

    /// serde_json 的数字私有键在用户数据里是普通键：JSON 列原样规范化，`$meta` 排序后私有键排到首位，
    /// 写出与读回都保持对象（排序后首位曾让 flush 与恢复失败）。
    #[test]
    fn private_number_key_stays_an_object_through_write_and_decode() {
        const T: &str = "$serde_json::private::Number";
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut vector = FieldSchema::new("vector", DataType::FloatVector);
        vector.dim = Some(2);
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, vector, FieldSchema::new("j", DataType::Json)],
            enable_dynamic_field: true,
            properties: Vec::new(),
        };
        let json = [
            format!(r#"{{"{T}":"1"}}"#),
            format!(r#"{{"b":2,"{T}":"abc"}}"#),
            format!(r#"[{{"{T}":"1.5e3"}}]"#),
        ];
        let metas: Vec<Map<String, Value>> = [
            format!(r#"{{"x":{{"b":2,"{T}":"1"}}}}"#),
            format!(r#"{{"{T}":"1","y":3}}"#),
            format!(r#"{{"{T}":{{"{T}":"2"}}}}"#),
        ]
        .iter()
        .map(|text| {
            crate::json_text::value_str(text)
                .unwrap()
                .as_object()
                .unwrap()
                .clone()
        })
        .collect();
        let batch = data_batch(
            &schema,
            &[1, 2, 3],
            &[
                ColumnData::Int64(vec![1, 2, 3]),
                ColumnData::FloatVector {
                    dim: 2,
                    values: vec![0.0; 6].into(),
                },
                ColumnData::Json(json.iter().map(|t| t.as_bytes().to_vec()).collect()),
            ],
            Some(&metas),
        )
        .unwrap();
        let written = batch
            .column(4)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(
            written.value(0),
            format!(r#"{{"x": {{"{T}": "1", "b": 2}}}}"#)
        );
        let decoded = decode_data_batch(&schema, &batch).unwrap();
        assert_eq!(decoded.meta.unwrap(), metas);
        let ColumnData::Json(rows) = &decoded.columns[2] else {
            panic!("json column");
        };
        for (row, text) in rows.iter().zip(&json) {
            assert_eq!(
                crate::json_text::value(row).unwrap(),
                crate::json_text::value_str(text).unwrap()
            );
        }
    }

    fn two_int_schema() -> CollectionSchema {
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let mut vector = FieldSchema::new("vector", DataType::FloatVector);
        vector.dim = Some(2);
        CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk, FieldSchema::new("score", DataType::Int64), vector],
            enable_dynamic_field: false,
            properties: Vec::new(),
        }
    }

    fn swapped_batch(batch: &RecordBatch, left: usize, right: usize) -> RecordBatch {
        let mut fields = batch
            .schema()
            .fields()
            .iter()
            .map(|field| field.as_ref().clone())
            .collect::<Vec<_>>();
        fields.swap(left, right);
        let mut columns = batch.columns().to_vec();
        columns.swap(left, right);
        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap()
    }

    #[test]
    fn same_type_data_field_swap_is_rejected() {
        let schema = two_int_schema();
        let columns = [
            ColumnData::Int64(vec![1]),
            ColumnData::Int64(vec![99]),
            ColumnData::FloatVector {
                dim: 2,
                values: vec![1.0, 2.0].into(),
            },
        ];
        let data = data_batch(&schema, &[1], &columns, None).unwrap();
        let swapped = swapped_batch(&data, 1, 2);
        assert!(matches!(
            decode_data_batch(&schema, &swapped),
            Err(ArrowDataError::ColumnName { position: 1, .. })
        ));
        let wal = wal_data_batch(&schema, &[1], "_default", &columns, None).unwrap();
        let swapped = swapped_batch(&wal, 2, 3);
        assert!(matches!(
            decode_wal_data_batch(&schema, &swapped),
            Err(ArrowDataError::ColumnName { position: 2, .. })
        ));
    }

    #[test]
    fn delta_names_are_checked_in_parquet_and_wal() {
        let schema = two_int_schema();
        let delta = delta_batch(&schema, &[Pk::Int64(1)], &[2]).unwrap();
        let wrong_schema = Schema::new(vec![
            Field::new("score", ArrowType::Int64, false),
            Field::new("_seq", ArrowType::UInt64, false),
        ]);
        let renamed =
            RecordBatch::try_new(Arc::new(wrong_schema), delta.columns().to_vec()).unwrap();
        assert!(matches!(
            decode_delta_batch(&schema, &renamed),
            Err(ArrowDataError::ColumnName { position: 0, .. })
        ));

        let mut varchar_pk = FieldSchema::new("id", DataType::VarChar);
        varchar_pk.is_primary = true;
        let mut vector = FieldSchema::new("vector", DataType::FloatVector);
        vector.dim = Some(2);
        let varchar_schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![varchar_pk, vector],
            enable_dynamic_field: false,
            properties: Vec::new(),
        };
        let wal = wal_delta_batch(
            &varchar_schema,
            &[Pk::VarChar("a".to_owned())],
            &[2],
            "_all",
        )
        .unwrap();
        let swapped = swapped_batch(&wal, 0, 2);
        assert!(matches!(
            decode_wal_delta_batch(&varchar_schema, &swapped),
            Err(ArrowDataError::ColumnName { position: 0, .. })
        ));
    }
}
