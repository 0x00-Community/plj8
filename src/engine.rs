//! One compiled function in its own j8 isolate.
//!
//! An `Engine` lives in the `fn_extra` of the call site's `FmgrInfo`: it is made on the first call of a query and
//! dropped with the query's memory context, so no state outlives the statement and nothing is global.

use j8::builtins::Builtins;
use j8::executor::Executor;
use j8::frame::{ContextBrand, CreateParams, Error, Isolate, Scope, ScopeGlobal, Source, Value, ValueBrand, ValueKind};
use j8::platform::DefaultPlatform;
use j8::{FromJs, IntoJs, Object};

use crate::spi::Plj8;

struct Live<'p> {
    isolate: Isolate<'p>,
    executor: Executor<'p>,
    cx: ScopeGlobal<'p, ContextBrand>,
    func: ScopeGlobal<'p, ValueBrand>,
}

self_cell::self_cell!(
    struct Cell {
        owner: DefaultPlatform,
        #[not_covariant]
        dependent: Live,
    }
);

pub(crate) struct Engine(Cell);

impl Engine {
    /// Compiles `body` as the body of `function name(params) { … }`.
    pub(crate) fn compile(name: &str, params: &[String], body: &str) -> Result<Self, String> {
        let text = format!("(function {name}({}) {{\n{body}\n}})", params.join(", "));
        Cell::try_new(DefaultPlatform::default(), |platform| {
            let mut isolate = Isolate::new(platform, CreateParams::default());
            let executor = Executor::default();
            let cx = isolate.create_context(&Builtins);
            isolate.enter(&cx, &executor, |s| {
                let global = s.context.global;
                Plj8::install(s, global);
            });
            let func = executor
                .eval(&mut isolate, &cx, &Source { text: &text, file: name })
                .map_err(|e| describe(&mut isolate, &cx, &executor, e))?;
            Ok(Live { isolate, executor, cx, func })
        })
        .map(Engine)
    }

    /// Calls the function with `args`; the result, or the text of what JS threw.
    pub(crate) fn call(&mut self, args: &[serde_json::Value]) -> Result<serde_json::Value, String> {
        self.0.with_dependent_mut(|_, live| {
            let Live { isolate, executor, cx, func } = live;
            isolate.enter(cx, executor, |s| call_in(s, func, args).map_err(|e| text_of(s, e)))
        })
    }
}

fn call_in<'scope>(s: &mut Scope<'scope, '_>, func: &ScopeGlobal<'_, ValueBrand>, args: &[serde_json::Value]) -> Result<serde_json::Value, Error> {
    let f = s.local(func);
    let mut values = Vec::with_capacity(args.len());
    for a in args {
        values.push(j8::Json(a).into_js(s)?);
    }
    let r = s.call(f, Value::Undefined, &values)?;
    if matches!(r.kind(), ValueKind::Undefined) {
        return Ok(serde_json::Value::Null);
    }
    Ok(j8::Json::<serde_json::Value>::from_js(s, r)?.0)
}

/// What a failed run means, with the stack of a thrown error.
fn text_of(s: &mut Scope<'_, '_>, e: Error) -> String {
    match e {
        Error::Exception => {
            let v = s.take_exception();
            match s.stack_text(v) {
                Ok(t) => t.to_string(),
                Err(_) => "an exception that cannot be printed".to_owned(),
            }
        }
        other => other.to_string(),
    }
}

fn describe<'p>(isolate: &mut Isolate<'p>, cx: &ScopeGlobal<'p, ContextBrand>, executor: &Executor<'p>, e: Error) -> String {
    isolate.enter(cx, executor, |s| text_of(s, e))
}
