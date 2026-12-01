//! Emptiness that only the outer environment proves.
//!
//! (Texists) types an existential body under the outer environment Γ, and
//! the optional equation after the query-emptiness theorem lets an
//! OPTIONAL MATCH whose body is empty under Γ bind its new variables to
//! null without running. The checker always computed both verdicts under
//! Γ, then dropped them: the EXISTS fold re-checked the body alone, from
//! the empty environment, and nothing used the optional verdict. A body
//! empty only because Γ refines an outer variable was left to the
//! evaluator. Now the checker marks what it proved and the optimizer and
//! the runtime act on the marks.
//!
//! What Γ adds is what the rules let it add. (Tnode) types a variable from
//! its own pattern and (Tcat) meets environments, so an adjacent edge
//! never refines a variable: `f : Tag` outside does not empty
//! `(f)-[:workAt]->(c)` inside, though only persons work. Γ empties a
//! body when it clashes with the body's own type for a shared variable,
//! and it lets a body whose WHERE names an outer variable be checked at
//! all (alone, that variable is unbound and the check gives up).
//!
//! Every query is also run unchecked: a rewrite must not change rows.

use frogql::model::graph::MemoryGraphStore;
use frogql::runtime::engine::Runtime;
use frogql::runtime::result::QueryResult;
use frogql::syntax::query::{MatchStatement, Query};
use frogql::typing::inference::infer_simple_schema;

/// Only persons work at companies; tags carry no edge at all.
fn graph() -> MemoryGraphStore {
    MemoryGraphStore::from_json_str(
        r#"{
          "nodes": [
            {"id":"p1","labels":["Person"],"props":{"name":"ada"}},
            {"id":"p2","labels":["Person"],"props":{"name":"bob"}},
            {"id":"c1","labels":["Company"],"props":{"name":"acme"}},
            {"id":"t1","labels":["Tag"],"props":{"name":"rust"}},
            {"id":"t2","labels":["Tag"],"props":{"name":"gql"}}
          ],
          "edges": [
            {"id":"w1","labels":["workAt"],"props":{},"endpoints":["p1","c1"],"directionality":"->"}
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

/// Compile `q` against the inferred schema, check that the rewrite left the
/// answer alone, and return the compiled query and its rows.
fn compile_and_compare(q: &str) -> (Query, Vec<String>) {
    let g = graph();
    let schema = infer_simple_schema(&g);
    let checked = frogql::compile_query_with_diagnostics_with(&schema, q)
        .unwrap_or_else(|e| panic!("{q}: {e}"))
        .query;
    let unchecked = frogql::compile_query_unchecked(q).unwrap();
    let a = sorted_rows(&g, &checked);
    assert_eq!(
        a,
        sorted_rows(&g, &unchecked),
        "{q}: the rewrite changed the answer"
    );
    (checked, a)
}

fn has_existential(q: &Query) -> bool {
    let text = format!("{q}");
    text.contains("EXISTS")
}

#[test]
fn exists_folds_when_only_the_outer_type_empties_the_body() {
    // Alone, `(f:Person)-[:workAt]->(c)` matches; with `f : Tag` it cannot.
    let (q, rows) = compile_and_compare(
        "MATCH (f:Tag) WHERE EXISTS { MATCH (f:Person)-[:workAt]->(c) } RETURN f.name",
    );
    assert!(!has_existential(&q), "EXISTS should fold to false: {q}");
    assert!(rows.is_empty());

    let (q, rows) = compile_and_compare(
        "MATCH (f:Tag) WHERE NOT EXISTS { MATCH (f:Person)-[:workAt]->(c) } RETURN f.name",
    );
    assert!(!has_existential(&q), "NOT EXISTS should fold to true: {q}");
    assert_eq!(rows.len(), 2);
}

/// A body whose WHERE names an outer variable cannot be checked alone:
/// the variable is unbound there. Under Γ it can, and this one is empty.
#[test]
fn exists_folds_a_correlated_body_empty_on_its_own() {
    let (q, rows) = compile_and_compare(
        "MATCH (p:Person) WHERE EXISTS { MATCH (t:Tag)-[:workAt]->(c) WHERE t.name = p.name } \
         RETURN p.name",
    );
    assert!(!has_existential(&q), "EXISTS should fold to false: {q}");
    assert!(rows.is_empty());
}

#[test]
fn exists_stays_when_the_outer_type_admits_a_match() {
    let (q, rows) = compile_and_compare(
        "MATCH (f:Person) WHERE EXISTS { MATCH (f)-[:workAt]->(c) } RETURN f.name",
    );
    assert!(has_existential(&q), "nothing to fold here: {q}");
    assert_eq!(rows.len(), 1);

    // An edge does not refine `f` (see the module comment): no fold, and
    // the evaluator finds no match.
    let (q, rows) = compile_and_compare(
        "MATCH (f:Tag) WHERE EXISTS { MATCH (f)-[:workAt]->(c) } RETURN f.name",
    );
    assert!(has_existential(&q), "{q}");
    assert!(rows.is_empty());
}

/// The fold of a body that is empty on its own still happens, as before.
#[test]
fn exists_still_folds_a_body_empty_on_its_own() {
    let (q, _) = compile_and_compare(
        "MATCH (f:Person) WHERE EXISTS { MATCH (f)-[:workAt]->(t:Tag) } RETURN f.name",
    );
    assert!(!has_existential(&q), "{q}");
}

fn optional_marks(q: &Query) -> Vec<bool> {
    q.matches
        .iter()
        .filter_map(|m| match m {
            MatchStatement::Optional { known_empty, .. } => Some(*known_empty),
            MatchStatement::Simple { .. } => None,
        })
        .collect()
}

#[test]
fn optional_body_empty_under_the_outer_type_binds_null() {
    // Empty on its own: no workAt edge reaches a Tag.
    let (q, rows) = compile_and_compare(
        "MATCH (p:Person) OPTIONAL MATCH (p)-[:workAt]->(t:Tag) RETURN p.name, t.name",
    );
    assert_eq!(optional_marks(&q), vec![true]);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.contains("Null")), "{rows:?}");

    // Empty only because the earlier clause makes `f` a Tag.
    let (q, rows) = compile_and_compare(
        "MATCH (f:Tag) OPTIONAL MATCH (f:Person)-[:workAt]->(c) RETURN f.name, c.name",
    );
    assert_eq!(optional_marks(&q), vec![true]);
    assert_eq!(rows.len(), 2);
}

#[test]
fn optional_body_that_can_match_still_runs() {
    let (q, rows) = compile_and_compare(
        "MATCH (p:Person) OPTIONAL MATCH (p)-[:workAt]->(c:Company) RETURN p.name, c.name",
    );
    assert_eq!(optional_marks(&q), vec![false]);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|r| r.contains("acme")), "{rows:?}");
}
