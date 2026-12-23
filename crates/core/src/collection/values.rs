//! 输入行值的类型校验、JSON 规范化及 `InputValues` 与 `ColumnData` 之间的转换辅助。

use super::*;

pub(super) fn input_pk(values: &InputValues, row: usize) -> Option<Pk> {
    if values.is_null(row) {
        return None;
    }
    match values.values() {
        InputValues::Int(v) => Some(Pk::Int64(v[row])),
        InputValues::Str(v) => Some(Pk::VarChar(v[row].clone())),
        InputValues::JsonValues(v) => v[row]
            .as_i64()
            .map(Pk::Int64)
            .or_else(|| v[row].as_str().map(|v| Pk::VarChar(v.to_owned()))),
        _ => None,
    }
}

/// BM25 输入值：只有字符串参与分词（3.x `BM25Expr` 把非字符串当作没有文本）。
pub(super) fn input_text(values: &InputValues, row: usize) -> Option<&str> {
    if values.is_null(row) {
        return None;
    }
    match values.values() {
        InputValues::Str(v) => Some(v[row].as_str()),
        InputValues::JsonValues(v) => v[row].as_str(),
        _ => None,
    }
}

pub(super) fn column_text(column: &ColumnData, row: usize) -> Option<&str> {
    match column {
        ColumnData::Nullable { values, validity } => validity
            .get(row)
            .then(|| column_text(values, row))
            .flatten(),
        ColumnData::VarChar(v) => Some(v[row].as_str()),
        _ => None,
    }
}

pub(super) fn input_row(values: &InputValues, row: usize) -> InputValues {
    match values {
        InputValues::Array(rows) => InputValues::Array(vec![rows[row].clone()]),
        InputValues::Null(_) => InputValues::Null(1),
        InputValues::JsonValues(v) => InputValues::JsonValues(vec![v[row].clone()]),
        InputValues::Nullable { values, validity } => {
            if validity.get(row) {
                input_row(values, row)
            } else {
                InputValues::Null(1)
            }
        }
        InputValues::Bool(v) => InputValues::Bool(vec![v[row]]),
        InputValues::Int(v) => InputValues::Int(vec![v[row]]),
        InputValues::Float(v) => InputValues::Float(vec![v[row]]),
        InputValues::Str(v) => InputValues::Str(vec![v[row].clone()]),
        InputValues::Json(v) => InputValues::Json(vec![v[row].clone()]),
        InputValues::FloatVector { dim, values } => InputValues::FloatVector {
            dim: *dim,
            values: values[row * dim..(row + 1) * dim].to_vec(),
        },
        InputValues::SparseFloatVector(rows) => {
            InputValues::SparseFloatVector(vec![rows[row].clone()])
        }
    }
}

/// 存储列的一行作为写入值。稀疏行按 3.x partial upsert 的 `bytes_to_sparse` 解码，长度不对时报错。
pub(crate) fn input_from_column(column: &ColumnData, row: usize) -> Result<InputValues> {
    Ok(match column {
        ColumnData::Array(array) => InputValues::Array(vec![Some(array.input(row))]),
        ColumnData::Nullable { values, validity } => {
            if validity.get(row) {
                input_from_column(values, row)?
            } else {
                InputValues::Null(1)
            }
        }
        ColumnData::Bool(v) => InputValues::Bool(vec![v[row]]),
        ColumnData::Int8(v) => InputValues::Int(vec![i64::from(v[row])]),
        ColumnData::Int16(v) => InputValues::Int(vec![i64::from(v[row])]),
        ColumnData::Int32(v) => InputValues::Int(vec![i64::from(v[row])]),
        ColumnData::Int64(v) => InputValues::Int(vec![v[row]]),
        ColumnData::Float(v) => InputValues::Float(vec![f64::from(v[row])]),
        ColumnData::Double(v) => InputValues::Float(vec![v[row]]),
        ColumnData::VarChar(v) => InputValues::Str(vec![v[row].clone()]),
        ColumnData::Json(v) => InputValues::Json(vec![v[row].clone()]),
        ColumnData::FloatVector { dim, values } => InputValues::FloatVector {
            dim: *dim,
            values: values[row * dim..(row + 1) * dim].to_vec(),
        },
        ColumnData::SparseFloatVector(rows) => {
            InputValues::SparseFloatVector(vec![crate::data::sparse::decode(rows.row(row))?])
        }
    })
}

pub(crate) fn input_from_column_all(column: &ColumnData) -> Result<InputValues> {
    Ok(match column {
        ColumnData::Array(array) => {
            InputValues::Array((0..array.len()).map(|row| Some(array.input(row))).collect())
        }
        ColumnData::Nullable { values, validity } => InputValues::Nullable {
            values: Box::new(input_from_column_all(values)?),
            validity: validity.clone(),
        },
        ColumnData::Bool(v) => InputValues::Bool(v.clone()),
        ColumnData::Int8(v) => InputValues::Int(v.iter().map(|x| i64::from(*x)).collect()),
        ColumnData::Int16(v) => InputValues::Int(v.iter().map(|x| i64::from(*x)).collect()),
        ColumnData::Int32(v) => InputValues::Int(v.iter().map(|x| i64::from(*x)).collect()),
        ColumnData::Int64(v) => InputValues::Int(v.clone()),
        ColumnData::Float(v) => InputValues::Float(v.iter().map(|x| f64::from(*x)).collect()),
        ColumnData::Double(v) => InputValues::Float(v.clone()),
        ColumnData::VarChar(v) => InputValues::Str(v.clone()),
        ColumnData::Json(v) => InputValues::Json(v.clone()),
        ColumnData::FloatVector { dim, values } => InputValues::FloatVector {
            dim: *dim,
            values: values.to_vec(),
        },
        ColumnData::SparseFloatVector(rows) => InputValues::SparseFloatVector(
            rows.rows()
                .map(crate::data::sparse::decode)
                .collect::<Result<_>>()?,
        ),
    })
}

pub(super) fn pk_at(column: &ColumnData, row: usize) -> Pk {
    match column {
        ColumnData::Int64(v) => Pk::Int64(v[row]),
        ColumnData::VarChar(v) => Pk::VarChar(v[row].clone()),
        // schema 校验保证主键列只能是 INT64 或 VARCHAR。
        _ => unreachable!("primary key column must be INT64 or VARCHAR"),
    }
}

pub(super) fn parse_dynamic_json(field: &str, text: &[u8]) -> Result<Value> {
    parse_json(field, text)
}

pub(super) fn parse_json(field: &str, text: &[u8]) -> Result<Value> {
    crate::json_text::value(text).map_err(|e| {
        EngineError::schema(format!(
            "field {} value is not valid JSON: {e}",
            py_repr(field)
        ))
    })
}

/// 不在 schema 中的列作为动态字段时的 JSON 值。
pub(super) fn to_json(name: &str, values: &InputValues, row: usize) -> Result<Value> {
    Ok(match values {
        InputValues::Array(rows) => match &rows[row] {
            None => Value::Null,
            Some(items) => Value::Array(
                (0..items.len())
                    .map(|i| to_json(name, items, i))
                    .collect::<Result<_>>()?,
            ),
        },
        InputValues::Null(_) => Value::Null,
        InputValues::JsonValues(v) => v[row].clone(),
        InputValues::Nullable { values, validity } => {
            if validity.get(row) {
                to_json(name, values, row)?
            } else {
                if matches!(values.values(), InputValues::Json(_)) {
                    to_json(name, values, row)?;
                }
                Value::Null
            }
        }
        InputValues::Bool(v) => Value::Bool(v[row]),
        InputValues::Int(v) => Value::from(v[row]),
        InputValues::Float(v) => json_number(name, v[row])?,
        InputValues::Str(v) => Value::String(v[row].clone()),
        InputValues::Json(v) => parse_dynamic_json(name, &v[row])?,
        InputValues::FloatVector { dim, values } => Value::Array(
            values[row * dim..(row + 1) * dim]
                .iter()
                .map(|x| json_number(name, f64::from(*x)))
                .collect::<Result<_>>()?,
        ),
        // 3.x 的 dict 经 `json.dumps` 把整数键写成字符串。
        InputValues::SparseFloatVector(rows) => Value::Object(
            rows[row]
                .iter()
                .map(|&(dim, weight)| Ok((dim.to_string(), json_number(name, f64::from(weight))?)))
                .collect::<Result<_>>()?,
        ),
    })
}

fn json_number(name: &str, v: f64) -> Result<Value> {
    serde_json::Number::from_f64(v)
        .map(Value::Number)
        .ok_or_else(|| {
            EngineError::schema(format!(
                "field {} value {} is not representable in JSON",
                py_repr(name),
                py_float_repr(v)
            ))
        })
}

/// 3.x `_DTYPE_PYTHON_CHECK` 与 VARCHAR 长度检查。
pub(super) fn check_value(field: &FieldSchema, values: &InputValues, row: usize) -> Result<()> {
    if field.data_type == DataType::Array {
        if values.is_null(row) {
            return if field.nullable {
                Ok(())
            } else {
                Err(EngineError::schema(format!(
                    "ARRAY field {} missing and not nullable / no default",
                    py_repr(&field.name)
                )))
            };
        }
        let len = crate::data::array::row_len(values, row).ok_or_else(|| {
            EngineError::schema(format!(
                "ARRAY field {} must be list/tuple, got {}",
                py_repr(&field.name),
                py_type_name(values, row)
            ))
        })?;
        if let Some(max) = field.max_capacity
            && (len as i128) > i128::from(max)
        {
            return Err(EngineError::schema(format!(
                "ARRAY field {} has {len} elements, exceeds max_capacity={max}",
                py_repr(&field.name)
            )));
        }
        return Ok(());
    }
    if values.is_null(row) {
        return if field.nullable {
            Ok(())
        } else {
            Err(EngineError::schema(format!(
                "field {} is None but not nullable",
                py_repr(&field.name)
            )))
        };
    }
    if let InputValues::JsonValues(values) = values {
        let value = &values[row];
        let integer = value
            .as_number()
            .filter(|n| !n.as_str().contains(['.', 'e', 'E']));
        let ok = match field.data_type {
            DataType::Bool => value.is_boolean(),
            DataType::Int64 => {
                integer.is_some_and(|n| !field.is_partition_key || n.as_i64().is_some())
            }
            DataType::Int8 => integer
                .and_then(|n| n.as_i64())
                .is_some_and(|v| i8::try_from(v).is_ok()),
            DataType::Int16 => integer
                .and_then(|n| n.as_i64())
                .is_some_and(|v| i16::try_from(v).is_ok()),
            DataType::Int32 => integer
                .and_then(|n| n.as_i64())
                .is_some_and(|v| i32::try_from(v).is_ok()),
            DataType::Float | DataType::Double => value.is_number(),
            DataType::VarChar => {
                if let Some(text) = value.as_str() {
                    if let Some(max) = field.max_length
                        && text.chars().count() as i64 > max
                    {
                        return Err(EngineError::schema(format!(
                            "VARCHAR field {} value length {} exceeds max_length={max}",
                            py_repr(&field.name),
                            text.chars().count()
                        )));
                    }
                    true
                } else {
                    false
                }
            }
            DataType::Json => true,
            DataType::Geometry => value.as_str().is_some_and(crate::geometry::is_valid),
            DataType::Timestamptz => {
                let micros = integer.and_then(|n| n.as_i64()).ok_or_else(|| {
                    EngineError::invalid("Python int too large to convert to C long")
                })?;
                crate::timestamptz::check_micros(micros)?;
                true
            }
            DataType::Array => unreachable!("ARRAY has separate outer validation"),
            DataType::FloatVector | DataType::SparseFloatVector => false,
        };
        return if ok {
            Ok(())
        } else {
            // key 的宽整数在 P1 拒绝，诊断仍保留 Python int 的十进制文本。
            // 只处理本片新增 key；非 key 的既有默认值诊断不在这里改动。
            let value_repr = if field.is_partition_key {
                integer
                    .map(|n| {
                        n.as_i64()
                            .map_or_else(|| n.as_str().to_owned(), |n| n.to_string())
                    })
                    .unwrap_or_else(|| py_json_repr(value))
            } else {
                py_json_repr(value)
            };
            Err(EngineError::schema(format!(
                "field {} value {} does not match dtype {}",
                py_repr(&field.name),
                value_repr,
                field.data_type.qualified()
            )))
        };
    }
    let values = values.values();
    let ok = match (field.data_type, values) {
        (DataType::Bool, InputValues::Bool(_)) => true,
        (DataType::Int8, InputValues::Int(v)) => i8::try_from(v[row]).is_ok(),
        (DataType::Int16, InputValues::Int(v)) => i16::try_from(v[row]).is_ok(),
        (DataType::Int32, InputValues::Int(v)) => i32::try_from(v[row]).is_ok(),
        (DataType::Int64, InputValues::Int(_)) => true,
        (DataType::Timestamptz, InputValues::Int(v)) => {
            crate::timestamptz::check_micros(v[row])?;
            true
        }
        // 原始 gRPC 把字符串放进 VARCHAR 槽（type 21）时，3.x 由引擎按 schema 解析：越界报 1，其余解析失败按类型不符报 6。
        (DataType::Timestamptz, InputValues::Str(v)) => match crate::timestamptz::parse(&v[row]) {
            Ok(_) => true,
            Err(error @ EngineError::InvalidArgument(_)) => return Err(error),
            Err(_) => false,
        },
        (DataType::Float | DataType::Double, InputValues::Int(_) | InputValues::Float(_)) => true,
        (DataType::VarChar, InputValues::Str(v)) => {
            if let Some(max) = field.max_length {
                let len = v[row].chars().count();
                if i64::try_from(len).is_ok_and(|l| l > max) {
                    return Err(EngineError::schema(format!(
                        "VARCHAR field {} value length {len} exceeds max_length={max}",
                        py_repr(&field.name)
                    )));
                }
            }
            true
        }
        (DataType::Geometry, InputValues::Str(v)) => crate::geometry::is_valid(&v[row]),
        (DataType::Json, InputValues::Json(v)) => {
            // JSON 的 null 在 3.x 中即 None。
            if parse_json(&field.name, &v[row])?.is_null() && !field.nullable {
                return Err(EngineError::schema(format!(
                    "field {} is None but not nullable",
                    py_repr(&field.name)
                )));
            }
            true
        }
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(EngineError::schema(format!(
            "field {} value {} does not match dtype {}",
            py_repr(&field.name),
            py_value_repr(values, row),
            field.data_type.qualified()
        )))
    }
}

/// 保存可能在 Upsert/default 处理时被替换的原始 JSON，在字段校验阶段再报告错误。
pub(super) fn retain_masked_json<'a>(
    supplied: &HashMap<&'a str, &'a InputValues>,
    checks: &mut HashMap<&'a str, Vec<&'a InputValues>>,
) {
    for (&name, &values) in supplied {
        if matches!(values, InputValues::Nullable { values, .. } if matches!(values.as_ref(), InputValues::Json(_)))
        {
            checks.entry(name).or_default().push(values);
        }
    }
}

/// JSON null 只允许首尾的四种 JSON 空白；不解析普通 JSON，也不把畸形文本视为空值。
pub(super) fn json_text_is_null(text: &[u8]) -> bool {
    let whitespace = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r');
    let start = text
        .iter()
        .position(|byte| !whitespace(byte))
        .unwrap_or(text.len());
    text[start..]
        .strip_prefix(b"null")
        .is_some_and(|suffix| suffix.iter().all(whitespace))
}

pub(super) fn input_is_null(values: &InputValues, row: usize) -> bool {
    let semantic = match values.values() {
        // 存在性探测只识别 JSON null；畸形文本视为非空，由后续字段类型/JSON 校验拒绝。
        // 这样主键/向量存在性检查不会提前报告 JSON 错误；被掩码替换的值另由 json_checks 检查。
        InputValues::Json(v) => json_text_is_null(&v[row]),
        InputValues::JsonValues(v) => v[row].is_null(),
        InputValues::Null(_) => true,
        _ => false,
    };
    semantic || values.is_null(row)
}

pub(super) fn resolved_input<'a>(
    field: &FieldSchema,
    values: Option<&'a InputValues>,
    row: usize,
) -> Result<Option<(std::borrow::Cow<'a, InputValues>, usize)>> {
    if let Some(values) = values
        && !input_is_null(values, row)
    {
        return Ok(Some((std::borrow::Cow::Borrowed(values.values()), row)));
    }
    if let Some(default) = field.default_value.as_ref().filter(|v| !v.is_null()) {
        return Ok(Some((
            std::borrow::Cow::Owned(InputValues::JsonValues(vec![default.clone()])),
            0,
        )));
    }
    if values.is_some() || field.nullable {
        return Ok(Some((std::borrow::Cow::Owned(InputValues::Null(1)), 0)));
    }
    Ok(None)
}

pub(super) fn convert_optional(
    field: &FieldSchema,
    values: Option<&InputValues>,
    n: usize,
) -> Result<ColumnData> {
    // nullable 向量整列转换，不逐行克隆；空行的值槽清零，不保留调用方放在那里的值（0038）。
    if field.nullable
        && let Some(InputValues::Nullable {
            values: inner,
            validity,
        }) = values
        && let InputValues::FloatVector { dim, values: data } = inner.as_ref()
    {
        let valid: Vec<bool> = (0..n).map(|row| validity.get(row)).collect();
        let expected = field_dim(field);
        // 有效行的 dim 已由 validate_row / check_other_vectors 检查；全部为空的列不看 dim（3.x 按
        // schema 的 dim 补零），这里按 schema 的 dim 重建，不能把别的 dim 存进列里。
        let (dim, mut data) = if *dim == expected {
            (*dim, data.clone())
        } else if valid.iter().all(|v| !v) {
            (expected, vec![0.0; n.saturating_mul(expected)])
        } else {
            return Err(EngineError::schema(format!(
                "vector field {} expected dim {expected}, got {dim}",
                py_repr(&field.name)
            )));
        };
        for (row, _) in valid.iter().enumerate().filter(|(_, v)| !**v) {
            data[row * dim..(row + 1) * dim].fill(0.0);
        }
        return Ok(ColumnData::FloatVector {
            dim,
            values: data.into(),
        }
        .with_validity(&valid));
    }
    if let Some(values) = values
        && !matches!(
            values,
            InputValues::Nullable { .. } | InputValues::Null(_) | InputValues::JsonValues(_)
        )
    {
        let contains_null = if let InputValues::Array(rows) = values {
            rows.iter().any(Option::is_none)
        } else if let InputValues::Json(raw) = values {
            raw.iter().any(|text| json_text_is_null(text))
        } else {
            false
        };
        if !contains_null {
            return convert_nonnull(field, values);
        }
    }
    let mut column = ColumnData::empty(field);
    for row in 0..n {
        let (input, index) = resolved_input(field, values, row)?.ok_or_else(|| {
            EngineError::schema(format!(
                "field {} missing and not nullable / no default",
                py_repr(&field.name)
            ))
        })?;
        let converted = if input.is_null(index) {
            if !field.nullable {
                return Err(EngineError::schema(format!(
                    "field {} is None but not nullable",
                    py_repr(&field.name)
                )));
            }
            ColumnData::nulls(field, 1)
        } else if field.data_type == DataType::Array {
            crate::data::array::convert(field, &input_row(&input, index))?
        } else if let InputValues::JsonValues(values) = input.as_ref() {
            let value = &values[index];
            let concrete = if field.data_type == DataType::Json {
                // 默认值沿用 0004 已登记的 JSON 顶层标量/字符串规则。
                InputValues::Json(vec![crate::pyjson::dumps_unicode(value).into_bytes()])
            } else {
                match value {
                    Value::Bool(v) => InputValues::Bool(vec![*v]),
                    Value::String(v) => InputValues::Str(vec![v.clone()]),
                    Value::Number(v) if !v.as_str().contains(['.', 'e', 'E']) => {
                        InputValues::Int(vec![v.as_i64().ok_or_else(|| {
                            EngineError::invalid("Python int too large to convert to C long")
                        })?])
                    }
                    Value::Number(v) => InputValues::Float(vec![v.as_f64().ok_or_else(|| {
                        EngineError::invalid("float value cannot be represented")
                    })?]),
                    _ => return Err(EngineError::schema("invalid default value type")),
                }
            };
            convert_nonnull(field, &concrete)?
        } else {
            convert_nonnull(field, &input_row(&input, index))?
        };
        column.push_row(&converted, 0);
    }
    Ok(column)
}

/// 校验通过后按字段类型转换为存储列。
pub(super) fn convert_nonnull(field: &FieldSchema, values: &InputValues) -> Result<ColumnData> {
    if field.data_type == DataType::Array {
        return crate::data::array::convert(field, values);
    }
    let mismatch = || {
        EngineError::schema(format!(
            "field {} values do not match dtype {}",
            py_repr(&field.name),
            field.data_type.qualified()
        ))
    };
    Ok(match (field.data_type, values) {
        (DataType::Bool, InputValues::Bool(v)) => ColumnData::Bool(v.clone()),
        (DataType::Int8, InputValues::Int(v)) => ColumnData::Int8(narrow(v).ok_or_else(mismatch)?),
        (DataType::Int16, InputValues::Int(v)) => {
            ColumnData::Int16(narrow(v).ok_or_else(mismatch)?)
        }
        (DataType::Int32, InputValues::Int(v)) => {
            ColumnData::Int32(narrow(v).ok_or_else(mismatch)?)
        }
        (DataType::Int64, InputValues::Int(v)) => ColumnData::Int64(v.clone()),
        (DataType::Timestamptz, InputValues::Int(v)) => {
            v.iter()
                .try_for_each(|&micros| crate::timestamptz::check_micros(micros))?;
            ColumnData::Int64(v.clone())
        }
        (DataType::Timestamptz, InputValues::Str(v)) => ColumnData::Int64(
            v.iter()
                .map(|text| crate::timestamptz::parse(text))
                .collect::<Result<_>>()?,
        ),
        // 3.x 以 float32 存 FLOAT、float64 存 DOUBLE；整数由 pyarrow 转换，不能精确表示时报错。
        (DataType::Float, InputValues::Int(v)) => ColumnData::Float(
            v.iter()
                .map(|x| exact_int(*x, 1 << 24, "single").map(|x| x as f32))
                .collect::<Result<_>>()?,
        ),
        (DataType::Float, InputValues::Float(v)) => {
            ColumnData::Float(v.iter().map(|x| *x as f32).collect())
        }
        (DataType::Double, InputValues::Int(v)) => ColumnData::Double(
            v.iter()
                .map(|x| exact_int(*x, 1 << 53, "double").map(|x| x as f64))
                .collect::<Result<_>>()?,
        ),
        (DataType::Double, InputValues::Float(v)) => ColumnData::Double(v.clone()),
        (DataType::VarChar | DataType::Geometry, InputValues::Str(v)) => {
            ColumnData::VarChar(v.clone())
        }
        (DataType::Json, InputValues::Json(v)) => ColumnData::Json(v.clone()),
        (DataType::FloatVector, InputValues::FloatVector { dim, values }) => {
            ColumnData::FloatVector {
                dim: *dim,
                values: values.clone().into(),
            }
        }
        // 已经过 `check_sparse`；存规范化后按维度排序的字节，与 3.x `sparse_to_bytes` 相同。函数输出
        // 由写入生成、已按维度排序，3.x 不校验它，原样编码。
        (DataType::SparseFloatVector, InputValues::SparseFloatVector(rows)) => {
            ColumnData::SparseFloatVector(crate::data::SparseData::from_rows(
                rows.iter()
                    .map(|pairs| {
                        if field.is_function_output {
                            Ok(crate::data::sparse::encode(pairs))
                        } else {
                            sparse_value(&field.name, pairs)
                                .map(|v| crate::data::sparse::encode(&v))
                        }
                    })
                    .collect::<Result<Vec<_>>>()?,
            ))
        }
        _ => return Err(mismatch()),
    })
}

/// pyarrow 把整数转成浮点时要求能精确表示（|x| ≤ 2^24 或 2^53），否则报 ArrowInvalid（3.x 中 code 1）。
pub(crate) fn exact_int(x: i64, limit: i64, precision: &str) -> Result<i64> {
    if x.unsigned_abs() > limit.unsigned_abs() {
        return Err(EngineError::invalid(format!(
            "Integer value {x} is outside of the range exactly representable by a IEEE 754 {precision} precision value"
        )));
    }
    Ok(x)
}

fn narrow<T: TryFrom<i64>>(v: &[i64]) -> Option<Vec<T>> {
    v.iter().map(|x| T::try_from(*x).ok()).collect()
}

/// Python `type(value).__name__`。
pub(crate) fn py_type_name(values: &InputValues, row: usize) -> &'static str {
    match values {
        InputValues::Array(rows) => {
            if rows[row].is_some() {
                "list"
            } else {
                "NoneType"
            }
        }
        InputValues::Null(_) => "NoneType",
        InputValues::Nullable { values, validity } => {
            if validity.get(row) {
                py_type_name(values, row)
            } else {
                "NoneType"
            }
        }
        InputValues::JsonValues(v) => match &v[row] {
            Value::Null => "NoneType",
            Value::Bool(_) => "bool",
            Value::String(_) => "str",
            Value::Array(_) => "list",
            Value::Object(_) => "dict",
            Value::Number(n) => {
                if n.as_str().contains(['.', 'e', 'E']) {
                    "float"
                } else {
                    "int"
                }
            }
        },
        InputValues::Bool(_) => "bool",
        InputValues::Int(_) => "int",
        InputValues::Float(_) => "float",
        InputValues::Str(_) => "str",
        InputValues::FloatVector { .. } => "list",
        InputValues::SparseFloatVector(_) => "dict",
        InputValues::Json(v) => match crate::json_text::value(&v[row]) {
            Ok(Value::Object(_)) => "dict",
            Ok(Value::Array(_)) => "list",
            Ok(Value::String(_)) => "str",
            Ok(Value::Bool(_)) => "bool",
            Ok(Value::Number(n)) if n.is_f64() => "float",
            Ok(Value::Number(_)) => "int",
            Ok(Value::Null) => "NoneType",
            // 参照的 JSON 解码失败后保留原文本；存在性探测已把它与 null 区分。
            Err(_) => "str",
        },
    }
}

/// Python `repr(value)`，用于 3.x 的 `value {value!r} does not match dtype` 信息。
pub(crate) fn py_value_repr(values: &InputValues, row: usize) -> String {
    match values {
        InputValues::Array(rows) => match &rows[row] {
            None => "None".into(),
            Some(items) => format!(
                "[{}]",
                (0..items.len())
                    .map(|i| py_value_repr(items, i))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        },
        InputValues::Null(_) => "None".into(),
        InputValues::Nullable { values, validity } => {
            if validity.get(row) {
                py_value_repr(values, row)
            } else {
                "None".into()
            }
        }
        InputValues::JsonValues(v) => py_json_repr(&v[row]),
        InputValues::Bool(v) => if v[row] { "True" } else { "False" }.to_owned(),
        InputValues::Int(v) => v[row].to_string(),
        InputValues::Float(v) => py_float_repr(v[row]),
        InputValues::Str(v) => py_repr(&v[row]),
        InputValues::FloatVector { dim, values } => {
            let items: Vec<String> = values[row * dim..(row + 1) * dim]
                .iter()
                .map(|x| py_float_repr(f64::from(*x)))
                .collect();
            format!("[{}]", items.join(", "))
        }
        InputValues::SparseFloatVector(rows) => {
            let items: Vec<String> = rows[row]
                .iter()
                .map(|&(dim, weight)| format!("{dim}: {}", py_float_repr(f64::from(weight))))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        InputValues::Json(v) => match crate::json_text::value(&v[row]) {
            Ok(value) => py_json_repr(&value),
            Err(_) => py_repr(&String::from_utf8_lossy(&v[row])),
        },
    }
}

/// 3.x `_validate_sparse_vector`：规范化并要求至少一个非零权重，错误带字段前缀（code 6）。
/// 引擎接口的调用方可能给出重复维度，先按 dict 语义合并，与 gRPC 的解码结果一致。
fn sparse_value(name: &str, pairs: &[(u32, f32)]) -> Result<Vec<(u32, f32)>> {
    let pairs = crate::data::sparse::dict_pairs(pairs.to_vec());
    crate::data::sparse::normalize(&pairs, false).map_err(|message| {
        EngineError::schema(format!("sparse vector field {}: {message}", py_repr(name)))
    })
}

/// 稀疏字段的非空写入值。gRPC 只会给出解码后的 dict；JSON 值来自 json_data，键是字符串。
pub(super) fn check_sparse(field: &FieldSchema, values: &InputValues, row: usize) -> Result<()> {
    let prefix = |message: String| {
        EngineError::schema(format!(
            "sparse vector field {}: {message}",
            py_repr(&field.name)
        ))
    };
    let object = match values {
        InputValues::SparseFloatVector(rows) => {
            return sparse_value(&field.name, &rows[row]).map(drop);
        }
        InputValues::JsonValues(v) => v[row].as_object().cloned(),
        InputValues::Json(v) => crate::json_text::value(&v[row])
            .ok()
            .and_then(|value| value.as_object().cloned()),
        _ => None,
    };
    match object {
        Some(map) => Err(prefix(match map.keys().next() {
            Some(key) => format!("sparse dimension {} must be int", py_repr(key)),
            None => "sparse vector must contain at least one nonzero float32 weight".to_owned(),
        })),
        None => Err(prefix(format!(
            "sparse vector must be a dict, got {}",
            py_type_name(values, row)
        ))),
    }
}
