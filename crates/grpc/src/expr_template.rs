//! 过滤表达式模板（0054）：把 `{name}` 占位符换成 `expr_template_values` 中的值，与 3.x
//! `translators/expr_template.py` 一致。引擎的解析器只见到替换后的表达式。

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};

use milvus_lite_core::EngineError;
use milvus_lite_core::error::py_float_repr;

use crate::pb::schema::template_array_value::Data;
use crate::pb::schema::template_value::Val;
use crate::pb::schema::{TemplateArrayValue, TemplateValue};

enum Part<'a> {
    Text(&'a str),
    Placeholder(&'a str),
}

/// 按出现次序切出占位符。引号内的花括号是字符串内容；形状不符的 `{` 原样留给解析器报错。
fn scan(expr: &str) -> Vec<Part<'_>> {
    // 只在 ASCII 字节处切分，多字节字符的后续字节不会与引号、反斜杠或花括号相等。
    let bytes = expr.as_bytes();
    let mut parts = Vec::new();
    let (mut i, mut start) = (0, 0);
    while let Some(&byte) = bytes.get(i) {
        match byte {
            b'\'' | b'"' => {
                i = skip_string(bytes, i);
                continue;
            }
            b'{' => {
                if let Some(name) = placeholder(&expr[i + 1..]) {
                    if start < i {
                        parts.push(Part::Text(&expr[start..i]));
                    }
                    parts.push(Part::Placeholder(name));
                    i += name.len() + 2;
                    start = i;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if start < expr.len() {
        parts.push(Part::Text(&expr[start..]));
    }
    parts
}

/// 3.x 的 `\{([A-Za-z_][A-Za-z0-9_]*)\}`，`rest` 从 `{` 之后开始。
fn placeholder(rest: &str) -> Option<&str> {
    let len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    let valid =
        len > 0 && !rest.as_bytes()[0].is_ascii_digit() && rest.as_bytes().get(len) == Some(&b'}');
    valid.then(|| &rest[..len])
}

/// 返回字符串字面量之后的位置；未闭合时返回末尾，由解析器报错。
fn skip_string(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while let Some(&byte) = bytes.get(i) {
        if byte == b'\\' {
            i += 2;
        } else if byte == bytes[start] {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// 先一次报出全部缺失的占位符，再按出现次序替换；没有用到的值不检查。
pub(crate) fn render<'a>(
    expr: &'a str,
    values: &HashMap<String, TemplateValue>,
) -> Result<Cow<'a, str>, EngineError> {
    let parts = scan(expr);
    let missing: BTreeSet<&str> = parts
        .iter()
        .filter_map(|part| match part {
            Part::Placeholder(name) if !values.contains_key(*name) => Some(*name),
            _ => None,
        })
        .collect();
    if !missing.is_empty() {
        let names: Vec<String> = missing.iter().map(|name| format!("{{{name}}}")).collect();
        return Err(EngineError::SchemaValidation(format!(
            "missing filter template value(s) for {}",
            names.join(", ")
        )));
    }
    if !parts
        .iter()
        .any(|part| matches!(part, Part::Placeholder(_)))
    {
        return Ok(Cow::Borrowed(expr));
    }
    let mut out = String::with_capacity(expr.len());
    for part in parts {
        match part {
            Part::Text(text) => out.push_str(text),
            Part::Placeholder(name) => push_value(&mut out, &values[name], name)?,
        }
    }
    Ok(Cow::Owned(out))
}

fn invalid(name: &str, reason: &str) -> EngineError {
    // 占位符名只含 ASCII 字母、数字与下划线，Python 的 `repr` 就是加单引号。
    EngineError::SchemaValidation(format!("filter template value '{name}'{reason}"))
}

fn push_value(out: &mut String, value: &TemplateValue, name: &str) -> Result<(), EngineError> {
    match &value.val {
        Some(Val::BoolVal(v)) => push_bool(out, *v),
        Some(Val::Int64Val(v)) => push_int(out, *v),
        Some(Val::FloatVal(v)) => return push_double(out, *v, name),
        Some(Val::StringVal(v)) => push_string(out, v),
        Some(Val::ArrayVal(v)) => return push_array(out, v, name),
        Some(Val::BytesVal(_)) => {
            return Err(invalid(
                name,
                ": binary values are not supported in expressions",
            ));
        }
        None => return Err(invalid(name, " has no value set")),
    }
    Ok(())
}

fn push_array(out: &mut String, array: &TemplateArrayValue, name: &str) -> Result<(), EngineError> {
    fn list<T>(
        out: &mut String,
        items: &[T],
        mut push: impl FnMut(&mut String, &T) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        out.push('[');
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            push(out, item)?;
        }
        out.push(']');
        Ok(())
    }
    match &array.data {
        // pymilvus 的空列表不带元素类型。
        None => {
            out.push_str("[]");
            Ok(())
        }
        Some(Data::BoolData(v)) => list(out, &v.data, |out, v| {
            push_bool(out, *v);
            Ok(())
        }),
        Some(Data::LongData(v)) => list(out, &v.data, |out, v| {
            push_int(out, *v);
            Ok(())
        }),
        Some(Data::DoubleData(v)) => list(out, &v.data, |out, v| push_double(out, *v, name)),
        Some(Data::StringData(v)) => list(out, &v.data, |out, v| {
            push_string(out, v);
            Ok(())
        }),
        Some(Data::ArrayData(v)) => list(out, &v.data, |out, v| push_array(out, v, name)),
        Some(Data::JsonData(_)) => Err(invalid(
            name,
            ": JSON arrays are not supported in expressions",
        )),
    }
}

fn push_bool(out: &mut String, value: bool) {
    out.push_str(if value { "true" } else { "false" });
}

fn push_int(out: &mut String, value: i64) {
    out.push_str(&value.to_string());
}

fn push_double(out: &mut String, value: f64, name: &str) -> Result<(), EngineError> {
    if !value.is_finite() {
        return Err(invalid(name, ": non-finite floats are not supported"));
    }
    out.push_str(&py_float_repr(value));
    Ok(())
}

/// 转义表与过滤词法分析器接受的转义一致；其余字符原样写出。
fn push_string(out: &mut String, value: &str) {
    out.push('\'');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('\'');
}

#[cfg(test)]
mod tests {
    //! 期望值取自参照 `b9de7db` 的 tests/adapter/test_expr_template.py（Apache-2.0），另补边界形状。
    use super::*;
    use crate::pb::schema::{
        BoolArray, DoubleArray, JsonArray, LongArray, StringArray, TemplateArrayValueArray,
    };

    fn scalar(val: Val) -> TemplateValue {
        TemplateValue { val: Some(val) }
    }
    fn array(data: Data) -> TemplateValue {
        scalar(Val::ArrayVal(TemplateArrayValue { data: Some(data) }))
    }
    fn longs(data: &[i64]) -> Data {
        Data::LongData(LongArray {
            data: data.to_vec(),
        })
    }
    fn run(expr: &str, values: &[(&str, TemplateValue)]) -> Result<String, String> {
        let values = values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect();
        match render(expr, &values) {
            Ok(text) => Ok(text.into_owned()),
            Err(EngineError::SchemaValidation(message)) => Err(message),
            Err(other) => panic!("unexpected error kind: {other:?}"),
        }
    }

    #[test]
    fn values_render_as_filter_literals() {
        let text = |v: &str| scalar(Val::StringVal(v.to_owned()));
        for (value, expected) in [
            (scalar(Val::BoolVal(true)), "true"),
            (scalar(Val::BoolVal(false)), "false"),
            (scalar(Val::Int64Val(i64::MIN)), "-9223372036854775808"),
            (scalar(Val::FloatVal(0.1)), "0.1"),
            (scalar(Val::FloatVal(1.0)), "1.0"),
            (scalar(Val::FloatVal(-0.0)), "-0.0"),
            (scalar(Val::FloatVal(1e-5)), "1e-05"),
            (scalar(Val::FloatVal(1e16)), "1e+16"),
            (scalar(Val::FloatVal(1.000000001)), "1.000000001"),
            (
                text("O'Reilly \\ \"x\"\n\r\t"),
                r#"'O\'Reilly \\ "x"\n\r\t'"#,
            ),
            (text("foo\\"), r"'foo\\'"),
            // 值里的花括号不再当作占位符。
            (text("E[0-9]{4}{x}"), "'E[0-9]{4}{x}'"),
            (array(longs(&[-1, 2])), "[-1, 2]"),
            (array(longs(&[])), "[]"),
            (
                array(Data::BoolData(BoolArray {
                    data: vec![true, false],
                })),
                "[true, false]",
            ),
            (
                array(Data::DoubleData(DoubleArray {
                    data: vec![0.5, 1.2345678901234567],
                })),
                "[0.5, 1.2345678901234567]",
            ),
            (
                array(Data::StringData(StringArray {
                    data: vec!["北京".into(), "a'b".into()],
                })),
                r"['北京', 'a\'b']",
            ),
            (
                array(Data::ArrayData(TemplateArrayValueArray {
                    data: vec![
                        TemplateArrayValue {
                            data: Some(longs(&[1, 2])),
                        },
                        TemplateArrayValue { data: None },
                    ],
                })),
                "[[1, 2], []]",
            ),
            (
                scalar(Val::ArrayVal(TemplateArrayValue { data: None })),
                "[]",
            ),
        ] {
            assert_eq!(
                run("f in {x}", &[("x", value)]).unwrap(),
                format!("f in {expected}")
            );
        }
    }

    #[test]
    fn only_well_formed_braces_outside_strings_are_placeholders() {
        let one = || scalar(Val::Int64Val(1));
        for (expr, expected) in [
            ("", ""),
            ("age > 18", "age > 18"),
            ("a > {x} or a == {x}", "a > 1 or a == 1"),
            ("{x}{x}", "11"),
            ("城 == '北' and {x}", "城 == '北' and 1"),
            (r#"n == "{y}" and a > {x}"#, r#"n == "{y}" and a > 1"#),
            ("n == '{y}' or a > {x}", "n == '{y}' or a > 1"),
            (r#"n == "a\"{y}" and a > {x}"#, r#"n == "a\"{y}" and a > 1"#),
            (r"n == 'a\北{y}' and a > {x}", r"n == 'a\北{y}' and a > 1"),
            // 未闭合的字符串与形状不符的花括号原样交给解析器。
            ("n == 'a {x}", "n == 'a {x}"),
            (r"n == 'a\", r"n == 'a\"),
            (
                "{ x } {1x} {} {x {é} {x.y} {",
                "{ x } {1x} {} {x {é} {x.y} {",
            ),
            ("{{x}}", "{1}"),
            ("j[\"k\"] > {x}", "j[\"k\"] > 1"),
        ] {
            assert_eq!(run(expr, &[("x", one())]).unwrap(), expected, "{expr}");
        }
    }

    #[test]
    fn unusable_values_are_reported_like_the_reference() {
        for (expr, values, message) in [
            (
                "a > {b} and c in {a} and d == {b} and e == {ok}",
                vec![("ok", scalar(Val::BytesVal(Vec::new())))],
                "missing filter template value(s) for {a}, {b}",
            ),
            (
                "a == {x}",
                vec![("x", scalar(Val::BytesVal(vec![0, 1])))],
                "filter template value 'x': binary values are not supported in expressions",
            ),
            (
                "a == {x}",
                vec![("x", TemplateValue { val: None })],
                "filter template value 'x' has no value set",
            ),
            (
                "a == {x}",
                vec![("x", scalar(Val::FloatVal(f64::NAN)))],
                "filter template value 'x': non-finite floats are not supported",
            ),
            (
                "a in {x}",
                vec![(
                    "x",
                    array(Data::DoubleData(DoubleArray {
                        data: vec![1.0, f64::INFINITY],
                    })),
                )],
                "filter template value 'x': non-finite floats are not supported",
            ),
            (
                "a in {x}",
                vec![(
                    "x",
                    array(Data::JsonData(JsonArray {
                        data: vec![b"1".to_vec()],
                    })),
                )],
                "filter template value 'x': JSON arrays are not supported in expressions",
            ),
        ] {
            assert_eq!(run(expr, &values).unwrap_err(), message);
        }
        // 没有用到的值不检查。
        assert_eq!(
            run("a > 1", &[("x", TemplateValue { val: None })]).unwrap(),
            "a > 1"
        );
    }
}
