use std::borrow::Cow;

use super::{
    transaction_env::{TransactionEnv, TransactionParamContext},
    transaction_variable::StmtColumn,
};
use bincode_next::{Decode, Encode};
use jiff::{
    Timestamp,
    civil::{Date, DateTime, Time},
};
use rusqlite::types::{Assign, ToSql, Value};
use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
pub enum Param {
    /// The value is a `NULL` value.
    Null,
    /// The value is a signed integer.
    Integer(i64),
    /// The value is a floating point number.
    Real(f64),
    /// The value is a text string.
    Text(String),
    /// The value is a blob of data
    Blob(Vec<u8>),
    /// The value is a variable referencing the first row of a previous statement in a transaction.
    /// The key is the statement index and a column index.
    StmtOutputIndexed(usize, usize),
    /// The value is a variable referencing the first row of a previous statement in a transaction.
    /// The key is the statement index and a column name.
    StmtOutputNamed(usize, #[bincode(with_serde)] Cow<'static, str>),
}

impl Param {
    /// The value of a parameter inside a transaction: `StmtOutput` resolves against the outputs
    /// collected so far, every other variant is its own value.
    pub(crate) fn into_value_txn_ctx(
        self,
        mut ctx: TransactionParamContext,
    ) -> Result<Value, Cow<'static, str>> {
        let value = match self {
            Param::Null => Value::Null,
            Param::Integer(i) => Value::Integer(i),
            Param::Real(r) => Value::Real(r),
            Param::Text(t) => Value::Text(t),
            Param::Blob(b) => Value::Blob(b),
            Param::StmtOutputIndexed(stmt_index, column_index) => {
                ctx.lookup_statement_output_indexed(stmt_index, column_index)?
            }
            Param::StmtOutputNamed(stmt_index, column_name) => {
                ctx.lookup_statement_output_named(stmt_index, column_name)?
            }
        };
        Ok(value)
    }
}

impl ToSql for Param {
    fn to_sql(&self, a: Assign) -> rusqlite::Result<()> {
        match self {
            Param::Null => a.assign_null(),
            Param::Integer(i) => a.assign_int(*i),
            Param::Real(r) => a.assign_real(*r),
            Param::Text(t) => a.assign_transient_text(t),
            Param::Blob(b) => a.assign_transient_blob(b),
            Param::StmtOutputNamed(..) | Param::StmtOutputIndexed(..) => {
                // `StmtOutput` is resolved in `into_value_txn_ctx`, inside transactions only.
                // Reaching a plain execute is a caller bug - panic rather than hide it.
                panic!("Param::StmtOutput is only valid inside transactions")
            }
        }
    }
}

/// Binds parameters to a statement, correctly handling out-of-order `$N` parameters.
///
/// SQLite treats `$1`, `$2`, … as *named* parameters and assigns each distinct name a position
/// by order of first appearance in the statement, not by the number in the name. Binding
/// positionally therefore swaps values when `$N` parameters appear out of numerical order
/// (e.g. `UPDATE t SET b = $2, a = $1`). This function binds `params[i]` to the position where
/// `$N` (with N = i+1) actually appears.
///
/// `?N` parameters are positional in SQLite (position N is assigned directly) and anonymous `?`
/// / named `:foo` parameters bind positionally, so none of those are affected.
///
/// The common case — `$1`, `$2`, … in numerical order — is a single pass: each position's name
/// is checked and the parameter bound in the same iteration, with zero allocations. Only when
/// an out-of-order `$N` is actually detected does the function fall back to the remapping path,
/// which rebinds every parameter to its correct position (SQLite overwrites prior bindings on
/// rebind).
#[inline]
pub(crate) fn bind_params<T: ToSql>(
    stmt: &mut rusqlite::Statement,
    params: &[T],
) -> Result<(), rusqlite::Error> {
    // Single pass: check each position's name and bind in the same iteration.
    // On the first out-of-order `$N`, fall back to the remapping path, which
    // rebinds every parameter — overwriting any positional bindings already made.
    //
    // `parameter_name` returns `None` for out-of-bounds positions, so a param
    // count mismatch needs no special case here: extra params fall through to
    // `raw_bind_parameter`, which fails with `SQLITE_RANGE`. Callers run
    // `check_stmt_params_count` in debug builds for a loud early warning.
    for (i, param) in params.iter().enumerate() {
        let pos = i + 1;
        if let Some(name) = stmt.parameter_name(pos)
            && let Some(n) = parse_dollar_param(name)
            && n != pos
        {
            return bind_params_remapped(stmt, params);
        }
        stmt.raw_bind_parameter(pos, param)?;
    }

    Ok(())
}

/// Slow path for `bind_params`: builds the position remapping and binds every parameter to its
/// correct position. Called only when an out-of-order `$N` was detected during the single-pass
/// loop above. Any positional bindings already made are overwritten by the rebind.
fn bind_params_remapped<T: ToSql>(
    stmt: &mut rusqlite::Statement,
    params: &[T],
) -> Result<(), rusqlite::Error> {
    let positions = build_bind_positions(stmt, params.len());
    for (i, param) in params.iter().enumerate() {
        stmt.raw_bind_parameter(positions[i], param)?;
    }
    Ok(())
}

/// Builds the position remapping vector without checking whether remapping is needed.
/// Callers must have already determined that an out-of-order `$N` exists.
#[inline]
fn build_bind_positions(stmt: &rusqlite::Statement, param_count: usize) -> Vec<usize> {
    let stmt_count = stmt.parameter_count();
    let mut pos = vec![0usize; param_count];
    let mut pos_next = 1usize;

    for p in 1..=stmt_count {
        match stmt.parameter_name(p) {
            Some(name) => {
                if let Some(n) = parse_dollar_param(name) {
                    // `parse_dollar_param` returns `None` for `$0`, so n >= 1 is guaranteed.
                    // The `n <= param_count` bounds check stays: `$99` with 3 params provided
                    // must not write out of bounds.
                    if n <= param_count {
                        pos[n - 1] = p;
                    }
                } else {
                    // `?N`, `:foo`, `@bar`, `$name` — claim the next unassigned slot.
                    while pos_next <= param_count && pos[pos_next - 1] != 0 {
                        pos_next += 1;
                    }
                    if pos_next <= param_count {
                        pos[pos_next - 1] = p;
                        pos_next += 1;
                    }
                }
            }
            None => {
                // Anonymous `?` — claim the next unassigned slot.
                while pos_next <= param_count && pos[pos_next - 1] != 0 {
                    pos_next += 1;
                }
                if pos_next <= param_count {
                    pos[pos_next - 1] = p;
                    pos_next += 1;
                }
            }
        }
    }

    for (i, slot) in pos.iter_mut().enumerate() {
        if *slot == 0 {
            *slot = i + 1;
        }
    }

    pos
}

/// Computes the SQLite bind position (1-based) for each parameter index.
///
/// Returns `None` when every `$N` parameter sits at the position matching its number — the
/// common case, where positional binding is correct. The detection scan is allocation-free:
/// `parameter_name` returns a `&str` borrowed from SQLite. Only when an out-of-order `$N` is
/// found does the function allocate and build the remapping vector.
///
/// `?N` parameters are positional in SQLite and need no remapping. Anonymous `?` and named
/// parameters (`:foo`, `@bar`, `$name`) are assigned positionally among the remaining unclaimed
/// slots.
#[inline]
pub(crate) fn param_bind_positions(
    stmt: &rusqlite::Statement,
    param_count: usize,
) -> Option<Vec<usize>> {
    let stmt_count = stmt.parameter_count();

    // Detection scan: allocation-free, breaks on the first out-of-order `$N`.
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

/// Parses a `$N` parameter name like `$1` or `$42` and returns the number N.
/// Returns `None` for `?N` (positional in SQLite), anonymous `?`, named parameters like
/// `:foo` or `$name`, and `$0`.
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

impl From<rusqlite::types::Null> for Param {
    #[inline]
    fn from(_: rusqlite::types::Null) -> Param {
        Param::Null
    }
}

impl From<bool> for Param {
    #[inline]
    fn from(i: bool) -> Param {
        Param::Integer(i as i64)
    }
}

impl From<isize> for Param {
    #[inline]
    fn from(i: isize) -> Param {
        Param::Integer(i as i64)
    }
}

macro_rules! from_i64(
    ($t:ty) => (
        impl From<$t> for Param {
            #[inline]
            fn from(i: $t) -> Param {
                Param::Integer(i64::from(i))
            }
        }
    )
);

from_i64!(i8);
from_i64!(i16);
from_i64!(i32);
from_i64!(u8);
from_i64!(u16);
from_i64!(u32);

impl From<i64> for Param {
    #[inline]
    fn from(i: i64) -> Param {
        Param::Integer(i)
    }
}

impl From<f32> for Param {
    #[inline]
    fn from(f: f32) -> Param {
        Param::Real(f.into())
    }
}

impl From<f64> for Param {
    #[inline]
    fn from(f: f64) -> Param {
        Param::Real(f)
    }
}

impl From<&str> for Param {
    #[inline]
    fn from(s: &str) -> Param {
        Param::Text(s.to_string())
    }
}

impl From<String> for Param {
    #[inline]
    fn from(s: String) -> Param {
        Param::Text(s)
    }
}

impl From<&String> for Param {
    #[inline]
    fn from(s: &String) -> Param {
        Param::Text(s.clone())
    }
}

impl From<&[u8]> for Param {
    #[inline]
    fn from(v: &[u8]) -> Param {
        Param::Blob(v.to_vec())
    }
}

impl From<Vec<u8>> for Param {
    #[inline]
    fn from(v: Vec<u8>) -> Param {
        Param::Blob(v)
    }
}

impl From<Timestamp> for Param {
    /// Instant => UTC RFC 3339 timestamp ("YYYY-MM-DDTHH:MM:SS.SSSZ")
    #[inline]
    fn from(value: Timestamp) -> Self {
        Param::Text(value.to_string())
    }
}

impl From<Date> for Param {
    /// Calendar date without timezone => "YYYY-MM-DD"
    #[inline]
    fn from(value: Date) -> Self {
        Param::Text(value.to_string())
    }
}

impl From<Time> for Param {
    /// Time without timezone => "HH:MM:SS.SSS"
    #[inline]
    fn from(value: Time) -> Self {
        Param::Text(value.to_string())
    }
}

impl From<DateTime> for Param {
    /// Combined date and time without timezone => "YYYY-MM-DDTHH:MM:SS.SSS"
    #[inline]
    fn from(value: DateTime) -> Self {
        Param::Text(value.to_string())
    }
}

impl From<serde_json::Value> for Param {
    #[inline]
    fn from(value: serde_json::Value) -> Self {
        Param::Text(value.to_string())
    }
}

impl From<url::Url> for Param {
    fn from(value: url::Url) -> Self {
        Param::Text(value.to_string())
    }
}

impl From<&url::Url> for Param {
    fn from(value: &url::Url) -> Self {
        Param::Text(value.to_string())
    }
}

impl From<uuid::Uuid> for Param {
    #[inline]
    fn from(id: uuid::Uuid) -> Param {
        Param::Blob(id.as_bytes().to_vec())
    }
}

impl From<&uuid::Uuid> for Param {
    #[inline]
    fn from(id: &uuid::Uuid) -> Param {
        Param::Blob(id.as_bytes().to_vec())
    }
}

impl<T> From<Option<T>> for Param
where
    T: Into<Param>,
{
    #[inline]
    fn from(v: Option<T>) -> Param {
        match v {
            Some(x) => x.into(),
            None => Param::Null,
        }
    }
}

impl<T> From<&Option<T>> for Param
where
    T: Clone + Into<Param>,
{
    #[inline]
    fn from(v: &Option<T>) -> Param {
        match v {
            Some(x) => x.clone().into(),
            None => Param::Null,
        }
    }
}

impl From<StmtColumn<usize>> for Param {
    fn from(value: StmtColumn<usize>) -> Self {
        Param::StmtOutputIndexed(value.stmt_index.0, value.column)
    }
}

impl From<StmtColumn<&'static str>> for Param {
    fn from(value: StmtColumn<&'static str>) -> Self {
        Param::StmtOutputNamed(value.stmt_index.0, value.column.into())
    }
}

impl From<StmtColumn<String>> for Param {
    fn from(value: StmtColumn<String>) -> Self {
        Param::StmtOutputNamed(value.stmt_index.0, value.column.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stmt_output_param_panics_outside_transactions() {
        // StmtOutput outside a transaction is a caller bug - binding panics, not errors.
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let mut stmt = conn.prepare("SELECT 1").unwrap();

        let named = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            stmt.raw_bind_parameter(1, Param::StmtOutputNamed(0, "col".into()))
        }))
        .unwrap_err();
        let msg = named
            .downcast_ref::<String>()
            .map(|s| s.as_str())
            .or_else(|| named.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(msg.contains("only valid inside transactions"));

        let indexed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            stmt.raw_bind_parameter(1, Param::StmtOutputIndexed(0, 0))
        }))
        .unwrap_err();
        let msg = indexed
            .downcast_ref::<String>()
            .map(|s| s.as_str())
            .or_else(|| indexed.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(msg.contains("only valid inside transactions"));
    }
    use crate::query::rows::ValueOwned;
    use uuid::{NoContext, Timestamp};

    #[test]
    fn make_sure_uuid_be_bytes() {
        // We want to be really sure that the Uuid::as_bytes() returns them in BE order.
        let uuid = uuid::Uuid::now_v7();
        let p = Param::from(uuid);
        let Param::Blob(bytes) = p else {
            unreachable!();
        };
        let v = ValueOwned::Blob(bytes);
        // The `impl TryFrom<ValueOwned> for uuid::Uuid` uses `from_be_bytes()` explicitly.
        let uuid_back = Uuid::try_from(v).unwrap();
        assert_eq!(uuid, uuid_back);
    }

    #[test]
    fn url_to_from_sql() {
        let url: Url = "http://localhost:8080".parse().unwrap();
        let p = Param::from(url.clone());
        let Param::Text(s) = p else { unreachable!() };
        let v = ValueOwned::Text(s);
        let url_back = Url::try_from(v).unwrap();
        assert_eq!(url, url_back);
    }

    /// SQLite assigns positions to `$N` parameters by order of first appearance in the SQL
    /// text, not by the number N. Binding positionally therefore swaps values when `$N`
    /// parameters appear out of numerical order. This test pins the correct behavior:
    /// `params[i]` must always bind to `$N` where N = i+1, regardless of appearance order.
    #[test]
    fn out_of_order_numbered_params_bind_by_name() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE t (a TEXT, b INTEGER)", [])
            .unwrap();
        conn.execute("INSERT INTO t VALUES ('original', 0)", [])
            .unwrap();

        // $2 appears before $1: SQLite assigns position 1 to $2, position 2 to $1.
        let sql = "UPDATE t SET b = $2, a = $1";
        let mut stmt = conn.prepare(sql).unwrap();

        // Sanity check: confirm SQLite's position assignment matches the bug report.
        assert_eq!(stmt.parameter_name(1), Some("$2"));
        assert_eq!(stmt.parameter_name(2), Some("$1"));

        let params = vec![Param::Text("value-for-a".to_string()), Param::Integer(42)];

        bind_params(&mut stmt, &params).unwrap();
        stmt.raw_execute().unwrap();

        let (a, b): (String, i64) = conn
            .query_row("SELECT a, b FROM t", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();

        // $1 = params[0] = "value-for-a" must land in column a.
        // $2 = params[1] = 42 must land in column b.
        assert_eq!(a, "value-for-a", "a should receive the $1 value");
        assert_eq!(b, 42, "b should receive the $2 value");
    }

    /// `?N` parameters are positional in SQLite (position N is assigned directly), so they are
    /// not affected by the out-of-order bug. This test confirms they still bind correctly.
    #[test]
    fn question_mark_numbered_params_bind_positionally() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE t (a TEXT, b INTEGER)", [])
            .unwrap();
        conn.execute("INSERT INTO t VALUES ('original', 0)", [])
            .unwrap();

        // ?N assigns position N directly, regardless of appearance order.
        let sql = "UPDATE t SET b = ?2, a = ?1";
        let mut stmt = conn.prepare(sql).unwrap();

        assert_eq!(stmt.parameter_name(1), Some("?1"));
        assert_eq!(stmt.parameter_name(2), Some("?2"));

        let params = vec![Param::Text("value-for-a".to_string()), Param::Integer(42)];

        bind_params(&mut stmt, &params).unwrap();
        stmt.raw_execute().unwrap();

        let (a, b): (String, i64) = conn
            .query_row("SELECT a, b FROM t", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();

        assert_eq!(a, "value-for-a");
        assert_eq!(b, 42);
    }

    /// In-order `$1, $2, $3` must take the fast path and bind positionally, exactly as before.
    #[test]
    fn in_order_params_bind_positionally() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE t (a TEXT, b INTEGER, c TEXT)", [])
            .unwrap();

        let sql = "INSERT INTO t VALUES ($1, $2, $3)";
        let mut stmt = conn.prepare(sql).unwrap();

        let params = vec![
            Param::Text("hello".to_string()),
            Param::Integer(42),
            Param::Text("world".to_string()),
        ];

        bind_params(&mut stmt, &params).unwrap();
        stmt.raw_execute().unwrap();

        let (a, b, c): (String, i64, String) = conn
            .query_row("SELECT a, b, c FROM t", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();

        assert_eq!(a, "hello");
        assert_eq!(b, 42);
        assert_eq!(c, "world");
    }

    /// Anonymous `?` parameters and named `:foo` parameters always bind positionally.
    #[test]
    fn anonymous_and_named_params_bind_positionally() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE t (a TEXT, b INTEGER)", [])
            .unwrap();

        // Anonymous ? params
        let mut stmt = conn.prepare("INSERT INTO t VALUES (?, ?)").unwrap();
        let params = vec![Param::Text("hello".to_string()), Param::Integer(42)];
        bind_params(&mut stmt, &params).unwrap();
        stmt.raw_execute().unwrap();

        // Named :foo params
        let mut stmt = conn
            .prepare("INSERT INTO t VALUES (:first, :second)")
            .unwrap();
        let params = vec![Param::Text("world".to_string()), Param::Integer(99)];
        bind_params(&mut stmt, &params).unwrap();
        stmt.raw_execute().unwrap();

        let rows: Vec<(String, i64)> = conn
            .prepare("SELECT a, b FROM t ORDER BY rowid")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        assert_eq!(rows[0], ("hello".to_string(), 42));
        assert_eq!(rows[1], ("world".to_string(), 99));
    }

    /// Out-of-order `$N` in a WHERE clause: the row must be found by the right id.
    #[test]
    fn out_of_order_params_in_where_clause() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE t (id TEXT PRIMARY KEY, val INTEGER)", [])
            .unwrap();
        conn.execute("INSERT INTO t VALUES ('row-1', 100), ('row-2', 200)", [])
            .unwrap();

        // $2 appears before $1 in the WHERE clause.
        // params[0] = "row-1" should bind to $1 (the id).
        // params[1] = 200 should bind to $2 (the val).
        let sql = "SELECT id FROM t WHERE val = $2 AND id = $1";
        let mut stmt = conn.prepare(sql).unwrap();

        let params = vec![Param::Text("row-2".to_string()), Param::Integer(200)];

        bind_params(&mut stmt, &params).unwrap();

        let mut rows = stmt.raw_query();
        let row = rows.next().unwrap().unwrap();
        let id: String = row.get(0).unwrap();
        assert_eq!(id, "row-2", "should find the row where id=$1 and val=$2");
    }
}
