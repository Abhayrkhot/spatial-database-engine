//! Property filters: a small, explicit query language over a feature's top-level properties.
//!
//! ```json
//! {"kind": "park", "height": {"$gte": 10, "$lt": 50}, "tag": {"$in": ["a", "b"]}, "name": {"$exists": true}}
//! ```
//!
//! A bare value means equality. Operators: `$eq`, `$ne`, `$gt`, `$gte`, `$lt`, `$lte`, `$in`,
//! `$nin`, `$exists`. Several conditions on one key, and several keys, are combined with AND.
//! Numbers compare numerically (`1` equals `1.0`), strings lexicographically; ordering
//! operators never match values of different types.
//!
//! Evaluation does not materialise the properties object: a streaming visitor walks the stored
//! JSON text and deserialises only the values of the keys the filter mentions.

use std::cmp::Ordering;
use std::fmt;

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid filter: {0}")]
pub struct FilterError(pub String);

#[derive(Debug, Clone, PartialEq)]
enum Cond {
    Eq(Value),
    Ne(Value),
    Cmp(Ordering, bool, Value), // (direction, inclusive, operand)
    In(Vec<Value>),
    Nin(Vec<Value>),
    Exists(bool),
}

/// A compiled filter.
#[derive(Debug, Clone, PartialEq)]
pub struct Filter {
    /// Distinct keys in first-mention order; `conds[i]` applies to `keys[i]`.
    keys: Vec<String>,
    conds: Vec<Vec<Cond>>,
}

impl Filter {
    /// Compiles a filter from its JSON form (an object).
    pub fn parse(v: &Value) -> Result<Self, FilterError> {
        let obj = v.as_object().ok_or_else(|| FilterError("a filter must be a JSON object".into()))?;
        if obj.len() > 64 {
            return Err(FilterError("at most 64 keys per filter".into()));
        }
        let mut keys = Vec::with_capacity(obj.len());
        let mut conds = Vec::with_capacity(obj.len());
        for (k, v) in obj {
            keys.push(k.clone());
            conds.push(compile(k, v)?);
        }
        Ok(Filter { keys, conds })
    }

    /// Evaluates the filter against a properties object (`None` = null properties).
    pub fn matches(&self, properties: Option<&str>) -> bool {
        let values = match properties {
            Some(text) => match extract(text, &self.keys) {
                Ok(v) => v,
                Err(_) => return false,
            },
            None => vec![None; self.keys.len()],
        };
        self.conds.iter().zip(&values).all(|(cs, v)| cs.iter().all(|c| eval(c, v.as_ref())))
    }
}

fn compile(key: &str, v: &Value) -> Result<Vec<Cond>, FilterError> {
    let Some(ops) = v.as_object().filter(|o| o.keys().next().is_some_and(|k| k.starts_with('$'))) else {
        return Ok(vec![Cond::Eq(v.clone())]);
    };
    let list = |op: &str, v: &Value| -> Result<Vec<Value>, FilterError> {
        v.as_array().cloned().ok_or_else(|| FilterError(format!("{key}: {op} takes an array")))
    };
    let mut out = Vec::with_capacity(ops.len());
    for (op, operand) in ops {
        out.push(match op.as_str() {
            "$eq" => Cond::Eq(operand.clone()),
            "$ne" => Cond::Ne(operand.clone()),
            "$gt" => Cond::Cmp(Ordering::Greater, false, scalar(key, op, operand)?),
            "$gte" => Cond::Cmp(Ordering::Greater, true, scalar(key, op, operand)?),
            "$lt" => Cond::Cmp(Ordering::Less, false, scalar(key, op, operand)?),
            "$lte" => Cond::Cmp(Ordering::Less, true, scalar(key, op, operand)?),
            "$in" => Cond::In(list(op, operand)?),
            "$nin" => Cond::Nin(list(op, operand)?),
            "$exists" => Cond::Exists(
                operand.as_bool().ok_or_else(|| FilterError(format!("{key}: $exists takes true or false")))?,
            ),
            other => return Err(FilterError(format!("{key}: unknown operator {other}"))),
        });
    }
    Ok(out)
}

fn scalar(key: &str, op: &str, v: &Value) -> Result<Value, FilterError> {
    if v.is_number() || v.is_string() {
        Ok(v.clone())
    } else {
        Err(FilterError(format!("{key}: {op} takes a number or a string")))
    }
}

/// JSON equality with numeric comparison of numbers (`1 == 1.0`).
fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(i), Some(j)) => i == j,
            _ => x.as_f64() == y.as_f64(),
        },
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_eq(p, q)),
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| json_eq(v, w)))
        }
        _ => a == b,
    }
}

fn json_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64()?.partial_cmp(&y.as_f64()?),
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

fn eval(c: &Cond, v: Option<&Value>) -> bool {
    match c {
        Cond::Exists(want) => v.is_some() == *want,
        Cond::Eq(x) => v.is_some_and(|v| json_eq(v, x)),
        Cond::Ne(x) => !v.is_some_and(|v| json_eq(v, x)),
        Cond::In(xs) => v.is_some_and(|v| xs.iter().any(|x| json_eq(v, x))),
        Cond::Nin(xs) => !v.is_some_and(|v| xs.iter().any(|x| json_eq(v, x))),
        Cond::Cmp(dir, inclusive, x) => {
            v.and_then(|v| json_cmp(v, x)).is_some_and(|o| o == *dir || (*inclusive && o == Ordering::Equal))
        }
    }
}

/// Deserialises only the members of the JSON object `text` named in `keys`.
fn extract(text: &str, keys: &[String]) -> Result<Vec<Option<Value>>, serde_json::Error> {
    struct Seed<'k>(&'k [String]);
    impl<'de> DeserializeSeed<'de> for Seed<'_> {
        type Value = Vec<Option<Value>>;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_map(self)
        }
    }
    impl<'de> Visitor<'de> for Seed<'_> {
        type Value = Vec<Option<Value>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = vec![None; self.0.len()];
            while let Some(k) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                match self.0.iter().position(|want| *want == *k) {
                    Some(i) => out[i] = Some(map.next_value::<Value>()?),
                    None => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(out)
        }
    }
    let mut de = serde_json::Deserializer::from_str(text);
    let out = Seed(keys).deserialize(&mut de)?;
    de.end()?;
    Ok(out)
}

impl<'de> de::Deserialize<'de> for Filter {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        Filter::parse(&v).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn f(v: Value) -> Filter {
        Filter::parse(&v).unwrap()
    }

    const P: &str = r#"{"kind":"park","height":12.5,"floors":3,"name":"Elm \"St\"","tags":["a","b"],"nested":{"x":1}}"#;

    #[test]
    fn equality_and_numbers() {
        assert!(f(json!({"kind": "park"})).matches(Some(P)));
        assert!(!f(json!({"kind": "lake"})).matches(Some(P)));
        assert!(f(json!({"floors": 3.0})).matches(Some(P)));
        assert!(f(json!({"name": "Elm \"St\""})).matches(Some(P)));
        assert!(f(json!({"tags": ["a", "b"]})).matches(Some(P)));
        assert!(f(json!({"nested": {"x": 1.0}})).matches(Some(P)));
        assert!(!f(json!({"missing": 1})).matches(Some(P)));
        assert!(!f(json!({"kind": "park"})).matches(None));
    }

    #[test]
    fn operators() {
        assert!(f(json!({"height": {"$gt": 10, "$lte": 12.5}})).matches(Some(P)));
        assert!(!f(json!({"height": {"$gt": 12.5}})).matches(Some(P)));
        assert!(f(json!({"kind": {"$in": ["lake", "park"]}})).matches(Some(P)));
        assert!(f(json!({"kind": {"$nin": ["lake"]}})).matches(Some(P)));
        assert!(f(json!({"kind": {"$ne": "lake"}})).matches(Some(P)));
        assert!(f(json!({"missing": {"$ne": "x"}})).matches(Some(P)));
        assert!(f(json!({"name": {"$exists": true}, "missing": {"$exists": false}})).matches(Some(P)));
        assert!(f(json!({"kind": {"$gte": "park"}})).matches(Some(P)));
        // Ordering across types never matches.
        assert!(!f(json!({"kind": {"$gt": 1}})).matches(Some(P)));
    }

    #[test]
    fn rejects_bad_filters() {
        for bad in [json!([1]), json!({"a": {"$gt": [1]}}), json!({"a": {"$in": 1}}), json!({"a": {"$wat": 1}})] {
            assert!(Filter::parse(&bad).is_err(), "{bad}");
        }
    }
}
