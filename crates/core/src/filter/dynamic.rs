//! 顶层动态字段按批绑定类型；异构批按参照实现的 Python 数值与 Kleene 规则求值。

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::eval::{Operand, Predicate, Term, validate_literal};
use super::parser::Literal;
use super::python::int_cmp;
use crate::data::ColumnData;
use crate::error::{EngineError, Result};
use crate::storage::visibility::SourceBits;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Shape {
    Null,
    Bool,
    Int,
    Float,
    String,
    Complex,
}

/// 整源路线按存活行取出的一列（0046）。数值与布尔复制成连续的列；字符串（VARCHAR、作文本用的 JSON 列与
/// 推断为字符串的动态键）借用原文，不逐行复制：过滤热路径逐行分配时，glibc 上并行的线程争同一把锁。
pub(super) enum SourceColumn<'a> {
    Data(ColumnData),
    Text(Texts<'a>),
}
impl SourceColumn<'_> {
    pub(super) fn get(&self) -> ColumnRef<'_> {
        match self {
            Self::Data(data) => ColumnRef::Data(data),
            Self::Text(texts) => ColumnRef::Text(texts),
        }
    }
}

/// 借用的字符串列。`validity` 为 `None` 时全部有效；无效行的取值是空串，读值处都以有效位为门。
#[derive(Debug)]
pub(super) struct Texts<'a> {
    pub(super) values: Vec<&'a str>,
    pub(super) validity: Option<crate::data::Validity>,
}

/// 列式路线读取的一列：原列、借用的字符串列或位打包布尔列。
#[derive(Clone, Copy)]
pub(super) enum ColumnRef<'c> {
    Data(&'c ColumnData),
    Text(&'c Texts<'c>),
    Bits(&'c SourceBits),
}
impl<'c> ColumnRef<'c> {
    /// 去掉可空包装后的原列；借用字符串列与位打包布尔列给出 `None`，分别经 [`Self::strings`] / [`Self::bits`] 读。
    pub(super) fn data(self) -> Option<&'c ColumnData> {
        match self {
            Self::Data(data) => Some(data.values()),
            Self::Text(_) | Self::Bits(_) => None,
        }
    }
    pub(super) fn validity(self) -> Option<&'c crate::data::Validity> {
        match self {
            Self::Data(data) => data.validity(),
            Self::Text(texts) => texts.validity.as_ref(),
            Self::Bits(_) => None,
        }
    }
    pub(super) fn is_null(self, row: usize) -> bool {
        self.validity().is_some_and(|validity| !validity.get(row))
    }
    /// 字符串的值：VARCHAR 原列或借用的字符串列；其余类型为 `None`。
    pub(super) fn strings(self) -> Option<Strings<'c>> {
        match self {
            Self::Data(data) => match data.values() {
                ColumnData::VarChar(values) => Some(Strings::Owned(values)),
                _ => None,
            },
            Self::Text(texts) => Some(Strings::Borrowed(&texts.values)),
            Self::Bits(_) => None,
        }
    }
    /// 位打包布尔列的值；其余类型为 `None`。
    pub(super) fn bits(self) -> Option<&'c SourceBits> {
        match self {
            Self::Bits(bits) => Some(bits),
            Self::Data(_) | Self::Text(_) => None,
        }
    }
}

/// 字符串列的值，两种存法。
#[derive(Clone, Copy)]
pub(super) enum Strings<'c> {
    Owned(&'c [String]),
    Borrowed(&'c [&'c str]),
}
impl<'c> Strings<'c> {
    pub(super) fn get(self, index: usize) -> &'c str {
        match self {
            Self::Owned(values) => &values[index],
            Self::Borrowed(values) => values[index],
        }
    }
}

/// 按下标取列的列集合：块内的原列、整源路线取出的列，以及它们加上物化的动态键。
pub(super) trait ColumnSet {
    fn column(&self, index: usize) -> ColumnRef<'_>;
}
impl ColumnSet for [ColumnData] {
    fn column(&self, index: usize) -> ColumnRef<'_> {
        ColumnRef::Data(&self[index])
    }
}
impl ColumnSet for [SourceColumn<'_>] {
    fn column(&self, index: usize) -> ColumnRef<'_> {
        self[index].get()
    }
}

pub(crate) struct DynamicRow<'a> {
    pub(crate) columns: &'a [ColumnData],
    pub(crate) meta: Option<&'a Map<String, Value>>,
    pub(crate) row: usize,
    pub(crate) sequence: Option<u64>,
}

pub(super) fn evaluate_rows(predicate: &Predicate, rows: &[DynamicRow<'_>]) -> Result<SourceBits> {
    if rows.is_empty() {
        return Ok(SourceBits::new(0));
    }
    let columns = source_columns(rows, &referenced_columns(predicate), false)?;
    let meta: Vec<_> = rows.iter().map(|row| row.meta).collect();
    evaluate(
        predicate,
        rows,
        &columns,
        &meta,
        &SourceBits::all_ones(rows.len()),
    )
}

/// 整源路线分相求值中一段的结论（0045 第 2 步补充），按串行的先后排列，由调用方逐源裁决（见
/// collection.rs 的 `verdict`）。
pub(crate) enum Staged {
    /// 取表达式引用的列出错：串行在推断之前就报错。
    Unread,
    /// 第 `key` 个键（键序）在本段第一个转换失败的元素是溢出（`overflow`）或回退；之前的键在本段都通过。
    Unconverted { key: usize, overflow: bool },
    /// 列式求值的结果，按段内行序。
    Matched(SourceBits),
    /// 本段各键都通过转换，但整源回退 Python：有键推断回退（`types` 只到它之前），或列式求值判回退。
    Python,
    /// 出错，报错的文案与先后由串行重跑决定。
    Failed,
}

/// 按键序检查本段的转换，与串行按键序逐个推断、键内按行序转换的先后一致。`types` 是整源推断成功的
/// 前缀，比 `values` 短时下一个键推断回退：本段在它之前的键都通过时是 `Python`。各键都通过时返回 `None`。
pub(super) fn convert_segment(
    types: &[KeyType<'_>],
    values: &[Vec<Option<&Value>>],
) -> Option<Staged> {
    for (key, (ty, values)) in types.iter().zip(values).enumerate() {
        if let Some(overflow) = ty.unconverted(values) {
            return Some(Staged::Unconverted { key, overflow });
        }
    }
    (types.len() < values.len()).then_some(Staged::Python)
}

/// 整源路线分相求值的一段（0045 第 2 步）：`rows` 是源内存活行序列的一段，`types` 是整源按键序推断成功的
/// 前缀，`values` 是这一段上各键（[`dynamic_keys`] 的顺序）按行对齐的非 null 取值。与串行 [`evaluate_rows`]
/// 同序：先取引用的列，再按键序转换，最后求值。
pub(super) fn evaluate_segment(
    predicate: &Predicate,
    rows: &[DynamicRow<'_>],
    types: &[KeyType<'_>],
    values: &[Vec<Option<&Value>>],
) -> Staged {
    let Ok(columns) = source_columns(rows, &referenced_columns(predicate), false) else {
        return Staged::Unread;
    };
    let keys = dynamic_keys(predicate);
    if keys.len() != values.len() || types.len() > values.len() {
        return Staged::Failed;
    }
    if let Some(staged) = convert_segment(types, values) {
        return staged;
    }
    let bound: Vec<_> = types
        .iter()
        .zip(values)
        .map(|(ty, values)| (values.as_slice(), ty.shape()))
        .collect();
    let live = SourceBits::all_ones(rows.len());
    match evaluate_bound(predicate, &columns, &keys, &bound, &live) {
        Ok(Some(mask)) => Staged::Matched(mask),
        Ok(None) => Staged::Python,
        Err(_) => Staged::Failed,
    }
}

/// 比较项引用的 schema 列：整源路线只物化这些列。
fn referenced_columns(predicate: &Predicate) -> BTreeSet<usize> {
    let mut referenced = BTreeSet::new();
    for term in &predicate.terms {
        let operands = match term {
            Term::Compare { left, right, .. } => vec![left, right],
            Term::In { operand, .. } => vec![operand],
        };
        for op in operands {
            if let Operand::Column(i) = op {
                referenced.insert(*i);
            }
        }
    }
    referenced
}

/// 比较项引用的动态键，按键名排序：推断与绑定都按这个顺序。
pub(super) fn dynamic_keys(predicate: &Predicate) -> BTreeSet<&str> {
    let mut keys = BTreeSet::new();
    for term in &predicate.terms {
        match term {
            Term::Compare { left, right, .. } => {
                for operand in [left, right] {
                    if let Operand::Dynamic(key) = operand {
                        keys.insert(key.as_str());
                    }
                }
            }
            Term::In {
                operand: Operand::Dynamic(key),
                ..
            } => {
                keys.insert(key.as_str());
            }
            _ => {}
        }
    }
    keys
}

pub(super) fn source_columns<'a>(
    rows: &[DynamicRow<'a>],
    referenced: &BTreeSet<usize>,
    json: bool,
) -> Result<Vec<SourceColumn<'a>>> {
    let Some(first) = rows.first() else {
        return Ok(Vec::new());
    };
    let mut columns = Vec::with_capacity(first.columns.len());
    for i in 0..first.columns.len() {
        if !referenced.contains(&i) {
            columns.push(SourceColumn::Data(ColumnData::Bool(Vec::new())));
            continue;
        }
        // 仅取表达式引用的标量列，向量与整个 meta 对象仍借用原快照；字符串借用原文。数值与布尔按存活行
        // 一次收集，有效位只在出现 null 时建。
        macro_rules! gather {
            ($variant:ident) => {{
                let mut values = Vec::with_capacity(rows.len());
                for row in rows {
                    let ColumnData::$variant(column) = row.columns[i].values() else {
                        return Err(changed_type());
                    };
                    values.push(column[row.row]);
                }
                ColumnData::$variant(values)
            }};
        }
        let data = match first.columns[i].values() {
            ColumnData::VarChar(_) => {
                columns.push(SourceColumn::Text(texts(rows, i, false)?));
                continue;
            }
            ColumnData::Json(_) if json => {
                columns.push(SourceColumn::Text(texts(rows, i, true)?));
                continue;
            }
            // 列式内核对数组只看类型（报无对应内核）与有效位，不读元素，所以只给出行数对齐的空数组。
            ColumnData::Array(array) => {
                let mut types = array.empty_like();
                types.offsets = vec![0; rows.len() + 1];
                ColumnData::Array(types)
            }
            ColumnData::Int8(_) => gather!(Int8),
            ColumnData::Int16(_) => gather!(Int16),
            ColumnData::Int32(_) => gather!(Int32),
            ColumnData::Int64(_) => gather!(Int64),
            ColumnData::Float(_) => gather!(Float),
            ColumnData::Double(_) => gather!(Double),
            ColumnData::Bool(_) => gather!(Bool),
            _ => {
                return Err(EngineError::Storage(
                    "dynamic scalar binding contains a non-scalar column".into(),
                ));
            }
        };
        columns.push(SourceColumn::Data(match validity(rows, i) {
            Some(valid) => data.with_validity(&valid),
            None => data,
        }));
    }
    Ok(columns)
}

/// 各行第 `i` 列的字符串（`json` 时为 JSON 列的原文），借用原列。JSON 原文不是 UTF-8 时报错，只看有效行。
fn texts<'a>(rows: &[DynamicRow<'a>], i: usize, json: bool) -> Result<Texts<'a>> {
    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        let column = &row.columns[i];
        if column.is_null(row.row) {
            values.push("");
            continue;
        }
        values.push(match column.values() {
            ColumnData::VarChar(v) if !json => v[row.row].as_str(),
            ColumnData::Json(v) if json => std::str::from_utf8(&v[row.row])
                .map_err(|error| EngineError::Storage(error.to_string()))?,
            _ => return Err(changed_type()),
        });
    }
    Ok(Texts {
        values,
        validity: validity(rows, i).map(|valid| crate::data::Validity::from_bools(&valid)),
    })
}

/// 各行第 `i` 列的有效位；没有 null 时为 `None`，有时一次按行数分配。
fn validity(rows: &[DynamicRow<'_>], i: usize) -> Option<Vec<bool>> {
    let first = rows
        .iter()
        .position(|row| row.columns[i].is_null(row.row))?;
    let mut valid = Vec::with_capacity(rows.len());
    valid.resize(first, true);
    valid.extend(
        rows[first..]
            .iter()
            .map(|row| !row.columns[i].is_null(row.row)),
    );
    Some(valid)
}

fn changed_type() -> EngineError {
    EngineError::Storage("source column changed type across chunks".into())
}

fn overflow() -> EngineError {
    EngineError::invalid("Python int too large to convert to C long")
}

fn number_float(raw: &str) -> Result<f64> {
    // 合法 JSON 数字都能解析为 f64；double 列中的整数已由 infer 限制在 ±2^53 内。
    raw.parse::<f64>()
        .map_err(|_| EngineError::Storage(format!("invalid JSON number {raw}")))
}

fn is_float_text(raw: &str) -> bool {
    // json.loads 把带小数点或指数的数字读成 float，其余读成 int。
    raw.contains(['.', 'e', 'E'])
}

/// pyarrow `TypeInferrer` 对一组 JSON 取值的计数（arrow `python/inference.cc`）。
#[derive(Default)]
struct Inferrer<'a> {
    total: usize,
    nulls: usize,
    bools: usize,
    ints: usize,
    floats: usize,
    strings: usize,
    lists: usize,
    list: Option<Box<Inferrer<'a>>>,
    objects: usize,
    // 字段按首次出现顺序（Arrow 25）；index 只用于查找。
    fields: Vec<(&'a str, Inferrer<'a>)>,
    index: BTreeMap<&'a str, usize>,
}

/// 推断出的 Arrow 类型；嵌套只用于转换检查，不构造列。
enum Type<'a> {
    Null,
    Bool,
    Int,
    Float,
    String,
    List(Box<Type<'a>>),
    Object(Vec<(&'a str, Type<'a>)>),
}

enum Failure {
    Fallback,
    Overflow,
}

impl<'a> Inferrer<'a> {
    /// 返回是否继续访问同一序列的后续元素：pyarrow 遇到 bool、float、字符串即停止。
    fn visit(&mut self, value: &'a Value) -> bool {
        self.total += 1;
        match value {
            Value::Null => self.nulls += 1,
            Value::Bool(_) => {
                self.bools += 1;
                return false;
            }
            Value::Number(n) if is_float_text(n.as_str()) => {
                self.floats += 1;
                return false;
            }
            Value::Number(_) => self.ints += 1,
            Value::String(_) => {
                self.strings += 1;
                return false;
            }
            Value::Array(items) => {
                self.lists += 1;
                self.list.get_or_insert_default().visit_sequence(items);
            }
            Value::Object(map) => {
                // 3.x 写入 $meta 时 sort_keys=True，每行对象（含嵌套）的键都有序；本实现 MemTable
                // 保留客户端键序，所以逐行先排序。跨行的字段顺序仍是首次出现顺序。
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                for (key, item) in entries {
                    let i = *self.index.entry(key.as_str()).or_insert_with(|| {
                        self.fields.push((key.as_str(), Inferrer::default()));
                        self.fields.len() - 1
                    });
                    // 对象字段的子推断器不因 bool / float / 字符串停止访问。
                    self.fields[i].1.visit(item);
                }
                self.objects += 1;
            }
        }
        true
    }

    /// 返回是否访问完了全部元素（没有遇到使访问停止的值）。
    fn visit_sequence(&mut self, values: impl IntoIterator<Item = &'a Value>) -> bool {
        for value in values {
            if !self.visit(value) {
                return false;
            }
        }
        true
    }

    /// 把同一序列中紧随其后的一段的统计并进来：计数相加，对象字段按首次出现的顺序，只追加本段没有的字段。
    /// 嵌套列表的停止只在单个列表值之内，各段的子推断器可以直接相加；顶层的停止由 [`KeyScan`] 处理。
    fn absorb(&mut self, next: Inferrer<'a>) {
        self.total += next.total;
        self.nulls += next.nulls;
        self.bools += next.bools;
        self.ints += next.ints;
        self.floats += next.floats;
        self.strings += next.strings;
        self.lists += next.lists;
        self.objects += next.objects;
        if let Some(list) = next.list {
            match &mut self.list {
                Some(mine) => mine.absorb(*list),
                None => self.list = Some(list),
            }
        }
        for (key, field) in next.fields {
            match self.index.get(key) {
                Some(&i) => self.fields[i].1.absorb(field),
                None => {
                    self.index.insert(key, self.fields.len());
                    self.fields.push((key, field));
                }
            }
        }
    }

    /// 校验混排并定类型；列表或对象与其他非 null 值混排时 pyarrow 报 ArrowInvalid。
    /// `SORTED` 是 Arrow 15 的字段顺序（按键名排序），只用于核对 0033 登记的版本差异。
    fn resolve<const SORTED: bool>(self) -> Option<Type<'a>> {
        if self.lists > 0 {
            if self.lists + self.nulls != self.total {
                return None;
            }
            let item = self
                .list
                .map_or(Some(Type::Null), |list| list.resolve::<SORTED>())?;
            return Some(Type::List(Box::new(item)));
        }
        if self.objects > 0 {
            if self.objects + self.nulls != self.total {
                return None;
            }
            let mut fields = self.fields;
            if SORTED {
                fields.sort_unstable_by(|a, b| a.0.cmp(b.0));
            }
            let fields = fields
                .into_iter()
                .map(|(key, field)| Some((key, field.resolve::<SORTED>()?)))
                .collect::<Option<_>>()?;
            return Some(Type::Object(fields));
        }
        Some(if self.floats > 0 {
            Type::Float
        } else if self.ints > 0 {
            Type::Int
        } else if self.bools > 0 {
            Type::Bool
        } else if self.strings > 0 {
            Type::String
        } else {
            Type::Null
        })
    }
}

impl Type<'_> {
    fn shape(&self) -> Shape {
        match self {
            Type::Null => Shape::Null,
            Type::Bool => Shape::Bool,
            Type::Int => Shape::Int,
            Type::Float => Shape::Float,
            Type::String => Shape::String,
            Type::List(_) | Type::Object(_) => Shape::Complex,
        }
    }

    /// pyarrow 逐元素转换的成败；第一个失败的元素决定回退还是 OverflowError。
    fn convert(&self, value: &Value) -> std::result::Result<(), Failure> {
        let ok = match (self, value) {
            (_, Value::Null) | (Type::Bool, Value::Bool(_)) | (Type::String, Value::String(_)) => {
                true
            }
            (Type::Int, Value::Number(n)) if !is_float_text(n.as_str()) => {
                n.as_str().parse::<i64>().map_err(|_| Failure::Overflow)?;
                true
            }
            // double 接受 bool；整数先转 int64 再检查 ±2^53，两种失败都是 ArrowInvalid（回退）。
            (Type::Float, Value::Bool(_)) => true,
            (Type::Float, Value::Number(n)) => {
                is_float_text(n.as_str())
                    || n.as_str().parse::<i64>().is_ok_and(|i| {
                        (-9_007_199_254_740_992..=9_007_199_254_740_992).contains(&i)
                    })
            }
            (Type::List(item), Value::Array(items)) => {
                for value in items {
                    item.convert(value)?;
                }
                true
            }
            // 按类型的字段顺序逐个取键，缺键为 null，与该行对象自身的键序无关。
            (Type::Object(fields), Value::Object(map)) => {
                for (key, field) in fields {
                    field.convert(map.get(*key).unwrap_or(&Value::Null))?;
                }
                true
            }
            _ => false,
        };
        if ok { Ok(()) } else { Err(Failure::Fallback) }
    }
}

/// 复刻 hybrid 物化动态键时的 `pa.array(values)`：先推断类型，再按行逐个转换。`None` 表示
/// ArrowInvalid / ArrowTypeError，整条表达式在本数据源回退 Python；超出 int64 的整数转 int64
/// 时的 OverflowError 不在回退清单内，向上传递。规则与实测见 0033。`values` 按行对齐，`None`（缺键或
/// 非存活行）不参与推断。
pub(super) fn infer(values: &[Option<&Value>]) -> Result<Option<Shape>> {
    infer_with::<false>(values)
}

fn infer_with<const SORTED: bool>(values: &[Option<&Value>]) -> Result<Option<Shape>> {
    let mut inferrer = Inferrer::default();
    inferrer.visit_sequence(values.iter().flatten().copied());
    let Some(ty) = inferrer.resolve::<SORTED>() else {
        return Ok(None);
    };
    for value in values.iter().flatten() {
        match ty.convert(value) {
            Ok(()) => {}
            Err(Failure::Fallback) => return Ok(None),
            Err(Failure::Overflow) => return Err(overflow()),
        }
    }
    Ok(Some(ty.shape()))
}

/// 一个动态键在存活行序列一段上的推断统计（0045 第 2 步）：各段并行统计，按段序用 [`Self::then`] 合并，
/// 与对整个源顺序推断相同。
pub(crate) struct KeyScan<'a> {
    inferrer: Inferrer<'a>,
    /// 本段在顶层遇到了 bool、float 或字符串：pyarrow 在这里停止访问，后面的值（含后续各段）都不计入。
    stopped: bool,
}

impl<'a> KeyScan<'a> {
    /// `values` 按行对齐，`None` 是 null、缺键或没有 meta，与 [`infer`] 的输入一样不参与推断。
    pub(crate) fn scan(values: &[Option<&'a Value>]) -> Self {
        let mut inferrer = Inferrer::default();
        let stopped = !inferrer.visit_sequence(values.iter().flatten().copied());
        Self { inferrer, stopped }
    }

    /// 合并紧随其后的一段；本段已停止时后面的段整段丢弃。
    pub(crate) fn then(mut self, next: Self) -> Self {
        if !self.stopped {
            self.inferrer.absorb(next.inferrer);
            self.stopped = next.stopped;
        }
        self
    }

    /// 混排校验并定类型；`None` 即 [`infer`] 的回退。
    pub(crate) fn resolve(self) -> Option<KeyType<'a>> {
        let ty = self.inferrer.resolve::<false>()?;
        Some(KeyType {
            shape: ty.shape(),
            ty,
        })
    }
}

/// 整源推断出的类型，逐段做转换检查与物化。
pub(crate) struct KeyType<'a> {
    ty: Type<'a>,
    shape: Shape,
}

impl KeyType<'_> {
    /// 这一段按行序第一个不能按类型转换的取值：`Some(true)` 溢出、`Some(false)` 回退，都能转换时 `None`。
    pub(super) fn unconverted(&self, values: &[Option<&Value>]) -> Option<bool> {
        values
            .iter()
            .flatten()
            .find_map(|v| self.ty.convert(v).err())
            .map(|failure| matches!(failure, Failure::Overflow))
    }

    pub(super) fn shape(&self) -> Shape {
        self.shape
    }
}

/// 与 `Map::get` 相同（键唯一）。键少时按序比较：长度不同的键不读内容，也省掉哈希与索引表的访存。
/// 逐行查百万个分散的小对象时访存是主要开销：两个键的对象、1M 行，服务器上整条动态键比较约快 30–40%。
/// 热缓存下同长键且命中在末尾时线性比较反而更慢（4 个键约 17 ns 对 `get` 约 9 ns），上限取得保守。
pub(super) fn get_key<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    if map.len() <= 4 {
        map.iter()
            .find(|(name, _)| name.as_str() == key)
            .map(|(_, value)| value)
    } else {
        map.get(key)
    }
}

/// 一个键在各行上的非 null 取值（null、缺键或没有 meta 为 `None`），按行对齐，与整源路线逐行查 meta 相同。
pub(crate) fn key_values<'a>(
    meta: &[Option<&'a Map<String, Value>>],
    key: &str,
) -> Vec<Option<&'a Value>> {
    (0..meta.len()).map(|row| meta_at(meta, key, row)).collect()
}

fn meta_at<'a>(
    meta: &[Option<&'a Map<String, Value>>],
    key: &str,
    row: usize,
) -> Option<&'a Value> {
    // 有 meta 列时长度由写入/恢复校验保证；没有列与缺少键均沿用参照的 null 语义。
    meta[row]
        .and_then(|row| get_key(row, key))
        .filter(|v| !v.is_null())
}

struct Columns<'a> {
    base: &'a [SourceColumn<'a>],
    extra: Vec<SourceColumn<'a>>,
}
impl ColumnSet for Columns<'_> {
    fn column(&self, i: usize) -> ColumnRef<'_> {
        if i < self.base.len() {
            self.base[i].get()
        } else {
            self.extra[i - self.base.len()].get()
        }
    }
}
struct Bound<'s, 'v> {
    values: &'s [Option<&'v Value>],
    shape: Shape,
    /// 物化后的列在 [`Columns`] 中的下标与有效位。
    column: Option<(usize, SourceBits)>,
}

/// 存活行上这个键的非 null 取值，按行对齐；推断与物化共用，每个键只逐行查一遍 meta。
fn live_values<'a>(
    meta: &[Option<&'a Map<String, Value>>],
    key: &str,
    live: &SourceBits,
) -> Vec<Option<&'a Value>> {
    (0..live.len)
        .map(|row| live.get(row).then(|| meta_at(meta, key, row)).flatten())
        .collect()
}

#[cfg(test)]
pub(super) fn materialize<'v>(
    meta: &[Option<&'v Map<String, Value>>],
    key: &str,
    shape: Shape,
    live: &SourceBits,
) -> Result<(SourceColumn<'v>, SourceBits)> {
    materialize_values(&live_values(meta, key, live), shape)
}

/// 按推断出的形状把按行对齐的取值（`None` 为 null、缺键或非存活行）物化成列。
pub(super) fn materialize_values<'v>(
    values: &[Option<&'v Value>],
    shape: Shape,
) -> Result<(SourceColumn<'v>, SourceBits)> {
    let valid = SourceBits::from_live(&values.iter().map(Option::is_some).collect::<Vec<_>>());
    let column = match shape {
        // 字符串借用 meta 里的原值，不逐行复制。
        Shape::String => {
            return Ok((
                SourceColumn::Text(Texts {
                    values: values
                        .iter()
                        .map(|v| v.and_then(|v| v.as_str()).unwrap_or(""))
                        .collect(),
                    validity: None,
                }),
                valid,
            ));
        }
        // 逐行转换可能失败，`collect::<Result<_>>` 不知道长度会倍增扩容，先按行数分配。
        Shape::Int => {
            let mut column = Vec::with_capacity(values.len());
            for v in values {
                column.push(match v {
                    Some(Value::Number(n)) => n.as_str().parse().map_err(|_| overflow())?,
                    _ => 0,
                });
            }
            ColumnData::Int64(column)
        }
        Shape::Float => {
            let mut column = Vec::with_capacity(values.len());
            for v in values {
                column.push(match v {
                    Some(Value::Number(n)) => number_float(n.as_str())?,
                    // pyarrow 把 double 列中的 bool 转成 1.0 / 0.0。
                    Some(Value::Bool(b)) => f64::from(u8::from(*b)),
                    _ => 0.0,
                });
            }
            ColumnData::Double(column)
        }
        Shape::Bool => ColumnData::Bool(
            values
                .iter()
                .map(|v| v.and_then(|v| v.as_bool()).unwrap_or(false))
                .collect(),
        ),
        Shape::Null | Shape::Complex => ColumnData::Bool(vec![false; values.len()]),
    };
    Ok((SourceColumn::Data(column), valid))
}

/// `rows` 是源内各行（`live` 全真、与它按行对齐），回退 Python 时在原行上求值。
fn evaluate(
    predicate: &Predicate,
    rows: &[DynamicRow<'_>],
    columns: &[SourceColumn<'_>],
    meta: &[Option<&Map<String, Value>>],
    live: &SourceBits,
) -> Result<SourceBits> {
    if !live.any_live() {
        return Ok(live.clone());
    }
    let keys = dynamic_keys(predicate);
    let mut inferred = Vec::with_capacity(keys.len());
    for key in &keys {
        let values = live_values(meta, key, live);
        let Some(shape) = infer(&values)? else {
            return evaluate_python(predicate, rows);
        };
        inferred.push((values, shape));
    }
    let bound: Vec<_> = inferred
        .iter()
        .map(|(values, shape)| (values.as_slice(), *shape))
        .collect();
    match evaluate_bound(predicate, columns, &keys, &bound, live)? {
        Some(out) => Ok(out),
        None => evaluate_python(predicate, rows),
    }
}

/// 各键已按 `keys` 的顺序推断出形状（按行对齐的取值、形状）后逐项求值；`Ok(None)` 表示这个源整体回退
/// Python。键在某项第一次用到、且该项的形状与字面量检查通过之后才物化：推断与转换都已通过，物化不会
/// 失败，推迟它不改变任何报错的先后，只省掉判回退之前的物化。
fn evaluate_bound<'a>(
    predicate: &Predicate,
    columns: &'a [SourceColumn<'a>],
    keys: &BTreeSet<&str>,
    bound: &[(&'a [Option<&'a Value>], Shape)],
    live: &SourceBits,
) -> Result<Option<SourceBits>> {
    let mut view = Columns {
        base: columns,
        extra: Vec::new(),
    };
    let mut bindings: BTreeMap<&str, Bound<'_, '_>> = keys
        .iter()
        .zip(bound)
        .map(|(key, &(values, shape))| {
            (
                *key,
                Bound {
                    values,
                    shape,
                    column: None,
                },
            )
        })
        .collect();
    let names = predicate
        .field_names
        .as_deref()
        .ok_or_else(|| EngineError::invalid("dynamic filter has no field bindings"))?;
    let collision = |operand: &Operand| {
        let name = match operand {
            Operand::Column(i) => Cow::Borrowed(names[*i].as_str()),
            Operand::Dynamic(key) => Cow::Owned(format!("__meta__{key}")),
            _ => return false,
        };
        names.iter().any(|n| n == name.as_ref())
            && keys.iter().any(|key| name == format!("__meta__{key}"))
    };
    let mut out = live.clone();
    for term in &predicate.terms {
        let (operands, dynamic, literals): (Vec<&Operand>, Option<&str>, Vec<&Literal>) = match term
        {
            Term::Compare { left, right, .. } => {
                let dynamic = [left, right].iter().find_map(|op| {
                    if let Operand::Dynamic(key) = op {
                        Some(key.as_str())
                    } else {
                        None
                    }
                });
                let literals = [left, right]
                    .iter()
                    .filter_map(|op| {
                        if let Operand::Literal(l) = op {
                            Some(l)
                        } else {
                            None
                        }
                    })
                    .collect();
                (vec![left, right], dynamic, literals)
            }
            Term::In { operand, values } => (
                vec![operand],
                if let Operand::Dynamic(key) = operand {
                    Some(key.as_str())
                } else {
                    None
                },
                values.iter().collect(),
            ),
        };
        // Arrow 先访问左操作数，再访问右操作数；同名合成列失败不能掩盖更早的整数溢出。
        for operand in operands {
            if collision(operand) {
                return Ok(None);
            }
            validate_literal(operand)?;
        }
        for literal in &literals {
            validate_literal(&Operand::Literal((*literal).clone()))?;
        }
        let shape = dynamic.and_then(|key| bindings.get(key)).map(|b| b.shape);
        let converted = if let Term::In { values, .. } = term {
            if values.iter().any(|v| matches!(v, Literal::Float(_))) && values.iter().any(|v| matches!(v, Literal::Int(text) if text.parse::<i64>().is_ok_and(|i| !(-9_007_199_254_740_992..=9_007_199_254_740_992).contains(&i)))) {
                return Ok(None);
            }
            if let Some(shape) = shape {
                match members(shape, values) {
                    Some(values) => Some(values),
                    None => return Ok(None),
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some(shape) = shape {
            if matches!(term, Term::In { values, .. } if values.is_empty()) {
                out = SourceBits::new(live.len);
                continue;
            }
            if shape == Shape::Null {
                out = SourceBits::new(live.len);
                continue;
            }
            let compatible = converted.is_some()
                || literals.iter().all(|literal| {
                    matches!(
                        (shape, literal),
                        (
                            Shape::Int | Shape::Float,
                            Literal::Int(_) | Literal::Float(_)
                        ) | (Shape::Bool, Literal::Bool(_))
                            | (Shape::String, Literal::String(_))
                    )
                });
            if !compatible {
                return Ok(None);
            }
        }
        let mut bind = |operand: &Operand| -> Result<Operand> {
            match operand {
                Operand::Dynamic(key) => {
                    let b = bindings
                        .get_mut(key.as_str())
                        .ok_or_else(|| EngineError::invalid("dynamic filter binding is missing"))?;
                    let index = match &b.column {
                        Some((index, _)) => *index,
                        None => {
                            let (column, valid) = materialize_values(b.values, b.shape)?;
                            let index = columns.len() + view.extra.len();
                            view.extra.push(column);
                            b.column = Some((index, valid));
                            index
                        }
                    };
                    Ok(Operand::Column(index))
                }
                other => Ok(other.clone()),
            }
        };
        let term = match term {
            Term::Compare { op, left, right } => Term::Compare {
                op: *op,
                left: bind(left)?,
                right: bind(right)?,
            },
            Term::In { operand, values } => Term::In {
                operand: bind(operand)?,
                values: converted.unwrap_or_else(|| values.clone()),
            },
        };
        let active = dynamic
            .and_then(|key| bindings.get(key))
            .and_then(|b| b.column.as_ref())
            .map_or(live, |(_, valid)| valid);
        let one = Predicate {
            terms: vec![term],
            pk_in: None,
            s1_error_free: false,
            field_names: None,
            tree: None,
        };
        let matching = match one.evaluate_columns(&view, active) {
            Ok(mask) => mask,
            // 字面量已验证，支持列类型已绑定；此边界的 InvalidArgument 仅来自 Arrow 安全数值转换。
            Err(EngineError::InvalidArgument(_)) => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        out.intersect_matching(live, |row| matching.get(row));
    }
    Ok(Some(out))
}

fn int_string(raw: &str) -> Option<i64> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16).ok().map(|v| v as i64);
    }
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| raw.parse().ok())
        .flatten()
}

fn float_string(raw: &str) -> Option<f64> {
    let lower = raw.to_ascii_lowercase();
    let value = lower.strip_prefix(['+', '-']).unwrap_or(&lower);
    if let Some(payload) = value.strip_prefix("nan(").and_then(|s| s.strip_suffix(')'))
        && payload
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Some(f64::NAN);
    }
    raw.parse().ok()
}

// is_in 先把整个 value_set 安全转成列类型；不支持的类型配对才选择参照的 Python 路径。
pub(super) fn members(shape: Shape, values: &[Literal]) -> Option<Vec<Literal>> {
    if values.is_empty() {
        return Some(values.to_vec());
    }
    if shape == Shape::Null {
        return (!values.iter().any(|v| matches!(v, Literal::String(_)))).then(|| values.to_vec());
    }
    values
        .iter()
        .map(|value| match (shape, value) {
            (Shape::Int, Literal::Bool(b)) => Some(Literal::Int(if *b { "1" } else { "0" }.into())),
            (Shape::Int, Literal::String(s)) => int_string(s).map(|i| Literal::Int(i.to_string())),
            // Arrow 的 is_in 把 timestamp 的 value_set 转成 int64 微秒后与整数列比较。
            (Shape::Int, Literal::Timestamp(v)) => Some(Literal::Int(v.to_string())),
            (Shape::Float, Literal::Bool(b)) => Some(Literal::Float(if *b { 1.0 } else { 0.0 })),
            (Shape::Float, Literal::String(s)) => float_string(s).map(Literal::Float),
            (Shape::Bool, Literal::Int(s)) => Some(Literal::Bool(int_cmp(s, "0").is_ne())),
            (Shape::Bool, Literal::Float(f)) => Some(Literal::Bool(*f != 0.0)),
            (Shape::Bool, Literal::String(s)) => match s.to_ascii_lowercase().as_str() {
                "true" | "1" => Some(Literal::Bool(true)),
                "false" | "0" => Some(Literal::Bool(false)),
                _ => None,
            },
            (Shape::Int | Shape::Float, Literal::Int(_) | Literal::Float(_))
            | (Shape::Bool, Literal::Bool(_))
            | (Shape::String, Literal::String(_)) => Some(value.clone()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    /// 当前线程上整源路线回退 Python 的次数：测试据此区分「串行回退后成功」与「列式路线直接成功」。
    pub(crate) static PYTHON_FALLBACKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn count_python_fallback() {
    PYTHON_FALLBACKS.with(|n| n.set(n.get() + 1));
}

fn evaluate_python(predicate: &Predicate, rows: &[DynamicRow<'_>]) -> Result<SourceBits> {
    #[cfg(test)]
    count_python_fallback();
    super::python::evaluate_terms(&predicate.terms, rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{CollectionSchema, DataType, FieldSchema};

    #[test]
    fn small_map_lookup_matches_map_get() {
        // 同长不同内容、前缀、多字节字符、空键；对象大小跨过线性比较的上限。
        let names = [
            "", "k", "s", "kk", "ks", "sk", "键", "鍵", "k键", "abcdefgh", "abcdefgi",
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        for _ in 0..20_000 {
            let mut map = Map::new();
            for _ in 0..next(13) {
                let name = names[next(names.len())];
                map.insert(name.to_owned(), Value::from(next(100)));
            }
            let key = names[next(names.len())];
            assert_eq!(get_key(&map, key), map.get(key), "{map:?} {key:?}");
        }
    }

    /// 0033：hybrid 物化动态键时 `pa.array` 的推断与转换。输入保留客户端原始键序（MemTable 的情形），
    /// 期望来自真实 3.x 在 Arrow 25 下的结果；Arrow 15 只在对象字段顺序不同时结果不同。
    #[test]
    fn dynamic_inference_matches_reference_arrow_conversion() {
        let fixture: Value = crate::json_text::value_str(include_str!(
            "../../tests/fixtures/filter_dynamic_infer.json"
        ))
        .unwrap();
        let outcome = |got: Result<Option<Shape>>, values: &[Value]| -> Value {
            match got {
                Err(error) => serde_json::json!({"kind":"error","message":error.to_string()}),
                Ok(None) => serde_json::json!({"kind":"fallback"}),
                Ok(Some(shape)) => {
                    let name = match shape {
                        Shape::Null => "null",
                        Shape::Bool => "bool",
                        Shape::Int => "int",
                        Shape::Float => "float",
                        Shape::String => "string",
                        Shape::Complex => return serde_json::json!({"kind":"ok","shape":"complex"}),
                    };
                    let rows: Vec<Map<String, Value>> = values
                        .iter()
                        .map(|v| [("x".to_owned(), v.clone())].into_iter().collect())
                        .collect();
                    let meta: Vec<_> = rows.iter().map(Some).collect();
                    let live = SourceBits::from_live(&vec![true; values.len()]);
                    let (column, valid) = materialize(&meta, "x", shape, &live).unwrap();
                    let cells: Vec<Value> = (0..values.len())
                        .map(|row| {
                            if !valid.get(row) {
                                return Value::Null;
                            }
                            match &column {
                                SourceColumn::Data(ColumnData::Bool(v)) => Value::Bool(v[row]),
                                SourceColumn::Data(ColumnData::Int64(v)) => Value::from(v[row]),
                                // 浮点按位比较，-0.0 与 0.0 不同。
                                SourceColumn::Data(ColumnData::Double(v)) => {
                                    Value::from(v[row].to_bits())
                                }
                                SourceColumn::Text(texts) => Value::from(texts.values[row]),
                                SourceColumn::Data(other) => panic!("unexpected column {other:?}"),
                            }
                        })
                        .collect();
                    serde_json::json!({"kind":"ok","shape":name,"values":cells})
                }
            }
        };
        // 期望里的浮点值也换成位模式再比较。
        let normalize = |mut expected: Value| {
            if expected["shape"] == "float" {
                for cell in expected["values"].as_array_mut().unwrap() {
                    if let Value::Number(n) = cell {
                        *cell = Value::from(n.as_str().parse::<f64>().unwrap().to_bits());
                    }
                }
            }
            expected
        };
        let mut failures = Vec::new();
        let mut arrow15_cases = 0;
        let cases = fixture["cases"].as_array().unwrap();
        for (index, case) in cases.iter().enumerate() {
            let values = case["values"].as_array().unwrap();
            let refs: Vec<Option<&Value>> = values.iter().map(Some).collect();
            let arrow25 = normalize(case["arrow25"].clone());
            let got = outcome(infer(&refs), values);
            if got != arrow25 {
                failures.push(format!(
                    "case {index}: {values:?}: expected {arrow25}, got {got}"
                ));
            }
            // 登记的版本差异：只把字段顺序换成按键名排序，就必须得到 Arrow 15 的实测结果。
            let arrow15 = case.get("arrow15").cloned().map(normalize);
            arrow15_cases += usize::from(arrow15.is_some());
            let sorted = outcome(infer_with::<true>(&refs), values);
            if sorted != arrow15.unwrap_or(arrow25) {
                failures.push(format!(
                    "case {index}: {values:?}: Arrow 15 order gives {sorted}"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "{} divergences:\n{}",
            failures.len(),
            failures.join("\n")
        );
        assert_eq!(cases.len(), 7280);
        assert_eq!(
            arrow15_cases, 4,
            "Arrow 15 differs only in the registered field-order cases"
        );
    }

    /// 推断统计的完整内容（计数、嵌套、对象字段顺序），用于比较分段合并与顺序推断。
    fn describe(inferrer: &Inferrer<'_>) -> String {
        let list = inferrer.list.as_ref().map(|list| describe(list));
        let fields: Vec<String> = inferrer
            .fields
            .iter()
            .map(|(key, field)| format!("{key}:{}", describe(field)))
            .collect();
        format!(
            "t{} n{} b{} i{} f{} s{} l{} o{} [{list:?}] {{{}}}",
            inferrer.total,
            inferrer.nulls,
            inferrer.bools,
            inferrer.ints,
            inferrer.floats,
            inferrer.strings,
            inferrer.lists,
            inferrer.objects,
            fields.join(",")
        )
    }

    fn step(state: &mut u64, n: u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state % n
    }

    fn random_value(state: &mut u64, depth: u32) -> Value {
        match step(state, if depth == 0 { 7 } else { 9 }) {
            0 => Value::Null,
            1 => Value::Bool(step(state, 2) == 0),
            2 => serde_json::json!(
                [0_i64, 1, -7, 9_223_372_036_854_775_807][step(state, 4) as usize]
            ),
            3 => serde_json::json!(9_223_372_036_854_775_808_u64),
            4 => serde_json::json!([1.5_f64, 0.0, -2.0][step(state, 3) as usize]),
            5 => serde_json::json!(9_007_199_254_740_993_i64),
            6 => Value::String(["a", "", "1"][step(state, 3) as usize].into()),
            7 => Value::Array(
                (0..step(state, 4))
                    .map(|_| random_value(state, depth - 1))
                    .collect(),
            ),
            _ => {
                let mut map = Map::new();
                for key in ["c", "a", "b"] {
                    if step(state, 2) == 0 {
                        map.insert(key.into(), random_value(state, depth - 1));
                    }
                }
                Value::Object(map)
            }
        }
    }

    /// 0045 第 2 步：存活行序列切成若干段各自统计，按段序合并后与整个序列顺序推断相同，包括顶层遇到
    /// bool / float / 字符串后停止（停止所在段之后的段整段丢弃）、对象字段的首次出现顺序、嵌套列表；
    /// 类型与逐段转换检查的结论也与 [`infer`] 相同。
    #[test]
    fn segmented_inference_matches_sequential() {
        let fixture: Value = crate::json_text::value_str(include_str!(
            "../../tests/fixtures/filter_dynamic_infer.json"
        ))
        .unwrap();
        let mut sequences: Vec<Vec<Value>> = fixture["cases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|case| case["values"].as_array().unwrap().clone())
            .collect();
        let mut state = 0x5851_f42d_4c95_7f2d_u64;
        for _ in 0..20_000 {
            let n = step(&mut state, 9) as usize;
            sequences.push((0..n).map(|_| random_value(&mut state, 2)).collect());
        }
        let mut next = |n: usize| step(&mut state, n as u64) as usize;
        let mut stops_after_first = 0;
        for values in &sequences {
            // 缺键行（None）夹在中间，与整源路线一样不参与推断。
            let rows: Vec<Option<&Value>> = values
                .iter()
                .flat_map(|v| {
                    if next(4) == 0 {
                        vec![None, Some(v)]
                    } else {
                        vec![Some(v)]
                    }
                })
                .collect();
            let mut cuts: Vec<usize> = (0..next(4)).map(|_| next(rows.len() + 1)).collect();
            cuts.push(0);
            cuts.push(rows.len());
            cuts.sort_unstable();
            let segments: Vec<&[Option<&Value>]> =
                cuts.windows(2).map(|w| &rows[w[0]..w[1]]).collect();
            let mut sequential = Inferrer::default();
            sequential.visit_sequence(rows.iter().flatten().copied());
            let merged = segments
                .iter()
                .map(|segment| KeyScan::scan(segment))
                .reduce(KeyScan::then)
                .unwrap();
            assert_eq!(
                describe(&merged.inferrer),
                describe(&sequential),
                "{values:?} cut at {cuts:?}"
            );
            stops_after_first += usize::from(
                segments.len() > 1 && !KeyScan::scan(segments[0]).stopped && merged.stopped,
            );
            // 分段的结论与整源顺序推断逐一对应：推断回退、按段序第一个未通过的段（回退或溢出）、成功。
            let expected = match infer(&rows) {
                Ok(Some(shape)) => Ok(Some(shape)),
                Ok(None) => Ok(None),
                Err(_) => Err(()),
            };
            let staged = match merged.resolve() {
                None => Ok(None),
                Some(ty) => match segments.iter().find_map(|segment| ty.unconverted(segment)) {
                    Some(true) => Err(()),
                    Some(false) => Ok(None),
                    None => Ok(Some(ty.shape())),
                },
            };
            assert_eq!(staged, expected, "{values:?} cut at {cuts:?}");
        }
        // 停止出现在第一段之后的情形要足够多，合并时的丢弃才被检验到。
        assert!(stops_after_first > 2_000, "{stops_after_first}");
    }

    #[test]
    fn dynamic_binding_uses_original_live_rows_and_does_not_change_old_masks() {
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![FieldSchema {
                is_primary: true,
                ..FieldSchema::new("id", DataType::Int64)
            }],
            enable_dynamic_field: true,
            properties: vec![],
        };
        let columns = vec![ColumnData::Int64(vec![0, 1, 2])];
        let meta = vec![
            serde_json::json!({"x":9223372036854775808_u64}),
            serde_json::json!({"x":1}),
            serde_json::json!({"x":null}),
        ];
        let meta: Vec<_> = meta
            .into_iter()
            .map(|v| v.as_object().unwrap().clone())
            .collect();
        let live = SourceBits::from_live(&[false, true, true]);
        let predicate = Predicate::compile("x in [1]", &schema).unwrap();
        let got = predicate
            .evaluate_with_meta(&columns, Some(&meta), &live)
            .unwrap();
        assert_eq!(got.live_rows().collect::<Vec<_>>(), vec![1]);
        assert_eq!(live.live_rows().collect::<Vec<_>>(), vec![1, 2]);
        assert!(
            predicate
                .evaluate_with_meta(&columns, None, &live)
                .unwrap()
                .live_rows()
                .next()
                .is_none()
        );
        assert!(
            Predicate::compile("x == 9223372036854775808", &schema)
                .unwrap()
                .evaluate_with_meta(&columns, Some(&meta), &SourceBits::new(3))
                .unwrap()
                .live_rows()
                .next()
                .is_none()
        );
    }

    #[test]
    fn dynamic_batches_match_reference_masks_and_errors() {
        let fixture: Value =
            crate::json_text::value_str(include_str!("../../tests/fixtures/filter_dynamic.json"))
                .unwrap();
        let mut failures = Vec::new();
        for (index, case) in fixture["cases"].as_array().unwrap().iter().enumerate() {
            let collision = case["collision"].as_bool().unwrap();
            let mut schema = CollectionSchema {
                functions: Vec::new(),
                fields: vec![
                    FieldSchema {
                        is_primary: true,
                        ..FieldSchema::new("id", DataType::Int64)
                    },
                    FieldSchema::new("age", DataType::Int64),
                    FieldSchema {
                        dim: Some(2),
                        ..FieldSchema::new("vector", DataType::FloatVector)
                    },
                ],
                enable_dynamic_field: case["dynamic"].as_bool().unwrap(),
                properties: vec![],
            };
            let mut columns = vec![
                ColumnData::Int64(vec![0, 1, 2]),
                ColumnData::Int64(vec![9_007_199_254_740_993, 1, 1]),
                ColumnData::FloatVector {
                    dim: 2,
                    values: vec![0.0; 6].into(),
                },
            ];
            if collision {
                schema
                    .fields
                    .push(FieldSchema::new("__meta__x", DataType::VarChar));
                columns.push(ColumnData::VarChar(vec!["sentinel".into(); 3]));
            }
            let key = case["key"].as_str().unwrap_or("x");
            let meta: Vec<Map<String, Value>> = case["values"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, value)| {
                    let mut row: Map<String, Value> =
                        [(key.into(), value.clone())].into_iter().collect();
                    if let Some(extra) = case["extra"].as_object() {
                        for (key, values) in extra {
                            row.insert(key.clone(), values[i].clone());
                        }
                    }
                    row
                })
                .collect();
            let live = SourceBits::from_live(&[true, true, true]);
            let expr = case["expr"].as_str().unwrap();
            let got = Predicate::compile(expr, &schema)
                .and_then(|p| p.evaluate_with_meta(&columns, Some(&meta), &live));
            let actual = match got {
                Ok(mask) => {
                    serde_json::json!({"mask":(0..3).map(|row|mask.get(row)).collect::<Vec<_>>()})
                }
                Err(error) => serde_json::json!({"error":error.to_string()}),
            };
            if actual.get("mask") != case.get("mask") || actual.get("error") != case.get("error") {
                failures.push(format!(
                    "case {index}: {expr}, values={}, expected={}/{}, got={actual}",
                    case["values"], case["mask"], case["error"]
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "{} divergences:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}
