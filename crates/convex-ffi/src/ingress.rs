//! Limits for the existing host ABI. No pricing mathematics lives here.

use serde_json::Value;

pub use convex_core::contracts::json::MAX_INPUT_BYTES;
const MAX_ITEMS: usize = 4_096;

/// A request refused at ingress, and the field refused, as a dotted path.
pub struct IngressError {
    pub message: String,
    pub field: Option<String>,
}

impl IngressError {
    /// The field at `path` refused, with `message`; the request as a whole if `path` is empty.
    fn at(path: &str, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            field: (!path.is_empty()).then(|| path.to_owned()),
        }
    }
}

/// Parse without duplicate-field collapse, with allocation and recursion bounds.
pub fn parse(input: &str) -> Result<Value, IngressError> {
    let value = convex_core::contracts::json::parse(input)
        .map_err(|message| IngressError::at("", message))?;
    validate_fields(&value, "")?;
    Ok(value)
}

fn validate_fields(value: &Value, path: &str) -> Result<(), IngressError> {
    match value {
        Value::Object(fields) => {
            if let (Some(issue), Some(maturity)) = (
                fields.get("issue").and_then(Value::as_str),
                fields.get("maturity").and_then(Value::as_str),
            ) {
                let issue = convex_core::Date::parse(issue)
                    .map_err(|_| refused(path, "issue", "invalid issue"))?;
                let maturity = convex_core::Date::parse(maturity)
                    .map_err(|_| refused(path, "maturity", "invalid maturity"))?;
                if issue >= maturity || issue.days_between(&maturity) > 150 * 366 {
                    return Err(refused(
                        path,
                        "maturity",
                        "instrument date span limit exceeded",
                    ));
                }
            }
            for (key, value) in fields {
                check_field(fields, key, value).map_err(|message| refused(path, key, message))?;
                validate_fields(value, &field_path(path, key))?;
            }
        }
        Value::Array(values) => {
            for value in values {
                validate_fields(value, path)?;
            }
        }
        Value::Number(number)
            if number
                .as_f64()
                .is_none_or(|n| !n.is_finite() || n.abs() > 1e18) =>
        {
            return Err(IngressError::at(
                path,
                "JSON numerical magnitude limit exceeded",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// `key` within the field at `path`, as a dotted path.
fn field_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

/// `key` within the field at `path` refused, with `message`.
fn refused(path: &str, key: &str, message: impl Into<String>) -> IngressError {
    IngressError::at(&field_path(path, key), message)
}

/// The limits on the field `key` of the object `fields`.
fn check_field(
    fields: &serde_json::Map<String, Value>,
    key: &str,
    value: &Value,
) -> Result<(), String> {
    let limit = match key {
        "instruments" => 128,
        "key_rate_tenors" | "scenarios" | "proposals" => 64,
        "benchmarks" => 128,
        "basket_overrides" => 32,
        _ => MAX_ITEMS,
    };
    if value.as_array().is_some_and(|v| v.len() > limit) {
        return Err(format!("{key} item limit exceeded"));
    }
    if matches!(
        key,
        "issue" | "maturity" | "settlement" | "ref_date" | "date" | "end_date" | "call_date"
    ) {
        if let Some(text) = value.as_str() {
            let date = convex_core::Date::parse(text).map_err(|_| "invalid date".to_owned())?;
            if !(1..=9999).contains(&date.year()) {
                return Err("date year limit exceeded".into());
            }
        }
    }
    if matches!(key, "tenor" | "tenor_end" | "pivot_tenor") {
        let is_government_tenor = key == "tenor"
            && fields.contains_key("yield_rate")
            && fields.contains_key("sovereign")
            && fields.contains_key("maturity");
        if is_government_tenor {
            let tenor: convex_bonds::types::Tenor =
                serde_json::from_value(value.clone()).map_err(|_| "invalid government tenor")?;
            if tenor.months() > 1800 {
                return Err("government tenor exceeds 150 years".into());
            }
        } else {
            check_number(value, 0.0, 150.0, key)?;
        }
    }
    if matches!(key, "rate" | "coupon_rate") {
        check_number(value, -10.0, 10.0, key)?;
    }
    if key == "volatility" {
        check_number(value, 0.0, 10.0, key)?;
    }
    if matches!(key, "tenors" | "key_rate_tenors") {
        if let Some(values) = value.as_array() {
            for value in values {
                check_number(value, 0.0, 150.0, key)?;
            }
        }
    }
    if matches!(key, "face_value" | "notional_face") {
        check_number(value, -1e18, 1e18, key)?;
    }
    Ok(())
}

fn check_number(value: &Value, minimum: f64, maximum: f64, key: &str) -> Result<(), String> {
    if value.is_null() {
        return Ok(());
    }
    // Some existing exact-decimal DTOs also accept strings. This is a bound
    // check only; pass the original input to serde so its economic digits survive.
    let number = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse::<f64>().ok()))
        .ok_or_else(|| format!("invalid {key}"))?;
    if !number.is_finite() || number < minimum || number > maximum {
        return Err(format!("{key} numerical limit exceeded"));
    }
    Ok(())
}
