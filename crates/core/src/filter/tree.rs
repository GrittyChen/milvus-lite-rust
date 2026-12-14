//! 绑定后的布尔树；路线属于整条表达式，不能由运行期访问的叶子改变。

use super::dynamic::DynamicRow;
use super::eval::{self, Operand};
use super::parser::{self, Ast, GeometryOp, Kind, Literal};
use super::python_num::IntRef;
use crate::analyzer::TextQuery;
use crate::error::{EngineError, Result, py_repr};
use crate::geometry::{self, Geometry};
use crate::schema::{CollectionSchema, DataType};
use crate::storage::visibility::SourceBits;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Backend {
    Arrow,
    Hybrid,
    Python,
}

/// 0050 支柱 3 / 4：子树满足列式与 Python 逐位等价白名单时的静态属性。
#[derive(Debug, Clone)]
pub(super) struct PythonEquivInfo {
    /// 可空 `In` 列下标（升序去重）；运行期块上任一列 `validity().is_some()` 时放弃列式快路径，
    /// 守住 Python `NULL not in [...]` 为 `None` 与 Arrow 为 `True` 的差异。
    pub(super) nullable_in_cols: Vec<usize>,
    /// 子树不含任何整/浮混合比较（列式求值绝不报整转浮越界错）；用于预设序 `Query` 早停判定。
    pub(super) error_free: bool,
}

/// 0050 支柱 3：Python 逐行求值下子树是否绝不报错。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ErrorFree {
    Never,
    /// 列出的列下标在源内全部有活行块上满足 `ChunkData::json_decode_safe` 时，对应子树绝不报错。
    IfJsonSafe(Vec<usize>),
}

/// 0050 支柱 3：根部 `And` 的一种安全预筛切分。
#[derive(Debug, Clone)]
pub(super) struct PreScreenSplit {
    pub(super) pre_conjuncts: Vec<usize>,
    pub(super) rem_conjuncts: Vec<usize>,
    pub(super) nullable_in_cols: Vec<usize>,
    /// 残余项无错所需的 JSON/VarChar/Geometry 列（模式 B 为空：非空前缀已短路掉不命中行）。
    pub(super) rem_json_cols: Vec<usize>,
}

/// 0050 支柱 3：仅对 `Backend::Python` 或无动态键且无列式致命错的 `Backend::Hybrid` 计算。
#[derive(Debug, Clone)]
pub(super) struct PreScreenPlan {
    /// 无动态键 `Hybrid` 跳过必回退列式一相所需检查的 JSON 列（来自 `columns::referenced_columns`）；
    /// `Backend::Python` 为 `None`。
    pub(super) hybrid_skip_json_cols: Option<Vec<usize>>,
    /// 模式 A（全量标量预筛，含前缀与后缀）：需 `rem_json_cols` 在源内全块安全。
    pub(super) mode_a: Option<PreScreenSplit>,
    /// 模式 B（仅严格非空前缀预筛）：无需残余项无错。
    pub(super) mode_b: Option<PreScreenSplit>,
}

#[derive(Debug)]
pub(super) struct Tree {
    pub(super) ast: Ast,
    pub(super) operands: Vec<Option<Operand>>,
    pub(super) names: Vec<String>,
    pub(super) backend: Backend,
    pub(super) patterns: Vec<Option<super::python::LikePattern>>,
    pub(super) text_queries: Vec<Option<TextQuery>>,
    pub(super) geometries: Vec<Option<GeometryTest>>,
    /// 算术操作数中的整数字面量，编译期解析一次供 Python 路线各行共享（0032）。
    pub(super) integers: Vec<Option<super::python_num::Integer>>,
    /// 路径节点的各级键与下标，编译期转好，Python 路线各行共享。
    pub(super) paths: Vec<Option<Vec<super::python_json::PathStep>>>,
    /// 各 AST 节点是否为 schema 声明的字段引用（对应 3.x 改写动态字段后保留的 `FieldRef`）。
    /// 不随 `RowFilter` 对主键 `operands` 的改绑而改变（参照 `dc96228` / #385）。
    pub(super) schema_fields: Vec<bool>,
    /// 列式路线、只引用 schema 中的非 JSON 列：每行结果只取决于本行的列值，可以逐块在原列上求值。
    /// 动态字段要按整个源推断类型，JSON 列在整源路径里先转成文本，二者都不满足。
    pub(super) chunk_local: bool,
    /// `in` 节点的成员键，列式路线第一次求值时建好（[`super::columns::Memberships`]）。
    pub(super) memberships: super::columns::Memberships,
    /// 整棵树是否满足 0050 `PythonEquiv` 白名单（供 `RecordFilter` 列式快路径与 `Arrow` 无错判定）。
    pub(super) python_equiv_all: Option<PythonEquivInfo>,
    /// 整棵树在 Python 逐行求值下是否无错（供预设序 `Query` 早停判定）。
    pub(super) whole_tree_error_free: ErrorFree,
    /// 组合条件安全预筛与无动态键 `Hybrid` 跳过列式一相计划（0050 支柱 3）。
    pub(super) pre_screen: Option<PreScreenPlan>,
}

/// 几何谓词编译期解析好的参数。3.x 每行重新解析字面量；解析是纯函数，结果与只解析一次相同。
#[derive(Debug)]
pub(super) enum GeometryTest {
    IsValid,
    Contains(Geometry),
    Within(Geometry),
    Intersects(Geometry),
    /// 距离是 `float(字面量)`；整数字面量超出 double 时 3.x 每行 OverflowError、当作 False，记为 `None`。
    DWithin(Geometry, Option<f64>),
}

impl GeometryTest {
    fn new(op: GeometryOp, wkt: Option<&str>, distance: &Option<Literal>) -> Result<Self> {
        let lost = || EngineError::Storage("geometry predicate lost its literal".into());
        let shape = || wkt.and_then(geometry::parse).ok_or_else(lost);
        Ok(match op {
            GeometryOp::IsValid => Self::IsValid,
            GeometryOp::Contains => Self::Contains(shape()?),
            GeometryOp::Within => Self::Within(shape()?),
            GeometryOp::Intersects => Self::Intersects(shape()?),
            GeometryOp::DWithin => Self::DWithin(
                shape()?,
                match distance {
                    Some(Literal::Float(v)) => Some(*v),
                    Some(Literal::Int(text)) => IntRef::Text(text).to_f64().ok(),
                    _ => return Err(lost()),
                },
            ),
        })
    }

    /// 字段值为 `text` 的这一行是否命中。字段值解析不了时，三个二元谓词与 `ST_DWITHIN` 在 3.x 里是
    /// 被吞掉的异常，`ST_ISVALID` 是它的本意，结果都是 False。
    /// `points` 是解析多边形用的缓冲，由调用方跨行复用。
    pub(super) fn matches(&self, text: &str, points: &mut Vec<geometry::Point>) -> bool {
        let Some(value) = geometry::parse_into(text, points) else {
            return false;
        };
        match self {
            Self::IsValid => true,
            Self::Contains(shape) => geometry::contains(value, shape.shape()),
            Self::Within(shape) => geometry::contains(shape.shape(), value),
            Self::Intersects(shape) => geometry::intersects(value, shape.shape()),
            Self::DWithin(shape, limit) => {
                limit.is_some_and(|limit| geometry::dwithin(value, shape.shape(), limit))
            }
        }
    }
}

/// 3.x `semantic.py`：任一侧动态则动态；`/` 或含 float 则 float；否则 int。
fn numeric_result(op: &str, a: &'static str, b: &'static str) -> &'static str {
    if a == "dynamic" || b == "dynamic" {
        "dynamic"
    } else if op == "/" || a == "float" || b == "float" {
        "float"
    } else {
        "int"
    }
}

fn numeric_operand(
    op: &str,
    side: &str,
    ast: &Ast,
    id: usize,
    t: &str,
    pos: usize,
    source: &str,
) -> EngineError {
    let description = eval::describe(ast, id, t);
    parser::diagnostic(
        &format!("arithmetic '{op}' requires numeric operands, {side} side is {description}"),
        source,
        pos,
        op.len(),
        Some(&format!("operand is {description}")),
    )
}

pub(super) fn legacy_shape(ast: &Ast, schema: &CollectionSchema) -> bool {
    let field = |id: usize| match &ast.nodes[id].kind {
        Kind::Field(name) => !schema.fields.iter().any(|f| {
            &f.name == name
                && matches!(
                    f.data_type,
                    DataType::Json
                        | DataType::Array
                        | DataType::FloatVector
                        | DataType::SparseFloatVector
                        | DataType::Timestamptz
                        | DataType::Geometry
                )
        }),
        Kind::Meta(_) => true,
        _ => false,
    };
    let mut work = vec![ast.root];
    while let Some(id) = work.pop() {
        match &ast.nodes[id].kind {
            Kind::And(ids) => work.extend(ids),
            Kind::Cmp(_, a, b)
                if (field(*a) && matches!(ast.nodes[*b].kind, Kind::Lit(_)))
                    || (field(*b) && matches!(ast.nodes[*a].kind, Kind::Lit(_))) => {}
            Kind::In {
                field: f,
                negate: false,
                ..
            } => {
                if !field(*f) {
                    return false;
                }
                if let Kind::Field(name) = &ast.nodes[*f].kind
                    && let Some(f) = schema.fields.iter().find(|f| &f.name == name)
                    && (!f.is_primary || id != ast.root)
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

impl Tree {
    pub(super) fn compile(parsed: &super::ParsedFilter, schema: &CollectionSchema) -> Result<Self> {
        let ast = parsed
            .ast
            .as_ref()
            .ok_or_else(|| EngineError::Storage("empty filter tree".into()))?;
        let source = &parsed.source;
        let mut types = vec![""; ast.nodes.len()];
        let mut work = vec![(ast.root, 0_u8, "")];
        while let Some((id, stage, boolean)) = work.pop() {
            let node = &ast.nodes[id];
            if stage == 2 {
                if types[id] != "bool" {
                    return Err(parser::diagnostic(
                        &format!("operands of '{boolean}' must be boolean, got {}", types[id]),
                        source,
                        node.pos,
                        1,
                        None,
                    ));
                }
                continue;
            }
            if stage == 0 {
                if let Kind::IsNull {
                    value,
                    exists: true,
                    ..
                } = &node.kind
                    && let Kind::Field(name) = &ast.nodes[*value].kind
                    && let Some(field) = schema.fields.iter().find(|f| &f.name == name)
                {
                    let message = if field.data_type == DataType::Json {
                        "'exists' on a whole JSON field is not supported, only on a key within it"
                            .into()
                    } else {
                        format!(
                            "'exists' is only supported on JSON keys and dynamic fields, but {} is {}",
                            py_repr(name),
                            field.data_type.name().to_ascii_lowercase()
                        )
                    };
                    return Err(parser::diagnostic(
                        &message,
                        source,
                        ast.nodes[*value].pos,
                        name.chars().count(),
                        None,
                    ));
                }
                // 3.x 改写动态字段时跳过 TextMatchOp 与几何谓词，schema 外的名字在动态集合里同样是未知字段。
                if let Kind::TextMatch { field, .. } | Kind::Geometry { field, .. } = &node.kind
                    && let Kind::Field(name) = &ast.nodes[*field].kind
                    && !matches!(name.as_str(), "_seq" | "_partition" | "$meta")
                    && !schema.fields.iter().any(|f| &f.name == name)
                {
                    return Err(eval::field_error(
                        name,
                        ast.nodes[*field].pos,
                        source,
                        schema,
                    ));
                }
                let children = match &node.kind {
                    Kind::And(ids) | Kind::Or(ids) => {
                        let operator = if matches!(node.kind, Kind::And(_)) {
                            "and"
                        } else {
                            "or"
                        };
                        work.push((id, 1, ""));
                        for &child in ids.iter().rev() {
                            work.extend([(child, 2, operator), (child, 0, "")]);
                        }
                        continue;
                    }
                    Kind::Cmp(_, a, b) | Kind::Arith(_, a, b) => vec![*a, *b],
                    Kind::In { field, list, .. } => vec![*field, *list],
                    Kind::List(ids) => ids.clone(),
                    Kind::Not(value)
                    | Kind::Length(value)
                    | Kind::Neg(value)
                    | Kind::Like { value, .. }
                    | Kind::IsNull { value, .. }
                    | Kind::Contains { value, .. } => vec![*value],
                    Kind::Path { base, .. } => vec![*base],
                    Kind::TextMatch { field, .. } | Kind::Geometry { field, .. } => vec![*field],
                    _ => Vec::new(),
                };
                if !children.is_empty() {
                    work.push((id, 1, ""));
                    work.extend(children.into_iter().rev().map(|id| (id, 0, "")));
                    continue;
                }
            }
            types[id] = match &node.kind {
                Kind::Lit(literal) => literal.sem(),
                Kind::Field(name) => {
                    if matches!(name.as_str(), "_seq" | "_partition" | "$meta") {
                        return Err(eval::field_error(name, node.pos, source, schema));
                    }
                    match schema.fields.iter().find(|f| &f.name == name) {
                        Some(f) if f.data_type == DataType::Json => "string",
                        Some(f) if f.data_type == DataType::Array => "dynamic",
                        Some(f) if f.data_type == DataType::Timestamptz => "timestamptz",
                        Some(f) => eval::sem(f.data_type).ok_or_else(|| {
                            parser::diagnostic(
                                &format!(
                                    "field {} of type {} cannot be used in scalar filter expressions",
                                    py_repr(name),
                                    f.data_type.name().to_ascii_lowercase(),
                                ),
                                source,
                                node.pos,
                                name.chars().count(),
                                None,
                            )
                        })?,
                        None if schema.enable_dynamic_field => "dynamic",
                        None => return Err(eval::field_error(name, node.pos, source, schema)),
                    }
                }
                Kind::Meta(_) => {
                    if !schema.enable_dynamic_field {
                        return Err(eval::field_diagnostic(
                            "$meta access requires schema enable_dynamic_field=True",
                            "$meta",
                            node.pos,
                            source,
                            schema,
                        ));
                    }
                    "dynamic"
                }
                Kind::Cmp(op, left, right) => {
                    let (a, b) = (types[*left], types[*right]);
                    if !eval::compatible(a, b) {
                        return Err(parser::diagnostic(
                            &format!("comparison '{op}' between incompatible types"),
                            source,
                            node.pos,
                            op.len(),
                            Some(&format!(
                                "left side is {}, right side is {}",
                                eval::describe(ast, *left, a),
                                eval::describe(ast, *right, b)
                            )),
                        ));
                    }
                    "bool"
                }
                Kind::And(_) | Kind::Or(_) => "bool",
                Kind::Not(child) => {
                    if types[*child] != "bool" {
                        return Err(parser::diagnostic(
                            &format!("operand of 'not' must be boolean, got {}", types[*child]),
                            source,
                            node.pos,
                            1,
                            None,
                        ));
                    }
                    "bool"
                }
                Kind::List(ids) => {
                    let first = ids.first().map_or("empty", |id| types[*id]);
                    for &child in ids.iter().skip(1) {
                        if !eval::compatible(first, types[child]) {
                            return Err(parser::diagnostic(
                                &format!(
                                    "list elements must be of compatible types, got {first} and {}",
                                    types[child]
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
                    if b != "empty" && !eval::compatible(a, b) {
                        let Kind::Field(name) = &ast.nodes[*field].kind else {
                            return Err(eval::unsupported());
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
                Kind::Like { value, .. } => {
                    if !matches!(types[*value], "string" | "dynamic") {
                        let description = eval::describe(ast, *value, types[*value]);
                        return Err(parser::diagnostic(
                            &format!("LIKE requires a string operand, got {description}"),
                            source,
                            node.pos,
                            1,
                            Some(&format!("operand is {description}")),
                        ));
                    }
                    "bool"
                }
                Kind::IsNull { .. } | Kind::TextMatch { .. } => "bool",
                Kind::Path { .. } => "dynamic",
                Kind::Contains { value, .. } | Kind::Length(value) => {
                    let is_json = matches!(&ast.nodes[*value].kind,Kind::Field(name) if schema.fields.iter().any(|f| &f.name==name && f.data_type==DataType::Json));
                    if types[*value] != "dynamic" && !is_json {
                        let op = if matches!(node.kind, Kind::Length(_)) {
                            "array_length"
                        } else {
                            "array_contains"
                        };
                        return Err(parser::diagnostic(
                            &format!(
                                "{op} requires an array or dynamic value, got {}",
                                types[*value]
                            ),
                            source,
                            node.pos,
                            1,
                            None,
                        ));
                    }
                    if matches!(node.kind, Kind::Length(_)) {
                        "int"
                    } else {
                        "bool"
                    }
                }
                Kind::Arith(op, left, right) => {
                    let (a, b) = (types[*left], types[*right]);
                    // 时间戳 ± 区间、区间 + 时间戳得到时间戳；其余组合要求数值操作数（3.x 同）。
                    if (a == "timestamptz" && b == "interval" && matches!(op.as_str(), "+" | "-"))
                        || (a == "interval" && b == "timestamptz" && op == "+")
                    {
                        "timestamptz"
                    } else {
                        for (side, id, t) in [("left", *left, a), ("right", *right, b)] {
                            if !matches!(t, "int" | "float" | "dynamic") {
                                return Err(numeric_operand(
                                    op, side, ast, id, t, node.pos, source,
                                ));
                            }
                        }
                        numeric_result(op, a, b)
                    }
                }
                // 3.x 把非字面量的一元负号解析成 `0 - x`，类型规则与二元减法相同。
                Kind::Neg(child) => {
                    let t = types[*child];
                    if !matches!(t, "int" | "float" | "dynamic") {
                        return Err(numeric_operand(
                            "-", "right", ast, *child, t, node.pos, source,
                        ));
                    }
                    numeric_result("-", "int", t)
                }
                // 3.x 的先后：字段按普通引用检查（上面已做）→ 必须是 GEOMETRY 列 → 字面量是合法 WKT。
                Kind::Geometry { op, field, wkt, .. } => {
                    if types[*field] != "geometry" {
                        return Err(parser::diagnostic(
                            &format!(
                                "{} requires a GEOMETRY field, got {}",
                                op.name(),
                                eval::describe(ast, *field, types[*field])
                            ),
                            source,
                            node.pos,
                            1,
                            None,
                        ));
                    }
                    if let Some((text, pos)) = wkt
                        && !crate::geometry::is_valid(text)
                    {
                        return Err(parser::diagnostic(
                            "geometry predicate requires a valid WKT literal",
                            source,
                            *pos,
                            1,
                            None,
                        ));
                    }
                    "bool"
                }
            };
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
        // 类型检查之后把一元负号改写成 `0 - x`（3.x 的 AST 形状），三条路线只处理二元算术；
        // 解析结果不变，解析 fixture 仍看到 `Kind::Neg`。
        let mut ast = ast.clone();
        for id in 0..ast.nodes.len() {
            if let Kind::Neg(child) = ast.nodes[id].kind {
                let pos = ast.nodes[id].pos;
                ast.nodes.push(parser::Node {
                    kind: Kind::Lit(Literal::Int("0".into())),
                    pos,
                });
                let zero = ast.nodes.len() - 1;
                ast.nodes[id].kind = Kind::Arith("-".into(), zero, child);
            }
        }
        let mut backend = Backend::Arrow;
        let operands: Vec<Option<Operand>> = ast
            .nodes
            .iter()
            .map(|node| match &node.kind {
                Kind::Field(name) if matches!(name.as_str(), "_seq" | "_partition") => None,
                Kind::Field(name) => Some(
                    if let Some(i) = schema.fields.iter().position(|f| &f.name == name) {
                        if schema.fields[i].data_type == DataType::Timestamptz {
                            Operand::Timestamp(i)
                        } else {
                            Operand::Column(i)
                        }
                    } else {
                        if schema.enable_dynamic_field && backend == Backend::Arrow {
                            backend = Backend::Hybrid;
                        }
                        Operand::Dynamic(name.clone())
                    },
                ),
                Kind::Meta(key) => {
                    if backend == Backend::Arrow {
                        backend = Backend::Hybrid;
                    }
                    Some(Operand::Dynamic(key.clone()))
                }
                Kind::Lit(l) => Some(Operand::Literal(l.clone())),
                // 3.x 只把 text_match 标成 hybrid：先走列式，碰到它才回退逐行，
                // 排在它前面的操作数可能先报错，所以不能直接选逐行路线。
                Kind::TextMatch { .. } => {
                    if backend == Backend::Arrow {
                        backend = Backend::Hybrid;
                    }
                    None
                }
                Kind::Path { .. }
                | Kind::Contains { .. }
                | Kind::Length(_)
                | Kind::Geometry { .. } => {
                    backend = Backend::Python;
                    None
                }
                _ => None,
            })
            .collect();
        let patterns = ast
            .nodes
            .iter()
            .map(|node| match &node.kind {
                Kind::Like { pattern, .. } => Some(super::python::LikePattern::new(pattern)),
                _ => None,
            })
            .collect();
        let text_queries = ast
            .nodes
            .iter()
            .map(|node| match &node.kind {
                Kind::TextMatch { query, .. } => Some(TextQuery::new(query)),
                _ => None,
            })
            .collect();
        let geometries = ast
            .nodes
            .iter()
            .map(|node| match &node.kind {
                Kind::Geometry {
                    op, wkt, distance, ..
                } => GeometryTest::new(*op, wkt.as_ref().map(|(text, _)| text.as_str()), distance)
                    .map(Some),
                _ => Ok(None),
            })
            .collect::<Result<_>>()?;
        let mut integers = vec![None; ast.nodes.len()];
        for node in &ast.nodes {
            if let Kind::Arith(_, a, b) = &node.kind {
                for &child in [a, b] {
                    if let Kind::Lit(Literal::Int(text)) = &ast.nodes[child].kind {
                        integers[child] = Some(super::python_num::Integer::literal(text)?);
                    }
                }
            }
        }
        let paths = ast
            .nodes
            .iter()
            .map(|node| match &node.kind {
                Kind::Path { parts, .. } => Some(
                    parts
                        .iter()
                        .map(super::python_json::PathStep::new)
                        .collect(),
                ),
                _ => None,
            })
            .collect();
        let chunk_local = backend == Backend::Arrow
            && operands.iter().flatten().all(|operand| match operand {
                Operand::Column(i) | Operand::Timestamp(i) => {
                    schema.fields[*i].data_type != DataType::Json
                }
                Operand::Literal(_) => true,
                Operand::Dynamic(_) | Operand::Absent => false,
            });
        let schema_fields = ast
            .nodes
            .iter()
            .map(|node| {
                matches!(
                    &node.kind,
                    Kind::Field(name) if schema.fields.iter().any(|f| &f.name == name)
                )
            })
            .collect();
        let memberships = super::columns::Memberships::new(ast.nodes.len());
        let equiv = analyze_python_equiv(&ast, &operands, schema);
        let python_equiv_all = equiv[ast.root]
            .as_ref()
            .filter(|node| node.family == EquivFamily::Bool)
            .map(|node| PythonEquivInfo {
                nullable_in_cols: node.nullable_in_cols.clone(),
                error_free: node.error_free,
            });
        let whole_tree_error_free = analyze_error_free(&ast, &operands, schema, &[ast.root]);
        let pre_screen = build_pre_screen(&ast, &operands, schema, backend, &equiv);
        Ok(Self {
            ast,
            operands,
            names: schema.fields.iter().map(|f| f.name.clone()).collect(),
            backend,
            chunk_local,
            memberships,
            patterns,
            text_queries,
            geometries,
            integers,
            paths,
            schema_fields,
            python_equiv_all,
            whole_tree_error_free,
            pre_screen,
        })
    }

    pub(super) fn evaluate_rows(&self, rows: &[DynamicRow<'_>]) -> Result<SourceBits> {
        if rows.is_empty() {
            return Ok(SourceBits::new(0));
        }
        match self.backend {
            Backend::Python => super::python::evaluate_tree(self, rows),
            Backend::Arrow | Backend::Hybrid => super::columns::evaluate_rows(self, rows),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EquivFamily {
    Int,
    Float,
    String,
    Bool,
}

#[derive(Debug, Clone)]
struct NodeEquiv {
    family: EquivFamily,
    non_nullable: bool,
    error_free: bool,
    nullable_in_cols: Vec<usize>,
}

fn push_unique_sorted(dst: &mut Vec<usize>, cols: &[usize]) {
    for &col in cols {
        if let Err(pos) = dst.binary_search(&col) {
            dst.insert(pos, col);
        }
    }
}

/// 迭代后序计算每个 AST 节点是否满足 0050 §3.1 `PythonEquiv` 白名单（不用宿主递归，防万层深树爆栈）。
fn analyze_python_equiv(
    ast: &Ast,
    operands: &[Option<Operand>],
    schema: &CollectionSchema,
) -> Vec<Option<NodeEquiv>> {
    let mut out: Vec<Option<NodeEquiv>> = vec![None; ast.nodes.len()];
    let mut work: Vec<(usize, bool)> = vec![(ast.root, false)];
    while let Some((id, done)) = work.pop() {
        let kind = &ast.nodes[id].kind;
        if !done {
            match kind {
                Kind::Cmp(_, a, b) => {
                    work.push((id, true));
                    work.push((*b, false));
                    work.push((*a, false));
                }
                Kind::And(ids) | Kind::Or(ids) => {
                    work.push((id, true));
                    work.extend(ids.iter().rev().map(|&c| (c, false)));
                }
                Kind::Not(child)
                | Kind::IsNull {
                    value: child,
                    exists: false,
                    ..
                } => {
                    work.push((id, true));
                    work.push((*child, false));
                }
                // 叶子与白名单外的节点直接求值（白名单外节点无需遍历子节点）。
                Kind::Lit(_) | Kind::Field(_) | Kind::In { .. } => {
                    work.push((id, true));
                }
                _ => {}
            }
            continue;
        }
        out[id] = match kind {
            Kind::Lit(lit) => match lit {
                Literal::Bool(_) => Some(NodeEquiv {
                    family: EquivFamily::Bool,
                    non_nullable: true,
                    error_free: true,
                    nullable_in_cols: Vec::new(),
                }),
                Literal::Float(_) => Some(NodeEquiv {
                    family: EquivFamily::Float,
                    non_nullable: true,
                    error_free: true,
                    nullable_in_cols: Vec::new(),
                }),
                Literal::String(_) => Some(NodeEquiv {
                    family: EquivFamily::String,
                    non_nullable: true,
                    error_free: true,
                    nullable_in_cols: Vec::new(),
                }),
                Literal::Int(s) if s.parse::<i64>().is_ok() => Some(NodeEquiv {
                    family: EquivFamily::Int,
                    non_nullable: true,
                    error_free: true,
                    nullable_in_cols: Vec::new(),
                }),
                _ => None,
            },
            Kind::Field(_) => match operands[id] {
                Some(Operand::Column(col)) => {
                    let field = &schema.fields[col];
                    let family = match field.data_type {
                        DataType::Bool => Some(EquivFamily::Bool),
                        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => {
                            Some(EquivFamily::Int)
                        }
                        DataType::Float | DataType::Double => Some(EquivFamily::Float),
                        DataType::VarChar => Some(EquivFamily::String),
                        _ => None,
                    };
                    family.map(|family| NodeEquiv {
                        family,
                        non_nullable: !field.nullable,
                        error_free: true,
                        nullable_in_cols: Vec::new(),
                    })
                }
                _ => None,
            },
            Kind::Cmp(op, a, b) => {
                if eval::Comparison::parse(op).is_err() {
                    None
                } else if let (Some(ea), Some(eb)) = (&out[*a], &out[*b]) {
                    let (ok, mixed_num) = match (ea.family, eb.family) {
                        (EquivFamily::Int, EquivFamily::Int)
                        | (EquivFamily::Float, EquivFamily::Float)
                        | (EquivFamily::String, EquivFamily::String)
                        | (EquivFamily::Bool, EquivFamily::Bool) => (true, false),
                        (EquivFamily::Int, EquivFamily::Float)
                        | (EquivFamily::Float, EquivFamily::Int) => (true, true),
                        _ => (false, false),
                    };
                    if ok {
                        let mut nullable_in_cols = ea.nullable_in_cols.clone();
                        push_unique_sorted(&mut nullable_in_cols, &eb.nullable_in_cols);
                        Some(NodeEquiv {
                            family: EquivFamily::Bool,
                            non_nullable: ea.non_nullable && eb.non_nullable,
                            error_free: !mixed_num && ea.error_free && eb.error_free,
                            nullable_in_cols,
                        })
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Kind::IsNull {
                value,
                exists: false,
                ..
            } => out[*value].as_ref().map(|ev| NodeEquiv {
                family: EquivFamily::Bool,
                // `is null` / `is not null` 永不返回 None。
                non_nullable: true,
                error_free: ev.error_free,
                nullable_in_cols: ev.nullable_in_cols.clone(),
            }),
            Kind::In { field, list, .. } => {
                let col_family = match operands[*field] {
                    Some(Operand::Column(col)) => {
                        let f = &schema.fields[col];
                        match f.data_type {
                            DataType::Int8
                            | DataType::Int16
                            | DataType::Int32
                            | DataType::Int64 => Some((col, EquivFamily::Int, f.nullable)),
                            DataType::VarChar => Some((col, EquivFamily::String, f.nullable)),
                            DataType::Bool => Some((col, EquivFamily::Bool, f.nullable)),
                            // 严禁浮点列与动态/JSON/Array/Timestamptz/Geometry 列。
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some((col, family, nullable)) = col_family
                    && let Kind::List(items) = &ast.nodes[*list].kind
                    && items
                        .iter()
                        .all(|&item| match (&ast.nodes[item].kind, family) {
                            (Kind::Lit(Literal::Int(s)), EquivFamily::Int) => {
                                s.parse::<i64>().is_ok()
                            }
                            (Kind::Lit(Literal::String(_)), EquivFamily::String) => true,
                            (Kind::Lit(Literal::Bool(_)), EquivFamily::Bool) => true,
                            _ => false,
                        })
                {
                    Some(NodeEquiv {
                        family: EquivFamily::Bool,
                        non_nullable: !nullable,
                        error_free: true,
                        nullable_in_cols: if nullable { vec![col] } else { Vec::new() },
                    })
                } else {
                    None
                }
            }
            Kind::And(ids) | Kind::Or(ids) => {
                let mut ok = true;
                let mut non_nullable = true;
                let mut error_free = true;
                let mut nullable_in_cols = Vec::new();
                for &c in ids {
                    let Some(ec) = &out[c] else {
                        ok = false;
                        break;
                    };
                    if ec.family != EquivFamily::Bool {
                        ok = false;
                        break;
                    }
                    non_nullable &= ec.non_nullable;
                    error_free &= ec.error_free;
                    push_unique_sorted(&mut nullable_in_cols, &ec.nullable_in_cols);
                }
                ok.then_some(NodeEquiv {
                    family: EquivFamily::Bool,
                    non_nullable,
                    error_free,
                    nullable_in_cols,
                })
            }
            Kind::Not(child) => out[*child]
                .as_ref()
                .filter(|ec| ec.family == EquivFamily::Bool)
                .map(|ec| NodeEquiv {
                    family: EquivFamily::Bool,
                    non_nullable: ec.non_nullable,
                    error_free: ec.error_free,
                    nullable_in_cols: ec.nullable_in_cols.clone(),
                }),
            _ => None,
        };
    }
    out
}

/// 节点在 Python 路线中是否保证产出布尔或空值（绝不触发 `Value::boolean()` 的非布尔报错）。
fn guaranteed_bool(
    ast: &Ast,
    operands: &[Option<Operand>],
    schema: &CollectionSchema,
    id: usize,
) -> bool {
    match &ast.nodes[id].kind {
        Kind::Cmp(..)
        | Kind::And(_)
        | Kind::Or(_)
        | Kind::Not(_)
        | Kind::Like { .. }
        | Kind::IsNull { .. }
        | Kind::Contains { .. }
        | Kind::TextMatch { .. }
        | Kind::Geometry { .. }
        | Kind::In { .. }
        | Kind::Lit(Literal::Bool(_)) => true,
        Kind::Field(_) => matches!(
            operands[id],
            Some(Operand::Column(col)) if schema.fields[col].data_type == DataType::Bool
        ),
        _ => false,
    }
}

/// 迭代分析给定根合取项集合 `roots` 在 Python 逐行求值中是否无错（0050 §3.2）。
/// 显式遍历全部子节点（含 `Contains.targets` 与 `TextMatch.field`），严禁复用 `columns::referenced_columns`。
fn analyze_error_free(
    ast: &Ast,
    operands: &[Option<Operand>],
    schema: &CollectionSchema,
    roots: &[usize],
) -> ErrorFree {
    let mut json_cols = Vec::new();
    // (node_id, must_be_bool, allow_list_mode)
    // allow_list_mode: 0 = 禁止 List；1 = Kind::In.list（元素须全为非 Interval 字面量）；
    // 2 = Kind::Contains(mode != "any_one").targets（若为 List 则元素须全有 operand）。
    let mut work: Vec<(usize, bool, u8)> = roots.iter().rev().map(|&r| (r, true, 0)).collect();
    while let Some((id, must_be_bool, allow_list)) = work.pop() {
        if must_be_bool && !guaranteed_bool(ast, operands, schema, id) {
            return ErrorFree::Never;
        }
        let kind = &ast.nodes[id].kind;
        match kind {
            Kind::Arith(..) | Kind::Neg(_) => return ErrorFree::Never,
            Kind::Lit(Literal::Interval(_)) => return ErrorFree::Never,
            Kind::Lit(_) | Kind::Meta(_) => {}
            Kind::Field(_) => match operands[id] {
                Some(Operand::Column(col)) => match schema.fields[col].data_type {
                    DataType::FloatVector | DataType::SparseFloatVector => {
                        return ErrorFree::Never;
                    }
                    DataType::Json => push_unique_sorted(&mut json_cols, &[col]),
                    _ => {}
                },
                Some(Operand::Timestamp(_) | Operand::Dynamic(_) | Operand::Absent) | None => {}
                Some(Operand::Literal(Literal::Interval(_))) => return ErrorFree::Never,
                Some(Operand::Literal(_)) => {}
            },
            Kind::List(ids) => match allow_list {
                1 => {
                    for &item in ids {
                        match &ast.nodes[item].kind {
                            Kind::Lit(Literal::Interval(_)) => return ErrorFree::Never,
                            Kind::Lit(_) => {}
                            _ => return ErrorFree::Never,
                        }
                    }
                }
                2 => {
                    for &item in ids {
                        // `python.rs::target_operand` 仅接受 `tree.operands[item].is_some()`，否则报 ListLit 错。
                        if operands[item].is_none() {
                            return ErrorFree::Never;
                        }
                        work.push((item, false, 0));
                    }
                }
                _ => return ErrorFree::Never,
            },
            Kind::And(ids) | Kind::Or(ids) => {
                work.extend(ids.iter().rev().map(|&c| (c, true, 0)));
            }
            Kind::Not(child) => work.push((*child, true, 0)),
            Kind::Cmp(op, a, b) => {
                if eval::Comparison::parse(op).is_err() {
                    return ErrorFree::Never;
                }
                work.push((*b, false, 0));
                work.push((*a, false, 0));
            }
            Kind::Like { value, .. }
            | Kind::IsNull { value, .. }
            | Kind::TextMatch { field: value, .. }
            | Kind::Geometry { field: value, .. } => {
                work.push((*value, false, 0));
            }
            Kind::In { field, list, .. } => {
                // `membership` 遇 list/dict 报 unhashable type：左侧须为声明非数组/非 JSON/非向量标量列。
                let safe_lhs = match operands[*field] {
                    Some(Operand::Column(col)) => !matches!(
                        schema.fields[col].data_type,
                        DataType::Array
                            | DataType::Json
                            | DataType::FloatVector
                            | DataType::SparseFloatVector
                    ),
                    Some(Operand::Timestamp(_)) => true,
                    _ => false,
                };
                if !safe_lhs {
                    return ErrorFree::Never;
                }
                work.push((*list, false, 1));
                work.push((*field, false, 0));
            }
            Kind::Path { base, .. } => {
                record_decode_target(operands, schema, *base, &mut json_cols);
                work.push((*base, false, 0));
            }
            Kind::Length(value) => {
                record_decode_target(operands, schema, *value, &mut json_cols);
                work.push((*value, false, 0));
            }
            Kind::Contains {
                value,
                targets,
                mode,
            } => {
                record_decode_target(operands, schema, *value, &mut json_cols);
                let target_allow_list = if mode != "any_one" { 2 } else { 0 };
                work.push((*targets, false, target_allow_list));
                work.push((*value, false, 0));
            }
        }
    }
    ErrorFree::IfJsonSafe(json_cols)
}

/// `Path.base` / `Contains.value` / `Length.value` 若直接指向声明的 `VarChar` 或 `Geometry` 列，
/// `python.rs` 会在运行期对其执行 JSON 解码，须纳入 `json_decode_safe` 门控（`Json` 列已全域收集）。
fn record_decode_target(
    operands: &[Option<Operand>],
    schema: &CollectionSchema,
    child: usize,
    json_cols: &mut Vec<usize>,
) {
    if let Some(Operand::Column(col)) = operands[child]
        && matches!(
            schema.fields[col].data_type,
            DataType::VarChar | DataType::Geometry
        )
    {
        push_unique_sorted(json_cols, &[col]);
    }
}

/// 迭代收集根部 `Kind::And` 展平后的顶层合取项（保持严格从左到右求值序）。
fn flatten_root_and(ast: &Ast) -> Vec<usize> {
    let mut out = Vec::new();
    let mut stack = vec![ast.root];
    while let Some(id) = stack.pop() {
        if let Kind::And(ids) = &ast.nodes[id].kind {
            stack.extend(ids.iter().rev().copied());
        } else {
            out.push(id);
        }
    }
    out
}

/// 无动态键 `Backend::Hybrid` 的列式致命错误门控：沿根迭代遍历可达节点，确认全部整数字面量在 `i64` 内、
/// 区间在 `interval_micros` 内，并返回 `columns::referenced_columns` 口径下的全部 `DataType::Json` 列下标。
fn hybrid_skip_json_cols(
    ast: &Ast,
    operands: &[Option<Operand>],
    schema: &CollectionSchema,
) -> Option<Vec<usize>> {
    // 含动态键的 Hybrid 不得跳过列式一相也不得预筛（整源动态键类型推断依赖全量存活行）。
    if operands
        .iter()
        .flatten()
        .any(|op| matches!(op, Operand::Dynamic(_)))
    {
        return None;
    }
    let mut stack = vec![ast.root];
    let mut cols = Vec::new();
    while let Some(id) = stack.pop() {
        match &ast.nodes[id].kind {
            Kind::Lit(Literal::Int(s)) if s.parse::<i64>().is_err() => return None,
            Kind::Lit(Literal::Interval(micros))
                if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0)
                    .contains(micros) =>
            {
                return None;
            }
            Kind::Field(_) => {
                if let Some(Operand::Column(col)) = operands[id]
                    && schema.fields[col].data_type == DataType::Json
                {
                    push_unique_sorted(&mut cols, &[col]);
                }
            }
            Kind::And(ids) | Kind::Or(ids) | Kind::List(ids) => {
                stack.extend(ids.iter().copied());
            }
            Kind::Cmp(_, a, b) | Kind::Arith(_, a, b) => {
                stack.push(*a);
                stack.push(*b);
            }
            Kind::In { field, list, .. } => {
                stack.push(*field);
                stack.push(*list);
            }
            Kind::Not(c)
            | Kind::Neg(c)
            | Kind::Length(c)
            | Kind::Like { value: c, .. }
            | Kind::IsNull { value: c, .. }
            | Kind::Path { base: c, .. }
            | Kind::Geometry { field: c, .. } => {
                stack.push(*c);
            }
            Kind::Contains { value, targets, .. } => {
                stack.push(*value);
                stack.push(*targets);
            }
            // 与 `columns::referenced_columns` 同口径：`TextMatch.field` 不在列式一相物化，不加入 `cols`。
            Kind::TextMatch { .. } | Kind::Lit(_) | Kind::Meta(_) => {}
        }
    }
    Some(cols)
}

fn build_pre_screen(
    ast: &Ast,
    operands: &[Option<Operand>],
    schema: &CollectionSchema,
    backend: Backend,
    equiv: &[Option<NodeEquiv>],
) -> Option<PreScreenPlan> {
    let hybrid_skip = match backend {
        Backend::Arrow => return None,
        Backend::Python => None,
        Backend::Hybrid => Some(hybrid_skip_json_cols(ast, operands, schema)?),
    };
    let conjuncts = flatten_root_and(ast);
    let mut mode_a = None;
    let mut mode_b = None;
    if conjuncts.len() >= 2 {
        let mut all_pre = Vec::new();
        let mut all_rem = Vec::new();
        let mut all_nullable_in = Vec::new();
        for &cid in &conjuncts {
            if let Some(info) = &equiv[cid]
                && info.family == EquivFamily::Bool
            {
                all_pre.push(cid);
                push_unique_sorted(&mut all_nullable_in, &info.nullable_in_cols);
            } else {
                all_rem.push(cid);
            }
        }
        if !all_pre.is_empty()
            && !all_rem.is_empty()
            && let ErrorFree::IfJsonSafe(rem_json_cols) =
                analyze_error_free(ast, operands, schema, &all_rem)
        {
            mode_a = Some(PreScreenSplit {
                pre_conjuncts: all_pre,
                rem_conjuncts: all_rem,
                nullable_in_cols: all_nullable_in,
                rem_json_cols,
            });
        }
        let mut prefix_len = 0;
        let mut prefix_nullable_in = Vec::new();
        for &cid in &conjuncts {
            if let Some(info) = &equiv[cid]
                && info.family == EquivFamily::Bool
                && info.non_nullable
            {
                prefix_len += 1;
                push_unique_sorted(&mut prefix_nullable_in, &info.nullable_in_cols);
            } else {
                break;
            }
        }
        if prefix_len > 0 && prefix_len < conjuncts.len() {
            mode_b = Some(PreScreenSplit {
                pre_conjuncts: conjuncts[..prefix_len].to_vec(),
                rem_conjuncts: conjuncts[prefix_len..].to_vec(),
                nullable_in_cols: prefix_nullable_in,
                rem_json_cols: Vec::new(),
            });
        }
    }
    if hybrid_skip.is_none() && mode_a.is_none() && mode_b.is_none() {
        return None;
    }
    Some(PreScreenPlan {
        hybrid_skip_json_cols: hybrid_skip,
        mode_a,
        mode_b,
    })
}
