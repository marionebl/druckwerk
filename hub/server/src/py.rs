//! JSON as the earlier Python server wrote and judged it, so clients and stored files see no difference.
use serde_json::Value;
use serde_json::ser::{Formatter, PrettyFormatter, Serializer};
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
            if (c as u32) < 0x7f {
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

struct Indented(PrettyFormatter<'static>);

impl Formatter for Indented {
    fn begin_array<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_array(w)
    }

    fn end_array<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array(w)
    }

    fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.0.begin_array_value(w, first)
    }

    fn end_array_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array_value(w)
    }

    fn begin_object<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object(w)
    }

    fn end_object<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object(w)
    }

    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.0.begin_object_key(w, first)
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object_value(w)
    }

    fn end_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object_value(w)
    }

    fn write_string_fragment<W: ?Sized + Write>(&mut self, w: &mut W, fragment: &str) -> io::Result<()> {
        Spaced.write_string_fragment(w, fragment)
    }
}

/// One space of indent, non-ASCII escaped: the format of the files in the data dir.
pub fn pretty(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    let format = Indented(PrettyFormatter::with_indent(b" "));
    serde::Serialize::serialize(value, &mut Serializer::with_formatter(&mut out, format)).expect("a Value always serializes");
    out
}

/// Rounded to two decimals, as Python's `round(v, 2)`.
pub fn round2(value: f64) -> f64 {
    format!("{value:.2}").parse().unwrap_or(value)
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

/// Python's `int(v)`: whole numbers, cut floats and digit strings. A bool is not a number here.
pub fn int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Python's `float(v)`, without the values that JSON cannot hold.
pub fn num(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(f64::from(*b)),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok().filter(|f: &f64| f.is_finite()),
        _ => None,
    }
}

/// `str(v or default)`.
pub fn str_or(value: &Value, default: &str) -> String {
    if truthy(Some(value)) { text(value) } else { default.into() }
}

/// C's `%g`: six significant digits, no trailing zeros.
pub fn g(value: f64) -> String {
    let scientific = format!("{value:.5e}");
    let (digits, exponent) = scientific.split_once('e').expect("the e format has an exponent");
    let exponent: i32 = exponent.parse().expect("the exponent is a number");
    let cut = |s: &str| if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s.to_string() };
    if (-4..6).contains(&exponent) {
        cut(&format!("{value:.*}", (5 - exponent) as usize))
    } else {
        format!("{}e{}{:02}", cut(digits), if exponent < 0 { '-' } else { '+' }, exponent.abs())
    }
}

/// A value inside an error text, as Python's `repr` for the simple types.
pub fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::String(s) => format!("'{s}'"),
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
    fn g_looks_like_c() {
        let all = [0.4, 0.0, 1.0, 100000.0, 1234567.0, 0.00001, 0.25, -2.5];
        assert_eq!(all.map(g), ["0.4", "0", "1", "100000", "1.23457e+06", "1e-05", "0.25", "-2.5"]);
    }

    #[test]
    fn first_skips_empty_values() {
        let v = json!({"title": "", "designTitle": "Vase"});
        assert_eq!(first(&v, &["title", "designTitle"], json!("")), json!("Vase"));
        assert_eq!(first(&v, &["title"], json!("none")), json!("none"));
    }
}
