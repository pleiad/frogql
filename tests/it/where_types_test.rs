//! A `WHERE` conjunct teaches the checker what the same filter written
//! inline teaches it.
//!
//! The checker learns an element's type from its descriptor alone, so
//! elaboration copies into the descriptor the property type a top-level
//! conjunct forces (`x.k = 'a'`, `x.k IS T`) and keeps the conjunct
//! (`elaborate::where_types`). Two things are pinned here:
//!
//! - the checker now proves empty what it proved only for the inline form;
//! - the answer never changes. The oracle is the same query with each
//!   conjunct written `(c OR false)`, which means the same thing in
//!   three-valued logic and which the pass does not read.

use frogql::model::graph::MemoryGraphStore;
use frogql::runtime::engine::Runtime;
use frogql::runtime::result::QueryResult;
use frogql::syntax::query::Query;
use frogql::typing::inference::infer_simple_schema;

/// `k` is a string on two nodes, an integer on one, missing on one, so the
/// inferred schema types it `str | int | null`: neither form of a filter on
/// `k` can be refuted by the schema alone.
fn graph() -> MemoryGraphStore {
    MemoryGraphStore::from_json_str(
        r#"{
          "nodes": [
            {"id":"a","labels":["T"],"props":{"k":"a","n":1}},
            {"id":"b","labels":["T"],"props":{"k":"b","n":2}},
            {"id":"c","labels":["T"],"props":{"k":3,"n":3}},
            {"id":"d","labels":["T"],"props":{"n":4}},
            {"id":"u","labels":["U"],"props":{"k":"a"}}
          ],
          "edges": [
            {"id":"e1","labels":["R"],"props":{"w":"x"},"endpoints":["a","b"],"directionality":"->"},
            {"id":"e2","labels":["R"],"props":{"w":"y"},"endpoints":["b","c"],"directionality":"->"},
            {"id":"e3","labels":["R"],"props":{"w":"x"},"endpoints":["c","d"],"directionality":"->"},
            {"id":"e4","labels":["R"],"props":{"w":"x"},"endpoints":["a","c"],"directionality":"->"},
            {"id":"e5","labels":["R"],"props":{"w":"z"},"endpoints":["d","u"],"directionality":"->"}
          ]
        }"#,
    )
    .unwrap()
}

fn sorted_rows(g: &MemoryGraphStore, q: &Query) -> Vec<String> {
    let mut out: Vec<String> = match Runtime::new(g).run_query(q, 0) {
        QueryResult::Projected(rs) => rs.iter().map(|r| format!("{r:?}")).collect(),
        QueryResult::Raw(ir) => panic!("expected projected rows, got {} raw", ir.rows.len()),
    };
    out.sort();
    out
}

/// Run `q` and its opaque twin (`opaque` names the conjuncts to hide), both
/// unchecked so a query the checker rejects is still compared, and assert
/// they agree. Returns the rows.
fn same_answer(q: &str, conjuncts: &[&str]) -> Vec<String> {
    let mut twin = q.to_string();
    for c in conjuncts {
        assert!(twin.contains(c), "{c:?} not in {q:?}");
        twin = twin.replacen(c, &format!("({c} OR false)"), 1);
    }
    let g = graph();
    let a = sorted_rows(&g, &frogql::compile_query_unchecked(q).unwrap());
    let b = sorted_rows(&g, &frogql::compile_query_unchecked(&twin).unwrap());
    assert_eq!(a, b, "{q}\n  vs {twin}");
    a
}

fn proven_empty(q: &str) -> bool {
    let g = graph();
    let schema = infer_simple_schema(&g);
    frogql::compile_query_with_diagnostics_with(&schema, q)
        .unwrap_or_else(|e| panic!("{q}: {e}"))
        .guaranteed_empty
}

#[test]
fn where_conjuncts_teach_the_checker_like_inline_filters() {
    // Inline, the two values meet in the descriptors; now in WHERE too.
    assert!(proven_empty(
        "MATCH (t:T {k: 'a'}), (t:T {k: 3}) RETURN t.n"
    ));
    assert!(proven_empty(
        "MATCH (t:T) WHERE t.k = 'a' AND t.k = 3 RETURN t.n"
    ));
    assert!(proven_empty(
        "MATCH (t:T) WHERE 'a' = t.k AND t.k = 3 RETURN t.n"
    ));
    assert!(proven_empty(
        "MATCH (t:T) WHERE t.k IS STRING AND t.k IS INT RETURN t.n"
    ));
    // On an edge variable as well.
    assert!(proven_empty(
        "MATCH (a:T)-[e:R]->(b:T) WHERE e.w = 'x' AND e.w = 1 RETURN a.n"
    ));
    // Across clauses: the WHERE of the second clause is hoisted over both.
    assert!(proven_empty(
        "MATCH (t:T) WHERE t.k = 'a' MATCH (t)-[:R]->(s) WHERE t.k = 3 RETURN s.n"
    ));
}

#[test]
fn only_conjuncts_teach_the_checker() {
    // Neither side of an OR holds on every row it keeps.
    assert!(!proven_empty(
        "MATCH (t:T) WHERE (t.k = 'a' OR t.n = 1) AND t.k = 3 RETURN t.n"
    ));
    assert!(!proven_empty(
        "MATCH (t:T) WHERE NOT t.k = 'a' AND t.k = 3 RETURN t.n"
    ));
}

#[test]
fn lifting_never_changes_the_answer() {
    let rows = same_answer("MATCH (t:T) WHERE t.k = 'a' RETURN t.n", &["t.k = 'a'"]);
    assert_eq!(rows.len(), 1);
    same_answer("MATCH (t:T) WHERE t.k = 3 RETURN t.n", &["t.k = 3"]);
    same_answer(
        "MATCH (t:T) WHERE t.k IS STRING RETURN t.n",
        &["t.k IS STRING"],
    );
    same_answer(
        "MATCH (a:T)-[e:R]->(b:T) WHERE e.w = 'x' AND b.k = 3 RETURN a.n, b.n",
        &["e.w = 'x'", "b.k = 3"],
    );
    // Union arms: each arm binds `x`; rows from either arm are kept only
    // when the condition holds.
    same_answer(
        "MATCH (x:T)-[:R]->(y) | (y)-[:R]->(x:T) WHERE x.k = 'a' RETURN x.n, y.n",
        &["x.k = 'a'"],
    );
}

/// The WHERE of an OPTIONAL MATCH narrows the body's copy of a shared
/// variable, never the outer binding: every outer row survives.
#[test]
fn optional_where_keeps_the_outer_rows() {
    let rows = same_answer(
        "MATCH (t:T) OPTIONAL MATCH (t)-[:R]->(s) WHERE t.k = 'a' RETURN t.n, s.n",
        &["t.k = 'a'"],
    );
    let outer: std::collections::BTreeSet<String> = rows
        .iter()
        .map(|r| r.split(',').next().unwrap().to_string())
        .collect();
    assert_eq!(outer.len(), 4, "{rows:?}");
}

#[test]
fn exists_body_conditions_stay_in_the_body() {
    same_answer(
        "MATCH (t:T) WHERE EXISTS { MATCH (t)-[:R]->(s) WHERE t.k = 'a' } RETURN t.n",
        &["t.k = 'a'"],
    );
    same_answer(
        "MATCH (t:T) WHERE NOT EXISTS { MATCH (t)-[:R]->(s) WHERE s.k = 3 } RETURN t.n",
        &["s.k = 3"],
    );
}

/// Outside a repetition, a variable declared inside it denotes a list.
#[test]
fn group_variables_are_left_alone() {
    same_answer(
        "MATCH (a:T)-[e:R]->{1,2}(b) WHERE e.w = 'x' RETURN a.n, b.n",
        &["e.w = 'x'"],
    );
    // A filter inside the repetition still narrows the edge it filters.
    same_answer(
        "MATCH (a:T)-[e:R WHERE e.w = 'x']->{1,2}(b) RETURN a.n, b.n",
        &["e.w = 'x'"],
    );
}

/// Into a selective path, only the endpoints: an interior filter applies
/// after the shortest paths are chosen.
#[test]
fn selective_paths_take_only_endpoint_types() {
    same_answer(
        "MATCH p = ANY SHORTEST (a:T)-[:R]->(m)-[:R]->*(b) WHERE m.k = 3 RETURN a.n, b.n",
        &["m.k = 3"],
    );
    same_answer(
        "MATCH p = ANY SHORTEST (a:T)-[:R]->(m)-[:R]->*(b) WHERE a.k = 'a' RETURN a.n, b.n",
        &["a.k = 'a'"],
    );
}

/// The OPTIONAL bind-pushdown ran the body's join directly, which drops the
/// predicate of a top-level `Filter`: a WHERE the optimizer could not push
/// into a descriptor was ignored, and the body matched rows it excludes.
/// Found by the `(c OR false)` oracle above. Pinned against the global
/// left join the pushdown replaces.
#[test]
fn optional_pushdown_keeps_a_residual_where() {
    use frogql::runtime::cfg::RuntimeCfg;
    let g = graph();
    for q in [
        "MATCH (t:T) OPTIONAL MATCH (t)-[:R]->(s) WHERE (s.k = 'b' OR false) RETURN t.n, s.n",
        "MATCH (t:T) OPTIONAL MATCH (t)-[e:R]->(s) WHERE (e.w = 'y' OR s.n = 4) RETURN t.n, s.n",
        "MATCH (t:T) OPTIONAL MATCH (t)-[:R]->(s) WHERE s.n > t.n + 1 RETURN t.n, s.n",
    ] {
        let compiled = frogql::compile_query_unchecked(q).unwrap();
        let run = |pushdown: bool| {
            let rt = Runtime::new(&g);
            rt.set_cfg(RuntimeCfg {
                optional_pushdown: pushdown,
                ..RuntimeCfg::default()
            });
            let mut out: Vec<String> = match rt.run_query(&compiled, 0) {
                QueryResult::Projected(rs) => rs.iter().map(|r| format!("{r:?}")).collect(),
                QueryResult::Raw(_) => unreachable!(),
            };
            out.sort();
            out
        };
        assert_eq!(run(true), run(false), "{q}");
    }
}
