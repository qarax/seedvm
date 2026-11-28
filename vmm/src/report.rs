//! A run's result as one structure, written as a JSON document (`--result`)
//! and, flattened into `key=value` pairs with dotted keys, as the summary
//! line. Both come from the same value, so they always carry the same fields.

/// A JSON value; objects keep their keys in order.
pub enum Json {
    Null,
    Num(u64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(&'static str, Json)>),
}

impl Json {
    pub fn str(s: impl Into<String>) -> Json {
        Json::Str(s.into())
    }

    pub fn opt<T>(value: Option<T>, f: impl FnOnce(T) -> Json) -> Json {
        value.map_or(Json::Null, f)
    }

    /// The JSON text, on one line.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Num(n) => out.push_str(&n.to_string()),
            Json::Str(s) => {
                out.push('"');
                for c in s.chars() {
                    match c {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                        c => out.push(c),
                    }
                }
                out.push('"');
            }
            Json::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Json::Obj(fields) => {
                out.push('{');
                for (i, (key, value)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    Json::str(*key).write_json(out);
                    out.push(':');
                    value.write_json(out);
                }
                out.push('}');
            }
        }
    }

    /// The fields as `key=value` pairs, space-separated: nested objects give
    /// dotted keys, arrays comma-separated values, null "none". In values,
    /// spaces, commas, equals and percent signs and control characters are
    /// written %XX.
    pub fn flatten(&self) -> String {
        let mut pairs = Vec::new();
        self.walk("", &mut pairs);
        pairs.join(" ")
    }

    fn walk(&self, key: &str, pairs: &mut Vec<String>) {
        match self {
            Json::Obj(fields) => {
                for (k, v) in fields {
                    v.walk(&if key.is_empty() { k.to_string() } else { format!("{key}.{k}") }, pairs);
                }
            }
            value => pairs.push(format!("{key}={}", value.flat_value())),
        }
    }

    fn flat_value(&self) -> String {
        match self {
            Json::Null => "none".to_string(),
            Json::Num(n) => n.to_string(),
            Json::Str(s) => s
                .bytes()
                .map(|b| match b {
                    b' ' | b',' | b'=' | b'%' | 0..0x20 | 0x7f.. => format!("%{b:02X}"),
                    b => (b as char).to_string(),
                })
                .collect(),
            Json::Arr(items) => items.iter().map(Json::flat_value).collect::<Vec<_>>().join(","),
            Json::Obj(_) => unreachable!("an object inside an array"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Json {
        Json::Obj(vec![
            ("verdict", Json::str("failed")),
            ("status", Json::Obj(vec![("exited", Json::Num(3))])),
            ("command", Json::Arr(vec![Json::str("sh"), Json::str("-c"), Json::str("echo \"a b\"\n")])),
            ("memory", Json::Null),
        ])
    }

    #[test]
    fn writes_json() {
        assert_eq!(
            sample().to_json(),
            r#"{"verdict":"failed","status":{"exited":3},"command":["sh","-c","echo \"a b\"\n"],"memory":null}"#
        );
    }

    #[test]
    fn flattens_with_dotted_keys_and_escaped_values() {
        assert_eq!(sample().flatten(), "verdict=failed status.exited=3 command=sh,-c,echo%20\"a%20b\"%0A memory=none");
    }
}
