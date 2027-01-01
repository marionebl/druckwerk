//! JSON as the earlier Python server wrote and judged it, so clients and stored files see no difference.
use serde_json::Value;
use serde_json::ser::{Formatter, Serializer};
use std::io::{self, Write};

struct Spaced;

impl Formatter for Spaced {
    fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }

    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }

    fn write_string_fragment<W: ?Sized + Write>(&mut self, w: &mut W, fragment: &str) -> io::Result<()> {
        let mut units = [0u16; 2];
        for c in fragment.chars() {
            if c.is_ascii() {
                w.write_all(&[c as u8])?;
            } else {
                for unit in c.encode_utf16(&mut units) {
                    write!(w, "\\u{unit:04x}")?;
                }
            }
        }
        Ok(())
    }
}

/// `{"a": 1, "b": [2, 3]}`, non-ASCII escaped.
pub fn dumps(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    serde::Serialize::serialize(value, &mut Serializer::with_formatter(&mut out, Spaced)).expect("a Value always serializes");
    out
}

/// Missing, null, false, 0, "" and empty containers are false.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// The first true value of the keys, else `default`.
pub fn first(object: &Value, keys: &[&str], default: Value) -> Value {
    keys.iter().filter_map(|k| object.get(k)).find(|v| truthy(Some(v))).cloned().unwrap_or(default)
}

/// A string without quotes, everything else as JSON.
pub fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The value when it is a number, else null.
pub fn number(value: Option<&Value>) -> Value {
    value.filter(|v| v.is_number()).cloned().unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dumps_looks_like_python() {
        let v = json!({"b": [1, 2.0, null], "a": {"ü": "x\n\"😀"}, "e": {}, "l": []});
        assert_eq!(
            String::from_utf8(dumps(&v)).unwrap(),
            r#"{"b": [1, 2.0, null], "a": {"\u00fc": "x\n\"\ud83d\ude00"}, "e": {}, "l": []}"#
        );
    }

    #[test]
    fn first_skips_empty_values() {
        let v = json!({"title": "", "designTitle": "Vase"});
        assert_eq!(first(&v, &["title", "designTitle"], json!("")), json!("Vase"));
        assert_eq!(first(&v, &["title"], json!("none")), json!("none"));
    }
}
