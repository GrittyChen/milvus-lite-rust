//! 路径字符串按 CPython json.loads 解码；平面节点使深层值的解析与析构不占宿主调用栈。

use super::parser::PathPart;
use crate::error::{EngineError, Result};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Default)]
pub(super) struct JsonObject {
    entries: Vec<(Vec<u32>, usize)>,
    positions: HashMap<Vec<u32>, usize>,
}
impl JsonObject {
    fn with_capacity(entries: usize) -> Self {
        Self {
            entries: Vec::with_capacity(entries),
            positions: HashMap::with_capacity(entries),
        }
    }
    fn insert(&mut self, key: Vec<u32>, value: usize) {
        // Python 保留首次插入的键序，重复键只替换值。
        let index = *self
            .positions
            .entry(key.clone())
            .or_insert(self.entries.len());
        if index == self.entries.len() {
            self.entries.push((key, value));
        } else {
            self.entries[index].1 = value;
        }
    }
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
    pub(super) fn keys(&self) -> impl Iterator<Item = &Vec<u32>> {
        self.entries.iter().map(|(key, _)| key)
    }
    pub(super) fn get(&self, key: &[u32]) -> Option<usize> {
        self.positions.get(key).map(|&index| self.entries[index].1)
    }
}

#[derive(Debug)]
pub(super) enum JsonNode {
    Null,
    Bool(bool),
    Int(String),
    Float(f64, bool),
    String(Vec<u32>),
    List(Vec<usize>),
    Object(JsonObject),
}
#[derive(Debug)]
pub(super) struct Document {
    pub(super) nodes: Vec<JsonNode>,
    pub(super) root: usize,
}
enum Phase {
    Array(bool),
    Object(bool),
    After,
}
struct Frame {
    id: usize,
    phase: Phase,
}
struct Decoder<'a> {
    input: &'a [u32],
    at: usize,
    nodes: Vec<JsonNode>,
    /// 各容器（按开始的先后）的直接子项数，建容器时按它预留。
    children: std::slice::Iter<'a, usize>,
}

/// 解码前对输入的一遍宽松扫描：节点总数、容器的最大嵌套层数与各容器（按开始的先后）的直接子项数。
/// 解码按它一次预留节点表、栈与各容器，不随 push 增长（0046：过滤逐行解码容器时不 realloc）。
/// 输入不合法时这些数只是不准，只影响预留的大小，不影响解码结果。
struct Sizes {
    nodes: usize,
    depth: usize,
    children: Vec<usize>,
}

enum Token {
    Open,
    Close,
    Comma,
    Value,
}

/// 按结构记号逐个回调：字符串（含键）整段跳过并记为 `Value`，其余非空白字符各记一次 `Value`。
fn tokens(input: &[u32], mut visit: impl FnMut(Token)) {
    let mut at = 0;
    while let Some(&code) = input.get(at) {
        at += 1;
        match code {
            0x5b | 0x7b => visit(Token::Open),
            0x5d | 0x7d => visit(Token::Close),
            0x2c => visit(Token::Comma),
            0x20 | 0x0a | 0x0d | 0x09 | 0x3a => {}
            0x22 => {
                while let Some(&code) = input.get(at) {
                    at += if code == 0x5c { 2 } else { 1 };
                    if code == 0x22 {
                        break;
                    }
                }
                visit(Token::Value);
            }
            _ => visit(Token::Value),
        }
    }
}

impl Sizes {
    fn scan(input: &[u32]) -> Self {
        let (mut containers, mut depth, mut max) = (0, 0usize, 0);
        tokens(input, |token| match token {
            Token::Open => {
                containers += 1;
                depth += 1;
                max = max.max(depth);
            }
            Token::Close => depth = depth.saturating_sub(1),
            Token::Comma | Token::Value => {}
        });
        let mut children = vec![0; containers];
        // 栈上是尚未结束的容器：序号与是否已有内容。
        let mut stack: Vec<(usize, bool)> = Vec::with_capacity(max);
        let mut next = 0;
        tokens(input, |token| match token {
            Token::Open => {
                if let Some(top) = stack.last_mut() {
                    top.1 = true;
                }
                if next < containers && stack.len() < max {
                    stack.push((next, false));
                }
                next += 1;
            }
            Token::Value => {
                if let Some(top) = stack.last_mut() {
                    top.1 = true;
                }
            }
            Token::Comma => {
                if let Some(&(id, _)) = stack.last() {
                    children[id] += 1;
                }
            }
            Token::Close => {
                if let Some((id, filled)) = stack.pop() {
                    children[id] += usize::from(filled);
                }
            }
        });
        Self {
            nodes: 1 + children.iter().sum::<usize>(),
            depth: max,
            children,
        }
    }
}

impl Decoder<'_> {
    fn byte(&self) -> Option<u8> {
        self.input
            .get(self.at)
            .map(|code| u8::try_from(*code).unwrap_or(255))
    }
    fn white(&mut self) {
        while self
            .byte()
            .is_some_and(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t'))
        {
            self.at += 1;
        }
    }
    fn hex(&mut self) -> Option<u32> {
        let mut value = 0;
        for _ in 0..4 {
            let d = char::from(self.byte()?).to_digit(16)?;
            value = value * 16 + d;
            self.at += 1;
        }
        Some(value)
    }
    fn string(&mut self) -> Option<Vec<u32>> {
        if self.byte() != Some(b'"') {
            return None;
        }
        self.at += 1;
        // 码位数不超过到闭引号为止的输入长度，按它一次预留。
        let mut end = self.at;
        while let Some(&code) = self.input.get(end) {
            if code == 0x22 {
                break;
            }
            end += if code == 0x5c { 2 } else { 1 };
        }
        let mut out = Vec::with_capacity(end.min(self.input.len()) - self.at);
        loop {
            match self.byte()? {
                b'"' => {
                    self.at += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.at += 1;
                    let escape = self.byte()?;
                    self.at += 1;
                    let code = match escape {
                        b'"' => 34,
                        b'\\' => 92,
                        b'/' => 47,
                        b'b' => 8,
                        b'f' => 12,
                        b'n' => 10,
                        b'r' => 13,
                        b't' => 9,
                        b'u' => {
                            let first = self.hex()?;
                            if (0xd800..=0xdbff).contains(&first)
                                && self.input[self.at..].starts_with(&[92, 117])
                            {
                                let saved = self.at;
                                self.at += 2;
                                if let Some(second) = self.hex() {
                                    if (0xdc00..=0xdfff).contains(&second) {
                                        0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                                    } else {
                                        self.at = saved;
                                        first
                                    }
                                } else {
                                    self.at = saved;
                                    first
                                }
                            } else {
                                first
                            }
                        }
                        _ => return None,
                    };
                    out.push(code);
                }
                0..=31 => return None,
                _ => {
                    out.push(*self.input.get(self.at)?);
                    self.at += 1;
                }
            }
        }
    }
    fn atom(&mut self, depth: usize) -> Result<Option<(usize, Option<Phase>)>> {
        self.white();
        let Some(byte) = self.byte() else {
            return Ok(None);
        };
        let (node, phase) = match byte {
            b'[' | b'{' => {
                if depth >= MAX_DEPTH {
                    return Err(depth_error(byte == b'{'));
                }
                self.at += 1;
                let children = self.children.next().copied().unwrap_or(0);
                if byte == b'[' {
                    (
                        JsonNode::List(Vec::with_capacity(children)),
                        Some(Phase::Array(true)),
                    )
                } else {
                    (
                        JsonNode::Object(JsonObject::with_capacity(children)),
                        Some(Phase::Object(true)),
                    )
                }
            }
            b'"' => {
                let Some(text) = self.string() else {
                    return Ok(None);
                };
                (JsonNode::String(text), None)
            }
            _ => {
                let mut keyword = None;
                for (word, node) in [
                    ("null", JsonNode::Null),
                    ("true", JsonNode::Bool(true)),
                    ("false", JsonNode::Bool(false)),
                    ("NaN", JsonNode::Float(f64::NAN, true)),
                    ("Infinity", JsonNode::Float(f64::INFINITY, false)),
                    ("-Infinity", JsonNode::Float(f64::NEG_INFINITY, false)),
                ] {
                    if self.input[self.at..]
                        .iter()
                        .copied()
                        .take(word.len())
                        .eq(word.bytes().map(u32::from))
                    {
                        self.at += word.len();
                        keyword = Some(node);
                        break;
                    }
                }
                if let Some(node) = keyword {
                    (node, None)
                } else {
                    let start = self.at;
                    if self.byte() == Some(b'-') {
                        self.at += 1;
                    }
                    match self.byte() {
                        Some(b'0') => self.at += 1,
                        Some(b'1'..=b'9') => {
                            while self.byte().is_some_and(|b| b.is_ascii_digit()) {
                                self.at += 1;
                            }
                        }
                        _ => return Ok(None),
                    }
                    let mut float = false;
                    if self.byte() == Some(b'.') {
                        float = true;
                        self.at += 1;
                        let digits = self.at;
                        while self.byte().is_some_and(|b| b.is_ascii_digit()) {
                            self.at += 1;
                        }
                        if self.at == digits {
                            return Ok(None);
                        }
                    }
                    if matches!(self.byte(), Some(b'e' | b'E')) {
                        float = true;
                        self.at += 1;
                        if matches!(self.byte(), Some(b'+' | b'-')) {
                            self.at += 1;
                        }
                        let digits = self.at;
                        while self.byte().is_some_and(|b| b.is_ascii_digit()) {
                            self.at += 1;
                        }
                        if self.at == digits {
                            return Ok(None);
                        }
                    }
                    // 数字只含 ASCII，每个码位一个字节，按长度一次预留。
                    let mut raw = String::with_capacity(self.at - start);
                    for &code in &self.input[start..self.at] {
                        let Some(ch) = char::from_u32(code) else {
                            return Ok(None);
                        };
                        raw.push(ch);
                    }
                    let node = if float {
                        let Ok(value) = raw.parse::<f64>() else {
                            return Ok(None);
                        };
                        JsonNode::Float(value, false)
                    } else {
                        if raw.trim_start_matches('-').len() > 4300 {
                            return Ok(None);
                        }
                        JsonNode::Int(raw)
                    };
                    (node, None)
                }
            }
        };
        let id = self.nodes.len();
        self.nodes.push(node);
        Ok(Some((id, phase)))
    }
}

/// `decode` 在第 9997 层容器处报 RecursionError（CPython 的默认递归上限减去调用栈上已有的帧）。
pub(crate) const MAX_DEPTH: usize = 9997;

fn depth_error(object: bool) -> EngineError {
    EngineError::invalid(format!(
        "maximum recursion depth exceeded while decoding a JSON {} from a unicode string",
        if object { "object" } else { "array" }
    ))
}

fn skip_white(b: &[u8], mut at: usize) -> usize {
    while matches!(b.get(at), Some(b' ' | b'\n' | b'\r' | b'\t')) {
        at += 1;
    }
    at
}

fn hex4(b: &[u8], at: usize) -> Option<u32> {
    let digits = b.get(at..at + 4)?;
    digits.iter().try_fold(0, |value, &d| {
        Some(value * 16 + char::from(d).to_digit(16)?)
    })
}

/// 一个 JSON 字符串的码位，转义与代理的处理与 [`Decoder::string`] 相同；文本须已校验。
#[derive(Clone)]
pub(super) struct Units<'a> {
    text: &'a str,
    at: usize,
}
impl Iterator for Units<'_> {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        let b = self.text.as_bytes();
        match *b.get(self.at)? {
            b'"' => {
                self.at += 1;
                None
            }
            b'\\' => {
                let escape = *b.get(self.at + 1)?;
                self.at += 2;
                Some(match escape {
                    b'"' => 34,
                    b'\\' => 92,
                    b'/' => 47,
                    b'b' => 8,
                    b'f' => 12,
                    b'n' => 10,
                    b'r' => 13,
                    b't' => 9,
                    b'u' => {
                        let first = hex4(b, self.at)?;
                        self.at += 4;
                        if (0xd800..=0xdbff).contains(&first)
                            && b.get(self.at..self.at + 2) == Some(b"\\u")
                            && let Some(second) = hex4(b, self.at + 2)
                            && (0xdc00..=0xdfff).contains(&second)
                        {
                            self.at += 6;
                            0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                        } else {
                            first
                        }
                    }
                    _ => return None,
                })
            }
            _ => {
                let ch = self.text.get(self.at..)?.chars().next()?;
                self.at += ch.len_utf8();
                Some(u32::from(ch))
            }
        }
    }
}

/// 按 [`decode`] 的文法校验整份文本，不分配：无效为 `Ok(false)`，嵌套过深与 `decode` 报同样的错误。
///
/// 在 UTF-8 字节上扫描与 `decode` 按码位扫描等价：`Decoder::byte` 给出的非 ASCII 值（码位 ≥ 0x80，
/// 超过 255 的读作 255）与非 ASCII 的 UTF-8 字节都 ≥ 0x80，在字符串之外不匹配任何文法位置（十六进制
/// 数字也只认 ASCII），所以都无效；在字符串之内都原样接受。
/// 两边都是同一个从左到右的过程，「无效」与「过深」谁先出现，结论就由谁决定。
pub(super) fn check(text: &str) -> Result<bool> {
    enum Expect {
        Value,
        After,
        FirstItem,
        FirstKey,
        Key,
    }
    let b = text.as_bytes();
    // 每层打开的容器占一位，1 是对象。
    let mut objects = [0u64; MAX_DEPTH.div_ceil(64)];
    let mut depth = 0;
    let mut at = 0;
    let mut expect = Expect::Value;
    loop {
        at = skip_white(b, at);
        expect = match expect {
            Expect::Value => {
                let Some(&byte) = b.get(at) else {
                    return Ok(false);
                };
                match byte {
                    b'[' | b'{' => {
                        let object = byte == b'{';
                        if depth >= MAX_DEPTH {
                            return Err(depth_error(object));
                        }
                        let (word, bit) = (depth / 64, 1u64 << (depth % 64));
                        if object {
                            objects[word] |= bit;
                        } else {
                            objects[word] &= !bit;
                        }
                        depth += 1;
                        at += 1;
                        if object {
                            Expect::FirstKey
                        } else {
                            Expect::FirstItem
                        }
                    }
                    b'"' => match string_end(b, at) {
                        Some(end) => {
                            at = end;
                            Expect::After
                        }
                        None => return Ok(false),
                    },
                    _ => match scalar_end(b, at) {
                        Some(end) => {
                            at = end;
                            Expect::After
                        }
                        None => return Ok(false),
                    },
                }
            }
            Expect::After => {
                if depth == 0 {
                    return Ok(at == b.len());
                }
                let object = objects[(depth - 1) / 64] & (1 << ((depth - 1) % 64)) != 0;
                match b.get(at) {
                    Some(&close) if close == if object { b'}' } else { b']' } => {
                        depth -= 1;
                        at += 1;
                        Expect::After
                    }
                    Some(b',') => {
                        at += 1;
                        if object { Expect::Key } else { Expect::Value }
                    }
                    _ => return Ok(false),
                }
            }
            Expect::FirstItem if b.get(at) == Some(&b']') => {
                depth -= 1;
                at += 1;
                Expect::After
            }
            Expect::FirstItem => Expect::Value,
            Expect::FirstKey if b.get(at) == Some(&b'}') => {
                depth -= 1;
                at += 1;
                Expect::After
            }
            Expect::FirstKey | Expect::Key => {
                let Some(end) = (b.get(at) == Some(&b'"'))
                    .then(|| string_end(b, at))
                    .flatten()
                else {
                    return Ok(false);
                };
                at = skip_white(b, end);
                if b.get(at) != Some(&b':') {
                    return Ok(false);
                }
                at += 1;
                Expect::Value
            }
        };
    }
}

/// 校验从引号开始的字符串，返回闭合引号之后的位置。代理对是否合并不影响有效性：
/// 每个 `\u` 后面都必须是四位十六进制，合并只是一次读两个。
fn string_end(b: &[u8], mut at: usize) -> Option<usize> {
    at += 1;
    loop {
        match *b.get(at)? {
            b'"' => return Some(at + 1),
            b'\\' => {
                at += match *b.get(at + 1)? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => 2,
                    b'u' => {
                        hex4(b, at + 2)?;
                        6
                    }
                    _ => return None,
                };
            }
            0..=31 => return None,
            _ => at += 1,
        }
    }
}

const KEYWORDS: [&[u8]; 6] = [
    b"null",
    b"true",
    b"false",
    b"NaN",
    b"Infinity",
    b"-Infinity",
];

/// 关键字或数字的结束位置，规则与 `Decoder::atom` 相同。浮点文本总能由 `f64::from_str` 解析
/// （它的文法包含 JSON 的数字文法，超出范围得到无穷），所以这里不必解析。
fn scalar_end(b: &[u8], start: usize) -> Option<usize> {
    let rest = b.get(start..)?;
    if let Some(word) = KEYWORDS.iter().find(|word| rest.starts_with(word)) {
        return Some(start + word.len());
    }
    let digits = |mut at: usize| {
        while b.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        at
    };
    let sign = usize::from(rest.first() == Some(&b'-'));
    let mut at = start + sign;
    match b.get(at)? {
        b'0' => at += 1,
        b'1'..=b'9' => at = digits(at),
        _ => return None,
    }
    let integer_end = at;
    if b.get(at) == Some(&b'.') {
        let end = digits(at + 1);
        if end == at + 1 {
            return None;
        }
        at = end;
    }
    if matches!(b.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(b.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let end = digits(at);
        if end == at {
            return None;
        }
        at = end;
    }
    if at == integer_end && at - start - sign > 4300 {
        return None;
    }
    Some(at)
}

/// 已校验文本里一个值的结束位置；`at` 指向值的第一个字节。
fn value_end(b: &[u8], at: usize) -> usize {
    let skip_string = |mut at: usize| {
        at += 1;
        while let Some(&c) = b.get(at) {
            match c {
                b'"' => return at + 1,
                b'\\' => at += 2,
                _ => at += 1,
            }
        }
        at
    };
    match b.get(at) {
        Some(b'"') => skip_string(at),
        Some(b'[' | b'{') => {
            let mut depth = 0usize;
            let mut at = at;
            while let Some(&c) = b.get(at) {
                match c {
                    b'"' => {
                        at = skip_string(at);
                        continue;
                    }
                    b'[' | b'{' => depth += 1,
                    b']' | b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return at + 1;
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
            at
        }
        _ => {
            let mut at = at;
            while b
                .get(at)
                .is_some_and(|c| !matches!(c, b',' | b']' | b'}' | b' ' | b'\n' | b'\r' | b'\t'))
            {
                at += 1;
            }
            at
        }
    }
}

/// 已校验文本里列表各元素的起点。
pub(super) fn items(text: &str, at: usize) -> impl Iterator<Item = usize> + '_ {
    let b = text.as_bytes();
    let mut next = (b.get(at) == Some(&b'['))
        .then(|| skip_white(b, at + 1))
        .filter(|&at| b.get(at) != Some(&b']'));
    std::iter::from_fn(move || {
        let at = next?;
        let end = skip_white(b, value_end(b, at));
        next = (b.get(end) == Some(&b',')).then(|| skip_white(b, end + 1));
        Some(at)
    })
}

/// 已校验文本里对象的各项：键所占的文本（含引号）与值的起点。
fn entries(text: &str, at: usize) -> impl Iterator<Item = (&str, usize)> + '_ {
    let b = text.as_bytes();
    let mut next = (b.get(at) == Some(&b'{'))
        .then(|| skip_white(b, at + 1))
        .filter(|&at| b.get(at) == Some(&b'"'));
    std::iter::from_fn(move || {
        let key = next?;
        let key_end = value_end(b, key);
        let value = skip_white(b, skip_white(b, key_end) + 1);
        let end = skip_white(b, value_end(b, value));
        next = (b.get(end) == Some(&b',')).then(|| skip_white(b, end + 1));
        Some((text.get(key..key_end)?, value))
    })
}

/// 编译期转好的一级路径：键同时备有 `String`（查已解析的动态字段）与码位（查解码后的文档）；
/// 下标先解析，不是非负整数的记为 `None`，取值时得到 None，与逐行解析的结果相同。
#[derive(Debug)]
pub(super) enum PathStep {
    Key(String, Vec<u32>),
    Index(Option<usize>),
}
impl PathStep {
    pub(super) fn new(part: &PathPart) -> Self {
        match part {
            PathPart::Key(key) => Self::Key(key.clone(), key.chars().map(u32::from).collect()),
            PathPart::Index(index) => Self::Index(index.parse().ok()),
        }
    }
}

/// 已校验文本里的一个字符串（含引号）的值是否等于 `key`。不含转义时原文就是它的值，直接比较字节；
/// 否则按码位比较。
fn string_is(raw: &str, key: &str) -> bool {
    let inner = &raw.as_bytes()[1..raw.len() - 1];
    if inner.contains(&b'\\') {
        Units { text: raw, at: 1 }.eq(key.chars().map(u32::from))
    } else {
        inner == key.as_bytes()
    }
}

/// 在已校验的文本里按路径定位，返回值的起点。与解码后逐级取值相同：对象取键最后一次出现的值，
/// 缺键、下标越界或不是非负整数、中途遇到非容器都是 `None`。
pub(super) fn locate(text: &str, steps: &[PathStep]) -> Option<usize> {
    let mut at = skip_white(text.as_bytes(), 0);
    for step in steps {
        at = match step {
            PathStep::Key(key, _) => {
                entries(text, at)
                    .filter(|&(raw, _)| string_is(raw, key))
                    .last()?
                    .1
            }
            PathStep::Index(index) => items(text, at).nth((*index)?)?,
        };
    }
    Some(at)
}

/// 已校验文本中一个值的取值形式；容器只给出它所占的文本。
pub(super) enum Leaf<'a> {
    Null,
    Bool(bool),
    Int(&'a str),
    Float(f64, bool),
    /// 不含转义的字符串：原文（不含引号）就是它的值。
    Str(&'a str),
    /// 含转义的字符串：开引号之后到闭引号（含）的原文，码位经 [`escaped_units`] 按需展开，可能含单个代理。
    Escaped(&'a str),
    List(&'a str),
    Object(&'a str),
}

pub(super) fn leaf(text: &str, at: usize) -> Result<Leaf<'_>> {
    let lost = || EngineError::Storage("validated JSON lost its value".into());
    let b = text.as_bytes();
    let raw = text.get(at..value_end(b, at)).ok_or_else(lost)?;
    Ok(match b.get(at).ok_or_else(lost)? {
        b'"' => match raw.get(1..raw.len() - 1) {
            Some(inner) if !inner.contains('\\') => Leaf::Str(inner),
            _ => Leaf::Escaped(raw.get(1..).ok_or_else(lost)?),
        },
        b'[' => Leaf::List(raw),
        b'{' => Leaf::Object(raw),
        _ => match raw {
            "null" => Leaf::Null,
            "true" => Leaf::Bool(true),
            "false" => Leaf::Bool(false),
            "NaN" => Leaf::Float(f64::NAN, true),
            "Infinity" => Leaf::Float(f64::INFINITY, false),
            "-Infinity" => Leaf::Float(f64::NEG_INFINITY, false),
            _ if raw.contains(['.', 'e', 'E']) => {
                Leaf::Float(raw.parse().map_err(|_| lost())?, false)
            }
            _ => Leaf::Int(raw),
        },
    })
}

/// [`Leaf::Escaped`] 的码位。
pub(super) fn escaped_units(raw: &str) -> Units<'_> {
    Units { text: raw, at: 0 }
}

/// 已校验文本中的一段容器按 `decode` 解码：一段合法 JSON 单独解码，与它在整份文档中的子树相同，
/// 嵌套更浅，不会触及深度上限。
pub(super) fn decode_segment(segment: &str) -> Result<Arc<Document>> {
    let mut input = Vec::with_capacity(segment.chars().count());
    input.extend(segment.chars().map(u32::from));
    decode(&input)?.ok_or_else(|| EngineError::Storage("validated JSON failed to decode".into()))
}

pub(super) fn decode(input: &[u32]) -> Result<Option<Arc<Document>>> {
    let sizes = Sizes::scan(input);
    let mut decoder = Decoder {
        input,
        at: 0,
        nodes: Vec::with_capacity(sizes.nodes),
        children: sizes.children.iter(),
    };
    let Some((root, phase)) = decoder.atom(0)? else {
        return Ok(None);
    };
    let mut stack = Vec::with_capacity(sizes.depth);
    if let Some(phase) = phase {
        stack.push(Frame { id: root, phase });
    }
    while let Some(frame) = stack.last_mut() {
        decoder.white();
        let id = frame.id;
        let object = matches!(decoder.nodes[id], JsonNode::Object(_));
        let key = match frame.phase {
            Phase::After => {
                if decoder.byte() == Some(if object { b'}' } else { b']' }) {
                    decoder.at += 1;
                    stack.pop();
                    continue;
                }
                if decoder.byte() != Some(b',') {
                    return Ok(None);
                }
                decoder.at += 1;
                frame.phase = if object {
                    Phase::Object(false)
                } else {
                    Phase::Array(false)
                };
                continue;
            }
            Phase::Array(first) => {
                if first && decoder.byte() == Some(b']') {
                    decoder.at += 1;
                    stack.pop();
                    continue;
                }
                None
            }
            Phase::Object(first) => {
                if first && decoder.byte() == Some(b'}') {
                    decoder.at += 1;
                    stack.pop();
                    continue;
                }
                let Some(key) = decoder.string() else {
                    return Ok(None);
                };
                decoder.white();
                if decoder.byte() != Some(b':') {
                    return Ok(None);
                }
                decoder.at += 1;
                Some(key)
            }
        };
        frame.phase = Phase::After;
        let Some((child, phase)) = decoder.atom(stack.len())? else {
            return Ok(None);
        };
        match &mut decoder.nodes[id] {
            JsonNode::List(values) => values.push(child),
            JsonNode::Object(values) => {
                let Some(key) = key else {
                    return Err(EngineError::Storage("JSON object parser lost key".into()));
                };
                values.insert(key, child);
            }
            _ => {
                return Err(EngineError::Storage(
                    "JSON container parser lost parent".into(),
                ));
            }
        }
        if let Some(phase) = phase {
            stack.push(Frame { id: child, phase });
        }
    }
    decoder.white();
    Ok((decoder.at == input.len()).then(|| {
        Arc::new(Document {
            nodes: decoder.nodes,
            root,
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_object_keeps_key_order_and_last_duplicate_value() {
        let mut raw = String::from("{");
        for i in 0..10_000 {
            raw.push_str(&format!("\"key{i}\":{i},"));
        }
        raw.push_str("\"key0\":-1,\"\\ud800\":1,\"\\ud800\":2}");
        let doc = decode(&raw.chars().map(u32::from).collect::<Vec<_>>())
            .unwrap()
            .unwrap();
        let JsonNode::Object(object) = &doc.nodes[doc.root] else {
            panic!("object root");
        };
        assert_eq!(object.len(), 10_001);
        for (i, key) in object.keys().take(10_000).enumerate() {
            assert_eq!(
                *key,
                format!("key{i}").chars().map(u32::from).collect::<Vec<_>>()
            );
            let JsonNode::Int(value) = &doc.nodes[object.get(key).unwrap()] else {
                panic!("integer value");
            };
            assert_eq!(value, &if i == 0 { "-1".into() } else { i.to_string() });
        }
        assert_eq!(object.keys().last().unwrap(), &[0xd800]);
        assert!(matches!(&doc.nodes[object.get(&[0xd800]).unwrap()], JsonNode::Int(n) if n == "2"));
        assert!(object.get(&[0xdc00]).is_none());
    }
}

/// `analyzer_params` 文本的处理结果，判定规则见 [`classify_analyzer_params`]。
#[derive(Debug, PartialEq)]
pub enum AnalyzerParams {
    /// 3.x 当作没有设置：解析失败、null 或空对象。
    Unset,
    /// 其余假值（`0`、`""`、`[]`、`false` 等）：不保存、不回显，但 BM25 输入字段的 `create_analyzer`
    /// 拿到的是这个原值并报错（0031）。
    Falsy(serde_json::Value),
    Keep(serde_json::Value),
    /// 3.x 能接受，但无法写成本实现重开时读得回的严格 JSON。
    Unrepresentable,
}

/// `schema.json` 的字段比 `analyzer_params` 多包三层，serde_json 的递归上限在文件里只留下 124 层。
const MAX_ANALYZER_PARAMS_DEPTH: usize = 124;
/// 函数参数比 `analyzer_params` 再多包一层（`functions[i].params`）。
const MAX_FUNCTION_PARAM_DEPTH: usize = 123;

fn exceeds_strict_json(value: &serde_json::Value, depth: usize, limit: usize) -> bool {
    use serde_json::Value;
    match value {
        Value::Number(n) => {
            crate::pyjson::json_float_text(&n.to_string()).is_some_and(f64::is_infinite)
        }
        Value::Array(items) => {
            depth == limit
                || items
                    .iter()
                    .any(|v| exceeds_strict_json(v, depth + 1, limit))
        }
        Value::Object(entries) => {
            depth == limit
                || entries
                    .values()
                    .any(|v| exceeds_strict_json(v, depth + 1, limit))
        }
        _ => false,
    }
}

/// 3.x 的建表翻译：`json.loads` 成功且为真值才保存，`JSONDecodeError` / `ValueError` 当作没有设置。
/// 判定用 Python 语义的解码器，取值用 serde_json，两者的分歧都落在 [`AnalyzerParams::Unrepresentable`]。
pub fn classify_analyzer_params(text: &str) -> AnalyzerParams {
    let input: Vec<u32> = text.chars().map(u32::from).collect();
    match decode(&input) {
        Ok(Some(_)) => {}
        Ok(None) => return AnalyzerParams::Unset,
        // 只有递归深度错误，3.x 没有捕获它。
        Err(_) => return AnalyzerParams::Unrepresentable,
    }
    let Ok(value) = crate::json_text::value_str(text) else {
        return AnalyzerParams::Unrepresentable;
    };
    if !crate::pyjson::python_truthy(&value) {
        match value {
            serde_json::Value::Null | serde_json::Value::Object(_) => AnalyzerParams::Unset,
            falsy => AnalyzerParams::Falsy(falsy),
        }
    } else if exceeds_strict_json(&value, 0, MAX_ANALYZER_PARAMS_DEPTH) {
        AnalyzerParams::Unrepresentable
    } else {
        AnalyzerParams::Keep(value)
    }
}

/// 一个函数参数的 `json.loads` 结果（3.x `_decode_function`）。
#[derive(Debug, PartialEq)]
pub enum FunctionParam {
    /// 解析失败，保留原字符串。
    Raw,
    Value(serde_json::Value),
    /// 3.x 能接受，但无法写成本实现重开时读得回的严格 JSON（0029 的登记同样适用）。
    Unrepresentable,
}

pub fn classify_function_param(text: &str) -> FunctionParam {
    let input: Vec<u32> = text.chars().map(u32::from).collect();
    match decode(&input) {
        Ok(Some(_)) => {}
        Ok(None) => return FunctionParam::Raw,
        Err(_) => return FunctionParam::Unrepresentable,
    }
    match crate::json_text::value_str(text) {
        Ok(value) if !exceeds_strict_json(&value, 0, MAX_FUNCTION_PARAM_DEPTH) => {
            FunctionParam::Value(value)
        }
        _ => FunctionParam::Unrepresentable,
    }
}

#[cfg(test)]
mod analyzer_params_tests {
    use super::*;
    use crate::storage::schema_file::SchemaFile;
    use serde_json::json;

    fn nested(depth: usize, object_at: impl Fn(usize) -> bool, inner: &str) -> String {
        let mut text = inner.to_owned();
        for level in 0..depth {
            text = if object_at(level) {
                format!("{{\"k\":{text}}}")
            } else {
                format!("[{text}]")
            };
        }
        text
    }

    #[test]
    fn unset_when_python_rejects_or_value_is_falsy() {
        let wide = format!("{{\"a\":{}}}", "1".repeat(4301));
        for text in ["not json", "{\"a\":1} x", "{", &wide, "{}", "null"] {
            assert_eq!(
                classify_analyzer_params(text),
                AnalyzerParams::Unset,
                "{text}"
            );
        }
        for text in [
            "[]", "0", "-0", "0.0", "-0.0", "0e5", "1e-999", "-1e-999", "\"\"", "false",
        ] {
            assert!(
                matches!(classify_analyzer_params(text), AnalyzerParams::Falsy(_)),
                "{text}"
            );
        }
    }

    #[test]
    fn function_params_keep_text_python_rejects() {
        for text in ["x", "", "[1,", "{bad", " ", "1 2"] {
            assert_eq!(classify_function_param(text), FunctionParam::Raw, "{text}");
        }
        assert_eq!(
            classify_function_param(" 2 "),
            FunctionParam::Value(json!(2))
        );
        assert_eq!(
            classify_function_param("null"),
            FunctionParam::Value(json!(null))
        );
        assert_eq!(
            classify_function_param("{\"k\": [1, 2]}"),
            FunctionParam::Value(json!({"k": [1, 2]}))
        );
        for text in ["NaN", "[Infinity]", "1e999", "\"\\ud800\""] {
            assert_eq!(
                classify_function_param(text),
                FunctionParam::Unrepresentable,
                "{text}"
            );
        }
    }

    /// 函数参数能保存的最深嵌套正好是 `schema.json` 重开时读得回的深度。
    #[test]
    fn function_param_depth_matches_schema_file() {
        use crate::schema::{CollectionSchema, DataType, FieldSchema, Function};
        let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let roundtrip = |value: serde_json::Value| {
            let schema = CollectionSchema {
                fields: vec![FieldSchema::new("v", DataType::FloatVector)],
                functions: vec![Function {
                    name: "f".into(),
                    function_type: 1,
                    input_field_names: vec![],
                    output_field_names: vec![],
                    params: serde_json::Map::from_iter([("p".to_owned(), value)]),
                }],
                ..Default::default()
            };
            let bytes = SchemaFile::from_core("c", &schema).to_bytes().unwrap();
            SchemaFile::parse(&bytes).is_ok()
        };
        let FunctionParam::Value(deepest) =
            classify_function_param(&nested(MAX_FUNCTION_PARAM_DEPTH))
        else {
            panic!("depth {MAX_FUNCTION_PARAM_DEPTH} should be kept");
        };
        assert!(roundtrip(deepest));
        assert_eq!(
            classify_function_param(&nested(MAX_FUNCTION_PARAM_DEPTH + 1)),
            FunctionParam::Unrepresentable
        );
        let too_deep = crate::json_text::value_str(&nested(MAX_FUNCTION_PARAM_DEPTH + 1)).unwrap();
        assert!(!roundtrip(too_deep));
    }

    #[test]
    fn keeps_any_truthy_json_in_input_order() {
        let keep = |text| match classify_analyzer_params(text) {
            AnalyzerParams::Keep(value) => value,
            other => panic!("{text}: {other:?}"),
        };
        assert_eq!(keep("[1]"), json!([1]));
        assert_eq!(keep("\"x\""), json!("x"));
        assert_eq!(keep("true"), json!(true));
        assert_eq!(keep("5"), json!(5));
        let wide = "1".repeat(400);
        assert_eq!(keep(&wide).to_string(), wide);
        let duplicate = keep("{\"b\":1,\"a\":2,\"b\":3}");
        assert_eq!(
            crate::pyjson::dumps_unsorted(&duplicate),
            "{\"b\": 3, \"a\": 2}"
        );
        assert_eq!(
            crate::pyjson::dumps_unsorted(&keep("{\"z\":1.0,\"y\":\"中\",\"x\":[1e5,null]}")),
            "{\"z\": 1.0, \"y\": \"\\u4e2d\", \"x\": [100000.0, null]}"
        );
    }

    #[test]
    fn rejects_values_strict_json_cannot_hold() {
        for text in [
            "NaN",
            "Infinity",
            "-Infinity",
            "{\"x\": NaN}",
            "[Infinity]",
            "1e999",
            "{\"x\":-1e999}",
            "\"\\ud800\"",
            "{\"x\":\"\\ud800\"}",
        ] {
            assert_eq!(
                classify_analyzer_params(text),
                AnalyzerParams::Unrepresentable,
                "{text}"
            );
        }
        assert_eq!(
            classify_analyzer_params(&"[".repeat(20000)),
            AnalyzerParams::Unrepresentable
        );
    }

    #[test]
    fn deep_values_are_kept_only_while_schema_json_can_reopen() {
        let shapes: [&dyn Fn(usize) -> bool; 3] = [&|_| false, &|_| true, &|level| level % 2 == 0];
        for shape in shapes {
            for inner in ["1", "[]", "{}"] {
                // 最内层的空容器也算一层。
                let extra = usize::from(inner != "1");
                let text = nested(124 - extra, shape, inner);
                let AnalyzerParams::Keep(value) = classify_analyzer_params(&text) else {
                    panic!("depth 124 rejected: {inner}");
                };
                let mut field =
                    crate::schema::FieldSchema::new("t", crate::schema::DataType::Int64);
                field.is_primary = true;
                field.analyzer_params = Some(value.clone());
                let mut vector =
                    crate::schema::FieldSchema::new("v", crate::schema::DataType::FloatVector);
                vector.dim = Some(2);
                let schema = crate::schema::CollectionSchema {
                    fields: vec![field, vector],
                    ..Default::default()
                };
                let bytes = SchemaFile::from_core("c", &schema).to_bytes().unwrap();
                let reopened = SchemaFile::parse(&bytes).unwrap().to_core().unwrap();
                assert_eq!(reopened.fields[0].analyzer_params, Some(value));
                assert_eq!(
                    classify_analyzer_params(&nested(125 - extra, shape, inner)),
                    AnalyzerParams::Unrepresentable
                );
            }
        }
    }

    /// serde_json 的数字私有键在用户数据里只是普通键：原样保留，写进 schema.json 后重开读回相同的值。
    #[test]
    fn private_number_key_round_trips_through_schema_file() {
        for text in [
            "{\"$serde_json::private::Number\":\"1\"}",
            "{\"x\":{\"$serde_json::private::Number\":\"1e5\"}}",
            "{\"$serde_json::private::Number\":2,\"y\":1}",
            "{\"y\":1,\"$serde_json::private::Number\":\"abc\"}",
        ] {
            let AnalyzerParams::Keep(value) = classify_analyzer_params(text) else {
                panic!("{text} rejected");
            };
            assert_eq!(crate::pyjson::dumps_unsorted(&value).replace(' ', ""), text);
            let mut field = crate::schema::FieldSchema::new("t", crate::schema::DataType::VarChar);
            field.max_length = Some(8);
            field.enable_analyzer = true;
            field.analyzer_params = Some(value.clone());
            let mut pk = crate::schema::FieldSchema::new("id", crate::schema::DataType::Int64);
            pk.is_primary = true;
            let mut vector =
                crate::schema::FieldSchema::new("v", crate::schema::DataType::FloatVector);
            vector.dim = Some(2);
            let schema = crate::schema::CollectionSchema {
                fields: vec![pk, field, vector],
                ..Default::default()
            };
            let bytes = SchemaFile::from_core("c", &schema).to_bytes().unwrap();
            let reopened = SchemaFile::parse(&bytes).unwrap().to_core().unwrap();
            assert_eq!(reopened.fields[1].analyzer_params, Some(value), "{text}");
        }
    }

    #[test]
    fn syntax_errors_stay_unset_at_any_depth() {
        assert_eq!(
            classify_analyzer_params(&"[".repeat(5000)),
            AnalyzerParams::Unset
        );
    }
}
