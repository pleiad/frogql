//! Path summaries change no verdict.
//!
//! `PathType::union` treats two alternatives that agree on first node, last
//! node and length as one (see its doc comment for why that is exact). This
//! file pins the claim: every query below is checked twice, once as the
//! checker runs and once under `with_full_paths`, which compares
//! alternatives structurally and lets an `Edge` sit on a union, the checker
//! as it was before summaries. The verdict, the errors and the warnings must
//! agree. Schemas carry `★` labels and `★` property types, since imprecision
//! is what makes distinct sequences share a summary.

use std::collections::BTreeMap;

use proptest::prelude::*;

use frogql::elaborate::elaborate_query;
use frogql::parser::parse_query;
use frogql::typing::checker::Typechecker;
use frogql::typing::descriptor_type::DescriptorType;
use frogql::typing::label_type::LabelType;
use frogql::typing::path_type::{with_full_paths, PathType};
use frogql::typing::property_type::PropertyType;
use frogql::typing::simple_type::SimpleType;
use frogql::typing::variable_type::{Schema, VariableType};

#[derive(Debug, PartialEq)]
struct Outcome {
    ok: bool,
    empty: bool,
    errors: Vec<String>,
    warnings: Vec<String>,
}

fn outcome(schema: &Schema, query: &str) -> Option<Outcome> {
    let q = elaborate_query(parse_query(query).ok()?);
    let mut tc = Typechecker::new(schema.clone());
    let r = tc.check_query(&q);
    let mut errors = tc.errors.clone();
    let mut warnings = tc.warnings.clone();
    errors.sort();
    warnings.sort();
    Some(Outcome {
        ok: r.ok,
        empty: r.empty,
        errors,
        warnings,
    })
}

fn alternatives(p: &PathType) -> usize {
    match p {
        PathType::Union(a, b) => alternatives(a) + alternatives(b),
        PathType::Zero => 0,
        _ => 1,
    }
}

fn label(l: Option<char>) -> LabelType {
    match l {
        Some(c) => LabelType::Label(c.to_string()),
        None => LabelType::Star,
    }
}

#[derive(Debug, Clone, Copy)]
enum Ty {
    Int,
    Str,
    Star,
}

impl Ty {
    fn simple(self) -> SimpleType {
        match self {
            Ty::Int => SimpleType::Z,
            Ty::Str => SimpleType::S,
            Ty::Star => SimpleType::Star,
        }
    }
}

type NodeSpec = (Option<char>, Vec<(char, Ty)>, bool);
type EdgeSpec = (Option<char>, usize, usize, bool);

fn build_schema(nodes: &[NodeSpec], edges: &[EdgeSpec]) -> Schema {
    let node = |i: usize| {
        let (l, props, closed) = &nodes[i % nodes.len()];
        let m: BTreeMap<String, SimpleType> = props
            .iter()
            .map(|(k, t)| (k.to_string(), t.simple()))
            .collect();
        let props = if *closed {
            PropertyType::Closed(m)
        } else {
            PropertyType::Open(m)
        };
        VariableType::Node(DescriptorType::new(label(*l), props))
    };
    let ns = (0..nodes.len()).map(node).collect();
    let es = edges
        .iter()
        .map(|(l, s, t, directed)| {
            let desc = DescriptorType::new(label(*l), PropertyType::Closed(BTreeMap::new()));
            let (left, right) = (Box::new(node(*s)), Box::new(node(*t)));
            if *directed {
                VariableType::EdgeDirectional { desc, left, right }
            } else {
                VariableType::EdgeNonDirectional { desc, left, right }
            }
        })
        .collect();
    Schema::from_parts(ns, es)
}

fn arb_label() -> impl Strategy<Value = Option<char>> {
    prop_oneof![
        Just(None),
        prop::sample::select(vec!['A', 'B', 'C']).prop_map(Some)
    ]
}

fn arb_ty() -> impl Strategy<Value = Ty> {
    prop_oneof![Just(Ty::Int), Just(Ty::Str), Just(Ty::Star)]
}

fn arb_schema() -> impl Strategy<Value = Schema> {
    let node = (
        arb_label(),
        prop::collection::vec((prop::sample::select(vec!['a', 'b']), arb_ty()), 0..3),
        any::<bool>(),
    );
    (prop::collection::vec(node, 1..5), 0usize..64).prop_flat_map(|(nodes, _)| {
        let n = nodes.len();
        let edge = (arb_label(), 0..n, 0..n, any::<bool>());
        (Just(nodes), prop::collection::vec(edge, 1..6))
            .prop_map(|(nodes, edges)| build_schema(&nodes, &edges))
    })
}

/// One node pattern: a variable from a small pool (so chains share
/// variables), an optional label, an optional property filter.
fn arb_node() -> impl Strategy<Value = String> {
    (
        prop::sample::select(vec!["x", "y", "z", ""]),
        prop::sample::select(vec!["", ":A", ":B", ":C"]),
        prop::sample::select(vec!["", " {a: 1}", " {b: 's'}"]),
    )
        .prop_map(|(v, l, p)| format!("({v}{l}{p})"))
}

fn arb_edge() -> impl Strategy<Value = String> {
    (
        prop::sample::select(vec!["", ":A", ":B", ":C"]),
        0usize..4,
        prop::sample::select(vec!["", "", "{1,2}"]),
    )
        .prop_map(|(l, kind, rep)| {
            let e = match kind {
                0 => format!("-[{l}]->"),
                1 => format!("<-[{l}]-"),
                2 => format!("~[{l}]~"),
                _ => format!("-[{l}]-"),
            };
            format!("{e}{rep}")
        })
}

fn arb_chain() -> impl Strategy<Value = String> {
    (
        arb_node(),
        prop::collection::vec((arb_edge(), arb_node()), 1..5),
    )
        .prop_map(|(n0, rest)| {
            let mut s = n0;
            for (e, n) in rest {
                s.push_str(&e);
                s.push_str(&n);
            }
            s
        })
}

fn arb_query() -> impl Strategy<Value = String> {
    (
        prop::collection::vec(arb_chain(), 1..3),
        prop::sample::select(vec!["", "MATCH ", "OPTIONAL MATCH "]),
        arb_chain(),
        prop::sample::select(vec!["", " WHERE x.a = 1", " WHERE x.b IS STRING"]),
    )
        .prop_map(|(chains, second, more, filter)| {
            let mut q = format!("MATCH {}{filter}", chains.join(", "));
            if !second.is_empty() {
                q.push(' ');
                q.push_str(second);
                q.push_str(&more);
            }
            q
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn summaries_change_no_verdict(schema in arb_schema(), query in arb_query()) {
        let summarized = outcome(&schema, &query);
        prop_assert!(summarized.is_some(), "does not parse: {}", query);
        let full = with_full_paths(|| outcome(&schema, &query));
        prop_assert_eq!(summarized, full, "query: {}", query);
    }
}

/// The point of the summary: four node types that a `★` label lets every
/// step reach, and a three-edge chain, so 4⁴ sequences of node types.
/// Summaries keep one alternative per (first, last) pair, at most 16.
#[test]
fn summaries_bound_the_alternatives() {
    let nodes: Vec<NodeSpec> = (0..4)
        .map(|i| {
            (
                None,
                vec![(['a', 'b'][i % 2], [Ty::Int, Ty::Str][i / 2])],
                true,
            )
        })
        .collect();
    let mut edges = Vec::new();
    for s in 0..4 {
        for t in 0..4 {
            edges.push((None, s, t, true));
        }
    }
    let schema = build_schema(&nodes, &edges);
    let q = elaborate_query(parse_query("MATCH (a)-[]->(b)-[]->(c)-[]->(d)").unwrap());
    let summarized = Typechecker::new(schema.clone()).check_query(&q);
    let full = with_full_paths(|| Typechecker::new(schema.clone()).check_query(&q));
    assert_eq!(summarized.empty, full.empty);
    assert!(
        alternatives(&summarized.path) <= 16,
        "{} alternatives",
        alternatives(&summarized.path)
    );
}
