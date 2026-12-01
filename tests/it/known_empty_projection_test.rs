//! A match the type checker proves empty still runs the rest of the query.
//!
//! The checker's emptiness verdict is about the binding table: the match
//! chain binds no row. It says nothing about the answer, and the two
//! differ exactly when RETURN holds a row aggregate and no GROUP BY, which
//! yields one row over an empty table (`COUNT(*)` is 0, `SUM` is null).
//! Every caller used to skip the whole query on the verdict, so
//! `MATCH (x:N) WHERE 1 RETURN COUNT(*)` answered no rows with the checker
//! on and one row with it off. Now the runtime skips only the match
//! (`Query::match_known_empty`) and projects over the empty table.
//!
//! The oracle is the same query compiled without the checker, which
//! evaluates the match, finds it empty, and projects.

use std::path::PathBuf;

use frogql::model::graph::MemoryGraphStore;
use frogql::model::value::Value;
use frogql::runtime::engine::Runtime;
use frogql::runtime::result::QueryResult;
use frogql::Connection;

fn graph() -> MemoryGraphStore {
    MemoryGraphStore::from_json_str(
        r#"{
          "nodes": [
            {"id":"a","labels":["N"],"props":{"name":"A","v":1}},
            {"id":"b","labels":["N"],"props":{"name":"B","v":2}}
          ],
          "edges": []
        }"#,
    )
    .unwrap()
}

/// The projected rows and the row count. A pattern-only (no RETURN) result
/// has no projected rows to compare, so only its count is kept.
fn rows(g: &MemoryGraphStore, q: &frogql::syntax::query::Query) -> (Vec<Vec<Value>>, usize) {
    match Runtime::new(g).run_query(q, 0) {
        QueryResult::Projected(rs) => {
            let n = rs.len();
            (rs, n)
        }
        QueryResult::Raw(ir) => (Vec::new(), ir.rows.len()),
    }
}

/// Compile `q` checked (asserting the checker proves the match empty) and
/// unchecked, run both, and return the checked answer after asserting the
/// two agree.
fn checked_agrees_with_unchecked(q: &str) -> (Vec<Vec<Value>>, usize) {
    let g = graph();
    let checked = frogql::compile_query_with_diagnostics(q).expect("compile");
    assert!(
        checked.guaranteed_empty && checked.query.match_known_empty,
        "{q:?}: the checker should prove this match empty"
    );
    let unchecked = frogql::compile_query_unchecked(q).expect("compile unchecked");
    assert!(!unchecked.match_known_empty);
    let a = rows(&g, &checked.query);
    let b = rows(&g, &unchecked);
    assert_eq!(a, b, "{q:?}: the checker changed the answer");
    a
}

#[test]
fn global_aggregate_answers_one_row_over_a_proven_empty_match() {
    let (r, _) = checked_agrees_with_unchecked("MATCH (x:N) WHERE 1 RETURN COUNT(*)");
    assert_eq!(r, vec![vec![Value::Int(0)]]);

    let (r, _) = checked_agrees_with_unchecked("MATCH (x:N) WHERE 1 RETURN COUNT(*) + 1 AS c");
    assert_eq!(r, vec![vec![Value::Int(1)]]);

    let (r, _) =
        checked_agrees_with_unchecked("MATCH (x:N) WHERE 1 RETURN SUM(x.v) AS s, COUNT(x) AS n");
    assert_eq!(r, vec![vec![Value::Null, Value::Int(0)]]);
}

#[test]
fn everything_else_stays_empty_over_a_proven_empty_match() {
    for q in [
        "MATCH (x:N) WHERE 1 RETURN x.name",
        "MATCH (x:N) WHERE 1 RETURN x.name, COUNT(*) AS c GROUP BY x.name",
        "MATCH (x:N) WHERE 1 RETURN COUNT(*) LIMIT 0",
        "MATCH (x:N) WHERE 1 RETURN x.name ORDER BY x.name LIMIT 2",
        "MATCH (x:N) WHERE 1",
    ] {
        let (_, n) = checked_agrees_with_unchecked(q);
        assert_eq!(n, 0, "{q:?}");
    }
}

fn temp_db(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("frogql_known_empty_{}_{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.gdb");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(dir.join("db.gdb.ltj"));
    path
}

/// The embedded API used to return before running the query.
#[test]
fn connection_answers_the_global_aggregate() {
    let conn = Connection::open(temp_db("conn")).unwrap();
    conn.execute("INSERT (:N {name: 'A'}), (:N {name: 'B'})")
        .unwrap();
    let rows = conn
        .query("MATCH (x:N) WHERE 1 RETURN COUNT(*) AS c")
        .unwrap();
    assert!(!rows.warnings.is_empty(), "the checker should warn");
    assert_eq!(rows.rows, vec![vec![Value::Int(0)]]);

    let rows = conn.query("MATCH (x:N) WHERE 1 RETURN x.name").unwrap();
    assert!(rows.rows.is_empty());
}
