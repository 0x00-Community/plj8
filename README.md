# plj8

**PL/j8**: write PostgreSQL functions in JavaScript, run by [j8](https://github.com/0x00-Community/j8) — a JavaScript
engine written in Rust (bytecode interpreter, JIT, parallel GC).

What [plv8](https://github.com/plv8/plv8) does with V8, plj8 does with j8: no C++ toolchain, no V8 build, just
`cargo pgrx install`.

> Status: minimal prototype.

```sql
CREATE EXTENSION plj8;

CREATE FUNCTION tag_score(doc jsonb) RETURNS int AS $$
  return (doc.tags || []).filter(t => t.startsWith('hot')).length * 10;
$$ LANGUAGE plj8;

SELECT tag_score('{"tags":["hot1","cold","hot2"]}');   -- 20

CREATE FUNCTION names(lo int) RETURNS text AS $$
  return plj8.execute('SELECT name FROM t WHERE id >= $1 ORDER BY id', [lo]).map(r => r.name).join(',');
$$ LANGUAGE plj8;
```

## Build

```sh
cargo install cargo-pgrx --version 0.20.1 --locked
cargo pgrx init --pg17=$(which pg_config)     # or let pgrx download one
cargo pgrx install                            # into the pg_config's Postgres
cargo pgrx test pg17                          # tests in a throwaway Postgres
```

Postgres 15–18 (feature `pg15` … `pg18`, default `pg17`).

## What works

- `CREATE FUNCTION … LANGUAGE plj8`: the body is the body of a JS function; parameters are named as in SQL
  (unnamed ones are `$1`, `$2`, …).
- Values pass through JSON:
  - `bool`, `int2/4/8`, `float4/8`, `numeric` ⇒ JS booleans / numbers
  - `json` / `jsonb` ⇒ objects; arrays ⇒ JS arrays; composite types ⇒ objects
  - anything else ⇒ its text form
  - SQL NULL ⇔ `null` / `undefined`
- Return values go back through the return type's input function, so every type with an input function can be
  returned (arrays from JS arrays, `jsonb` from objects).
- `plj8.execute(sql, args?)`: runs SQL through SPI.
  - Parameter types (`$1`, …) are inferred by Postgres from the query.
  - Returns rows as objects for statements that return rows, otherwise the number of rows processed.
  - Each call runs in its own subtransaction: a failing statement throws a JS `Error` that JS can catch, and only that
    statement is rolled back.
- A JS exception becomes a Postgres ERROR with the JS stack trace.

## Design

- **No global state.** Each call site keeps its compiled function and its own j8 isolate in `FmgrInfo.fn_extra`. The
  isolate is created on the first call of a query (about 0.25 ms) and dropped with the query's memory context.
- **JS runs on the backend's own thread.** It is called directly with `Isolate::enter`, not on an event loop, so SPI
  calls from JS are safe.

## Not yet

- Triggers
- Set-returning functions, `DO` blocks, a validator
- Reusing one isolate across statements (a per-backend cache)
- `statement_timeout` / cancel interrupting JS
- Heap limits
- `console.log` routed to `elog`
- Prepared-plan caching
- Faster conversions than the text round trip
- Created as an *untrusted* language (superuser only) until the platform is locked down: the default j8 platform can
  load modules from files.

## License

MIT
