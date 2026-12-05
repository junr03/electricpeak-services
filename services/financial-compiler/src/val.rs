//! Small helpers for reading loosely-typed Plaid JSON. Every field is treated as
//! nullable: Plaid documents widespread per-institution nullability.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde_json::Value;
use std::str::FromStr;

pub fn f<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.get(k).filter(|x| !x.is_null())
}

pub fn s(v: &Value, k: &str) -> Option<String> {
    f(v, k).and_then(|x| x.as_str()).map(String::from)
}

pub fn b(v: &Value, k: &str) -> Option<bool> {
    f(v, k).and_then(|x| x.as_bool())
}

pub fn dec(v: &Value, k: &str) -> Option<Decimal> {
    match f(v, k)? {
        Value::Number(n) => {
            let t = n.to_string();
            Decimal::from_str(&t)
                .or_else(|_| Decimal::from_scientific(&t))
                .ok()
        }
        _ => None,
    }
}

pub fn date(v: &Value, k: &str) -> Option<NaiveDate> {
    s(v, k).and_then(|d| NaiveDate::parse_from_str(&d[..d.len().min(10)], "%Y-%m-%d").ok())
}

/// ISO currency, falling back to the unofficial one (crypto etc.).
pub fn currency(v: &Value) -> Option<String> {
    s(v, "iso_currency_code").or_else(|| s(v, "unofficial_currency_code"))
}

pub fn arr<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k)
        .and_then(|x| x.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}
