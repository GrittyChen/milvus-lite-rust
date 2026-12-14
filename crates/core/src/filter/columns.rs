//! 布尔树的列式求值；可回退的内核错误与不可回退的整数溢出分开传播。

use super::dynamic::{
    ColumnRef, ColumnSet, DynamicRow, Shape, SourceColumn, Staged, Texts, infer,
    materialize_values, members,
};
use super::eval::{self, Comparison, Operand, Scalar};
use super::parser::{Kind, Literal};
use super::tree::{Backend, Tree};
use crate::data::ColumnData;
use crate::error::{EngineError, Result};
use crate::storage::visibility::SourceBits;
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::OnceLock;

enum Failure {
    Kernel(EngineError),
    Fatal(EngineError),
}
type ColumnResult<T> = std::result::Result<T, Failure>;
fn kernel(reason: impl Into<String>) -> Failure {
    Failure::Kernel(EngineError::invalid(reason))
}
/// 时间戳与区间都以 int64 微秒存放；标签让它们不会与普通整数互相比较（Arrow 没有对应的核）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Temporal {
    None,
    Timestamp,
    Interval,
}
/// 一列的值：原列或算出的列、整源路线借用的字符串列（[`Texts`]），或位打包布尔列（[`SourceBits`]）。
#[derive(Clone)]
enum Data<'a> {
    Column(Cow<'a, ColumnData>),
    Text(&'a Texts<'a>),
    Bits(SourceBits),
}
/// 借用字符串列与位打包布尔列的类型哨兵（只用于类型判断，绝不索引元素）。
static TEXT_TYPE: ColumnData = ColumnData::VarChar(Vec::new());
static BOOL_TYPE: ColumnData = ColumnData::Bool(Vec::new());
impl Data<'_> {
    /// 判断类型用的原列；借用字符串列给出 [`TEXT_TYPE`]、位打包布尔列给出 [`BOOL_TYPE`]，
    /// 值分别经 [`ColumnRef::strings`] / [`ColumnRef::bits`] 读。
    fn column(&self) -> &ColumnData {
        match self {
            Self::Column(data) => data,
            Self::Text(_) => &TEXT_TYPE,
            Self::Bits(_) => &BOOL_TYPE,
        }
    }
    fn get(&self) -> ColumnRef<'_> {
        match self {
            Self::Column(data) => ColumnRef::Data(data),
            Self::Text(texts) => ColumnRef::Text(texts),
            Self::Bits(bits) => ColumnRef::Bits(bits),
        }
    }
}
/// 借用一列：原列去掉可空包装（有效位另取），字符串列与位打包布尔列原样借用。
fn borrowed(column: ColumnRef<'_>) -> (Data<'_>, Shape) {
    match column {
        ColumnRef::Data(data) => (
            Data::Column(Cow::Borrowed(data.values())),
            shape(data.values()),
        ),
        ColumnRef::Text(texts) => (Data::Text(texts), Shape::String),
        ColumnRef::Bits(bits) => (Data::Bits(bits.clone()), Shape::Bool),
    }
}
/// 物化好的动态键：值、有效位与推断出的形状；求值时节点列借用它。
struct Bound<'v> {
    data: SourceColumn<'v>,
    valid: SourceBits,
    shape: Shape,
}
#[derive(Clone)]
struct Column<'a> {
    data: Data<'a>,
    valid: SourceBits,
    shape: Shape,
    scalar: bool,
    temporal: Temporal,
}
impl Column<'_> {
    fn index(&self, row: usize) -> usize {
        if self.scalar { 0 } else { row }
    }
    fn valid(&self, row: usize) -> bool {
        self.valid.get(self.index(row))
    }
    #[cfg(test)]
    fn boolean(&self, row: usize) -> ColumnResult<bool> {
        match &self.data {
            Data::Bits(bits) => Ok(bits.get(self.index(row))),
            Data::Column(data) => {
                if let ColumnData::Bool(values) = data.values() {
                    Ok(values[self.index(row)])
                } else {
                    Err(Failure::Fatal(EngineError::Storage(
                        "column boolean node lost type".into(),
                    )))
                }
            }
            Data::Text(_) => Err(Failure::Fatal(EngineError::Storage(
                "column boolean node lost type".into(),
            ))),
        }
    }
}
fn bits_column(values: SourceBits, valid: SourceBits) -> Column<'static> {
    Column {
        data: Data::Bits(values),
        valid,
        shape: Shape::Bool,
        scalar: false,
        temporal: Temporal::None,
    }
}
fn all(n: usize) -> SourceBits {
    SourceBits::all_ones(n)
}
struct Pair<'a>(ColumnRef<'a>, ColumnRef<'a>);
impl ColumnSet for Pair<'_> {
    fn column(&self, index: usize) -> ColumnRef<'_> {
        if index == 0 { self.0 } else { self.1 }
    }
}
fn shape(column: &ColumnData) -> Shape {
    match column {
        ColumnData::Bool(_) => Shape::Bool,
        ColumnData::Int8(_)
        | ColumnData::Int16(_)
        | ColumnData::Int32(_)
        | ColumnData::Int64(_) => Shape::Int,
        ColumnData::Float(_) | ColumnData::Double(_) => Shape::Float,
        ColumnData::VarChar(_) => Shape::String,
        _ => Shape::Complex,
    }
}
fn integer_bits(column: &ColumnData) -> u32 {
    match column {
        ColumnData::Int8(_) => 8,
        ColumnData::Int16(_) => 16,
        ColumnData::Int32(_) => 32,
        _ => 64,
    }
}
fn int_fits(value: i64, bits: u32) -> bool {
    bits == 64 || (-(1_i64 << (bits - 1))..(1_i64 << (bits - 1))).contains(&value)
}
fn float_int(value: f64, bits: u32) -> Option<i64> {
    let limit = 2_f64.powi(bits as i32 - 1);
    (value.is_finite() && value.fract() == 0.0 && (-limit..limit).contains(&value))
        .then_some(value as i64)
}
fn integer_precision(integer: i64, float: u8, array: bool) -> ColumnResult<f64> {
    let bound = if float == 32 {
        16_777_216
    } else {
        9_007_199_254_740_992
    };
    if !(-bound..=bound).contains(&integer) {
        return Err(kernel(if array {
            format!(
                "Integer value {integer} is outside of the range exactly representable by a IEEE 754 double precision value"
            )
        } else {
            format!("Integer value {integer} not in range: -{bound} to {bound}")
        }));
    }
    Ok(if float == 32 {
        f64::from(integer as f32)
    } else {
        integer as f64
    })
}
fn scalar_compare(a: Scalar<'_>, b: Scalar<'_>, op: Comparison) -> ColumnResult<bool> {
    macro_rules! cmp {
        ($a:expr,$b:expr) => {
            Ok(match op {
                Comparison::Equal => $a == $b,
                Comparison::NotEqual => $a != $b,
                Comparison::Less => $a < $b,
                Comparison::LessEqual => $a <= $b,
                Comparison::Greater => $a > $b,
                Comparison::GreaterEqual => $a >= $b,
            })
        };
    }
    match (a, b) {
        (Scalar::Int(a), Scalar::Int(b)) => cmp!(a, b),
        (Scalar::Float(a), Scalar::Float(b)) => cmp!(a, b),
        (Scalar::Bool(a), Scalar::Bool(b)) => cmp!(a, b),
        (Scalar::String(a), Scalar::String(b)) => cmp!(a, b),
        _ => Err(kernel("no matching comparison kernel")),
    }
}
fn arrow_type(column: &ColumnData) -> String {
    match column.values() {
        ColumnData::Bool(_) => "bool".into(),
        ColumnData::Int8(_) => "int8".into(),
        ColumnData::Int16(_) => "int16".into(),
        ColumnData::Int32(_) => "int32".into(),
        ColumnData::Int64(_) => "int64".into(),
        ColumnData::Float(_) => "float".into(),
        ColumnData::Double(_) => "double".into(),
        ColumnData::VarChar(_) | ColumnData::Json(_) => "string".into(),
        ColumnData::Array(array) => format!(
            "list<{}: {}>",
            array.element_name,
            arrow_type(&array.values)
        ),
        _ => "null".into(),
    }
}
/// Arrow 的类型名：时间戳与区间在内部是 Int64，对外要按 pyarrow 的名字显示。
fn column_type(column: &Column<'_>) -> String {
    match column.temporal {
        Temporal::Timestamp => "timestamp[us, tz=UTC]".into(),
        Temporal::Interval => "duration[us]".into(),
        Temporal::None => arrow_type(column.data.column()),
    }
}
fn compare(
    a: &Column<'_>,
    b: &Column<'_>,
    op: Comparison,
    n: usize,
) -> ColumnResult<Column<'static>> {
    if a.shape == Shape::Null && b.shape == Shape::Null {
        return Err(kernel("no matching comparison kernel for null inputs"));
    }
    if matches!(a.shape, Shape::Complex) || matches!(b.shape, Shape::Complex) {
        if matches!(a.data.column().values(), ColumnData::Array(_))
            || matches!(b.data.column().values(), ColumnData::Array(_))
        {
            let name = match op {
                Comparison::Equal => "equal",
                Comparison::NotEqual => "not_equal",
                Comparison::Less => "less",
                Comparison::LessEqual => "less_equal",
                Comparison::Greater => "greater",
                Comparison::GreaterEqual => "greater_equal",
            };
            return Err(kernel(format!(
                "Function '{name}' has no kernel matching input types ({}, {})",
                column_type(a),
                column_type(b)
            )));
        }
        return Err(kernel("no matching comparison kernel"));
    }
    if a.temporal != b.temporal {
        return Err(kernel("no matching comparison kernel"));
    }
    // Arrow 按类型分派比较内核，不看值：没有有效行（例如空类型参与算术后的全 null 列）也报错。
    let class = |shape: Shape| match shape {
        Shape::Int | Shape::Float => Some(0),
        Shape::Bool => Some(1),
        Shape::String => Some(2),
        Shape::Null | Shape::Complex => None,
    };
    if let (Some(x), Some(y)) = (class(a.shape), class(b.shape))
        && x != y
    {
        return Err(kernel("no matching comparison kernel"));
    }
    let pair = Pair(a.data.get(), b.data.get());
    let (left, right) = (Operand::Column(0), Operand::Column(1));
    let precision =
        eval::operand_precision(&left, &pair).max(eval::operand_precision(&right, &pair));
    // 整数一侧转浮点的安全检查按这一侧自己的有效位，与另一侧是否为 null 无关（3.x 先转换整列再比较）。
    if precision != 0 {
        for (side, operand) in [(a, &left), (b, &right)] {
            if side.shape == Shape::Int {
                for row in 0..extent(side, n) {
                    if side.valid.get(row) {
                        eval::value(operand, &pair, row, precision).map_err(Failure::Kernel)?;
                    }
                }
            }
        }
    }
    let valid = both_valid(a, b, n);
    if let Some(values) = typed_compare(a, b, op, precision, n, &valid) {
        return Ok(bits_column(values, valid));
    }
    let mut words = vec![0_u64; n.div_ceil(64)];
    for row in valid.live_rows() {
        let a = eval::value(&left, &pair, a.index(row), precision).map_err(Failure::Kernel)?;
        let b = eval::value(&right, &pair, b.index(row), precision).map_err(Failure::Kernel)?;
        if scalar_compare(a, b, op)? {
            words[row / 64] |= 1_u64 << (row % 64);
        }
    }
    Ok(bits_column(SourceBits::from_words(n, words), valid))
}

/// 一侧的有效位按 `n` 行展开成字：标量广播（填充位由 [`SourceBits::from_words`] 清掉）。
fn valid_words<'a>(column: &'a Column<'_>, n: usize) -> Cow<'a, [u64]> {
    if column.scalar {
        let word = if column.valid.get(0) { u64::MAX } else { 0 };
        Cow::Owned(vec![word; n.div_ceil(64)])
    } else {
        Cow::Borrowed(column.valid.words())
    }
}
fn both_valid(a: &Column<'_>, b: &Column<'_>, n: usize) -> SourceBits {
    let (x, y) = (valid_words(a, n), valid_words(b, n));
    SourceBits::from_words(n, x.iter().zip(y.iter()).map(|(x, y)| x & y).collect())
}
/// 布尔列的值按字打包；位打包布尔列零拷贝借用；不是布尔列时返回 None，由调用方决定是否报错。
fn bool_words<'a>(column: &'a Column<'_>, n: usize) -> Option<Cow<'a, [u64]>> {
    match &column.data {
        Data::Bits(bits) => Some(if column.scalar {
            let word = if bits.get(0) { u64::MAX } else { 0 };
            Cow::Owned(vec![word; n.div_ceil(64)])
        } else {
            Cow::Borrowed(bits.words())
        }),
        Data::Column(data) => {
            let ColumnData::Bool(values) = data.values() else {
                return None;
            };
            Some(if column.scalar {
                let word = if values[0] { u64::MAX } else { 0 };
                Cow::Owned(vec![word; n.div_ceil(64)])
            } else {
                Cow::Owned(
                    values[..n]
                        .chunks(64)
                        .map(|chunk| {
                            chunk
                                .iter()
                                .enumerate()
                                .fold(0_u64, |acc, (bit, &v)| acc | (u64::from(v) << bit))
                        })
                        .collect(),
                )
            })
        }
        Data::Text(_) => None,
    }
}
fn lost_boolean() -> Failure {
    Failure::Fatal(EngineError::Storage("column boolean node lost type".into()))
}

/// 仅在 `valid` 置位行上按 64 位字直写谓词结果；无效行与尾部填充位恒为 0。
fn pack_masked(n: usize, valid: &SourceBits, mut pred: impl FnMut(usize) -> bool) -> SourceBits {
    let mut words = Vec::with_capacity(n.div_ceil(64));
    for (index, &vword) in valid.words().iter().enumerate() {
        if vword == 0 {
            words.push(0);
            continue;
        }
        let base = index * 64;
        let mut word = 0_u64;
        if vword == u64::MAX {
            for bit in 0..64 {
                word |= u64::from(pred(base + bit)) << bit;
            }
        } else {
            let mut rem = vword;
            while rem != 0 {
                let bit = rem.trailing_zeros() as usize;
                word |= u64::from(pred(base + bit)) << bit;
                rem &= rem - 1;
            }
        }
        words.push(word);
    }
    SourceBits::from_words(n, words)
}

/// 逐行比较两侧的值并按 `valid` 掩码直写 64 位字（无效行恒为 0）。
fn rows<T: PartialOrd>(
    n: usize,
    valid: &SourceBits,
    a: impl Fn(usize) -> T,
    b: impl Fn(usize) -> T,
    op: Comparison,
) -> SourceBits {
    macro_rules! run {
        ($cmp:tt) => {
            pack_masked(n, valid, |row| a(row) $cmp b(row))
        };
    }
    match op {
        Comparison::Equal => run!(==),
        Comparison::NotEqual => run!(!=),
        Comparison::Less => run!(<),
        Comparison::LessEqual => run!(<=),
        Comparison::Greater => run!(>),
        Comparison::GreaterEqual => run!(>=),
    }
}
/// 比较的类型化内核：与 `eval::value` + `scalar_compare` 逐行求值的结果相同（转换的越界检查已在前面
/// 做完，这里不会出错）。至少一侧是列；类型组合不在这里的回到逐行路径。
fn typed_compare(
    a: &Column<'_>,
    b: &Column<'_>,
    op: Comparison,
    precision: u8,
    n: usize,
    valid: &SourceBits,
) -> Option<SourceBits> {
    // 列放在左侧；`a < b` 与 `b > a` 对浮点（含 NaN）同样成立。
    let (column, other, op) = if a.scalar {
        (b, a, op.reversed())
    } else {
        (a, b, op)
    };
    if column.scalar {
        return None;
    }
    // 下面按数据类型分派、按 shape 选内核；本模块构造的列两者一致（空类型与复合类型不进快路径）。
    debug_assert!([column, other].iter().all(|side| matches!(
        side.shape,
        Shape::Null | Shape::Complex
    ) || side.shape
        == shape(side.data.column().values())));
    // 另一侧：标量绑成常量，列按行读。
    macro_rules! against {
        ($left:expr, $right:expr) => {{
            let right = $right;
            if other.scalar {
                let constant = right(0);
                rows(n, valid, $left, |_| constant, op)
            } else {
                rows(n, valid, $left, right, op)
            }
        }};
    }
    match (column.shape, other.shape) {
        (Shape::String, Shape::String) => {
            let (Some(x), Some(y)) = (column.data.get().strings(), other.data.get().strings())
            else {
                return None;
            };
            Some(against!(|row| x.get(row), |row: usize| y.get(row)))
        }
        (Shape::Bool, Shape::Bool) => {
            let (Some(x), Some(y)) = (bool_words(column, n), bool_words(other, n)) else {
                return None;
            };
            let words: Vec<u64> = x
                .iter()
                .zip(y.iter())
                .zip(valid.words().iter())
                .map(|((&x, &y), &v)| {
                    let cmp = match op {
                        Comparison::Equal => !(x ^ y),
                        Comparison::NotEqual => x ^ y,
                        Comparison::Less => !x & y,
                        Comparison::LessEqual => !x | y,
                        Comparison::Greater => x & !y,
                        Comparison::GreaterEqual => x | !y,
                    };
                    cmp & v
                })
                .collect();
            Some(SourceBits::from_words(n, words))
        }
        (Shape::Int | Shape::Float, Shape::Int | Shape::Float) => {
            numeric(column)?;
            numeric(other)?;
            if precision == 0 {
                // 两侧都是整数（任一侧是浮点时精度不为 0）。
                let y = other.data.column();
                Some(match column.data.column().values() {
                    ColumnData::Int8(x) => against!(|row| i64::from(x[row]), |row| int_at(y, row)),
                    ColumnData::Int16(x) => {
                        against!(|row| i64::from(x[row]), |row| int_at(y, row))
                    }
                    ColumnData::Int32(x) => {
                        against!(|row| i64::from(x[row]), |row| int_at(y, row))
                    }
                    ColumnData::Int64(x) => against!(|row| x[row], |row| int_at(y, row)),
                    _ => return None,
                })
            } else {
                // 与 `eval::value` 相同：float32 升为 f64；整数已在前面检查落在目标精度能精确表示的范围内
                // （float32 为 ±2^24），先转 float32 再升 f64 与直接转 f64 相同。
                let convert = |data: &ColumnData, row: usize| match data.values() {
                    ColumnData::Float(v) => f64::from(v[row]),
                    ColumnData::Double(v) => v[row],
                    other => int_at(other, row) as f64,
                };
                let y = other.data.column();
                // 另一侧是列时先整列转换，主循环只按主侧的类型分派。
                let converted: Option<Vec<f64>> =
                    (!other.scalar).then(|| (0..n).map(|row| convert(y, row)).collect());
                let right = |row: usize| match &converted {
                    Some(values) => values[row],
                    None => convert(y, row),
                };
                Some(match column.data.column().values() {
                    ColumnData::Float(x) => against!(|row| f64::from(x[row]), right),
                    ColumnData::Double(x) => against!(|row| x[row], right),
                    ColumnData::Int8(x) => against!(|row| f64::from(x[row]), right),
                    ColumnData::Int16(x) => against!(|row| f64::from(x[row]), right),
                    ColumnData::Int32(x) => against!(|row| f64::from(x[row]), right),
                    ColumnData::Int64(x) => against!(|row| x[row] as f64, right),
                    _ => return None,
                })
            }
        }
        _ => None,
    }
}

fn interval_micros(micros: f64) -> ColumnResult<i64> {
    if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&micros) {
        Ok(micros as i64)
    } else {
        Err(Failure::Fatal(EngineError::invalid(
            "Python int too large to convert to C long",
        )))
    }
}

fn arithmetic(op: &str, a: &Column<'_>, b: &Column<'_>, n: usize) -> ColumnResult<Column<'static>> {
    if a.temporal != Temporal::None || b.temporal != Temporal::None {
        temporal_arithmetic(op, a, b, n)
    } else {
        numeric_arithmetic(op, a, b, n)
    }
}

/// 数值列的元素类型；类型提升与转换按 pyarrow 的 `add` / `subtract` / `multiply` / `divide`（0032）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Numeric {
    Int(u32),
    Float32,
    Float64,
}
fn numeric(column: &Column<'_>) -> Option<Numeric> {
    match column.data.column().values() {
        ColumnData::Int8(_) => Some(Numeric::Int(8)),
        ColumnData::Int16(_) => Some(Numeric::Int(16)),
        ColumnData::Int32(_) => Some(Numeric::Int(32)),
        ColumnData::Int64(_) => Some(Numeric::Int(64)),
        ColumnData::Float(_) => Some(Numeric::Float32),
        ColumnData::Double(_) => Some(Numeric::Float64),
        _ => None,
    }
}
fn int_at(data: &ColumnData, index: usize) -> i64 {
    match data.values() {
        ColumnData::Int8(v) => i64::from(v[index]),
        ColumnData::Int16(v) => i64::from(v[index]),
        ColumnData::Int32(v) => i64::from(v[index]),
        ColumnData::Int64(v) => v[index],
        // 调用方先经 `numeric` 判定为整数列。
        _ => {
            debug_assert!(false, "int_at on a non-integer column");
            0
        }
    }
}
fn float_at(data: &ColumnData, index: usize) -> f64 {
    match data.values() {
        ColumnData::Float(v) => f64::from(v[index]),
        ColumnData::Double(v) => v[index],
        // 整数列（调用方先经 `numeric` 判定为数值列）。
        other => int_at(other, index) as f64,
    }
}
/// 一侧（列或标量）的行数：标量只有一个值。
fn extent(column: &Column<'_>, n: usize) -> usize {
    if column.scalar { 1 } else { n }
}
/// Arrow 隐式把整数转成浮点时的安全检查：只看这一侧自己的有效位（与另一侧是否为 null 无关），按行序报第一个越界值。
fn check_int_to_float(column: &Column<'_>, float: Numeric, n: usize) -> ColumnResult<()> {
    let bound: i64 = if float == Numeric::Float32 {
        16_777_216
    } else {
        9_007_199_254_740_992
    };
    for row in 0..extent(column, n) {
        if column.valid.get(row) {
            let value = int_at(column.data.column(), row);
            if !(-bound..=bound).contains(&value) {
                return Err(kernel(format!(
                    "Integer value {value} not in range: -{bound} to {bound}"
                )));
            }
        }
    }
    Ok(())
}
/// 3.x `_to_float`：`/` 之前把整数列安全转换成 double，整数标量用 Python `float()`（正确舍入、不检查）。
fn divide_operand<'a>(column: &'a Column<'a>, n: usize) -> ColumnResult<Cow<'a, Column<'a>>> {
    if !matches!(numeric(column), Some(Numeric::Int(_))) || column.shape == Shape::Null {
        return Ok(Cow::Borrowed(column));
    }
    if !column.scalar {
        check_int_to_float(column, Numeric::Float64, n)?;
    }
    let rows = extent(column, n);
    Ok(Cow::Owned(Column {
        data: Data::Column(Cow::Owned(ColumnData::Double(
            (0..rows)
                .map(|row| int_at(column.data.column(), row) as f64)
                .collect(),
        ))),
        valid: column.valid.clone(),
        shape: Shape::Float,
        scalar: column.scalar,
        temporal: Temporal::None,
    }))
}

/// 数值算术（0032）：整数按结果宽度回绕，整数转浮点带检查，浮点按结果类型的 IEEE 运算；
/// 只对两侧都有效的行计算，null 传播为 null。
fn numeric_arithmetic(
    op: &str,
    a: &Column<'_>,
    b: &Column<'_>,
    n: usize,
) -> ColumnResult<Column<'static>> {
    let (a, b) = if op == "/" {
        (divide_operand(a, n)?, divide_operand(b, n)?)
    } else {
        (Cow::Borrowed(a), Cow::Borrowed(b))
    };
    let (a, b) = (a.as_ref(), b.as_ref());
    let scalar = a.scalar && b.scalar;
    let rows = if scalar { 1 } else { n };
    let null = |data: ColumnData, shape: Shape| Column {
        data: Data::Column(Cow::Owned(data)),
        valid: SourceBits::new(rows),
        shape,
        scalar,
        temporal: Temporal::None,
    };
    let kind = |column: &Column<'_>| {
        if column.shape == Shape::Null {
            Ok(None)
        } else {
            numeric(column).map(Some).ok_or(())
        }
    };
    let (left, right) = match (kind(a), kind(b)) {
        (Ok(left), Ok(right)) => (left, right),
        _ => {
            let name = match op {
                "+" => "add",
                "-" => "subtract",
                "*" => "multiply",
                _ => "divide",
            };
            // 空类型与有类型的一侧运算时先转成那一侧的类型，所以文案里两侧同型。
            let (ta, tb) = match (a.shape, b.shape) {
                (Shape::Null, _) => (column_type(b), column_type(b)),
                (_, Shape::Null) => (column_type(a), column_type(a)),
                _ => (column_type(a), column_type(b)),
            };
            return Err(kernel(format!(
                "Function '{name}' has no kernel matching input types ({ta}, {tb})"
            )));
        }
    };
    let target = match (left, right) {
        (None, None) => return Ok(null(ColumnData::Bool(vec![false; rows]), Shape::Null)),
        (Some(t), None) | (None, Some(t)) => t,
        (Some(Numeric::Int(x)), Some(Numeric::Int(y))) => Numeric::Int(x.max(y)),
        (Some(Numeric::Float64), _) | (_, Some(Numeric::Float64)) => Numeric::Float64,
        _ => Numeric::Float32,
    };
    // 空类型一侧：结果是目标类型的全 null 列。
    if left.is_none() || right.is_none() {
        return Ok(null(empty_numeric(target, rows), shape_of(target)));
    }
    if !matches!(target, Numeric::Int(_)) {
        for (side, kind) in [(a, left), (b, right)] {
            if matches!(kind, Some(Numeric::Int(_))) {
                check_int_to_float(side, target, n)?;
            }
        }
    }
    let valid = both_valid(a, b, rows);
    let data = match target {
        Numeric::Int(bits) => {
            let values = (0..rows).map(|row| {
                if !valid.get(row) {
                    return 0;
                }
                let (x, y) = (
                    int_at(a.data.column(), a.index(row)),
                    int_at(b.data.column(), b.index(row)),
                );
                match op {
                    "+" => x.wrapping_add(y),
                    "-" => x.wrapping_sub(y),
                    _ => x.wrapping_mul(y),
                }
            });
            // 截断到结果宽度即按该宽度回绕（二进制补码）。
            match bits {
                8 => ColumnData::Int8(values.map(|v| v as i8).collect()),
                16 => ColumnData::Int16(values.map(|v| v as i16).collect()),
                32 => ColumnData::Int32(values.map(|v| v as i32).collect()),
                _ => ColumnData::Int64(values.collect()),
            }
        }
        Numeric::Float32 => ColumnData::Float(
            (0..rows)
                .map(|row| {
                    if !valid.get(row) {
                        return 0.0;
                    }
                    // 整数已检查在 ±2^24 内，转成 float32 是精确的；float32 运算保持单精度舍入。
                    let x = float_at(a.data.column(), a.index(row)) as f32;
                    let y = float_at(b.data.column(), b.index(row)) as f32;
                    float_op(op, x, y)
                })
                .collect(),
        ),
        Numeric::Float64 => ColumnData::Double(
            (0..rows)
                .map(|row| {
                    if !valid.get(row) {
                        return 0.0;
                    }
                    float_op(
                        op,
                        float_at(a.data.column(), a.index(row)),
                        float_at(b.data.column(), b.index(row)),
                    )
                })
                .collect(),
        ),
    };
    Ok(Column {
        data: Data::Column(Cow::Owned(data)),
        valid,
        shape: shape_of(target),
        scalar,
        temporal: Temporal::None,
    })
}
fn float_op<
    T: std::ops::Add<Output = T>
        + std::ops::Sub<Output = T>
        + std::ops::Mul<Output = T>
        + std::ops::Div<Output = T>,
>(
    op: &str,
    x: T,
    y: T,
) -> T {
    match op {
        "+" => x + y,
        "-" => x - y,
        "*" => x * y,
        _ => x / y,
    }
}
fn shape_of(numeric: Numeric) -> Shape {
    if matches!(numeric, Numeric::Int(_)) {
        Shape::Int
    } else {
        Shape::Float
    }
}
fn empty_numeric(numeric: Numeric, rows: usize) -> ColumnData {
    match numeric {
        Numeric::Int(8) => ColumnData::Int8(vec![0; rows]),
        Numeric::Int(16) => ColumnData::Int16(vec![0; rows]),
        Numeric::Int(32) => ColumnData::Int32(vec![0; rows]),
        Numeric::Int(_) => ColumnData::Int64(vec![0; rows]),
        Numeric::Float32 => ColumnData::Float(vec![0.0; rows]),
        Numeric::Float64 => ColumnData::Double(vec![0.0; rows]),
    }
}

/// 时间戳 ± 区间（类型检查已保证两边是时间戳与区间）；Arrow 的非检查运算按 int64 回绕。
fn temporal_arithmetic(
    op: &str,
    a: &Column<'_>,
    b: &Column<'_>,
    n: usize,
) -> ColumnResult<Column<'static>> {
    let (timestamp, interval) = match (a.temporal, b.temporal) {
        (Temporal::Timestamp, Temporal::Interval) => (a, b),
        (Temporal::Interval, Temporal::Timestamp) if op == "+" => (b, a),
        _ => return Err(kernel("no matching arithmetic kernel")),
    };
    let (ColumnData::Int64(left), ColumnData::Int64(right)) =
        (timestamp.data.column(), interval.data.column())
    else {
        return Err(Failure::Fatal(EngineError::Storage(
            "temporal arithmetic lost its integer columns".into(),
        )));
    };
    let scalar = a.scalar && b.scalar;
    let rows = if scalar { 1 } else { n };
    let mut valid = SourceBits::new(rows);
    let mut values = vec![0_i64; rows];
    for (row, out) in values.iter_mut().enumerate() {
        if timestamp.valid(row) && interval.valid(row) {
            let t = left[timestamp.index(row)];
            let d = right[interval.index(row)];
            *out = if op == "-" {
                t.wrapping_sub(d)
            } else {
                t.wrapping_add(d)
            };
            valid.set(row, true);
        }
    }
    Ok(Column {
        data: Data::Column(Cow::Owned(ColumnData::Int64(values))),
        valid,
        shape: Shape::Int,
        scalar,
        temporal: Temporal::Timestamp,
    })
}

/// Kleene and / or，按字计算：每个子节点都求值、不短路（3.x 的 Arrow 内核全量计算）。无效行的值与逐行写法
/// 相同（and 为真、or 为假），下游只在有效行读值。
fn logic<'a, 'b: 'a>(
    and: bool,
    children: impl Iterator<Item = ColumnResult<&'a Column<'b>>>,
    live: &SourceBits,
    n: usize,
) -> ColumnResult<Column<'static>> {
    let mut data = vec![if and { u64::MAX } else { 0 }; n.div_ceil(64)];
    let mut valid = live.words().to_vec();
    for child in children {
        let child = child?;
        if n == 0 {
            continue;
        }
        let values = bool_words(child, n).ok_or_else(lost_boolean)?;
        let child_valid = valid_words(child, n);
        for (((x, vx), y), vy) in data
            .iter_mut()
            .zip(valid.iter_mut())
            .zip(values.iter())
            .zip(child_valid.iter())
        {
            let decisive = if and {
                (*vx & !*x) | (vy & !y)
            } else {
                (*vx & *x) | (vy & y)
            };
            *vx = decisive | (*vx & vy);
            *x = if and { !decisive } else { decisive };
        }
    }
    Ok(bits_column(
        SourceBits::from_words(n, data),
        SourceBits::from_words(n, valid),
    ))
}
fn negation(child: &Column<'_>, n: usize) -> ColumnResult<Column<'static>> {
    if n == 0 {
        return Ok(bits_column(SourceBits::new(0), SourceBits::new(0)));
    }
    let values = bool_words(child, n).ok_or_else(lost_boolean)?;
    let data: Vec<u64> = values.iter().map(|&word| !word).collect();
    let valid = if child.scalar {
        SourceBits::from_words(n, valid_words(child, n).into_owned())
    } else {
        child.valid.clone()
    };
    Ok(bits_column(SourceBits::from_words(n, data), valid))
}
fn is_null(value: &Column<'_>, negate: bool, live: &SourceBits, n: usize) -> Column<'static> {
    let data = if !value.scalar && negate {
        value.valid.clone()
    } else {
        let words = valid_words(value, n);
        if negate {
            SourceBits::from_words(n, words.into_owned())
        } else {
            SourceBits::from_words(n, words.iter().map(|&word| !word).collect())
        }
    };
    bits_column(data, live.clone())
}
fn like(
    value: &Column<'_>,
    pattern: &super::python::LikePattern,
    n: usize,
) -> ColumnResult<Column<'static>> {
    let valid = if value.scalar {
        SourceBits::from_words(n, valid_words(value, n).into_owned())
    } else {
        value.valid.clone()
    };
    let Some(strings) = value.data.get().strings() else {
        // 只在有有效行时才需要读值，也才报错。
        if valid.any_live() {
            return Err(kernel("no matching LIKE kernel"));
        }
        return Ok(bits_column(SourceBits::new(n), valid));
    };
    let mut matcher = pattern.arrow_matcher();
    let data = pack_masked(n, &valid, |row| {
        matcher.matches(strings.get(value.index(row)))
    });
    Ok(bits_column(data, valid))
}
/// 根节点为真且有效的行；只在有效行读值，没有有效行时不要求是布尔列。
fn matching(root: &Column<'_>, n: usize) -> ColumnResult<SourceBits> {
    let valid = valid_words(root, n);
    let Some(values) = bool_words(root, n) else {
        if valid.iter().any(|word| *word != 0) {
            return Err(lost_boolean());
        }
        return Ok(SourceBits::new(n));
    };
    Ok(SourceBits::from_words(
        n,
        values
            .iter()
            .zip(valid.iter())
            .map(|(x, v)| x & v)
            .collect(),
    ))
}

/// `in` 的字面量校验与按列形状的转换；与行无关。
fn in_converted(column: &Column<'_>, literals: &[Literal]) -> ColumnResult<Vec<Literal>> {
    for literal in literals {
        eval::validate_literal(&Operand::Literal(literal.clone())).map_err(Failure::Fatal)?;
    }
    let set_float = literals.iter().any(|l| matches!(l, Literal::Float(_)));
    if set_float {
        for literal in literals {
            if let Literal::Int(raw) = literal {
                let integer = raw.parse::<i64>().map_err(|_| {
                    Failure::Fatal(EngineError::invalid(
                        "Python int too large to convert to C long",
                    ))
                })?;
                integer_precision(integer, 64, true)?;
            }
        }
    }
    let Some(converted) = members(column.shape, literals) else {
        if matches!(column.data.column().values(), ColumnData::Array(_)) {
            return Err(kernel(format!(
                "Function 'is_in' has no kernel matching input types ({})",
                arrow_type(column.data.column())
            )));
        }
        return Err(kernel("no matching membership kernel"));
    };
    Ok(converted)
}

/// `in` 的成员集合，以及是否要先转换列的类型（`Some(位宽)`，0 表示转成整数）；与行无关。
fn in_set<'a>(
    column: &Column<'_>,
    literals: &[Literal],
    converted: &'a [Literal],
) -> ColumnResult<(Vec<Scalar<'a>>, Option<u8>)> {
    let set_float = literals.iter().any(|l| matches!(l, Literal::Float(_)));
    let bits = integer_bits(column.data.column());
    let target_float = if matches!(column.data.column(), ColumnData::Float(_)) {
        32
    } else {
        64
    };
    let mut set = Vec::new();
    let mut cast_column = None;
    for literal in converted {
        let value = match (column.shape, literal) {
            (Shape::Int, Literal::Int(raw)) => {
                let value = raw.parse::<i64>().map_err(|_| {
                    Failure::Fatal(EngineError::invalid(
                        "Python int too large to convert to C long",
                    ))
                })?;
                if !int_fits(value, bits) && set_float {
                    cast_column = Some(64);
                }
                Scalar::Int(value)
            }
            (Shape::Int, Literal::Float(value)) => {
                if let Some(integer) = float_int(*value, bits) {
                    Scalar::Int(integer)
                } else {
                    cast_column = Some(64);
                    Scalar::Float(*value)
                }
            }
            (Shape::Float, Literal::Int(raw)) => {
                let value = raw.parse::<i64>().map_err(|_| {
                    Failure::Fatal(EngineError::invalid(
                        "Python int too large to convert to C long",
                    ))
                })?;
                match integer_precision(value, target_float, false) {
                    Ok(value) => Scalar::Float(value),
                    Err(_) => {
                        cast_column = Some(0);
                        Scalar::Int(value)
                    }
                }
            }
            (Shape::Float, Literal::Float(value)) => Scalar::Float(if target_float == 32 {
                f64::from(*value as f32)
            } else {
                *value
            }),
            (Shape::Bool, Literal::Bool(value)) => Scalar::Bool(*value),
            (Shape::String, Literal::String(value)) => Scalar::String(value),
            _ => return Err(kernel("no matching membership kernel")),
        };
        set.push(value);
    }
    if let Some(float) = cast_column {
        set.clear();
        for literal in literals {
            set.push(match literal {
                Literal::Int(raw) => Scalar::Int(raw.parse::<i64>().map_err(|_| {
                    Failure::Fatal(EngineError::invalid(
                        "Python int too large to convert to C long",
                    ))
                })?),
                Literal::Float(value) => Scalar::Float(*value),
                _ => return Err(kernel("no matching membership kernel")),
            });
        }
        if float != 0 {
            for value in &mut set {
                if let Scalar::Int(integer) = value {
                    *value = Scalar::Float(integer_precision(*integer, float, true)?);
                }
            }
        }
    }
    Ok((set, cast_column))
}

fn in_list(
    column: &Column<'_>,
    literals: &[Literal],
    negate: bool,
    n: usize,
) -> ColumnResult<Column<'static>> {
    if literals.is_empty() {
        return Ok(bits_column(
            if negate { all(n) } else { SourceBits::new(n) },
            all(n),
        ));
    }
    let converted = in_converted(column, literals)?;
    if column.shape == Shape::Null {
        return Ok(bits_column(
            if negate { all(n) } else { SourceBits::new(n) },
            all(n),
        ));
    }
    let (set, cast_column) = in_set(column, literals, &converted)?;
    if cast_column.is_none()
        && !column.scalar
        && let Some(found) =
            Membership::from_set(column, &set).and_then(|keys| keys.lookup(column, negate, n))
    {
        return Ok(found);
    }
    let target_float = if matches!(column.data.column(), ColumnData::Float(_)) {
        32
    } else {
        64
    };
    let set: std::collections::HashSet<_> = set.into_iter().map(|value| value.key()).collect();
    let mut words = vec![0_u64; n.div_ceil(64)];
    let pair = Pair(column.data.get(), column.data.get());
    let operand = Operand::Column(0);
    for row in 0..n {
        let found = if !column.valid(row) {
            false
        } else {
            let precision = cast_column.unwrap_or(if column.shape == Shape::Float {
                target_float
            } else {
                0
            });
            let mut scalar = eval::value(&operand, &pair, column.index(row), precision)
                .map_err(Failure::Kernel)?;
            if cast_column == Some(0) && column.shape == Shape::Float {
                let Scalar::Float(number) = scalar else {
                    return Err(kernel("no matching membership kernel"));
                };
                let integer = float_int(number, 64).ok_or_else(|| {
                    kernel(format!(
                        "Float value {number:.6} was truncated converting to int64"
                    ))
                })?;
                scalar = Scalar::Int(integer);
            }
            set.contains(&scalar.key())
        };
        if found != negate {
            words[row / 64] |= 1_u64 << (row % 64);
        }
    }
    Ok(bits_column(SourceBits::from_words(n, words), all(n)))
}

/// `in` 节点的求值：槽位里的键与这一列相符时直接查找；否则取出字面量，槽位还空时准备一次，仍用不上时走
/// [`in_list`]。字面量只在用不上缓存时才取：逐块克隆它们正是要省掉的分配。
fn in_node(
    slot: &OnceLock<Option<Membership>>,
    column: &Column<'_>,
    literals: impl FnOnce() -> ColumnResult<Vec<Literal>>,
    negate: bool,
    n: usize,
) -> ColumnResult<Column<'static>> {
    let lookup = |prepared: &Option<Membership>| {
        prepared
            .as_ref()
            .and_then(|keys| keys.lookup(column, negate, n))
    };
    if let Some(found) = slot.get().and_then(lookup) {
        return Ok(found);
    }
    let literals = literals()?;
    if slot.get().is_none() && keyed(column, &literals) {
        let prepared = Membership::prepare(column, &literals)?;
        if let Some(found) = lookup(slot.get_or_init(|| prepared)) {
            return Ok(found);
        }
    }
    in_list(column, &literals, negate, n)
}

/// 每个 `in` 节点一格的成员键缓存：键只取决于字面量与列的存储类型和形状，与块无关。第一次用到时算好、之后
/// 只读，按块路线的各个叶子共用（逐块重做这些转换与分配，在节奏提交下会放大为分配器的锁争用）。准备出错不
/// 缓存，照旧在每次求值时报出。
pub(super) struct Memberships(Vec<OnceLock<Option<Membership>>>);
impl std::fmt::Debug for Memberships {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Memberships")
    }
}
impl Memberships {
    pub(super) fn new(nodes: usize) -> Self {
        Self((0..nodes).map(|_| OnceLock::new()).collect())
    }
}

/// 不转换列类型的成员判定所用的键。记下建键时列的存储类型与形状：同一节点在不同的源上可能遇到不同的列
/// （动态字段按源推断形状），不一致时不用，回到 [`in_list`]。
pub(super) struct Membership {
    kind: StorageKind,
    shape: Shape,
    keys: MembershipKeys,
}
/// 列的存储类型，决定成员集合的转换（整数位宽、float32 精度）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum StorageKind {
    Int8,
    Int16,
    Int32,
    Int64,
    Float,
    Double,
    VarChar,
    Bool,
}
/// 整数键的取值跨度小于它时用位图查找，否则二分查找。
const INT_BITMAP_SPAN: u64 = 1 << 16;
/// 与按 `ScalarKey` 哈希的结果相同：浮点按位比较，区分 ±0 与 NaN 的位型。
enum MembershipKeys {
    IntBits { min: i64, span: u64, bits: Vec<u64> },
    Ints(Vec<i64>),
    Floats(Vec<u64>),
    Strings(Vec<String>),
    Bools(Vec<bool>),
}
fn storage_kind(column: &Column<'_>) -> Option<StorageKind> {
    Some(match column.data.column().values() {
        ColumnData::Int8(_) => StorageKind::Int8,
        ColumnData::Int16(_) => StorageKind::Int16,
        ColumnData::Int32(_) => StorageKind::Int32,
        ColumnData::Int64(_) => StorageKind::Int64,
        ColumnData::Float(_) => StorageKind::Float,
        ColumnData::Double(_) => StorageKind::Double,
        ColumnData::VarChar(_) => StorageKind::VarChar,
        ColumnData::Bool(_) => StorageKind::Bool,
        _ => return None,
    })
}
/// [`in_list`] 在这些列上不查成员键。它们是这一列自身的情形，不说明同一节点的其他列，不据此占用槽位。
fn keyed(column: &Column<'_>, literals: &[Literal]) -> bool {
    !column.scalar && !literals.is_empty() && column.shape != Shape::Null
}
impl Membership {
    /// 与 [`in_list`] 走同一段与行无关的准备；需要转换列类型、或列不能按类型查找时为 `None`。
    fn prepare(column: &Column<'_>, literals: &[Literal]) -> ColumnResult<Option<Self>> {
        if !keyed(column, literals) {
            return Ok(None);
        }
        let converted = in_converted(column, literals)?;
        let (set, cast_column) = in_set(column, literals, &converted)?;
        Ok(if cast_column.is_some() {
            None
        } else {
            Self::from_set(column, &set)
        })
    }
    /// `set` 须是不转换列类型时 [`in_set`] 给出的集合。
    fn from_set(column: &Column<'_>, set: &[Scalar<'_>]) -> Option<Self> {
        fn sorted<T: Ord>(mut keys: Vec<T>) -> Vec<T> {
            keys.sort_unstable();
            keys.dedup();
            keys
        }
        let kind = storage_kind(column)?;
        let keys = match kind {
            StorageKind::Int8 | StorageKind::Int16 | StorageKind::Int32 | StorageKind::Int64 => {
                let keys: Vec<i64> = sorted(
                    set.iter()
                        .filter_map(|value| match value {
                            Scalar::Int(value) => Some(*value),
                            _ => None,
                        })
                        .collect(),
                );
                match (keys.first(), keys.last()) {
                    (Some(&min), Some(&max)) if max.abs_diff(min) < INT_BITMAP_SPAN => {
                        let span = max.abs_diff(min) + 1;
                        let mut bits = vec![0u64; span.div_ceil(64) as usize];
                        for key in &keys {
                            let offset = key.abs_diff(min);
                            bits[(offset >> 6) as usize] |= 1 << (offset & 63);
                        }
                        MembershipKeys::IntBits { min, span, bits }
                    }
                    _ => MembershipKeys::Ints(keys),
                }
            }
            StorageKind::Float | StorageKind::Double => MembershipKeys::Floats(sorted(
                set.iter()
                    .filter_map(|value| match value {
                        Scalar::Float(value) => Some(value.to_bits()),
                        _ => None,
                    })
                    .collect(),
            )),
            StorageKind::VarChar => MembershipKeys::Strings(sorted(
                set.iter()
                    .filter_map(|value| match value {
                        Scalar::String(value) => Some((*value).to_owned()),
                        _ => None,
                    })
                    .collect(),
            )),
            StorageKind::Bool => MembershipKeys::Bools(sorted(
                set.iter()
                    .filter_map(|value| match value {
                        Scalar::Bool(value) => Some(*value),
                        _ => None,
                    })
                    .collect(),
            )),
        };
        Some(Self {
            kind,
            shape: column.shape,
            keys,
        })
    }
    /// 列与建键时不一致、或字符串列读不出值时为 `None`。
    fn lookup(&self, column: &Column<'_>, negate: bool, n: usize) -> Option<Column<'static>> {
        if column.scalar || column.shape != self.shape || storage_kind(column)? != self.kind {
            return None;
        }
        macro_rules! search {
            ($keys:expr, $values:expr, $key:expr) => {{
                let (keys, values) = ($keys, $values);
                pack_masked(n, &column.valid, |row| {
                    keys.binary_search(&$key(&values[row])).is_ok()
                })
            }};
        }
        // 键的最大值 min + span - 1 不超过 i64::MAX，所以小于 min 的值回绕后也不会落进 [0, span)。
        macro_rules! bitmap {
            ($min:expr, $span:expr, $bits:expr, $values:expr, $key:expr) => {{
                let (min, span, bits, values) = ($min, $span, $bits, $values);
                pack_masked(n, &column.valid, |row| {
                    let offset = ($key(&values[row]) as i64).wrapping_sub(min) as u64;
                    offset < span && (bits[(offset >> 6) as usize] >> (offset & 63)) & 1 == 1
                })
            }};
        }
        let found: SourceBits = match (&self.keys, &column.data) {
            (MembershipKeys::Bools(keys), Data::Bits(bits)) => {
                let has_false = keys.contains(&false);
                let has_true = keys.contains(&true);
                let words: Vec<u64> = bits
                    .words()
                    .iter()
                    .zip(column.valid.words().iter())
                    .map(|(&b, &v)| {
                        let hit = match (has_false, has_true) {
                            (false, false) => 0,
                            (false, true) => b,
                            (true, false) => !b,
                            (true, true) => u64::MAX,
                        };
                        hit & v
                    })
                    .collect();
                SourceBits::from_words(n, words)
            }
            (keys, _) => match (keys, column.data.column().values()) {
                (MembershipKeys::IntBits { min, span, bits }, ColumnData::Int8(v)) => {
                    bitmap!(*min, *span, bits, v, |v: &i8| i64::from(*v))
                }
                (MembershipKeys::IntBits { min, span, bits }, ColumnData::Int16(v)) => {
                    bitmap!(*min, *span, bits, v, |v: &i16| i64::from(*v))
                }
                (MembershipKeys::IntBits { min, span, bits }, ColumnData::Int32(v)) => {
                    bitmap!(*min, *span, bits, v, |v: &i32| i64::from(*v))
                }
                (MembershipKeys::IntBits { min, span, bits }, ColumnData::Int64(v)) => {
                    bitmap!(*min, *span, bits, v, |v: &i64| *v)
                }
                (MembershipKeys::Ints(keys), ColumnData::Int8(v)) => {
                    search!(keys, v, |v: &i8| i64::from(*v))
                }
                (MembershipKeys::Ints(keys), ColumnData::Int16(v)) => {
                    search!(keys, v, |v: &i16| i64::from(*v))
                }
                (MembershipKeys::Ints(keys), ColumnData::Int32(v)) => {
                    search!(keys, v, |v: &i32| i64::from(*v))
                }
                (MembershipKeys::Ints(keys), ColumnData::Int64(v)) => {
                    search!(keys, v, |v: &i64| *v)
                }
                (MembershipKeys::Floats(keys), ColumnData::Float(v)) => {
                    search!(keys, v, |v: &f32| f64::from(*v).to_bits())
                }
                (MembershipKeys::Floats(keys), ColumnData::Double(v)) => {
                    search!(keys, v, |v: &f64| v.to_bits())
                }
                (MembershipKeys::Strings(keys), ColumnData::VarChar(_)) => {
                    let values = column.data.get().strings()?;
                    pack_masked(n, &column.valid, |row| {
                        keys.binary_search_by(|key| key.as_str().cmp(values.get(row)))
                            .is_ok()
                    })
                }
                (MembershipKeys::Bools(keys), ColumnData::Bool(v)) => {
                    search!(keys, v, |v: &bool| *v)
                }
                _ => return None,
            },
        };
        let values = if negate {
            SourceBits::from_words(n, found.words().iter().map(|&w| !w).collect())
        } else {
            found
        };
        Some(bits_column(values, all(n)))
    }
}

/// `live` 只屏蔽叶子列的有效位：读值的内核都以有效位为门，`live` 之外的行的值不会被读到；但字面量、
/// `in` / `not in`、`is null` 等节点在这些行上仍可能为真。调用方要么只传存活行（整源路径），要么自行与
/// `live` 取交（按块路径）。
fn evaluate(
    tree: &Tree,
    base: &(impl ColumnSet + ?Sized),
    meta: &[Option<&serde_json::Map<String, serde_json::Value>>],
    n: usize,
    live: &SourceBits,
) -> ColumnResult<SourceBits> {
    let keys = dynamic_keys(tree);
    let mut bound = std::collections::BTreeMap::new();
    for key in &keys {
        // 每个键只逐行查一遍 meta：推断看全部行的原始取值（含 null），物化只取存活行的非 null 值。
        // 实际的调用方都只传存活行、`live` 全真；按块路径不含动态键。
        let raw: Vec<_> = meta
            .iter()
            .map(|m| m.and_then(|m| super::dynamic::get_key(m, key)))
            .collect();
        let Some(shape) = infer(&raw).map_err(Failure::Fatal)? else {
            return Err(kernel("heterogeneous dynamic column"));
        };
        let values: Vec<_> = raw
            .into_iter()
            .enumerate()
            .map(|(row, value)| value.filter(|v| live.get(row) && !v.is_null()))
            .collect();
        let (data, valid) = materialize_values(&values, shape).map_err(Failure::Fatal)?;
        bound.insert(*key, Bound { data, valid, shape });
    }
    evaluate_bound(tree, base, &keys, &bound, n, live)
}

/// 树引用的动态键，按键名排序：推断与绑定都按这个顺序。
pub(super) fn dynamic_keys(tree: &Tree) -> std::collections::BTreeSet<&str> {
    tree.operands
        .iter()
        .flatten()
        .filter_map(|operand| match operand {
            Operand::Dynamic(key) => Some(key.as_str()),
            _ => None,
        })
        .collect()
}

/// 动态键已绑定成列之后的树求值；`live` 的约定同 [`evaluate`]。
fn evaluate_bound(
    tree: &Tree,
    base: &(impl ColumnSet + ?Sized),
    keys: &std::collections::BTreeSet<&str>,
    bound: &std::collections::BTreeMap<&str, Bound<'_>>,
    n: usize,
    live: &SourceBits,
) -> ColumnResult<SourceBits> {
    evaluate_root(tree, tree.ast.root, base, keys, bound, n, live)
}

fn evaluate_root(
    tree: &Tree,
    root_id: usize,
    base: &(impl ColumnSet + ?Sized),
    keys: &std::collections::BTreeSet<&str>,
    bound: &std::collections::BTreeMap<&str, Bound<'_>>,
    n: usize,
    live: &SourceBits,
) -> ColumnResult<SourceBits> {
    let collision = |operand: &Operand| match operand {
        Operand::Dynamic(key) => tree
            .names
            .iter()
            .any(|name| name == &format!("__meta__{key}")),
        Operand::Column(i) | Operand::Timestamp(i) => keys
            .iter()
            .any(|key| tree.names[*i] == format!("__meta__{key}")),
        _ => false,
    };
    let mut work = vec![(root_id, false)];
    let mut values: Vec<Option<Column<'_>>> = (0..tree.ast.nodes.len()).map(|_| None).collect();
    while let Some((id, finish)) = work.pop() {
        if !finish {
            if let Some(op) = &tree.operands[id] {
                if collision(op) {
                    return Err(kernel("ambiguous synthetic column"));
                }
                values[id] = Some(match op {
                    // 只有 RowFilter 的树含这个操作数，它们固定走 Python 路线。
                    Operand::Absent => return Err(kernel("absent operand in columnar route")),
                    Operand::Column(i) => {
                        let column = base.column(*i);
                        let mut valid = live.clone();
                        if let Some(mask) = column.validity() {
                            valid.intersect(mask.bits());
                        }
                        let (data, shape) = borrowed(column);
                        Column {
                            data,
                            shape,
                            valid,
                            scalar: false,
                            temporal: Temporal::None,
                        }
                    }
                    Operand::Timestamp(i) => {
                        let column = base.column(*i);
                        let mut valid = live.clone();
                        if let Some(mask) = column.validity() {
                            valid.intersect(mask.bits());
                        }
                        let (data, shape) = borrowed(column);
                        Column {
                            data,
                            shape,
                            valid,
                            scalar: false,
                            temporal: Temporal::Timestamp,
                        }
                    }
                    Operand::Dynamic(key) => {
                        let column = bound.get(key.as_str()).ok_or_else(|| {
                            Failure::Fatal(EngineError::Storage(
                                "dynamic column lost binding".into(),
                            ))
                        })?;
                        Column {
                            data: borrowed(column.data.get()).0,
                            shape: column.shape,
                            valid: column.valid.clone(),
                            scalar: false,
                            temporal: Temporal::None,
                        }
                    }
                    Operand::Literal(literal) => {
                        eval::validate_literal(op).map_err(Failure::Fatal)?;
                        let data = match literal {
                            Literal::Int(v) => {
                                ColumnData::Int64(vec![v.parse().map_err(|_| {
                                    Failure::Fatal(EngineError::invalid(
                                        "Python int too large to convert to C long",
                                    ))
                                })?])
                            }
                            Literal::Float(v) => ColumnData::Double(vec![*v]),
                            Literal::Bool(v) => ColumnData::Bool(vec![*v]),
                            Literal::String(v) => ColumnData::VarChar(vec![v.clone()]),
                            Literal::Timestamp(v) => ColumnData::Int64(vec![*v]),
                            // 区间超出 int64 时，3.x 在把标量交给 Arrow 的位置报 OverflowError。
                            Literal::Interval(v) => ColumnData::Int64(vec![interval_micros(*v)?]),
                        };
                        Column {
                            shape: shape(&data),
                            data: Data::Column(Cow::Owned(data)),
                            valid: all(1),
                            scalar: true,
                            temporal: match literal {
                                Literal::Timestamp(_) => Temporal::Timestamp,
                                Literal::Interval(_) => Temporal::Interval,
                                _ => Temporal::None,
                            },
                        }
                    }
                });
                continue;
            }
            work.push((id, true));
            match &tree.ast.nodes[id].kind {
                Kind::And(ids) | Kind::Or(ids) => {
                    work.extend(ids.iter().rev().map(|&id| (id, false)))
                }
                Kind::Cmp(_, a, b) | Kind::Arith(_, a, b) => {
                    work.extend([(*b, false), (*a, false)])
                }
                Kind::Not(child)
                | Kind::Like { value: child, .. }
                | Kind::IsNull { value: child, .. }
                | Kind::In { field: child, .. } => work.push((*child, false)),
                Kind::TextMatch { .. } => return Err(kernel("unknown AST node: TextMatchOp")),
                _ => {
                    return Err(Failure::Fatal(EngineError::Storage(
                        "Python-only node reached column route".into(),
                    )));
                }
            }
            continue;
        }
        let get = |id: usize| {
            values[id].as_ref().ok_or_else(|| {
                Failure::Fatal(EngineError::Storage("column tree lost operand".into()))
            })
        };
        let column = match &tree.ast.nodes[id].kind {
            Kind::Cmp(op, a, b) => compare(
                get(*a)?,
                get(*b)?,
                Comparison::parse(op).map_err(Failure::Fatal)?,
                n,
            )?,
            Kind::Arith(op, a, b) => arithmetic(op, get(*a)?, get(*b)?, n)?,
            Kind::And(ids) | Kind::Or(ids) => {
                let and = matches!(tree.ast.nodes[id].kind, Kind::And(_));
                let children = ids.iter().map(|&child| get(child));
                logic(and, children, live, n)?
            }
            Kind::Not(child) => negation(get(*child)?, n)?,
            Kind::IsNull { value, negate, .. } => is_null(get(*value)?, *negate, live, n),
            Kind::Like { value, .. } => {
                let value = get(*value)?;
                if value.shape != Shape::String {
                    // Arrow 路线上只有 ARRAY 字段能走到这里（语义类型是动态值）；文案按 pc.match_like。
                    return Err(kernel(format!(
                        "Function 'match_like' has no kernel matching input types ({})",
                        column_type(value)
                    )));
                }
                let pattern = tree.patterns[id].as_ref().ok_or_else(|| {
                    Failure::Fatal(EngineError::Storage("LIKE lost pattern".into()))
                })?;
                like(value, pattern, n)?
            }
            Kind::In {
                field,
                list,
                negate,
            } => {
                let literals = || {
                    let Kind::List(ids) = &tree.ast.nodes[*list].kind else {
                        return Err(Failure::Fatal(EngineError::Storage(
                            "IN lost literal list".into(),
                        )));
                    };
                    ids.iter()
                        .map(|&id| match &tree.ast.nodes[id].kind {
                            Kind::Lit(l) => Ok(l.clone()),
                            _ => Err(Failure::Fatal(eval::unsupported())),
                        })
                        .collect::<ColumnResult<Vec<_>>>()
                };
                in_node(&tree.memberships.0[id], get(*field)?, literals, *negate, n)?
            }
            _ => {
                return Err(Failure::Fatal(EngineError::Storage(
                    "column route lost AST node".into(),
                )));
            }
        };
        values[id] = Some(column);
    }
    let root = values[root_id]
        .as_ref()
        .ok_or_else(|| Failure::Fatal(EngineError::Storage("column route lost root".into())))?;
    matching(root, n)
}
pub(super) fn evaluate_rows(tree: &Tree, rows: &[DynamicRow<'_>]) -> Result<SourceBits> {
    let columns = super::dynamic::source_columns(rows, &referenced_columns(tree), true)?;
    let meta: Vec<_> = rows.iter().map(|row| row.meta).collect();
    match evaluate(
        tree,
        columns.as_slice(),
        &meta,
        rows.len(),
        &all(rows.len()),
    ) {
        Ok(mask) => Ok(mask),
        Err(Failure::Kernel(_)) if tree.backend == Backend::Hybrid => {
            #[cfg(test)]
            super::dynamic::count_python_fallback();
            super::python::evaluate_tree(tree, rows)
        }
        Err(Failure::Kernel(error) | Failure::Fatal(error)) => Err(error),
    }
}

/// 整源路线分相求值的一段（0045 第 2 步），约定同 [`super::dynamic::evaluate_segment`]，与串行
/// [`evaluate_rows`] 同序。推断回退在串行中是内核错误：Hybrid 回退 Python，其余后端是出错（Arrow 后端的树
/// 不含动态键，走不到）。
pub(super) fn evaluate_segment(
    tree: &Tree,
    rows: &[DynamicRow<'_>],
    types: &[super::dynamic::KeyType<'_>],
    values: &[Vec<Option<&serde_json::Value>>],
) -> Staged {
    let hybrid = tree.backend == Backend::Hybrid;
    let Ok(columns) = super::dynamic::source_columns(rows, &referenced_columns(tree), true) else {
        return Staged::Unread;
    };
    let keys = dynamic_keys(tree);
    if keys.len() != values.len() || types.len() > values.len() {
        return Staged::Failed;
    }
    match super::dynamic::convert_segment(types, values) {
        None => {}
        Some(
            Staged::Unconverted {
                overflow: false, ..
            }
            | Staged::Python,
        ) if !hybrid => {
            return Staged::Failed;
        }
        Some(staged) => return staged,
    }
    let mut bound = std::collections::BTreeMap::new();
    for ((key, ty), values) in keys.iter().zip(types).zip(values) {
        let shape = ty.shape();
        let Ok((data, valid)) = materialize_values(values, shape) else {
            return Staged::Failed;
        };
        bound.insert(*key, Bound { data, valid, shape });
    }
    match evaluate_bound(
        tree,
        columns.as_slice(),
        &keys,
        &bound,
        rows.len(),
        &all(rows.len()),
    ) {
        Ok(mask) => Staged::Matched(mask),
        Err(Failure::Kernel(_)) if hybrid => Staged::Python,
        Err(_) => Staged::Failed,
    }
}

/// 树引用的 schema 列：整源路线只物化这些列。
fn referenced_columns(tree: &Tree) -> std::collections::BTreeSet<usize> {
    // text_match 的字段只在逐行回退里读取，不必物化；按节点排除，同一列被别的节点引用时仍要保留。
    let text_fields: HashSet<usize> = tree
        .ast
        .nodes
        .iter()
        .filter_map(|node| match node.kind {
            Kind::TextMatch { field, .. } => Some(field),
            _ => None,
        })
        .collect();
    tree.operands
        .iter()
        .enumerate()
        .filter(|(id, _)| !text_fields.contains(id))
        .filter_map(|(_, operand)| operand.as_ref())
        .filter_map(|operand| {
            if let Operand::Column(i) | Operand::Timestamp(i) = operand {
                Some(*i)
            } else {
                None
            }
        })
        .collect()
}

/// 在一个块的原列上求值，只用于 [`Tree::chunk_local`] 或 `RecordFilter` 的 `PythonEquiv` 树：
/// 每行的结果只取决于本行，任何错误都返回 None，由调用方回到整源 / Python 路径。
pub(super) fn evaluate_chunk(
    tree: &Tree,
    columns: &[ColumnData],
    live: &SourceBits,
) -> Option<SourceBits> {
    let mut mask = evaluate(tree, columns, &[], live.len, live).ok()?;
    mask.intersect(live);
    Some(mask)
}

/// 0050 支柱 3：按块对满足 `PythonEquiv` 白名单的根合取项子集 `conjuncts` 做列式预筛。
/// 若 `nullable_in_cols` 中任一列在本块存在 null（`validity().is_some()`），或任一合取项遇到内核错误
/// （如 `int64 > 2^53` 与浮点比较），均返回 `None` 放弃本源预筛并回落完整 Python 表达式。
pub(super) fn evaluate_conjuncts(
    tree: &Tree,
    conjuncts: &[usize],
    nullable_in_cols: &[usize],
    columns: &[ColumnData],
    live: &SourceBits,
) -> Option<SourceBits> {
    if !live.any_live() {
        return Some(live.clone());
    }
    if nullable_in_cols
        .iter()
        .any(|&col| columns[col].validity().is_some())
    {
        return None;
    }
    let empty_keys = std::collections::BTreeSet::new();
    let empty_bound = std::collections::BTreeMap::new();
    let mut cur = live.clone();
    for &root_id in conjuncts {
        let mut mask = evaluate_root(
            tree,
            root_id,
            columns,
            &empty_keys,
            &empty_bound,
            live.len,
            &cur,
        )
        .ok()?;
        mask.intersect(&cur);
        cur = mask;
        if !cur.any_live() {
            break;
        }
    }
    Some(cur)
}

#[cfg(test)]
mod kernel_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn column(data: ColumnData, valid: &[bool], scalar: bool) -> Column<'static> {
        Column {
            shape: shape(&data),
            data: Data::Column(Cow::Owned(data)),
            valid: SourceBits::from_live(valid),
            scalar,
            temporal: Temporal::None,
        }
    }

    // Arrow 按类型分派比较内核：全 null 的整数列（空类型参与算术的结果）与字符串比较也报内核错误，
    // hybrid 据此回退；空类型本身与字符串比较不报。
    #[test]
    fn comparison_kernel_is_chosen_by_type_not_by_values() {
        let text = column(ColumnData::VarChar(vec!["a".into()]), &[true], true);
        let ints = column(ColumnData::Int64(vec![0, 0]), &[false, false], false);
        assert!(matches!(
            compare(&ints, &text, Comparison::Equal, 2),
            Err(Failure::Kernel(_))
        ));
        let flags = column(ColumnData::Bool(vec![false, false]), &[false, false], false);
        assert!(matches!(
            compare(&flags, &ints, Comparison::Less, 2),
            Err(Failure::Kernel(_))
        ));
        let mut null = column(ColumnData::Bool(vec![false, false]), &[false, false], false);
        null.shape = Shape::Null;
        assert!(compare(&null, &text, Comparison::Equal, 2).is_ok());
        let floats = column(ColumnData::Double(vec![0.0, 0.0]), &[false, false], false);
        assert!(compare(&ints, &floats, Comparison::Equal, 2).is_ok());
    }
}
