//! 按 Python `json.dumps` 的分隔符、浮点与转义规则输出 JSON 文本。
//! `$meta` 用 `sort_keys=True` / `ensure_ascii=True`，JSON 字段保留键序并用 `ensure_ascii=False`。
//! 共享 JSON 文件按 `json.dump(indent=2, sort_keys=True, ensure_ascii=False)` 写出，唯一例外是溢出为
//! inf 的数字保留严格 JSON 文本（见 0006 差异表）。

use serde_json::Value;

use crate::error::py_float_repr;

/// `json.dumps(value, sort_keys=True)`；嵌套对象同样排序。
pub fn dumps(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value, true, true);
    out
}

/// `json.dumps(dict, sort_keys=True)`，避免为顶层对象按值克隆整个 `Map`（0051）。
pub(crate) fn dumps_map(map: &serde_json::Map<String, Value>) -> String {
    if map.is_empty() {
        return "{}".to_owned();
    }
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_by_key(|(key, _)| *key);
    dumps_object(entries.into_iter().map(|(k, v)| (k.as_str(), v)))
}

/// `json.dumps(value)`：`ensure_ascii=True`，保留键序。
pub fn dumps_unsorted(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value, true, false);
    out
}

/// `json.dumps(dict)`，顶层 key 按给定顺序输出，嵌套对象排序（例如动态字段输出）。
pub fn dumps_object<'a>(entries: impl IntoIterator<Item = (&'a str, &'a Value)>) -> String {
    let mut out = String::from("{");
    for (i, (key, value)) in entries.into_iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write_str(&mut out, key, true);
        out.push_str(": ");
        write_value(&mut out, value, true, true);
    }
    out.push('}');
    out
}

/// 同 [`dumps_object`]，但名为 `float.0` 的 key 写成浮点 `float.1`（Python `json.dumps` 的浮点：
/// 有限值是 `repr`，非有限值是 `NaN` / `Infinity` / `-Infinity`）。
pub fn dumps_object_with_float<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a Value)>,
    float: (&str, f64),
) -> String {
    let mut out = String::from("{");
    for (i, (key, value)) in entries.into_iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write_str(&mut out, key, true);
        out.push_str(": ");
        if key == float.0 {
            write_float(&mut out, float.1);
        } else {
            write_value(&mut out, value, true, true);
        }
    }
    out.push('}');
    out
}

fn write_float(out: &mut String, value: f64) {
    if value.is_nan() {
        out.push_str("NaN");
    } else if value.is_infinite() {
        out.push_str(if value > 0.0 { "Infinity" } else { "-Infinity" });
    } else {
        out.push_str(&py_float_repr(value));
    }
}

/// JSON 字段落盘：`json.dumps(value, ensure_ascii=False)`，保留输入对象的键序。
pub fn dumps_unicode(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value, false, false);
    out
}

/// 共享 JSON 文件：`json.dump(value, f, indent=2, sort_keys=True, ensure_ascii=False)`。
/// 3.x 的 schema、manifest、snapshot 与别名文件都这样写出，读回时却保留文件中的键序，
/// 因此键序本身是互通的可观察状态。
/// 溢出为 inf 的数字保留严格 JSON 文本（如 `1e+999`）而不写 `Infinity`，见 0006 差异表。
pub fn dump_file(value: &Value) -> String {
    let mut out = String::new();
    write_indented(&mut out, value, 0);
    out
}

/// 数字文本含浮点形式标记时才进入 f64；宽整数不受浮点范围限制。
pub(crate) fn json_float_text(raw: &str) -> Option<f64> {
    raw.contains(['.', 'e', 'E'])
        .then(|| raw.parse::<f64>().ok())
        .flatten()
}

/// Python 的 `bool(value)`。数字按文本判断：`as_f64` 把宽整数和溢出的浮点数变成 inf 或丢失，
/// `1e-999` 下溢为 0 是假值，`1e999` 是 inf，是真值。
/// `json.loads` 解出的值在 Python 中的类型名（`type(x).__name__`）。
pub(crate) fn python_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

pub fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            let raw = n.to_string();
            match json_float_text(&raw) {
                Some(float) => float != 0.0,
                None => raw.trim_start_matches('-').bytes().any(|b| b != b'0'),
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(entries) => !entries.is_empty(),
    }
}

fn write_value(out: &mut String, value: &Value, ensure_ascii: bool, sort_keys: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let raw = n.to_string();
            if let Some(value) = json_float_text(&raw) {
                write_float(out, value);
            } else if raw == "-0" {
                out.push('0');
            } else {
                out.push_str(&raw);
            }
        }
        Value::String(s) => write_str(out, s, ensure_ascii),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value(out, item, ensure_ascii, sort_keys);
            }
            out.push(']');
        }
        Value::Object(obj) => {
            let mut entries: Vec<_> = obj.iter().collect();
            if sort_keys {
                entries.sort_by_key(|(key, _)| *key);
            }
            out.push('{');
            for (i, (key, value)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_str(out, key, ensure_ascii);
                out.push_str(": ");
                write_value(out, value, ensure_ascii, sort_keys);
            }
            out.push('}');
        }
    }
}

/// Python 带 `indent` 的编码：空容器写成 `[]` / `{}`，元素分隔符为 `,` 加换行。
fn write_indented(out: &mut String, value: &Value, level: usize) {
    let newline = |out: &mut String, level: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', level * 2));
    };
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, level + 1);
                write_indented(out, item, level + 1);
            }
            newline(out, level);
            out.push(']');
        }
        Value::Object(obj) if !obj.is_empty() => {
            let mut entries: Vec<_> = obj.iter().collect();
            entries.sort_by_key(|(key, _)| *key);
            out.push('{');
            for (i, (key, value)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, level + 1);
                write_str(out, key, false);
                out.push_str(": ");
                write_indented(out, value, level + 1);
            }
            newline(out, level);
            out.push('}');
        }
        // Python 把溢出的浮点写成非标准 JSON 的 `Infinity`，严格 JSON 读取（本实现及 0.3.0rc3）
        // 打不开这样的共享文件；保留已规范化的数字文本（如 `1e+999`），3.x 的 json.load 同样读成 inf。
        Value::Number(n) if json_float_text(&n.to_string()).is_some_and(f64::is_infinite) => {
            out.push_str(&n.to_string());
        }
        _ => write_value(out, value, false, true),
    }
}

/// Python `json` 的 `py_encode_basestring_ascii`。
fn write_str(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ if !ensure_ascii && c >= ' ' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn computed_float_key_uses_python_float_text() {
        // 期望值取自 Python 3.12 的 `json.dumps({"a": 1, "_decay_score": x})`。
        let a = json!(1);
        let placeholder = Value::Null;
        let entries = || [("a", &a), ("_decay_score", &placeholder)];
        for (x, text) in [
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
            (0.5, "0.5"),
            (1e-300, "1e-300"),
            (1.0, "1.0"),
        ] {
            assert_eq!(
                dumps_object_with_float(entries(), ("_decay_score", x)),
                format!("{{\"a\": 1, \"_decay_score\": {text}}}")
            );
        }
    }

    #[test]
    fn matches_python_json_dumps() {
        // 期望值取自 Python 3.12 的 json.dumps。
        assert_eq!(
            dumps(&json!({"b": 1, "a": [1.5, true, null, "x"]})),
            r#"{"a": [1.5, true, null, "x"], "b": 1}"#
        );
        assert_eq!(dumps(&json!(1e-5)), "1e-05");
        assert_eq!(dumps(&json!(1.0)), "1.0");
        assert_eq!(dumps(&json!(u64::MAX)), "18446744073709551615");
        assert_eq!(
            dumps(&json!("\u{4e2d}\u{1f600}\"\\\n\u{7}\u{7f}")),
            "\"\x5cu4e2d\x5cud83d\x5cude00\x5c\"\x5c\x5c\x5cn\x5cu0007\x5cu007f\""
        );
        assert_eq!(dumps(&json!({})), "{}");
        // arbitrary_precision 接受标准 JSON 的大指数，兼容输出分支仍然可达。
        let overflow: Value = crate::json_text::value_str("[1e999,-1e999]").unwrap();
        assert_eq!(dumps_unicode(&overflow), "[Infinity, -Infinity]");
        let (a, z) = (json!(1), json!("s"));
        assert_eq!(
            dumps_object([("z", &z), ("a", &a)]),
            r#"{"z": "s", "a": 1}"#
        );
        let wide: Value = crate::json_text::value_str(
            r#"{"z": 184467440737095516160, "a": {"b": 1E2, "a": -0}}"#,
        )
        .unwrap();
        assert_eq!(
            dumps(&wide),
            r#"{"a": {"a": 0, "b": 100.0}, "z": 184467440737095516160}"#
        );
        assert_eq!(
            dumps_unicode(&wide),
            r#"{"z": 184467440737095516160, "a": {"b": 100.0, "a": 0}}"#
        );
        assert_eq!(
            dumps_unicode(&json!({"name":"中文😀"})),
            r#"{"name": "中文😀"}"#
        );
    }

    #[test]
    fn dump_file_matches_python_json_dump_indent_sorted() {
        // 期望值取自 Python 3.12：json.dumps(json.loads(raw), indent=2, sort_keys=True,
        // ensure_ascii=False)；与 json.dump 写出的文件字节相同，末尾没有换行。
        let raw = r#"{"z":{"b":[1E2,-0,1e-5,1.10,1e16,184467440737095516160,true,null,[],{}],"a":"中文😀\u0007\"\\\n"},"A":[[1,{"y":[],"x":{}}]],"é":"","_":{}}"#;
        let value: Value = crate::json_text::value_str(raw).unwrap();
        let expected = r#"{
  "A": [
    [
      1,
      {
        "x": {},
        "y": []
      }
    ]
  ],
  "_": {},
  "z": {
    "a": "中文😀\u0007\"\\\n",
    "b": [
      100.0,
      0,
      1e-05,
      1.1,
      1e+16,
      184467440737095516160,
      true,
      null,
      [],
      {}
    ]
  },
  "é": ""
}"#;
        assert_eq!(dump_file(&value), expected);
        // 唯一与 Python 字节不同之处：溢出的数保留严格 JSON 文本，读回仍是同一个值。
        let overflow: Value =
            crate::json_text::value_str(r#"{"b": -1E999, "a": [1e999]}"#).unwrap();
        let written = dump_file(&overflow);
        assert_eq!(
            written,
            "{\n  \"a\": [\n    1e+999\n  ],\n  \"b\": -1e+999\n}"
        );
        assert_eq!(crate::json_text::value_str(&written).unwrap(), overflow);
        assert_eq!(dump_file(&json!({})), "{}");
        assert_eq!(dump_file(&json!([])), "[]");
        assert_eq!(dump_file(&json!("x")), r#""x""#);
    }
}
