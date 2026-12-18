//! `plj8.execute(sql, args)`: run SQL from JS through SPI.
//!
//! Parameter types (`$1`, `$2`, …) are inferred by Postgres from the query, as for an untyped prepared statement, and
//! each argument is converted to its inferred type. Every call runs in a subtransaction of its own, so a failing
//! statement rolls back only itself and comes back to JS as an exception JS may catch.

use std::ffi::{CStr, CString, c_int, c_void};
use std::panic::AssertUnwindSafe;
use std::ptr;

use j8::frame::{Error, ErrorKind, Scope};
use pgrx::pg_sys::{self, Oid};
use pgrx::{PgTryBuilder, pg_guard};
use serde_json::{Map, Value};

use crate::convert::{datum_to_json, json_to_datum};

/// The `plj8` object on the global of every function's context.
pub(crate) struct Plj8;

#[j8::object("plj8")]
impl Plj8 {
    /// Runs `sql` with `args` bound to `$1`, `$2`, …: the rows as objects for a statement that returns rows, else the
    /// number of rows processed.
    fn execute(a: &mut Scope<'_, '_>, sql: String, args: Option<j8::Json<Vec<Value>>>) -> Result<j8::Json<Value>, Error> {
        let args = args.map(|j| j.0).unwrap_or_default();
        // SAFETY: called on the backend's own thread, inside the plj8 call handler's transaction
        match unsafe { in_subtransaction(&sql, &args) } {
            Ok(v) => Ok(j8::Json(v)),
            Err(message) => Err(a.throw(ErrorKind::Error, &message)),
        }
    }
}

/// Runs the statement in a subtransaction; a Postgres ERROR rolls it back and comes back as its message.
unsafe fn in_subtransaction(sql: &str, args: &[Value]) -> Result<Value, String> {
    unsafe {
        let cx = pg_sys::CurrentMemoryContext;
        let owner = pg_sys::CurrentResourceOwner;
        pg_sys::BeginInternalSubTransaction(ptr::null());
        pg_sys::MemoryContextSwitchTo(cx);
        PgTryBuilder::new(AssertUnwindSafe(|| {
            let v = run(sql, args);
            pg_sys::ReleaseCurrentSubTransaction();
            pg_sys::MemoryContextSwitchTo(cx);
            pg_sys::CurrentResourceOwner = owner;
            Ok(v)
        }))
        .catch_others(|e| {
            pg_sys::MemoryContextSwitchTo(cx);
            let message = match &e {
                pgrx::pg_sys::panic::CaughtError::PostgresError(r) | pgrx::pg_sys::panic::CaughtError::ErrorReport(r) => r.message().to_owned(),
                pgrx::pg_sys::panic::CaughtError::RustPanic { ereport, .. } => ereport.message().to_owned(),
            };
            pg_sys::FlushErrorState();
            pg_sys::RollbackAndReleaseCurrentSubTransaction();
            pg_sys::MemoryContextSwitchTo(cx);
            pg_sys::CurrentResourceOwner = owner;
            Err(message)
        })
        .execute()
    }
}

/// The parameter types Postgres infers while parsing.
struct Params {
    types: *mut Oid,
    count: c_int,
}

#[pg_guard]
unsafe extern "C-unwind" fn setup_params(pstate: *mut pg_sys::ParseState, arg: *mut c_void) {
    unsafe {
        let p = arg.cast::<Params>();
        pg_sys::setup_parse_variable_parameters(pstate, &raw mut (*p).types, &raw mut (*p).count);
    }
}

/// Prepares, binds and executes; raises a Postgres ERROR on failure.
unsafe fn run(sql: &str, args: &[Value]) -> Value {
    let Ok(sql) = CString::new(sql) else {
        pgrx::error!("plj8.execute: the query holds a NUL character");
    };
    unsafe {
        if pg_sys::SPI_connect() < 0 {
            pgrx::error!("plj8.execute: SPI_connect failed");
        }
        let mut params = Params { types: ptr::null_mut(), count: 0 };
        let mut options = pg_sys::SPIPrepareOptions {
            parserSetup: Some(setup_params),
            parserSetupArg: (&raw mut params).cast(),
            ..Default::default()
        };
        let plan = pg_sys::SPI_prepare_extended(sql.as_ptr(), &raw mut options);
        if plan.is_null() {
            let code = pg_sys::SPI_result;
            pgrx::error!("plj8.execute: preparing failed ({code})");
        }
        let n = usize::try_from(params.count).unwrap_or(0);
        if args.len() < n {
            pgrx::error!("plj8.execute: the query uses ${n} but {} argument(s) were given", args.len());
        }
        let list = pg_sys::makeParamList(params.count);
        let slots = (*list).params.as_mut_slice(n);
        for (i, (slot, arg)) in slots.iter_mut().zip(args).enumerate() {
            let typ = *params.types.add(i);
            let typ = if typ == pg_sys::InvalidOid || typ == pg_sys::UNKNOWNOID { pg_sys::TEXTOID } else { typ };
            let d = json_to_datum(arg, typ);
            *slot = pg_sys::ParamExternData {
                value: d.unwrap_or(pg_sys::Datum::from(0)),
                isnull: d.is_none(),
                pflags: pg_sys::PARAM_FLAG_CONST as u16,
                ptype: typ,
            };
        }
        let mut options = pg_sys::SPIExecuteOptions { params: list, ..Default::default() };
        let status = pg_sys::SPI_execute_plan_extended(plan, &raw mut options);
        if status < 0 {
            pgrx::error!("plj8.execute: executing failed ({status})");
        }
        let processed = pg_sys::SPI_processed;
        let table = pg_sys::SPI_tuptable;
        let result = if table.is_null() {
            Value::from(processed)
        } else {
            rows(table, processed)
        };
        pg_sys::SPI_finish();
        result
    }
}

/// The rows of a result as objects, keyed by column name.
unsafe fn rows(table: *mut pg_sys::SPITupleTable, processed: u64) -> Value {
    unsafe {
        let desc = (*table).tupdesc;
        let attrs = pgrx::PgTupleDesc::from_pg_unchecked(desc);
        let mut out = Vec::with_capacity(usize::try_from(processed).unwrap_or(0));
        for r in 0..usize::try_from(processed).unwrap_or(0) {
            let tuple = *(*table).vals.add(r);
            let mut row = Map::new();
            for (i, att) in attrs.iter().enumerate() {
                if att.attisdropped {
                    continue;
                }
                let name = CStr::from_ptr(att.attname.data.as_ptr()).to_string_lossy().into_owned();
                let mut isnull = false;
                let c = c_int::try_from(i + 1).unwrap_or(c_int::MAX);
                let d = pg_sys::SPI_getbinval(tuple, desc, c, &raw mut isnull);
                row.insert(name, datum_to_json(d, isnull, att.atttypid));
            }
            out.push(Value::Object(row));
        }
        Value::Array(out)
    }
}
