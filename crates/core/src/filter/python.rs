//! Python 路线与 hybrid 回退共用的值规则；不嵌入解释器。

use super::dynamic::DynamicRow;
use super::eval::{Comparison, Operand, Term};
use super::parser::{Kind, Literal};
use super::python_json::{self as json, Document, JsonNode, Leaf, PathStep, decode};
use super::python_num::{
    self as num, Budget, FILTER_CODE_POINT_BYTES, FILTER_LIST_ELEMENT_BYTES, IntRef, Integer,
    Limits,
};
use super::tree::Tree;
use crate::data::ColumnData;
use crate::error::{EngineError, Result};
use crate::storage::visibility::SourceBits;
use serde_json::Value as Json;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(super) struct LikePattern {
    python: Vec<Token>,
    arrow: Vec<Token>,
}
#[derive(Debug, Clone, Copy)]
pub(super) enum Token {
    Many,
    One,
    Char(u32),
}
impl LikePattern {
    pub(super) fn new(pattern: &str) -> Self {
        let python = pattern
            .chars()
            .map(|ch| match ch {
                '%' => Token::Many,
                '_' => Token::One,
                _ => Token::Char(u32::from(ch)),
            })
            .collect();
        let mut arrow = Vec::new();
        let mut chars = pattern.chars();
        while let Some(ch) = chars.next() {
            arrow.push(match ch {
                '\\' => {
                    let Some(ch) = chars.next() else {
                        break;
                    };
                    Token::Char(u32::from(ch))
                }
                '%' => Token::Many,
                '_' => Token::One,
                _ => Token::Char(u32::from(ch)),
            });
        }
        Self { python, arrow }
    }
    /// `reachable` 与 `next` 是可达性计算的缓冲，由调用方跨行复用。
    pub(super) fn matches(
        &self,
        text: &[u32],
        python: bool,
        (reachable, next): (&mut Vec<bool>, &mut Vec<bool>),
    ) -> bool {
        let tokens = if python { &self.python } else { &self.arrow };
        let reachable = reach(tokens, text, reachable, next);
        reachable[text.len()] || (python && text.last() == Some(&10) && reachable[text.len() - 1])
    }

    /// 列式路线（Arrow 记号）的匹配器：不含 `_` 的模式按字面段在 UTF-8 上直接查找，其余复用缓冲做逐码点
    /// 的可达性计算。Python 记号的结尾换行特例不在这里。
    pub(super) fn arrow_matcher(&self) -> ArrowLike {
        let general = || ArrowLike::General {
            tokens: self.arrow.clone(),
            text: Vec::new(),
            reachable: Vec::new(),
            next: Vec::new(),
        };
        if self.arrow.iter().any(|token| matches!(token, Token::One)) {
            return general();
        }
        // `%` 把模式切成字面段；相邻的 `%` 得到空段，与单个 `%` 等价。
        let mut first = String::new();
        let mut rest: Vec<String> = Vec::new();
        for token in &self.arrow {
            match token {
                Token::Many => rest.push(String::new()),
                Token::Char(code) => {
                    // 记号来自 `str::chars`，码位总是合法的 char；万一不是就按码位逐个匹配。
                    let Some(ch) = char::from_u32(*code) else {
                        return general();
                    };
                    rest.last_mut().unwrap_or(&mut first).push(ch);
                }
                Token::One => {}
            }
        }
        ArrowLike::Segments { first, rest }
    }
}

/// `tokens` 走完 `text` 之后各位置是否可达；`reachable[i]` 表示前 `i` 个码位已被消耗。
fn reach<'a>(
    tokens: &[Token],
    text: &[u32],
    reachable: &'a mut Vec<bool>,
    next: &mut Vec<bool>,
) -> &'a [bool] {
    reachable.clear();
    reachable.resize(text.len() + 1, false);
    reachable[0] = true;
    for token in tokens {
        next.clear();
        next.resize(text.len() + 1, false);
        match token {
            Token::Many => {
                next[0] = reachable[0];
                for i in 1..next.len() {
                    next[i] = reachable[i] || next[i - 1];
                }
            }
            Token::One => {
                next[1..].copy_from_slice(&reachable[..text.len()]);
            }
            Token::Char(code) => {
                for i in 0..text.len() {
                    next[i + 1] = reachable[i] && text[i] == *code;
                }
            }
        }
        std::mem::swap(reachable, next);
    }
    reachable
}

pub(super) enum ArrowLike {
    /// 以 `%` 分隔的字面段：首段是前缀、末段是后缀（没有 `%` 时即整串相等），中间各段按序不重叠地
    /// 出现。UTF-8 自同步，字节上的查找与逐码点匹配一致。
    Segments { first: String, rest: Vec<String> },
    General {
        tokens: Vec<Token>,
        text: Vec<u32>,
        reachable: Vec<bool>,
        next: Vec<bool>,
    },
}
impl ArrowLike {
    pub(super) fn matches(&mut self, value: &str) -> bool {
        match self {
            Self::Segments { first, rest } => {
                let Some((last, middle)) = rest.split_last() else {
                    return value == first;
                };
                if value.len() < first.len() + last.len()
                    || !value.starts_with(first.as_str())
                    || !value.ends_with(last.as_str())
                {
                    return false;
                }
                let mut inner = &value[first.len()..value.len() - last.len()];
                for segment in middle {
                    match inner.find(segment.as_str()) {
                        Some(at) => inner = &inner[at + segment.len()..],
                        None => return false,
                    }
                }
                true
            }
            Self::General {
                tokens,
                text,
                reachable,
                next,
            } => {
                text.clear();
                text.extend(value.chars().map(u32::from));
                reach(tokens, text, reachable, next)[text.len()]
            }
        }
    }
}

#[derive(Clone)]
pub(super) enum Value<'a> {
    Array(&'a crate::data::ArrayData, usize),
    Null,
    Bool(bool),
    Int(Cow<'a, str>),
    Float(f64, bool),
    ArrayFloat(f64, &'a ColumnData, usize),
    /// 借用的 UTF-8 文本：VARCHAR、字符串字面量与不含转义的 JSON 字符串。
    Utf8(&'a str),
    /// 含转义的 JSON 字符串，借用原文（[`json::Leaf::Escaped`]），码位按需展开，可能含单个代理。作为
    /// Python str 与解码出的码位相同。
    Escaped(&'a str),
    /// JSON 字段的原文（已确认是 UTF-8，未校验 JSON 文法）。作为文本使用时与 `Utf8` 相同。
    JsonText(&'a str),
    /// 已校验的 JSON 字段文本中的一个列表，只在 `array_length` / `json_contains` 的操作数上出现，
    /// 元素按需定位，不建整棵文档。
    JsonList(&'a str),
    Json(&'a Json),
    Decoded(Arc<Document>, usize),
    Vector(&'a [f32]),
    /// `datetime`：UTC 微秒。
    Timestamp(i64),
    /// `timedelta`：微秒数（构造时已按 Python 的范围检查）。
    Interval(i128),
    /// 算术得到的整数，以及编译期解析的算术字面量。
    Integer(Integer),
    /// 算术得到的字符串（码位）。
    Str(Arc<Vec<u32>>),
    /// 算术得到的列表；元素只能是 O(1) 克隆的共享形式。
    List(Arc<Vec<Shared<'a>>>),
}

/// 算术结果列表的元素：只含克隆为 O(1) 的形式（不含 `Cow::Owned`），按固定常量计费由类型保证。
/// 借用的 JSON 节点、`Decoded` 与「借用列 + 下标」的 `ArrayFloat` 保留 Python 对象身份，
/// 列表相等比较对同一个 NaN 对象按身份判等。
#[derive(Clone)]
pub(super) enum Shared<'a> {
    Null,
    Bool(bool),
    Float(f64, bool),
    Integer(Integer),
    Json(&'a Json),
    Decoded(Arc<Document>, usize),
    ArrayFloat(f64, &'a ColumnData, usize),
    Str(Arc<Vec<u32>>),
    List(Arc<Vec<Shared<'a>>>),
}
const _: () = assert!(std::mem::size_of::<Shared<'static>>() as u64 <= FILTER_LIST_ELEMENT_BYTES);

impl<'a> Shared<'a> {
    fn value(&self) -> Value<'a> {
        match self {
            Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(*b),
            Self::Float(v, nan) => Value::Float(*v, *nan),
            Self::Integer(v) => Value::Integer(v.clone()),
            Self::Json(v) => Value::Json(v),
            Self::Decoded(doc, id) => Value::Decoded(Arc::clone(doc), *id),
            Self::ArrayFloat(v, column, index) => Value::ArrayFloat(*v, column, *index),
            Self::Str(v) => Value::Str(Arc::clone(v)),
            Self::List(v) => Value::List(Arc::clone(v)),
        }
    }
    /// 列表元素转成共享形式。新得到并被结果保留的字符串按码位计费：借用的先按预算拷贝，
    /// 已拥有的（读列时为这一行新建的码位数组）直接移入。
    fn new(value: Value<'a>, budget: &mut Budget) -> Result<Self> {
        Ok(match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(b),
            Value::Float(v, nan) => Self::Float(v, nan),
            Value::ArrayFloat(v, column, index) => Self::ArrayFloat(v, column, index),
            Value::Int(text) => Self::Integer(Integer::from_ref(IntRef::Text(&text), budget)?),
            Value::Integer(v) => Self::Integer(v),
            // JSON 列表里的 null 元素就是 None，没有对象身份可保留。
            Value::Json(Json::Null) => Self::Null,
            Value::Json(v) => Self::Json(v),
            Value::Decoded(doc, id) if matches!(doc.nodes[id], JsonNode::Null) => Self::Null,
            Value::Decoded(doc, id) => Self::Decoded(doc, id),
            Value::Str(v) => Self::Str(v),
            Value::List(v) => Self::List(v),
            // 按码位计费，与读列时就转成码位数组的文本相同。
            Value::Utf8(text) | Value::JsonText(text) => {
                let text = TextRef::Utf8(text).units().into_owned();
                budget.charge(text.len() as u128 * u128::from(FILTER_CODE_POINT_BYTES))?;
                Self::Str(Arc::new(text))
            }
            Value::Escaped(raw) => {
                let text = TextRef::Escaped(raw).units().into_owned();
                budget.charge(text.len() as u128 * u128::from(FILTER_CODE_POINT_BYTES))?;
                Self::Str(Arc::new(text))
            }
            Value::JsonList(list) => {
                let doc = json::decode_segment(list)?;
                let root = doc.root;
                Self::Decoded(doc, root)
            }
            Value::Array(..) | Value::Vector(_) | Value::Timestamp(_) | Value::Interval(_) => {
                return Err(EngineError::Storage(
                    "list element has no shared Python form".into(),
                ));
            }
        })
    }
}

enum Atom<'a> {
    Null,
    Bool(bool),
    Int(IntRef<'a>),
    Float(f64, bool),
    Text(TextRef<'a>),
    List(usize),
    Object(usize),
    Timestamp(i64),
    Interval(i128),
}
/// Python str 的三种表示。只有两侧都是 UTF-8 时才按字节比较（UTF-8 的字节序就是码位序），
/// 其余按码位比较；需要码位数组的地方经 [`TextRef::units_in`] 取。
#[derive(Clone)]
enum TextRef<'a> {
    Utf8(&'a str),
    Units(&'a [u32]),
    /// 含转义的 JSON 字符串的原文（[`json::Leaf::Escaped`]），码位按需展开，不逐行建数组。
    Escaped(&'a str),
}
/// [`TextRef`] 的码位。
enum UnitIter<'a> {
    Utf8(std::str::Chars<'a>),
    Units(std::iter::Copied<std::slice::Iter<'a, u32>>),
    Escaped(json::Units<'a>),
}
impl Iterator for UnitIter<'_> {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        match self {
            Self::Utf8(chars) => chars.next().map(u32::from),
            Self::Units(units) => units.next(),
            Self::Escaped(units) => units.next(),
        }
    }
}
impl TextRef<'_> {
    fn iter(&self) -> UnitIter<'_> {
        match self {
            Self::Utf8(text) => UnitIter::Utf8(text.chars()),
            Self::Units(units) => UnitIter::Units(units.iter().copied()),
            Self::Escaped(raw) => UnitIter::Escaped(json::escaped_units(raw)),
        }
    }
    /// 码位数。
    fn len(&self) -> usize {
        match self {
            Self::Utf8(text) => text.chars().count(),
            Self::Units(units) => units.len(),
            Self::Escaped(_) => self.iter().count(),
        }
    }
    fn extend_into(&self, out: &mut Vec<u32>) {
        match self {
            Self::Units(units) => out.extend_from_slice(units),
            _ => out.extend(self.iter()),
        }
    }
    /// 码位数组；UTF-8 与转义原文转进 `scratch`，复用它的容量。
    fn units_in<'s>(&'s self, scratch: &'s mut Vec<u32>) -> &'s [u32] {
        match self {
            Self::Units(units) => units,
            _ => {
                scratch.clear();
                scratch.extend(self.iter());
                scratch
            }
        }
    }
    /// 码位数组；UTF-8 与转义原文先数出码位数，按它一次分配。
    fn units(&self) -> Cow<'_, [u32]> {
        match self {
            Self::Units(units) => Cow::Borrowed(units),
            _ => {
                let mut units = Vec::with_capacity(self.len());
                units.extend(self.iter());
                Cow::Owned(units)
            }
        }
    }
    /// 含单个代理的文本没有 `str` 形式。
    fn as_str(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Utf8(text) => Some(Cow::Borrowed(text)),
            _ => self
                .iter()
                .map(char::from_u32)
                .collect::<Option<String>>()
                .map(Cow::Owned),
        }
    }
    fn cmp(&self, other: &TextRef<'_>) -> Ordering {
        match (self, other) {
            (Self::Utf8(a), TextRef::Utf8(b)) => a.as_bytes().cmp(b.as_bytes()),
            (Self::Units(a), TextRef::Units(b)) => a.cmp(b),
            _ => self.iter().cmp(other.iter()),
        }
    }
    fn eq(&self, other: &TextRef<'_>) -> bool {
        match (self, other) {
            (Self::Utf8(a), TextRef::Utf8(b)) => a == b,
            _ => self.cmp(other).is_eq(),
        }
    }
}

impl Value<'_> {
    fn atom(&self) -> Result<Atom<'_>> {
        Ok(match self {
            Self::Array(array, row) => Atom::List(array.range(*row).len()),
            Self::Null => Atom::Null,
            Self::Bool(b) => Atom::Bool(*b),
            Self::Int(s) => Atom::Int(IntRef::Text(s)),
            Self::Integer(v) => Atom::Int(v.as_ref()),
            Self::Str(v) => Atom::Text(TextRef::Units(v)),
            Self::List(v) => Atom::List(v.len()),
            Self::Float(v, nan) => Atom::Float(*v, *nan),
            Self::ArrayFloat(v, _, _) => Atom::Float(*v, false),
            Self::Utf8(s) | Self::JsonText(s) => Atom::Text(TextRef::Utf8(s)),
            Self::Escaped(raw) => Atom::Text(TextRef::Escaped(raw)),
            Self::JsonList(list) => Atom::List(json::items(list, 0).count()),
            Self::Json(value) => match value {
                Json::Null => Atom::Null,
                Json::Bool(b) => Atom::Bool(*b),
                Json::Number(n) if n.as_str().contains(['.', 'e', 'E']) => Atom::Float(
                    n.as_str()
                        .parse()
                        .map_err(|_| EngineError::invalid("invalid Python numeric value"))?,
                    false,
                ),
                Json::Number(n) => Atom::Int(IntRef::Text(n.as_str())),
                Json::String(s) => Atom::Text(TextRef::Utf8(s)),
                Json::Array(v) => Atom::List(v.len()),
                Json::Object(v) => Atom::Object(v.len()),
            },
            Self::Decoded(doc, id) => match &doc.nodes[*id] {
                JsonNode::Null => Atom::Null,
                JsonNode::Bool(b) => Atom::Bool(*b),
                JsonNode::Int(s) => Atom::Int(IntRef::Text(s)),
                JsonNode::Float(f, n) => Atom::Float(*f, *n),
                JsonNode::String(s) => Atom::Text(TextRef::Units(s)),
                JsonNode::List(v) => Atom::List(v.len()),
                JsonNode::Object(v) => Atom::Object(v.len()),
            },
            Self::Vector(v) => Atom::List(v.len()),
            Self::Timestamp(v) => Atom::Timestamp(*v),
            Self::Interval(v) => Atom::Interval(*v),
        })
    }
    fn boolean(&self) -> Result<Option<bool>> {
        match self.atom()? {
            Atom::Null => Ok(None),
            Atom::Bool(b) => Ok(Some(b)),
            _ => Err(EngineError::Storage(
                "bound boolean node produced a non-boolean value".into(),
            )),
        }
    }
    fn list_item(&self, i: usize) -> Result<Option<Self>> {
        Ok(match self {
            Self::Array(array, row) => {
                let range = array.range(*row);
                if i < range.len() {
                    let index = range.start + i;
                    Some(match column_value(&array.values, index)? {
                        Self::Float(value, _) if value.is_nan() => {
                            Self::ArrayFloat(value, &array.values, index)
                        }
                        value => value,
                    })
                } else {
                    None
                }
            }
            Self::Json(Json::Array(values)) => values.get(i).map(Self::Json),
            Self::Decoded(doc, id) => {
                if let JsonNode::List(values) = &doc.nodes[*id] {
                    values.get(i).map(|id| Self::Decoded(Arc::clone(doc), *id))
                } else {
                    None
                }
            }
            Self::JsonList(list) => match json::items(list, 0).nth(i) {
                Some(at) => Some(json_item(list, at)?),
                None => None,
            },
            Self::Vector(values) => values.get(i).map(|v| Self::Float(f64::from(*v), false)),
            Self::List(values) => values.get(i).map(Shared::value),
            Self::Json(_)
            | Self::Null
            | Self::Bool(_)
            | Self::Int(_)
            | Self::Float(..)
            | Self::ArrayFloat(..)
            | Self::Utf8(_)
            | Self::Escaped(_)
            | Self::JsonText(_)
            | Self::Timestamp(_)
            | Self::Interval(_)
            | Self::Integer(_)
            | Self::Str(_) => None,
        })
    }
    fn keys(&self) -> Vec<Vec<u32>> {
        match self {
            Self::Json(Json::Object(values)) => values
                .keys()
                .map(|k| k.chars().map(u32::from).collect())
                .collect(),
            Self::Decoded(doc, id) => {
                if let JsonNode::Object(values) = &doc.nodes[*id] {
                    values.keys().cloned().collect()
                } else {
                    Vec::new()
                }
            }
            Self::Json(_)
            | Self::Array(..)
            | Self::Null
            | Self::Bool(_)
            | Self::Int(_)
            | Self::Float(..)
            | Self::ArrayFloat(..)
            | Self::Utf8(_)
            | Self::Escaped(_)
            | Self::JsonText(_)
            | Self::JsonList(_)
            | Self::Vector(_)
            | Self::Timestamp(_)
            | Self::Interval(_)
            | Self::Integer(_)
            | Self::Str(_)
            | Self::List(_) => Vec::new(),
        }
    }
    /// 按键取值；`text` 是同一个键的 `String` 形式（已备好时传入，省去逐行转换）。
    fn key(&self, key: &[u32], text: Option<&str>) -> Option<Self> {
        match self {
            Self::Json(Json::Object(values)) => match text {
                Some(text) => values.get(text),
                None => values.get(
                    &key.iter()
                        .copied()
                        .map(char::from_u32)
                        .collect::<Option<String>>()?,
                ),
            }
            .map(Self::Json),
            Self::Decoded(doc, id) => {
                if let JsonNode::Object(values) = &doc.nodes[*id] {
                    values.get(key).map(|id| Self::Decoded(Arc::clone(doc), id))
                } else {
                    None
                }
            }
            Self::Json(_)
            | Self::Array(..)
            | Self::Null
            | Self::Bool(_)
            | Self::Int(_)
            | Self::Float(..)
            | Self::ArrayFloat(..)
            | Self::Utf8(_)
            | Self::Escaped(_)
            | Self::JsonText(_)
            | Self::JsonList(_)
            | Self::Vector(_)
            | Self::Timestamp(_)
            | Self::Interval(_)
            | Self::Integer(_)
            | Self::Str(_)
            | Self::List(_) => None,
        }
    }
    /// 文本按 `json.loads` 解码成整棵文档；其他值原样返回。
    fn parsed(self) -> Result<Self> {
        match self {
            Self::JsonText(text) => {
                return decoded(&TextRef::Utf8(text).units());
            }
            Self::JsonList(_) => return Ok(self),
            _ => {}
        }
        if let Atom::Text(text) = self.atom()? {
            return decoded(&text.units());
        }
        Ok(self)
    }
}

fn decoded(text: &[u32]) -> Result<Value<'static>> {
    Ok(match decode(text)? {
        Some(doc) => {
            let root = doc.root;
            Value::Decoded(doc, root)
        }
        None => Value::Null,
    })
}

/// 已校验的 JSON 字段文本中一个值的取值。字符串借用原文：不含转义时是 `&str`，含转义时用到再按码位
/// 展开，都与解码后的字符串节点等价；
/// 列表在 `list` 为真时只记下所占文本，其余容器单独解码这一段。
fn json_value(text: &str, at: usize, list: bool) -> Result<Value<'_>> {
    Ok(match json::leaf(text, at)? {
        Leaf::Null => Value::Null,
        Leaf::Bool(b) => Value::Bool(b),
        Leaf::Int(raw) => Value::Int(Cow::Borrowed(raw)),
        Leaf::Float(v, nan) => Value::Float(v, nan),
        Leaf::Str(text) => Value::Utf8(text),
        Leaf::Escaped(raw) => Value::Escaped(raw),
        Leaf::List(segment) if list => Value::JsonList(segment),
        Leaf::List(segment) | Leaf::Object(segment) => {
            let doc = json::decode_segment(segment)?;
            let root = doc.root;
            Value::Decoded(doc, root)
        }
    })
}
/// `JsonList` 的元素；嵌套的容器整段解码，列表相等的逐项比较不必反复定位。
fn json_item(list: &str, at: usize) -> Result<Value<'_>> {
    json_value(list, at, false)
}

/// 目标与已校验文本中列表的元素 `at` 是否相等（按身份）。目标不是容器时，容器元素（首字节为 `[` 或
/// `{`）必不相等，不必解码。
fn json_item_equals(target: &Value<'_>, list: &str, at: usize) -> Result<bool> {
    if matches!(list.as_bytes().get(at), Some(b'[' | b'{'))
        && !matches!(target.atom()?, Atom::List(_) | Atom::Object(_))
    {
        return Ok(false);
    }
    equal(target, &json_item(list, at)?, true)
}

/// contains 族的目标是列表字面量时（`any_one` 之外的模式），它的各元素节点。
fn target_operands<'t>(tree: &'t Tree, mode: &str, targets: usize) -> Option<&'t [usize]> {
    match &tree.ast.nodes[targets].kind {
        Kind::List(ids) if mode != "any_one" => Some(ids),
        _ => None,
    }
}
fn target_operand(tree: &Tree, child: usize) -> Result<&Operand> {
    tree.operands[child]
        .as_ref()
        .ok_or_else(|| EngineError::invalid("unknown AST node: ListLit"))
}

/// 一行内已校验过的 JSON 字段文本。按文本的地址与长度记：求值期间各列的值都借用且不变，
/// 同一地址就是同一段文本；换行清空，只为不随行数增长。
#[derive(Default)]
struct Checked(Vec<(usize, usize, bool)>);
impl Checked {
    fn valid(&mut self, text: &str) -> Result<bool> {
        let key = (text.as_ptr() as usize, text.len());
        if let Some(&(_, _, valid)) = self.0.iter().find(|(a, l, _)| (*a, *l) == key) {
            return Ok(valid);
        }
        // 深度错误使整次求值报错，不会再查这一项。
        let valid = json::check(text)?;
        self.0.push((key.0, key.1, valid));
        Ok(valid)
    }
}

/// JSON 字段上路径的取值方式，由路径节点的父节点决定。
///
/// 其余用途里容器都整段解码成 `Decoded`：算术把列表元素转成共享形式时（`Shared::new` 只经
/// `shared_list` 调用），元素仍是不计费的 `Decoded`，与整份解码时相同；字符串叶子（借用原文或码位）
/// 只作为算术的直接操作数出现，不经 `Shared::new`。
#[derive(Clone, Copy, PartialEq)]
enum PathUse {
    Value,
    /// `array_length` / `json_contains` 的操作数：列表不建文档。
    Container,
}
fn path_uses(tree: &Tree) -> Vec<PathUse> {
    let mut uses = vec![PathUse::Value; tree.ast.nodes.len()];
    for node in &tree.ast.nodes {
        if let Kind::Length(value) | Kind::Contains { value, .. } = &node.kind {
            uses[*value] = PathUse::Container;
        }
    }
    uses
}

/// 节点是否为 schema 声明的字段引用（对应 3.x 改写动态字段后保留的 `FieldRef`）。
/// 使用编译期记录的 `tree.schema_fields`，即使 `RowFilter` 改绑主键的 `operands` 仍保持 `FieldRef` 语义。
fn is_schema_field(tree: &Tree, id: usize) -> bool {
    tree.schema_fields[id]
}

/// 路径取值。声明的 schema 字段（`is_field`）按 3.x `_eval_container` 语义解码：JSON 字段的原文先校验
/// 整份文本（同一行只一次）再在原文上定位，其余声明字符串字段（VARCHAR）按 `json.loads` 解码；动态字段与
/// 嵌套路径已解码，字符串保留为标量、不再二次解码（参照 `dc96228` / #385）。
fn path<'a>(
    base: Value<'a>,
    steps: &[PathStep],
    usage: PathUse,
    is_field: bool,
    checked: &mut Checked,
) -> Result<Value<'a>> {
    let mut value = if is_field {
        if let Value::JsonText(text) = base {
            if !checked.valid(text)? {
                return Ok(Value::Null);
            }
            return match json::locate(text, steps) {
                Some(at) => json_value(text, at, usage == PathUse::Container),
                None => Ok(Value::Null),
            };
        }
        base.parsed()?
    } else {
        base
    };
    for step in steps {
        value = match step {
            PathStep::Key(text, units) => value.key(units, Some(text)).unwrap_or(Value::Null),
            PathStep::Index(Some(i)) => value.list_item(*i)?.unwrap_or(Value::Null),
            PathStep::Index(None) => Value::Null,
        };
    }
    Ok(value)
}

/// `array_length` / `json_contains` 的操作数按 3.x `_eval_container` 语义求值：只有声明的 schema 字段
/// （`is_field`）对字符串按 `json.loads` 解码（JSON 字段的原文只校验、列表不建文档）；动态字段与路径结果
/// 已解码，字符串不再二次解析（参照 `dc96228` / #385）。
fn container<'a>(value: Value<'a>, is_field: bool, checked: &mut Checked) -> Result<Value<'a>> {
    if !is_field {
        return Ok(value);
    }
    match value {
        Value::JsonText(_) => path(value, &[], PathUse::Container, true, checked),
        value => value.parsed(),
    }
}

pub(crate) fn int_cmp(a: &str, b: &str) -> Ordering {
    fn split(raw: &str) -> (bool, &str) {
        let digits = raw.trim_start_matches('-').trim_start_matches('0');
        (raw.starts_with('-') && !digits.is_empty(), digits)
    }
    let (an, a) = split(a);
    let (bn, b) = split(b);
    if an != bn {
        return bn.cmp(&an);
    }
    let order = a.len().cmp(&b.len()).then_with(|| a.cmp(b));
    if an { order.reverse() } else { order }
}
pub(crate) fn int_float_cmp(integer: &str, float: f64) -> Option<Ordering> {
    if float.is_nan() {
        return None;
    }
    if float.is_infinite() {
        return Some(if float.is_sign_positive() {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    // floor 在 i128 的范围 [-2^127, 2^127) 内时精确转成 i128；整数文本放得进 i128 时直接比较，不分配。只有
    // 一侧放不进 i128 时它在另一侧的范围之外，符号即决定大小；两侧都放不进时按大整数比较（超出 int64 的
    // 整数是登记的例外）。
    const LIMIT: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    let floor = float.floor();
    let order = match (integer.parse::<i128>(), (-LIMIT..LIMIT).contains(&floor)) {
        (Ok(value), true) => value.cmp(&(floor as i128)),
        (Ok(_), false) => {
            if floor > 0.0 {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Err(_), true) => {
            if integer.starts_with('-') {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Err(_), false) => num::big_float_order(integer, floor),
    };
    Some(if order.is_eq() && float.fract() != 0.0 {
        Ordering::Less
    } else {
        order
    })
}
fn numeric<'a>(atom: &Atom<'a>) -> Option<Number<'a>> {
    match atom {
        Atom::Bool(v) => Some(Number::Int(IntRef::Small(i64::from(*v)))),
        Atom::Int(v) => Some(Number::Int(*v)),
        Atom::Float(v, _) => Some(Number::Float(*v)),
        _ => None,
    }
}
#[derive(Clone, Copy)]
enum Number<'a> {
    Int(IntRef<'a>),
    Float(f64),
}
fn number_cmp(a: Number<'_>, b: Number<'_>) -> Option<Ordering> {
    match (a, b) {
        (Number::Int(a), Number::Int(b)) => Some(num::int_order(a, b)),
        (Number::Int(a), Number::Float(b)) => num::int_float_order(a, b),
        (Number::Float(a), Number::Int(b)) => num::int_float_order(b, a).map(Ordering::reverse),
        (Number::Float(a), Number::Float(b)) => a.partial_cmp(&b),
    }
}
/// 容器的元素逐对放进工作栈比较，不递归；最外层一对按引用比较，不复制。
fn equal<'a>(a: &Value<'a>, b: &Value<'a>, identity: bool) -> Result<bool> {
    let mut work = Vec::new();
    if !equal_step(a, b, identity, &mut work)? {
        return Ok(false);
    }
    while let Some((a, b, identity)) = work.pop() {
        if !equal_step(&a, &b, identity, &mut work)? {
            return Ok(false);
        }
    }
    Ok(true)
}
/// 一对值是否可能相等；列表与字典的各对元素放进 `work` 待比较。
fn equal_step<'a>(
    a: &Value<'a>,
    b: &Value<'a>,
    identity: bool,
    work: &mut Vec<(Value<'a>, Value<'a>, bool)>,
) -> Result<bool> {
    if identity {
        match (a, b) {
            (Value::Decoded(ad, ai), Value::Decoded(bd, bi)) if ai == bi && Arc::ptr_eq(ad, bd) => {
                return Ok(true);
            }
            (Value::Json(a), Value::Json(b)) if std::ptr::eq(*a, *b) => return Ok(true),
            (Value::ArrayFloat(_, ac, ai), Value::ArrayFloat(_, bc, bi))
                if ai == bi && std::ptr::eq(*ac, *bc) =>
            {
                return Ok(true);
            }
            _ => {}
        }
    }
    let (av, bv) = (a.atom()?, b.atom()?);
    if identity && matches!((&av, &bv), (Atom::Float(_, true), Atom::Float(_, true))) {
        return Ok(true);
    }
    if let (Some(a), Some(b)) = (numeric(&av), numeric(&bv)) {
        return Ok(number_cmp(a, b).is_some_and(|order| order.is_eq()));
    }
    match (av, bv) {
        (Atom::Null, Atom::Null) => {}
        (Atom::Text(a), Atom::Text(b)) if a.eq(&b) => {}
        (Atom::Timestamp(a), Atom::Timestamp(b)) if a == b => {}
        (Atom::Interval(a), Atom::Interval(b)) if a == b => {}
        (Atom::List(an), Atom::List(bn)) if an == bn => {
            for i in (0..an).rev() {
                let (Some(av), Some(bv)) = (a.list_item(i)?, b.list_item(i)?) else {
                    return Err(EngineError::Storage("Python list lost element".into()));
                };
                work.push((av, bv, true));
            }
        }
        (Atom::Object(an), Atom::Object(bn)) if an == bn => {
            for key in a.keys() {
                let Some(av) = a.key(&key, None) else {
                    return Err(EngineError::Storage("Python object lost key".into()));
                };
                let Some(bv) = b.key(&key, None) else {
                    return Ok(false);
                };
                work.push((av, bv, true));
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}
enum Ordered {
    Comparable(Ordering),
    NumericUnordered,
    TypeError,
}

enum OrderStep<'a> {
    Done(Ordered),
    /// 两个列表的第一对不相等的元素，由它们决定大小。
    Next(Value<'a>, Value<'a>),
}
/// 列表按第一对不相等的元素继续比较，不递归；最外层一对按引用比较，不复制。
fn ordered<'a>(a: &Value<'a>, b: &Value<'a>) -> Result<Ordered> {
    let mut step = ordered_step(a, b)?;
    loop {
        step = match step {
            OrderStep::Done(order) => return Ok(order),
            OrderStep::Next(a, b) => ordered_step(&a, &b)?,
        };
    }
}
fn ordered_step<'a>(a: &Value<'a>, b: &Value<'a>) -> Result<OrderStep<'a>> {
    let (av, bv) = (a.atom()?, b.atom()?);
    if let (Some(a), Some(b)) = (numeric(&av), numeric(&bv)) {
        return Ok(OrderStep::Done(
            number_cmp(a, b).map_or(Ordered::NumericUnordered, Ordered::Comparable),
        ));
    }
    Ok(OrderStep::Done(match (av, bv) {
        (Atom::Text(a), Atom::Text(b)) => Ordered::Comparable(a.cmp(&b)),
        (Atom::Timestamp(a), Atom::Timestamp(b)) => Ordered::Comparable(a.cmp(&b)),
        (Atom::Interval(a), Atom::Interval(b)) => Ordered::Comparable(a.cmp(&b)),
        (Atom::List(an), Atom::List(bn)) => {
            for i in 0..an.min(bn) {
                let (Some(av), Some(bv)) = (a.list_item(i)?, b.list_item(i)?) else {
                    return Err(EngineError::Storage("Python list lost element".into()));
                };
                if !equal(&av, &bv, true)? {
                    return Ok(OrderStep::Next(av, bv));
                }
            }
            Ordered::Comparable(an.cmp(&bn))
        }
        _ => Ordered::TypeError,
    }))
}
pub(super) fn compare<'a>(a: &Value<'a>, b: &Value<'a>, op: Comparison) -> Result<Option<bool>> {
    if matches!(a.atom()?, Atom::Null) || matches!(b.atom()?, Atom::Null) {
        return Ok(None);
    }
    if matches!(op, Comparison::Equal | Comparison::NotEqual) {
        let eq = equal(a, b, false)?;
        return Ok(Some(if matches!(op, Comparison::Equal) {
            eq
        } else {
            !eq
        }));
    }
    let order = match ordered(a, b)? {
        Ordered::Comparable(order) => order,
        Ordered::NumericUnordered => return Ok(Some(false)),
        Ordered::TypeError => return Ok(None),
    };
    Ok(Some(match op {
        Comparison::Less => order.is_lt(),
        Comparison::LessEqual => order.is_le(),
        Comparison::Greater => order.is_gt(),
        Comparison::GreaterEqual => order.is_ge(),
        _ => false,
    }))
}

fn from_literal(l: &Literal) -> Result<Value<'_>> {
    Ok(match l {
        Literal::Int(s) => Value::Int(Cow::Borrowed(s)),
        Literal::Float(v) => Value::Float(*v, false),
        Literal::String(s) => Value::Utf8(s),
        Literal::Bool(v) => Value::Bool(*v),
        Literal::Timestamp(v) => Value::Timestamp(*v),
        Literal::Interval(v) => Value::Interval(timedelta(*v)?),
    })
}

/// Python `timedelta(microseconds=int(v))` 的范围：天数超过 999999999 报 OverflowError，
/// 超过 C int 时是另一条信息（3.x 的 python 后端在每行求值区间字面量时报错）。
fn timedelta(micros: f64) -> Result<i128> {
    // 浮点数的整数值与 Python `int()` 相同；天数用整数除法，避免 f64 除法在大数上舍入。
    let micros = micros as i128;
    let days = micros.div_euclid(86_400_000_000);
    if days > i128::from(i32::MAX) {
        return Err(EngineError::invalid(
            "Python int too large to convert to C int",
        ));
    }
    if days > 999_999_999 {
        return Err(EngineError::invalid(format!(
            "days={days}; must have magnitude <= 999999999"
        )));
    }
    Ok(micros)
}

/// `datetime ± timedelta`：结果超出 `[0001-01-01, 9999-12-31T23:59:59.999999]` 报 OverflowError。
fn shifted(timestamp: i64, interval: i128, subtract: bool) -> Result<Value<'static>> {
    let delta = if subtract { -interval } else { interval };
    let micros = i128::from(timestamp) + delta;
    i64::try_from(micros)
        .ok()
        .filter(|m| crate::timestamptz::check_micros(*m).is_ok())
        .map(Value::Timestamp)
        .ok_or_else(|| EngineError::invalid("date value out of range"))
}
fn column_value(column: &ColumnData, index: usize) -> Result<Value<'_>> {
    Ok(if column.is_null(index) {
        Value::Null
    } else {
        match column.values() {
            ColumnData::Array(array) => Value::Array(array, index),
            ColumnData::Nullable { .. } => {
                return Err(EngineError::Storage("nested nullable column".into()));
            }
            ColumnData::Bool(v) => Value::Bool(v[index]),
            // 与按十进制文本给出等价：文本解析成整数时，放得进 i64 的就是 `Small`，不计费。
            ColumnData::Int8(v) => Value::Integer(Integer::Small(i64::from(v[index]))),
            ColumnData::Int16(v) => Value::Integer(Integer::Small(i64::from(v[index]))),
            ColumnData::Int32(v) => Value::Integer(Integer::Small(i64::from(v[index]))),
            ColumnData::Int64(v) => Value::Integer(Integer::Small(v[index])),
            ColumnData::Float(v) => Value::Float(f64::from(v[index]), false),
            ColumnData::Double(v) => Value::Float(v[index], false),
            ColumnData::VarChar(v) => Value::Utf8(&v[index]),
            ColumnData::Json(v) => Value::JsonText(
                std::str::from_utf8(&v[index]).map_err(|e| EngineError::Storage(e.to_string()))?,
            ),
            ColumnData::FloatVector { dim, values } => {
                Value::Vector(&values[index * dim..(index + 1) * dim])
            }
            // 绑定阶段已拒绝在过滤中引用稀疏字段。
            ColumnData::SparseFloatVector(_) => {
                return Err(EngineError::Storage(
                    "sparse vector column reached filter evaluation".into(),
                ));
            }
        }
    })
}

/// 非负整数（`_seq`、`array_length`）：放得进 i64 的给出 `Small`，与解析十进制文本的结果相同；
/// 放不进的保留文本，算术时与此前一样解析、计费。
fn unsigned(value: u64) -> Value<'static> {
    match i64::try_from(value) {
        Ok(small) => Value::Integer(Integer::Small(small)),
        Err(_) => Value::Int(Cow::Owned(value.to_string())),
    }
}

fn operand<'a>(op: &'a Operand, row: &DynamicRow<'a>) -> Result<Value<'a>> {
    Ok(match op {
        Operand::Literal(l) => return from_literal(l),
        Operand::Absent => Value::Null,
        Operand::Dynamic(key) => row
            .meta
            .and_then(|m| m.get(key))
            .map_or(Value::Null, Value::Json),
        Operand::Column(i) => column_value(&row.columns[*i], row.row)?,
        Operand::Timestamp(i) => {
            let column = &row.columns[*i];
            match column.values() {
                _ if column.is_null(row.row) => Value::Null,
                ColumnData::Int64(v) => Value::Timestamp(v[row.row]),
                _ => return Err(EngineError::Storage("timestamp column lost type".into())),
            }
        }
    })
}
fn membership<'l>(
    value: &Value<'_>,
    literals: impl IntoIterator<Item = &'l Literal>,
) -> Result<Option<bool>> {
    match value.atom()? {
        Atom::Null => return Ok(None),
        Atom::List(_) => return Err(EngineError::invalid("unhashable type: 'list'")),
        Atom::Object(_) => return Err(EngineError::invalid("unhashable type: 'dict'")),
        _ => {}
    }
    for literal in literals {
        if equal(value, &from_literal(literal)?, true)? {
            return Ok(Some(true));
        }
    }
    Ok(Some(false))
}
pub(super) fn evaluate_terms(terms: &[Term], rows: &[DynamicRow<'_>]) -> Result<SourceBits> {
    // 按字组装，不逐行经 `SourceBits::set`（见 [`SourceBits::clearer`]）。
    let mut words = vec![0_u64; rows.len().div_ceil(64)];
    for (i, row) in rows.iter().enumerate() {
        let mut unknown = false;
        let mut matched = true;
        for term in terms {
            let value = match term {
                Term::Compare { left, right, op } => {
                    compare(&operand(left, row)?, &operand(right, row)?, *op)?
                }
                Term::In {
                    operand: field,
                    values,
                } => membership(&operand(field, row)?, values)?,
            };
            if value == Some(false) {
                matched = false;
                break;
            }
            unknown |= value.is_none();
        }
        words[i / 64] |= u64::from(matched && !unknown) << (i % 64);
    }
    Ok(SourceBits::from_words(rows.len(), words))
}

/// 参与算术的 Python 值的类别；按 `Atom` 穷尽划分，新增的值形式必须在这里决定归类。
#[derive(Clone, Copy)]
enum Class<'a> {
    Absent,
    Temporal,
    Number(Number<'a>),
    Text,
    List,
    Dict,
}
fn class<'a>(atom: &Atom<'a>) -> Class<'a> {
    match atom {
        Atom::Null => Class::Absent,
        Atom::Timestamp(_) | Atom::Interval(_) => Class::Temporal,
        Atom::Bool(v) => Class::Number(Number::Int(IntRef::Small(i64::from(*v)))),
        Atom::Int(v) => Class::Number(Number::Int(*v)),
        Atom::Float(v, _) => Class::Number(Number::Float(*v)),
        Atom::Text(_) => Class::Text,
        Atom::List(_) => Class::List,
        Atom::Object(_) => Class::Dict,
    }
}

/// Python `operator.add / sub / mul / truediv`（3.x `_eval_row` 的 ArithOp）：任一侧为 None 得 None；
/// TypeError 与 ZeroDivisionError 吞成未知；其余异常（OverflowError 与本实现的资源错误）向上传播。
fn arithmetic<'a>(
    op: &str,
    a: &Value<'a>,
    b: &Value<'a>,
    budget: &mut Budget,
) -> Result<Value<'a>> {
    use Class::{Absent, Dict, List, Temporal, Text};
    let (x, y) = (a.atom()?, b.atom()?);
    Ok(match (class(&x), class(&y), op) {
        (Absent, _, _) | (_, Absent, _) => Value::Null,
        (Temporal, Temporal, _) => match (&x, &y, op) {
            (Atom::Timestamp(t), Atom::Interval(d), "+" | "-") => shifted(*t, *d, op == "-")?,
            (Atom::Interval(d), Atom::Timestamp(t), "+") => shifted(*t, *d, false)?,
            // 其余时间值组合在语义检查中已被拒绝；到达时得到未知，与 0025 已实现的相同。
            _ => Value::Null,
        },
        (Class::Number(p), Class::Number(q), _) => numbers(op, p, q, budget)?,
        (Text | List, Class::Number(Number::Int(count)), "*") => repeat(a, &x, count, budget)?,
        (Class::Number(Number::Int(count)), Text | List, "*") => repeat(b, &y, count, budget)?,
        (Text, Text, "+") => {
            let (Atom::Text(p), Atom::Text(q)) = (&x, &y) else {
                return Err(EngineError::Storage("Python text lost its value".into()));
            };
            let mut text =
                budget.vec(p.len() as u128 + q.len() as u128, FILTER_CODE_POINT_BYTES)?;
            p.extend_into(&mut text);
            q.extend_into(&mut text);
            Value::Str(Arc::new(text))
        }
        (List, List, "+") => {
            let (Atom::List(p), Atom::List(q)) = (&x, &y) else {
                return Err(EngineError::Storage("Python list lost its length".into()));
            };
            let (p, q) = (shared_list(a, *p, budget)?, shared_list(b, *q, budget)?);
            let mut list =
                budget.vec(p.len() as u128 + q.len() as u128, FILTER_LIST_ELEMENT_BYTES)?;
            list.extend(p.iter().cloned());
            list.extend(q.iter().cloned());
            Value::List(Arc::new(list))
        }
        // 0032 表中的 TypeError 一行：时间值配其他值、字符串或列表配 float、str 与 list 互相、
        // `-` 与 `/` 作用于序列、dict 参与，3.x 都吞成未知。
        (Temporal, Class::Number(_) | Text | List | Dict, _)
        | (Class::Number(_) | Text | List | Dict, Temporal, _)
        | (Text | List, Class::Number(_), _)
        | (Class::Number(_), Text | List, _)
        | (Text, List, _)
        | (List, Text, _)
        | (Text, Text, _)
        | (List, List, _)
        | (Dict, _, _)
        | (_, Dict, _) => Value::Null,
    })
}

/// int、float（bool 当作 int）之间的运算。
fn numbers<'a>(op: &str, a: Number<'_>, b: Number<'_>, budget: &mut Budget) -> Result<Value<'a>> {
    if let (Number::Int(a), Number::Int(b)) = (a, b) {
        let (a, b) = (Integer::from_ref(a, budget)?, Integer::from_ref(b, budget)?);
        if op == "/" {
            return Ok(num::true_divide(&a, &b)?.map_or(Value::Null, |v| Value::Float(v, false)));
        }
        return Ok(Value::Integer(Integer::apply(op, &a, &b, budget)?));
    }
    // int 先正确舍入成 float，超出 double 报 OverflowError（先于判零）。
    let float = |n: Number<'_>| match n {
        Number::Int(i) => i.to_f64(),
        Number::Float(v) => Ok(v),
    };
    let (a, b) = (float(a)?, float(b)?);
    Ok(Value::Float(
        match op {
            "+" => a + b,
            "-" => a - b,
            "*" => a * b,
            // ZeroDivisionError（含除以 -0.0）：未知。
            _ if b == 0.0 => return Ok(Value::Null),
            _ => a / b,
        },
        false,
    ))
}

/// 序列重复（`str * int`、`list * int` 及交换）。判定顺序与 CPython 相同：次数须能放进 `Py_ssize_t`；
/// 次数 ≤ 0 或基值为空得到空值；长度乘积超过 `Py_ssize_t` 时字符串报 OverflowError、列表是
/// MemoryError（本实现报资源错误）；最后检查本实现的上限并分配。不是字符串或列表时是 TypeError。
fn repeat<'a>(
    base: &Value<'a>,
    atom: &Atom<'_>,
    count: IntRef<'_>,
    budget: &mut Budget,
) -> Result<Value<'a>> {
    let len = match atom {
        Atom::Text(text) => text.len(),
        Atom::List(len) => *len,
        _ => return Ok(Value::Null),
    };
    let count = count.repeat_count()?;
    let text = matches!(atom, Atom::Text(_));
    if count <= 0 || len == 0 {
        return Ok(if text {
            Value::Str(Arc::new(Vec::new()))
        } else {
            Value::List(Arc::new(Vec::new()))
        });
    }
    let total = len as u128 * count as u128;
    if total > i64::MAX as u128 {
        return Err(if text {
            EngineError::invalid("repeated string is too long")
        } else {
            budget.value_error()
        });
    }
    Ok(match atom {
        Atom::Text(source) => {
            let mut out = budget.vec(total, FILTER_CODE_POINT_BYTES)?;
            let source = source.units();
            for _ in 0..count {
                out.extend_from_slice(&source);
            }
            Value::Str(Arc::new(out))
        }
        _ => {
            let items = shared_list(base, len, budget)?;
            let mut out = budget.vec(total, FILTER_LIST_ELEMENT_BYTES)?;
            for _ in 0..count {
                out.extend(items.iter().cloned());
            }
            Value::List(Arc::new(out))
        }
    })
}

/// 列表操作数转成共享元素：已是算术结果的直接共享；其余按元素数计费后逐个转换。
fn shared_list<'a>(
    value: &Value<'a>,
    len: usize,
    budget: &mut Budget,
) -> Result<Arc<Vec<Shared<'a>>>> {
    if let Value::List(items) = value {
        return Ok(Arc::clone(items));
    }
    let mut items = budget.vec(len as u128, FILTER_LIST_ELEMENT_BYTES)?;
    for i in 0..len {
        let item = value
            .list_item(i)?
            .ok_or_else(|| EngineError::Storage("Python list lost element".into()))?;
        items.push(Shared::new(item, budget)?);
    }
    Ok(Arc::new(items))
}

enum Task<'a> {
    Visit(usize),
    Finish(usize),
    BooleanNext(usize, usize, bool),
    BooleanAfter(usize, usize, bool),
    Contains(usize),
    ContainsFinish(usize, Value<'a>),
}
/// 逐行求值复用的缓冲：一次求值（一段行）建一次，各行复用容量，稳态下逐行不分配。逐行新建会在每行
/// 分配、随长度增长时再 realloc；glibc 下并行线程的 realloc 争同一把 arena 锁，并行反而比串行慢（0046）。
#[derive(Default)]
pub(super) struct RowScratch {
    /// UTF-8 文本转成的码位（LIKE、text_match）。
    units: Vec<u32>,
    /// text_match 拼词。
    token: Vec<u32>,
    /// LIKE 的可达性。
    reachable: Vec<bool>,
    next: Vec<bool>,
    /// 几何谓词解析行值的多边形。
    points: Vec<crate::geometry::Point>,
}

/// 每个节点的值只被它的父节点读一次，读时取走，不复制。
fn node_value<'a>(values: &mut [Option<Value<'a>>], id: usize) -> Result<Value<'a>> {
    values[id]
        .take()
        .ok_or_else(|| EngineError::Storage("Python filter lost evaluated operand".into()))
}
pub(super) fn evaluate_tree(tree: &Tree, rows: &[DynamicRow<'_>]) -> Result<SourceBits> {
    evaluate_tree_roots(tree, None, rows, num::LIMITS)
}
/// 0050 支柱 3：对根部 `And` 预筛后的残余合取项 `conjuncts` 逐行做 Python 求值。
/// 严格按原序执行 Kleene `And` 短路（`Some(false)` 即停，`None` 不短路继续求值后续项），
/// 同行复用 `Checked`、`Budget` 与 `RowScratch`，稳态下零逐行堆分配。
pub(super) fn evaluate_tree_conjuncts(
    tree: &Tree,
    conjuncts: &[usize],
    rows: &[DynamicRow<'_>],
) -> Result<SourceBits> {
    evaluate_tree_roots(tree, Some(conjuncts), rows, num::LIMITS)
}
/// `limits` 只在测试中替换，用小尺寸覆盖边界与分配失败路径。
#[cfg(test)]
pub(super) fn evaluate_tree_with(
    tree: &Tree,
    rows: &[DynamicRow<'_>],
    limits: Limits,
) -> Result<SourceBits> {
    evaluate_tree_roots(tree, None, rows, limits)
}
fn evaluate_tree_roots(
    tree: &Tree,
    conjuncts: Option<&[usize]>,
    rows: &[DynamicRow<'_>],
    limits: Limits,
) -> Result<SourceBits> {
    let mut words = vec![0_u64; rows.len().div_ceil(64)];
    let mut budget = Budget::new(limits);
    let uses = path_uses(tree);
    let mut checked = Checked::default();
    // 节点值、任务栈与各缓冲只分配一次，每行清空后复用。
    let mut values = vec![None; tree.ast.nodes.len()];
    let mut tasks = Vec::new();
    let mut scratch = RowScratch::default();
    let single = [tree.ast.root];
    let roots = conjuncts.unwrap_or(&single);
    for (row_index, row) in rows.iter().enumerate() {
        budget.reset();
        checked.0.clear();
        values.fill(None);
        let mut unknown = false;
        let mut matched = true;
        for &root in roots {
            tasks.clear();
            tasks.push(Task::Visit(root));
            while let Some(task) = tasks.pop() {
                match task {
                    Task::Visit(id) => {
                        if let Some(integer) = &tree.integers[id] {
                            values[id] = Some(Value::Integer(integer.clone()));
                            continue;
                        }
                        if let Some(op) = &tree.operands[id] {
                            values[id] = Some(operand(op, row)?);
                            continue;
                        }
                        match &tree.ast.nodes[id].kind {
                            Kind::Field(name) if name == "_seq" => {
                                values[id] = Some(row.sequence.map_or(Value::Null, unsigned));
                            }
                            Kind::Field(name) if name == "_partition" => {
                                values[id] = Some(Value::Null);
                            }
                            Kind::And(_) | Kind::Or(_) => {
                                tasks.push(Task::BooleanNext(id, 0, false))
                            }
                            Kind::Contains { value, .. } => {
                                tasks.extend([Task::Contains(id), Task::Visit(*value)]);
                            }
                            Kind::List(_) => {
                                return Err(EngineError::invalid("unknown AST node: ListLit"));
                            }
                            kind => {
                                tasks.push(Task::Finish(id));
                                match kind {
                                    Kind::Cmp(_, a, b) | Kind::Arith(_, a, b) => {
                                        tasks.extend([Task::Visit(*b), Task::Visit(*a)])
                                    }
                                    Kind::Not(value)
                                    | Kind::Like { value, .. }
                                    | Kind::Length(value)
                                    | Kind::IsNull { value, .. }
                                    | Kind::TextMatch { field: value, .. }
                                    | Kind::Geometry { field: value, .. }
                                    | Kind::In { field: value, .. } => {
                                        tasks.push(Task::Visit(*value))
                                    }
                                    Kind::Path { base, .. } => tasks.push(Task::Visit(*base)),
                                    _ => return Err(super::eval::unsupported()),
                                }
                            }
                        }
                    }
                    Task::BooleanNext(id, index, unknown) => {
                        let ids = match &tree.ast.nodes[id].kind {
                            Kind::And(ids) | Kind::Or(ids) => ids,
                            _ => {
                                return Err(EngineError::Storage(
                                    "Python boolean continuation lost node".into(),
                                ));
                            }
                        };
                        if index == ids.len() {
                            values[id] = Some(if unknown {
                                Value::Null
                            } else {
                                Value::Bool(matches!(tree.ast.nodes[id].kind, Kind::And(_)))
                            });
                        } else {
                            tasks.extend([
                                Task::BooleanAfter(id, index, unknown),
                                Task::Visit(ids[index]),
                            ]);
                        }
                    }
                    Task::BooleanAfter(id, index, unknown) => {
                        let ids = match &tree.ast.nodes[id].kind {
                            Kind::And(ids) | Kind::Or(ids) => ids,
                            _ => {
                                return Err(EngineError::Storage(
                                    "Python boolean continuation lost node".into(),
                                ));
                            }
                        };
                        let b = node_value(&mut values, ids[index])?.boolean()?;
                        let short = if matches!(tree.ast.nodes[id].kind, Kind::And(_)) {
                            Some(false)
                        } else {
                            Some(true)
                        };
                        if b == short {
                            values[id] = Some(Value::Bool(b.ok_or_else(|| {
                                EngineError::Storage("Python short circuit lost bool".into())
                            })?));
                        } else {
                            tasks.push(Task::BooleanNext(id, index + 1, unknown || b.is_none()));
                        }
                    }
                    Task::Contains(id) => {
                        let Kind::Contains {
                            value,
                            targets,
                            mode,
                        } = &tree.ast.nodes[id].kind
                        else {
                            return Err(EngineError::Storage(
                                "Python contains continuation lost node".into(),
                            ));
                        };
                        let array = container(
                            node_value(&mut values, *value)?,
                            is_schema_field(tree, *value),
                            &mut checked,
                        )?;
                        if !matches!(array.atom()?, Atom::List(_)) {
                            values[id] = Some(Value::Bool(false));
                            continue;
                        }
                        if let Some(ids) = target_operands(tree, mode, *targets) {
                            // 3.x 先求出整个目标列表再逐个查找：各元素的取值错误先于查找报出。
                            // 这里只为报错先取一遍，查找时再逐个取，不收集成列表。
                            for &child in ids {
                                operand(target_operand(tree, child)?, row)?;
                            }
                            tasks.push(Task::ContainsFinish(id, array));
                            continue;
                        }
                        tasks.extend([Task::ContainsFinish(id, array), Task::Visit(*targets)]);
                    }
                    Task::ContainsFinish(id, array) => {
                        let Kind::Contains { targets, mode, .. } = &tree.ast.nodes[id].kind else {
                            return Err(EngineError::Storage(
                                "Python contains continuation lost node".into(),
                            ));
                        };
                        // 目标：列表字面量的各元素（按节点逐个取值）、目标值本身，或目标列表的各元素。
                        let (operands, target, count) = match target_operands(tree, mode, *targets)
                        {
                            Some(ids) => (ids, None, ids.len()),
                            None => {
                                let target = node_value(&mut values, *targets)?;
                                let count = match target.atom()? {
                                    Atom::List(len) if mode != "any_one" => Some(len),
                                    _ => None,
                                };
                                (&[][..], Some((target, count.is_some())), count.unwrap_or(1))
                            }
                        };
                        let Atom::List(len) = array.atom()? else {
                            return Err(EngineError::Storage("Python contains lost array".into()));
                        };
                        let mut result = mode == "all";
                        for k in 0..count {
                            let item;
                            let target = match &target {
                                None => {
                                    let id = *operands.get(k).ok_or_else(|| {
                                        EngineError::Storage("Python targets lost operand".into())
                                    })?;
                                    item = operand(target_operand(tree, id)?, row)?;
                                    &item
                                }
                                Some((list, true)) => {
                                    item = list.list_item(k)?.ok_or_else(|| {
                                        EngineError::Storage("Python targets lost element".into())
                                    })?;
                                    &item
                                }
                                Some((target, false)) => target,
                            };
                            let mut found = false;
                            if let Value::JsonList(list) = array {
                                // 顺序走一遍元素，不按下标逐个从头定位。
                                for at in json::items(list, 0) {
                                    if json_item_equals(target, list, at)? {
                                        found = true;
                                        break;
                                    }
                                }
                            } else {
                                for i in 0..len {
                                    let item = array.list_item(i)?.ok_or_else(|| {
                                        EngineError::Storage("Python contains lost element".into())
                                    })?;
                                    if equal(target, &item, true)? {
                                        found = true;
                                        break;
                                    }
                                }
                            }
                            if mode == "all" && !found {
                                result = false;
                                break;
                            }
                            if mode != "all" && found {
                                result = true;
                                break;
                            }
                        }
                        values[id] = Some(Value::Bool(result));
                    }
                    Task::Finish(id) => {
                        values[id] = Some(match &tree.ast.nodes[id].kind {
                            Kind::Cmp(op, a, b) => compare(
                                &node_value(&mut values, *a)?,
                                &node_value(&mut values, *b)?,
                                Comparison::parse(op)?,
                            )?
                            .map_or(Value::Null, Value::Bool),
                            Kind::Arith(op, a, b) => {
                                let (a, b) =
                                    (node_value(&mut values, *a)?, node_value(&mut values, *b)?);
                                arithmetic(op, &a, &b, &mut budget)?
                            }
                            Kind::Not(value) => node_value(&mut values, *value)?
                                .boolean()?
                                .map_or(Value::Null, |b| Value::Bool(!b)),
                            Kind::IsNull { value, negate, .. } => Value::Bool(
                                matches!(node_value(&mut values, *value)?.atom()?, Atom::Null)
                                    != *negate,
                            ),
                            Kind::Like { value, .. } => {
                                match node_value(&mut values, *value)?.atom()? {
                                    Atom::Null => Value::Null,
                                    Atom::Text(text) => Value::Bool(
                                        tree.patterns[id]
                                            .as_ref()
                                            .ok_or_else(|| {
                                                EngineError::Storage(
                                                    "LIKE pattern was not prepared".into(),
                                                )
                                            })?
                                            .matches(
                                                text.units_in(&mut scratch.units),
                                                true,
                                                (&mut scratch.reachable, &mut scratch.next),
                                            ),
                                    ),
                                    _ => Value::Bool(false),
                                }
                            }
                            Kind::TextMatch { field, .. } => {
                                let query = tree.text_queries[id].as_ref().ok_or_else(|| {
                                    EngineError::Storage("text_match lost its query".into())
                                })?;
                                // 3.x 只对 str 分词；NULL 和其他类型都是 False，不是未知。
                                let value = node_value(&mut values, *field)?;
                                Value::Bool(match value.atom()? {
                                    Atom::Text(text) => query.matches(
                                        text.units_in(&mut scratch.units),
                                        &mut scratch.token,
                                    ),
                                    _ => false,
                                })
                            }
                            Kind::Geometry { field, .. } => {
                                let test = tree.geometries[id].as_ref().ok_or_else(|| {
                                    EngineError::Storage(
                                        "geometry predicate lost its literal".into(),
                                    )
                                })?;
                                // 3.x：NULL 是 False 而不是未知；值不是合法 WKT 时谓词内部的异常也当作 False。
                                let value = node_value(&mut values, *field)?;
                                Value::Bool(match value.atom()? {
                                    Atom::Text(text) => text.as_str().is_some_and(|text| {
                                        test.matches(&text, &mut scratch.points)
                                    }),
                                    _ => false,
                                })
                            }
                            Kind::Path { base, .. } => path(
                                node_value(&mut values, *base)?,
                                tree.paths[id].as_deref().ok_or_else(|| {
                                    EngineError::Storage("path steps were not prepared".into())
                                })?,
                                uses[id],
                                is_schema_field(tree, *base),
                                &mut checked,
                            )?,
                            Kind::Length(value) => {
                                let value = container(
                                    node_value(&mut values, *value)?,
                                    is_schema_field(tree, *value),
                                    &mut checked,
                                )?;
                                unsigned(if let Atom::List(len) = value.atom()? {
                                    len as u64
                                } else {
                                    0
                                })
                            }
                            Kind::In {
                                field,
                                list,
                                negate,
                            } => {
                                let Kind::List(ids) = &tree.ast.nodes[*list].kind else {
                                    return Err(EngineError::Storage(
                                        "bound IN node lost list".into(),
                                    ));
                                };
                                let literal = |id: &usize| match &tree.ast.nodes[*id].kind {
                                    Kind::Lit(l) => Some(l),
                                    _ => None,
                                };
                                if ids.iter().any(|id| literal(id).is_none()) {
                                    return Err(super::eval::unsupported());
                                }
                                membership(
                                    &node_value(&mut values, *field)?,
                                    ids.iter().filter_map(literal),
                                )?
                                .map_or(Value::Null, |b| Value::Bool(b != *negate))
                            }
                            _ => return Err(super::eval::unsupported()),
                        });
                    }
                }
            }
            match node_value(&mut values, root)?.boolean()? {
                Some(false) => {
                    matched = false;
                    break;
                }
                Some(true) => {}
                None => unknown = true,
            }
        }
        words[row_index / 64] |= u64::from(matched && !unknown) << (row_index % 64);
    }
    Ok(SourceBits::from_words(rows.len(), words))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::parser::PathPart;
    use crate::filter::tree_tests::Rng;

    /// 值的完整取值形式，经 `atom` / `list_item` / `keys` / `key` 读出，不用递归（文档可深到 9996 层）。
    fn render(value: Value<'_>) -> String {
        let mut out = String::new();
        let mut work = vec![value];
        while let Some(value) = work.pop() {
            if let Value::JsonList(list) = &value {
                // 顺序走元素与按下标定位给出相同的元素。
                let walked: Vec<_> = json::items(list, 0)
                    .map(|at| render(json_item(list, at).unwrap()))
                    .collect();
                let indexed: Vec<_> = (0..walked.len())
                    .map(|i| render(value.list_item(i).unwrap().unwrap()))
                    .collect();
                assert_eq!(walked, indexed);
                assert!(value.list_item(walked.len()).unwrap().is_none());
            }
            match value.atom().unwrap() {
                Atom::Null => out.push_str("N;"),
                Atom::Bool(b) => out.push_str(&format!("B{b};")),
                Atom::Int(IntRef::Text(i)) => out.push_str(&format!("I{i};")),
                Atom::Int(IntRef::Small(i)) => out.push_str(&format!("I{i};")),
                Atom::Int(IntRef::Big(i)) => out.push_str(&format!("I{i};")),
                Atom::Float(v, nan) => out.push_str(&format!("F{}/{nan};", v.to_bits())),
                // 两种文本表示按码位打印，表示不同而值相同时结果相同。
                Atom::Text(t) => out.push_str(&format!("S{:?};", t.units())),
                Atom::List(n) => {
                    out.push_str(&format!("L{n};"));
                    for i in (0..n).rev() {
                        work.push(value.list_item(i).unwrap().unwrap());
                    }
                }
                Atom::Object(n) => {
                    out.push_str(&format!("O{n};"));
                    let keys = value.keys();
                    assert_eq!(keys.len(), n);
                    for key in keys.iter().rev() {
                        work.push(value.key(key, None).unwrap());
                        work.push(Value::Str(Arc::new(key.clone())));
                    }
                }
                other => panic!(
                    "unexpected JSON atom {}",
                    matches!(other, Atom::Timestamp(_))
                ),
            }
        }
        out
    }

    fn outcome(value: Result<Value<'_>>) -> std::result::Result<String, String> {
        value.map(render).map_err(|e| e.to_string())
    }

    /// 改前的路线：整份文本转码位、解码，再逐级取值。
    fn steps(parts: &[PathPart]) -> Vec<PathStep> {
        parts.iter().map(PathStep::new).collect()
    }

    fn decoded_path(text: &str, parts: &[PathStep]) -> Result<Value<'static>> {
        let base = Value::Str(Arc::new(text.chars().map(u32::from).collect()));
        path(base, parts, PathUse::Value, true, &mut Checked::default())
    }

    fn check_text(text: &str, parts: &[PathPart]) {
        let parts = &steps(parts)[..];
        let expected = outcome(decoded_path(text, parts));
        let mut checked = Checked::default();
        if let Ok(value) = path(
            Value::JsonText(text),
            parts,
            PathUse::Value,
            true,
            &mut checked,
        ) {
            // 算术的列表元素要保持不计费的 `Decoded` 形式。
            assert!(
                !matches!(value.atom(), Ok(Atom::List(_) | Atom::Object(_)))
                    || matches!(value, Value::Decoded(..)),
                "{text:?} {parts:?}"
            );
        }
        for usage in [PathUse::Value, PathUse::Container] {
            let got = outcome(path(
                Value::JsonText(text),
                parts,
                usage,
                true,
                &mut checked,
            ));
            assert_eq!(got, expected, "{} {text:?} {parts:?}", usage as u8);
        }
        // `array_length` / `json_contains`：路径节点不是 FieldRef，结果不再二次按 `json.loads` 解码；
        // 整份 JSON 字段作为 FieldRef 时只解码一层。
        let got = outcome(
            path(
                Value::JsonText(text),
                parts,
                PathUse::Container,
                true,
                &mut checked,
            )
            .and_then(|v| container(v, false, &mut checked)),
        );
        assert_eq!(got, expected, "container {text:?} {parts:?}");
        if parts.is_empty() {
            let expected =
                outcome(Value::Str(Arc::new(text.chars().map(u32::from).collect())).parsed());
            let got = outcome(container(
                Value::JsonText(text),
                true,
                &mut Checked::default(),
            ));
            assert_eq!(got, expected, "root {text:?}");
        }
    }

    /// 随机 JSON 文本；`dirty` 为假时只生成合法的成分。
    struct Gen<'r>(&'r mut Rng, bool);
    impl Gen<'_> {
        fn white(&mut self, out: &mut String) {
            let ws = [
                " ", "\n", "\r", "\t", "  ", "\u{0b}", "\u{a0}", "\u{3000}", "\u{c}",
            ];
            while self.0.below(4) == 0 {
                let w = if self.1 && self.0.below(30) == 0 {
                    self.0.pick(&ws[5..])
                } else {
                    self.0.pick(&ws[..5])
                };
                out.push_str(w);
            }
        }
        fn string(&mut self, out: &mut String) {
            const UNITS: [&str; 35] = [
                "[",
                "]",
                "{",
                "}",
                ",",
                ":",
                "a",
                "k",
                "中",
                "é",
                "😀",
                "\\n",
                "\\\"",
                "\\\\",
                "\\/",
                "\\b",
                "\\f",
                "\\r",
                "\\t",
                "\\u0061",
                "\\u4e2d",
                "\\ud800",
                "\\udc00",
                "\\ud83d\\ude00",
                "\\ud800\\u0041",
                "\\ud800\\ud800\\udc00",
                "\\uDBFF\\uDFFF",
                "\\ud800\\x",
                "\\u00zz",
                "\u{1}",
                "\u{7f}",
                "\\q",
                "\t",
                "\n",
                "\u{1f}",
            ];
            out.push('"');
            for _ in 0..self.0.below(4) {
                let unit = if self.1 && self.0.below(12) == 0 {
                    self.0.pick(&UNITS[27..])
                } else {
                    self.0.pick(&UNITS[..27])
                };
                out.push_str(unit);
            }
            out.push('"');
        }
        fn key(&mut self, out: &mut String) {
            const KEYS: [&str; 8] = [
                "\"a\"",
                "\"b\"",
                "\"k\"",
                "\"中\"",
                "\"\\u0061\"",
                "\"\\u4e2d\"",
                "\"\\ud800\"",
                "\"\"",
            ];
            if self.0.below(8) == 0 {
                self.string(out);
            } else {
                out.push_str(self.0.pick::<&str>(&KEYS));
            }
        }
        fn scalar(&mut self, out: &mut String) {
            let wide = "1".repeat(4300);
            let wider = "9".repeat(4301);
            let choices: [&str; 30] = [
                "null",
                "true",
                "false",
                "NaN",
                "Infinity",
                "-Infinity",
                "0",
                "-0",
                "7",
                "-12",
                "123456789012345678901234567890",
                &wide,
                &format!("-{wide}"),
                &wider,
                "1.5",
                "-0.0",
                "1e999",
                "-1e999",
                "1e-999",
                "2E+3",
                "1.0e5",
                "0.5",
                "01",
                "1.",
                ".5",
                "1e",
                "-",
                "nul",
                "Nan",
                "+1",
            ];
            let i = if self.1 && self.0.below(10) == 0 {
                22 + self.0.below(8)
            } else {
                self.0.below(22)
            };
            out.push_str(choices[i as usize]);
        }
        fn value(&mut self, out: &mut String, depth: u32) {
            self.white(out);
            match self.0.below(if depth > 4 { 2 } else { 4 }) {
                0 => self.scalar(out),
                1 => self.string(out),
                2 => {
                    out.push('[');
                    let n = self.0.below(4);
                    for i in 0..n {
                        if i > 0 {
                            self.white(out);
                            out.push(',');
                        }
                        self.value(out, depth + 1);
                        self.white(out);
                    }
                    if n == 0 {
                        self.white(out);
                    }
                    out.push(']');
                }
                _ => {
                    out.push('{');
                    let n = self.0.below(4);
                    for i in 0..n {
                        if i > 0 {
                            out.push(',');
                        }
                        self.white(out);
                        self.key(out);
                        self.white(out);
                        out.push(':');
                        self.value(out, depth + 1);
                        self.white(out);
                    }
                    if n == 0 {
                        self.white(out);
                    }
                    out.push('}');
                }
            }
            self.white(out);
        }
        fn text(&mut self) -> String {
            let mut out = String::new();
            if self.0.below(40) == 0 {
                // 接近深度上限的嵌套，可能在过深之前或之后无效。
                let n = 9994 + self.0.below(6) as usize;
                for i in 0..n {
                    out.push_str(if i % 3 == 2 { "{\"a\":" } else { "[" });
                }
                self.value(&mut out, 5);
                for i in (0..n).rev() {
                    out.push(if i % 3 == 2 { '}' } else { ']' });
                }
            } else {
                self.value(&mut out, 0);
            }
            match if self.1 { self.0.below(8) } else { 9 } {
                0 => {
                    let cut: Vec<usize> = out.char_indices().map(|(i, _)| i).collect();
                    if !cut.is_empty() {
                        out.truncate(*self.0.pick(&cut));
                    }
                }
                1 => out.insert(0, '\u{feff}'),
                2 => out.push_str(self.0.pick::<&str>(&[",", "]", "}", "x", " 1", "\u{0}"])),
                3 => {
                    let at: Vec<usize> = out.char_indices().map(|(i, _)| i).collect();
                    if !at.is_empty() {
                        let i = *self.0.pick(&at);
                        out.insert_str(
                            i,
                            self.0
                                .pick::<&str>(&[",", "[", "{", "\"", "\\", "\u{1}", ":", "中"]),
                        );
                    }
                }
                _ => {}
            }
            out
        }
        fn parts(&mut self) -> Vec<PathPart> {
            const KEYS: [&str; 6] = ["a", "b", "k", "中", "", "\u{fffd}"];
            const INDEXES: [&str; 7] = ["0", "1", "2", "5", "-1", "+1", "99999999999999999999999"];
            (0..self.0.below(4))
                .map(|_| {
                    if self.0.below(2) == 0 {
                        PathPart::Key(self.0.pick(&KEYS).to_string())
                    } else {
                        PathPart::Index(self.0.pick(&INDEXES).to_string())
                    }
                })
                .collect()
        }
    }

    /// 0046 第 1 步：校验加定位与改前的整份解码加逐级取值，在取值、None 与报错上逐一相同。
    #[test]
    fn json_field_scan_matches_full_decode() {
        let mut rng = Rng(0x0046_0001);
        let mut deep = 0;
        for _ in 0..20_000 {
            let dirty = rng.below(5) < 2;
            let mut generator = Gen(&mut rng, dirty);
            let text = generator.text();
            let parts = generator.parts();
            deep += usize::from(text.len() > 9000);
            check_text(&text, &parts);
        }
        assert!(deep > 100, "{deep}");
    }

    #[test]
    fn json_field_scan_boundaries() {
        let wide = "1".repeat(4300);
        let deep = |n: usize, open: &str, close: &str, inner: &str| {
            format!("{}{inner}{}", open.repeat(n), close.repeat(n))
        };
        let key = |k: &str| PathPart::Key(k.into());
        let index = |i: &str| PathPart::Index(i.into());
        let texts = [
            String::new(),
            " ".into(),
            "{\"a\":1,\"a\":[2,NaN],\"b\":{\"a\":3}}".into(),
            "{\"\\u0061\":1,\"a\":2,\"\\u0061\":3}".into(),
            "{\"\\ud800\":1,\"\\ud83d\\ude00\":2,\"😀\":3}".into(),
            format!("[{wide},-{wide},{wide}1]"),
            format!("[{wide},-{wide}]"),
            "\"{\\\"a\\\": [1, 2]}\"".into(),
            "\"[1,2,3]\"".into(),
            "[[1,[2]],{\"a\":[]},\"x\",NaN,-0,1e999]".into(),
            "\u{feff}[1]".into(),
            "[1,]".into(),
            "{\"a\":1,}".into(),
            "[\"\u{1}\"]".into(),
            "[\"\t\"]".into(),
            "{\"a\":\"\u{1f}\"}".into(),
            "{\"a\" : [ 1 , 2 ] , \"b\" :{} }\n".into(),
            deep(9996, "[", "]", "1"),
            deep(9996, "[", "]", "[]"),
            deep(9997, "[", "]", "1"),
            deep(9997, "{\"a\":", "}", "{}"),
            format!("[x{}", "[".repeat(10000)),
            format!("{}x", "[".repeat(10000)),
        ];
        let paths = [
            vec![],
            vec![key("a")],
            vec![key("a"), index("1")],
            vec![key("b"), key("a")],
            vec![index("0")],
            vec![index("1")],
            vec![index("2")],
            vec![index("0"), index("1"), index("0")],
            vec![key("\u{1f600}")],
            vec![index("-1")],
        ];
        for text in &texts {
            for parts in &paths {
                check_text(text, parts);
            }
        }
        let mut checked = Checked::default();
        assert_eq!(
            path(
                Value::JsonText(&deep(9997, "{\"a\":", "}", "{}")),
                &[],
                PathUse::Value,
                true,
                &mut checked
            )
            .err()
            .map(|e| e.to_string()),
            Some("maximum recursion depth exceeded while decoding a JSON object from a unicode string".into())
        );
        assert!(checked.0.is_empty());

        // #385：非 FieldRef（动态字段或嵌套路径结果）中的字符串不再二次 `json.loads` 解码；
        // 声明的 schema 字段（is_field=true）仍按存储格式解码。
        let idx0 = steps(&[index("0")]);
        let key_a = steps(&[key("a")]);
        assert_eq!(
            outcome(path(
                Value::Utf8("[0]"),
                &idx0,
                PathUse::Value,
                false,
                &mut checked
            )),
            Ok("N;".into())
        );
        assert_eq!(
            outcome(path(
                Value::Utf8("{\"a\":1}"),
                &key_a,
                PathUse::Value,
                false,
                &mut checked
            )),
            Ok("N;".into())
        );
        assert_eq!(
            outcome(path(
                Value::Utf8("[0]"),
                &idx0,
                PathUse::Value,
                true,
                &mut checked
            )),
            Ok("I0;".into())
        );
        assert_eq!(
            outcome(container(Value::Utf8("[0]"), false, &mut checked)),
            Ok("S[91, 48, 93];".into())
        );
        assert_eq!(
            outcome(container(Value::Utf8("[0]"), true, &mut checked)),
            Ok("L1;I0;".into())
        );
    }

    #[test]
    fn python_timedelta_and_datetime_ranges_match_3x_messages() {
        // 天数 ≤ 999999999 的区间可构造；再大按 C int 分界报两种信息。
        let day = 86_400_000_000.0;
        assert_eq!(timedelta(1_000.0 * day).unwrap(), 1_000 * 86_400_000_000);
        // 'P999999999D' 的浮点微秒数舍入后天数为 999999998，仍可构造（3.x 在这里不报 timedelta 错误）。
        assert_eq!(
            timedelta(999_999_999.0 * 86_400.0 * 1_000_000.0).unwrap(),
            86_399_999_913_599_991_808
        );
        assert_eq!(
            timedelta(999_999_999.0 * day).unwrap(),
            86_399_999_913_599_991_808
        );
        // 比 10^9 天小一个浮点间隔（16384 微秒）：天数恰为 999999999，仍可构造。
        assert!(timedelta(1_000_000_000.0 * day - 16_384.0).is_ok());
        assert_eq!(
            timedelta(1_000_000_000.0 * day).unwrap_err().to_string(),
            "days=1000000000; must have magnitude <= 999999999"
        );
        assert_eq!(
            timedelta(2_147_483_520.0 * day).unwrap_err().to_string(),
            "days=2147483520; must have magnitude <= 999999999"
        );
        assert_eq!(
            timedelta(2_147_483_648.0 * day).unwrap_err().to_string(),
            "Python int too large to convert to C int"
        );
        assert_eq!(
            timedelta(1e300).unwrap_err().to_string(),
            "Python int too large to convert to C int"
        );
        // datetime ± timedelta 超出 [0001, 9999] 报 date value out of range，边界上的结果可用。
        let min = crate::timestamptz::MIN_MICROS;
        let max = crate::timestamptz::MAX_MICROS;
        assert!(matches!(shifted(max, 0, false), Ok(Value::Timestamp(v)) if v == max));
        assert!(matches!(shifted(max, 1, true), Ok(Value::Timestamp(v)) if v == max - 1));
        assert!(matches!(shifted(min, 1, false), Ok(Value::Timestamp(v)) if v == min + 1));
        for (t, d, subtract) in [
            (max, 1, false),
            (min, 1, true),
            (0, i128::from(i64::MAX) * 4, false),
        ] {
            assert_eq!(
                shifted(t, d, subtract)
                    .err()
                    .map(|e| e.to_string())
                    .as_deref(),
                Some("date value out of range")
            );
        }
    }

    #[test]
    fn list_null_elements_become_shared_null() {
        // JSON 列表的 null 元素就是 None：serde 节点与平面解码的节点都归一为 Shared::Null，
        // 其余元素保留原来的借用 / 节点形式（对象身份）。
        let mut budget = Budget::new(num::LIMITS);
        let json = serde_json::json!([null, 1, [null]]);
        let items = shared_list(&Value::Json(&json), 3, &mut budget).unwrap();
        assert!(matches!(items[0], Shared::Null));
        assert!(matches!(items[1], Shared::Json(Json::Number(_))));
        assert!(matches!(items[2], Shared::Json(Json::Array(_))));
        let text: Vec<u32> = "[null, 1, [null]]".chars().map(u32::from).collect();
        let doc = decode(&text).unwrap().unwrap();
        let root = doc.root;
        let items = shared_list(&Value::Decoded(doc, root), 3, &mut budget).unwrap();
        assert!(matches!(items[0], Shared::Null));
        assert!(
            matches!(&items[1], Shared::Decoded(doc, id) if matches!(doc.nodes[*id], JsonNode::Int(_)))
        );
        assert!(
            matches!(&items[2], Shared::Decoded(doc, id) if matches!(doc.nodes[*id], JsonNode::List(_)))
        );
    }

    /// 整数文本与浮点的大小与按 floor 的十进制文本比较（改前的写法）逐一相同，覆盖 i64、i128 与更大的
    /// 边界两侧、带小数的浮点与两侧都超出 i128 的情形。
    #[test]
    fn int_float_cmp_matches_decimal_floor_comparison() {
        fn reference(integer: &str, float: f64) -> Option<Ordering> {
            if float.is_nan() {
                return None;
            }
            if float.is_infinite() {
                return Some(if float > 0.0 {
                    Ordering::Less
                } else {
                    Ordering::Greater
                });
            }
            let order = int_cmp(integer, &format!("{:.0}", float.floor()));
            Some(if order.is_eq() && float.fract() != 0.0 {
                Ordering::Less
            } else {
                order
            })
        }
        let mut rng = Rng(0x0046_0003);
        let mut floats = vec![
            0.0,
            -0.0,
            0.5,
            -0.5,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
        ];
        for exp in [52, 53, 62, 63, 64, 126, 127, 128, 200, 1023] {
            let base = 2f64.powi(exp);
            for v in [
                base,
                base * (1.0 + f64::EPSILON),
                base * (1.0 - f64::EPSILON / 2.0),
            ] {
                floats.extend([v, -v, v + 0.5, -v - 0.5]);
            }
        }
        floats.extend((0..300).map(|_| f64::from_bits(rng.below(u64::MAX))));
        floats.extend((0..300).map(|_| (rng.below(2001) as f64 - 1000.0) / 4.0));
        let mut integers: Vec<String> = [
            "0",
            "-0",
            "1",
            "-1",
            "9223372036854775807",
            "9223372036854775808",
            "-9223372036854775808",
            "-9223372036854775809",
            "170141183460469231731687303715884105727",
            "170141183460469231731687303715884105728",
            "-170141183460469231731687303715884105728",
            "-170141183460469231731687303715884105729",
            "340282366920938463463374607431768211456",
        ]
        .map(String::from)
        .to_vec();
        for &float in &floats {
            if float.is_finite() {
                let floor = format!("{:.0}", float.floor());
                integers.push(floor.clone());
                // 末位加减一，落在浮点的两侧。
                integers.push(format!("{floor}1"));
                if let Some(rest) = floor.strip_suffix('0') {
                    integers.push(format!("{rest}1"));
                }
            }
        }
        integers.extend((0..300).map(|_| {
            let digits = 1 + rng.below(60) as usize;
            let mut text: String = (0..digits)
                .map(|_| char::from(b'0' + rng.below(10) as u8))
                .collect();
            if rng.below(2) == 0 {
                text.insert(0, '-');
            }
            text
        }));
        let mut checks = 0;
        for integer in &integers {
            for &float in &floats {
                assert_eq!(
                    int_float_cmp(integer, float),
                    reference(integer, float),
                    "{integer} vs {float:e}"
                );
                checks += 1;
            }
        }
        assert!(checks > 100_000, "{checks}");
    }

    #[test]
    fn python_comparison_separates_nan_from_unknown_type_ordering() {
        let ops = [
            Comparison::Equal,
            Comparison::NotEqual,
            Comparison::Less,
            Comparison::LessEqual,
            Comparison::Greater,
            Comparison::GreaterEqual,
        ];
        let list = serde_json::json!([]);
        let object = serde_json::json!({});
        let numeric = Value::Int(Cow::Borrowed("1"));
        let text = Value::Str(Arc::new(vec![u32::from('c')]));
        for value in [
            Value::Int(Cow::Borrowed("1")),
            Value::Float(1.5, false),
            Value::Json(&list),
            Value::Json(&object),
        ] {
            for op in ops {
                let expected = match op {
                    Comparison::Equal => Some(false),
                    Comparison::NotEqual => Some(true),
                    _ => None,
                };
                assert_eq!(compare(&value, &text, op).unwrap(), expected);
                assert_eq!(compare(&text, &value, op).unwrap(), expected);
            }
        }
        for value in [Value::Json(&list), Value::Json(&object)] {
            for op in ops {
                let expected = match op {
                    Comparison::Equal => Some(false),
                    Comparison::NotEqual => Some(true),
                    _ => None,
                };
                assert_eq!(compare(&value, &numeric, op).unwrap(), expected);
                assert_eq!(compare(&numeric, &value, op).unwrap(), expected);
            }
        }
        for value in [
            Value::Int(Cow::Borrowed("1")),
            Value::Float(1.5, false),
            Value::Float(f64::NAN, false),
        ] {
            for op in ops {
                let expected = Some(matches!(op, Comparison::NotEqual));
                assert_eq!(
                    compare(&Value::Float(f64::NAN, false), &value, op).unwrap(),
                    expected
                );
                assert_eq!(
                    compare(&value, &Value::Float(f64::NAN, false), op).unwrap(),
                    expected
                );
            }
        }
        for op in ops {
            assert_eq!(compare(&Value::Null, &numeric, op).unwrap(), None);
        }
    }

    /// 一个值在各种用法下可观察的结果：与 `other` 双向的六种比较、按身份的相等、四则运算（含结果、
    /// 报错与预算用量），以及作为 `in`、LIKE、text_match、几何的输入与作为列表元素时的结果。
    fn observe(value: &Value<'_>, other: &Value<'_>) -> Vec<String> {
        let mut out = Vec::new();
        let ops = [
            Comparison::Equal,
            Comparison::NotEqual,
            Comparison::Less,
            Comparison::LessEqual,
            Comparison::Greater,
            Comparison::GreaterEqual,
        ];
        let error = |e: EngineError| e.to_string();
        for op in ops {
            out.push(format!("{:?}", compare(value, other, op).map_err(error)));
            out.push(format!("{:?}", compare(other, value, op).map_err(error)));
        }
        out.push(format!("{:?}", equal(value, other, true).map_err(error)));
        for op in ["+", "-", "*", "/"] {
            for (a, b) in [(value, other), (other, value)] {
                let mut budget = Budget::new(Limits {
                    value_bytes: 1 << 12,
                    int_bits: 256,
                });
                let result = outcome(arithmetic(op, a, b, &mut budget));
                out.push(format!("{op} {result:?} {}", budget.used()));
            }
        }
        out
    }
    fn observe_alone(value: &Value<'_>) -> Vec<String> {
        let mut out = Vec::new();
        let literals = [
            Literal::Int("1".into()),
            Literal::Int("-128".into()),
            Literal::Int("9223372036854775807".into()),
            Literal::Int("9223372036854775808".into()),
            Literal::Float(1.0),
            Literal::Float(-0.0),
            Literal::String("a".into()),
            Literal::String("\u{e000}".into()),
            Literal::String("中".into()),
            Literal::Bool(true),
        ];
        for literal in &literals {
            out.push(format!(
                "{:?}",
                membership(value, [literal]).map_err(|e| e.to_string())
            ));
        }
        out.push(format!(
            "{:?}",
            membership(value, &literals).map_err(|e| e.to_string())
        ));
        // 缓冲里留着上一行的内容，结果不受影响。
        let mut scratch = RowScratch {
            units: vec![7],
            token: vec![0x61, 0x62],
            reachable: vec![true; 3],
            next: vec![true; 5],
            points: Vec::new(),
        };
        if let Ok(Atom::Text(text)) = value.atom() {
            for pattern in ["", "%", "a%", "_", "%\u{e000}", "中_", "%a%b%", "%\n"] {
                let pattern = LikePattern::new(pattern);
                out.push(format!(
                    "like {}",
                    pattern.matches(
                        text.units_in(&mut scratch.units),
                        true,
                        (&mut scratch.reachable, &mut scratch.next)
                    )
                ));
            }
            for query in [
                "a 中 b",
                "😀 é",
                (0..20)
                    .map(|i| format!("w{i} "))
                    .collect::<String>()
                    .as_str(),
            ] {
                let query = crate::analyzer::TextQuery::new(query);
                out.push(format!(
                    "match {}",
                    query.matches(text.units_in(&mut scratch.units), &mut scratch.token)
                ));
            }
            out.push(format!("str {:?} len {}", text.as_str(), text.len()));
        }
        let mut budget = Budget::new(num::LIMITS);
        let shared = Shared::new(value.clone(), &mut budget)
            .map(|item| render(Value::List(Arc::new(vec![item]))));
        out.push(format!(
            "shared {:?} {}",
            shared.map_err(|e| e.to_string()),
            budget.used()
        ));
        out
    }

    /// `text` 写成含转义的 JSON 字符串原文（不含开引号、含闭引号）：偶数位的字符写成 `\uXXXX`（码位超出
    /// BMP 的写成代理对），其余照写，引号、反斜杠与控制字符总是转义。
    fn json_escaped(text: &str) -> String {
        let mut out = String::new();
        for (i, ch) in text.chars().enumerate() {
            if i % 2 == 0 || matches!(ch, '"' | '\\') || u32::from(ch) < 0x20 {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            } else {
                out.push(ch);
            }
        }
        out.push('"');
        out
    }

    /// 两种表示可以互换：整数的十进制文本与 `Integer::Small`、含转义的 JSON 字符串原文与借用的 `&str`，
    /// 在所有用法下结果、报错与预算用量都相同。新表示经 `column_value` 与 `unsigned` 得到，与求值时相同。
    #[test]
    fn integer_and_text_representations_are_interchangeable() {
        let mut rng = Rng(0x0046_0002);
        let mut ints = vec![
            0,
            1,
            -1,
            127,
            -128,
            32767,
            -32768,
            i64::from(i32::MAX),
            i64::from(i32::MIN),
            i64::MAX,
            i64::MIN,
            1 << 53,
            (1 << 53) + 1,
            -(1 << 53) - 1,
            3,
            2,
        ];
        ints.extend((0..150).map(|_| rng.below(u64::MAX) as i64));
        ints.extend((0..50).map(|_| rng.below(2000) as i64 - 1000));
        const ALPHABET: [&str; 16] = [
            "a",
            "b",
            "A",
            "w1",
            "%",
            "_",
            "\n",
            " ",
            "中",
            "é",
            "😀",
            "\u{fffd}",
            "\u{e000}",
            "\u{ffff}",
            "\u{10ffff}",
            "\u{7f}",
        ];
        let mut texts: Vec<String> = vec![String::new(), "a".into(), "\u{e000}".into()];
        texts.extend((0..200).map(|_| {
            (0..rng.below(5))
                .map(|_| *rng.pick(&ALPHABET))
                .collect::<String>()
        }));
        let int64 = ColumnData::Int64(ints.clone());
        let int8 = ColumnData::Int8(vec![i8::MIN, i8::MAX, 0]);
        let int16 = ColumnData::Int16(vec![i16::MIN, i16::MAX, 0]);
        let int32 = ColumnData::Int32(vec![i32::MIN, i32::MAX, 0]);
        let varchar = ColumnData::VarChar(texts.clone());
        let escaped: Vec<String> = texts.iter().map(|text| json_escaped(text)).collect();
        // (改前的表示, 现在的表示)
        let mut pairs: Vec<(Value<'_>, Value<'_>)> = Vec::new();
        for (i, v) in ints.iter().enumerate() {
            pairs.push((
                Value::Int(Cow::Owned(v.to_string())),
                column_value(&int64, i).unwrap(),
            ));
        }
        for (column, values) in [
            (&int8, [i8::MIN.into(), i8::MAX.into(), 0]),
            (&int16, [i16::MIN.into(), i16::MAX.into(), 0]),
            (&int32, [i32::MIN.into(), i32::MAX.into(), 0]),
        ] {
            for (i, v) in values.iter().enumerate() {
                let v: i64 = *v;
                pairs.push((
                    Value::Int(Cow::Owned(v.to_string())),
                    column_value(column, i).unwrap(),
                ));
            }
        }
        for u in [0, i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            pairs.push((Value::Int(Cow::Owned(u.to_string())), unsigned(u)));
        }
        // 文本：含转义的 JSON 字符串借用原文，与借用的 UTF-8 文本互换。
        for (i, raw) in escaped.iter().enumerate() {
            pairs.push((Value::Escaped(raw), column_value(&varchar, i).unwrap()));
        }
        for (old, new) in &pairs {
            assert!(!matches!(new, Value::Int(_)) || matches!(old, Value::Int(t) if t.len() >= 19));
        }
        let units = |text: &str| -> Vec<u32> { text.chars().map(u32::from).collect() };
        let doc = decode(&units("[1, \"a\", 2.5, [3]]")).unwrap().unwrap();
        let root = doc.root;
        let others = vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Int(Cow::Borrowed("0")),
            Value::Int(Cow::Borrowed("-0")),
            Value::Int(Cow::Borrowed("9223372036854775808")),
            Value::Int(Cow::Borrowed("-9223372036854775809")),
            Value::Int(Cow::Borrowed("1000000000000000000000000000000")),
            Value::Integer(Integer::literal("-1000000000000000000000000000000").unwrap()),
            Value::Integer(Integer::Small(2)),
            Value::Float(0.0, false),
            Value::Float(-0.0, false),
            Value::Float(1.5, false),
            Value::Float(-127.5, false),
            Value::Float(f64::NAN, true),
            Value::Float(f64::NAN, false),
            Value::Float(f64::INFINITY, false),
            Value::Float(f64::NEG_INFINITY, false),
            Value::Float(9_223_372_036_854_775_808.0, false),
            Value::Float(-9_223_372_036_854_775_808.0, false),
            Value::Float(9_007_199_254_740_992.0, false),
            Value::Float(1e300, false),
            Value::Escaped("\\ud800\""),
            Value::Escaped("a\\udfff\""),
            Value::Escaped("\\ufffd\""),
            Value::Escaped("\\u0061\""),
            Value::Escaped("\\ud83d\\ude00\\n\""),
            Value::Str(Arc::new(vec![0xd800])),
            Value::Utf8("a"),
            Value::Utf8("\u{e000}"),
            Value::Utf8(""),
            Value::Str(Arc::new(units("ab"))),
            Value::Decoded(doc, root),
            Value::List(Arc::new(vec![Shared::Integer(Integer::Small(1))])),
        ];
        let mut checks = 0;
        for (old, new) in &pairs {
            assert_eq!(
                observe_alone(old),
                observe_alone(new),
                "{}",
                render(old.clone())
            );
            for other in &others {
                assert_eq!(
                    observe(old, other),
                    observe(new, other),
                    "{} vs {}",
                    render(old.clone()),
                    render(other.clone())
                );
                checks += 1;
            }
            // 两侧都换成新表示（UTF-8 对 UTF-8 按字节、Small 对 Small）。
            for _ in 0..20 {
                let (other_old, other_new) = rng.pick(&pairs);
                assert_eq!(
                    observe(old, other_old),
                    observe(new, other_new),
                    "{} vs {}",
                    render(old.clone()),
                    render(other_old.clone())
                );
                checks += 1;
            }
        }
        assert!(checks > 20_000, "{checks}");
    }
}
