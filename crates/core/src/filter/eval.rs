//! S1 先绑定 schema，再按列遍历已发布的有效位；不在读取时重新判定主键版本。
use super::dynamic::{ColumnRef, ColumnSet, Strings};
use super::parser::{self, Ast, Kind, Literal};
use crate::data::ColumnData;
use crate::error::{EngineError, Result, py_repr, py_repr_list};
use crate::schema::{CollectionSchema, DataType};
use crate::storage::visibility::SourceBits;

#[derive(Debug, Clone)]
pub(super) enum Operand {
    Column(usize),
    /// TIMESTAMPTZ 列（UTC 微秒的 Int64）：只在布尔树的求值中出现，用来区分时间戳与普通整数。
    Timestamp(usize),
    Dynamic(String),
    Literal(Literal),
    /// 读不到的字段，值是空值：[`super::RowFilter`] 读真实 meta 时用它挡住其余动态字段。
    Absent,
}
#[derive(Debug, Clone)]
pub(super) enum Term {
    Compare {
        op: Comparison,
        left: Operand,
        right: Operand,
    },
    In {
        operand: Operand,
        values: Vec<Literal>,
    },
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

impl Comparison {
    pub(super) fn parse(op: &str) -> Result<Self> {
        match op {
            "==" => Ok(Self::Equal),
            "!=" => Ok(Self::NotEqual),
            "<" => Ok(Self::Less),
            "<=" => Ok(Self::LessEqual),
            ">" => Ok(Self::Greater),
            ">=" => Ok(Self::GreaterEqual),
            _ => Err(unsupported()),
        }
    }

    pub(super) fn reversed(self) -> Self {
        match self {
            Self::Less => Self::Greater,
            Self::LessEqual => Self::GreaterEqual,
            Self::Greater => Self::Less,
            Self::GreaterEqual => Self::LessEqual,
            other => other,
        }
    }
}
/// 主键 `in` 预构查找表（编译期一次性建立，避免逐块构造 `HashSet` 与重复排序）。
#[derive(Debug)]
pub(super) enum PkInKeys {
    IntBits { min: i64, span: u64, bits: Vec<u64> },
    Ints(Vec<i64>),
    Strings(Vec<String>),
}

const PK_IN_BITMAP_SPAN: u64 = 1 << 16;

impl PkInKeys {
    fn prepare(column: usize, values: &[Literal], schema: &CollectionSchema) -> Option<Self> {
        let field = schema.fields.get(column)?;
        if field.nullable {
            return None;
        }
        match field.data_type {
            DataType::Int64 => {
                let mut keys = Vec::with_capacity(values.len());
                for lit in values {
                    let Literal::Int(text) = lit else {
                        return None;
                    };
                    keys.push(text.parse::<i64>().ok()?);
                }
                keys.sort_unstable();
                keys.dedup();
                match (keys.first(), keys.last()) {
                    (Some(&min), Some(&max)) if max.abs_diff(min) < PK_IN_BITMAP_SPAN => {
                        let span = max.abs_diff(min) + 1;
                        let mut bits = vec![0_u64; span.div_ceil(64) as usize];
                        for &key in &keys {
                            let offset = key.abs_diff(min);
                            bits[(offset >> 6) as usize] |= 1_u64 << (offset & 63);
                        }
                        Some(Self::IntBits { min, span, bits })
                    }
                    _ => Some(Self::Ints(keys)),
                }
            }
            DataType::VarChar => {
                let mut keys = Vec::with_capacity(values.len());
                for lit in values {
                    let Literal::String(text) = lit else {
                        return None;
                    };
                    keys.push(text.clone());
                }
                keys.sort_unstable();
                keys.dedup();
                Some(Self::Strings(keys))
            }
            _ => None,
        }
    }
}

/// 0050 支柱 3：单个数据源的组合预筛 / 跳过列式一相执行模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreScreenMode {
    /// 跳过必回退的列式一相，在源内全部存活行上直接走完整 Python 树。
    SkipColumnarFull,
    /// 模式 A：全量标量预筛（含前缀与后缀）+ 残余合取项 Python 求值。
    ModeA,
    /// 模式 B：仅严格非空前缀预筛 + 残余合取项 Python 求值。
    ModeB,
}

#[derive(Debug)]
pub(crate) struct Predicate {
    pub(super) terms: Vec<Term>,
    pub(super) pk_in: Option<(usize, PkInKeys)>,
    pub(super) s1_error_free: bool,
    pub(super) field_names: Option<Vec<String>>,
    pub(super) tree: Option<super::tree::Tree>,
}

/// 解析器产出的每种表达式都有求值路线；这个错误只留给各路线里「形状不该出现」的防御分支。
pub(super) fn unsupported() -> EngineError {
    EngineError::unsupported(
        "filter expressions",
        "this expression form is not supported",
    )
}

pub(super) fn compatible(a: &str, b: &str) -> bool {
    a == b
        || a == "dynamic"
        || b == "dynamic"
        || matches!((a, b), ("int", "float") | ("float", "int"))
}
pub(super) fn sem(dtype: DataType) -> Option<&'static str> {
    match dtype {
        DataType::Bool => Some("bool"),
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => Some("int"),
        DataType::Float | DataType::Double => Some("float"),
        DataType::VarChar => Some("string"),
        // 原文按字符串存储，但语义类型独立：只能与另一个 GEOMETRY 字段比较（3.x `SEM_GEOMETRY`）。
        DataType::Geometry => Some("geometry"),
        _ => None,
    }
}

// difflib.SequenceMatcher 的最长连续匹配块分割；字段名很短，无需引入通用字符串相似度依赖。
fn ratio(a: &str, b: &str) -> f64 {
    let (alen, blen) = (a.chars().count(), b.chars().count());
    if alen + blen > 0 && 2.0 * alen.min(blen) as f64 / ((alen + blen) as f64) < 0.6 {
        return 0.0;
    }
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let mut matched = 0;
    let mut frequencies = std::collections::HashMap::new();
    for &c in &b {
        *frequencies.entry(c).or_insert(0usize) += 1;
    }
    let popular =
        |c: char| b.len() >= 200 && frequencies.get(&c).is_some_and(|n| *n > b.len() / 100 + 1);
    let mut stack = vec![(0, a.len(), 0, b.len())];
    while let Some((alo, ahi, blo, bhi)) = stack.pop() {
        let (mut ai, mut bi, mut size) = (alo, blo, 0);
        let mut previous = vec![0; bhi - blo + 1];
        for (i, value) in a.iter().enumerate().take(ahi).skip(alo) {
            let mut next = vec![0; bhi - blo + 1];
            for j in blo..bhi {
                if *value == b[j] && !popular(b[j]) {
                    let n = previous[j - blo] + 1;
                    next[j - blo + 1] = n;
                    if n > size {
                        (ai, bi, size) = (i + 1 - n, j + 1 - n, n);
                    }
                }
            }
            previous = next;
        }
        while ai > alo && bi > blo && a[ai - 1] == b[bi - 1] {
            ai -= 1;
            bi -= 1;
            size += 1;
        }
        while ai + size < ahi && bi + size < bhi && a[ai + size] == b[bi + size] {
            size += 1;
        }
        if size > 0 {
            matched += size;
            if alo < ai && blo < bi {
                stack.push((alo, ai, blo, bi));
            }
            if ai + size < ahi && bi + size < bhi {
                stack.push((ai + size, ahi, bi + size, bhi));
            }
        }
    }
    2.0 * matched as f64 / (a.len() + b.len()) as f64
}
pub(super) fn field_error(
    name: &str,
    pos: usize,
    source: &str,
    schema: &CollectionSchema,
) -> EngineError {
    let reserved = matches!(name, "_seq" | "_partition" | "$meta");
    let message = if reserved {
        format!(
            "reserved field {} cannot be used in filter expressions",
            py_repr(name)
        )
    } else {
        format!("unknown field {}", py_repr(name))
    };
    field_diagnostic(&message, name, pos, source, schema)
}
pub(super) fn field_diagnostic(
    message: &str,
    name: &str,
    pos: usize,
    source: &str,
    schema: &CollectionSchema,
) -> EngineError {
    let mut names: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
    names.sort();
    let mut tail = format!("available fields: {}", py_repr_list(names.iter().copied()));
    let best = names
        .iter()
        .map(|n| (ratio(n, name), *n))
        .filter(|(r, _)| *r >= 0.6)
        .max_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)));
    if let Some((_, best)) = best {
        tail.push_str(&format!("\ndid you mean {}?", py_repr(best)));
    }
    parser::diagnostic(message, source, pos, name.chars().count(), Some(&tail))
}
pub(super) fn describe(ast: &Ast, id: usize, t: &str) -> String {
    match &ast.nodes[id].kind {
        Kind::Field(name) => format!("{t} (field {})", py_repr(name)),
        _ => t.to_owned(),
    }
}

impl Predicate {
    #[cfg(test)]
    pub(crate) fn compile(source: &str, schema: &CollectionSchema) -> Result<Self> {
        Self::from_parsed(&super::ParsedFilter::parse(source)?, schema)
    }

    pub(crate) fn from_parsed(
        parsed: &super::ParsedFilter,
        schema: &CollectionSchema,
    ) -> Result<Self> {
        let source = parsed.source.as_str();
        let Some(ast) = &parsed.ast else {
            return Ok(Self {
                terms: Vec::new(),
                pk_in: None,
                s1_error_free: true,
                field_names: None,
                tree: None,
            });
        };
        if !super::tree::legacy_shape(ast, schema) {
            let tree = super::tree::Tree::compile(parsed, schema)?;
            return Ok(Self {
                terms: Vec::new(),
                pk_in: None,
                s1_error_free: false,
                field_names: Some(schema.fields.iter().map(|f| f.name.clone()).collect()),
                tree: Some(tree),
            });
        }
        for node in &ast.nodes {
            if let Kind::And(ids) = &node.kind
                && ids.iter().any(|&id| match &ast.nodes[id].kind {
                    Kind::Lit(Literal::Bool(_)) => true,
                    Kind::Field(name) => schema
                        .fields
                        .iter()
                        .any(|f| &f.name == name && f.data_type == DataType::Bool),
                    _ => false,
                })
            {
                return Err(unsupported());
            }
            if let Kind::Cmp(_, a, b) = &node.kind
                && matches!(
                    (&ast.nodes[*a].kind, &ast.nodes[*b].kind),
                    (
                        Kind::Field(_) | Kind::Meta(_),
                        Kind::Field(_) | Kind::Meta(_)
                    ) | (Kind::Lit(_), Kind::Lit(_))
                )
            {
                return Err(unsupported());
            }
            if let Kind::Field(name) = &node.kind {
                if schema.enable_dynamic_field
                    && !matches!(name.as_str(), "_seq" | "_partition" | "$meta")
                    && !schema.fields.iter().any(|f| &f.name == name)
                {
                    continue;
                }
                if schema
                    .fields
                    .iter()
                    .find(|f| &f.name == name)
                    .is_some_and(|f| {
                        matches!(
                            f.data_type,
                            DataType::Json | DataType::FloatVector | DataType::SparseFloatVector
                        )
                    })
                {
                    return Err(unsupported());
                }
            }
            if let Kind::In { field, negate, .. } = &node.kind {
                let dynamic = matches!(&ast.nodes[*field].kind, Kind::Meta(_))
                    || matches!(&ast.nodes[*field].kind, Kind::Field(name) if !matches!(name.as_str(), "_seq" | "_partition" | "$meta") && !schema.fields.iter().any(|f| &f.name == name));
                if *negate
                    || (!dynamic
                        && (!matches!(&ast.nodes[*field].kind, Kind::Field(name) if schema.fields.iter().any(|f| f.is_primary && &f.name == name))
                            || !std::ptr::eq(node, &ast.nodes[ast.root])))
                {
                    return Err(unsupported());
                }
            }
        }
        let mut types = vec![""; ast.nodes.len()];
        // and 必须在每个子表达式检查结束后立刻检查 bool，再访问下一个；不能全局后序扫描，
        // 否则 `age and missing > 1` 会把右侧未知字段错误放在左侧类型错误之前。
        let mut work = vec![(ast.root, 0_u8)];
        while let Some((id, stage)) = work.pop() {
            let node = &ast.nodes[id];
            if stage == 2 {
                let t = types[id];
                if t != "bool" {
                    return Err(parser::diagnostic(
                        &format!("operands of 'and' must be boolean, got {t}"),
                        source,
                        node.pos,
                        1,
                        None,
                    ));
                }
                continue;
            }
            if stage == 0 {
                match &node.kind {
                    Kind::Cmp(_, a, b) => {
                        work.extend([(id, 1), (*b, 0), (*a, 0)]);
                        continue;
                    }
                    Kind::In { field, list, .. } => {
                        work.extend([(id, 1), (*list, 0), (*field, 0)]);
                        continue;
                    }
                    Kind::And(ids) => {
                        work.push((id, 1));
                        for &child in ids.iter().rev() {
                            work.extend([(child, 2), (child, 0)]);
                        }
                        continue;
                    }
                    Kind::List(ids) => {
                        work.push((id, 1));
                        work.extend(ids.iter().rev().map(|&child| (child, 0)));
                        continue;
                    }
                    _ => {}
                }
            }
            let t = match &node.kind {
                Kind::Lit(lit) => lit.sem(),
                Kind::Meta(_) => {
                    if !schema.enable_dynamic_field {
                        return Err(field_diagnostic(
                            "$meta access requires schema enable_dynamic_field=True",
                            "$meta",
                            node.pos,
                            source,
                            schema,
                        ));
                    }
                    "dynamic"
                }
                Kind::Field(name) => {
                    if matches!(name.as_str(), "_seq" | "_partition" | "$meta") {
                        return Err(field_error(name, node.pos, source, schema));
                    }
                    let field = schema.fields.iter().find(|f| &f.name == name);
                    match field {
                        Some(field) => sem(field.data_type).ok_or_else(unsupported)?,
                        None if schema.enable_dynamic_field => "dynamic",
                        None => return Err(field_error(name, node.pos, source, schema)),
                    }
                }
                Kind::Cmp(op, left, right) => {
                    let (a, b) = (types[*left], types[*right]);
                    if !compatible(a, b) {
                        return Err(parser::diagnostic(
                            &format!("comparison '{op}' between incompatible types"),
                            source,
                            node.pos,
                            op.len(),
                            Some(&format!(
                                "left side is {}, right side is {}",
                                describe(ast, *left, a),
                                describe(ast, *right, b)
                            )),
                        ));
                    }
                    "bool"
                }
                Kind::And(ids) => {
                    for &id in ids {
                        let t = types[id];
                        if t != "bool" {
                            return Err(parser::diagnostic(
                                &format!("operands of 'and' must be boolean, got {t}"),
                                source,
                                ast.nodes[id].pos,
                                1,
                                None,
                            ));
                        }
                    }
                    "bool"
                }
                Kind::List(ids) => {
                    let first = ids.first().map_or("empty", |id| types[*id]);
                    for &id in ids.iter().skip(1) {
                        if !compatible(first, types[id]) {
                            return Err(parser::diagnostic(
                                &format!(
                                    "list elements must be of compatible types, got {first} and {}",
                                    types[id]
                                ),
                                source,
                                node.pos,
                                1,
                                None,
                            ));
                        }
                    }
                    first
                }
                Kind::In { field, list, .. } => {
                    let (a, b) = (types[*field], types[*list]);
                    if b != "empty" && !compatible(a, b) {
                        let Kind::Field(name) = &ast.nodes[*field].kind else {
                            return Err(unsupported());
                        };
                        return Err(parser::diagnostic(
                            &format!(
                                "'in' list elements ({b}) incompatible with field {} ({a})",
                                py_repr(name)
                            ),
                            source,
                            node.pos,
                            2,
                            None,
                        ));
                    }
                    "bool"
                }
                _ => return Err(unsupported()),
            };
            types[id] = t;
        }
        if types[ast.root] != "bool" {
            return Err(parser::diagnostic(
                &format!(
                    "top-level filter expression must evaluate to bool, got {}",
                    types[ast.root]
                ),
                source,
                ast.nodes[ast.root].pos,
                1,
                None,
            ));
        }
        let operand = |id: usize| -> Result<Operand> {
            match &ast.nodes[id].kind {
                Kind::Field(name) => Ok(match schema.fields.iter().position(|f| &f.name == name) {
                    Some(i) => Operand::Column(i),
                    None if schema.enable_dynamic_field => Operand::Dynamic(name.clone()),
                    None => return Err(unsupported()),
                }),
                Kind::Meta(key) => Ok(Operand::Dynamic(key.clone())),
                Kind::Lit(lit) => Ok(Operand::Literal(lit.clone())),
                _ => Err(unsupported()),
            }
        };
        let mut stack = vec![ast.root];
        let mut terms = Vec::new();
        while let Some(id) = stack.pop() {
            match &ast.nodes[id].kind {
                Kind::And(ids) => stack.extend(ids.iter().rev()),
                Kind::Cmp(op, a, b) => {
                    if !matches!(
                        (&ast.nodes[*a].kind, &ast.nodes[*b].kind),
                        (Kind::Field(_) | Kind::Meta(_), Kind::Lit(_))
                            | (Kind::Lit(_), Kind::Field(_) | Kind::Meta(_))
                    ) {
                        return Err(unsupported());
                    }
                    terms.push(Term::Compare {
                        op: Comparison::parse(op)?,
                        left: operand(*a)?,
                        right: operand(*b)?,
                    });
                }
                Kind::In { field, list, .. } => {
                    let operand = operand(*field)?;
                    let Kind::List(ids) = &ast.nodes[*list].kind else {
                        return Err(unsupported());
                    };
                    let values = ids
                        .iter()
                        .map(|&id| match &ast.nodes[id].kind {
                            Kind::Lit(l) => Ok(l.clone()),
                            _ => Err(unsupported()),
                        })
                        .collect::<Result<Vec<_>>>()?;
                    terms.push(Term::In { operand, values });
                }
                _ => return Err(unsupported()),
            }
        }
        let dynamic = terms.iter().any(|term| match term {
            Term::Compare { left, right, .. } => {
                matches!(left, Operand::Dynamic(_)) || matches!(right, Operand::Dynamic(_))
            }
            Term::In { operand, .. } => matches!(operand, Operand::Dynamic(_)),
        });
        let pk_in = if !dynamic
            && let [
                Term::In {
                    operand: Operand::Column(col),
                    values,
                },
            ] = terms.as_slice()
        {
            PkInKeys::prepare(*col, values, schema).map(|keys| (*col, keys))
        } else {
            None
        };
        let s1_error_free = !dynamic && s1_is_error_free(&terms, pk_in.as_ref(), schema);
        Ok(Self {
            terms,
            pk_in,
            s1_error_free,
            field_names: dynamic.then(|| schema.fields.iter().map(|f| f.name.clone()).collect()),
            tree: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn evaluate_with_meta(
        &self,
        columns: &[ColumnData],
        meta: Option<&[serde_json::Map<String, serde_json::Value>]>,
        live: &SourceBits,
    ) -> Result<SourceBits> {
        if self.field_names.is_some() {
            let rows: Vec<_> = live
                .live_rows()
                .map(|row| super::dynamic::DynamicRow {
                    columns,
                    meta: meta.map(|rows| &rows[row]),
                    row,
                    sequence: None,
                })
                .collect();
            let matching = self.evaluate_source_rows(&rows)?;
            let mut out = live.clone();
            let mut clear = out.clearer();
            for (index, row) in live.live_rows().enumerate() {
                if !matching.get(index) {
                    clear.clear(row);
                }
            }
            Ok(out)
        } else {
            self.evaluate(columns, live)
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.terms.is_empty() && self.tree.is_none()
    }

    pub(crate) fn requires_source_rows(&self) -> bool {
        self.field_names.is_some()
    }

    /// [`Self::evaluate_chunk`] 是否可能成功：为 false 时它总返回 None。
    pub(crate) fn chunk_local(&self) -> bool {
        self.tree.as_ref().is_some_and(|tree| tree.chunk_local)
    }

    /// 需要源内全部行的表达式里，能逐块在原列上求值的那部分（[`super::tree::Tree::chunk_local`]）：
    /// 返回 None 时调用方回到整源路径，包括按块求值出错的情形。
    pub(crate) fn evaluate_chunk(
        &self,
        columns: &[ColumnData],
        live: &SourceBits,
    ) -> Option<SourceBits> {
        let tree = self.tree.as_ref().filter(|tree| tree.chunk_local)?;
        super::columns::evaluate_chunk(tree, columns, live)
    }

    pub(crate) fn evaluate_source_rows(
        &self,
        rows: &[super::dynamic::DynamicRow<'_>],
    ) -> Result<SourceBits> {
        if let Some(tree) = &self.tree {
            tree.evaluate_rows(rows)
        } else {
            super::dynamic::evaluate_rows(self, rows)
        }
    }

    /// 整源路线能否分相求值（0045 第 2 步）：能时返回引用的动态键，顺序即 [`Self::evaluate_segment`] 的
    /// `types` 与 `values` 的顺序。需要源内全部行的表达式都能分相（0046 第 3 步）：Python 路线的树不推断
    /// 类型，键集为空；含 text_match 的树照常收集键，列式一相遇到 text_match 判回退 Python。
    pub(crate) fn staged_keys(&self) -> Option<Vec<&str>> {
        self.field_names.as_ref()?;
        match &self.tree {
            Some(tree) if tree.backend == super::tree::Backend::Python => Some(Vec::new()),
            Some(tree) => Some(super::columns::dynamic_keys(tree).into_iter().collect()),
            None => Some(super::dynamic::dynamic_keys(self).into_iter().collect()),
        }
    }

    /// 是否为 Python 路线的树。分相时调用方对这类树的各段直接判回退 Python、不调用 [`Self::evaluate_segment`]：
    /// 串行对它直接逐行求值，之前没有取列、推断等逐源的检查，没有会先报的错。误调用时列式路线对非 Hybrid
    /// 的树判出错，只会使请求回串行重跑。
    pub(crate) fn python_backend(&self) -> bool {
        self.tree
            .as_ref()
            .is_some_and(|tree| tree.backend == super::tree::Backend::Python)
    }

    /// 0050 支柱 3：表达式是否具有组合预筛或无动态键 `Hybrid` 跳过列式一相计划。
    pub(crate) fn has_pre_screen(&self) -> bool {
        self.tree
            .as_ref()
            .is_some_and(|tree| tree.pre_screen.is_some())
    }

    /// 0050 支柱 3：为单个数据源独立判定预筛/跳相模式（支持同一快照下多源异构）。
    /// `is_json_safe(col)` 须检查该源内全部有活行的块对 `col` 满足 `ChunkData::json_decode_safe`。
    pub(crate) fn choose_pre_screen(
        &self,
        is_json_safe: impl Fn(usize) -> bool,
    ) -> Option<PreScreenMode> {
        let plan = self.tree.as_ref()?.pre_screen.as_ref()?;
        if let Some(hcols) = &plan.hybrid_skip_json_cols
            && !hcols.iter().all(|&col| is_json_safe(col))
        {
            return None;
        }
        if let Some(mode_a) = &plan.mode_a
            && mode_a.rem_json_cols.iter().all(|&col| is_json_safe(col))
        {
            return Some(PreScreenMode::ModeA);
        }
        if plan.mode_b.is_some() {
            return Some(PreScreenMode::ModeB);
        }
        plan.hybrid_skip_json_cols
            .as_ref()
            .map(|_| PreScreenMode::SkipColumnarFull)
    }

    /// 0050 支柱 3：按块对选定模式（`ModeA` / `ModeB`）的标量预筛合取项做列式求值。
    /// 任一可空 `In` 列在本块有 null 或遇内核错误返回 `None`，调用方不修改源并回落完整 Python 表达式。
    pub(crate) fn evaluate_pre_screen_chunk(
        &self,
        mode: PreScreenMode,
        columns: &[ColumnData],
        live: &SourceBits,
    ) -> Option<SourceBits> {
        let tree = self.tree.as_ref()?;
        let plan = tree.pre_screen.as_ref()?;
        let split = match mode {
            PreScreenMode::ModeA => plan.mode_a.as_ref()?,
            PreScreenMode::ModeB => plan.mode_b.as_ref()?,
            PreScreenMode::SkipColumnarFull => return None,
        };
        super::columns::evaluate_conjuncts(
            tree,
            &split.pre_conjuncts,
            &split.nullable_in_cols,
            columns,
            live,
        )
    }

    /// 0050 支柱 3：对选定模式执行残余合取项（`ModeA`/`ModeB`）或完整表达式（`SkipColumnarFull`）的 Python 逐行求值。
    pub(crate) fn evaluate_python_conjuncts(
        &self,
        mode: PreScreenMode,
        rows: &[super::dynamic::DynamicRow<'_>],
    ) -> Result<SourceBits> {
        if rows.is_empty() {
            return Ok(SourceBits::new(0));
        }
        let tree = self.tree.as_ref().ok_or_else(unsupported)?;
        let Some(plan) = &tree.pre_screen else {
            return super::python::evaluate_tree(tree, rows);
        };
        match mode {
            PreScreenMode::ModeA => match &plan.mode_a {
                Some(split) => {
                    super::python::evaluate_tree_conjuncts(tree, &split.rem_conjuncts, rows)
                }
                None => super::python::evaluate_tree(tree, rows),
            },
            PreScreenMode::ModeB => match &plan.mode_b {
                Some(split) => {
                    super::python::evaluate_tree_conjuncts(tree, &split.rem_conjuncts, rows)
                }
                None => super::python::evaluate_tree(tree, rows),
            },
            PreScreenMode::SkipColumnarFull => super::python::evaluate_tree(tree, rows),
        }
    }

    /// 并行分段入口：出错返回 `None`，由外层重置快照回串行按序报出第一个错误。
    pub(crate) fn evaluate_python_conjuncts_segment(
        &self,
        mode: PreScreenMode,
        rows: &[super::dynamic::DynamicRow<'_>],
    ) -> Option<SourceBits> {
        self.evaluate_python_conjuncts(mode, rows).ok()
    }

    /// 0050 支柱 3：整条谓词在全部有活行块上是否保证行独立且绝不报错（供预设序 `Query` 限流早停判定）。
    /// `is_json_safe(col)` 须检查快照中**所有**有活行块对 `col` 满足 `ChunkData::json_decode_safe`。
    pub(crate) fn is_chunk_error_free_on(&self, is_json_safe: impl Fn(usize) -> bool) -> bool {
        if self.is_empty() {
            return true;
        }
        let Some(tree) = &self.tree else {
            return self.s1_error_free;
        };
        match tree.backend {
            super::tree::Backend::Arrow => {
                tree.chunk_local
                    && tree
                        .python_equiv_all
                        .as_ref()
                        .is_some_and(|info| info.error_free)
            }
            super::tree::Backend::Python => match &tree.whole_tree_error_free {
                super::tree::ErrorFree::IfJsonSafe(cols) => cols.iter().all(|&c| is_json_safe(c)),
                super::tree::ErrorFree::Never => false,
            },
            super::tree::Backend::Hybrid => {
                let Some(plan) = &tree.pre_screen else {
                    return false;
                };
                let Some(hcols) = &plan.hybrid_skip_json_cols else {
                    return false;
                };
                let super::tree::ErrorFree::IfJsonSafe(cols) = &tree.whole_tree_error_free else {
                    return false;
                };
                hcols.iter().all(|&c| is_json_safe(c)) && cols.iter().all(|&c| is_json_safe(c))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn uses_tree(&self) -> bool {
        self.tree.is_some()
    }

    /// 在源内存活行序列的一段上求值：`types` 是整源按键序推断成功的前缀（遇到第一个推断回退的键为止），
    /// `values` 是这一段上各键按行对齐的非 null 取值。结论由调用方逐源裁决，见 [`super::dynamic::Staged`]。
    pub(crate) fn evaluate_segment<'a>(
        &self,
        rows: &[super::dynamic::DynamicRow<'a>],
        types: &[super::dynamic::KeyType<'a>],
        values: &[Vec<Option<&'a serde_json::Value>>],
    ) -> super::dynamic::Staged {
        match &self.tree {
            Some(tree) => super::columns::evaluate_segment(tree, rows, types, values),
            None => super::dynamic::evaluate_segment(self, rows, types, values),
        }
    }

    /// 整源裁决为回退 Python 的源，在它的一段上做 Python 求值，与串行回退时对整源的求值逐行相同：两套
    /// Python 求值都逐行进行、没有跨行状态。出错返回 `None`，报错由串行重跑决定。
    pub(crate) fn evaluate_python_segment(
        &self,
        rows: &[super::dynamic::DynamicRow<'_>],
    ) -> Option<SourceBits> {
        match &self.tree {
            Some(tree) => super::python::evaluate_tree(tree, rows).ok(),
            None => super::python::evaluate_terms(&self.terms, rows).ok(),
        }
    }

    pub(crate) fn evaluate(&self, columns: &[ColumnData], live: &SourceBits) -> Result<SourceBits> {
        self.evaluate_columns(columns, live)
    }

    pub(super) fn evaluate_columns<C: ColumnSet + ?Sized>(
        &self,
        columns: &C,
        live: &SourceBits,
    ) -> Result<SourceBits> {
        // MemTable 没有存活行时 3.x 不调用 Arrow；已提交旧行的差异按 0006 第 13 项登记。
        // 解析和 schema 检查已在 compile 完成，此处只跳过没有候选行的数据求值。
        if !live.any_live() {
            return Ok(live.clone());
        }
        let mut out = live.clone();
        for term in &self.terms {
            // 所有 and 操作数都求值，不通过先前掩码跳过转换错误；只有原有效位能屏蔽旧版本。
            match term {
                Term::Compare { op, left, right } => {
                    validate_literal(left)?;
                    validate_literal(right)?;
                    let float =
                        operand_precision(left, columns).max(operand_precision(right, columns));
                    let constant_left = if matches!(left, Operand::Literal(_)) {
                        Some(value(left, columns, 0, float)?)
                    } else {
                        None
                    };
                    let constant_right = if matches!(right, Operand::Literal(_)) {
                        Some(value(right, columns, 0, float)?)
                    } else {
                        None
                    };
                    let (column, constant, op) = match (left, right) {
                        (Operand::Column(i), Operand::Literal(_)) => (*i, constant_right, *op),
                        (Operand::Literal(_), Operand::Column(i)) => {
                            (*i, constant_left, op.reversed())
                        }
                        _ => return Err(unsupported()),
                    };
                    compare_column(
                        columns.column(column),
                        constant.ok_or_else(unsupported)?,
                        op,
                        live,
                        &mut out,
                    )?;
                }
                Term::In { operand, values } => {
                    let Operand::Column(column) = operand else {
                        return Err(unsupported());
                    };
                    if let Some((pk_col, keys)) = &self.pk_in
                        && *pk_col == *column
                    {
                        match (keys, columns.column(*column)) {
                            (
                                PkInKeys::IntBits { min, span, bits },
                                ColumnRef::Data(ColumnData::Int64(values)),
                            ) => {
                                let (min, span) = (*min, *span);
                                out.filter_live_in_place(|row| {
                                    let offset = values[row].wrapping_sub(min) as u64;
                                    offset < span
                                        && (bits[(offset >> 6) as usize] >> (offset & 63)) & 1 == 1
                                });
                                continue;
                            }
                            (PkInKeys::Ints(keys), ColumnRef::Data(ColumnData::Int64(values))) => {
                                if keys.is_empty() {
                                    out = SourceBits::new(live.len);
                                } else {
                                    out.filter_live_in_place(|row| {
                                        keys.binary_search(&values[row]).is_ok()
                                    });
                                }
                                continue;
                            }
                            (PkInKeys::Strings(keys), col_ref) if col_ref.validity().is_none() => {
                                if let Some(values) = col_ref.strings() {
                                    if keys.is_empty() {
                                        out = SourceBits::new(live.len);
                                    } else {
                                        out.filter_live_in_place(|row| {
                                            keys.binary_search_by(|k| {
                                                k.as_str().cmp(values.get(row))
                                            })
                                            .is_ok()
                                        });
                                    }
                                    continue;
                                }
                            }
                            _ => {}
                        }
                    }
                    for lit in values {
                        validate_literal(&Operand::Literal(lit.clone()))?;
                    }
                    let float = if matches!(
                        columns.column(*column).data(),
                        Some(ColumnData::Float(_) | ColumnData::Double(_))
                    ) || values.iter().any(|l| matches!(l, Literal::Float(_)))
                    {
                        64
                    } else {
                        0
                    };
                    // Arrow 先尝试把整个 double value_set 无损转成列的 int64 类型。
                    // 只有该转换失败才把列转为 double；后一路的 set lookup 按位区分 ±0。
                    // 2^63 不在 int64 范围内：参照的 Arrow 在 arm64 上把它饱和成 i64::MAX 并通过
                    // 往返校验，x86_64 则判为截断。这里按截断处理，越界浮点数（包括 float(i64::MAX - 1)）
                    // 不能命中、更不能删除另一个整数；差异见 0006「与 3.x 的差异」。
                    let integer_set = float != 0
                        && matches!(columns.column(*column).data(), Some(ColumnData::Int64(_)))
                        && values.iter().all(|literal| match literal {
                            Literal::Int(_) => true,
                            Literal::Float(v) => {
                                v.is_finite()
                                    && v.fract() == 0.0
                                    && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0)
                                        .contains(v)
                            }
                            _ => false,
                        });
                    let lookup_precision = if integer_set { 0 } else { float };
                    let operands: Vec<_> = values.iter().cloned().map(Operand::Literal).collect();
                    let mut set = std::collections::HashSet::new();
                    for operand in &operands {
                        // pa.array 的混合 int/float value_set 用独立的安全转换诊断，不是 pc.cast 的文案。
                        if float != 0
                            && let Operand::Literal(Literal::Int(text)) = operand
                        {
                            let integer = text.parse::<i64>().map_err(|_| {
                                EngineError::invalid("Python int too large to convert to C long")
                            })?;
                            if !(-9_007_199_254_740_992..=9_007_199_254_740_992).contains(&integer)
                            {
                                return Err(EngineError::invalid(format!(
                                    "Integer value {integer} is outside of the range exactly representable by a IEEE 754 double precision value"
                                )));
                            }
                        }
                        let scalar =
                            if integer_set && let Operand::Literal(Literal::Float(v)) = operand {
                                // 上面的范围检查保证这个整数值的 double 能精确转换。
                                Scalar::Int(*v as i64)
                            } else {
                                value(operand, columns, 0, lookup_precision)?
                            };
                        set.insert(scalar.key());
                    }
                    // 主键列（不可为空、不需转换）按排序后的键二分查找，与哈希集合判定相同；
                    // `out` 始终是 `live` 的子集。
                    if lookup_precision == 0 {
                        match columns.column(*column) {
                            ColumnRef::Data(ColumnData::Int64(values)) => {
                                let mut keys: Vec<i64> = set
                                    .iter()
                                    .filter_map(|key| match key {
                                        ScalarKey::Int(value) => Some(*value),
                                        _ => None,
                                    })
                                    .collect();
                                keys.sort_unstable();
                                out.intersect_matching(live, |row| {
                                    keys.binary_search(&values[row]).is_ok()
                                });
                                continue;
                            }
                            column => {
                                // 不可为空的字符串列：VARCHAR 原列或没有空值的借用字符串列。
                                if column.validity().is_none()
                                    && let Some(values) = column.strings()
                                {
                                    let mut keys: Vec<&str> = set
                                        .iter()
                                        .filter_map(|key| match key {
                                            ScalarKey::String(value) => Some(*value),
                                            _ => None,
                                        })
                                        .collect();
                                    keys.sort_unstable();
                                    out.intersect_matching(live, |row| {
                                        keys.binary_search(&values.get(row)).is_ok()
                                    });
                                    continue;
                                }
                            }
                        }
                    }
                    let column_operand = Operand::Column(*column);
                    let mut clear = out.clearer();
                    for row in 0..live.len {
                        if live.get(row) {
                            if columns.column(*column).is_null(row) {
                                clear.clear(row);
                                continue;
                            }
                            let a = value(&column_operand, columns, row, lookup_precision)?;
                            if !set.contains(&a.key()) {
                                clear.clear(row);
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Scalar<'a> {
    Int(i64),
    Float(f64),
    String(&'a str),
    Bool(bool),
}
#[derive(PartialEq, Eq, Hash)]
pub(super) enum ScalarKey<'a> {
    Int(i64),
    Float(u64),
    String(&'a str),
    Bool(bool),
}
impl<'a> Scalar<'a> {
    pub(super) fn key(&self) -> ScalarKey<'a> {
        match self {
            Self::Int(v) => ScalarKey::Int(*v),
            Self::Float(v) => ScalarKey::Float(v.to_bits()),
            Self::String(v) => ScalarKey::String(v),
            Self::Bool(v) => ScalarKey::Bool(*v),
        }
    }
}
pub(super) fn validate_literal(op: &Operand) -> Result<()> {
    if let Operand::Literal(Literal::Int(s)) = op {
        s.parse::<i64>()
            .map_err(|_| EngineError::invalid("Python int too large to convert to C long"))?;
    }
    Ok(())
}
pub(super) fn operand_precision<C: ColumnSet + ?Sized>(op: &Operand, columns: &C) -> u8 {
    match op {
        Operand::Literal(Literal::Float(_)) => 64,
        Operand::Column(i) => match columns.column(*i).data() {
            Some(ColumnData::Float(_)) => 32,
            Some(ColumnData::Double(_)) => 64,
            _ => 0,
        },
        _ => 0,
    }
}
pub(super) fn value<'a, C: ColumnSet + ?Sized>(
    op: &'a Operand,
    columns: &'a C,
    row: usize,
    float: u8,
) -> Result<Scalar<'a>> {
    let scalar = match op {
        Operand::Literal(Literal::Int(s)) => Scalar::Int(
            s.parse()
                .map_err(|_| EngineError::invalid("Python int too large to convert to C long"))?,
        ),
        Operand::Literal(Literal::Float(f)) => Scalar::Float(*f),
        Operand::Literal(Literal::String(s)) => Scalar::String(s),
        Operand::Literal(Literal::Bool(b)) => Scalar::Bool(*b),
        Operand::Column(i) => {
            let column = columns.column(*i);
            if let Some(strings) = column.strings() {
                Scalar::String(strings.get(row))
            } else if let Some(bits) = column.bits() {
                Scalar::Bool(bits.get(row))
            } else {
                match column.data() {
                    Some(ColumnData::Int8(v)) => Scalar::Int(i64::from(v[row])),
                    Some(ColumnData::Int16(v)) => Scalar::Int(i64::from(v[row])),
                    Some(ColumnData::Int32(v)) => Scalar::Int(i64::from(v[row])),
                    Some(ColumnData::Int64(v)) => Scalar::Int(v[row]),
                    Some(ColumnData::Float(v)) => Scalar::Float(f64::from(v[row])),
                    Some(ColumnData::Double(v)) => Scalar::Float(v[row]),
                    Some(ColumnData::Bool(v)) => Scalar::Bool(v[row]),
                    _ => return Err(unsupported()),
                }
            }
        }
        _ => return Err(unsupported()),
    };
    if float != 0
        && let Scalar::Int(i) = scalar
    {
        let bound = if float == 32 {
            16_777_216
        } else {
            9_007_199_254_740_992
        };
        check_integer_range(i, bound)?;
        return Ok(Scalar::Float(if float == 32 {
            f64::from(i as f32)
        } else {
            i as f64
        }));
    }
    Ok(scalar)
}
// 列类型、比较操作与常量在逐行循环之外绑定；浮点安全转换仍检查原来的全部活行。
fn compare_column(
    column: ColumnRef<'_>,
    constant: Scalar<'_>,
    op: Comparison,
    live: &SourceBits,
    out: &mut SourceBits,
) -> Result<()> {
    let validity = column.validity();
    if let Some(strings) = column.strings() {
        let Scalar::String(constant) = constant else {
            return Err(unsupported());
        };
        if let Some(validity) = validity {
            out.intersect(validity.bits());
        }
        match strings {
            Strings::Owned(values) => {
                compare_values(values, constant, |v| v.as_str(), op, out);
            }
            Strings::Borrowed(values) => compare_values(values, constant, |v| *v, op, out),
        }
        return Ok(());
    }
    let Some(data) = column.data() else {
        return Err(unsupported());
    };
    macro_rules! integer {
        ($values:expr) => {{
            let values = $values;
            match constant {
                Scalar::Int(constant) => {
                    if let Some(validity) = validity {
                        out.intersect(validity.bits());
                    }
                    compare_values(values, constant, |v| i64::from(*v), op, out);
                }
                Scalar::Float(constant) => {
                    // S1 只比较字段与字面量；整数列只有配 float64 字面量才会提升。
                    // 越界检查仍覆盖原来的全部非空活行，不被前序合取项短路。
                    if let Some(validity) = validity {
                        for row in live.live_rows() {
                            if validity.get(row) {
                                check_integer_range(i64::from(values[row]), 9_007_199_254_740_992)?;
                            }
                        }
                        out.intersect(validity.bits());
                    } else {
                        for row in live.live_rows() {
                            check_integer_range(i64::from(values[row]), 9_007_199_254_740_992)?;
                        }
                    }
                    compare_values(values, constant, |v| i64::from(*v) as f64, op, out);
                }
                _ => return Err(unsupported()),
            }
        }};
    }
    match data {
        ColumnData::Int8(values) => integer!(values),
        ColumnData::Int16(values) => integer!(values),
        ColumnData::Int32(values) => integer!(values),
        ColumnData::Int64(values) => integer!(values),
        ColumnData::Float(values) => {
            let Scalar::Float(constant) = constant else {
                return Err(unsupported());
            };
            if let Some(validity) = validity {
                out.intersect(validity.bits());
            }
            compare_values(values, constant, |v| f64::from(*v), op, out);
        }
        ColumnData::Double(values) => {
            let Scalar::Float(constant) = constant else {
                return Err(unsupported());
            };
            if let Some(validity) = validity {
                out.intersect(validity.bits());
            }
            compare_values(values, constant, |v| *v, op, out);
        }
        ColumnData::Bool(values) => {
            let Scalar::Bool(constant) = constant else {
                return Err(unsupported());
            };
            if let Some(validity) = validity {
                out.intersect(validity.bits());
            }
            compare_values(values, constant, |v| *v, op, out);
        }
        _ => return Err(unsupported()),
    }
    Ok(())
}

fn s1_is_error_free(
    terms: &[Term],
    pk_in: Option<&(usize, PkInKeys)>,
    schema: &CollectionSchema,
) -> bool {
    terms.iter().all(|term| match term {
        Term::Compare { left, right, .. } => {
            if validate_literal(left).is_err() || validate_literal(right).is_err() {
                return false;
            }
            let (col, lit) = match (left, right) {
                (Operand::Column(i), Operand::Literal(lit))
                | (Operand::Literal(lit), Operand::Column(i)) => (*i, lit),
                _ => return false,
            };
            let Some(field) = schema.fields.get(col) else {
                return false;
            };
            match (field.data_type, lit) {
                (
                    DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64,
                    Literal::Int(_),
                )
                | (DataType::Float | DataType::Double, Literal::Float(_))
                | (DataType::VarChar, Literal::String(_))
                | (DataType::Bool, Literal::Bool(_)) => true,
                (DataType::Float, Literal::Int(s)) => s
                    .parse::<i64>()
                    .is_ok_and(|v| (-16_777_216..=16_777_216).contains(&v)),
                (DataType::Double, Literal::Int(s)) => s
                    .parse::<i64>()
                    .is_ok_and(|v| (-9_007_199_254_740_992..=9_007_199_254_740_992).contains(&v)),
                _ => false,
            }
        }
        Term::In {
            operand: Operand::Column(col),
            ..
        } => pk_in.is_some_and(|(pk_col, _)| *pk_col == *col),
        Term::In { .. } => false,
    })
}

fn check_integer_range(value: i64, bound: i64) -> Result<()> {
    if !(-bound..=bound).contains(&value) {
        return Err(EngineError::invalid(format!(
            "Integer value {value} not in range: -{bound} to {bound}"
        )));
    }
    Ok(())
}

fn compare_values<'a, T, U: PartialOrd + Copy>(
    values: &'a [T],
    constant: U,
    convert: impl Fn(&'a T) -> U,
    op: Comparison,
    out: &mut SourceBits,
) {
    match op {
        Comparison::Equal => out.filter_live_in_place(|row| convert(&values[row]) == constant),
        Comparison::NotEqual => out.filter_live_in_place(|row| convert(&values[row]) != constant),
        Comparison::Less => out.filter_live_in_place(|row| convert(&values[row]) < constant),
        Comparison::LessEqual => out.filter_live_in_place(|row| convert(&values[row]) <= constant),
        Comparison::Greater => out.filter_live_in_place(|row| convert(&values[row]) > constant),
        Comparison::GreaterEqual => {
            out.filter_live_in_place(|row| convert(&values[row]) >= constant)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::FieldSchema;

    // 独立保留优化前的逐行标量模型，防止列特化在浮点提升、反向比较或稀疏位图上偏移。
    fn scalar_model(
        predicate: &Predicate,
        columns: &[ColumnData],
        live: &SourceBits,
    ) -> Result<SourceBits> {
        let mut out = live.clone();
        if !live.any_live() {
            return Ok(out);
        }
        for term in &predicate.terms {
            let Term::Compare { op, left, right } = term else {
                return Err(unsupported());
            };
            validate_literal(left)?;
            validate_literal(right)?;
            let precision = operand_precision(left, columns).max(operand_precision(right, columns));
            let a = if matches!(left, Operand::Literal(_)) {
                Some(value(left, columns, 0, precision)?)
            } else {
                None
            };
            let b = if matches!(right, Operand::Literal(_)) {
                Some(value(right, columns, 0, precision)?)
            } else {
                None
            };
            for row in 0..live.len {
                if !live.get(row) {
                    continue;
                }
                if matches!(left, Operand::Column(i) if columns[*i].is_null(row))
                    || matches!(right, Operand::Column(i) if columns[*i].is_null(row))
                {
                    out.set(row, false);
                    continue;
                }
                let a = a
                    .map(Ok)
                    .unwrap_or_else(|| value(left, columns, row, precision))?;
                let b = b
                    .map(Ok)
                    .unwrap_or_else(|| value(right, columns, row, precision))?;
                let order = match (a, b) {
                    (Scalar::Int(a), Scalar::Int(b)) => Some(a.cmp(&b)),
                    (Scalar::Float(a), Scalar::Float(b)) => a.partial_cmp(&b),
                    (Scalar::String(a), Scalar::String(b)) => Some(a.cmp(b)),
                    (Scalar::Bool(a), Scalar::Bool(b)) => Some(a.cmp(&b)),
                    _ => None,
                };
                use std::cmp::Ordering::{Equal, Greater, Less};
                let pass = match op {
                    Comparison::Equal => order == Some(Equal),
                    Comparison::NotEqual => order != Some(Equal),
                    Comparison::Less => order == Some(Less),
                    Comparison::LessEqual => matches!(order, Some(Less | Equal)),
                    Comparison::Greater => order == Some(Greater),
                    Comparison::GreaterEqual => matches!(order, Some(Greater | Equal)),
                };
                if !pass {
                    out.set(row, false);
                }
            }
        }
        Ok(out)
    }

    #[test]
    fn typed_comparisons_match_scalar_model_for_all_types_operators_and_sparse_masks() {
        for len in [0_usize, 1, 63, 64, 65, 129] {
            let ints: Vec<_> = (0..len).map(|row| (row % 19) as i64 - 9).collect();
            let floats: Vec<_> = (0..len)
                .map(|row| match row % 13 {
                    0 => f64::NAN,
                    1 => -0.0,
                    2 => f64::INFINITY,
                    3 => f64::NEG_INFINITY,
                    _ => (row % 19) as f64 / 4.0 - 2.0,
                })
                .collect();
            let cases = [
                (
                    DataType::Int8,
                    ColumnData::Int8(ints.iter().map(|v| *v as i8).collect()),
                    vec!["-2", "2.5", "-0.0"],
                ),
                (
                    DataType::Int16,
                    ColumnData::Int16(ints.iter().map(|v| *v as i16).collect()),
                    vec!["-2", "2.5"],
                ),
                (
                    DataType::Int32,
                    ColumnData::Int32(ints.iter().map(|v| *v as i32).collect()),
                    vec!["-2", "2.5"],
                ),
                (
                    DataType::Int64,
                    ColumnData::Int64(ints),
                    vec!["-2", "2.5", "1e999", "9223372036854775808"],
                ),
                (
                    DataType::Float,
                    ColumnData::Float(floats.iter().map(|v| *v as f32).collect()),
                    vec!["-2", "2.5", "16777217", "-0.0"],
                ),
                (
                    DataType::Double,
                    ColumnData::Double(floats),
                    vec!["-2", "2.5", "9007199254740993", "-0.0"],
                ),
                (
                    DataType::Bool,
                    ColumnData::Bool((0..len).map(|row| row % 3 == 0).collect()),
                    vec!["false", "true"],
                ),
                (
                    DataType::VarChar,
                    ColumnData::VarChar((0..len).map(|row| format!("三{}", row % 7)).collect()),
                    vec!["'三3'", "''"],
                ),
            ];
            for (dtype, column, literals) in cases {
                let schema = CollectionSchema {
                    functions: Vec::new(),
                    fields: vec![FieldSchema::new("x", dtype)],
                    enable_dynamic_field: false,
                    properties: vec![],
                };
                for stride in [1, 3, 70] {
                    let live = SourceBits::from_live(
                        &(0..len).map(|row| row % stride == 0).collect::<Vec<_>>(),
                    );
                    for literal in &literals {
                        for op in ["==", "!=", "<", "<=", ">", ">="] {
                            for expr in [format!("x {op} {literal}"), format!("{literal} {op} x")] {
                                let predicate = Predicate::compile(&expr, &schema).unwrap();
                                let columns = std::slice::from_ref(&column);
                                let actual = predicate
                                    .evaluate(columns, &live)
                                    .map(|bits| bits.live_rows().collect::<Vec<_>>())
                                    .map_err(|err| err.to_string());
                                let expected = scalar_model(&predicate, columns, &live)
                                    .map(|bits| bits.live_rows().collect::<Vec<_>>())
                                    .map_err(|err| err.to_string());
                                assert_eq!(actual, expected, "{dtype:?}, {len}, {stride}, {expr}");
                            }
                        }
                    }
                }
            }
        }
    }

    // 优化前根主键 `in` 的逐行哈希实现，原样保留作模型。
    fn in_model(
        predicate: &Predicate,
        columns: &[ColumnData],
        live: &SourceBits,
    ) -> Result<SourceBits> {
        let mut out = live.clone();
        if !live.any_live() {
            return Ok(out);
        }
        let [Term::In { operand, values }] = predicate.terms.as_slice() else {
            return Err(unsupported());
        };
        let Operand::Column(column) = operand else {
            return Err(unsupported());
        };
        for lit in values {
            validate_literal(&Operand::Literal(lit.clone()))?;
        }
        let float = if matches!(
            columns[*column].values(),
            ColumnData::Float(_) | ColumnData::Double(_)
        ) || values.iter().any(|l| matches!(l, Literal::Float(_)))
        {
            64
        } else {
            0
        };
        let integer_set = float != 0
            && matches!(columns[*column].values(), ColumnData::Int64(_))
            && values.iter().all(|literal| match literal {
                Literal::Int(_) => true,
                Literal::Float(v) => {
                    v.is_finite()
                        && v.fract() == 0.0
                        && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(v)
                }
                _ => false,
            });
        let lookup_precision = if integer_set { 0 } else { float };
        let operands: Vec<_> = values.iter().cloned().map(Operand::Literal).collect();
        let mut set = std::collections::HashSet::new();
        for operand in &operands {
            if float != 0
                && let Operand::Literal(Literal::Int(text)) = operand
            {
                let integer = text.parse::<i64>().map_err(|_| {
                    EngineError::invalid("Python int too large to convert to C long")
                })?;
                if !(-9_007_199_254_740_992..=9_007_199_254_740_992).contains(&integer) {
                    return Err(EngineError::invalid(format!(
                        "Integer value {integer} is outside of the range exactly representable by a IEEE 754 double precision value"
                    )));
                }
            }
            let scalar = if integer_set && let Operand::Literal(Literal::Float(v)) = operand {
                Scalar::Int(*v as i64)
            } else {
                value(operand, columns, 0, lookup_precision)?
            };
            set.insert(scalar.key());
        }
        let column_operand = Operand::Column(*column);
        for row in 0..live.len {
            if live.get(row) {
                if columns[*column].is_null(row) {
                    out.set(row, false);
                    continue;
                }
                let a = value(&column_operand, columns, row, lookup_precision)?;
                if !set.contains(&a.key()) {
                    out.set(row, false);
                }
            }
        }
        Ok(out)
    }

    #[test]
    fn primary_key_in_matches_the_hashed_model() {
        let lists = [
            "[]",
            "[3]",
            "[3, 3, -1, 70, 129]",
            "[1.0, 4, -0.0]",
            "[2.5, 4]",
            "[9007199254740993, 1.0]",
            "[9223372036854775807, -9223372036854775808, 0]",
            "['5', '三2', '', '64']",
            "[\"7\", '7', '三3']",
        ];
        for (dtype, column) in [(DataType::Int64, 0), (DataType::VarChar, 1)] {
            let mut compiled = 0;
            let mut pk = FieldSchema::new("id", dtype);
            pk.is_primary = true;
            let schema = CollectionSchema {
                functions: Vec::new(),
                fields: vec![pk],
                enable_dynamic_field: false,
                properties: vec![],
            };
            for len in [0_usize, 1, 63, 64, 65, 129] {
                let data = if column == 0 {
                    ColumnData::Int64(
                        (0..len)
                            .map(|row| match row % 11 {
                                0 => i64::MAX,
                                1 => i64::MIN,
                                _ => row as i64 % 71 - 1,
                            })
                            .collect(),
                    )
                } else {
                    ColumnData::VarChar(
                        (0..len)
                            .map(|row| {
                                if row % 3 == 0 {
                                    format!("三{}", row % 5)
                                } else {
                                    (row % 70).to_string()
                                }
                            })
                            .collect(),
                    )
                };
                let columns = std::slice::from_ref(&data);
                for stride in [1, 3, 70] {
                    let live = SourceBits::from_live(
                        &(0..len).map(|row| row % stride == 0).collect::<Vec<_>>(),
                    );
                    for list in lists {
                        let expr = format!("id in {list}");
                        let Ok(predicate) = Predicate::compile(&expr, &schema) else {
                            continue;
                        };
                        compiled += 1;
                        assert!(predicate.tree.is_none(), "{expr} takes the term route");
                        let actual = predicate
                            .evaluate(columns, &live)
                            .map(|bits| bits.live_rows().collect::<Vec<_>>())
                            .map_err(|err| err.to_string());
                        let expected = in_model(&predicate, columns, &live)
                            .map(|bits| bits.live_rows().collect::<Vec<_>>())
                            .map_err(|err| err.to_string());
                        assert_eq!(actual, expected, "{dtype:?}, {len}, {stride}, {expr}");
                    }
                }
            }
            assert!(compiled > 50, "{dtype:?}: {compiled}");
        }
    }

    #[test]
    fn typed_cast_rejects_live_wide_integers_even_after_a_false_term() {
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![FieldSchema::new("x", DataType::Int64)],
            enable_dynamic_field: false,
            properties: vec![],
        };
        let columns = [ColumnData::Int64(vec![
            0,
            9_007_199_254_740_992,
            9_007_199_254_740_993,
            i64::MIN,
            i64::MAX,
        ])];
        for active in [
            vec![true; 5],
            vec![true, true, false, false, false],
            vec![false; 5],
        ] {
            let live = SourceBits::from_live(&active);
            for expr in [
                "x > 1.0",
                "1.0 < x",
                "x < 0 and x > 1.0",
                "x > 9223372036854775808",
            ] {
                let predicate = Predicate::compile(expr, &schema).unwrap();
                let actual = predicate
                    .evaluate(&columns, &live)
                    .map(|b| b.live_rows().collect::<Vec<_>>())
                    .map_err(|e| e.to_string());
                let expected = scalar_model(&predicate, &columns, &live)
                    .map(|b| b.live_rows().collect::<Vec<_>>())
                    .map_err(|e| e.to_string());
                assert_eq!(actual, expected, "{expr}, {active:?}");
            }
        }
    }

    #[test]
    fn pk_in_keys_bitmap_edges_and_fallback_match_hashed_model() {
        let mut pk = FieldSchema::new("id", DataType::Int64);
        pk.is_primary = true;
        let schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![pk],
            enable_dynamic_field: false,
            properties: vec![],
        };
        let cases = [
            ("id in []", Some("ints")),
            ("id in [0, 65535]", Some("bits")),
            ("id in [0, 65536]", Some("ints")),
            (
                "id in [-9223372036854775808, -9223372036854710273]",
                Some("bits"),
            ),
            (
                "id in [9223372036854710272, 9223372036854775807]",
                Some("bits"),
            ),
            (
                "id in [-9223372036854775808, 9223372036854775807]",
                Some("ints"),
            ),
            ("id in [9223372036854775808]", None),
            ("id in [1, 2.0]", None),
        ];
        let values = ColumnData::Int64(vec![
            i64::MIN,
            i64::MIN + 65535,
            i64::MIN + 65536,
            -1,
            0,
            1,
            2,
            65535,
            65536,
            i64::MAX - 65535,
            i64::MAX,
        ]);
        let columns = [values];
        for (expr, expected_kind) in cases {
            let p = Predicate::compile(expr, &schema).unwrap();
            let actual_kind = p.pk_in.as_ref().map(|(_, k)| match k {
                PkInKeys::IntBits { .. } => "bits",
                PkInKeys::Ints(_) => "ints",
                PkInKeys::Strings(_) => "strings",
            });
            assert_eq!(actual_kind, expected_kind, "{expr}");
            for live in [
                SourceBits::all_ones(11),
                SourceBits::from_live(&[
                    true, false, true, false, true, false, true, false, true, false, true,
                ]),
                SourceBits::new(11),
            ] {
                let actual = p
                    .evaluate(&columns, &live)
                    .map(|b| b.live_rows().collect::<Vec<_>>())
                    .map_err(|e| e.to_string());
                let expected = in_model(&p, &columns, &live)
                    .map(|b| b.live_rows().collect::<Vec<_>>())
                    .map_err(|e| e.to_string());
                assert_eq!(actual, expected, "{expr} live={}", live.count_live());
            }
        }
        // VarChar 主键预构 Strings 变体（含空列表与非空列表）。
        let mut str_pk = FieldSchema::new("id", DataType::VarChar);
        str_pk.is_primary = true;
        let str_schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![str_pk],
            enable_dynamic_field: false,
            properties: vec![],
        };
        let str_cols = [ColumnData::VarChar(vec![
            "a".into(),
            "b".into(),
            "c".into(),
        ])];
        for expr in ["id in []", "id in ['c', 'a', 'a']"] {
            let p = Predicate::compile(expr, &str_schema).unwrap();
            assert!(matches!(p.pk_in, Some((0, PkInKeys::Strings(_)))), "{expr}");
            let live = SourceBits::all_ones(3);
            assert_eq!(
                p.evaluate(&str_cols, &live).unwrap(),
                in_model(&p, &str_cols, &live).unwrap(),
                "{expr}"
            );
        }
        // 可空 Int64 配浮点字面量：NULL 行底层越界载荷不报错，非空越界行即使被前序 and 滤掉仍报错。
        let mut nx = FieldSchema::new("x", DataType::Int64);
        nx.nullable = true;
        let nullable_schema = CollectionSchema {
            functions: Vec::new(),
            fields: vec![nx],
            enable_dynamic_field: false,
            properties: vec![],
        };
        let null_payload_col = [ColumnData::Nullable {
            values: Box::new(ColumnData::Int64(vec![1, i64::MAX, 2])),
            validity: crate::data::Validity::from_bools(&[true, false, true]),
        }];
        let p = Predicate::compile("x < 0 and x > 1.0", &nullable_schema).unwrap();
        let live = SourceBits::all_ones(3);
        assert_eq!(
            p.evaluate(&null_payload_col, &live).unwrap(),
            SourceBits::new(3)
        );
        assert_eq!(
            p.evaluate(&null_payload_col, &live).unwrap(),
            scalar_model(&p, &null_payload_col, &live).unwrap()
        );
        let live_bad_col = [ColumnData::Nullable {
            values: Box::new(ColumnData::Int64(vec![1, i64::MAX, 9_007_199_254_740_993])),
            validity: crate::data::Validity::from_bools(&[true, false, true]),
        }];
        let err = p.evaluate(&live_bad_col, &live).unwrap_err().to_string();
        assert!(err.contains("9007199254740993"), "{err}");
        assert_eq!(
            err,
            scalar_model(&p, &live_bad_col, &live)
                .unwrap_err()
                .to_string(),
        );
    }
}
