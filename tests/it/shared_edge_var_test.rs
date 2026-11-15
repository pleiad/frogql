//! An edge variable named twice binds one edge.
//!
//! `MATCH ()-[e]->(), ()-[e]->()` must agree with
//! `MATCH ()-[e]->(), ()-[f]->() WHERE e = f`. On the LTJ path it did not:
//! the search binds node variables only and picks each triple's edge at the
//! base case, so the two `e`s were chosen independently and the query
//! returned every pair of edges (36 rows on a 6-edge graph, against 6). The
//! hash join already unified edge variables, so the answer depended on
//! which strategy ran: the same clauses as `MATCH … OPTIONAL MATCH …` were
//! right. Node variables were never affected, since LTJ joins on them.
//!
//! Each case here is checked against its `WHERE e = f` twin as a bag, and
//! two are also anchored to a count worked out by hand.

use frogql::compile_query;
use frogql::model::graph::MemoryGraphStore;
use frogql::runtime::cfg::RuntimeCfg;
use frogql::runtime::engine::Runtime;
use frogql::runtime::result::QueryResult;

/// Parallel edges (ad1, ad2), a self-loop (cc), a reciprocal pair (ab, ba),
/// an undirected edge (de) and a second label (bcS). Seven directed edges.
fn rich() -> MemoryGraphStore {
    let json = r#"{
      "nodes": [
        {"id": "a", "labels": ["N"], "props": {"id": 0}},
        {"id": "b", "labels": ["N"], "props": {"id": 1}},
        {"id": "c", "labels": ["N"], "props": {"id": 2}},
        {"id": "d", "labels": ["N"], "props": {"id": 3}},
        {"id": "e", "labels": ["N"], "props": {"id": 4}}
      ],
      "edges": [
        {"id": "ab", "labels": ["R"], "props": {"k": 0}, "endpoints": ["a", "b"], "directionality": "->"},
        {"id": "ba", "labels": ["R"], "props": {"k": 1}, "endpoints": ["b", "a"], "directionality": "->"},
        {"id": "bc", "labels": ["R"], "props": {"k": 2}, "endpoints": ["b", "c"], "directionality": "->"},
        {"id": "cc", "labels": ["R"], "props": {"k": 3}, "endpoints": ["c", "c"], "directionality": "->"},
        {"id": "ad1", "labels": ["R"], "props": {"k": 4}, "endpoints": ["a", "d"], "directionality": "->"},
        {"id": "ad2", "labels": ["R"], "props": {"k": 5}, "endpoints": ["a", "d"], "directionality": "->"},
        {"id": "de", "labels": ["R"], "props": {"k": 6}, "endpoints": ["d", "e"], "directionality": "~~"},
        {"id": "bcS", "labels": ["S"], "props": {"k": 7}, "endpoints": ["b", "c"], "directionality": "->"}
      ]
    }"#;
    MemoryGraphStore::from_json_str(json).unwrap()
}

/// The rows of `q` as a sorted bag. `anydir_ltj` off sends any-direction
/// patterns to the hash-join fallback instead of the mirrored LTJ.
fn run(q: &str, anydir_ltj: bool) -> Vec<String> {
    let g = rich();
    let rt = Runtime::new(&g);
    rt.set_cfg(RuntimeCfg {
        anydir_ltj,
        ..RuntimeCfg::default()
    });
    let query = compile_query(q).unwrap_or_else(|e| panic!("{q}: {e}"));
    let rows = match rt.run_query(&query, 0) {
        QueryResult::Projected(r) => r,
        other => panic!("expected projected rows for {q}, got {other:?}"),
    };
    let mut keys: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
    keys.sort();
    keys
}

/// `shared` names an edge variable twice; `twin` names a second one and
/// equates the two. Both must return the same bag, on both strategies.
fn assert_twins(shared: &str, twin: &str) {
    for anydir_ltj in [true, false] {
        let a = run(shared, anydir_ltj);
        let b = run(twin, anydir_ltj);
        assert_eq!(
            a,
            b,
            "anydir_ltj={anydir_ltj}\n  {shared}\n    -> {} rows\n  {twin}\n    -> {} rows",
            a.len(),
            b.len()
        );
    }
}

#[test]
fn comma_join_binds_one_edge() {
    assert_twins(
        "MATCH (x)-[e]->(y), (z)-[e]->(w) RETURN x.id, y.id, z.id, w.id, e.k",
        "MATCH (x)-[e]->(y), (z)-[f]->(w) WHERE e = f RETURN x.id, y.id, z.id, w.id, e.k",
    );
    // One row per directed edge: the undirected one does not match `->`.
    assert_eq!(
        run("MATCH ()-[e]->(), ()-[e]->() RETURN e.k", true).len(),
        7
    );
}

#[test]
fn two_match_clauses_bind_one_edge() {
    // Without OPTIONAL the chain collapses into one join and reaches LTJ.
    assert_twins(
        "MATCH (x)-[e]->(y) MATCH (z)-[e]->(w) RETURN x.id, w.id, e.k",
        "MATCH (x)-[e]->(y) MATCH (z)-[f]->(w) WHERE e = f RETURN x.id, w.id, e.k",
    );
}

#[test]
fn concatenation_binds_one_edge() {
    assert_twins(
        "MATCH (x)-[e]->(y)-[e]->(z) RETURN x.id, z.id, e.k",
        "MATCH (x)-[e]->(y)-[f]->(z) WHERE e = f RETURN x.id, z.id, e.k",
    );
    // Only a self-loop can follow itself.
    assert_eq!(run("MATCH (x)-[e]->(y)-[e]->(z) RETURN e.k", true).len(), 1);
}

#[test]
fn parallel_edges_are_not_paired_with_each_other() {
    // Same endpoints on both sides, so only the edge distinguishes ad1
    // from ad2: two rows for (a, d), not four.
    assert_twins(
        "MATCH (x)-[e]->(y), (y)<-[e]-(x) RETURN x.id, y.id, e.k",
        "MATCH (x)-[e]->(y), (y)<-[f]-(x) WHERE e = f RETURN x.id, y.id, e.k",
    );
}

#[test]
fn three_uses_bind_one_edge() {
    assert_twins(
        "MATCH ()-[e]->(), ()-[e]->(), ()-[e]->() RETURN e.k",
        "MATCH ()-[e]->(), ()-[f]->(), ()-[g]->() WHERE e = f AND f = g RETURN e.k",
    );
}

#[test]
fn undirected_edges_bind_one_edge() {
    assert_twins(
        "MATCH (x)~[e]~(y), (z)~[e]~(w) RETURN x.id, y.id, z.id, w.id, e.k",
        "MATCH (x)~[e]~(y), (z)~[f]~(w) WHERE e = f RETURN x.id, y.id, z.id, w.id, e.k",
    );
}

#[test]
fn any_direction_edges_bind_one_edge() {
    // Mirrored LTJ when `anydir_ltj` is on, hash join when it is off; the
    // self-loop is listed once per sense and keeps that multiplicity.
    assert_twins(
        "MATCH (x)-[e]-(y), (z)-[e]-(w) RETURN x.id, y.id, z.id, w.id, e.k",
        "MATCH (x)-[e]-(y), (z)-[f]-(w) WHERE e = f RETURN x.id, y.id, z.id, w.id, e.k",
    );
}

#[test]
fn mixed_directions_bind_one_edge() {
    // A directed and an any-direction use of the same edge: two indexes,
    // one edge id space.
    assert_twins(
        "MATCH (x)-[e]->(y), (z)-[e]-(w) RETURN x.id, y.id, z.id, w.id, e.k",
        "MATCH (x)-[e]->(y), (z)-[f]-(w) WHERE e = f RETURN x.id, y.id, z.id, w.id, e.k",
    );
}

#[test]
fn conflicting_labels_match_nothing() {
    // No edge is both R and S.
    assert_twins(
        "MATCH ()-[e:R]->(), ()-[e:S]->() RETURN e.k",
        "MATCH ()-[e:R]->(), ()-[f:S]->() WHERE e = f RETURN e.k",
    );
    assert!(run("MATCH ()-[e:R]->(), ()-[e:S]->() RETURN e.k", true).is_empty());
}
