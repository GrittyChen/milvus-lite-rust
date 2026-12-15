//! rerank 候选行里的 Python 值：转换、比较与算术都要给出 3.x 的结果或异常文案。

use std::borrow::Cow;
use std::cmp::Ordering;

use serde_json::Value;

use crate::data::ColumnData;
use crate::error::{EngineError, Result, py_repr};
use crate::filter::{int_cmp, int_float_cmp, python_decimal_digit};
use crate::schema::{DataType, FieldSchema};

/// 一个 Python 值。`None` 就是 Python 的 `None`。
#[derive(Debug, Clone, PartialEq)]
pub enum PyVal {
    None,
    Bool(bool),
    Int(i64),
    /// 超出 int64 的 Python 整数（动态字段可以写入），保留十进制文本。
    BigInt(String),
    Float(f64),
    Str(String),
    List(Vec<PyVal>),
    Dict(Vec<(String, PyVal)>),
    /// `datetime`（TIMESTAMPTZ 字段）：UTC 微秒。
    DateTime(i64),
    /// `bytes`：3.x 候选行里稀疏字段的值是存储的打包字节（segment 与 MemTable 都是）。
    Bytes(Vec<u8>),
}

const TOO_LARGE: &str = "int too large to convert to float";

impl PyVal {
    /// 3.x 候选行里 schema 字段的值：JSON 字段是存储文本，TIMESTAMPTZ 是带时区的 `datetime`。
    pub(crate) fn from_field(field: &FieldSchema, column: &ColumnData, row: usize) -> Result<Self> {
        if field.data_type == DataType::Timestamptz
            && !column.is_null(row)
            && let ColumnData::Int64(micros) = column.values()
        {
            return Ok(Self::DateTime(micros[row]));
        }
        Self::from_column(column, row)
    }

    fn from_column(column: &ColumnData, row: usize) -> Result<Self> {
        if column.is_null(row) {
            return Ok(Self::None);
        }
        Ok(match column.values() {
            ColumnData::Bool(v) => Self::Bool(v[row]),
            ColumnData::Int8(v) => Self::Int(i64::from(v[row])),
            ColumnData::Int16(v) => Self::Int(i64::from(v[row])),
            ColumnData::Int32(v) => Self::Int(i64::from(v[row])),
            ColumnData::Int64(v) => Self::Int(v[row]),
            ColumnData::Float(v) => Self::Float(f64::from(v[row])),
            ColumnData::Double(v) => Self::Float(v[row]),
            ColumnData::VarChar(v) => Self::Str(v[row].clone()),
            ColumnData::Json(v) => Self::Str(
                std::str::from_utf8(&v[row])
                    .map_err(|e| EngineError::Storage(e.to_string()))?
                    .to_owned(),
            ),
            ColumnData::FloatVector { dim, values } => Self::List(
                values[row * dim..(row + 1) * dim]
                    .iter()
                    .map(|v| Self::Float(f64::from(*v)))
                    .collect(),
            ),
            ColumnData::SparseFloatVector(rows) => Self::Bytes(rows.row(row).to_vec()),
            ColumnData::Array(array) => {
                let mut items = Vec::with_capacity(array.range(row).len());
                for index in array.range(row) {
                    items.push(Self::from_column(&array.values, index)?);
                }
                Self::List(items)
            }
            ColumnData::Nullable { .. } => {
                return Err(EngineError::Storage("nested nullable column".into()));
            }
        })
    }

    /// `json.loads` 的结果。
    pub(crate) fn from_json(value: &Value) -> Self {
        match value {
            Value::Null => Self::None,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => {
                let text = n.as_str();
                if text.contains(['.', 'e', 'E']) {
                    Self::Float(text.parse().unwrap_or(f64::INFINITY))
                } else {
                    text.parse()
                        .map_or_else(|_| Self::BigInt(text.to_owned()), Self::Int)
                }
            }
            Value::String(s) => Self::Str(s.clone()),
            Value::Array(items) => Self::List(items.iter().map(Self::from_json).collect()),
            Value::Object(map) => Self::Dict(
                map.iter()
                    .map(|(k, v)| (k.clone(), Self::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// 按 Python `json.loads` 语义解析文本：严格 JSON 走 `json_text::value_str` 快路径，
    /// 失败且含 `NaN` / `Infinity` 时再走接受三个非有限浮点常量的迭代解析器（pymilvus 2.6.19 /
    /// 3.0.5 改用标准库 `json.dumps` 后，rank_params / function_score 的 JSON 参数会携带它们）。
    pub fn parse_python_json(text: &str) -> Option<Self> {
        if let Ok(value) = crate::json_text::value_str(text) {
            return Some(Self::from_json(&value));
        }
        if !text.contains("NaN") && !text.contains("Infinity") {
            return None;
        }
        parse_python_json_nonfinite(text)
    }

    /// Python 的真值。
    pub fn truthy(&self) -> bool {
        match self {
            Self::None => false,
            Self::Bool(b) => *b,
            Self::Int(i) => *i != 0,
            Self::BigInt(_) | Self::DateTime(_) => true,
            Self::Bytes(bytes) => !bytes.is_empty(),
            Self::Float(f) => *f != 0.0,
            Self::Str(s) => !s.is_empty(),
            Self::List(items) => !items.is_empty(),
            Self::Dict(items) => !items.is_empty(),
        }
    }

    /// Python `str(v)`；响应编码把盖掉 `$id` 的值写进 VARCHAR 主键时用。
    pub fn py_str(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            Self::DateTime(micros) => crate::timestamptz::python_str(*micros),
            other => other.py_repr(),
        }
    }

    /// Python `repr(v)`。不经 JSON：JSON 写不出 NaN、无穷和宽整数，而它们都能出现在 ARRAY 或动态字段里。
    pub(crate) fn repr(&self) -> String {
        self.py_repr()
    }

    fn py_repr(&self) -> String {
        match self {
            Self::None => "None".to_owned(),
            Self::Bool(true) => "True".to_owned(),
            Self::Bool(false) => "False".to_owned(),
            Self::Int(i) => i.to_string(),
            Self::BigInt(text) => text.clone(),
            Self::Float(f) => crate::error::py_float_repr(*f),
            Self::Str(s) => py_repr(s),
            Self::List(items) => {
                let items: Vec<_> = items.iter().map(Self::py_repr).collect();
                format!("[{}]", items.join(", "))
            }
            Self::Dict(items) => {
                let items: Vec<_> = items
                    .iter()
                    .map(|(k, v)| format!("{}: {}", py_repr(k), v.py_repr()))
                    .collect();
                format!("{{{}}}", items.join(", "))
            }
            // TIMESTAMPTZ 不能作 ARRAY 元素，动态字段里也没有 datetime，所以它只出现在顶层（走 py_str）。
            Self::DateTime(micros) => crate::timestamptz::python_str(*micros),
            Self::Bytes(bytes) => bytes_repr(bytes),
        }
    }

    /// Python `type(v).__name__`。
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::None => "NoneType",
            Self::Bool(_) => "bool",
            Self::Int(_) | Self::BigInt(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
            Self::List(_) => "list",
            Self::Dict(_) => "dict",
            Self::DateTime(_) => "datetime.datetime",
            Self::Bytes(_) => "bytes",
        }
    }

    /// `SortOp` 的缺失值：`None` 与 NaN 总排在最后。
    pub(crate) fn is_missing(&self) -> bool {
        match self {
            Self::None => true,
            Self::Float(f) => f.is_nan(),
            _ => false,
        }
    }

    /// Python `float(v)`。
    pub(crate) fn to_float(&self) -> Result<f64> {
        match self {
            Self::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            Self::Int(i) => Ok(*i as f64),
            Self::BigInt(text) => big_to_float(text),
            Self::Float(f) => Ok(*f),
            Self::Str(s) => float_literal(s).ok_or_else(|| {
                EngineError::invalid(format!("could not convert string to float: {}", py_repr(s)))
            }),
            other => Err(EngineError::invalid(format!(
                "float() argument must be a string or a real number, not {}",
                py_repr(other.type_name())
            ))),
        }
    }

    /// Python `==`。
    pub(crate) fn py_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::None, Self::None) => true,
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::DateTime(a), Self::DateTime(b)) => a == b,
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            (Self::List(a), Self::List(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.py_eq(b))
            }
            (Self::Dict(a), Self::Dict(b)) => {
                a.len() == b.len()
                    && a.iter().all(|(key, value)| {
                        b.iter()
                            .find(|(k, _)| k == key)
                            .is_some_and(|(_, other)| value.py_eq(other))
                    })
            }
            _ => number_order(self, other) == Some(Some(Ordering::Equal)),
        }
    }

    /// Python 的 `(a > b) - (a < b)`：`a > b` 先求值，所以类型错误的文案里是 `'>'`。
    pub(crate) fn py_order(&self, other: &Self) -> Result<Ordering> {
        if let Some(order) = number_order(self, other) {
            // 与 NaN 比较时两个方向都为假，差值为 0。
            return Ok(order.unwrap_or(Ordering::Equal));
        }
        match (self, other) {
            (Self::Str(a), Self::Str(b)) => Ok(a.cmp(b)),
            (Self::DateTime(a), Self::DateTime(b)) => Ok(a.cmp(b)),
            (Self::Bytes(a), Self::Bytes(b)) => Ok(a.cmp(b)),
            (Self::List(a), Self::List(b)) => {
                for (x, y) in a.iter().zip(b) {
                    if !x.py_eq(y) {
                        return x.py_order(y);
                    }
                }
                Ok(a.len().cmp(&b.len()))
            }
            _ => Err(EngineError::invalid(format!(
                "'>' not supported between instances of {} and {}",
                py_repr(self.type_name()),
                py_repr(other.type_name())
            ))),
        }
    }
}

/// 两边都是数字（含布尔）时给出比较结果，内层 None 表示有 NaN；不都是数字时外层为 None。
fn number_order(a: &PyVal, b: &PyVal) -> Option<Option<Ordering>> {
    let int = |value: &PyVal| match value {
        PyVal::Bool(b) => Some(i64::from(*b).to_string()),
        PyVal::Int(i) => Some(i.to_string()),
        PyVal::BigInt(text) => Some(text.clone()),
        _ => None,
    };
    match (a, b) {
        (PyVal::Int(a), PyVal::Int(b)) => Some(Some(a.cmp(b))),
        (PyVal::Float(a), PyVal::Float(b)) => Some(a.partial_cmp(b)),
        (PyVal::Float(a), other) => {
            let other = int(other)?;
            Some(int_float_cmp(&other, *a).map(Ordering::reverse))
        }
        (other, PyVal::Float(b)) => {
            let other = int(other)?;
            Some(int_float_cmp(&other, *b))
        }
        _ => Some(Some(int_cmp(&int(a)?, &int(b)?))),
    }
}

fn big_to_float(text: &str) -> Result<f64> {
    text.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .ok_or_else(|| EngineError::invalid(TOO_LARGE))
}

/// Python `int(v)`，结果还要能写进 protobuf 的整数槽。
fn py_int(value: &PyVal) -> Result<i64> {
    let out_of_range = |text: String| EngineError::invalid(format!("Value out of range: {text}"));
    match value {
        PyVal::Bool(b) => Ok(i64::from(*b)),
        PyVal::Int(i) => Ok(*i),
        PyVal::BigInt(text) => Err(out_of_range(text.clone())),
        PyVal::Float(f) if f.is_nan() => {
            Err(EngineError::invalid("cannot convert float NaN to integer"))
        }
        PyVal::Float(f) if f.is_infinite() => Err(EngineError::invalid(
            "cannot convert float infinity to integer",
        )),
        PyVal::Float(f) => {
            let truncated = f.trunc();
            if truncated.abs() < 9.2e18 {
                Ok(truncated as i64)
            } else {
                Err(out_of_range(format!("{truncated:.0}")))
            }
        }
        PyVal::Str(s) => strip_number(s.trim())
            .and_then(|t| t.parse::<i64>().ok())
            .ok_or_else(|| {
                EngineError::invalid(format!(
                    "invalid literal for int() with base 10: {}",
                    py_repr(s)
                ))
            }),
        other => Err(EngineError::invalid(format!(
            "int() argument must be a string, a bytes-like object or a real number, not {}",
            py_repr(other.type_name())
        ))),
    }
}

fn unsupported_cell(field: &FieldSchema) -> EngineError {
    EngineError::Unsupported {
        feature: "rerank values written into this field type",
        reason: format!(
            "field {} of type {} cannot hold a computed rerank value in this build of milvus-lite-rust yet",
            py_repr(&field.name),
            field.data_type.name()
        ),
    }
}

/// 承载链算出的值（得分、组得分、因子）的空列。INT8 / INT16 用 int32：3.x 把 `int(v)` 直接写进
/// protobuf 的 int32 槽，不按字段类型收窄（组得分 25600 写进 INT8 字段仍是 25600）。
pub(crate) fn python_column(field: &FieldSchema) -> ColumnData {
    match field.data_type {
        DataType::Int8 | DataType::Int16 => ColumnData::Int32(Vec::new()),
        _ => ColumnData::empty(field),
    }
}

/// 3.x `_build_field_data` 的 `_coerce_for`：把候选行里的值写成该字段类型的一格（`None` 是空值占位），
/// 列的表示与 [`python_column`] 相同。只有虚拟列才需要它，普通字段直接复制存储列。
pub(crate) fn python_cell(field: &FieldSchema, value: &PyVal) -> Result<ColumnData> {
    if *value == PyVal::None {
        return Ok(match field.data_type {
            DataType::Int8 | DataType::Int16 => ColumnData::Int32(vec![0]).with_validity(&[false]),
            _ => ColumnData::nulls(field, 1),
        });
    }
    let narrow = |n: i64| -> Result<i32> {
        i32::try_from(n).map_err(|_| EngineError::invalid(format!("Value out of range: {n}")))
    };
    Ok(match field.data_type {
        DataType::Bool => ColumnData::Bool(vec![match value {
            PyVal::Bool(b) => *b,
            PyVal::Int(i) => *i != 0,
            PyVal::Float(f) => *f != 0.0,
            PyVal::Str(s) => !s.is_empty(),
            PyVal::List(items) => !items.is_empty(),
            PyVal::Dict(items) => !items.is_empty(),
            PyVal::BigInt(_) | PyVal::DateTime(_) => true,
            PyVal::Bytes(bytes) => !bytes.is_empty(),
            PyVal::None => false,
        }]),
        DataType::Int8 | DataType::Int16 | DataType::Int32 => {
            ColumnData::Int32(vec![narrow(py_int(value)?)?])
        }
        DataType::Int64 => ColumnData::Int64(vec![py_int(value)?]),
        DataType::Float => ColumnData::Float(vec![value.to_float()? as f32]),
        DataType::Double => ColumnData::Double(vec![value.to_float()?]),
        DataType::VarChar | DataType::Geometry => ColumnData::VarChar(vec![value.py_str()]),
        DataType::Json => ColumnData::Json(vec![match value {
            PyVal::Str(s) => s.as_bytes().to_vec(),
            PyVal::Bool(true) => b"true".to_vec(),
            PyVal::Bool(false) => b"false".to_vec(),
            PyVal::Int(i) => i.to_string().into_bytes(),
            PyVal::BigInt(text) => text.clone().into_bytes(),
            // `json.dumps` 的非有限浮点是 NaN / Infinity / -Infinity，不是 `repr` 的 nan / inf。
            PyVal::Float(f) if f.is_nan() => b"NaN".to_vec(),
            PyVal::Float(f) if f.is_infinite() => {
                if *f > 0.0 {
                    b"Infinity".to_vec()
                } else {
                    b"-Infinity".to_vec()
                }
            }
            PyVal::Float(f) => crate::error::py_float_repr(*f).into_bytes(),
            _ => return Err(unsupported_cell(field)),
        }]),
        DataType::Timestamptz => match value {
            PyVal::DateTime(micros) => ColumnData::Int64(vec![*micros]),
            _ => return Err(unsupported_cell(field)),
        },
        DataType::Array | DataType::FloatVector | DataType::SparseFloatVector => {
            return Err(unsupported_cell(field));
        }
    })
}

/// Python `repr(bytes)`：可打印 ASCII 原样（反斜杠与引号转义），`\t` `\n` `\r` 用转义名，其余 `\xNN`；
/// 含单引号且不含双引号时用双引号包围。
fn bytes_repr(bytes: &[u8]) -> String {
    let quote = if bytes.contains(&b'\'') && !bytes.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from("b");
    out.push(quote);
    for &b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            _ if b == quote as u8 => {
                out.push('\\');
                out.push(quote);
            }
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push(quote);
    out
}

/// 去掉数字之间的单个下划线；下划线出现在开头、结尾、连续出现或不在两个数字之间时不合法。
pub fn strip_number(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    for (i, c) in s.char_indices() {
        if c == '_' {
            let prev_digit = i > 0 && bytes[i - 1].is_ascii_digit();
            let next_digit = bytes.get(i + 1).is_some_and(u8::is_ascii_digit);
            if !(prev_digit && next_digit) {
                return None;
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// Python `float(s)` 接受的 ASCII 字面量。
pub fn float_str(s: &str) -> Option<f64> {
    // 没有 `_` 时去掉它们就是原文，借用即可，不分配。
    let t = s.trim();
    let t = if t.contains('_') {
        Cow::Owned(strip_number(t)?)
    } else {
        Cow::Borrowed(t)
    };
    let body = t.trim_start_matches(['+', '-']);
    // Rust 的 f64 解析还接受 "infinity" 等 Python 同样接受的写法；Python 不接受十六进制与空串。
    if body.is_empty() || body.starts_with("0x") || body.starts_with("0X") {
        return None;
    }
    t.parse::<f64>().ok()
}

/// Python `float(s)`：另外接受任意 Unicode 十进制数字。这是通用的 Python 取值规则，与 rerank 的语义无关；
/// WKT 的坐标（[`crate::geometry`]，0034）也用它解析，只保留这一份实现。
pub(crate) fn float_literal(s: &str) -> Option<f64> {
    // ASCII 文本里的十进制数字就是 ASCII 数字，规整前后相同，直接解析，不分配（过滤逐行解析 WKT 坐标）。
    if s.is_ascii() {
        return float_str(s);
    }
    let mut normalized = String::with_capacity(s.len());
    normalized.extend(s.chars().map(|c| {
        python_decimal_digit(c)
            .and_then(|v| char::from_digit(v, 10))
            .unwrap_or(c)
    }));
    float_str(&normalized)
}

/// Python `float.__round__`：位数超过 323 时原样返回（float64 在十进制下的最大有效位置）。
pub fn py_round(x: f64, ndigits: i64) -> f64 {
    if !x.is_finite() || ndigits > 323 {
        return x;
    }
    let digits = usize::try_from(ndigits).unwrap_or(0);
    // Rust 的定点格式化按精确的二进制值做正确舍入、同距取偶，与 Python 的 round 相同。
    format!("{x:.digits$}").parse().unwrap_or(x)
}

/// CPython 3.12 的 `sum()`：浮点累加带 Neumaier 补偿，结果可能与逐项相加差一个 ulp，会影响并列。
pub(crate) fn python_sum(values: impl IntoIterator<Item = f64>) -> f64 {
    let (mut total, mut compensation) = (0.0_f64, 0.0_f64);
    for value in values {
        let next = total + value;
        if total.abs() >= value.abs() {
            compensation += (total - next) + value;
        } else {
            compensation += (value - next) + total;
        }
        total = next;
    }
    if compensation != 0.0 && compensation.is_finite() {
        total + compensation
    } else {
        total
    }
}

/// 迭代解析 RFC 8259 JSON 加 Python `json.loads` 的三个非有限常量（`NaN`、`Infinity`、`-Infinity`）。
/// 字符串转义委托给 `json_text::value_str`，重复对象键保留首次位置、取最后的值，嵌套上限同 serde_json（128）。
fn parse_python_json_nonfinite(text: &str) -> Option<PyVal> {
    const MAX_DEPTH: usize = 128;

    enum Frame {
        Array(Vec<PyVal>),
        Object {
            pairs: Vec<(String, PyVal)>,
            key: String,
        },
    }

    fn skip_ws(bytes: &[u8], pos: &mut usize) {
        while matches!(bytes.get(*pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            *pos += 1;
        }
    }

    fn parse_string(text: &str, pos: &mut usize) -> Option<String> {
        let bytes = text.as_bytes();
        let start = *pos;
        if bytes.get(start) != Some(&b'"') {
            return None;
        }
        let mut i = start + 1;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                let raw = &text[start..=i];
                *pos = i + 1;
                return match crate::json_text::value_str(raw).ok()? {
                    Value::String(s) => Some(s),
                    _ => None,
                };
            }
            i += 1;
        }
        None
    }

    fn parse_number(text: &str, pos: &mut usize) -> Option<PyVal> {
        let bytes = text.as_bytes();
        let start = *pos;
        let mut i = start;
        let negative = bytes.get(i) == Some(&b'-');
        if negative {
            i += 1;
        }
        match bytes.get(i)? {
            b'0' => i += 1,
            b'1'..=b'9' => {
                i += 1;
                while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
            }
            _ => return None,
        }
        let mut is_float = false;
        if bytes.get(i) == Some(&b'.') {
            is_float = true;
            i += 1;
            if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        if matches!(bytes.get(i), Some(b'e' | b'E')) {
            is_float = true;
            i += 1;
            if matches!(bytes.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        let slice = &text[start..i];
        *pos = i;
        if is_float {
            let fallback = if negative {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
            Some(PyVal::Float(slice.parse().unwrap_or(fallback)))
        } else {
            Some(
                slice
                    .parse::<i64>()
                    .map_or_else(|_| PyVal::BigInt(slice.to_owned()), PyVal::Int),
            )
        }
    }

    let bytes = text.as_bytes();
    let mut pos = 0usize;
    let mut stack: Vec<Frame> = Vec::new();
    loop {
        skip_ws(bytes, &mut pos);
        let rest = text.get(pos..)?;
        let mut value = match bytes.get(pos)? {
            b'[' => {
                if stack.len() >= MAX_DEPTH {
                    return None;
                }
                pos += 1;
                skip_ws(bytes, &mut pos);
                if bytes.get(pos) == Some(&b']') {
                    pos += 1;
                    PyVal::List(Vec::new())
                } else {
                    stack.push(Frame::Array(Vec::new()));
                    continue;
                }
            }
            b'{' => {
                if stack.len() >= MAX_DEPTH {
                    return None;
                }
                pos += 1;
                skip_ws(bytes, &mut pos);
                if bytes.get(pos) == Some(&b'}') {
                    pos += 1;
                    PyVal::Dict(Vec::new())
                } else {
                    let key = parse_string(text, &mut pos)?;
                    skip_ws(bytes, &mut pos);
                    if bytes.get(pos) != Some(&b':') {
                        return None;
                    }
                    pos += 1;
                    stack.push(Frame::Object {
                        pairs: Vec::new(),
                        key,
                    });
                    continue;
                }
            }
            b'"' => PyVal::Str(parse_string(text, &mut pos)?),
            b't' if rest.starts_with("true") => {
                pos += 4;
                PyVal::Bool(true)
            }
            b'f' if rest.starts_with("false") => {
                pos += 5;
                PyVal::Bool(false)
            }
            b'n' if rest.starts_with("null") => {
                pos += 4;
                PyVal::None
            }
            b'N' if rest.starts_with("NaN") => {
                pos += 3;
                PyVal::Float(f64::NAN)
            }
            b'I' if rest.starts_with("Infinity") => {
                pos += 8;
                PyVal::Float(f64::INFINITY)
            }
            b'-' if rest.starts_with("-Infinity") => {
                pos += 9;
                PyVal::Float(f64::NEG_INFINITY)
            }
            b'-' | b'0'..=b'9' => parse_number(text, &mut pos)?,
            _ => return None,
        };

        loop {
            let Some(frame) = stack.last_mut() else {
                skip_ws(bytes, &mut pos);
                return (pos == bytes.len()).then_some(value);
            };
            match frame {
                Frame::Array(items) => {
                    items.push(value);
                    skip_ws(bytes, &mut pos);
                    match bytes.get(pos)? {
                        b',' => {
                            pos += 1;
                            break;
                        }
                        b']' => {
                            pos += 1;
                            let Some(Frame::Array(items)) = stack.pop() else {
                                return None;
                            };
                            value = PyVal::List(items);
                        }
                        _ => return None,
                    }
                }
                Frame::Object { pairs, key } => {
                    let entry_key = std::mem::take(key);
                    if let Some((_, slot)) = pairs.iter_mut().find(|(k, _)| k == &entry_key) {
                        *slot = value;
                    } else {
                        pairs.push((entry_key, value));
                    }
                    skip_ws(bytes, &mut pos);
                    match bytes.get(pos)? {
                        b',' => {
                            pos += 1;
                            skip_ws(bytes, &mut pos);
                            *key = parse_string(text, &mut pos)?;
                            skip_ws(bytes, &mut pos);
                            if bytes.get(pos) != Some(&b':') {
                                return None;
                            }
                            pos += 1;
                            break;
                        }
                        b'}' => {
                            pos += 1;
                            let Some(Frame::Object { pairs, .. }) = stack.pop() else {
                                return None;
                            };
                            value = PyVal::Dict(pairs);
                        }
                        _ => return None,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Python `repr(bytes)` 的实测值。
    #[test]
    fn py_round_matches_python() {
        // 期望值取自 Python 3.12 的 round。
        assert_eq!(py_round(1.250_000_036_705_515, 1), 1.3);
        assert_eq!(py_round(1.25, 1), 1.2);
        assert_eq!(py_round(0.125, 2), 0.12);
        assert_eq!(py_round(0.375, 2), 0.38);
        assert_eq!(py_round(2.5, 0), 2.0);
        assert_eq!(py_round(-0.5, 0), -0.0);
        assert_eq!(py_round(123.456_789, 4), 123.4568);
        assert_eq!(py_round(1e-300, 400), 1e-300);
        assert!(py_round(f64::NAN, 2).is_nan());
    }

    #[test]
    fn bytes_repr_matches_python() {
        let cases: [(&[u8], &str); 5] = [
            (b"", "b''"),
            (b"\x01\x00\x80?", "b'\\x01\\x00\\x80?'"),
            (b"a'b", "b\"a'b\""),
            (b"'\"", "b'\\'\"'"),
            (b"\\\t\n\r~\x7f", "b'\\\\\\t\\n\\r~\\x7f'"),
        ];
        for (bytes, expected) in cases {
            assert_eq!(PyVal::Bytes(bytes.to_vec()).repr(), expected);
        }
        assert_eq!(PyVal::Bytes(vec![1]).type_name(), "bytes");
    }
    use serde_json::json;

    fn message<T: std::fmt::Debug>(result: Result<T>) -> String {
        match result.unwrap_err() {
            EngineError::InvalidArgument(message) => message,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn computed_cells_follow_coerce_for() {
        // INT8 / INT16 不收窄：3.x 把 int(v) 直接写进 int32 槽。
        for data_type in [DataType::Int8, DataType::Int16] {
            let field = FieldSchema::new("$group_score", data_type);
            let mut column = python_column(&field);
            column.append_column(&python_cell(&field, &PyVal::Float(25600.7)).unwrap());
            column.append_column(&python_cell(&field, &PyVal::None).unwrap());
            assert_eq!(column.values(), &ColumnData::Int32(vec![25600, 0]));
            assert!(column.is_null(1) && !column.is_null(0));
        }
        assert_eq!(
            message(python_cell(
                &FieldSchema::new("x", DataType::Int8),
                &PyVal::Float(3e9)
            )),
            "Value out of range: 3000000000"
        );
        // JSON 用 json.dumps 的写法。
        let json_field = FieldSchema::new("x", DataType::Json);
        for (value, text) in [
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
            (0.5, "0.5"),
        ] {
            assert_eq!(
                python_cell(&json_field, &PyVal::Float(value)).unwrap(),
                ColumnData::Json(vec![text.as_bytes().to_vec()])
            );
        }
    }

    // 期望值取自 Python 3.12。
    #[test]
    fn float_conversion_matches_python() {
        assert_eq!(PyVal::Bool(true).to_float().unwrap(), 1.0);
        assert_eq!(PyVal::Int(3).to_float().unwrap(), 3.0);
        assert_eq!(
            PyVal::Int((1 << 53) + 1).to_float().unwrap(),
            9_007_199_254_740_992.0
        );
        assert_eq!(PyVal::Str(" 1_0.5 ".into()).to_float().unwrap(), 10.5);
        assert_eq!(PyVal::Str("١.٥".into()).to_float().unwrap(), 1.5);
        assert!(PyVal::Str("nan".into()).to_float().unwrap().is_nan());
        assert_eq!(
            message(PyVal::Str("x".into()).to_float()),
            "could not convert string to float: 'x'"
        );
        for (value, name) in [
            (PyVal::None, "NoneType"),
            (PyVal::List(vec![]), "list"),
            (PyVal::Dict(vec![]), "dict"),
        ] {
            assert_eq!(
                message(value.to_float()),
                format!("float() argument must be a string or a real number, not '{name}'")
            );
        }
        let big = format!("1{}", "0".repeat(400));
        assert_eq!(message(PyVal::BigInt(big).to_float()), TOO_LARGE);
    }

    #[test]
    fn comparison_follows_python_numeric_tower() {
        let two53 = 1_i64 << 53;
        assert!(PyVal::Bool(true).py_eq(&PyVal::Int(1)));
        assert!(PyVal::Bool(true).py_eq(&PyVal::Float(1.0)));
        assert!(PyVal::Int(two53).py_eq(&PyVal::Float(two53 as f64)));
        assert!(!PyVal::Int(two53 + 1).py_eq(&PyVal::Float(two53 as f64)));
        assert_eq!(
            PyVal::Int(two53 + 1)
                .py_order(&PyVal::Float(two53 as f64))
                .unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            PyVal::Float(two53 as f64)
                .py_order(&PyVal::Int(two53 + 1))
                .unwrap(),
            Ordering::Less
        );
        assert!(!PyVal::Float(f64::NAN).py_eq(&PyVal::Float(f64::NAN)));
        assert_eq!(
            PyVal::Float(f64::NAN).py_order(&PyVal::Int(1)).unwrap(),
            Ordering::Equal
        );
        assert_eq!(
            PyVal::BigInt("9223372036854775808".into())
                .py_order(&PyVal::Int(i64::MAX))
                .unwrap(),
            Ordering::Greater
        );
        assert!(PyVal::Float(0.0).py_eq(&PyVal::Float(-0.0)));
        assert!(!PyVal::Str("1".into()).py_eq(&PyVal::Int(1)));
    }

    #[test]
    fn strings_and_lists_compare_like_python() {
        // Python 按码点比较字符串，UTF-8 的字节序与之相同。
        assert_eq!(
            PyVal::Str("é".into())
                .py_order(&PyVal::Str("z".into()))
                .unwrap(),
            Ordering::Greater
        );
        let list = |items: Vec<PyVal>| PyVal::List(items);
        assert_eq!(
            list(vec![PyVal::Int(1), PyVal::Int(2)])
                .py_order(&list(vec![PyVal::Int(1), PyVal::Int(3)]))
                .unwrap(),
            Ordering::Less
        );
        assert_eq!(
            list(vec![PyVal::Int(1)])
                .py_order(&list(vec![PyVal::Int(1), PyVal::Int(3)]))
                .unwrap(),
            Ordering::Less
        );
        assert_eq!(
            message(list(vec![PyVal::Int(1)]).py_order(&list(vec![PyVal::Str("a".into())]))),
            "'>' not supported between instances of 'int' and 'str'"
        );
    }

    #[test]
    fn incomparable_types_raise_the_python_message() {
        assert_eq!(
            message(PyVal::Float(1.0).py_order(&PyVal::Str("a".into()))),
            "'>' not supported between instances of 'float' and 'str'"
        );
        let dict = PyVal::Dict(vec![("a".into(), PyVal::Int(1))]);
        assert_eq!(
            message(dict.py_order(&dict)),
            "'>' not supported between instances of 'dict' and 'dict'"
        );
        assert!(dict.py_eq(&PyVal::Dict(vec![("a".into(), PyVal::Float(1.0))])));
        assert!(!dict.py_eq(&PyVal::Dict(vec![("b".into(), PyVal::Int(1))])));
    }

    #[test]
    fn datetimes_only_compare_with_datetimes() {
        let (a, b) = (PyVal::DateTime(1), PyVal::DateTime(2));
        assert_eq!(a.py_order(&b).unwrap(), Ordering::Less);
        assert!(a.py_eq(&PyVal::DateTime(1)));
        assert!(!a.py_eq(&PyVal::Int(1)));
        assert_eq!(
            message(a.py_order(&PyVal::Float(1.0))),
            "'>' not supported between instances of 'datetime.datetime' and 'float'"
        );
        assert_eq!(
            message(a.to_float()),
            "float() argument must be a string or a real number, not 'datetime.datetime'"
        );
    }

    #[test]
    fn python_str_of_every_kind() {
        // 期望值取自 3.x 把这些值写进 VARCHAR 主键的结果（探针 varchar pk）。
        assert_eq!(PyVal::None.py_str(), "None");
        assert_eq!(PyVal::Bool(true).py_str(), "True");
        assert_eq!(PyVal::Int(3).py_str(), "3");
        assert_eq!(PyVal::Float(1.5).py_str(), "1.5");
        assert_eq!(PyVal::Float(f64::NAN).py_str(), "nan");
        assert_eq!(PyVal::Float(f64::NEG_INFINITY).py_str(), "-inf");
        assert_eq!(
            PyVal::BigInt("1180591620717411303424".into()).py_str(),
            "1180591620717411303424"
        );
        assert_eq!(
            PyVal::List(vec![
                PyVal::Float(f64::NAN),
                PyVal::Float(0.5),
                PyVal::None,
                PyVal::Bool(true)
            ])
            .py_str(),
            "[nan, 0.5, None, True]"
        );
        assert_eq!(
            PyVal::List(vec![PyVal::BigInt("1180591620717411303424".into())]).py_str(),
            "[1180591620717411303424]"
        );
        assert_eq!(PyVal::Str("x".into()).py_str(), "x");
        assert_eq!(
            PyVal::List(vec![PyVal::Int(1), PyVal::Str("a".into())]).py_str(),
            "[1, 'a']"
        );
        assert_eq!(
            PyVal::Dict(vec![("a".into(), PyVal::Int(1))]).py_str(),
            "{'a': 1}"
        );
        assert_eq!(
            PyVal::DateTime(1_735_689_600_000_000).py_str(),
            "2025-01-01 00:00:00+00:00"
        );
        assert_eq!(
            PyVal::DateTime(1_735_689_600_000_001).py_str(),
            "2025-01-01 00:00:00.000001+00:00"
        );
    }

    #[test]
    fn json_values_round_trip_with_python_types() {
        let value = PyVal::from_json(&json!({"a": [1, 1.5, "x", null, true]}));
        assert_eq!(value.type_name(), "dict");
        assert_eq!(value.py_str(), "{'a': [1, 1.5, 'x', None, True]}");
        let big: Value = crate::json_text::value_str("18446744073709551616").unwrap();
        assert_eq!(
            PyVal::from_json(&big),
            PyVal::BigInt("18446744073709551616".into())
        );
    }

    #[test]
    fn parse_python_json_handles_nonfinite_and_rejects_invalid() {
        assert_eq!(
            PyVal::parse_python_json("{\"k\":Infinity}"),
            Some(PyVal::Dict(vec![("k".into(), PyVal::Float(f64::INFINITY))]))
        );
        assert_eq!(
            PyVal::parse_python_json("{\"weights\":[Infinity,1,-Infinity]}"),
            Some(PyVal::Dict(vec![(
                "weights".into(),
                PyVal::List(vec![
                    PyVal::Float(f64::INFINITY),
                    PyVal::Int(1),
                    PyVal::Float(f64::NEG_INFINITY),
                ])
            )]))
        );
        match PyVal::parse_python_json("{\"a\":NaN,\"b\":-Infinity}") {
            Some(PyVal::Dict(pairs)) => {
                assert_eq!(pairs.len(), 2);
                assert_eq!(pairs[0].0, "a");
                assert!(matches!(pairs[0].1, PyVal::Float(f) if f.is_nan()));
                assert_eq!(pairs[1], ("b".into(), PyVal::Float(f64::NEG_INFINITY)));
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(matches!(
            PyVal::parse_python_json(" NaN \n"),
            Some(PyVal::Float(f)) if f.is_nan()
        ));
        // 重复键保留首次位置、取最后的值，同 Python dict 与 serde_json Map。
        assert_eq!(
            PyVal::parse_python_json("{\"a\":1,\"b\":2,\"a\":Infinity}"),
            Some(PyVal::Dict(vec![
                ("a".into(), PyVal::Float(f64::INFINITY)),
                ("b".into(), PyVal::Int(2)),
            ]))
        );
        // 私有数字键不能被误认成数字；代理对与宽整数与严格路径一致。
        assert_eq!(
            PyVal::parse_python_json(
                "{\"$serde_json::private::Number\":\"1\",\"emoji\":\"\\uD83D\\uDE00\",\"big\":18446744073709551616,\"x\":Infinity}"
            ),
            Some(PyVal::Dict(vec![
                (
                    "$serde_json::private::Number".into(),
                    PyVal::Str("1".into()),
                ),
                ("emoji".into(), PyVal::Str("😀".into())),
                ("big".into(), PyVal::BigInt("18446744073709551616".into())),
                ("x".into(), PyVal::Float(f64::INFINITY)),
            ]))
        );
        // 慢路径直接解析严格 JSON 也与 from_json 一致。
        for strict in [
            "{\"a\":[1,-0,-0.0,1.5,true,false,null,{},[]],\"s\":\"a\\\"b\\\\c\"}",
            "-1e400",
            "1e400",
        ] {
            let expected = PyVal::from_json(&crate::json_text::value_str(strict).unwrap());
            assert_eq!(
                parse_python_json_nonfinite(strict),
                Some(expected),
                "{strict}"
            );
        }
        // 非法字面量、尾随逗号、尾随垃圾、孤立代理、超深嵌套均拒绝。
        for bad in [
            "nan",
            "inf",
            "+Infinity",
            "-NaN",
            "Infinity1",
            "-Infinity1",
            "\x0bNaN",
            "{\"s\":\"a\nb\",\"x\":NaN}",
            "{\"k\":Infinity,}",
            "[Infinity,]",
            "{\"k\":Infinity} extra",
            "{\"s\":\"\\uD800\",\"x\":NaN}",
            "{\"k\":01,\"x\":NaN}",
            &format!("{}NaN{}", "[".repeat(129), "]".repeat(129)),
            &format!("[NaN,{}[]{}]", "[".repeat(127), "]".repeat(127)),
        ] {
            assert_eq!(PyVal::parse_python_json(bad), None, "{bad:?}");
        }
    }
}
