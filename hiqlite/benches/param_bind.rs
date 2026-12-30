//! Parameter binding cost: `$N` vs `?` vs `?N` styles, and the `bind_params` overhead.
//!
//! Two questions this bench answers:
//!
//!   1. **SQLite-level**: does the parameter *style* in the SQL text (`$1` vs `?` vs `?1`)
//!      change the cost of preparing, binding, and executing a statement?
//!   2. **Hiqlite-level**: what does the `bind_params` detection scan cost over raw positional
//!      `raw_bind_parameter`? The fast path (in-order `$1, $2, …`) should be nearly free.
//!      The slow path (out-of-order `$N`) pays for the remapping vector.
//!
//! Every variant runs the same query against the same table with the same number of bound
//! parameters; only the parameter style in the SQL and the binding function differ.
//!
//! The `bind_params` logic is simulated inline (the function is `pub(crate)`), mirroring
//! `store/state_machine/sqlite/param.rs` exactly.
//!
//! Run with `cargo bench --features sqlite -- param_bind`.

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use rusqlite::Connection;
use rusqlite::types::Value;

const ROWS: usize = 2000;

/// Number of bind parameters per query.
const PARAMS: usize = 4;

fn setup() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b INTEGER, c TEXT, d REAL)",
        [],
    )
    .unwrap();

    let mut insert = conn
        .prepare("INSERT INTO t (id, a, b, c, d) VALUES ($1, $2, $3, $4, $5)")
        .unwrap();
    for i in 0..ROWS {
        let row = i64::try_from(i).expect("row index fits");
        insert
            .execute(rusqlite::params![
                row,
                format!("name-{i}"),
                row * 2,
                format!("tag-{i}"),
                row as f64 * 1.5,
            ])
            .unwrap();
    }
    drop(insert);
    conn
}

/// Builds the `PARAMS` values every variant binds, so value construction is not measured.
fn make_values(seq: usize) -> Vec<Value> {
    let row = i64::try_from(seq % ROWS).expect("seq fits") + 1;
    vec![
        Value::Integer(row),
        Value::Text(format!("name-{row}")),
        Value::Integer(row * 2),
        Value::Text(format!("tag-{row}")),
    ]
}

/// Runs a prepared statement to completion and returns a checksum of what it read.
fn run_query(stmt: &mut rusqlite::Statement) -> u64 {
    let mut rows = stmt.raw_query();
    let mut acc = 0u64;
    while let Ok(Some(row)) = rows.next() {
        acc += u64::try_from(row.get::<_, i64>(0).expect("id")).expect("id fits");
    }
    acc
}

// ---------------------------------------------------------------------------
// Simulation of `bind_params` / `param_bind_positions` from param.rs.
// The functions are `pub(crate)`; this mirrors their logic exactly so the
// bench can measure them without exposing internals.
// ---------------------------------------------------------------------------

/// Mirrors `parse_dollar_param` in `param.rs`.
#[inline]
fn parse_dollar_param(name: &str) -> Option<usize> {
    let bytes = name.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'$' {
        return None;
    }
    let mut num: usize = 0;
    for &b in &bytes[1..] {
        if !b.is_ascii_digit() {
            return None;
        }
        num = num.checked_mul(10)?.checked_add((b - b'0') as usize)?;
    }
    if num == 0 { None } else { Some(num) }
}

/// Mirrors `build_bind_positions` in `param.rs` — plain allocation, called on the slow path.
fn build_bind_positions(stmt: &rusqlite::Statement, param_count: usize) -> Vec<usize> {
    let stmt_count = stmt.parameter_count();
    let mut positions = vec![0usize; param_count];
    let mut next_positional = 1usize;

    for p in 1..=stmt_count {
        match stmt.parameter_name(p) {
            Some(name) => {
                if let Some(n) = parse_dollar_param(name) {
                    if n <= param_count {
                        positions[n - 1] = p;
                    }
                } else {
                    while next_positional <= param_count && positions[next_positional - 1] != 0 {
                        next_positional += 1;
                    }
                    if next_positional <= param_count {
                        positions[next_positional - 1] = p;
                        next_positional += 1;
                    }
                }
            }
            None => {
                while next_positional <= param_count && positions[next_positional - 1] != 0 {
                    next_positional += 1;
                }
                if next_positional <= param_count {
                    positions[next_positional - 1] = p;
                    next_positional += 1;
                }
            }
        }
    }

    for (i, slot) in positions.iter_mut().enumerate() {
        if *slot == 0 {
            *slot = i + 1;
        }
    }

    positions
}

/// Mirrors `param_bind_positions` in `param.rs` — allocation-free detection scan first,
/// then build only when an out-of-order `$N` is found.
fn param_bind_positions(stmt: &rusqlite::Statement, param_count: usize) -> Option<Vec<usize>> {
    let stmt_count = stmt.parameter_count();

    let mut needs_remapping = false;
    for p in 1..=stmt_count {
        if let Some(name) = stmt.parameter_name(p)
            && let Some(n) = parse_dollar_param(name)
            && n != p
        {
            needs_remapping = true;
            break;
        }
    }

    if !needs_remapping {
        return None;
    }

    Some(build_bind_positions(stmt, param_count))
}

/// Mirrors `bind_params` in `param.rs` — single interleaved pass for the fast path.
fn bind_params(stmt: &mut rusqlite::Statement, params: &[Value]) {
    for (i, param) in params.iter().enumerate() {
        let pos = i + 1;
        if let Some(name) = stmt.parameter_name(pos)
            && let Some(n) = parse_dollar_param(name)
            && n != pos
        {
            // Out-of-order detected: fall back to remapping (rebinds everything).
            let positions = build_bind_positions(stmt, params.len());
            for (j, p) in params.iter().enumerate() {
                stmt.raw_bind_parameter(positions[j], p).unwrap();
            }
            return;
        }
        stmt.raw_bind_parameter(pos, param).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Benches
// ---------------------------------------------------------------------------

fn bench(c: &mut Criterion) {
    let conn = setup();

    // ------------------------------------------------------------------
    // 1. SQLite-level: parameter style in the SQL text.
    //    Same query shape, same values, only the placeholder style differs.
    //    Binding is raw positional `raw_bind_parameter` in all three.
    // ------------------------------------------------------------------

    let styles: [(&str, &str); 3] = [
        (
            "dollar_$N",
            "SELECT id FROM t WHERE id = $1 AND b = $2 AND a = $3 AND c = $4",
        ),
        (
            "anonymous_?",
            "SELECT id FROM t WHERE id = ? AND b = ? AND a = ? AND c = ?",
        ),
        (
            "numbered_?N",
            "SELECT id FROM t WHERE id = ?1 AND b = ?2 AND a = ?3 AND c = ?4",
        ),
    ];

    for (label, sql) in &styles {
        let mut g = c.benchmark_group(format!("sqlite_style/{label}"));
        g.sample_size(50);
        g.bench_function("prepare_bind_execute", |b| {
            let mut seq = 0usize;
            b.iter(|| {
                let values = make_values(seq);
                seq += 1;
                let mut stmt = conn.prepare_cached(sql).unwrap();
                for (i, v) in values.iter().enumerate() {
                    stmt.raw_bind_parameter(i + 1, v).unwrap();
                }
                black_box(run_query(&mut stmt))
            });
        });
        g.finish();
    }

    // ------------------------------------------------------------------
    // 2. Hiqlite-level: `bind_params` overhead vs raw positional binding.
    // ------------------------------------------------------------------

    // Fast path: in-order `$1, $2, $3, $4` — the detection scan finds nothing to remap.
    {
        let sql = "SELECT id FROM t WHERE id = $1 AND b = $2 AND a = $3 AND c = $4";
        let mut g = c.benchmark_group("bind_params/fast_path_in_order");
        g.sample_size(50);

        g.bench_function("bind_params", |b| {
            let mut seq = 0usize;
            b.iter(|| {
                let values = make_values(seq);
                seq += 1;
                let mut stmt = conn.prepare_cached(sql).unwrap();
                bind_params(&mut stmt, &values);
                black_box(run_query(&mut stmt))
            });
        });

        g.bench_function("raw_positional", |b| {
            let mut seq = 0usize;
            b.iter(|| {
                let values = make_values(seq);
                seq += 1;
                let mut stmt = conn.prepare_cached(sql).unwrap();
                for (i, v) in values.iter().enumerate() {
                    stmt.raw_bind_parameter(i + 1, v).unwrap();
                }
                black_box(run_query(&mut stmt))
            });
        });

        g.finish();
    }

    // Slow path: out-of-order `$N` — the detection scan builds a remapping vector.
    {
        // $3, $1, $4, $2 — every parameter is out of order.
        let sql = "SELECT id FROM t WHERE a = $3 AND id = $1 AND c = $4 AND b = $2";
        let mut g = c.benchmark_group("bind_params/slow_path_out_of_order");
        g.sample_size(50);

        g.bench_function("bind_params", |b| {
            let mut seq = 0usize;
            b.iter(|| {
                let values = make_values(seq);
                seq += 1;
                let mut stmt = conn.prepare_cached(sql).unwrap();
                bind_params(&mut stmt, &values);
                black_box(run_query(&mut stmt))
            });
        });

        g.finish();
    }

    // Anonymous `?` parameters — no `$N` to remap, so the fast path is taken.
    {
        let sql = "SELECT id FROM t WHERE id = ? AND b = ? AND a = ? AND c = ?";
        let mut g = c.benchmark_group("bind_params/anonymous_question");
        g.sample_size(50);

        g.bench_function("bind_params", |b| {
            let mut seq = 0usize;
            b.iter(|| {
                let values = make_values(seq);
                seq += 1;
                let mut stmt = conn.prepare_cached(sql).unwrap();
                bind_params(&mut stmt, &values);
                black_box(run_query(&mut stmt))
            });
        });

        g.finish();
    }

    // ------------------------------------------------------------------
    // 3. Isolated cost of the `param_bind_positions` detection scan.
    // ------------------------------------------------------------------

    {
        let sql_fast = "SELECT id FROM t WHERE id = $1 AND b = $2 AND a = $3 AND c = $4";
        let sql_slow = "SELECT id FROM t WHERE a = $3 AND id = $1 AND c = $4 AND b = $2";

        let mut g = c.benchmark_group("param_bind_positions");
        g.sample_size(100);

        g.bench_function("fast_path_scan", |b| {
            let stmt = conn.prepare_cached(sql_fast).unwrap();
            b.iter(|| black_box(param_bind_positions(&stmt, PARAMS)));
        });

        g.bench_function("slow_path_scan_and_build", |b| {
            let stmt = conn.prepare_cached(sql_slow).unwrap();
            b.iter(|| black_box(param_bind_positions(&stmt, PARAMS)));
        });

        g.finish();
    }
}

criterion_group!(benches, bench);
criterion_main!(benches);
