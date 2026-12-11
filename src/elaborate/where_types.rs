//! Record in descriptors the property types a `WHERE` condition forces.
//!
//! The checker learns the type of an element from its descriptor alone. A
//! condition leaves the environment unchanged — rules (Tcon) and (Tfail) of
//! the calculus only empty the path when the condition cannot be Boolean —
//! so `(x:L) WHERE x.k = 'a'` told the checker less than the equivalent
//! `(x:L {k: 'a'})`, whose lowering already records `k : str` in the
//! descriptor (`lower_node_or_edge`). On LDBC, where `Tag.name` is
//! `str | int`, `(t:Tag {name: 'a'}) WHERE t.name > 5` was proven empty and
//! `(t:Tag) WHERE t.name = 'a' AND t.name > 5` ran.
//!
//! This pass closes that gap. For every filter, each top-level conjunct
//! `x.k = <literal>` (either side) or `x.k IS T` narrows the type of `k` in
//! the descriptor of every element pattern that binds `x` inside the
//! filtered pattern, by a meet. **The condition stays**: the descriptor
//! only says what the condition already requires, so a row the descriptor
//! rejects is a row the condition rejects, and the answer cannot change.
//!
//! Each limit below is what keeps that last sentence true:
//!
//! - **Top-level conjuncts only.** Under `OR` or `NOT`, a condition does not
//!   hold on every row that survives the filter.
//! - **A type that admits null is skipped.** `x.k IS STRING | NULL` holds
//!   for an element without `k`; a descriptor typing `k` would say less
//!   about such an element than the condition does, so it is left alone. A
//!   literal's type never admits null, and the null literal contributes
//!   nothing (`literal_property_type`).
//! - **Only element patterns inside the filtered pattern.** The filter's
//!   scope is its own pattern, so the `WHERE` of an `OPTIONAL MATCH` or of
//!   an `EXISTS` body narrows the body's copy of a shared variable and never
//!   the outer binding — narrowing the outer one would drop the rows the
//!   optional clause must keep with nulls.
//! - **Not into a repetition** (`Repeat`, `Questioned`). Outside one, a
//!   variable declared inside it denotes the list of its bindings (group
//!   degree, ISO §4.11.5), not one element. A filter *inside* the
//!   repetition is still lifted, into the body it filters.
//! - **Into a selective `Selected` pattern only at its endpoints.**
//!   Selection ranks the paths of each `(first, last)` partition, so
//!   dropping an endpoint drops a whole partition — which the filter would
//!   do after selection anyway — while dropping an interior node changes
//!   which path is shortest. A mode-only prefix (`TRAIL`, ...) ranks
//!   nothing and admits every variable. Same rule as the optimizer's
//!   boundary pushdown.
//! - **A closed record gains no key.** A closed descriptor says the element
//!   has exactly the keys it lists; adding one would *admit* elements the
//!   original rejects. A listed key is narrowed; an unlisted one already
//!   reads as null, so the condition on it can never hold anyway.
//!
//! The optimizer's type-predicate pushdown (`optimizer::pushdown`) moves
//! `x.k IS T` into the descriptor too, but it runs after the checker, for
//! the runtime's benefit; this pass runs before it, for the checker's.

use std::collections::{HashMap, HashSet};

use super::literal_property_type;
use crate::model::value::Value;
use crate::syntax::descriptor::Descriptor;
use crate::syntax::expr::{BinOp, Expr};
use crate::syntax::path_pattern::PathPattern;
use crate::syntax::path_prefix::PathSearch;
use crate::syntax::query::{MatchStatement, Query};
use crate::typing::checker::boundary_node_vars;
use crate::typing::property_type::PropertyType;
use crate::typing::simple_type::SimpleType;

/// Variable → the `(key, type)` pairs its descriptors must meet.
type Constraints = HashMap<String, Vec<(String, SimpleType)>>;

/// Lift the types every clause's filters force. Subquery bodies are
/// handled when `elaborate_query` elaborates them.
pub fn lift_query(mut q: Query) -> Query {
    for m in &mut q.matches {
        match m {
            MatchStatement::Simple { pattern } | MatchStatement::Optional { pattern, .. } => {
                lift(pattern)
            }
        }
    }
    q
}

fn lift(p: &mut PathPattern) {
    match p {
        PathPattern::Filter(inner, cond) => {
            lift(inner);
            let c = constraints(cond);
            if !c.is_empty() {
                narrow_in(inner, &c);
            }
        }
        PathPattern::Concat(a, b) | PathPattern::Join(a, b) | PathPattern::Union(a, b) => {
            lift(a);
            lift(b);
        }
        PathPattern::Repeat { pattern, .. }
        | PathPattern::Questioned(pattern)
        | PathPattern::Selected { pattern, .. }
        | PathPattern::Named { pattern, .. } => lift(pattern),
        PathPattern::Node(_)
        | PathPattern::EdgeRight(_)
        | PathPattern::EdgeLeft(_)
        | PathPattern::EdgeUndirected(_)
        | PathPattern::EdgeAnyDirection(_) => {}
    }
}

/// The types the top-level conjuncts of `cond` force on properties.
fn constraints(cond: &Expr) -> Constraints {
    let mut conjuncts = Vec::new();
    flatten_and(cond, &mut conjuncts);
    let mut out: Constraints = HashMap::new();
    for c in conjuncts {
        if let Some((var, attr, ty)) = forced_type(c) {
            out.entry(var).or_default().push((attr, ty));
        }
    }
    out
}

fn flatten_and<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match e {
        Expr::Binop {
            op: BinOp::And,
            left,
            right,
        } => {
            flatten_and(left, out);
            flatten_and(right, out);
        }
        other => out.push(other),
    }
}

/// `x.k = <literal>`, `<literal> = x.k`, or `x.k IS T`, with a type that
/// does not admit null.
fn forced_type(e: &Expr) -> Option<(String, String, SimpleType)> {
    let Expr::Binop { op, left, right } = e else {
        return None;
    };
    let (var, attr, ty) = match (op, left.as_ref(), right.as_ref()) {
        (BinOp::Eq, Expr::AttrLookup { var, attr }, lit)
        | (BinOp::Eq, lit, Expr::AttrLookup { var, attr }) => {
            (var, attr, literal_property_type(lit)?)
        }
        (BinOp::Is, Expr::AttrLookup { var, attr }, Expr::Type(t)) => (var, attr, t.clone()),
        _ => return None,
    };
    if Expr::value_is_type(&Value::Null, &ty) {
        return None;
    }
    Some((var.clone(), attr.clone(), ty))
}

/// Narrow the descriptors of the element patterns inside `p` that bind a
/// constrained variable, at the positions the module doc allows.
fn narrow_in(p: &mut PathPattern, c: &Constraints) {
    match p {
        PathPattern::Node(d)
        | PathPattern::EdgeRight(d)
        | PathPattern::EdgeLeft(d)
        | PathPattern::EdgeUndirected(d)
        | PathPattern::EdgeAnyDirection(d) => narrow_descriptor(d, c),
        PathPattern::Concat(a, b) | PathPattern::Join(a, b) | PathPattern::Union(a, b) => {
            narrow_in(a, c);
            narrow_in(b, c);
        }
        PathPattern::Filter(inner, _) | PathPattern::Named { pattern: inner, .. } => {
            narrow_in(inner, c)
        }
        PathPattern::Repeat { .. } | PathPattern::Questioned(_) => {}
        PathPattern::Selected { prefix, pattern } => {
            if prefix.search == PathSearch::All {
                narrow_in(pattern, c);
            } else {
                let (first, last) = boundary_node_vars(pattern);
                let ends: HashSet<String> = first.into_iter().chain(last).collect();
                let kept: Constraints = c
                    .iter()
                    .filter(|(v, _)| ends.contains(*v))
                    .map(|(v, ts)| (v.clone(), ts.clone()))
                    .collect();
                if !kept.is_empty() {
                    narrow_in(pattern, &kept);
                }
            }
        }
    }
}

fn narrow_descriptor(d: &mut Option<Descriptor>, c: &Constraints) {
    let Some(d) = d else { return };
    let Some(var) = &d.var else { return };
    let Some(types) = c.get(var) else { return };
    for (attr, ty) in types {
        match &mut d.dtype.props {
            PropertyType::Open(m) => {
                let cur = m.get(attr).cloned().unwrap_or(SimpleType::Star);
                m.insert(attr.clone(), SimpleType::meet(&cur, ty));
            }
            PropertyType::Closed(m) => {
                if let Some(cur) = m.get_mut(attr) {
                    *cur = SimpleType::meet(cur, ty);
                }
            }
            PropertyType::Zero => {}
        }
    }
}
