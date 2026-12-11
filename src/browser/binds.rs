//! Bind values from JavaScript for prepared queries and typed transactions.
//!
//! A binding is a plain value or a typed form `{ type, value }`:
//!
//! | JavaScript | Bind value |
//! |---|---|
//! | `true` / `false` | `Val(Boolean)` |
//! | a `number` that `Number.isInteger` accepts, a `bigint` | `Val(Integer)` |
//! | any other `number` | `Val(Float)` |
//! | a `string` | `Val(String)` |
//! | `null` | `Val(Null)` |
//! | `{ type: 'string' \| 'integer' \| 'float' \| 'boolean' \| 'ref' \| 'keyword' \| 'null', value }` | `Val` of that type |
//! | `{ type: 'entity', value: uuid }` | `Entity` |
//! | `{ type: 'txCount', value }` | `TxCount` (an integer `>= 0`) |
//! | `{ type: 'timestamp', value }` | `Timestamp` (Unix ms) |
//! | `{ type: 'anyValidTime' }` | `AnyValidTime` |
//! | `{ type: 'set', value: [..] }`, a JS `Set` | `Val(Set)` (#316) |
//!
//! `null` and `anyValidTime` take no `value`. A set's elements are plain
//! values or typed value forms (`string` … `keyword`); duplicates are dropped.
//!
//! Any other JavaScript value is a `TypeError`. A typed form whose value does
//! not fit its type (a bad UUID, a negative tx count, an integer outside
//! `i64`, a set element in an `entity`, `txCount`, `timestamp` or
//! `anyValidTime` form) is `API-017`; a set element that is a set is
//! `API-021`. A plain array is not a set, neither as a binding nor as an
//! element (`TypeError`).

use crate::MinigrafError;
use crate::graph::types::{Value, ValueSet};
use crate::query::datalog::prepared::BindValue;
use js_sys::{Array, Number, Object, Reflect};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

/// The bindings object `bindings` as `(slot name, bind value)` pairs.
/// `undefined` and `null` mean no bindings.
pub(super) fn read_bindings(bindings: &JsValue) -> Result<Vec<(String, BindValue)>, JsValue> {
    if bindings.is_undefined() || bindings.is_null() {
        return Ok(Vec::new());
    }
    let Some(object) = bindings
        .dyn_ref::<Object>()
        .filter(|_| !Array::is_array(bindings))
    else {
        return Err(type_error(
            "bindings must be an object of slot name to bind value",
        ));
    };
    Object::entries_typed(object)?
        .iter()
        .map(|entry| {
            let pair: Array = entry.unchecked_into();
            let name = pair.get(0).as_string().unwrap_or_default();
            let value = read_bind_value(&format!("slot ${name}"), &pair.get(1))?;
            Ok((name, value))
        })
        .collect()
}

/// The value `v`, in a bind value's plain or typed form; `what` names it in
/// errors. Used for a user function's result (#180).
pub(super) fn read_value(what: &str, v: &JsValue) -> Result<Value, JsValue> {
    match read_bind_value(what, v)? {
        BindValue::Val(value) => Ok(value),
        _ => Err(invalid(&format!("{what} is not a value"))),
    }
}

/// The bind value `v`; `what` names it in errors (`slot $name`).
fn read_bind_value(what: &str, v: &JsValue) -> Result<BindValue, JsValue> {
    if let Some(b) = v.as_bool() {
        return Ok(BindValue::Val(Value::Boolean(b)));
    }
    if v.is_null() {
        return Ok(BindValue::Val(Value::Null));
    }
    if let Some(s) = v.as_string() {
        return Ok(BindValue::Val(Value::String(s)));
    }
    if v.is_bigint() || v.as_f64().is_some() {
        return Ok(BindValue::Val(number(what, v)?));
    }
    if let Some(set) = v.dyn_ref::<js_sys::Set>() {
        let mut elements = Vec::new();
        set.for_each(&mut |e, _, _| elements.push(e));
        return value_set(what, what, elements);
    }
    if v.is_object()
        && !Array::is_array(v)
        && let Some(kind) = Reflect::get(v, &JsValue::from_str("type"))?.as_string()
        && let Some(bind) = read_typed(what, &kind, v)?
    {
        return Ok(bind);
    }
    Err(type_error(&format!(
        "{what}: a bind value is a boolean, number, bigint, string, null, Set or {{type, value}} object"
    )))
}

/// A typed form, or `None` if `kind` names no type.
fn read_typed(what: &str, kind: &str, v: &JsValue) -> Result<Option<BindValue>, JsValue> {
    let value = Reflect::get(v, &JsValue::from_str("value"))?;
    let label = what;
    let what = || format!("{label} of type {kind:?}");
    let string = || value.as_string().ok_or_else(|| mismatch(&what()));
    Ok(Some(match kind {
        "string" => BindValue::Val(Value::String(string()?)),
        "keyword" => BindValue::Val(Value::Keyword(string()?)),
        "boolean" => BindValue::Val(Value::Boolean(
            value.as_bool().ok_or_else(|| mismatch(&what()))?,
        )),
        "integer" => BindValue::Val(Value::Integer(integer(&what(), &value)?)),
        "float" => BindValue::Val(Value::Float(
            value.as_f64().ok_or_else(|| mismatch(&what()))?,
        )),
        "null" if value.is_undefined() => BindValue::Val(Value::Null),
        "ref" => BindValue::Val(Value::Ref(uuid(&what(), &string()?)?)),
        "entity" => BindValue::Entity(uuid(&what(), &string()?)?),
        "txCount" => {
            let n = integer(&what(), &value)?;
            BindValue::TxCount(
                u64::try_from(n).map_err(|_| invalid(&format!("{} {n} is negative", what())))?,
            )
        }
        "timestamp" => BindValue::Timestamp(integer(&what(), &value)?),
        "anyValidTime" if value.is_undefined() => BindValue::AnyValidTime,
        "set" => match value.dyn_ref::<Array>() {
            Some(elements) => value_set(label, &what(), elements.iter().collect())?,
            None => return Err(mismatch(&what())),
        },
        // These two take no value.
        "null" | "anyValidTime" => return Err(mismatch(&what())),
        _ => return Ok(None),
    }))
}

/// The set of `elements`, each read as a bind value that must be a value.
/// Element `i` is named `{label}[i]` in errors.
fn value_set(label: &str, what: &str, elements: Vec<JsValue>) -> Result<BindValue, JsValue> {
    let values = elements
        .iter()
        .enumerate()
        .map(
            |(i, e)| match read_bind_value(&format!("{label}[{i}]"), e)? {
                BindValue::Val(v) => Ok(v),
                _ => Err(invalid(&format!("{what}: element {i} is not a value"))),
            },
        )
        .collect::<Result<Vec<_>, _>>()?;
    ValueSet::new(values)
        .map(|s| BindValue::Val(Value::Set(s)))
        .map_err(|e| JsValue::from_str(&e.to_string()))
}

/// A plain `number` or `bigint`: an integer when it is whole, else a float.
fn number(what: &str, v: &JsValue) -> Result<Value, JsValue> {
    if v.is_bigint() || Number::is_integer(v) {
        integer(what, v).map(Value::Integer)
    } else {
        Ok(Value::Float(v.as_f64().unwrap_or(f64::NAN)))
    }
}

/// A `bigint`, or a `number` that is a whole number, as an `i64`.
fn integer(what: &str, v: &JsValue) -> Result<i64, JsValue> {
    if v.is_bigint() {
        return i64::try_from(v.clone())
            .map_err(|_| invalid(&format!("{what}: {} is outside i64", big_text(v))));
    }
    // -2^63 is exact as an f64, and 2^63 is the first whole f64 past i64::MAX.
    const RANGE: std::ops::Range<f64> = (i64::MIN as f64)..-(i64::MIN as f64);
    match v.as_f64() {
        Some(f) if Number::is_integer(v) && RANGE.contains(&f) => {
            // Whole and in range, so the cast is exact.
            #[allow(clippy::cast_possible_truncation)]
            Ok(f as i64)
        }
        Some(f) if Number::is_integer(v) => Err(invalid(&format!("{what}: {f} is outside i64"))),
        _ => Err(mismatch(what)),
    }
}

fn big_text(v: &JsValue) -> String {
    js_sys::BigInt::from(v.clone())
        .to_string(10)
        .map(String::from)
        .unwrap_or_default()
}

fn uuid(what: &str, s: &str) -> Result<uuid::Uuid, JsValue> {
    uuid::Uuid::parse_str(s).map_err(|_| invalid(&format!("{what}: {s:?} is not a UUID")))
}

fn mismatch(what: &str) -> JsValue {
    invalid(&format!("{what}: the value does not match the type"))
}

/// `API-017`, as the native bindings report a bad argument.
fn invalid(msg: &str) -> JsValue {
    JsValue::from_str(&MinigrafError::invalid_argument(msg).to_string())
}

fn type_error(msg: &str) -> JsValue {
    js_sys::TypeError::new(msg).into()
}
