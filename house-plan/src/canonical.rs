//! The canonical JSON writer, byte for byte the browser editor's (`serialize` in plan-core.js):
//! the layout of `JSON.stringify(value, null, 2)` plus a trailing newline, non-ASCII as is,
//! known keys in the order of SCHEMA.md's examples, then the other keys sorted by UTF-16 code
//! unit (a vertex or edge map has no known keys, so it is sorted whole).
//!
//! Numbers: every number is rounded to 3 decimals as `Math.round(x * 1000) / 1000` and printed
//! as JavaScript's `String` prints it: `4`, not `4.0`; `4.2`; `4.125`; `-0` as `0`. Only
//! `underlays[].transform` keeps full precision (the shortest form that reads back as the same
//! f64, as JavaScript prints it).

use serde_json::{Map, Value};

use crate::Model;

pub fn to_canonical(model: &Model) -> String {
    let value = serde_json::to_value(model).expect("a model is plain JSON");
    write_canonical(&value)
}

/// Any JSON value laid out as a model document.
pub fn write_canonical(value: &Value) -> String {
    let mut out = String::new();
    write(&mut out, value, Ctx::Doc, "");
    out.push('\n');
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    Doc,
    Building,
    Section,
    Floor,
    Underlay,
    Transform,
    Room,
    Edges,
    Edge,
    Opening,
    History,
    Other,
}

impl Ctx {
    fn key_order(self) -> &'static [&'static str] {
        match self {
            Ctx::Doc => &[
                "schema", "building", "sections", "floors", "retired", "history",
            ],
            Ctx::Building => &["id", "name", "variant", "note"],
            Ctx::Section => &["id", "name"],
            Ctx::Floor => &[
                "id",
                "name",
                "level",
                "status",
                "note",
                "underlays",
                "vertices",
                "rooms",
                "edges",
                "openings",
            ],
            Ctx::Underlay => &["id", "image", "size", "transform", "opacity"],
            Ctx::Room => &[
                "id",
                "stack",
                "section",
                "number",
                "name",
                "kind",
                "outline",
                "private",
                "state",
                "confidence",
                "source",
                "note",
            ],
            Ctx::Edge => &["type", "confidence"],
            Ctx::Opening => &["id", "type", "at", "width", "into", "confidence", "note"],
            Ctx::History => &["at", "op", "floors", "args", "note"],
            Ctx::Transform | Ctx::Edges | Ctx::Other => &[],
        }
    }

    /// The context of a key's value; an array passes its context on to its items.
    fn child(self, key: &str) -> Ctx {
        match (self, key) {
            (Ctx::Doc, "building") => Ctx::Building,
            (Ctx::Doc, "sections") => Ctx::Section,
            (Ctx::Doc, "floors") => Ctx::Floor,
            (Ctx::Doc, "history") => Ctx::History,
            (Ctx::Floor, "underlays") => Ctx::Underlay,
            (Ctx::Floor, "rooms") => Ctx::Room,
            (Ctx::Floor, "edges") => Ctx::Edges,
            (Ctx::Floor, "openings") => Ctx::Opening,
            (Ctx::Underlay, "transform") => Ctx::Transform,
            (Ctx::Edges, _) => Ctx::Edge,
            _ => Ctx::Other,
        }
    }
}

fn write(out: &mut String, value: &Value, ctx: Ctx, indent: &str) {
    let inner = format!("{indent}  ");
    match value {
        Value::Array(items) if items.is_empty() => out.push_str("[]"),
        Value::Array(items) => {
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&inner);
                write(out, item, ctx, &inner);
            }
            out.push('\n');
            out.push_str(indent);
            out.push(']');
        }
        Value::Object(map) if map.is_empty() => out.push_str("{}"),
        Value::Object(map) => {
            out.push_str("{\n");
            for (i, key) in ordered_keys(map, ctx).into_iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&inner);
                out.push_str(&Value::String(key.clone()).to_string());
                out.push_str(": ");
                write(out, &map[key], ctx.child(key), &inner);
            }
            out.push('\n');
            out.push_str(indent);
            out.push('}');
        }
        Value::Number(n) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            out.push_str(&format_number(x, ctx != Ctx::Transform));
        }
        other => out.push_str(&other.to_string()),
    }
}

fn ordered_keys(map: &Map<String, Value>, ctx: Ctx) -> Vec<&String> {
    let known = ctx.key_order();
    let mut keys: Vec<&String> = known
        .iter()
        .filter_map(|k| map.get_key_value(*k))
        .map(|(k, _)| k)
        .collect();
    let mut rest: Vec<&String> = map
        .keys()
        .filter(|k| !known.contains(&k.as_str()))
        .collect();
    rest.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    keys.extend(rest);
    keys
}

/// A number as the editor writes it: rounded to 3 decimals unless `round` is false.
pub fn format_number(x: f64, round: bool) -> String {
    if !x.is_finite() {
        return "null".to_owned();
    }
    let x = if round {
        js_round(x * 1000.0) / 1000.0
    } else {
        x
    };
    if x == 0.0 {
        return "0".to_owned();
    }
    // JavaScript prints the same shortest digits, in exponent form outside 1e-7 < |x| < 1e21.
    let exp = format!("{x:e}");
    let (mantissa, e) = exp.split_once('e').expect("{:e} has an exponent");
    let e: i32 = e.parse().expect("{:e} has a numeric exponent");
    if (-6..21).contains(&e) {
        format!("{x}")
    } else {
        format!("{mantissa}e{}{}", if e < 0 { '-' } else { '+' }, e.abs())
    }
}

/// `Math.round`: the nearest integer, halves towards +∞.
fn js_round(x: f64) -> f64 {
    let floor = x.floor();
    if x - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_print_as_javascript_prints_them() {
        for (x, rounded) in [
            (4.0, "4"),
            (4.2, "4.2"),
            (4.200, "4.2"),
            (4.125, "4.125"),
            (4.12549, "4.125"),
            // Halves go towards +∞, as Math.round does.
            (2.0625, "2.063"),
            (-2.0625, "-2.062"),
            (-0.0004, "0"),
            (-2.5, "-2.5"),
            (1e21, "1e+21"),
            (123456.7891, "123456.789"),
        ] {
            assert_eq!(format_number(x, true), rounded, "{x}");
        }
        for (x, exact) in [
            (0.00423, "0.00423"),
            (1.0, "1"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e-7, "1e-7"),
            (1.5e-7, "1.5e-7"),
            (0.000001, "0.000001"),
            (-0.0, "0"),
        ] {
            assert_eq!(format_number(x, false), exact, "{x}");
        }
    }

    #[test]
    fn layout_and_key_order() {
        let value: Value = serde_json::from_str(
            r#"{"history": [], "zz": {"b": 1, "B": 2, "a": [ ]}, "schema": "s",
                "floors": [{"edges": {"v10|v9": {"confidence": "unknown", "type": "open"}},
                            "id": "1", "vertices": {"v10": [1, 2], "v9": [0, 0]}}]}"#,
        )
        .unwrap();
        let expected = r#"{
  "schema": "s",
  "floors": [
    {
      "id": "1",
      "vertices": {
        "v10": [
          1,
          2
        ],
        "v9": [
          0,
          0
        ]
      },
      "edges": {
        "v10|v9": {
          "type": "open",
          "confidence": "unknown"
        }
      }
    }
  ],
  "history": [],
  "zz": {
    "B": 2,
    "a": [],
    "b": 1
  }
}
"#;
        assert_eq!(write_canonical(&value), expected);
    }
}
