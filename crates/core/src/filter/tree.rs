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
