//! SQL values ⇄ JSON values.
//!
//! JS sees every argument through JSON: numbers, booleans, strings, objects and arrays. Types JSON has a natural form
//! for (bool, integers, floats, numeric, json / jsonb, arrays, composites) map to it; everything else is passed as its
//! text form. On the way back, a value is turned into its text form and handed to the type's input function, so every
//! type with an input function can be returned.

use std::ffi::{CStr, CString};

use pgrx::pg_sys::{self, Datum, Oid};
use pgrx::{FromDatum, IntoDatum};
use serde_json::{Number, Value};

/// The JSON form of a SQL value of type `typ`.
///
/// # Safety
/// `d` must be a valid datum of type `typ` (ignored when `isnull`).
pub(crate) unsafe fn datum_to_json(d: Datum, isnull: bool, typ: Oid) -> Value {
    if isnull {
        return Value::Null;
    }
    unsafe {
        match typ {
            pg_sys::BOOLOID => Value::Bool(bool::from_datum(d, false).unwrap_or_default()),
            pg_sys::INT2OID => Value::from(i16::from_datum(d, false).unwrap_or_default()),
            pg_sys::INT4OID => Value::from(i32::from_datum(d, false).unwrap_or_default()),
            pg_sys::INT8OID => Value::from(i64::from_datum(d, false).unwrap_or_default()),
            pg_sys::FLOAT4OID => float(f64::from(f32::from_datum(d, false).unwrap_or_default())),
            pg_sys::FLOAT8OID => float(f64::from_datum(d, false).unwrap_or_default()),
            pg_sys::NUMERICOID => {
                let text = output(d, typ);
                text.parse::<f64>().ok().and_then(Number::from_f64).map_or(Value::String(text), Value::Number)
            }
            pg_sys::JSONOID | pg_sys::JSONBOID => serde_json::from_str(&output(d, typ)).unwrap_or(Value::Null),
            _ if pg_sys::get_element_type(typ) != pg_sys::InvalidOid => {
                pgrx::direct_function_call::<pgrx::Json>(pg_sys::array_to_json, &[Some(d)]).map_or(Value::Null, |j| j.0)
            }
            _ if pg_sys::type_is_rowtype(typ) => {
                pgrx::direct_function_call::<pgrx::Json>(pg_sys::row_to_json, &[Some(d)]).map_or(Value::Null, |j| j.0)
            }
            _ => Value::String(output(d, typ)),
        }
    }
}

/// A SQL value of type `typ` made from `v`: `None` is SQL NULL.
///
/// Raises a Postgres ERROR when the type's input function refuses the text.
///
/// # Safety
/// Must run inside a transaction, in the memory context the datum should live in.
pub(crate) unsafe fn json_to_datum(v: &Value, typ: Oid) -> Option<Datum> {
    if v.is_null() {
        return None;
    }
    unsafe {
        match typ {
            pg_sys::VOIDOID => Some(Datum::from(0)),
            pg_sys::BOOLOID => match v {
                Value::Bool(b) => b.into_datum(),
                _ => Some(input(&text(v), typ)),
            },
            pg_sys::FLOAT8OID => match v.as_f64() {
                Some(x) => x.into_datum(),
                None => Some(input(&text(v), typ)),
            },
            pg_sys::INT4OID => match v.as_i64().and_then(|x| i32::try_from(x).ok()) {
                Some(x) => x.into_datum(),
                None => Some(input(&text(v), typ)),
            },
            pg_sys::INT8OID => match v.as_i64() {
                Some(x) => x.into_datum(),
                None => Some(input(&text(v), typ)),
            },
            _ if v.is_array() && pg_sys::get_element_type(typ) != pg_sys::InvalidOid => {
                let mut literal = String::new();
                array_literal(v, &mut literal);
                Some(input(&literal, typ))
            }
            _ => Some(input(&text(v), typ)),
        }
    }
}

fn float(x: f64) -> Value {
    Number::from_f64(x).map_or_else(|| Value::String(x.to_string()), Value::Number)
}

/// The text a value stands for: strings as they are, everything else as JSON.
fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `{"a","b",NULL,{"c"}}`: a Postgres array literal, each element quoted.
fn array_literal(v: &Value, out: &mut String) {
    let Value::Array(items) = v else { unreachable!("array_literal takes arrays") };
    out.push('{');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match item {
            Value::Null => out.push_str("NULL"),
            Value::Array(_) => array_literal(item, out),
            other => {
                out.push('"');
                for c in text(other).chars() {
                    if c == '"' || c == '\\' {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push('"');
            }
        }
    }
    out.push('}');
}

/// The type's output function.
unsafe fn output(d: Datum, typ: Oid) -> String {
    unsafe {
        let (mut func, mut varlena) = (pg_sys::InvalidOid, false);
        pg_sys::getTypeOutputInfo(typ, &mut func, &mut varlena);
        let c = pg_sys::OidOutputFunctionCall(func, d);
        let s = CStr::from_ptr(c).to_string_lossy().into_owned();
        pg_sys::pfree(c.cast());
        s
    }
}

/// The type's input function.
unsafe fn input(text: &str, typ: Oid) -> Datum {
    let Ok(c) = CString::new(text) else {
        pgrx::error!("plj8: a value for type {} holds a NUL character", typ.to_u32());
    };
    unsafe {
        let (mut func, mut ioparam) = (pg_sys::InvalidOid, pg_sys::InvalidOid);
        pg_sys::getTypeInputInfo(typ, &mut func, &mut ioparam);
        pg_sys::OidInputFunctionCall(func, c.as_ptr().cast_mut(), ioparam, -1)
    }
}
