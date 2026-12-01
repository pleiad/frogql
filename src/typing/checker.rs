//! Typechecker for gqlite path patterns and queries.
//!
//! Ported from `fppc/src/typechecker/checker.rs`. Public surface mirrors
//! fppc's `Typechecker` / `TypecheckResult`; the differences are documented
//! in `docs/internals/typechecker_migration.md`.

use std::collections::{HashMap, HashSet};

use crate::model::value::Value;
use crate::syntax::descriptor::Descriptor;
use crate::syntax::expr::{BinOp, Expr};
use crate::syntax::path_pattern::PathPattern;
use crate::syntax::path_prefix::{PathPrefix, PathSearch, UnboundedSupport};
use crate::syntax::query::{
    Aggregator, MatchStatement, NearestClause, Query, ReturnItem, SortKey, SortSpec,
};

use super::descriptor_type::DescriptorType;
use super::label_type::LabelType;
use super::path_type::{EdgeDir, PathType};
use super::property_type::PropertyType;
use super::simple_type::SimpleType;
use super::type_environment::TypeEnvironment;
use super::variable_type::{Schema, VariableType};

/// Result of type-checking a path pattern or query.
#[derive(Clone, Debug)]
pub struct TypecheckResult {
    pub path: PathType,
    pub env: TypeEnvironment,
    pub ok: bool,
    pub empty: bool,
}

impl TypecheckResult {
    fn new(path: PathType, env: TypeEnvironment) -> Self {
        TypecheckResult {
            path,
            env,
            ok: true,
            empty: false,
        }
    }
}

/// The typechecker. Owns a `Schema` and accumulates errors / warnings
/// across one `check_*` invocation.
pub struct Typechecker {
    pub schema: Schema,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    /// Variables bound locally by an enclosing list comprehension
    /// (`[x IN ... | ...]`). The source list types as `List(Star)`, so the
    /// element type is not tracked precisely; a name in this stack resolves
    /// to `Star` in `Var` / `AttrLookup` instead of erroring as unbound.
    comprehension_scope: Vec<String>,
    /// Outer environment(s) visible inside a correlated subquery body
    /// (`EXISTS`/`VALUE`). Merged into a `Filter` predicate's environment so
    /// the body's WHERE can reference outer-bound variables. A stack to
    /// support nesting. Empty outside subquery bodies, so a top-level
    /// per-clause WHERE keeps its strict pattern-local scope.
    ambient_env: Vec<TypeEnvironment>,
    /// Variables declared inside a quantified path primary (ISO §4.11.5).
    /// An aggregate over one of these reduces *within* a match rather than
    /// across rows, so it does not collapse the result and must not trip the
    /// implicit-GROUP-BY rule. Purely syntactic, exactly as the runtime
    /// classifies it; refreshed per `check_query`.
    group_vars: HashSet<String>,
    /// Emptiness verdicts the optimizer and the runtime act on, keyed by
    /// the address of the AST node they are about: an EXISTS / NOT EXISTS
    /// body (`exists_empty`) and an OPTIONAL clause (`optional_empty`).
    /// Both are decided under the environment the formal rules give the
    /// node, which the optimizer no longer has. An address is only
    /// meaningful while the checked `Query` is neither moved nor cloned;
    /// `lib::compile_parsed` reads the verdicts right after the check. A
    /// node checked more than once stays `true` only if every check proved
    /// it empty.
    exists_empty: HashMap<usize, bool>,
    optional_empty: HashMap<usize, bool>,
}

impl Typechecker {
    pub fn new(schema: Schema) -> Self {
        Typechecker {
            schema,
            errors: Vec::new(),
            warnings: Vec::new(),
            comprehension_scope: Vec::new(),
            ambient_env: Vec::new(),
            group_vars: HashSet::new(),
            exists_empty: HashMap::new(),
            optional_empty: HashMap::new(),
        }
    }

    fn note_verdict(map: &mut HashMap<usize, bool>, addr: usize, empty: bool) {
        map.entry(addr).and_modify(|v| *v &= empty).or_insert(empty);
    }

    /// Whether (Texists) proved this EXISTS / NOT EXISTS body empty under
    /// its outer environment. `false` for a body the check never reached.
    pub fn exists_body_proven_empty(&self, body: &Query) -> bool {
        self.exists_empty
            .get(&(body as *const Query as usize))
            .copied()
            .unwrap_or(false)
    }

    /// Whether this OPTIONAL clause's body was proven empty under the
    /// clauses before it. `false` for a clause the check never reached.
    pub fn optional_proven_empty(&self, m: &MatchStatement) -> bool {
        self.optional_empty
            .get(&(m as *const MatchStatement as usize))
            .copied()
            .unwrap_or(false)
    }

    /// Permissive checker — `Schema::star()`.
    pub fn untyped() -> Self {
        Typechecker::new(Schema::star())
    }

    /// Type-check a full Query. The single public entry point: clears
    /// the diagnostic buckets, walks the pattern, then the GROUP BY and
    /// RETURN clauses, then rolls up `ok` from the accumulated errors.
    ///
    /// Result-row typing is still out of scope. Callers that only have a
    /// `PathPattern` should wrap it via `Query::pattern_only(p)` and
    /// invoke this — see `compile()` in `src/lib.rs`.
    pub fn check_query(&mut self, q: &Query) -> TypecheckResult {
        self.errors.clear();
        self.warnings.clear();
        self.group_vars = q
            .matches
            .iter()
            .flat_map(|m| m.pattern().group_vars())
            .collect();

        let mut r = if q.has_any_optional() {
            self.check_match_chain(&q.matches)
        } else {
            self.check_simple_chain(&q.matches)
        };
        r.empty = r.path.is_unsatisfiable() || r.env.is_empty();

        self.check_unbounded_repetition(q);
        self.check_selective_isolation(q);

        // NEAREST binds its distance variable, so it must be checked
        // before the clauses that may reference it.
        if let Some(n) = &q.nearest {
            self.check_nearest(n, &mut r.env);
        }

        if let Some(group_by) = &q.group_by {
            self.check_group_by(group_by, &r.env);
        }
        if let Some(returns) = &q.returns {
            self.check_returns(returns, &r.env);
            match &q.group_by {
                Some(group_by) => self.check_returns_match_group_by(returns, group_by),
                None => self.check_no_implicit_group_by(returns),
            }
        }
        if let Some(specs) = &q.order_by {
            self.check_order_by(specs, q.returns.as_deref(), &r.env);
        }

        if !self.errors.is_empty() {
            r.ok = false;
        }
        self.dedup_warnings();
        r
    }

    /// Drop exact-duplicate warnings, keeping first-occurrence order.
    ///
    /// One contradiction is reported by every check it reaches: an empty
    /// variable type is diagnosed where the join meets it *and* again where
    /// each clause reads it, so `MATCH (x:Movie {title: 42})` printed
    /// "Variable x is bound to empty type" twice. Deduplicating by text is
    /// coarse — two genuinely distinct sites that happen to phrase a finding
    /// identically collapse into one — but the reader cannot tell those apart
    /// anyway, since the message carries no span.
    fn dedup_warnings(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.warnings.retain(|w| seen.insert(w.clone()));
    }

    /// Check a `NEAREST` clause and bind its distance variable.
    ///
    /// The search variable must already be bound by the pattern and must
    /// be a node: vectors attach to nodes, and every strategy pins or
    /// filters node ids. The query expression must be able to be a list
    /// of numbers. The distance variable, if present, is bound as a
    /// `Scalar(F)` so RETURN and ORDER BY can use it like any value.
    fn check_nearest(&mut self, n: &NearestClause, env: &mut TypeEnvironment) {
        match env.get(&n.var) {
            None => self.errors.push(format!(
                "NEAREST refers to `{}`, which is not bound by the pattern",
                n.var
            )),
            Some(VariableType::Node(_)) | Some(VariableType::Union(_, _)) => {}
            Some(other) => self.errors.push(format!(
                "NEAREST expects `{}` to be a node variable, but it is {other}",
                n.var
            )),
        }

        // `Star` passes: an untyped schema knows nothing about the shape
        // of the query expression, and the runtime rejects a non-vector
        // there anyway.
        let qt = self.check_expr(&n.query, env);
        let vector_t = SimpleType::List(Box::new(SimpleType::Star));
        if SimpleType::meet(&qt, &vector_t).is_empty() {
            self.errors.push(format!(
                "NEAREST ... TO expects a vector (a list of numbers), got {qt}"
            ));
        }

        if n.k == 0 {
            self.warnings
                .push("NEAREST 0 always produces an empty result".to_string());
        }

        if let Some(d) = &n.dist_var {
            if env.get(d).is_some() {
                self.errors.push(format!(
                    "NEAREST ... AS {d} would shadow `{d}`, which the pattern already binds"
                ));
            } else {
                env.set(d, VariableType::Scalar(SimpleType::F));
            }
        }
    }

    /// ISO §16.17 + §22.14: enforce comparable-value-type per CR 1
    /// (no Feature GA04). Mixed Expr+Column sort keys cannot be
    /// served by either pre- or post-projection sort.
    fn check_order_by(
        &mut self,
        specs: &[SortSpec],
        returns: Option<&[ReturnItem]>,
        env: &TypeEnvironment,
    ) {
        let has_expr = specs.iter().any(|s| matches!(s.key, SortKey::Expr(_)));
        let has_column = specs.iter().any(|s| {
            matches!(
                s.key,
                SortKey::Column(_) | SortKey::ColumnCast { .. } | SortKey::ColumnField { .. }
            )
        });
        if has_expr && has_column {
            self.errors.push(
                "ORDER BY mixes RETURN-alias references and free expressions; either \
                 use only aliases (each sort target with `AS <name>` in RETURN) or \
                 only free expressions over the binding table."
                    .into(),
            );
        }

        for spec in specs {
            let t = match &spec.key {
                SortKey::Expr(e) => self.order_key_type(e, env),
                // An aggregate column types as its reducer's result (via
                // `check_expr`'s `Expr::Agg` arm), so a non-orderable result
                // (COLLECT_LIST -> List) is rejected below instead of being
                // laundered through Star, which is reserved for base types.
                SortKey::Column(idx) => match returns.and_then(|rs| rs.get(*idx)) {
                    Some(ReturnItem::Expr { expr, .. }) => self.order_key_type(expr, env),
                    None => {
                        self.errors.push(format!(
                            "ORDER BY column reference #{idx} is out of bounds for the \
                             RETURN clause (only {} item(s) projected)",
                            returns.map(|rs| rs.len()).unwrap_or(0),
                        ));
                        continue;
                    }
                },
                SortKey::ColumnCast { col, ty } => {
                    if returns.and_then(|rs| rs.get(*col)).is_none() {
                        self.errors.push(format!(
                            "ORDER BY column reference #{col} is out of bounds for the \
                             RETURN clause (only {} item(s) projected)",
                            returns.map(|rs| rs.len()).unwrap_or(0),
                        ));
                        continue;
                    }
                    ty.clone()
                }
                SortKey::ColumnField { col, path } => {
                    // Type the projected column, then walk the record path.
                    let mut t = match returns.and_then(|rs| rs.get(*col)) {
                        Some(ReturnItem::Expr { expr, .. }) => self.order_key_type(expr, env),
                        None => {
                            self.errors.push(format!(
                                "ORDER BY column reference #{col} is out of bounds for the \
                                 RETURN clause (only {} item(s) projected)",
                                returns.map(|rs| rs.len()).unwrap_or(0),
                            ));
                            continue;
                        }
                    };
                    for field in path {
                        t = match &t {
                            SimpleType::Record(fields) => {
                                fields.get(field).cloned().unwrap_or(SimpleType::Zero)
                            }
                            SimpleType::Star | SimpleType::Zero => t.clone(),
                            _ => {
                                self.errors.push(format!(
                                    "ORDER BY field `.{field}` accesses a non-record type {t}"
                                ));
                                SimpleType::Zero
                            }
                        };
                    }
                    t
                }
            };
            if !is_orderable_per_iso_22_14(&t) {
                self.errors.push(format!(
                    "ORDER BY sort key `{}` has type {} which is not a comparable \
                     value type per ISO §22.14 Conformance Rule 1; expected a scalar \
                     (Int, Float, Bool, Str) — gqlite does not implement Feature GA04 \
                     'Universal comparison'.",
                    spec.key, t,
                ));
            }
        }
    }

    /// Type of an ORDER BY sort-key expression. `Star` is reserved for
    /// base types in the gradual design, but two non-base values reach
    /// sort keys laundered to `Star`: a constant record (via the
    /// `simple_type_of_value` punt) and a repetition-group variable (via
    /// `variable_type_to_simple_type`). Neither is orderable without
    /// Feature GA04, so type them precisely here — locally to ORDER BY —
    /// and let the §22.14 comparability check reject them. The global
    /// typing keeps the punt (RETURN/WHERE still see them as `Star`).
    fn order_key_type(&mut self, e: &Expr, env: &TypeEnvironment) -> SimpleType {
        match e {
            Expr::Const(v) => const_order_type(v),
            Expr::Var(name) => match env.get(name) {
                Some(VariableType::Group(..)) => SimpleType::Group(Box::new(SimpleType::Star)),
                _ => self.check_expr(e, env),
            },
            _ => self.check_expr(e, env),
        }
    }

    /// Reject unbounded repetition unless its nearest prefix makes it finite.
    fn check_unbounded_repetition(&mut self, q: &Query) {
        for m in &q.matches {
            self.check_unbounded_in(m.pattern(), None);
        }
    }

    fn check_unbounded_in(&mut self, p: &PathPattern, prefix: Option<PathPrefix>) {
        match p {
            PathPattern::Selected {
                prefix: pp,
                pattern,
            } => self.check_unbounded_in(pattern, Some(*pp)),
            PathPattern::Repeat { pattern, lb, ub } => {
                if ub.is_none() {
                    self.validate_unbounded(*lb, prefix);
                }
                self.check_unbounded_in(pattern, prefix);
            }
            PathPattern::Concat(a, b) | PathPattern::Union(a, b) | PathPattern::Join(a, b) => {
                self.check_unbounded_in(a, prefix);
                self.check_unbounded_in(b, prefix);
            }
            PathPattern::Filter(inner, _) | PathPattern::Questioned(inner) => {
                self.check_unbounded_in(inner, prefix)
            }
            // The path-variable wrapper is transparent: keep walking with
            // the same prefix (it sits outside any `Selected` prefix).
            PathPattern::Named { pattern, .. } => self.check_unbounded_in(pattern, prefix),
            PathPattern::Node(_)
            | PathPattern::EdgeRight(_)
            | PathPattern::EdgeLeft(_)
            | PathPattern::EdgeUndirected(_)
            | PathPattern::EdgeAnyDirection(_) => {}
        }
    }

    fn validate_unbounded(&mut self, lb: usize, prefix: Option<PathPrefix>) {
        match prefix.and_then(|p| p.unbounded_support()) {
            None => self.errors.push(
                "Unbounded repetition (`*`, `+`, `{n,}`) is only supported under a \
                 SHORTEST-family path search prefix (`ANY SHORTEST`, `ALL SHORTEST`, \
                 `SHORTEST n [PATHS]`, `SHORTEST n GROUPS`) or a restrictive path \
                 mode (`ACYCLIC`, `SIMPLE`, `TRAIL`). Bounded repetition `{n,m}` \
                 works without any prefix."
                    .to_string(),
            ),
            Some(UnboundedSupport::Shortest { .. }) => {
                if lb > 1 {
                    self.errors.push(
                        "SHORTEST over unbounded repetition supports `*` and `+` only; \
                         `{n,}` with n >= 2 needs a restrictive path mode (`ACYCLIC` / \
                         `SIMPLE` / `TRAIL`) instead."
                            .to_string(),
                    );
                }
            }
            Some(UnboundedSupport::Mode(_)) => {}
        }
    }

    /// ISO §16.6 SR 5-8: selective patterns may share only boundary vars.
    fn check_selective_isolation(&mut self, q: &Query) {
        let mut global: HashMap<String, usize> = HashMap::new();
        for m in &q.matches {
            count_var_occurrences(m.pattern(), &mut global);
        }

        let mut selected: Vec<&PathPattern> = Vec::new();
        for m in &q.matches {
            collect_selected(m.pattern(), &mut selected);
        }

        for s in selected {
            let PathPattern::Selected { prefix, pattern } = s else {
                continue;
            };
            if prefix.search == PathSearch::All {
                continue;
            }

            let (left, right) = boundary_node_vars(pattern);
            let mut local: HashMap<String, usize> = HashMap::new();
            count_var_occurrences(pattern, &mut local);

            let mut shared: Vec<String> = local
                .iter()
                .filter(|(v, _)| Some(*v) != left.as_ref() && Some(*v) != right.as_ref())
                .filter(|(v, &lc)| global.get(*v).copied().unwrap_or(0) > lc)
                .map(|(v, _)| v.clone())
                .collect();

            if !shared.is_empty() {
                shared.sort();
                self.errors.push(format!(
                    "Selective path pattern (a SHORTEST/ANY pattern) shares interior \
                     variable(s) `{}` with the rest of the query. ISO §16.6 SR 7 requires a \
                     selective pattern to be evaluable in isolation: only its boundary \
                     (endpoint) variables may join other patterns. Rename the interior \
                     variable(s), or restructure so the shared variable is an endpoint.",
                    shared.join("`, `")
                ));
            }
        }
    }

    /// Sequential walk of the match chain when at least one is OPTIONAL.
    /// Implements TSeq composed with TMatch / TOpt: each Simple meets, each
    /// Optional left-joins.
    ///
    /// Path types are not threaded across MATCH statements. They track the
    /// shape of a single concatenation (used for short-circuiting on Zero);
    /// joins and left-joins produce independent paths whose shapes are
    /// unrelated, so we keep the first match's path for short-circuiting on
    /// its own emptiness and rely on the environment for everything else.
    /// TJoin: emptiness is `e1 ∨ e2`, env is `Γ1 ⊓ Γ2`. No path-meet —
    /// `(x:A), (y:B)` describes independent variables; meeting their labels
    /// would falsely collapse to Zero. Same class of bug Toro fixed for
    /// multi-MATCH in `354eaf6`.
    fn join_results(&mut self, r1: TypecheckResult, r2: TypecheckResult) -> TypecheckResult {
        let cm = match TypeEnvironment::meet(&self.schema, &r1.env, &r2.env) {
            Ok(env) => env,
            Err(e) => {
                self.errors
                    .push(format!("Concatenation of contexts failed: {}", e));
                r1.env.clone()
            }
        };

        self.warn_for_collapsed_bindings(&cm, &r1.env, &r2.env);

        let p = if r1.path.is_unsatisfiable() || r2.path.is_unsatisfiable() {
            PathType::Zero
        } else {
            r1.path
        };
        TypecheckResult::new(p, cm)
    }

    /// A chain of plain MATCH clauses, typed as the left-nested join
    /// `collapsed_pattern` builds, but on the query's own nodes. The clone
    /// `collapsed_pattern` returns would give every EXISTS body a new
    /// address, and the verdicts `exists_empty` records by address would
    /// then name nothing in the query the optimizer receives.
    fn check_simple_chain(&mut self, matches: &[MatchStatement]) -> TypecheckResult {
        let mut iter = matches.iter();
        let first = iter
            .next()
            .expect("Query::matches must contain at least one match statement");
        let mut acc = self.check_path_pattern(first.pattern());
        for m in iter {
            let r = self.check_path_pattern(m.pattern());
            acc = self.join_results(acc, r);
        }
        acc
    }

    fn check_match_chain(&mut self, matches: &[MatchStatement]) -> TypecheckResult {
        let mut iter = matches.iter();
        let first = iter
            .next()
            .expect("Query::matches must contain at least one match statement");
        let first_r = self.check_path_pattern(first.pattern());
        // For a leading OPTIONAL, every variable it introduces gains Null
        // per TLEFTJOIN with Γ₁ = ∅.
        let (mut env, path) = if first.is_optional() {
            let acc =
                TypeEnvironment::outer_join(&self.schema, &TypeEnvironment::new(), &first_r.env);
            (acc, first_r.path)
        } else {
            (first_r.env, first_r.path)
        };

        for m in iter {
            // An OPTIONAL clause may reference variables the clauses before
            // it bound (§14.3: the incoming working table is the previous
            // statement's output). Its predicate cannot be hoisted to the
            // chain — that would turn the left join into an inner one — so
            // the accumulated environment is made ambient instead, the same
            // way a correlated subquery body sees its outer scope. The
            // runtime matches this by evaluating such a clause per outer
            // row. A simple clause needs nothing here: elaboration has
            // already hoisted its predicates to a scope that binds them.
            let r = if m.is_optional() {
                self.ambient_env.push(env.clone());
                let r = self.check_path_pattern(m.pattern());
                self.ambient_env.pop();
                r
            } else {
                self.check_path_pattern(m.pattern())
            };
            env = match m {
                MatchStatement::Simple { .. } => {
                    match TypeEnvironment::meet(&self.schema, &env, &r.env) {
                        Ok(e) => {
                            self.warn_for_collapsed_bindings(&e, &env, &r.env);
                            e
                        }
                        Err(e) => {
                            self.errors
                                .push(format!("Concatenation of contexts failed: {}", e));
                            env
                        }
                    }
                }
                MatchStatement::Optional { .. } => {
                    // The optional equation after the query-emptiness
                    // theorem: a body with no row under the clauses before
                    // it keeps every incoming row and binds its new
                    // variables to null. Same test as a clause's effect:
                    // the body cannot match, or its bindings cannot meet
                    // the ones it shares. A failed meet proves nothing.
                    let body_empty = r.path.is_unsatisfiable()
                        || TypeEnvironment::meet(&self.schema, &env, &r.env)
                            .is_ok_and(|e| e.is_empty());
                    let addr = m as *const MatchStatement as usize;
                    Self::note_verdict(&mut self.optional_empty, addr, body_empty);
                    TypeEnvironment::outer_join(&self.schema, &env, &r.env)
                }
            };
        }

        TypecheckResult::new(path, env)
    }

    /// ISO §16.15: mixing aggregates with non-aggregate items requires
    /// an explicit GROUP BY. Implicit Cypher-style grouping was dropped
    /// because patterns like `RETURN x.name, COUNT(*)` silently gave
    /// useless per-row counts. `compile_query_unchecked` bypasses.
    fn check_no_implicit_group_by(&mut self, items: &[ReturnItem]) {
        let has_agg = items.iter().any(|i| self.item_has_row_aggregate(i));
        let has_expr = items.iter().any(|i| !self.item_has_row_aggregate(i));
        if has_agg && has_expr {
            self.errors.push(
                // The placement matters and the message used to get it
                // backwards: `GROUP BY` follows `RETURN` in this grammar
                // (`RETURN ... GROUP BY ... ORDER BY ... LIMIT`), so
                // "before the RETURN" sent the reader to write something
                // that does not parse.
                "RETURN mixes aggregate and non-aggregate items but no GROUP BY \
                 clause is present. Add `GROUP BY <variable or expression>` \
                 after the RETURN list, e.g. \
                 `RETURN p.name, COUNT(*) GROUP BY p`."
                    .to_string(),
            );
        }
    }

    /// Whether this item collapses rows. An aggregate over a *group*
    /// variable does not: §22.7 evaluates it element-wise within one match,
    /// so a projection made only of those keeps one row per match and needs
    /// no grouping. Mirrors `Runtime::item_has_row_aggregate` — the two must
    /// agree, or the typechecker demands a GROUP BY the runtime then has no
    /// rows to collapse with.
    fn item_has_row_aggregate(&self, item: &ReturnItem) -> bool {
        let ReturnItem::Expr { expr, .. } = item;
        let mut found = false;
        expr.walk_aggs(&mut |agg| {
            if !self.agg_is_elementwise(agg) {
                found = true;
            }
        });
        found
    }

    fn agg_is_elementwise(&self, agg: &Aggregator) -> bool {
        match agg {
            // COUNT(*) counts rows by definition; it has no argument that
            // could carry group degree.
            Aggregator::CountStar => false,
            Aggregator::GeneralSet { expr, .. } => {
                if self.group_vars.is_empty() {
                    return false;
                }
                let mut referenced = std::collections::BTreeSet::new();
                expr.referenced_vars(&mut referenced);
                referenced.iter().any(|v| self.group_vars.contains(v))
            }
        }
    }

    fn check_group_by(&mut self, exprs: &[Expr], env: &TypeEnvironment) {
        for e in exprs {
            let _ = self.check_expr(e, env);
        }
    }

    /// ISO §14.x grouped query: every non-aggregate RETURN item must be
    /// functionally determined by the grouping keys. Two valid shapes — (a)
    /// the item structurally equals a grouping key (covers a property /
    /// expression key like `GROUP BY x.city` + `RETURN x.city`), or (b)
    /// every binding variable the item references is itself a grouping key
    /// spelled as a *bare* `<binding variable reference>` (covers grouping
    /// by node identity, `GROUP BY liker` + `RETURN liker.firstName`).
    /// Grouping by a *property* (`x.city`) does NOT make all of `x`'s other
    /// attributes available, so only bare `Expr::Var` keys seed shape (b).
    /// Aggregate-bearing and subquery-bearing items are exempt (reduced or
    /// evaluated over the group on its representative row).
    fn check_returns_match_group_by(&mut self, items: &[ReturnItem], group_by: &[Expr]) {
        let grouped_node_vars: std::collections::BTreeSet<String> = group_by
            .iter()
            .filter_map(|g| match g {
                Expr::Var(name) => Some(name.clone()),
                _ => None,
            })
            .collect();
        for item in items {
            let ReturnItem::Expr { expr, .. } = item;
            // Reduced over the group (a bare `SUM(x)`, or `COUNT(x)+COUNT(y)`)
            // or evaluated on the representative row (`VALUE { ... }`,
            // `EXISTS { ... }`) — neither needs to be a grouping key.
            if expr.contains_agg() || expr.contains_subquery() {
                continue;
            }
            if group_by.iter().any(|g| g == expr) {
                continue;
            }
            let mut refs = std::collections::BTreeSet::new();
            expr.referenced_vars(&mut refs);
            if !refs.is_empty() && refs.iter().all(|v| grouped_node_vars.contains(v)) {
                continue;
            }
            self.errors.push(format!(
                "RETURN item `{expr}` is not functionally determined by the GROUP BY \
                 keys; a non-aggregate projection must match a grouping key or depend \
                 only on grouped binding variables."
            ));
        }
    }

    /// Walks each item's inner expr against the env; result types are
    /// discarded — only errors/warnings (e.g. unbound vars) are collected.
    fn check_returns(&mut self, items: &[ReturnItem], env: &TypeEnvironment) {
        for item in items {
            let ReturnItem::Expr { expr, .. } = item;
            let _ = self.check_expr(expr, env);
        }
    }

    /// Type an aggregate function (ISO §20.9 GR 7). The inner expr is
    /// checked for diagnostics; the returned type is the reducer's
    /// result type so it composes inside arithmetic.
    fn check_aggregator(&mut self, agg: &Aggregator, env: &TypeEnvironment) -> SimpleType {
        use crate::syntax::query::GeneralSetKind;
        let num = SimpleType::union(&SimpleType::Z, &SimpleType::F);
        match agg {
            // COUNT(*) is a cardinality — always Int, no inner expr.
            Aggregator::CountStar => SimpleType::Z,
            Aggregator::GeneralSet { kind, expr, .. } => {
                let inner = self.check_expr(expr, env);
                // A `group<T>` argument is a group reference (ISO §4.11.5):
                // the reducer folds the group's own list, so what it consumes
                // is `T`, exactly as a row aggregate consumes the per-row
                // element type. Unwrapping here keeps the result types of the
                // element-preserving reducers honest — `MIN` over a group of
                // ints is an int, and `COLLECT_LIST` is `list<int>`, not
                // `group<int>` / `list<group<int>>`.
                let elem = match inner {
                    SimpleType::Group(t) => *t,
                    other => other,
                };
                match kind {
                    GeneralSetKind::Count => SimpleType::Z,
                    GeneralSetKind::Avg => SimpleType::F,
                    GeneralSetKind::Sum => num,
                    // MIN/MAX preserve the element type.
                    GeneralSetKind::Min | GeneralSetKind::Max => elem,
                    // COLLECT_LIST gathers the element type into a list.
                    GeneralSetKind::CollectList => SimpleType::List(Box::new(elem)),
                }
            }
        }
    }

    // -----------------------------------------------
    // Path pattern checking
    // -----------------------------------------------

    fn check_path_pattern(&mut self, node: &PathPattern) -> TypecheckResult {
        match node {
            PathPattern::Node(desc) => {
                let t = self.refine_pattern_node(desc);
                let p = PathType::from_variable(&t, EdgeDir::Any);
                let env = create_context(desc, t);
                TypecheckResult::new(p, env)
            }

            PathPattern::EdgeRight(desc) => self.check_edge(EdgeDir::Right, desc),
            PathPattern::EdgeLeft(desc) => self.check_edge(EdgeDir::Left, desc),
            PathPattern::EdgeUndirected(desc) => self.check_edge(EdgeDir::None, desc),
            PathPattern::EdgeAnyDirection(desc) => self.check_edge(EdgeDir::Any, desc),

            PathPattern::Concat(p1, p2) => {
                // TConcat: paths share an endpoint, so `PathType::meet`
                // composes their shapes.
                let r1 = self.check_path_pattern(p1);
                let r2 = self.check_path_pattern(p2);

                let cm = match TypeEnvironment::meet(&self.schema, &r1.env, &r2.env) {
                    Ok(env) => env,
                    Err(e) => {
                        self.errors
                            .push(format!("Concatenation of contexts failed: {}", e));
                        r1.env.clone()
                    }
                };

                self.warn_for_collapsed_bindings(&cm, &r1.env, &r2.env);

                let p = PathType::meet(&self.schema, &r1.path, &r2.path);
                TypecheckResult::new(p, cm)
            }

            PathPattern::Join(p1, p2) => {
                let r1 = self.check_path_pattern(p1);
                let r2 = self.check_path_pattern(p2);
                self.join_results(r1, r2)
            }

            PathPattern::Filter(pattern, expr) => {
                let r = self.check_path_pattern(pattern);
                // Inside a correlated subquery body, the predicate may
                // reference outer-bound variables; merge the ambient outer
                // environment under the pattern's own bindings.
                let filter_env = match self.ambient_env.last() {
                    Some(outer) => {
                        let mut merged = outer.clone();
                        for k in r.env.keys() {
                            if let Some(v) = r.env.get(k) {
                                merged.set(k, v.clone());
                            }
                        }
                        merged
                    }
                    None => r.env.clone(),
                };
                let t = self.check_expr(expr, &filter_env);

                if SimpleType::meet(&t, &SimpleType::B).is_empty() {
                    self.warnings.push(format!(
                        "Filter expression has type {}, which is not a boolean",
                        t
                    ));
                    TypecheckResult::new(PathType::Zero, r.env)
                } else {
                    r
                }
            }

            PathPattern::Union(p1, p2) => {
                let r1 = self.check_path_pattern(p1);
                let r2 = self.check_path_pattern(p2);
                TypecheckResult::new(
                    PathType::union(r1.path, r2.path),
                    TypeEnvironment::union(&r1.env, &r2.env),
                )
            }

            // Prefixes filter paths; they do not transform variable types.
            PathPattern::Selected { pattern, .. } => self.check_path_pattern(pattern),

            // A path-variable declaration is transparent to the pattern's
            // own typing: check the inner operand, then add a single inert
            // `Path` binding for `var` to the environment. The PathType is
            // unchanged (the path's shape is the operand's shape).
            PathPattern::Named { var, pattern } => {
                let r = self.check_path_pattern(pattern);
                let mut env = r.env;
                env.set(var, VariableType::Path);
                TypecheckResult::new(r.path, env)
            }

            PathPattern::Repeat { pattern, lb, ub } => {
                let r = self.check_path_pattern(pattern);
                self.check_repetition(pattern, r, *lb as u64, ub.map(|u| u as u64))
            }

            // `P?` is `P{0,1}`.
            PathPattern::Questioned(p) => {
                let r = self.check_path_pattern(p);
                self.check_repetition(p, r, 0, Some(1))
            }
        }
    }

    fn check_edge(&mut self, dir: EdgeDir, desc: &Option<Descriptor>) -> TypecheckResult {
        let t = self.refine_pattern_edge(dir, desc);
        let p = PathType::from_variable(&t, dir);
        let env = create_context(desc, t);
        TypecheckResult::new(p, env)
    }

    // -----------------------------------------------
    // Expression checking
    // -----------------------------------------------

    fn check_expr(&mut self, e: &Expr, env: &TypeEnvironment) -> SimpleType {
        match e {
            Expr::Const(v) => simple_type_of_value(v),

            Expr::Type(t) => t.clone(),

            // ISO §20.12: a `<binding variable reference>` resolves to
            // the value type of the bound variable. `Group` (paths from
            // repetition `{n,m}`) is not yet projectable as a value;
            // documented as a future gap.
            Expr::Var(name) => {
                if self.comprehension_scope.iter().any(|v| v == name) {
                    return SimpleType::Star;
                }
                match env.get(name) {
                    Some(t) => variable_type_to_simple_type(t),
                    None => {
                        self.errors
                            .push(format!("Variable {} not found in context", name));
                        SimpleType::Zero
                    }
                }
            }

            Expr::AttrLookup { var, attr } if self.comprehension_scope.iter().any(|v| v == var) => {
                let _ = attr;
                // A comprehension element's attributes are not statically
                // typed (element type is `Star`); resolve to `Star`.
                SimpleType::Star
            }
            Expr::AttrLookup { var, attr } => match env.get(var) {
                Some(t) => {
                    if matches!(t, VariableType::Zero) {
                        self.warnings
                            .push(format!("Variable {} is bound to empty type", var));
                        return SimpleType::Zero;
                    }
                    let at = t.get_attribute(attr);
                    // A closed record that does not hold `attr` projects to
                    // `Null`, not `⊥` — the value is definitely absent, and
                    // absent reads as null. So the diagnostic keys off the
                    // null rather than off emptiness: a typo still deserves
                    // a warning, it just no longer empties the pattern.
                    // `⊥` stays reportable too, for the record types that
                    // really have no inhabitant.
                    if at.is_empty() || at == SimpleType::Null {
                        self.warnings
                            .push(format!("Attribute {} not found in {}", attr, t));
                    }
                    at
                }
                None => {
                    self.errors
                        .push(format!("Variable {} not found in context", var));
                    SimpleType::Zero
                }
            },

            Expr::FieldAccess { base, field } => {
                let base_t = self.check_expr(base, env);
                match &base_t {
                    SimpleType::Record(fields) => match fields.get(field) {
                        Some(t) => t.clone(),
                        None => {
                            self.warnings
                                .push(format!("Field {} not found in record {}", field, base_t));
                            SimpleType::Zero
                        }
                    },
                    SimpleType::Star | SimpleType::Zero => base_t,
                    _ => {
                        self.warnings.push(format!(
                            "Field access {}.{} on non-record type {}",
                            "<expr>", field, base_t
                        ));
                        SimpleType::Zero
                    }
                }
            }

            Expr::Binop { op, left, right } => {
                let t1 = self.check_expr(left, env);

                // Type operations: rhs must be a Type literal in the well-formed case.
                match op {
                    BinOp::Is => {
                        if let Expr::Type(_) = right.as_ref() {
                            return SimpleType::B;
                        }
                    }
                    // (Tas): `e as τ : τ ⊓ τ'`, with `τ'` the operand's
                    // type. Returning the target alone lets a value survive
                    // a cast to a type that rejects it — the nested cast
                    // `(x.a as [int]) as [bool]` would report `[bool]`
                    // where the meet says `[⊥]`, and nothing downstream
                    // catches it. The runtime cast (`Expr::value_is_type`)
                    // walks the value structurally and already agrees with
                    // the meet; this is the static half.
                    BinOp::As => {
                        if let Expr::Type(t) = right.as_ref() {
                            return SimpleType::meet(t, &t1);
                        }
                    }
                    _ => {}
                }

                let t2 = self.check_expr(right, env);
                let (expected_t1, expected_t2, result_t) = op.delta(&t1, &t2);

                let ok1 = SimpleType::meet(&t1, &expected_t1) != SimpleType::Zero;
                let ok2 = SimpleType::meet(&t2, &expected_t2) != SimpleType::Zero;

                // c̃od override for the short-circuit connectives (OR/AND):
                // degrade to ⊥ only when BOTH operands are incompatible with
                // the expected type. A single ⊥/null operand beside a valid
                // Bool still types as Bool (e.g. `⊥ OR B : B`) — a deliberate
                // under-approximation so a dynamically-valid branch is not
                // falsely pruned as empty. Non-short-circuit ops (arithmetic,
                // comparisons) keep the default: any ⊥ operand degrades.
                let defined = if matches!(op, BinOp::And | BinOp::Or) {
                    ok1 || ok2
                } else {
                    ok1 && ok2
                };

                // Two ways an operator can turn out undefined, and both have to
                // report. An operand can fail the *domain* check (`'a' + 1`),
                // or the signature can hand back ⊥ as its *result* — which is
                // how `=` says its operands share nothing, since its domain is
                // ⊤ and so can never reject anything (see `BinOp::delta`).
                // Warning on either keeps the diagnostic attached to the ⊥
                // wherever it came from; checking only the domain would let
                // `1 = 'a'` type as ⊥ in silence.
                if defined && !result_t.is_empty() {
                    result_t
                } else {
                    self.warnings.push(format!(
                        "Binop {:?} between types {} and {} is not defined",
                        op, t1, t2
                    ));
                    SimpleType::Zero
                }
            }

            Expr::Unop { op, operand } => {
                let t = self.check_expr(operand, env);
                let (expected_t, result_t) = op.delta();

                if SimpleType::meet(&t, &expected_t) != SimpleType::Zero {
                    result_t
                } else {
                    self.warnings
                        .push(format!("Unop {:?} on type {} is not defined", op, t));
                    SimpleType::Zero
                }
            }

            Expr::IsNull { operand, .. } => {
                // The operand can be of any type — the test merely checks
                // for absence. Type-check it for diagnostics, then return
                // Bool.
                let _ = self.check_expr(operand, env);
                SimpleType::B
            }

            Expr::Coalesce(args) => {
                // ISO §20.7 SR 1c-1d: result type is the union of arg types.
                let mut iter = args.iter();
                let first = iter.next().expect("parser ensures ≥ 2 args");
                let mut acc = self.check_expr(first, env);
                for a in iter {
                    let t = self.check_expr(a, env);
                    acc = SimpleType::union(&acc, &t);
                }
                acc
            }

            Expr::Call { name, args } => {
                // Built-in scalar functions. Inner args are checked for
                // diagnostics (and reused below); the result type follows
                // ISO function rules.
                let arg_types: Vec<SimpleType> =
                    args.iter().map(|a| self.check_expr(a, env)).collect();
                match name.as_str() {
                    // Scalar math (issue #97). `ABS` and `SIGN` preserve an
                    // integer argument, because an integer answer is exact
                    // there; everything else is float-valued, `FLOOR`
                    // included — ISO says so of `FLOOR`, and the three
                    // rounding functions have to agree with each other.
                    // Wrap in `CAST(... AS INTEGER)` for an int.
                    //
                    // A provably non-numeric argument is a hard error;
                    // `Star` is tolerated, matching the gradual rule the
                    // temporal and path functions follow. `Null` is
                    // tolerated too: a missing property reads as null and
                    // `sqrt` of it is unknown, not wrong.
                    "FLOOR" | "CEIL" | "ROUND" | "SQRT" | "ABS" | "SIGN" | "SIN" | "COS"
                    | "TAN" | "EXP" | "LN" | "RADIANS" | "DEGREES" | "POW" | "LOG" => {
                        for t in &arg_types {
                            if !numeric_arg_ok(t) {
                                self.errors
                                    .push(format!("{name} expects a numeric argument, got {t}"));
                            }
                        }
                        match (name.as_str(), arg_types.first()) {
                            ("ABS" | "SIGN", Some(SimpleType::Z)) => SimpleType::Z,
                            // A union like `int | NULL` keeps its null in
                            // the result: the function propagates it.
                            _ if arg_types.iter().any(type_admits_null) => {
                                SimpleType::union(&SimpleType::F, &SimpleType::Null)
                            }
                            _ => SimpleType::F,
                        }
                    }
                    // ISO §20.27 temporal constructors. Zero args = current
                    // date/datetime; one arg = a <date/datetime string> or a
                    // field record. A provably wrong argument type is a hard
                    // error; `Star` is tolerated per the gradual rule.
                    "DATE" | "LOCAL_DATETIME" => {
                        if let Some(arg_t) = arg_types.first() {
                            let stringish = !SimpleType::meet(arg_t, &SimpleType::S).is_empty();
                            let recordish =
                                matches!(arg_t, SimpleType::Record(_) | SimpleType::Star);
                            if !stringish && !recordish {
                                self.errors.push(format!(
                                    "{name} expects a string or a field record, got {arg_t}"
                                ));
                            }
                        }
                        if name == "DATE" {
                            SimpleType::Date
                        } else {
                            SimpleType::LocalDatetime
                        }
                    }
                    // CAST(operand AS <value type>) → the target type, which
                    // the parser carries as `Expr::Type` in args[1].
                    "CAST" => match args.get(1) {
                        Some(Expr::Type(t)) => t.clone(),
                        _ => {
                            self.errors
                                .push("CAST is missing its target type".to_string());
                            SimpleType::Zero
                        }
                    },
                    // ISO §20.16 path functions (plus the non-standard
                    // NODES/EDGES translation helpers). The single argument
                    // must be a PATH; a provably non-path argument (e.g. a
                    // node variable) is a hard type error. `Star` is
                    // tolerated, matching the gradual rule elsewhere.
                    "ELEMENTS" | "NODES" | "EDGES" | "PATH_LENGTH" | "CARDINALITY" => {
                        match arg_types.first() {
                            Some(arg_t)
                                if SimpleType::meet(arg_t, &SimpleType::Path).is_empty() =>
                            {
                                self.errors
                                    .push(format!("{name} expects a PATH argument, got {arg_t}"));
                            }
                            None => self
                                .errors
                                .push(format!("{name} expects one PATH argument, got none")),
                            _ => {}
                        }
                        match name.as_str() {
                            // PATH_LENGTH (edge count) / CARDINALITY (element
                            // count) are integers.
                            "PATH_LENGTH" | "CARDINALITY" => SimpleType::Z,
                            // ELEMENTS / NODES / EDGES are lists of node/edge
                            // reference values.
                            _ => SimpleType::List(Box::new(SimpleType::Star)),
                        }
                    }
                    // Non-ISO: `VECTOR(<node id>, '<attribute>')` reads a
                    // stored vector. Vectors are plain float lists rather
                    // than a terminal type — a new `SimpleType` would
                    // ripple through the whole lattice for no gain here,
                    // since nothing in the language needs to distinguish
                    // a vector from a list of numbers.
                    "VECTOR" => {
                        if args.len() != 2 {
                            self.errors.push(format!(
                                "VECTOR expects two arguments (node id, attribute name), got {}",
                                args.len()
                            ));
                        }
                        if let Some(t) = arg_types.get(1) {
                            if SimpleType::meet(t, &SimpleType::S).is_empty() {
                                self.errors.push(format!(
                                    "VECTOR expects a string attribute name, got {t}"
                                ));
                            }
                        }
                        SimpleType::List(Box::new(SimpleType::F))
                    }
                    other => {
                        self.errors
                            .push(format!("unknown built-in function `{other}`"));
                        SimpleType::Zero
                    }
                }
            }

            Expr::Case {
                branches,
                else_expr,
            } => {
                let mut acc = SimpleType::Zero;
                for (cond, value) in branches {
                    let cond_t = self.check_expr(cond, env);
                    if SimpleType::meet(&cond_t, &SimpleType::B) == SimpleType::Zero {
                        self.warnings
                            .push(format!("CASE WHEN condition has non-bool type {cond_t}"));
                    }
                    let value_t = self.check_expr(value, env);
                    acc = SimpleType::union(&acc, &value_t);
                }
                if let Some(value) = else_expr {
                    let else_t = self.check_expr(value, env);
                    acc = SimpleType::union(&acc, &else_t);
                } else {
                    acc = SimpleType::union(&acc, &SimpleType::Zero);
                }
                acc
            }

            Expr::ListComprehension {
                var,
                source,
                filter,
                body,
            } => {
                // `source` is evaluated in the current scope and must be a
                // list (lenient: `Star` and `List(_)` both pass).
                let src_t = self.check_expr(source, env);
                if !matches!(src_t, SimpleType::List(_) | SimpleType::Star)
                    && SimpleType::meet(&src_t, &SimpleType::Star) != src_t
                {
                    self.warnings.push(format!(
                        "list comprehension source has non-list type {src_t}"
                    ));
                }
                // `var` is in scope for `filter`/`body` only.
                self.comprehension_scope.push(var.clone());
                if let Some(f) = filter {
                    let f_t = self.check_expr(f, env);
                    if SimpleType::meet(&f_t, &SimpleType::B) == SimpleType::Zero {
                        self.warnings
                            .push(format!("list comprehension WHERE has non-bool type {f_t}"));
                    }
                }
                let body_t = self.check_expr(body, env);
                self.comprehension_scope.pop();
                SimpleType::List(Box::new(body_t))
            }

            Expr::Record { fields } => {
                // A record constructor types as a closed record over the
                // field expression types.
                let mut m = std::collections::BTreeMap::new();
                for (k, e) in fields {
                    m.insert(k.clone(), self.check_expr(e, env));
                }
                SimpleType::Record(m)
            }

            Expr::ValueSubquery { body } => {
                // Type the correlated body under the outer environment,
                // then type its single RETURN item against the resulting
                // inner environment — that is the value the subquery yields.
                let r = self.check_subquery_body(body, env);
                match body.returns.as_deref().and_then(|items| items.first()) {
                    Some(ReturnItem::Expr { expr, .. }) => self.check_expr(expr, &r.env),
                    None => {
                        self.errors
                            .push("VALUE subquery has no RETURN item".to_string());
                        SimpleType::Zero
                    }
                }
            }

            Expr::Exists { body } | Expr::NotExists { body } => {
                // TExists / TNotExists: type the body under the outer
                // environment so correlated variables resolve, but
                // discard the inner environment afterwards — bindings
                // introduced by the body do not escape. Both predicates
                // return Bool regardless of body emptiness; the
                // optimisation that folds an empty body to a literal
                // happens later, from the verdict recorded here: the
                // optimizer has no outer environment to decide it with.
                let r = self.check_subquery_body(body, env);
                let addr = &**body as *const Query as usize;
                Self::note_verdict(&mut self.exists_empty, addr, r.empty);
                SimpleType::B
            }

            // ISO §20.9: an aggregate as a value-expression operand
            // (`COUNT(x) + COUNT(y)`). Type-check the inner expr for
            // diagnostics, then return the aggregate's result type so the
            // surrounding arithmetic typechecks.
            Expr::Agg(agg) => self.check_aggregator(agg, env),
        }
    }

    /// Type-check the body of an existential subquery. Starts from a
    /// clone of the outer environment so outer-bound variables are
    /// visible inside (correlation), then walks the match chain using
    /// the same TJoin / TLEFTJOIN operators as the top-level query
    /// checker. Returns the inner result for use by the optimisation
    /// step (Phase 2); callers that only need Bool can ignore it.
    fn check_subquery_body(&mut self, q: &Query, outer: &TypeEnvironment) -> TypecheckResult {
        let mut env = outer.clone();
        let mut path: Option<PathType> = None;
        // Make the outer environment available to the body's `Filter`
        // predicates so a correlated WHERE (e.g. `WHERE x IN NODES(path)`)
        // can reference outer-bound variables. The runtime evaluates such a
        // body per outer row with the same correlation.
        self.ambient_env.push(outer.clone());
        for m in &q.matches {
            let r = self.check_path_pattern(m.pattern());
            if path.is_none() {
                path = Some(r.path.clone());
            }
            env = match m {
                MatchStatement::Simple { .. } => {
                    match TypeEnvironment::meet(&self.schema, &env, &r.env) {
                        Ok(e) => e,
                        Err(msg) => {
                            self.errors.push(format!(
                                "EXISTS body: concatenation of contexts failed: {msg}"
                            ));
                            env
                        }
                    }
                }
                MatchStatement::Optional { .. } => {
                    TypeEnvironment::outer_join(&self.schema, &env, &r.env)
                }
            };
        }
        self.ambient_env.pop();
        let path = path.unwrap_or(PathType::Zero);
        let mut r = TypecheckResult::new(path, env);
        r.empty = r.path.is_unsatisfiable() || r.env.is_empty();
        r
    }

    // -----------------------------------------------
    // Refinement helpers
    // -----------------------------------------------

    fn refine_pattern_node(&mut self, desc: &Option<Descriptor>) -> VariableType {
        let dtype = descriptor_type_of(desc);
        if let Some(d) = desc {
            self.assert_filters_drained(d);
        }
        let vt = VariableType::Node(dtype.clone());
        let refined = VariableType::refine(&self.schema, &vt);
        if matches!(refined, VariableType::Zero) {
            self.warnings
                .push(diagnose_node_mismatch(&self.schema, &dtype));
        }
        refined
    }

    fn refine_pattern_edge(&mut self, dir: EdgeDir, desc: &Option<Descriptor>) -> VariableType {
        let dtype = descriptor_type_of(desc);
        if let Some(d) = desc {
            self.assert_filters_drained(d);
        }
        // For any-direction edges (`-[L]-`), the paper defines refinement as
        // the join of the forward and undirected refinements. Refining only
        // as directional silently drops every undirected schema entry — e.g.
        // `knows` in LDBC, which is registered as non-directional.
        let refined = match dir {
            EdgeDir::Right | EdgeDir::Left => {
                VariableType::refine(&self.schema, &VariableType::edge_directional(dtype.clone()))
            }
            EdgeDir::None => VariableType::refine(
                &self.schema,
                &VariableType::edge_non_directional(dtype.clone()),
            ),
            EdgeDir::Any => {
                let t_fwd = VariableType::refine(
                    &self.schema,
                    &VariableType::edge_directional(dtype.clone()),
                );
                let t_und = VariableType::refine(
                    &self.schema,
                    &VariableType::edge_non_directional(dtype.clone()),
                );
                VariableType::join(t_fwd, t_und)
            }
        };
        if matches!(refined, VariableType::Zero) {
            self.warnings
                .push(diagnose_edge_mismatch(&self.schema, &dtype, dir));
        }
        refined
    }

    /// Elaboration must drain `Descriptor::value_filters` into `Filter`
    /// nodes before the typechecker runs. If we see leftovers it's a bug
    /// in elaboration; surface as an error so we don't silently ignore
    /// constraints.
    fn assert_filters_drained(&mut self, d: &Descriptor) {
        if !d.value_filters.is_empty() {
            self.errors.push(format!(
                "Descriptor for {:?} still carries value_filters at typecheck time \
                 (elaboration bug)",
                d.var
            ));
        }
    }

    /// After meeting two pattern contexts, surface any variable whose
    /// type collapsed to bottom. Each side's contribution is shown so
    /// the user can see the conflict directly. Pre-existing empties
    /// (already empty in `left` or `right`) are skipped to avoid
    /// double-warning.
    fn warn_for_collapsed_bindings(
        &mut self,
        merged: &TypeEnvironment,
        left: &TypeEnvironment,
        right: &TypeEnvironment,
    ) {
        for var in merged.keys() {
            let merged_t = match merged.get(var) {
                Some(t) => t,
                None => continue,
            };
            if !merged_t.is_empty() {
                continue;
            }
            let l_t = left.get(var);
            let r_t = right.get(var);
            let l_was_empty = l_t.is_some_and(VariableType::is_empty);
            let r_was_empty = r_t.is_some_and(VariableType::is_empty);
            if l_was_empty || r_was_empty {
                continue;
            }
            match (l_t, r_t) {
                (Some(l), Some(r)) => {
                    let (ls, rs) = distinguishing_var_types(l, r);
                    self.warnings.push(format!(
                        "variable {var} cannot be both {ls} and {rs} under the active schema"
                    ))
                }
                (Some(l), None) => self.warnings.push(format!(
                    "variable {} bound to {} collapses to empty under the active schema",
                    var,
                    short_var_type(l)
                )),
                (None, Some(r)) => self.warnings.push(format!(
                    "variable {} bound to {} collapses to empty under the active schema",
                    var,
                    short_var_type(r)
                )),
                (None, None) => {}
            }
        }
    }

    /// p^0 = identity (default node path), p^1 = p, p^n = meet(p, p^(n-1)).
    /// (Trep). The premise, then the two judgments the repetition splits
    /// into.
    ///
    /// The paper answers two questions with one type, `Path^min(n,2)`:
    /// *can the repetition match at all?* and *where does it start and
    /// end?* It has to be precise in the middle for the first and correct
    /// at the ends for the second, and it fails at the second — at
    /// `n = 0` it collapses to the empty path and forgets that the
    /// repetition can traverse edges, so a matched path does not conform
    /// to its own type.
    ///
    /// Splitting them makes the emptiness gate the only place an
    /// iteration is computed, and the endpoints come from the body with
    /// no iteration at all, so an unbounded upper bound costs nothing.
    fn check_repetition(
        &mut self,
        pattern: &PathPattern,
        r: TypecheckResult,
        lb: u64,
        ub: Option<u64>,
    ) -> TypecheckResult {
        // Premise: `n = 0 ∨ len(patts) > 0`, read off the *pattern*.
        // A body that traverses no edge can never complete a lap, so with
        // a positive lower bound no iteration count in range produces a
        // result and the pattern returns nothing in every graph.
        let body_len = pattern.min_len();
        if lb > 0 && body_len == 0 {
            self.errors.push(
                "Repetition with a lower bound of 1 or more requires an inner pattern \
                 that traverses at least one edge; an inner that matches only the empty \
                 path can never complete a lap, so the repetition matches nothing in any \
                 graph."
                    .to_string(),
            );
        } else if ub.is_none() && body_len == 0 {
            // Not a premise of the rule — a froGQL-specific guard. The
            // formal semantics requires each lap to have positive length,
            // which makes `(x)*` terminate with only the zero-lap result;
            // froGQL's evaluator does not enforce that, so an unbounded
            // repetition over an empty-matching inner would not terminate.
            self.errors.push(
                "Unbounded repetition (`*`, `+`, `{n,}`) requires an inner pattern \
                 of length > 0; an inner that can match the empty path makes the \
                 repetition non-terminating."
                    .to_string(),
            );
        }

        TypecheckResult::new(self.rep_path_type(&r.path, lb, ub), r.env.to_group(lb))
    }

    /// The gate `X = ⨆_{k=min(n,2)}^{min(m,2)} Path^k`. It answers only
    /// *can the repetition match at all?*, so the bounds are clamped at 2:
    /// one lap shows the body is inhabited, two show that laps compose.
    /// Nothing above that changes the answer, which is why an unbounded
    /// upper bound is free.
    fn rep_gate(&self, p: &PathType, lb: u64, ub: Option<u64>) -> PathType {
        let lo = lb.min(2);
        let hi = ub.map(|u| u.min(2)).unwrap_or(2).max(lo);
        (lo..=hi).fold(PathType::Zero, |acc, k| {
            PathType::union(acc, self.pow_path_type(p, k))
        })
    }

    /// The endpoints judgment: *where does the repetition start and end?*
    /// Once the gate has said the repetition can match, the answer comes
    /// straight from the body — first node, one edge, last node — with no
    /// iteration at all.
    fn rep_endpoints(&self, p: &PathType, lb: u64, ub: Option<u64>) -> PathType {
        if ub == Some(0) {
            return PathType::Zero;
        }
        if self.rep_gate(p, lb, ub).is_unsatisfiable() {
            return PathType::Zero;
        }
        PathType::cons(PathType::from_variable(&p.first(), EdgeDir::Any), &p.last())
    }

    /// The path type (Trep) returns. At `n = 0` the empty path is a
    /// branch of its own and has to be joined in: the repetition can take
    /// zero laps *or* traverse the body.
    fn rep_path_type(&self, p: &PathType, lb: u64, ub: Option<u64>) -> PathType {
        let q = self.rep_endpoints(p, lb, ub);
        if lb == 0 {
            PathType::union(PathType::default(), q)
        } else {
            q
        }
    }

    fn pow_path_type(&self, p: &PathType, n: u64) -> PathType {
        match n {
            0 => PathType::default(),
            1 => p.clone(),
            _ => PathType::meet(&self.schema, p, &self.pow_path_type(p, n - 1)),
        }
    }
}

/// Pull the `DescriptorType` out of an optional `Descriptor`. Anonymous
/// patterns like `()` or `-[]->` use the star descriptor.
fn descriptor_type_of(desc: &Option<Descriptor>) -> DescriptorType {
    match desc {
        Some(d) => d.dtype.clone(),
        None => DescriptorType::star(),
    }
}

/// Build the binding environment for a pattern position. Anonymous patterns
/// contribute no bindings.
fn create_context(desc: &Option<Descriptor>, t: VariableType) -> TypeEnvironment {
    match desc {
        Some(d) => TypeEnvironment::create_context(d, t),
        None => TypeEnvironment::new(),
    }
}

/// Like `simple_type_of_value`, but a constant record (possibly nested)
/// types as `Record` instead of the `Star` punt, so the ORDER BY
/// comparability check (§22.14) can reject it. Sort keys only, via
/// `order_key_type`.
fn const_order_type(v: &Value) -> SimpleType {
    match v {
        Value::Record(fields) => SimpleType::Record(
            fields
                .iter()
                .map(|(k, vv)| (k.clone(), const_order_type(vv)))
                .collect(),
        ),
        other => simple_type_of_value(other),
    }
}

/// Map a literal `Value` to its `SimpleType`.
///
/// List and Record values get a deliberately loose type — the precise
/// element/field types would require recursive typing of values, which
/// fppc doesn't do (it has no list literals). Documented in
/// `docs/internals/typechecker_migration.md` as a phase-1 punt.
fn simple_type_of_value(v: &Value) -> SimpleType {
    match v {
        // Null literal is the SQL untyped null: it inhabits every type for
        // the purpose of static checks. Mapping to `Star` keeps comparisons
        // like `x.attr = null` from collapsing the surrounding type
        // derivation to bottom; the runtime still drops the row via 3VL.
        // The `null` literal has its own type. It used to be `Star` so that
        // `WHERE x = null` would not collapse the surrounding derivation;
        // `BinOp::delta` now grants that explicitly for every null-propagating
        // operator, so the literal no longer has to borrow the wildcard's
        // permissiveness — and `Star` goes back to meaning only "type
        // unknown".
        Value::Null => SimpleType::Null,
        Value::Int(_) => SimpleType::Z,
        Value::Float(_) => SimpleType::F,
        Value::Str(_) => SimpleType::S,
        Value::Bool(_) => SimpleType::B,
        Value::List(_) => SimpleType::List(Box::new(SimpleType::Star)),
        Value::Record(_) => SimpleType::Star,
        Value::Node(_) => SimpleType::Node,
        Value::Edge(_) => SimpleType::Edge,
        Value::Path(_) => SimpleType::Path,
        Value::Date(_) => SimpleType::Date,
        Value::LocalDatetime(_) => SimpleType::LocalDatetime,
    }
}

/// Lift a `VariableType` to its `SimpleType` for `<binding variable
/// reference>` (ISO §20.12). Edges of any direction collapse to
/// `Edge`; reference values lose their descriptor here because the
/// SimpleType lattice has no way to carry it (a future refinement
/// could add `SimpleType::Node(DescriptorType)`).
fn variable_type_to_simple_type(t: &VariableType) -> SimpleType {
    match t {
        VariableType::Node(_) => SimpleType::Node,
        VariableType::EdgeDirectional { .. } | VariableType::EdgeNonDirectional { .. } => {
            SimpleType::Edge
        }
        VariableType::Union(a, b) => SimpleType::union(
            &variable_type_to_simple_type(a),
            &variable_type_to_simple_type(b),
        ),
        VariableType::Null => SimpleType::Star,
        VariableType::Path => SimpleType::Path,
        VariableType::Scalar(t) => t.clone(),
        VariableType::Zero => SimpleType::Zero,
        // Repetition-grouping is not projectable as a single value;
        // typing it as Star defers the runtime check (`Expr::Var` on
        // a Group produces a Failure → Null, which is acceptable for
        // expressions but not yet for projection).
        VariableType::Group(..) => SimpleType::Star,
    }
}

// -----------------------------------------------
// Refinement diagnostics
// -----------------------------------------------
//
// When `refine` returns `VariableType::Zero` we know the pattern produces
// the empty type under the active schema, but the typechecker doesn't
// know which dimension caused the failure. These helpers re-run the
// match in two stages (label first, then properties) so the warning
// message can point at the actual source. Under `Schema::star()` the
// refine never returns Zero, so these never fire on permissive sessions.

/// Diagnose why a node descriptor refined to `Zero`. Splits the cause
/// into "no schema entry has a compatible label" vs "labels match but
/// the property record disagrees".
fn diagnose_node_mismatch(schema: &Schema, query: &DescriptorType) -> String {
    let label_compatible: Vec<&DescriptorType> = schema
        .nodes
        .iter()
        .filter_map(node_descriptor_ref)
        .filter(|d| LabelType::is_subtype(&d.label, &query.label))
        .collect();

    if label_compatible.is_empty() {
        format!(
            "node pattern (:{}) does not match any node type in the active schema (label not in schema)",
            query.label
        )
    } else {
        let expected = describe_property_alternatives(&label_compatible);
        format!(
            "node pattern (:{} {}) does not match the schema — properties differ (schema expects {})",
            query.label, query.props, expected
        )
    }
}

/// Diagnose why an edge descriptor refined to `Zero`. Stages: same
/// directionality → label match → property match. Endpoint mismatches
/// fall through to a generic message; surfacing those clearly would
/// require carrying the query's left/right node descriptors here, which
/// is left as future work.
fn diagnose_edge_mismatch(schema: &Schema, query: &DescriptorType, dir: EdgeDir) -> String {
    let (arrow_open, arrow_close) = match dir {
        EdgeDir::Right => ("-[:", "]->"),
        EdgeDir::Left => ("<-[:", "]-"),
        EdgeDir::None => ("~[:", "]~"),
        EdgeDir::Any => ("-[:", "]-"),
    };

    let same_dir: Vec<&DescriptorType> = schema
        .edges
        .iter()
        .filter_map(|vt| match (vt, dir) {
            (VariableType::EdgeDirectional { desc, .. }, EdgeDir::Right | EdgeDir::Left) => {
                Some(desc)
            }
            (VariableType::EdgeNonDirectional { desc, .. }, EdgeDir::None) => Some(desc),
            // Any-direction matches both kinds — the diagnostic reports against
            // the union, so any schema edge is a candidate.
            (VariableType::EdgeDirectional { desc, .. }, EdgeDir::Any)
            | (VariableType::EdgeNonDirectional { desc, .. }, EdgeDir::Any) => Some(desc),
            _ => None,
        })
        .collect();

    if same_dir.is_empty() {
        return format!(
            "edge pattern {arrow_open}{}{arrow_close} does not match any edge type (no schema edges with this directionality)",
            query.label
        );
    }

    let label_compatible: Vec<&DescriptorType> = same_dir
        .into_iter()
        .filter(|d| LabelType::is_subtype(&d.label, &query.label))
        .collect();

    if label_compatible.is_empty() {
        return format!(
            "edge pattern {arrow_open}{}{arrow_close} does not match any edge type (label not in schema)",
            query.label
        );
    }

    let prop_compatible: Vec<&&DescriptorType> = label_compatible
        .iter()
        .filter(|d| PropertyType::is_subtype(&d.props, &query.props))
        .collect();

    if prop_compatible.is_empty() {
        let expected = describe_property_alternatives(&label_compatible);
        return format!(
            "edge pattern {arrow_open}{} {}{arrow_close} does not match the schema — properties differ (schema expects {})",
            query.label, query.props, expected
        );
    }

    // Label and props OK individually but full edge subtype still failed:
    // the endpoint constraints don't match. Don't try to be too specific
    // here — we don't have the query's endpoint descriptors at this
    // shallow point.
    format!(
        "edge pattern {arrow_open}{}{arrow_close} does not match the schema — endpoint types do not match",
        query.label
    )
}

fn node_descriptor_ref(vt: &VariableType) -> Option<&DescriptorType> {
    match vt {
        VariableType::Node(d) => Some(d),
        _ => None,
    }
}

fn describe_property_alternatives(candidates: &[&DescriptorType]) -> String {
    let parts: Vec<String> = candidates.iter().map(|d| format!("{}", d.props)).collect();
    parts.join(" or ")
}

/// Compact rendering of a `VariableType` for warning text. The default
/// `Display` uses paper-style brackets (⸨...⸩); user-facing diagnostics
/// look cleaner with the bracket-style query syntax instead. Unions (a
/// common output from `refine` against schemas with overlapping label
/// combinations) are rendered as "(:A) or (:B)".
/// Whether a math function can accept an argument of this type.
///
/// Optimistic, like the rest of the gradual rules here: `Star` passes
/// because the type is unknown, not wrong, and `int | NULL` passes
/// because that is exactly what inference reports for an optional
/// property — rejecting it would make every math function unusable on
/// the schemas this engine produces.
///
/// What null does **not** do is rescue a union: `str | NULL` is a type
/// error, because no value it admits is a number. Null passes only when
/// it is the whole type, which is the `null` literal.
fn numeric_arg_ok(t: &SimpleType) -> bool {
    matches!(t, SimpleType::Null) || has_numeric_branch(t)
}

fn has_numeric_branch(t: &SimpleType) -> bool {
    match t {
        // Zero is already empty; reporting it as a second error adds
        // nothing to the one that emptied it.
        SimpleType::Z | SimpleType::F | SimpleType::Star | SimpleType::Zero => true,
        SimpleType::Union(a, b) => has_numeric_branch(a) || has_numeric_branch(b),
        _ => false,
    }
}

/// Whether `null` is one of the values this type admits, so a function
/// over it reports `F | NULL` rather than a bare `F`.
fn type_admits_null(t: &SimpleType) -> bool {
    match t {
        SimpleType::Null | SimpleType::Star => true,
        SimpleType::Union(a, b) => type_admits_null(a) || type_admits_null(b),
        _ => false,
    }
}

/// Render two conflicting types so the reader can see *what* conflicts.
///
/// `short_var_type` keeps a message readable by printing the label alone,
/// which was enough while a join only ever conflicted on labels. Elaboration
/// now records a constant value filter's type in the descriptor
/// (`(x:Movie {title: 42})` carries `title :: int | float`), so the conflict
/// is routinely *inside the properties* and the short form degenerates to
/// "cannot be both (:Movie) and (:Movie)". When the short forms collide, fall
/// back to the full `Display`, which carries the record.
fn distinguishing_var_types(l: &VariableType, r: &VariableType) -> (String, String) {
    let (ls, rs) = (short_var_type(l), short_var_type(r));
    if ls == rs {
        (l.to_string(), r.to_string())
    } else {
        (ls, rs)
    }
}

fn short_var_type(t: &VariableType) -> String {
    match t {
        VariableType::Node(d) => format!("(:{})", d.label),
        VariableType::EdgeDirectional { desc, .. } => format!("-[:{}]->", desc.label),
        VariableType::EdgeNonDirectional { desc, .. } => format!("~[:{}]~", desc.label),
        VariableType::Union(a, b) => format!("{} or {}", short_var_type(a), short_var_type(b)),
        VariableType::Group(inner, _) => format!("group<{}>", short_var_type(inner)),
        VariableType::Null => "Null".to_string(),
        VariableType::Path => "path".to_string(),
        VariableType::Scalar(t) => t.to_string(),
        VariableType::Zero => "⊥".to_string(),
    }
}

/// ISO §22.14 CR 1 + §4.4.2: `Star` deferred to runtime; `Zero` is
/// surfaced as a typo / schema mismatch; lists / records / groups
/// would need Feature GA04.
fn is_orderable_per_iso_22_14(t: &SimpleType) -> bool {
    match t {
        SimpleType::Z
        | SimpleType::F
        | SimpleType::B
        | SimpleType::S
        | SimpleType::Star
        | SimpleType::Date
        | SimpleType::LocalDatetime => true,
        SimpleType::Zero => false,
        // ISO §22.14: null sorts (NULLS FIRST/LAST), it just has no ordering
        // *among* nulls. A `T ∪ Null` key stays orderable on its `T` half, so
        // Null must not veto the union arm below.
        SimpleType::Null => true,
        SimpleType::Union(a, b) => is_orderable_per_iso_22_14(a) && is_orderable_per_iso_22_14(b),
        // ISO §4.4.4 says reference values of the same base type are
        // *equality*-comparable, not ordering-comparable; without GA04
        // they cannot be sort keys.
        SimpleType::List(_)
        | SimpleType::Record(_)
        | SimpleType::Group(_)
        | SimpleType::Node
        | SimpleType::Edge
        | SimpleType::Path => false,
    }
}

/// Boundary variables are the first/last top-level node variables.
pub(crate) fn boundary_node_vars(p: &PathPattern) -> (Option<String>, Option<String>) {
    let mut vars: Vec<String> = Vec::new();
    collect_top_node_vars(p, &mut vars);
    let left = vars.first().cloned();
    let right = vars.last().cloned();
    (left, right)
}

fn collect_top_node_vars(p: &PathPattern, out: &mut Vec<String>) {
    match p {
        PathPattern::Node(d) => {
            if let Some(v) = d.as_ref().and_then(|d| d.var.clone()) {
                out.push(v);
            }
        }
        PathPattern::Concat(a, b) => {
            collect_top_node_vars(a, out);
            collect_top_node_vars(b, out);
        }
        PathPattern::Filter(inner, _) | PathPattern::Named { pattern: inner, .. } => {
            collect_top_node_vars(inner, out)
        }
        PathPattern::EdgeRight(_)
        | PathPattern::EdgeLeft(_)
        | PathPattern::EdgeUndirected(_)
        | PathPattern::EdgeAnyDirection(_)
        | PathPattern::Repeat { .. }
        | PathPattern::Questioned(_)
        | PathPattern::Union(_, _)
        | PathPattern::Join(_, _)
        | PathPattern::Selected { .. } => {}
    }
}

/// Count element variable declarations; WHERE references do not bind.
fn count_var_occurrences(p: &PathPattern, out: &mut HashMap<String, usize>) {
    let bump = |d: &Option<Descriptor>, out: &mut HashMap<String, usize>| {
        if let Some(v) = d.as_ref().and_then(|d| d.var.clone()) {
            *out.entry(v).or_insert(0) += 1;
        }
    };
    match p {
        PathPattern::Node(d)
        | PathPattern::EdgeRight(d)
        | PathPattern::EdgeLeft(d)
        | PathPattern::EdgeUndirected(d)
        | PathPattern::EdgeAnyDirection(d) => bump(d, out),
        PathPattern::Concat(a, b) | PathPattern::Union(a, b) | PathPattern::Join(a, b) => {
            count_var_occurrences(a, out);
            count_var_occurrences(b, out);
        }
        PathPattern::Filter(inner, _)
        | PathPattern::Questioned(inner)
        | PathPattern::Repeat { pattern: inner, .. }
        | PathPattern::Selected { pattern: inner, .. }
        | PathPattern::Named { pattern: inner, .. } => count_var_occurrences(inner, out),
    }
}

fn collect_selected<'a>(p: &'a PathPattern, out: &mut Vec<&'a PathPattern>) {
    match p {
        PathPattern::Selected { pattern, .. } => {
            out.push(p);
            collect_selected(pattern, out);
        }
        PathPattern::Concat(a, b) | PathPattern::Union(a, b) | PathPattern::Join(a, b) => {
            collect_selected(a, out);
            collect_selected(b, out);
        }
        PathPattern::Filter(inner, _)
        | PathPattern::Questioned(inner)
        | PathPattern::Repeat { pattern: inner, .. }
        | PathPattern::Named { pattern: inner, .. } => collect_selected(inner, out),
        PathPattern::Node(_)
        | PathPattern::EdgeRight(_)
        | PathPattern::EdgeLeft(_)
        | PathPattern::EdgeUndirected(_)
        | PathPattern::EdgeAnyDirection(_) => {}
    }
}

#[cfg(test)]
mod orderable_tests {
    use super::is_orderable_per_iso_22_14;
    use super::SimpleType;
    use std::collections::BTreeMap;

    #[test]
    fn scalars_and_star_are_orderable() {
        for t in [
            SimpleType::Z,
            SimpleType::F,
            SimpleType::B,
            SimpleType::S,
            SimpleType::Star,
        ] {
            assert!(
                is_orderable_per_iso_22_14(&t),
                "{t:?} should be orderable per §22.14"
            );
        }
    }

    #[test]
    fn zero_is_not_orderable() {
        // Zero typically comes from a strict-schema lookup of an
        // undeclared attribute, or from a contradictory constraint.
        // Either way the sort key cannot meaningfully order rows.
        assert!(!is_orderable_per_iso_22_14(&SimpleType::Zero));
    }

    #[test]
    fn lists_and_records_are_not_orderable_without_ga04() {
        assert!(!is_orderable_per_iso_22_14(&SimpleType::List(Box::new(
            SimpleType::Z
        ))));
        let mut fields = BTreeMap::new();
        fields.insert("k".into(), SimpleType::S);
        assert!(!is_orderable_per_iso_22_14(&SimpleType::Record(fields)));
        assert!(!is_orderable_per_iso_22_14(&SimpleType::Group(Box::new(
            SimpleType::Z
        ))));
    }

    #[test]
    fn union_orderable_iff_both_sides_orderable() {
        // int|str: both scalar → orderable in our model. ISO §4.4.2
        // would actually class this as not-essentially-comparable,
        // but our value_cmp returns None on cross-kind, which falls
        // through to the static accept here. A stricter pass could
        // reject cross-kind unions; documented as a known follow-up.
        let int_or_str = SimpleType::Union(Box::new(SimpleType::Z), Box::new(SimpleType::S));
        assert!(is_orderable_per_iso_22_14(&int_or_str));

        // int|list rejects.
        let int_or_list = SimpleType::Union(
            Box::new(SimpleType::Z),
            Box::new(SimpleType::List(Box::new(SimpleType::Z))),
        );
        assert!(!is_orderable_per_iso_22_14(&int_or_list));
    }
}
