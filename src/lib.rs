//! PL/j8: PostgreSQL functions written in JavaScript, run by j8.
//!
//! ```sql
//! CREATE EXTENSION plj8;
//! CREATE FUNCTION add(a int, b int) RETURNS int AS $$ return a + b $$ LANGUAGE plj8;
//! ```

mod convert;
mod engine;
mod spi;

use pgrx::pg_sys::{self, Datum, FunctionCallInfo};
use pgrx::prelude::*;

use crate::convert::{datum_to_json, json_to_datum};
use crate::engine::Engine;

pgrx::pg_module_magic!(name, version);

pgrx::extension_sql!(
    r#"
CREATE FUNCTION plj8_call_handler() RETURNS language_handler
    AS 'MODULE_PATHNAME', 'plj8_call_handler' LANGUAGE C;
CREATE LANGUAGE plj8 HANDLER plj8_call_handler;
COMMENT ON LANGUAGE plj8 IS 'PL/j8: JavaScript run by j8';
"#,
    name = "plj8_language",
    finalize
);

#[unsafe(no_mangle)]
#[doc(hidden)]
pub extern "C" fn pg_finfo_plj8_call_handler() -> &'static pg_sys::Pg_finfo_record {
    pg_sys::__pgrx_function_info_v1()
}

/// The language's call handler: Postgres calls it for every call of a `LANGUAGE plj8` function.
///
/// # Safety
/// Called by Postgres with a valid `fcinfo`.
#[pg_guard]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn plj8_call_handler(fcinfo: FunctionCallInfo) -> Datum {
    unsafe { call(fcinfo) }
}

unsafe fn call(fcinfo: FunctionCallInfo) -> Datum {
    unsafe {
        let flinfo = (*fcinfo).flinfo;
        let context = (*fcinfo).context;
        if !context.is_null() && (*context).type_ == pg_sys::NodeTag::T_TriggerData {
            pgrx::error!("plj8: trigger functions are not supported yet");
        }
        let Some(proc) = pgrx::pg_catalog::pg_proc::PgProc::new((*flinfo).fn_oid) else {
            pgrx::error!("plj8: function {} not found", (*flinfo).fn_oid.to_u32());
        };
        if proc.proretset() {
            pgrx::error!("plj8: set-returning functions are not supported yet");
        }
        let types = proc.proargtypes();
        let engine = engine(flinfo, &proc, &types);

        let nargs = usize::try_from((*fcinfo).nargs).unwrap_or(0);
        let slots = (*fcinfo).args.as_slice(nargs);
        let args: Vec<_> = slots.iter().zip(&types).map(|(a, &t)| datum_to_json(a.value, a.isnull, t)).collect();

        let result = match engine.call(&args) {
            Ok(v) => v,
            Err(message) => pgrx::error!("{message}"),
        };
        match json_to_datum(&result, proc.prorettype()) {
            Some(d) => d,
            None => {
                (*fcinfo).isnull = true;
                Datum::from(0)
            }
        }
    }
}

/// The call site's engine, compiled on its first call and kept in `fn_extra` until its memory context goes away.
unsafe fn engine<'a>(flinfo: *mut pg_sys::FmgrInfo, proc: &pgrx::pg_catalog::pg_proc::PgProc, types: &[pg_sys::Oid]) -> &'a mut Engine {
    unsafe {
        if (*flinfo).fn_extra.is_null() {
            let params: Vec<String> = proc
                .proargnames()
                .into_iter()
                .chain(std::iter::repeat(None))
                .take(types.len())
                .enumerate()
                .map(|(i, n)| n.filter(|n| !n.is_empty()).unwrap_or_else(|| format!("${}", i + 1)))
                .collect();
            let name = pg_sys::get_func_name((*flinfo).fn_oid);
            let name = if name.is_null() { "anonymous".to_owned() } else { std::ffi::CStr::from_ptr(name).to_string_lossy().into_owned() };
            let engine = match Engine::compile(&name, &params, &proc.prosrc()) {
                Ok(e) => Box::new(e),
                Err(message) => pgrx::error!("plj8: compiling {name}: {message}"),
            };
            let raw = Box::into_raw(engine);
            let cb = pg_sys::MemoryContextAllocZero((*flinfo).fn_mcxt, size_of::<pg_sys::MemoryContextCallback>()).cast::<pg_sys::MemoryContextCallback>();
            (*cb).func = Some(drop_engine);
            (*cb).arg = raw.cast();
            pg_sys::MemoryContextRegisterResetCallback((*flinfo).fn_mcxt, cb);
            (*flinfo).fn_extra = raw.cast();
        }
        &mut *(*flinfo).fn_extra.cast::<Engine>()
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn drop_engine(arg: *mut std::ffi::c_void) {
    drop(unsafe { Box::from_raw(arg.cast::<Engine>()) });
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn one<T: pgrx::FromDatum + pgrx::IntoDatum>(sql: &str) -> Option<T> {
        Spi::get_one::<T>(sql).expect(sql)
    }

    #[pg_test]
    fn scalars() {
        Spi::run("CREATE FUNCTION add(a int, b int) RETURNS int AS $$ return a + b $$ LANGUAGE plj8").unwrap();
        assert_eq!(one::<i32>("SELECT add(2, 40)"), Some(42));
        Spi::run("CREATE FUNCTION greet(name text) RETURNS text AS $$ return `hi ${name}` $$ LANGUAGE plj8").unwrap();
        assert_eq!(one::<String>("SELECT greet('pg')").as_deref(), Some("hi pg"));
        Spi::run("CREATE FUNCTION half(x float8) RETURNS float8 AS $$ return x / 2 $$ LANGUAGE plj8").unwrap();
        assert_eq!(one::<f64>("SELECT half(3)"), Some(1.5));
        Spi::run("CREATE FUNCTION nothing(x int) RETURNS int AS $$ return x === null ? null : x $$ LANGUAGE plj8").unwrap();
        assert_eq!(one::<i32>("SELECT nothing(NULL)"), None);
    }

    #[pg_test]
    fn json_and_arrays() {
        Spi::run("CREATE FUNCTION score(doc jsonb) RETURNS int AS $$ return (doc.tags || []).filter(t => t.startsWith('hot')).length * 10 $$ LANGUAGE plj8").unwrap();
        assert_eq!(one::<i32>(r#"SELECT score('{"tags":["hot1","cold","hot2"]}')"#), Some(20));
        Spi::run("CREATE FUNCTION wrap(xs int[]) RETURNS jsonb AS $$ return { sum: xs.reduce((a, b) => a + b, 0), n: xs.length } $$ LANGUAGE plj8").unwrap();
        assert_eq!(one::<String>("SELECT wrap(ARRAY[1,2,3])::text").as_deref(), Some(r#"{"n": 3, "sum": 6}"#));
        Spi::run("CREATE FUNCTION doubled(xs int[]) RETURNS int[] AS $$ return xs.map(x => x * 2) $$ LANGUAGE plj8").unwrap();
        assert_eq!(one::<Vec<i32>>("SELECT doubled(ARRAY[1,2,3])"), Some(vec![2, 4, 6]));
    }

    #[pg_test]
    fn execute() {
        Spi::run("CREATE TABLE t (id int, name text)").unwrap();
        Spi::run("CREATE FUNCTION fill(n int) RETURNS int AS $$ let c = 0; for (let i = 0; i < n; i++) c += plj8.execute('INSERT INTO t VALUES ($1, $2)', [i, 'n' + i]); return c $$ LANGUAGE plj8").unwrap();
        assert_eq!(one::<i32>("SELECT fill(5)"), Some(5));
        Spi::run("CREATE FUNCTION names(lo int) RETURNS text AS $$ return plj8.execute('SELECT name FROM t WHERE id >= $1 ORDER BY id', [lo]).map(r => r.name).join(',') $$ LANGUAGE plj8").unwrap();
        assert_eq!(one::<String>("SELECT names(3)").as_deref(), Some("n3,n4"));
    }

    #[pg_test]
    fn errors() {
        Spi::run("CREATE FUNCTION safe() RETURNS text AS $$ try { plj8.execute('SELECT * FROM missing') } catch (e) { return 'caught: ' + e.message } $$ LANGUAGE plj8").unwrap();
        assert_eq!(one::<String>("SELECT safe()").as_deref(), Some(r#"caught: relation "missing" does not exist"#));
        Spi::run("CREATE FUNCTION boom() RETURNS int AS $$ throw new Error('boom') $$ LANGUAGE plj8").unwrap();
        let r = std::panic::catch_unwind(|| Spi::get_one::<i32>("SELECT boom()"));
        assert!(r.is_err() || r.unwrap().is_err());
    }
}

/// Required by `cargo pgrx test`.
#[cfg(test)]
pub mod pg_test {
    pub fn setup(_options: Vec<&str>) {}

    #[must_use]
    pub fn postgresql_conf_options() -> Vec<&'static str> {
        vec![]
    }
}
