//! Folding pass for `EXISTS` / `NOT EXISTS` predicates whose body is
//! statically empty.
//!
//! Mirrors the rewrite rules `ExistsEmpty` and `NotExistsEmpty` from the
//! type-system extension: when the typechecker proves the body
//! unsatisfiable, the predicate collapses to a literal — `false` for
//! `Exists`, `true` for `NotExists`. The pass walks every `Expr` in the
//! query (WHERE filters, GROUP BY, RETURN, and recursively the bodies
//! of nested existentials) and rewrites in place.
//!
//! The verdict comes from the type checker's (Texists) check, which types
//! the body under its outer environment Γ: `lib::compile_parsed` copies it
//! onto the body as `Query::match_known_empty` before optimizing, since
//! this pass has no Γ of its own. A body empty only because Γ refines an
//! outer variable (`MATCH (f:Tag) WHERE EXISTS { MATCH (f)-[:workAt]->(c) }`
//! when only persons work) therefore folds. Until 2026-12 the pass
//! re-checked the body alone, from the empty environment, and missed that
//! case. The isolated check remains as a fallback for a query compiled
//! without the checker (`compile_query_unchecked`), where no verdict was
//! recorded.

use crate::model::value::Value;
use crate::syntax::expr::Expr;
use crate::syntax::path_pattern::PathPattern;
use crate::syntax::query::{MatchStatement, Query, ReturnItem};
use crate::typing::checker::Typechecker;
use crate::typing::variable_type::Schema;

/// Walk every `Expr` reachable from `q` and fold empty existentials.
/// Recurses into the body of each existential so deeply-nested
/// predicates are folded bottom-up; an inner constant cannot itself
/// drive the outer body to empty (the typechecker only tracks pattern
/// shape, not literal-Boolean propagation), but the recursion still
/// shrinks the AST.
pub fn fold_empty_existentials(q: &mut Query, schema: &Schema) {
    walk_query(q, &mut |e| fold_one(e, schema));
}

/// Call `f` on the body of every EXISTS / NOT EXISTS reachable from `q`,
/// the bodies of nested ones included. `lib::compile_parsed` uses it to
/// copy the checker's verdicts onto the bodies.
pub fn for_each_existential_body(q: &mut Query, f: &mut dyn FnMut(&mut Query)) {
    walk_query(q, &mut |e| {
        if let Expr::Exists { body } | Expr::NotExists { body } = e {
            f(body);
        }
    });
}

/// Visit every `Expr` reachable from `q` (WHERE filters, GROUP BY,
/// RETURN, and the bodies of subqueries), children before parents.
fn walk_query(q: &mut Query, f: &mut dyn FnMut(&mut Expr)) {
    for m in &mut q.matches {
        let pattern = match m {
            MatchStatement::Simple { pattern, .. } | MatchStatement::Optional { pattern, .. } => {
                pattern
            }
        };
        walk_pattern(pattern, f);
    }
    if let Some(group_by) = &mut q.group_by {
        for e in group_by {
            walk_expr(e, f);
        }
    }
    if let Some(returns) = &mut q.returns {
        for item in returns {
            // `walk_expr` descends into `Expr::Agg`'s argument itself,
            // so a bare aggregate needs no arm of its own.
            let ReturnItem::Expr { expr, .. } = item;
            walk_expr(expr, f);
        }
    }
}

fn walk_pattern(p: &mut PathPattern, f: &mut dyn FnMut(&mut Expr)) {
    match p {
        PathPattern::Filter(inner, expr) => {
            walk_pattern(inner, f);
            walk_expr(expr, f);
        }
        PathPattern::Concat(p1, p2) | PathPattern::Union(p1, p2) | PathPattern::Join(p1, p2) => {
            walk_pattern(p1, f);
            walk_pattern(p2, f);
        }
        PathPattern::Repeat { pattern, .. }
        | PathPattern::Questioned(pattern)
        | PathPattern::Selected { pattern, .. }
        | PathPattern::Named { pattern, .. } => {
            walk_pattern(pattern, f);
        }
        PathPattern::Node(_)
        | PathPattern::EdgeRight(_)
        | PathPattern::EdgeLeft(_)
        | PathPattern::EdgeUndirected(_)
        | PathPattern::EdgeAnyDirection(_) => {}
    }
}

fn walk_expr(e: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    // Recurse into children first so any nested existentials are
    // folded before the parent decides on its own body.
    match e {
        Expr::Exists { body } | Expr::NotExists { body } => {
            walk_query(body, f);
        }
        Expr::Binop { left, right, .. } => {
            walk_expr(left, f);
            walk_expr(right, f);
        }
        Expr::Unop { operand, .. } | Expr::IsNull { operand, .. } => {
            walk_expr(operand, f);
        }
        Expr::FieldAccess { base, .. } => {
            walk_expr(base, f);
        }
        Expr::Coalesce(args) | Expr::Call { args, .. } => {
            for a in args {
                walk_expr(a, f);
            }
        }
        Expr::Record { fields } => {
            for (_, ex) in fields {
                walk_expr(ex, f);
            }
        }
        // A VALUE subquery body may itself contain existentials; recurse
        // into its WHERE / RETURN exprs by walking the body's query.
        Expr::ValueSubquery { body } => {
            walk_query(body, f);
        }
        // An aggregate's inner expr could syntactically contain an
        // existential; recurse so it is folded too.
        Expr::Agg(agg) => {
            if let crate::syntax::query::Aggregator::GeneralSet { expr, .. } = agg.as_mut() {
                walk_expr(expr, f);
            }
        }
        Expr::Case {
            branches,
            else_expr,
        } => {
            for (cond, value) in branches {
                walk_expr(cond, f);
                walk_expr(value, f);
            }
            if let Some(value) = else_expr {
                walk_expr(value, f);
            }
        }
        Expr::ListComprehension {
            source,
            filter,
            body,
            ..
        } => {
            walk_expr(source, f);
            if let Some(cond) = filter {
                walk_expr(cond, f);
            }
            walk_expr(body, f);
        }
        Expr::Const(_) | Expr::Var(_) | Expr::AttrLookup { .. } | Expr::Type(_) => {}
    }
    f(e);
}

/// Fold one existential whose body is known empty.
fn fold_one(e: &mut Expr, schema: &Schema) {
    // Decide and rewrite. The two reads of `e` are sequential — the
    // immutable read in `match` ends before the assignment.
    let is_empty = match e {
        // The checker's verdict under the outer environment.
        Expr::Exists { body } | Expr::NotExists { body } if body.match_known_empty => true,
        // No verdict: check the body alone (compiled without the checker).
        Expr::Exists { body } | Expr::NotExists { body } => {
            let mut tc = Typechecker::new(schema.clone());
            let empty = tc.check_query(body).empty;
            // Only fold when emptiness is proven for a *self-contained*
            // body. Unbound-variable errors mean the body is correlated to
            // an outer scope (e.g. `WHERE x.id = a.id` referencing an outer
            // `a`); its emptiness cannot be decided here without binding the
            // correlation, so leave it for the runtime. Schema-driven
            // emptiness (an absent label, incompatible property types)
            // produces no such error and still folds.
            empty && tc.errors.is_empty()
        }
        _ => return,
    };
    if is_empty {
        let value = matches!(e, Expr::NotExists { .. });
        *e = Expr::Const(Value::Bool(value));
    }
}
