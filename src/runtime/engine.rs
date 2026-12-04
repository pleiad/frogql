use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::model::graph::Props;
use crate::model::graph_access::GraphAccess;
use crate::model::value::{
    days_from_civil, parse_date_str, parse_datetime_str, Id, Path, PathValue, Value,
};
use crate::syntax::descriptor::Descriptor;
use crate::syntax::expr::{BinOp, Expr, UnOp};
use crate::syntax::path_pattern::PathPattern;
use crate::syntax::query::{
    Aggregator, GeneralSetKind, MatchStatement, NullsOrder, Query, ReturnItem, SetQuantifier,
    SortDir, SortKey, SortSpec,
};
use crate::typing::descriptor_type::DescriptorType;
use crate::typing::label_type::LabelType;
use crate::typing::property_type::PropertyType;
use crate::typing::simple_type::SimpleType;

use super::assignment::Assignment;
use super::cmp_values;
use super::eq_verdict;
use super::ltj::pattern_extract;
use super::ltj::triple_index::TripleIndex;
use super::path_select::apply_path_prefix;
use super::path_select::path_satisfies_mode;
use super::result::{ExprResult, IntermediateResult, QueryResult, ResultRow};
use super::EqVerdict;
use crate::syntax::path_prefix::{PathMode, PathPrefix, PathSearch, UnboundedSupport};

/// Finite evaluation policy for unbounded repetition inside `Selected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnboundedPolicy {
    /// No finite-making prefix; rejected by the typechecker.
    Forbidden,
    /// WALK + SHORTEST: length-ordered k-shortest search.
    Shortest { count: usize, groups: bool },
    /// TRAIL / SIMPLE / ACYCLIC: finite enumeration with mode pruning.
    Mode(PathMode),
}

fn unbounded_policy_for(prefix: Option<PathPrefix>) -> UnboundedPolicy {
    match prefix.and_then(|p| p.unbounded_support()) {
        Some(UnboundedSupport::Shortest { count, groups }) => {
            UnboundedPolicy::Shortest { count, groups }
        }
        Some(UnboundedSupport::Mode(m)) => UnboundedPolicy::Mode(m),
        None => UnboundedPolicy::Forbidden,
    }
}

/// Number of edges in a path = its length for shortest-path ranking.
fn path_edge_len(path: &Path) -> usize {
    path.0.iter().filter(|pv| pv.is_edge()).count()
}

/// The most recently appended edge of a path (paths alternate
/// `Node Edge Node ...`, so this is `path.0[len - 2]` when the path has
/// at least one edge). Used by the seeded repetition traversal to grow
/// the Group binding one hop at a time without indexing past a
/// node-only path.
fn last_edge_of(path: &Path) -> Option<PathValue> {
    path.0.iter().rev().find(|pv| pv.is_edge()).cloned()
}

/// The three edge orientations the SHORTEST BFS fast-path understands.
/// `EdgeAnyDirection` is deliberately excluded (it is a union of the
/// three and would need separate adjacency walks per direction).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BfsEdgeDir {
    /// `-[:L]->` — forward traversal follows outgoing edges to their target.
    Out,
    /// `<-[:L]-` — forward traversal follows incoming edges to their source.
    In,
    /// `~[:L]~` — symmetric; either endpoint reaches the other.
    Undirected,
}

/// If `p` is a single directed/undirected edge pattern, return its
/// descriptor and orientation. Any-direction and non-edge patterns → None.
fn single_edge_dir(p: &PathPattern) -> Option<(Option<&Descriptor>, BfsEdgeDir)> {
    match p {
        PathPattern::EdgeRight(d) => Some((d.as_ref(), BfsEdgeDir::Out)),
        PathPattern::EdgeLeft(d) => Some((d.as_ref(), BfsEdgeDir::In)),
        PathPattern::EdgeUndirected(d) => Some((d.as_ref(), BfsEdgeDir::Undirected)),
        _ => None,
    }
}

/// A node endpoint, optionally wrapped in a value `Filter` — the only two
/// shapes the BFS endpoint evaluator peels.
fn node_endpoint(p: &PathPattern) -> Option<&PathPattern> {
    match p {
        PathPattern::Node(_) => Some(p),
        PathPattern::Filter(inner, _) => node_endpoint(inner),
        _ => None,
    }
}

/// True for a plain `(x)` / `(x:ANY)` endpoint that constrains nothing —
/// any node qualifies. Such a side need not be materialized: membership is
/// universal and the per-node row is synthesized on demand.
/// Variables declared inside a selective (`ANY` / `SHORTEST`) pattern
/// other than its two endpoints. Restricting one before the search would
/// change which path is selected, so `match_pushdown_pins` leaves them.
fn selective_interior_vars(p: &PathPattern, out: &mut HashSet<String>) {
    match p {
        PathPattern::Selected { prefix, pattern } => {
            if prefix.search != PathSearch::All {
                let (left, right) = crate::typing::checker::boundary_node_vars(pattern);
                for v in pattern.freevars() {
                    if Some(&v) != left.as_ref() && Some(&v) != right.as_ref() {
                        out.insert(v);
                    }
                }
            }
            selective_interior_vars(pattern, out);
        }
        PathPattern::Concat(a, b) | PathPattern::Union(a, b) | PathPattern::Join(a, b) => {
            selective_interior_vars(a, out);
            selective_interior_vars(b, out);
        }
        PathPattern::Filter(inner, _)
        | PathPattern::Questioned(inner)
        | PathPattern::Repeat { pattern: inner, .. }
        | PathPattern::Named { pattern: inner, .. } => selective_interior_vars(inner, out),
        PathPattern::Node(_)
        | PathPattern::EdgeRight(_)
        | PathPattern::EdgeLeft(_)
        | PathPattern::EdgeUndirected(_)
        | PathPattern::EdgeAnyDirection(_) => {}
    }
}

fn is_unconstrained_node(p: &PathPattern) -> bool {
    match node_endpoint(p) {
        Some(PathPattern::Node(None)) => true,
        Some(PathPattern::Node(Some(d))) => {
            d.dtype.label == LabelType::Star
                && matches!(&d.dtype.props, PropertyType::Open(m) if m.is_empty())
                && d.value_preds.is_empty()
                && d.value_filters.is_empty()
        }
        _ => false,
    }
}

/// The bound variable of a node endpoint (peeking through a Filter).
fn endpoint_var(p: &PathPattern) -> Option<String> {
    match node_endpoint(p) {
        Some(PathPattern::Node(d)) => d.as_ref().and_then(|d| d.var.clone()),
        _ => None,
    }
}

/// Edge path-value of the reference kind matching the BFS direction.
fn bfs_edge_pv(dir: BfsEdgeDir, eid: Id) -> PathValue {
    match dir {
        BfsEdgeDir::Undirected => PathValue::EdgeUndirectional(eid),
        BfsEdgeDir::Out | BfsEdgeDir::In => PathValue::EdgeDirectional(eid),
    }
}

/// Reconstruct shortest path(s) from `s` to `t` through the BFS predecessor
/// DAG. Each returned sequence is in `s`→`t` order, alternating Node/Edge.
/// With `groups`, every minimum-length path is enumerated (up to a generous
/// cap guarding against pathological fan-out); otherwise a single path.
fn reconstruct_bfs_paths(
    s: Id,
    t: Id,
    preds: &HashMap<Id, Vec<(Id, Id)>>,
    dir: BfsEdgeDir,
    groups: bool,
) -> Vec<Vec<PathValue>> {
    if t == s {
        return vec![vec![PathValue::Node(s)]];
    }
    if !groups {
        // Single chain: follow the first predecessor back to the source.
        let mut rev = vec![PathValue::Node(t)];
        let mut cur = t;
        while cur != s {
            let Some(ps) = preds.get(&cur) else {
                return Vec::new(); // unreachable in a well-formed DAG
            };
            let (p, e) = ps[0];
            rev.push(bfs_edge_pv(dir, e));
            rev.push(PathValue::Node(p));
            cur = p;
        }
        rev.reverse();
        return vec![rev];
    }
    const CAP: usize = 100_000;
    let mut memo: HashMap<Id, Vec<Vec<PathValue>>> = HashMap::new();
    bfs_paths_to(t, s, preds, dir, &mut memo, CAP)
}

/// Memoized expansion: all `s`→`cur` sequences (in `s`..`cur` order),
/// capped to bound fan-out on dense shortest-path DAGs.
fn bfs_paths_to(
    cur: Id,
    s: Id,
    preds: &HashMap<Id, Vec<(Id, Id)>>,
    dir: BfsEdgeDir,
    memo: &mut HashMap<Id, Vec<Vec<PathValue>>>,
    cap: usize,
) -> Vec<Vec<PathValue>> {
    if cur == s {
        return vec![vec![PathValue::Node(s)]];
    }
    if let Some(v) = memo.get(&cur) {
        return v.clone();
    }
    let mut result: Vec<Vec<PathValue>> = Vec::new();
    if let Some(ps) = preds.get(&cur) {
        for &(p, e) in ps {
            for mut sub in bfs_paths_to(p, s, preds, dir, memo, cap) {
                sub.push(bfs_edge_pv(dir, e));
                sub.push(PathValue::Node(cur));
                result.push(sub);
                if result.len() >= cap {
                    break;
                }
            }
            if result.len() >= cap {
                break;
            }
        }
    }
    memo.insert(cur, result.clone());
    result
}

/// One side of a SHORTEST pattern's endpoints, resolved to either the
/// universal set (any node) or an explicit candidate map keyed by node id.
enum BfsEndpoint {
    /// `(x)` with no constraint — every node is a candidate.
    All { var: Option<String> },
    /// A constrained endpoint, materialized once. Maps node id → the row
    /// that bound it (so the endpoint's own variable/path survive).
    Set { rows: HashMap<Id, ResultRow> },
}

impl BfsEndpoint {
    /// Number of driving sources this side offers; `None` for the
    /// universal set (which can never drive the search).
    fn finite_len(&self) -> Option<usize> {
        match self {
            BfsEndpoint::All { .. } => None,
            BfsEndpoint::Set { rows } => Some(rows.len()),
        }
    }

    fn contains(&self, id: Id) -> bool {
        match self {
            BfsEndpoint::All { .. } => true,
            BfsEndpoint::Set { rows } => rows.contains_key(&id),
        }
    }

    /// The row binding this endpoint to `id`: the materialized one for a
    /// `Set`, or a synthesized single-node row for `All`.
    fn row_for(&self, id: Id) -> ResultRow {
        match self {
            BfsEndpoint::All { var } => ResultRow::new(
                Path(vec![PathValue::Node(id)]),
                Assignment::from_optional(var.as_deref(), PathValue::Node(id)),
            ),
            BfsEndpoint::Set { rows } => rows.get(&id).cloned().unwrap_or_else(|| {
                ResultRow::new(Path(vec![PathValue::Node(id)]), Assignment::new())
            }),
        }
    }
}

/// Min-heap entry for the k-shortest repetition search. `BinaryHeap` is a
/// max-heap, so `Ord` is reversed to pop the *shortest* path first; the
/// monotone `seq` tie-breaks equal lengths deterministically.
struct ShortestEntry {
    len: usize,
    seq: usize,
    reps: usize,
    row: ResultRow,
}

impl PartialEq for ShortestEntry {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.seq == other.seq
    }
}
impl Eq for ShortestEntry {}
impl PartialOrd for ShortestEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ShortestEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed: a smaller length compares as "greater" so the max-heap
        // yields it first; tie-break on the smaller seq.
        other
            .len
            .cmp(&self.len)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// Apply value predicates pushed down by the optimizer to raw graph properties.
/// Missing key → predicate is null → reject.
fn check_value_preds(preds: &[(String, BinOp, Value)], props: &Props) -> bool {
    preds
        .iter()
        .all(|(attr, op, expected)| match props.get(attr) {
            Some(actual) => cmp_values(actual, *op, expected),
            None => false,
        })
}

/// Smaller cap wins; both inputs honor the runtime's `0 = unbounded`
/// convention. Callers must short-circuit `Query.limit == Some(0)`
/// upstream — that's a real "return zero rows" request and would
/// otherwise be mistranslated to "unbounded" here.
fn combine_limits(query_limit: Option<u32>, runtime_limit: usize) -> usize {
    match (query_limit, runtime_limit) {
        (None, n) => n,
        (Some(q), 0) => q as usize,
        (Some(q), n) => (q as usize).min(n),
    }
}

/// Runtime engine for evaluating GQL path patterns on a graph.
/// Generic over `GraphAccess` — works with both in-memory MemoryGraphStore and file-backed GraphStore.
///
/// Optimizations:
/// - Label-indexed scanning: uses label index when descriptor has a simple label
/// - Adjacency-driven concat: uses adjacency lists when right side is an edge/node pattern
pub struct Runtime<'g, G: GraphAccess> {
    pub graph: &'g G,
    /// Shared LTJ TripleIndex. Built lazily on the first query that needs
    /// it; held as an Arc so callers (REPL, Python `Connection`, benches)
    /// can pre-build at open time and pass the same instance into every
    /// fresh Runtime they spawn — without rebuilding the ~700ms (SF0.1) /
    /// multi-second (SF1) six-ordering sort each time. Wrapped in a
    /// RefCell so internal lazy initialization stays an immutable-self
    /// API for callers.
    triple_index: RefCell<Option<Arc<TripleIndex>>>,
    /// Shared LTJ index for **any-direction** edges (`-[e]-`): every edge
    /// mirrored both senses (see `TripleIndex::from_graph_anydir`). Built
    /// lazily and separately from `triple_index` — only queries that
    /// actually contain an any-direction edge pay for it, and directed /
    /// `~` queries keep using the un-mirrored `triple_index`.
    anydir_index: RefCell<Option<Arc<TripleIndex>>>,
    /// Memoization for `EXISTS` / `NOT EXISTS` predicates. Keyed by
    /// the body's `Box<Query>` heap address, which stays stable while
    /// the compiled AST is alive. Across queries the address is *not*
    /// stable: once a query AST is dropped, its allocation can be
    /// recycled by a subsequent parse with a different body. The
    /// runtime clears the cache at the top of every public entry
    /// point (`run`, `run_with_limit`, `run_query`) to keep the
    /// memoization scoped to one top-level execution. The cached
    /// value is one of:
    ///   - `Uncorrelated(bool)` — the body shares no variable with
    ///     the outer scope; the bool records whether any row exists.
    ///   - `Correlated { keys, set }` — the body shares variables
    ///     with the outer scope; `set` holds the value-tuples on
    ///     those `keys` for every body row, so a per-outer-row probe
    ///     is one O(1) hash lookup. The body runs once per Runtime.
    exists_cache: RefCell<HashMap<usize, ExistsCache>>,
    /// Memoization for `VALUE { ... }` value subqueries. Same heap-ptr
    /// keying and per-execution clearing discipline as `exists_cache`.
    /// Each body is evaluated once, projected + sorted per correlation
    /// group, and reduced to one value per group; per outer row the
    /// predicate is one O(1) hash probe.
    value_subquery_cache: RefCell<HashMap<usize, ValueSubqueryCache>>,
    /// Set only while evaluating `PathPattern::Selected`.
    unbounded_policy: Cell<UnboundedPolicy>,
    /// Node ids an earlier MATCH clause bound, per variable, while a later
    /// clause sharing that variable runs (`match_pushdown_pins`). Read by
    /// `get_candidate_nodes`, so a scan — and the endpoint set a shortest
    /// search starts from — covers only values the join would keep.
    candidate_pins: RefCell<HashMap<String, Arc<Vec<Id>>>>,
    /// Node ids each variable holds across the rows a RETURN is being
    /// projected over, set only while one carries a subquery. A `VALUE`
    /// body that has to be materialised reads it to run restricted to the
    /// correlation values that will actually be probed (`value_body_pins`).
    value_pins_hint: RefCell<HashMap<String, Arc<Vec<Id>>>>,
    /// Variables with *group* degree of reference (ISO §4.11.5) in the query
    /// being executed: those declared inside a quantified path primary. Set
    /// at the top of `run_query` from the MATCH chain and consulted when
    /// classifying an aggregate — `SUM(x.p)` over a group reduces the group's
    /// own list *within* each match (§22.7, NOTE 78), while `SUM(x.p)` over a
    /// singleton is the ordinary row aggregate that collapses the rows. The
    /// two produce different row counts, so the choice cannot be deferred.
    group_vars: RefCell<HashSet<String>>,
    /// Local bindings introduced by an enclosing list comprehension
    /// (`[x IN ... | ...]`), used as a scope stack. `Expr::Var` /
    /// `Expr::AttrLookup` consult it before the pattern `Assignment`, so a
    /// comprehension element (a `Value`, which `Assignment` cannot hold)
    /// resolves correctly. Pushed/popped per element during evaluation.
    comprehension_scope: RefCell<Vec<(String, Value)>>,
    /// Outer bindings made visible inside a *parameter-correlated* subquery
    /// body — outer variables referenced in the body's WHERE/RETURN but not
    /// bound by the body's own pattern. `Expr::Var` / `Expr::AttrLookup`
    /// fall back to this (a stack, innermost last) when the local
    /// `Assignment` does not bind the name. Set per outer row while the
    /// correlated body runs.
    correlation_scope: RefCell<Vec<Assignment>>,
    /// Which vector-search strategy to use and how. Interior mutability
    /// keeps every `Runtime` method on `&self`, the same reason
    /// `unbounded_policy` is a `Cell`. Defaults come from the
    /// environment; the benchmark driver overrides them per run.
    vec_cfg: RefCell<crate::runtime::vsearch::VecCfg>,
    /// The kill switches this runtime consults (`runtime::cfg`). A `Cell`
    /// for the reason `vec_cfg` is a `RefCell`: every method stays on
    /// `&self`. Defaults come from the environment; a test sets them per
    /// runtime, which is what lets the tests that toggle them share a
    /// process.
    cfg: Cell<crate::runtime::cfg::RuntimeCfg>,
    /// Counters from the last `NEAREST` evaluation. The benchmark reads
    /// which arm actually ran, which is not always the one requested.
    last_vec_stats: RefCell<crate::runtime::vsearch::VecStats>,
    /// Whether the last top-level ORDER BY was answered by the btree walk
    /// (`try_btree_ltj_real`). Diagnostic, for the tests that pin which
    /// queries take it.
    last_btree_walk: Cell<bool>,
    /// Wall-clock budget the LTJ search and the vector walks consult, so
    /// a query that will not finish stops instead of being waited on.
    /// Unarmed by default and never armed by the REPL: an expired budget
    /// yields a **partial** result, and a partial result handed back
    /// unlabelled is indistinguishable from an answer. See
    /// `runtime::budget`.
    budget: crate::runtime::budget::Budget,
    /// The limit `budget` is re-armed with at the top of every top-level
    /// execution, so one setting covers each query separately rather than
    /// the whole session.
    budget_limit: Cell<Option<std::time::Duration>>,
}

/// Cached evaluation result for an existential predicate.
enum ExistsCache {
    Uncorrelated(bool),
    Correlated {
        /// Hash of `(value at correlation[0], correlation[1], ...)` tuples
        /// (correlation variables sorted by name) for every row of the
        /// body's evaluation. The probe key is rebuilt from the caller's
        /// `correlation` slice per outer row, so the names live there.
        set: HashSet<Vec<PathValue>>,
    },
    /// Per-correlation-key pinned anti/semi-join. Instead of materialising
    /// the body over the whole graph once (the `Correlated` variant), the
    /// body pattern is run per outer row with the correlation variables
    /// pinned to that row's node ids (`try_ltj_with_pins`), and the
    /// non-emptiness verdict is memoised by correlation tuple. Chosen when
    /// the body is LTJ-pinnable; far cheaper than a global materialisation
    /// when the outer side binds few distinct correlation tuples (the
    /// LDBC IC4 / IC10 anti-join shape: one person → a handful of friends).
    CorrelatedPinned {
        /// Memoised non-emptiness per correlation tuple (same key order as
        /// `Correlated::set`).
        memo: HashMap<Vec<PathValue>, bool>,
    },
}

/// Cached evaluation of a `VALUE { ... }` subquery: the per-correlation
/// projected value. `keys` are the correlation variable names (sorted);
/// `map` sends a correlation tuple to the subquery's single projected
/// value (after the body's ORDER BY + LIMIT 1). Uncorrelated bodies use
/// an empty `keys` and a single entry under the empty tuple.
struct ValueSubqueryCache {
    /// Correlation tuple → projected value. The probe key (same sorted
    /// correlation-variable order) is rebuilt from the caller's `keys`
    /// slice per outer row, so the names need not be stored here.
    map: HashMap<Vec<PathValue>, Value>,
    /// `false`: `map` was fully materialised over the whole graph in one
    /// pass — a missing key means the bucket is genuinely empty (→ Null).
    /// `true`: `map` is filled lazily, one entry per outer correlation
    /// tuple, by pinning the body to that tuple's node ids — a missing key
    /// means "not computed yet, run the pinned probe now". The pinned mode
    /// avoids materialising the body across the entire graph when the
    /// outer side binds few distinct tuples (LDBC IC7's arg-max-per-liker).
    pinned: bool,
    /// What a tuple with no body rows projects to, for a materialised
    /// `map` (`pinned == false`). `Null` for a plain projection; for an
    /// aggregate without GROUP BY it is the aggregate over the empty set,
    /// so `VALUE { ... RETURN COUNT(x) }` over nothing is `0`, not `Null`.
    empty: Value,
    /// For a `map` materialised with its correlation variables restricted
    /// to the rows being projected (`value_body_pins`): the node ids each
    /// variable was restricted to. A tuple inside them that is missing from
    /// `map` is a genuinely empty bucket; one outside was never computed.
    coverage: Option<HashMap<String, Arc<Vec<Id>>>>,
}

impl ValueSubqueryCache {
    /// Whether a missing `probe` means an empty bucket (`true`) or a
    /// tuple this map never looked at (`false`).
    fn covers(&self, keys: &[String], probe: &[PathValue]) -> bool {
        let Some(cov) = &self.coverage else {
            return !self.pinned;
        };
        keys.iter()
            .zip(probe)
            .all(|(k, pv)| match (cov.get(k), pv) {
                (None, _) => true,
                (Some(ids), PathValue::Node(id)) => ids.binary_search(id).is_ok(),
                (Some(_), _) => false,
            })
    }
}

/// Restores `Runtime::value_pins_hint` when a projection ends.
struct ValueHintGuard<'a> {
    cell: &'a RefCell<HashMap<String, Arc<Vec<Id>>>>,
    prev: Option<HashMap<String, Arc<Vec<Id>>>>,
}

impl Drop for ValueHintGuard<'_> {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            *self.cell.borrow_mut() = prev;
        }
    }
}

// `G: 'g` is implied by the `&'g G` field; stated explicitly so the
// engine compiles on the MSRV (1.71), whose borrow checker does not infer
// it for associated functions like `Self::value_type`.
impl<'g, G: GraphAccess + 'g> Runtime<'g, G> {
    pub fn new(graph: &'g G) -> Self {
        Self {
            graph,
            triple_index: RefCell::new(None),
            anydir_index: RefCell::new(None),
            exists_cache: RefCell::new(HashMap::new()),
            value_subquery_cache: RefCell::new(HashMap::new()),
            unbounded_policy: Cell::new(UnboundedPolicy::Forbidden),
            candidate_pins: RefCell::new(HashMap::new()),
            value_pins_hint: RefCell::new(HashMap::new()),
            group_vars: RefCell::new(HashSet::new()),
            comprehension_scope: RefCell::new(Vec::new()),
            correlation_scope: RefCell::new(Vec::new()),
            vec_cfg: RefCell::new(crate::runtime::vsearch::VecCfg::from_env()),
            cfg: Cell::new(crate::runtime::cfg::RuntimeCfg::from_env()),
            last_vec_stats: RefCell::new(crate::runtime::vsearch::VecStats::default()),
            last_btree_walk: Cell::new(false),
            budget: crate::runtime::budget::Budget::unlimited(),
            budget_limit: Cell::new(None),
        }
    }

    /// Construct a Runtime that already knows about a pre-built LTJ
    /// TripleIndex — typically built once when the database is opened and
    /// shared (via Arc) across every Runtime spawned for that connection.
    /// Cheap: the Arc clone is one atomic increment.
    pub fn with_triple_index(graph: &'g G, idx: Arc<TripleIndex>) -> Self {
        Self {
            graph,
            triple_index: RefCell::new(Some(idx)),
            anydir_index: RefCell::new(None),
            exists_cache: RefCell::new(HashMap::new()),
            value_subquery_cache: RefCell::new(HashMap::new()),
            unbounded_policy: Cell::new(UnboundedPolicy::Forbidden),
            candidate_pins: RefCell::new(HashMap::new()),
            value_pins_hint: RefCell::new(HashMap::new()),
            group_vars: RefCell::new(HashSet::new()),
            comprehension_scope: RefCell::new(Vec::new()),
            correlation_scope: RefCell::new(Vec::new()),
            vec_cfg: RefCell::new(crate::runtime::vsearch::VecCfg::from_env()),
            cfg: Cell::new(crate::runtime::cfg::RuntimeCfg::from_env()),
            last_vec_stats: RefCell::new(crate::runtime::vsearch::VecStats::default()),
            last_btree_walk: Cell::new(false),
            budget: crate::runtime::budget::Budget::unlimited(),
            budget_limit: Cell::new(None),
        }
    }

    /// The kill switches in force.
    pub fn cfg(&self) -> crate::runtime::cfg::RuntimeCfg {
        self.cfg.get()
    }

    /// Override the kill switches for this runtime. The LTJ index is built
    /// once, by the first query that needs it, in the representation in
    /// force then, so `ltj_compact` has to be set before that.
    pub fn set_cfg(&self, cfg: crate::runtime::cfg::RuntimeCfg) {
        self.cfg.set(cfg);
    }

    /// Build the LTJ TripleIndex now (if not already cached) and return the
    /// shared Arc. Use it in long-lived sessions (REPL, Python Connection,
    /// benchmarks) at open time to amortize the build cost — every Runtime
    /// constructed afterwards via `with_triple_index` is instant.
    /// Read the active vector-search configuration.
    pub fn vec_cfg(&self) -> crate::runtime::vsearch::VecCfg {
        self.vec_cfg.borrow().clone()
    }

    /// Override the vector-search configuration for this runtime.
    pub fn set_vec_cfg(&self, cfg: crate::runtime::vsearch::VecCfg) {
        *self.vec_cfg.borrow_mut() = cfg;
    }

    /// Counters from the most recent `NEAREST` evaluation.
    pub fn last_vec_stats(&self) -> crate::runtime::vsearch::VecStats {
        self.last_vec_stats.borrow().clone()
    }

    /// Whether the most recent `run_query` answered its ORDER BY with the
    /// btree walk (`try_btree_ltj_real`) rather than by running the match
    /// and sorting it. Diagnostic: the answer is the same either way.
    pub fn last_query_walked_btree(&self) -> bool {
        self.last_btree_walk.get()
    }

    /// Bound each query to `limit` of wall clock, or remove the bound
    /// with `None`.
    ///
    /// A query that runs out returns **whatever the search had reached**,
    /// which is a partial result and not an answer: any caller that sets
    /// a budget must consult `query_timed_out` and label its output. The
    /// budget is cooperative and covers the LTJ search and the vector
    /// walks only — `runtime::budget` lists exactly where, and what it
    /// does not cover.
    pub fn set_query_budget(&self, limit: Option<std::time::Duration>) {
        self.budget_limit.set(limit);
        self.budget.arm(limit);
    }

    /// Register a flag that stops the search when it turns true — a
    /// signal handler, or another thread. The result is partial in
    /// exactly the way a timed-out one is, and `query_timed_out` reports
    /// both. Clearing the flag between queries is the caller's job.
    pub fn set_cancel_flag(&self, flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>) {
        self.budget.set_cancel_flag(flag);
    }

    /// Did the last top-level execution stop early — out of budget or
    /// cancelled? False whenever neither was set.
    pub fn query_timed_out(&self) -> bool {
        self.budget.tripped()
    }

    pub(crate) fn budget(&self) -> &crate::runtime::budget::Budget {
        &self.budget
    }

    pub(crate) fn set_last_vec_stats(&self, s: crate::runtime::vsearch::VecStats) {
        *self.last_vec_stats.borrow_mut() = s;
    }

    /// Evaluate the match chain with no vector-search post-processing.
    /// The strategies call this rather than `run_query` so they see raw
    /// pattern rows, and so `run_query` cannot recurse into itself.
    /// Evaluate the match chain, applying a `NEAREST` clause if there is
    /// one. Rows come back nearest-first with the distance bound.
    fn run_match_chain_or_nearest(&self, query: &Query, limit: usize) -> IntermediateResult {
        // The type checker proved the chain binds nothing: skip it, and let
        // the projection run over the empty table (a row aggregate still
        // yields its one row there).
        if query.match_known_empty {
            return IntermediateResult::new(Vec::new());
        }
        let clause = match &query.nearest {
            Some(c) => c,
            None => return self.run_match_chain(query, limit),
        };
        let cfg = self.vec_cfg();
        // A query vector that names a pattern variable is one search per
        // anchor, not one search: it cannot be resolved before the
        // pattern runs, so it takes its own arm.
        let anchors = crate::runtime::vsearch::correlated::anchor_vars(clause);
        if !anchors.is_empty() {
            return crate::runtime::vsearch::correlated::run_correlated(
                self, query, clause, &anchors, &cfg,
            );
        }
        match crate::runtime::vsearch::resolve_spec(self, clause) {
            Ok(spec) => crate::runtime::vsearch::run_nearest(self, query, &spec, &cfg),
            Err(e) => {
                // A query vector that will not evaluate cannot select
                // anything; an empty result is the honest answer, and the
                // reason is recorded for the diagnostics.
                let mut stats = crate::runtime::vsearch::VecStats {
                    arm: "none",
                    fallback_reason: Some(e),
                    ..Default::default()
                };
                if cfg.debug {
                    stats.print();
                }
                stats.accepted = 0;
                self.set_last_vec_stats(stats);
                IntermediateResult::new(Vec::new())
            }
        }
    }

    pub(crate) fn run_match_chain_plain(&self, query: &Query, limit: usize) -> IntermediateResult {
        self.run_match_chain(query, limit)
    }

    /// Run `pattern` with variables pinned to node ids. Used by the
    /// pre-filter strategy, which re-runs the whole pattern once per
    /// candidate neighbour. `None` when the pattern does not decompose.
    pub(crate) fn run_pinned(
        &self,
        pattern: &PathPattern,
        pins: &[(&str, u32)],
        limit: usize,
    ) -> Option<IntermediateResult> {
        let index = self.triple_index();
        self.pinned_run_multi(pattern, &index, pins, limit)
    }

    pub fn warm_triple_index(&self) -> Arc<TripleIndex> {
        self.triple_index().clone()
    }

    /// The cached index, without building one. `None` means the cache is
    /// cold — after a mutation, that a refresh fell back to a rebuild.
    /// Exists so a test can tell "maintained" from "dropped and rebuilt",
    /// which every answer-level comparison is blind to.
    pub fn peek_triple_index(&self) -> Option<Arc<TripleIndex>> {
        self.triple_index.borrow().clone()
    }

    /// Bring the cached LTJ indexes up to date with the graph, and drop
    /// the EXISTS / value-subquery memos. Callers invoke this after a
    /// successful DML so subsequent reads see the post-mutation state.
    ///
    /// This used to drop the indexes outright, which made every mutation
    /// cost a full rebuild — `O(E log E)`, 670 ms at LDBC SF0.1 and 252
    /// seconds, measured, at 617 M edges — to account for a change of a
    /// handful of edges. Now the static payload is kept and a small
    /// delta is recomputed beside it (`ltj::delta`); the rebuild happens
    /// only when there is no delta that can express the change: a
    /// backend with no overlay to read, an edge whose *labels* moved
    /// (the delta can add and remove, not relabel), or a delta grown
    /// past `MAX_DELTA_TRIPLES`.
    ///
    /// Dropping is always the safe answer, so every one of those cases
    /// falls back to it rather than to a guess.
    /// The cached plain LTJ index, if one is built, for handing to another
    /// `Runtime` that should share it rather than build its own.
    ///
    /// `run_dm` builds a `Runtime` of its own to evaluate a DM's MATCH
    /// chain, and a comma-join there takes the ordinary LTJ path. Without
    /// this handle that `Runtime` starts cold and rebuilds all six
    /// orderings per statement — 37 ms on a 90 k-edge graph, flat, against
    /// 0.0 ms for the same statement with a single-pattern MATCH. Returns
    /// `None` when nothing is warm yet, which is exactly the old
    /// build-on-demand behaviour.
    pub fn triple_index_handle(&self) -> Option<Arc<TripleIndex>> {
        self.triple_index.borrow().clone()
    }

    pub fn invalidate_caches(&self) {
        self.refresh_or_drop(&self.triple_index);
        self.refresh_or_drop(&self.anydir_index);
        self.exists_cache.borrow_mut().clear();
        self.value_subquery_cache.borrow_mut().clear();
    }

    fn refresh_or_drop(&self, slot: &RefCell<Option<Arc<TripleIndex>>>) {
        let current = slot.borrow().clone();
        let next = current
            .as_deref()
            .filter(|_| self.cfg().ltj_delta)
            .and_then(|idx| crate::runtime::ltj::delta::rebase(idx, self.graph))
            .map(Arc::new);
        *slot.borrow_mut() = next;
    }

    /// Read the persisted index if there is a usable one, else build it.
    ///
    /// Building is `O(E log E)` and lands entirely at open: 670 ms at LDBC
    /// SF0.1 and 252 seconds, measured, on a 617 M-edge RDF dump — every
    /// session, for a structure that is a pure function of a graph that
    /// did not change. `ltj_build` writes it to `<db>.ltj` once; this
    /// reads it back.
    ///
    /// A rejected sidecar is never an error. Every reason
    /// `persist::Reject` can give — absent, stale, other endianness, other
    /// representation — means the file cannot describe this index, and the
    /// only correct response is to compute it. The reason is printed under
    /// `FROGQL_TRACE_OPEN` so a silently-unused sidecar is diagnosable;
    /// staying quiet about it is how a 25 GiB file gets written and never
    /// read.
    ///
    /// `RuntimeCfg::ltj_force_build` (`FROGQL_LTJ_SOURCE=build`) forces the
    /// rebuild, which is what the differential test needs to compare the
    /// two against each other.
    ///
    /// The succ-0 acceleration tables are rebuilt here on either path — from
    /// the sidecar as well as from the graph — so their cost gets a trace
    /// phase of its own. The sidecar exists because open-time work on a
    /// large graph once cost two minutes; nothing added to open should be
    /// able to grow back into that without showing up in the trace first.
    fn load_or_build_triple_index(&self) -> TripleIndex {
        let before = crate::runtime::ltj::compact::succ_table_nanos();
        let index = self.load_or_build_triple_index_inner();
        if std::env::var("FROGQL_TRACE_OPEN").is_ok() {
            let spent = crate::runtime::ltj::compact::succ_table_nanos() - before;
            eprintln!("  LTJ succ0 tables: {:.0} ms", spent as f64 / 1_000_000.0);
        }
        index
    }

    fn load_or_build_triple_index_inner(&self) -> TripleIndex {
        use crate::runtime::ltj::persist;
        let cfg = self.cfg();
        let forced_build = cfg.ltj_force_build;
        let key = self.graph.index_sidecar_key();
        let want_compact = cfg.ltj_compact;
        if !forced_build {
            // Bytes first: a store that was handed a sidecar has no path
            // to look beside, and `read_for` on its empty path would only
            // report `Missing`.
            if let (Some(key), Some(bytes)) = (&key, self.graph.index_sidecar_bytes()) {
                match persist::decode(bytes, key, want_compact) {
                    Ok(mut idx) => {
                        idx.stamp_overlay(self.graph);
                        return idx;
                    }
                    Err(why) => {
                        if std::env::var("FROGQL_TRACE_OPEN").is_ok() {
                            eprintln!("  LTJ sidecar bytes not used: {why}");
                        }
                    }
                }
            }
            if let Some(key) = &key {
                match persist::read_for(key, want_compact) {
                    Ok(mut idx) => {
                        // A loaded index describes the on-disk image. The
                        // sidecar key is withheld while the overlay holds
                        // anything that would change a triple, so there
                        // is nothing to catch up on — but the stamp still
                        // has to record where the overlay stands, or the
                        // *next* mutation would be measured from zero and
                        // re-add edges the base already holds.
                        idx.stamp_overlay(self.graph);
                        return idx;
                    }
                    Err(persist::Reject::Missing) => {}
                    Err(why) => {
                        if std::env::var("FROGQL_TRACE_OPEN").is_ok() {
                            eprintln!("  LTJ sidecar not used: {why}");
                        }
                    }
                }
            }
        }
        let index = TripleIndex::from_graph_repr(self.graph, want_compact);
        if let Some(key) = &key {
            self.persist_index(&index, key);
        }
        index
    }

    /// Write the index just built, so the next session reads it.
    ///
    /// This is a deliberate exception to the rule that a rebuilt
    /// structure is not persisted by default, and it is worth stating why
    /// rather than leaving the reader to notice the contradiction. The
    /// rule exists so nobody pays disk they did not ask for. What changed
    /// is both sides of that trade: the default representation is now the
    /// compact one, roughly a third the size, and the cost it avoids is
    /// 252 seconds — measured — at every open of a 617 M-edge graph, for
    /// a pure function of a file that did not change. A third of a minute
    /// per session against a one-time write is not the trade the rule was
    /// written against.
    ///
    /// The recovery story is unchanged: deleting `<db>.ltj` forces a
    /// rebuild, and every rejection is a rebuild rather than an error.
    /// `RuntimeCfg::ltj_persist` (`FROGQL_LTJ_PERSIST=0`) switches the write
    /// off for a session that wants the index and not the file.
    ///
    /// Failures are silent by design. The index is in hand and the query
    /// is about to run; a read-only directory is a reason not to have a
    /// sidecar, not a reason to fail a query. `FROGQL_TRACE_OPEN` prints
    /// what happened, so a sidecar that never appears is diagnosable.
    fn persist_index(&self, index: &TripleIndex, key: &crate::model::graph_access::SidecarKey<'_>) {
        use crate::runtime::ltj::persist;
        if !self.cfg().ltj_persist {
            return;
        }
        let trace = std::env::var("FROGQL_TRACE_OPEN").is_ok();
        match persist::write_for(index, key) {
            Ok(()) => {
                if trace {
                    eprintln!(
                        "  LTJ sidecar written: {}",
                        persist::path_for(key.path).display()
                    );
                }
            }
            Err(e) => {
                if trace {
                    eprintln!("  LTJ sidecar not written: {e}");
                }
            }
        }
    }

    /// Lazily build (or return) the cached LTJ TripleIndex. Idempotent —
    /// called from every `run_join` / `run_concat_pattern` site that needs
    /// the index, but the build only runs once per `Runtime` instance
    /// (and never if `with_triple_index` already provided one).
    fn triple_index(&self) -> Arc<TripleIndex> {
        if self.triple_index.borrow().is_none() {
            let idx = Arc::new(self.load_or_build_triple_index());
            *self.triple_index.borrow_mut() = Some(idx);
        }
        self.triple_index
            .borrow()
            .clone()
            .expect("triple index just built")
    }

    /// Lazily build (or return) the cached any-direction LTJ index. Only
    /// called when a query actually contains an any-direction edge, so a
    /// workload without `-[e]-` never pays the mirror-build cost.
    fn anydir_index(&self) -> Arc<TripleIndex> {
        if self.anydir_index.borrow().is_none() {
            let idx = Arc::new(TripleIndex::from_graph_anydir(
                self.graph,
                self.cfg().ltj_compact,
            ));
            *self.anydir_index.borrow_mut() = Some(idx);
        }
        self.anydir_index
            .borrow()
            .clone()
            .expect("anydir index just built")
    }

    pub fn run(&self, pattern: &PathPattern) -> IntermediateResult {
        self.exists_cache.borrow_mut().clear();
        // Each top-level execution gets the whole budget, not a
        // share of a session-wide one.
        self.budget.restart(self.budget_limit.get());
        self.value_subquery_cache.borrow_mut().clear();
        // A raw pattern carries no selected-prefix context, so unbounded repetition
        // (if any) has no license here.
        self.unbounded_policy.set(UnboundedPolicy::Forbidden);
        self.run_path_pattern(pattern, 0)
    }

    /// Run with a result limit (0 = unlimited). Stops early once limit is reached.
    pub fn run_with_limit(&self, pattern: &PathPattern, limit: usize) -> IntermediateResult {
        self.exists_cache.borrow_mut().clear();
        // Each top-level execution gets the whole budget, not a
        // share of a session-wide one.
        self.budget.restart(self.budget_limit.get());
        self.value_subquery_cache.borrow_mut().clear();
        self.unbounded_policy.set(UnboundedPolicy::Forbidden);
        self.run_path_pattern(pattern, limit)
    }

    /// Run a full Query (MATCH ... WHERE ... RETURN [LIMIT N]).
    ///
    /// `limit` semantics differ between the two paths: with no aggregates
    /// it caps input rows (early termination); with aggregates it caps
    /// output rows after grouping (truncating input would corrupt counts).
    /// `Query.limit == Some(0)` short-circuits to empty per ISO §LIMIT;
    /// otherwise the in-query and caller caps combine via `combine_limits`.
    pub fn run_query(&self, query: &Query, limit: usize) -> QueryResult {
        // The exists_cache is keyed by body heap address, which is only
        // unique while the AST is alive. A long-lived Runtime (REPL,
        // benches) reuses freed addresses across queries, so a stale
        // entry from a prior body would silently satisfy a new EXISTS
        // probe. Scope memoization to one top-level execution.
        self.exists_cache.borrow_mut().clear();
        // Each top-level execution gets the whole budget, not a
        // share of a session-wide one.
        self.budget.restart(self.budget_limit.get());
        self.value_subquery_cache.borrow_mut().clear();
        // ISO §4.11.5 group degree of reference, collected once per execution
        // so aggregate classification below is a set lookup, not a re-walk.
        *self.group_vars.borrow_mut() = query
            .matches
            .iter()
            .flat_map(|m| m.pattern().group_vars())
            .collect();
        // ISO §LIMIT: `Some(0)` is "return zero rows", distinct from
        // the runtime's `0 = unbounded`. Honor it before any pattern work.
        if query.limit == Some(0) {
            return match &query.returns {
                None => QueryResult::Raw(IntermediateResult::empty()),
                Some(_) => QueryResult::Projected(Vec::new()),
            };
        }
        let limit = combine_limits(query.limit, limit);
        let has_order = query.order_by.is_some();
        let has_column_sort_key = query.order_by.as_ref().is_some_and(|specs| {
            specs.iter().any(|s| {
                matches!(
                    s.key,
                    SortKey::Column(_) | SortKey::ColumnCast { .. } | SortKey::ColumnField { .. }
                )
            })
        });

        // BTree-LTJ "real": drive the primary sort variable from the
        // btree in key order, calling the LTJ once per `(value, ids)`
        // pair with the variable pre-pinned. Replaces the
        // `run_match_chain → sort` flow with `~k` LTJ runs and a
        // cohort-aware early-exit at LIMIT k. Auto-activates whenever
        // the precondition holds; falls back closed (returns None) on
        // any precondition miss, so adding it to the auto path costs
        // nothing for queries that can't use it. Force off with
        // `FROGQL_ORDERBY_FORCE=pdqsort` or `topk`.
        let force_off = !self.cfg().order_by.allows_btree();
        // NEAREST imposes its own row order (nearest first) and must see
        // the whole match, so the btree-driven ORDER BY path — which
        // bypasses the match chain and cuts in key order — cannot run
        // alongside it.
        let real_rows =
            if has_order && !force_off && query.nearest.is_none() && !query.match_known_empty {
                self.try_btree_ltj_real(query, limit)
            } else {
                None
            };
        self.last_btree_walk.set(real_rows.is_some());

        let return_items = match &query.returns {
            None => {
                if let Some(rows) = real_rows {
                    let mut ir = IntermediateResult::new(Vec::new());
                    ir.rows = rows;
                    if limit > 0 && ir.rows.len() > limit {
                        ir.rows.truncate(limit);
                    }
                    return QueryResult::Raw(ir);
                }
                let input_limit = if has_order || query.nearest.is_some() {
                    0
                } else {
                    limit
                };
                let mut ir = self.run_match_chain_or_nearest(query, input_limit);
                if query.nearest.is_some() && limit > 0 && ir.rows.len() > limit {
                    ir.rows.truncate(limit);
                }
                if let Some(specs) = &query.order_by {
                    self.route_pre_sort(&mut ir.rows, specs, &query.matches, limit);
                    if limit > 0 && ir.rows.len() > limit {
                        ir.rows.truncate(limit);
                    }
                }
                return QueryResult::Raw(ir);
            }
            Some(items) => items,
        };

        // An element-wise aggregate (ISO §22.7, argument is a group reference)
        // reduces inside its own match, so it does not pull the projection
        // into the grouping machinery — only a *row* aggregate does.
        let has_aggs = return_items.iter().any(|i| self.item_has_row_aggregate(i));
        // An explicit GROUP BY with no aggregate still groups: it collapses
        // each partition to one representative row (dedup-by-key). Route it
        // through `run_aggregated` so the grouping happens.
        let needs_grouping = has_aggs || query.group_by.is_some();
        // A LIMIT cuts in row-arrival order, which for NEAREST has nothing
        // to do with distance; the clause must rank the full match first.
        let needs_full_input =
            needs_grouping || query.distinct || has_order || query.nearest.is_some();
        let input_limit = if needs_full_input { 0 } else { limit };

        let (mut ir, used_real) = match real_rows {
            Some(rows) => (IntermediateResult::new(rows), true),
            None => (self.run_match_chain_or_nearest(query, input_limit), false),
        };

        let pre_projection_sort = !needs_grouping && !has_column_sort_key && !used_real;
        if pre_projection_sort {
            if let Some(specs) = &query.order_by {
                // DISTINCT post-projection means sort sees more rows than
                // it needs to keep — top-k can't safely cut here.
                let sort_limit = if query.distinct { 0 } else { limit };
                self.route_pre_sort(&mut ir.rows, specs, &query.matches, sort_limit);
            }
        }

        let mut projected = if needs_grouping {
            let p = self.run_aggregated(return_items, query.group_by.as_deref(), &ir.rows);
            if query.distinct {
                dedup_preserving_order(p)
            } else {
                p
            }
        } else {
            self.run_row_by_row(return_items, &ir.rows, query.distinct)
        };

        if has_order && !pre_projection_sort && !used_real {
            if let Some(specs) = &query.order_by {
                sort_projected_rows(&mut projected, specs, limit, self.cfg().order_by);
            }
        }

        if limit > 0 && projected.len() > limit {
            projected.truncate(limit);
        }

        QueryResult::Projected(projected)
    }

    /// Route the pre-projection sort to one of three implementations:
    /// pdqsort (full O(n log n)), top-k heap (O(n log k) when `limit < n / 2`),
    /// or a btree-driven bucket sort that walks ids already in attribute
    /// order. The btree path applies only when the spec is a single
    /// `var.attr` AttrLookup AND the store has a btree index on
    /// `(label, attr)` for some label declared on `var`. When the btree
    /// short-circuits, it returns `true`; otherwise we fall back to
    /// `sort_rows` (which itself decides between top-k and pdqsort).
    ///
    /// The env var `FROGQL_ORDERBY_FORCE` controls routing for benches:
    /// `pdqsort` / `topk` skip the btree branch; `btree-ltj` enables it
    /// (and falls through to pdqsort if precondition not met).
    fn route_pre_sort(
        &self,
        rows: &mut Vec<ResultRow>,
        specs: &[SortSpec],
        matches: &[MatchStatement],
        limit: usize,
    ) {
        let try_btree = self.cfg().order_by.allows_btree();
        if try_btree && self.try_btree_sort(rows, specs, matches, limit) {
            return;
        }
        self.sort_rows(rows, specs, limit);
    }

    /// BTree-LTJ "real": drive the sort variable through the btree in key
    /// order, calling `try_ltj_with_pin` once per `(value, [ids])` entry
    /// so the LTJ itself never enumerates the variable's domain. Stops
    /// at `LIMIT k` without ever materializing rows beyond k.
    ///
    /// Precondition (the lessons from bitácora §13 baked in):
    /// - Single-spec ORDER BY of shape `var.attr`.
    /// - The pattern has at least one edge — otherwise the LTJ doesn't
    ///   fire and the per-iteration cost degrades to O(n) post-scan.
    /// - The store has a btree on `(label, attr)` for some label on `var`.
    /// - No aggregates, no GROUP BY, no DISTINCT.
    ///
    /// The btree may miss nodes of the label: it cannot key a null `attr`.
    /// Those nodes are walked after the indexed ones (before them under
    /// NULLS FIRST), which is where the full sort places their rows.
    ///
    /// Falls back to `None` on any precondition miss; caller routes
    /// through the standard `run_match_chain → route_pre_sort` flow.
    fn try_btree_ltj_real(&self, query: &Query, limit: usize) -> Option<Vec<ResultRow>> {
        if query.distinct {
            return None;
        }
        if let Some(items) = &query.returns {
            if items.iter().any(|i| i.is_aggregate()) {
                return None;
            }
        }
        if query.group_by.is_some() {
            return None;
        }
        let specs = query.order_by.as_ref()?;
        if specs.is_empty() {
            return None;
        }
        // Primary spec drives the btree walk. Secondaries (if any) are
        // resolved by the in-memory sort over the surviving cohort.
        // All specs must be `SortKey::Expr` so the in-memory sort can
        // evaluate them against the binding-table assignment; any
        // `SortKey::Column` would have to land on the post-projection
        // path, which is incompatible with cohort-driven top-k.
        if specs.iter().any(|s| {
            matches!(
                s.key,
                SortKey::Column(_) | SortKey::ColumnCast { .. } | SortKey::ColumnField { .. }
            )
        }) {
            return None;
        }
        let primary = &specs[0];
        let SortKey::Expr(Expr::AttrLookup { var, attr }) = &primary.key else {
            return None;
        };
        let nulls_first = matches!(primary.nulls.unwrap_or(NullsOrder::Last), NullsOrder::First);

        // Edge precondition: the LTJ only fires for patterns that
        // decompose into ≥1 triple, and a triple needs an edge.
        if !query.matches.iter().any(|m| pattern_has_edge(m.pattern())) {
            return None;
        }

        // Collapse the match chain into the same shape `run_match_chain`
        // would feed to LTJ. This path supports only single-MATCH chains
        // (no OPTIONAL / multi-MATCH); running k small LTJs already
        // assumes a single decomposable pattern.
        if query.has_any_optional() || query.matches.len() > 1 {
            return None;
        }

        // Cost, not applicability: an anchored pattern is answered faster
        // by the join (see `pattern_is_anchored`).
        if self.cfg().order_by.declines_anchored()
            && self.pattern_is_anchored(&query.collapsed_pattern())
        {
            if std::env::var("FROGQL_DEBUG_INDEXES").is_ok() {
                eprintln!("btree-ltj-real: declined, pattern anchored by an indexed equality");
            }
            return None;
        }

        let asc = matches!(primary.dir, SortDir::Asc);
        let labels = labels_for_var(&query.matches, var);
        // Nodes of a candidate label that its btree does not hold (their
        // `attr` is null). The full sort places their rows with the
        // nulls, so they are walked after the indexed ids, or before
        // them under NULLS FIRST.
        let mut unindexed: Vec<Id> = Vec::new();
        let mut collect_unindexed = |labelled: Vec<Id>, ids: &[Id]| {
            if labelled.len() > ids.len() {
                let indexed: HashSet<Id> = ids.iter().copied().collect();
                unindexed.extend(labelled.into_iter().filter(|id| !indexed.contains(id)));
            }
        };
        // Build the ordered-id stream: one btree's `Vec<Id>` for the
        // single-label / And case, or a k-way merge of per-label
        // cursors for `Or`-of-leaves descriptors. Both produce ids in
        // primary-attr sort order.
        let mut cursors: Vec<BtreeMergeCursor> = if !labels.is_empty() {
            // Single-label / required-labels path: pick the first label
            // with a btree on `attr`. Walk that one cursor in order.
            // The btree-merge with a single cursor degenerates to the
            // original linear walk.
            let (label, ordered_ids) = labels.iter().find_map(|l| {
                self.graph
                    .lookup_node_ordered(l, attr, asc)
                    .map(|ids| (l.clone(), ids))
            })?;
            let labelled = self.graph.nodes_with_label(&label)?;
            if ordered_ids.len() > labelled.len() {
                return None;
            }
            collect_unindexed(labelled, &ordered_ids);
            vec![BtreeMergeCursor::new(self.graph, label, ordered_ids, attr)]
        } else {
            // Multi-label `Or`-of-leaves path: every candidate must
            // have a btree on `attr`. Per-label coverage may be
            // partial (the auto-built btree skips nodes whose `attr`
            // is null); the merge still walks every value-bearing id
            // in primary-attr order, which is sufficient under the
            // already-enforced `NULLS LAST` precondition.
            let or_labels = or_candidate_labels_for_var(&query.matches, var)?;
            if std::env::var("FROGQL_DEBUG_INDEXES").is_ok() {
                eprintln!(
                    "btree-ltj-real: or-merge over labels {:?} on attr {:?}",
                    or_labels, attr
                );
            }
            let mut cs = Vec::with_capacity(or_labels.len());
            for l in or_labels {
                let ids = match self.graph.lookup_node_ordered(&l, attr, asc) {
                    Some(v) => v,
                    None => {
                        if std::env::var("FROGQL_DEBUG_INDEXES").is_ok() {
                            eprintln!(
                                "btree-ltj-real:   {} no btree on (label, attr) — fallback",
                                l
                            );
                        }
                        return None;
                    }
                };
                let labelled = self.graph.nodes_with_label(&l)?;
                let label_total = labelled.len();
                if std::env::var("FROGQL_DEBUG_INDEXES").is_ok() {
                    eprintln!(
                        "btree-ltj-real:   {} ids={} label_total={}",
                        l,
                        ids.len(),
                        label_total
                    );
                }
                // `ids.len() < label_total` is allowed: a declared btree
                // omits nodes whose `attr` is null (the index can't key
                // on `Null`), and those go to `unindexed`.
                if ids.len() > label_total {
                    return None;
                }
                collect_unindexed(labelled, &ids);
                cs.push(BtreeMergeCursor::new(self.graph, l, ids, attr));
            }
            cs
        };
        unindexed.sort_unstable();
        unindexed.dedup();

        let pattern = query.collapsed_pattern();
        let index = self.triple_index();
        // `cap` is the early-exit threshold, and `usize::MAX` is how "no
        // LIMIT" spells "never stop early". It is not a size hint:
        // reserving it panics with a capacity overflow, which is what an
        // unlimited ORDER BY down this path used to do. Reserve nothing
        // instead and let the vector grow.
        let cap = if limit == 0 { usize::MAX } else { limit };
        let single_spec = specs.len() == 1;
        let multi_label = cursors.len() > 1;
        let mut out: Vec<ResultRow> = if limit == 0 {
            Vec::new()
        } else {
            Vec::with_capacity(limit)
        };
        // De-dup ids that appear in two different label cursors at
        // once (a node carrying both `Comment` and `Post`, say).
        // Single-cursor walks can't repeat an id, so skip the cost.
        let mut visited: HashSet<Id> = HashSet::new();

        // Cohort-aware early exit (multi-spec case): once we have ≥ k
        // rows AND the next id's primary value differs from the
        // previously processed id's, every remaining id has a
        // strictly worse primary key and can't enter the top-k. Stop,
        // then sort the buffer by all specs (primary already in
        // sorted order; secondaries resolve in-memory) and truncate
        // to k. The single-spec case gets the original early-exit at
        // `out.len() >= cap` — no secondary tie-break to consider.
        // `None` until the first id is processed; then the primary value
        // of the last one, which is itself `None` for an unindexed node.
        let mut last_primary_value: Option<Option<Value>> = None;
        // The walk: the unindexed nodes (primary value null) first under
        // NULLS FIRST, then the btree cursors in key order, then the
        // unindexed nodes under NULLS LAST.
        let mut next_unindexed = 0usize;
        loop {
            let take_unindexed = next_unindexed < unindexed.len()
                && (nulls_first || cursors.iter().all(|c| c.is_done()));
            let (id, cur_primary, cursor) = if take_unindexed {
                (unindexed[next_unindexed], None, None)
            } else if let Some(idx) = pick_best_cursor(&cursors, asc) {
                let id = cursors[idx]
                    .current_id()
                    .expect("pick_best_cursor returns only live cursors");
                (id, cursors[idx].head_value.clone(), Some(idx))
            } else {
                break;
            };
            match cursor {
                Some(idx) => cursors[idx].advance(self.graph, attr),
                None => next_unindexed += 1,
            }

            if multi_label && !visited.insert(id) {
                continue;
            }

            if !single_spec
                && out.len() >= cap
                && last_primary_value
                    .as_ref()
                    .is_some_and(|last| *last != cur_primary)
            {
                break;
            }

            let ir = self.pinned_run(&pattern, &index, var, id)?;
            for row in ir.rows {
                out.push(row);
                if single_spec && out.len() >= cap {
                    return Some(out);
                }
            }
            last_primary_value = Some(cur_primary);
        }

        if !single_spec && specs.len() > 1 && !out.is_empty() {
            self.sort_rows(&mut out, specs, cap);
        }
        if cap < out.len() {
            out.truncate(cap);
        }
        Some(out)
    }

    /// Per-pin execution helper for the btree-LTJ-real walk. Calls
    /// `try_ltj_with_pin` on flat-chain leaves directly; for `Union`
    /// (introduced by the unroll pass) recurses into each arm with
    /// the same pin and concatenates the row sets, mirroring the
    /// runtime's own `Union` evaluator. `Filter` is also unwrapped:
    /// run the pinned inner, then post-filter the rows with `expr`.
    /// Returns `None` only when one of the leaf chains is itself
    /// non-decomposable — the caller propagates that to the standard
    /// `run_match_chain` fallback.
    fn pinned_run(
        &self,
        pattern: &PathPattern,
        index: &TripleIndex,
        var: &str,
        id: u32,
    ) -> Option<IntermediateResult> {
        match pattern {
            PathPattern::Union(a, b) => {
                let ir_a = self.pinned_run(a, index, var, id)?;
                let ir_b = self.pinned_run(b, index, var, id)?;
                let mut rows = ir_a.rows;
                rows.extend(ir_b.rows);
                Some(IntermediateResult::new(rows))
            }
            PathPattern::Filter(inner, expr) => {
                let ir = self.pinned_run(inner, index, var, id)?;
                let filtered: Vec<ResultRow> = ir
                    .rows
                    .into_iter()
                    .filter(|r| self.run_expr(&r.assignment, expr).get_bool())
                    .collect();
                Some(IntermediateResult::new(filtered))
            }
            _ => pattern_extract::try_ltj_with_pin(
                self.graph,
                pattern,
                index,
                0,
                var,
                id,
                &self.cfg(),
                &self.budget,
            ),
        }
    }

    /// Multi-pin sibling of `pinned_run`: pins every `(var, id)` in `pins`
    /// before running the pattern's LTJ, unwrapping `Union` / `Filter`
    /// the same way. `limit` is passed through to the leaf; pass `0` (no
    /// early-exit) when a wrapping `Filter` must see every candidate row
    /// before deciding — an early-limited inner could return rows that the
    /// filter then rejects, masking surviving matches. Returns `None` when
    /// any leaf chain is non-decomposable (caller falls back to the global
    /// materialisation). Used by the correlated EXISTS pinned probe.
    fn pinned_run_multi(
        &self,
        pattern: &PathPattern,
        index: &TripleIndex,
        pins: &[(&str, u32)],
        limit: usize,
    ) -> Option<IntermediateResult> {
        match pattern {
            PathPattern::Union(a, b) => {
                let ir_a = self.pinned_run_multi(a, index, pins, limit)?;
                let ir_b = self.pinned_run_multi(b, index, pins, limit)?;
                let mut rows = ir_a.rows;
                rows.extend(ir_b.rows);
                Some(IntermediateResult::new(rows))
            }
            PathPattern::Filter(inner, expr) => {
                let ir = self.pinned_run_multi(inner, index, pins, 0)?;
                let filtered: Vec<ResultRow> = ir
                    .rows
                    .into_iter()
                    .filter(|r| self.run_expr(&r.assignment, expr).get_bool())
                    .collect();
                Some(IntermediateResult::new(filtered))
            }
            _ => pattern_extract::try_ltj_with_pins(
                self.graph,
                pattern,
                index,
                limit,
                pins,
                &self.cfg(),
                &self.budget,
            ),
        }
    }

    /// Btree-driven pre-projection sort. Precondition: `specs` is a
    /// single `SortKey::Expr(AttrLookup { var, attr })` AND the variable
    /// carries some label `L` for which the store has a btree index on
    /// `(L, attr)`. Returns true on success (rows replaced with the
    /// btree-ordered output, capped at `limit` if non-zero); false when
    /// the precondition does not hold.
    ///
    /// The btree gives ids in key order; we group `rows` by
    /// `mu[var].id()` and emit in btree order, with rows lacking a
    /// btree key (null prop / non-node binding) placed per
    /// `NullsOrder`. Sort cost is O(n + |rows| + k); top-k reduces to
    /// constant work once `k` rows have been emitted.
    fn try_btree_sort(
        &self,
        rows: &mut Vec<ResultRow>,
        specs: &[SortSpec],
        matches: &[MatchStatement],
        limit: usize,
    ) -> bool {
        if specs.len() != 1 {
            return false;
        }
        let spec = &specs[0];
        let SortKey::Expr(Expr::AttrLookup { var, attr }) = &spec.key else {
            return false;
        };
        let labels = labels_for_var(matches, var);
        if labels.is_empty() {
            return false;
        }
        let asc = matches!(spec.dir, SortDir::Asc);
        let ordered_ids = labels
            .iter()
            .find_map(|l| self.graph.lookup_node_ordered(l, attr, asc));
        let Some(ordered_ids) = ordered_ids else {
            return false;
        };
        let nulls_first = matches!(spec.nulls.unwrap_or(NullsOrder::Last), NullsOrder::First);
        let owned = std::mem::take(rows);
        *rows = btree_bucket_output(owned, var, &ordered_ids, limit, nulls_first);
        true
    }

    /// Pre-projection sort over `IntermediateResult` rows. ISO §16.17
    /// GR 1; pdqsort per §16.17 GR 1k/US006 (peer order is
    /// implementation-dependent). Caller guarantees every spec is a
    /// `SortKey::Expr`. `limit = 0` means "no truncation, full sort";
    /// `limit > 0` enables the top-k heap path when the heuristic fires.
    fn sort_rows(&self, rows: &mut Vec<ResultRow>, specs: &[SortSpec], limit: usize) {
        let mut decorated: Vec<(Vec<Option<Value>>, ResultRow)> = std::mem::take(rows)
            .into_iter()
            .map(|row| {
                let keys = specs
                    .iter()
                    .map(|s| match &s.key {
                        SortKey::Expr(e) => match self.run_expr(&row.assignment, e) {
                            ExprResult::Success(Value::Null) | ExprResult::Failure(_) => None,
                            ExprResult::Success(v) => Some(v),
                        },
                        SortKey::Column(_)
                        | SortKey::ColumnCast { .. }
                        | SortKey::ColumnField { .. } => {
                            unreachable!(
                                "Column sort key reached pre-projection path — caller must \
                                 route to sort_projected_rows"
                            )
                        }
                    })
                    .collect();
                (keys, row)
            })
            .collect();

        sort_decorated(&mut decorated, specs, limit, self.cfg().order_by);

        rows.extend(decorated.into_iter().map(|(_, r)| r));
    }

    /// Evaluate the match chain. Two paths:
    ///
    /// - All-Simple: collapse to one `PathPattern::Join` and run the
    ///   existing path-pattern evaluator (LTJ + hash-join fallback). No
    ///   behavior change vs. before OPTIONAL existed.
    ///
    /// - Has-Optional: walk matches sequentially. Each Simple is a natural
    ///   join with the accumulated binding table; each Optional is a left
    ///   outer join — for every accumulated row, either emit all unifying
    ///   extensions from the optional pattern, or emit the original row
    ///   padded with `PathValue::Nothing` for new variables (those then
    ///   project as `Value::Null` via the existing AttrLookup-failure path).
    fn run_match_chain(&self, query: &Query, limit: usize) -> IntermediateResult {
        // Keep `Selected` operands isolated; collapsing would erase their
        // per-pattern prefix boundary.
        if !query.has_any_optional() && !query.has_any_selected() {
            self.unbounded_policy.set(UnboundedPolicy::Forbidden);
            return self.run_path_pattern(&query.collapsed_pattern(), limit);
        }

        self.unbounded_policy.set(UnboundedPolicy::Forbidden);

        let mut iter = query.matches.iter();
        let first = iter.next().expect("Query::matches must be non-empty");
        // Only a single, non-selected MATCH can safely push LIMIT inward.
        let first_limit = if query.matches.len() == 1 && !first.pattern().has_selected() {
            limit
        } else {
            0
        };
        let mut acc = self.run_path_pattern(first.pattern(), first_limit);
        let mut bound_vars: HashSet<String> = first.pattern().freevars();

        for m in iter {
            let pattern = m.pattern();
            let new_vars = pattern.freevars();
            acc = match m {
                MatchStatement::Simple { .. } => {
                    let ir_new = match self.match_pushdown_pins(&acc, pattern, &bound_vars) {
                        Some(pins) => {
                            let prev = self.candidate_pins.borrow().clone();
                            let mut merged = prev.clone();
                            merged.extend(pins);
                            *self.candidate_pins.borrow_mut() = merged;
                            let ir = self.run_path_pattern(pattern, 0);
                            *self.candidate_pins.borrow_mut() = prev;
                            ir
                        }
                        None => self.run_path_pattern(pattern, 0),
                    };
                    natural_join(&acc, &ir_new, 0)
                }
                // The checker proved the body has no row under the clauses
                // before it: every incoming row survives with the body's
                // new variables null, and the body is not evaluated.
                MatchStatement::Optional {
                    known_empty: true, ..
                } => left_outer_join(&acc, &IntermediateResult::empty(), &bound_vars, &new_vars),
                MatchStatement::Optional { .. } => {
                    // A predicate inside the optional may reference a
                    // variable an earlier clause bound (§14.3). Elaboration
                    // cannot hoist it — a predicate lifted out of an
                    // OPTIONAL turns its left join into an inner one — so
                    // the clause is evaluated per outer row with that row
                    // ambient, the same correlation a subquery body gets.
                    let correlated = self.optional_correlation_vars(pattern, &bound_vars);
                    if !correlated.is_empty() {
                        self.optional_via_correlation(&acc, pattern, &bound_vars, &new_vars)
                    } else {
                        let pushed = if !pattern.has_selected() {
                            self.optional_via_bind_pushdown(&acc, pattern, &bound_vars, &new_vars)
                        } else {
                            None
                        };
                        pushed.unwrap_or_else(|| {
                            let ir_new = self.run_path_pattern(pattern, 0);
                            left_outer_join(&acc, &ir_new, &bound_vars, &new_vars)
                        })
                    }
                }
            };
            bound_vars.extend(new_vars);
            if limit > 0 && acc.rows.len() >= limit {
                acc.rows.truncate(limit);
                break;
            }
        }

        // Defensive truncation: when the for-loop never runs (single-match
        // chain) the LTJ runtime may have produced more than `limit` rows
        // for patterns it can't early-terminate. Without this, a query
        // like `OPTIONAL MATCH (x) LIMIT 5` with no RETURN would emit
        // every binding row instead of five.
        if limit > 0 && acc.rows.len() > limit {
            acc.rows.truncate(limit);
        }

        acc
    }

    /// Variables an OPTIONAL clause references in its predicates, does not
    /// bind itself, and the rows so far do bind — the correlation the
    /// per-outer-row evaluation exists for. Empty when the clause is
    /// self-contained (the common case), which keeps every uncorrelated
    /// optional on the existing bind-pushdown / global-join path.
    fn optional_correlation_vars(
        &self,
        pattern: &PathPattern,
        bound_vars: &HashSet<String>,
    ) -> Vec<String> {
        if pattern_filters_contain_subquery(pattern) {
            return Vec::new();
        }
        let declared = pattern.freevars();
        let mut acc = std::collections::BTreeSet::new();
        walk_pattern_expr_vars(pattern, &mut acc);
        acc.into_iter()
            .filter(|v| !declared.contains(v) && bound_vars.contains(v))
            .collect()
    }

    /// Evaluate a correlated OPTIONAL clause one outer row at a time, with
    /// that row's bindings ambient so its predicates resolve the outer
    /// variables, then left-join the row against what the clause produced.
    /// A row the clause does not match is still null-extended, which is what
    /// separates this from hoisting the predicate to the chain.
    fn optional_via_correlation(
        &self,
        acc: &IntermediateResult,
        pattern: &PathPattern,
        bound_vars: &HashSet<String>,
        new_vars: &HashSet<String>,
    ) -> IntermediateResult {
        let mut rows = Vec::new();
        for row in &acc.rows {
            self.correlation_scope
                .borrow_mut()
                .push(row.assignment.clone());
            let inner = self.run_path_pattern(pattern, 0);
            self.correlation_scope.borrow_mut().pop();

            let single = IntermediateResult::new(vec![row.clone()]);
            rows.extend(left_outer_join(&single, &inner, bound_vars, new_vars).rows);
        }
        IntermediateResult::new(rows)
    }

    /// Record, for the length of one projection, the node ids each
    /// variable holds across `rows` — only when a RETURN item carries a
    /// subquery, the one consumer (`value_body_pins`).
    fn value_hint_scope(&self, items: &[ReturnItem], rows: &[ResultRow]) -> ValueHintGuard<'_> {
        let mut guard = ValueHintGuard {
            cell: &self.value_pins_hint,
            prev: None,
        };
        let wants = items.iter().any(|it| match it {
            ReturnItem::Expr { expr, .. } => expr.contains_subquery(),
        });
        if !wants {
            return guard;
        }
        let mut sets: HashMap<String, Option<HashSet<Id>>> = HashMap::new();
        for row in rows {
            for (var, pv) in row.assignment.m.iter() {
                let slot = sets
                    .entry(var.clone())
                    .or_insert_with(|| Some(HashSet::new()));
                match (slot.as_mut(), pv) {
                    (Some(set), PathValue::Node(id)) => {
                        set.insert(*id);
                    }
                    _ => *slot = None,
                }
            }
        }
        let hint: HashMap<String, Arc<Vec<Id>>> = sets
            .into_iter()
            .filter_map(|(var, set)| {
                let mut ids: Vec<Id> = set?.into_iter().collect();
                ids.sort_unstable();
                Some((var, Arc::new(ids)))
            })
            .collect();
        guard.prev = Some(std::mem::replace(
            &mut *self.value_pins_hint.borrow_mut(),
            hint,
        ));
        guard
    }

    /// The correlation variables of a `VALUE` body that can be restricted
    /// to the values the projection will probe, with those values.
    ///
    /// The materialised regime runs the body once over the whole graph and
    /// buckets it by correlation tuple, so a body holding a shortest search
    /// searched from every node to answer the few the outer rows ask about.
    /// Restricting a correlation variable to the probed values drops only
    /// buckets nobody probes; the rows inside a probed bucket are the same,
    /// for the reason `match_pushdown_pins` gives. The same variables are
    /// left alone: interior variables of a selective pattern and group
    /// variables. A row the hint does not cover (a `VALUE` in a `WHERE`,
    /// say) finds its tuple uncovered and recomputes.
    ///
    /// `FROGQL_DISABLE_VALUE_SUBQUERY_PIN=1` turns it off with the pinned
    /// regime.
    fn value_body_pins(
        &self,
        body: &Query,
        keys: &[String],
    ) -> Option<HashMap<String, Arc<Vec<Id>>>> {
        if !self.cfg().value_subquery_pin {
            return None;
        }
        let hint = self.value_pins_hint.borrow();
        if hint.is_empty() {
            return None;
        }
        let mut excluded: HashSet<String> = HashSet::new();
        for m in &body.matches {
            excluded.extend(m.pattern().group_vars());
            selective_interior_vars(m.pattern(), &mut excluded);
        }
        let pins: HashMap<String, Arc<Vec<Id>>> = keys
            .iter()
            .filter(|k| !excluded.contains(*k))
            .filter_map(|k| hint.get(k).map(|ids| (k.clone(), ids.clone())))
            .collect();
        if pins.is_empty() {
            None
        } else {
            Some(pins)
        }
    }

    /// Node ids each shared variable already holds, for a MATCH clause
    /// that follows others in the chain.
    ///
    /// A later clause used to run as if nothing were bound and be joined
    /// afterwards, so `MATCH (r:Reclamo)-[:EN_CALLE]->(c) MATCH p = ANY
    /// SHORTEST (c)~[:CRUZA_CON]~*(b)` searched from *every* street and
    /// kept the few the join wanted. Restricting `c` to the values the
    /// join will keep cannot change the answer: each row of the clause is
    /// produced independently, except under a selective prefix, where
    /// selection is per `(first, last)` partition — and ISO §16.6 SR 7 (the
    /// typechecker's `check_selective_isolation`) lets such a pattern
    /// share only those endpoints. An interior variable of a selective
    /// pattern is skipped anyway, since pinning it would change which path
    /// is shortest. So are group variables, whose values are lists, and
    /// any variable bound to something other than a node in some row.
    ///
    /// `FROGQL_DISABLE_MATCH_PUSHDOWN=1` turns it off.
    fn match_pushdown_pins(
        &self,
        acc: &IntermediateResult,
        pattern: &PathPattern,
        bound_vars: &HashSet<String>,
    ) -> Option<HashMap<String, Arc<Vec<Id>>>> {
        if !self.cfg().match_pushdown {
            return None;
        }
        let mut excluded = pattern.group_vars();
        selective_interior_vars(pattern, &mut excluded);
        let mut pins = HashMap::new();
        'vars: for var in pattern.freevars() {
            if !bound_vars.contains(&var) || excluded.contains(&var) {
                continue;
            }
            let mut ids: HashSet<Id> = HashSet::new();
            for row in &acc.rows {
                match row.assignment.m.get(&var) {
                    Some(PathValue::Node(id)) => {
                        ids.insert(*id);
                    }
                    _ => continue 'vars,
                }
            }
            let mut ids: Vec<Id> = ids.into_iter().collect();
            ids.sort_unstable();
            pins.insert(var, Arc::new(ids));
        }
        if pins.is_empty() {
            None
        } else {
            Some(pins)
        }
    }

    /// OPTIONAL MATCH bind-pushdown. The naive path evaluates the inner
    /// pattern globally and then left-outer-joins against the outer rows;
    /// when the inner pattern's hot variables are already bound by the
    /// outer (the `OPTIONAL MATCH (otherPerson)<-[:hasCreator]-(post)<-[:containerOf]-(forum)`
    /// shape over an outer table that already binds `otherPerson` and
    /// `forum`), that global evaluation enumerates a search space orders
    /// of magnitude larger than what survives the join. Per-row LTJ with
    /// the shared variables pinned reduces it to one local intersection
    /// per outer row — analogous to SQLite's correlated nested-loop with
    /// index lookup on the inner side.
    ///
    /// Returns `None` (caller falls back to global eval + left_outer_join) when:
    ///   - the optimization is disabled (`FROGQL_DISABLE_OPTIONAL_PUSHDOWN`);
    ///   - there are no shared variables between outer rows and the inner
    ///     pattern (no correlation to exploit);
    ///   - any outer row binds a shared variable to a non-Node value (edges
    ///     and `Group` repetitions can't be pinned by the LTJ today);
    ///   - the inner pattern is not LTJ-decomposable (unions, repetitions,
    ///     any-direction edges).
    fn optional_via_bind_pushdown(
        &self,
        acc: &IntermediateResult,
        pattern: &PathPattern,
        bound_vars: &HashSet<String>,
        new_vars: &HashSet<String>,
    ) -> Option<IntermediateResult> {
        if !self.cfg().optional_pushdown {
            return None;
        }
        let shared: Vec<String> = bound_vars.intersection(new_vars).cloned().collect();
        if shared.is_empty() {
            return None;
        }
        let pad_vars: Vec<String> = new_vars.difference(bound_vars).cloned().collect();
        let index = self.triple_index();

        // Sniff whether the inner pattern is LTJ-decomposable on the first
        // row whose shared bindings are all Node-typed. The decomposition
        // is structural (data-independent), so a single None means the
        // pattern can never be pinned — bail to the global fallback.
        let mut decomposable_checked = false;
        let mut out_rows: Vec<ResultRow> = Vec::with_capacity(acc.rows.len());

        for r1 in &acc.rows {
            let mut pin_pairs: Vec<(&str, u32)> = Vec::with_capacity(shared.len());
            let mut row_pinnable = true;
            for v in &shared {
                match r1.assignment.get(v) {
                    Some(PathValue::Node(id)) => pin_pairs.push((v.as_str(), *id)),
                    _ => {
                        row_pinnable = false;
                        break;
                    }
                }
            }

            if !row_pinnable {
                // Edge / Nothing / Group / unbound: inner can't unify on
                // anything but a Node here, so emit the padded outer row
                // straight away. This preserves the LEFT-OUTER semantics
                // for rows the previous OPTIONAL left as Nothing.
                let mut padded = r1.assignment.clone();
                for v in &pad_vars {
                    padded.extend(v.clone(), PathValue::Nothing);
                }
                out_rows.push(ResultRow::with_paths(r1.paths.clone(), padded));
                continue;
            }

            let inner = pattern_extract::try_ltj_with_pins(
                self.graph,
                pattern,
                &index,
                0,
                &pin_pairs,
                &self.cfg(),
                &self.budget,
            )?;
            decomposable_checked = true;

            if inner.rows.is_empty() {
                let mut padded = r1.assignment.clone();
                for v in &pad_vars {
                    padded.extend(v.clone(), PathValue::Nothing);
                }
                out_rows.push(ResultRow::with_paths(r1.paths.clone(), padded));
            } else {
                let mut matched_any = false;
                for r2 in &inner.rows {
                    if r1.assignment.can_unify(&r2.assignment) {
                        matched_any = true;
                        out_rows.push(ResultRow::join(r1, r2, r1.assignment.unify(&r2.assignment)));
                    }
                }
                if !matched_any {
                    let mut padded = r1.assignment.clone();
                    for v in &pad_vars {
                        padded.extend(v.clone(), PathValue::Nothing);
                    }
                    out_rows.push(ResultRow::with_paths(r1.paths.clone(), padded));
                }
            }
        }

        // If the loop never reached `try_ltj_with_pins` (every row had a
        // non-Node shared binding), we never confirmed decomposability —
        // but every row was already emitted as padded, so the result is
        // semantically equivalent to the fallback. Return it.
        let _ = decomposable_checked;
        Some(IntermediateResult::new(out_rows))
    }

    fn run_row_by_row(
        &self,
        items: &[ReturnItem],
        rows: &[ResultRow],
        distinct: bool,
    ) -> Vec<Vec<Value>> {
        let _hint = self.value_hint_scope(items, rows);
        let mut projected: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
        // DISTINCT path uses a HashSet via the `GroupKey` wrapper for
        // O(N) dedup. Without this, the naive `projected.contains(&vals)`
        // is O(N) per row → O(N² × m) overall (m = item count). On a
        // 200 k-row IC2 with 6 RETURN items it ran ~38 s; the HashSet
        // path drops it to ~50 ms (~750x). The wrapper exists because
        // `Value` can't implement `Hash` directly — `Float(f64)` makes
        // NaN ≠ NaN and ±0.0 ≠ 0.0 in the derived form.
        let mut seen: HashSet<GroupKey> = if distinct {
            HashSet::with_capacity(rows.len())
        } else {
            HashSet::new()
        };
        for row in rows {
            let vals: Vec<Value> = items
                .iter()
                .map(|item| self.eval_expr_item(item, &row.assignment))
                .collect();
            if distinct {
                let key = GroupKey::from_values(vals.clone());
                if !seen.insert(key) {
                    continue;
                }
            }
            projected.push(vals);
        }
        projected
    }

    /// Evaluate an `Expr`-shaped return item; aggregates require the
    /// group-and-aggregate path and would be a runtime bug here.
    fn eval_expr_item(&self, item: &ReturnItem, mu: &Assignment) -> Value {
        let ReturnItem::Expr { expr, .. } = item;
        debug_assert!(
            !self.expr_has_row_aggregate(expr),
            "row aggregates must be projected via run_aggregated"
        );
        // An element-wise aggregate (§22.7) is a per-row expression, and
        // `run_expr` reduces it within the match — so a bare one is
        // projected here, exactly like the same aggregate inside arithmetic.
        match self.run_expr(mu, expr) {
            ExprResult::Success(v) => v,
            ExprResult::Failure(_) => Value::Null,
        }
    }

    /// Group-and-aggregate projection. Keys come from explicit GROUP BY
    /// (ISO §16.15) when present, otherwise from the non-aggregate RETURN
    /// items. ISO §20.9 GR 7a-i: a query with no key items and zero rows
    /// still emits one output row.
    fn run_aggregated(
        &self,
        items: &[ReturnItem],
        explicit_group_by: Option<&[Expr]>,
        rows: &[ResultRow],
    ) -> Vec<Vec<Value>> {
        let _hint = self.value_hint_scope(items, rows);
        let mut group_indices: Vec<Vec<usize>> = Vec::new();
        let mut key_to_index: HashMap<GroupKey, usize> = HashMap::new();

        for (row_idx, row) in rows.iter().enumerate() {
            let key_values: Vec<Value> = match explicit_group_by {
                Some(exprs) => exprs
                    .iter()
                    .map(|e| match self.run_expr(&row.assignment, e) {
                        ExprResult::Success(v) => v,
                        ExprResult::Failure(_) => Value::Null,
                    })
                    .collect(),
                None => items
                    .iter()
                    .filter(|it| !it.is_aggregate())
                    .map(|it| self.eval_expr_item(it, &row.assignment))
                    .collect(),
            };
            let key = GroupKey::from_values(key_values);
            match key_to_index.get(&key) {
                Some(&i) => group_indices[i].push(row_idx),
                None => {
                    key_to_index.insert(key, group_indices.len());
                    group_indices.push(vec![row_idx]);
                }
            }
        }

        let key_arity = explicit_group_by
            .map(|e| e.len())
            .unwrap_or_else(|| items.iter().filter(|it| !it.is_aggregate()).count());
        if key_arity == 0 && group_indices.is_empty() {
            group_indices.push(Vec::new());
        }

        let mut out: Vec<Vec<Value>> = Vec::with_capacity(group_indices.len());
        for row_idxs in &group_indices {
            let row_vals: Vec<Value> = items
                .iter()
                .map(|item| {
                    let ReturnItem::Expr { expr, .. } = item;
                    // An expression carrying a *row* aggregate
                    // (`COUNT(x)+COUNT(y)`, or a bare `COUNT(x)`) is reduced
                    // over the group. Everything else — a plain key
                    // expression, and an aggregate over a group variable,
                    // which reduces within one match (§22.7) — is a per-row
                    // value read off the group's representative row.
                    if expr.contains_agg() {
                        return self.eval_grouped_expr(expr, row_idxs, rows);
                    }
                    let mu = match row_idxs.first() {
                        Some(&i) => &rows[i].assignment,
                        None => return Value::Null,
                    };
                    match self.run_expr(mu, expr) {
                        ExprResult::Success(v) => v,
                        ExprResult::Failure(_) => Value::Null,
                    }
                })
                .collect();
            out.push(row_vals);
        }
        out
    }

    /// Evaluate a RETURN expression that contains aggregates, per group.
    /// Each `Expr::Agg` node is reduced over the group's rows and folded
    /// to a constant; the residual (now aggregate-free) expression is
    /// evaluated against the group's representative row, so non-aggregate
    /// leaves (`otherPerson.firstName`) resolve to their grouped value.
    fn eval_grouped_expr(&self, expr: &Expr, row_idxs: &[usize], rows: &[ResultRow]) -> Value {
        let folded = self.fold_aggs(expr, row_idxs, rows);
        let empty = Assignment::new();
        let mu = match row_idxs.first() {
            Some(&i) => &rows[i].assignment,
            None => &empty,
        };
        match self.run_expr(mu, &folded) {
            ExprResult::Success(v) => v,
            ExprResult::Failure(_) => Value::Null,
        }
    }

    /// Replace every `Expr::Agg` in the tree with `Expr::Const(reduced)`,
    /// leaving all other nodes structurally intact. The result is an
    /// aggregate-free expression `run_expr` can evaluate directly.
    fn fold_aggs(&self, expr: &Expr, row_idxs: &[usize], rows: &[ResultRow]) -> Expr {
        match expr {
            // An element-wise aggregate is not reduced over the group's rows:
            // it reduces its own group list on the representative row, so it
            // is left in place for `run_expr` to evaluate there.
            Expr::Agg(agg) if self.agg_is_elementwise(agg) => expr.clone(),
            Expr::Agg(agg) => Expr::Const(self.apply_aggregator(agg, row_idxs, rows)),
            Expr::Binop { op, left, right } => Expr::Binop {
                op: *op,
                left: Box::new(self.fold_aggs(left, row_idxs, rows)),
                right: Box::new(self.fold_aggs(right, row_idxs, rows)),
            },
            Expr::Unop { op, operand } => Expr::Unop {
                op: op.clone(),
                operand: Box::new(self.fold_aggs(operand, row_idxs, rows)),
            },
            Expr::FieldAccess { base, field } => Expr::FieldAccess {
                base: Box::new(self.fold_aggs(base, row_idxs, rows)),
                field: field.clone(),
            },
            Expr::IsNull { operand, negated } => Expr::IsNull {
                operand: Box::new(self.fold_aggs(operand, row_idxs, rows)),
                negated: *negated,
            },
            Expr::Coalesce(args) => Expr::Coalesce(
                args.iter()
                    .map(|a| self.fold_aggs(a, row_idxs, rows))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    fn apply_aggregator(&self, agg: &Aggregator, row_idxs: &[usize], rows: &[ResultRow]) -> Value {
        match agg {
            // ISO §20.9 GR 2: COUNT(*) is cardinality, no null-elim, no DISTINCT.
            Aggregator::CountStar => Value::Int(row_idxs.len() as i64),
            Aggregator::GeneralSet {
                kind,
                quantifier,
                expr,
            } => {
                let values = self.collect_aggregate_values(expr, *quantifier, row_idxs, rows);
                reduce_general_set(*kind, values)
            }
        }
    }

    /// ISO §22.7 + NOTE 78: reduce an aggregate whose argument is a **group**
    /// reference. The argument evaluates element-wise to a list within the
    /// single match (`attr_of_pathvalue`'s group arm), and the reducer folds
    /// *that* list — so the query keeps one output row per match instead of
    /// collapsing every match into one. `SUM(E.P)` in NOTE 78 is exactly this
    /// shape, and it is read inside a `WHERE` over the same match, which only
    /// makes sense under the per-match reading.
    ///
    /// Null elimination and DISTINCT apply across the group's elements, which
    /// is the same rule `collect_aggregate_values` applies across a group's
    /// rows; only the source of the multiset differs.
    fn apply_aggregator_elementwise(&self, agg: &Aggregator, mu: &Assignment) -> ExprResult {
        let Aggregator::GeneralSet {
            kind,
            quantifier,
            expr,
        } = agg
        else {
            // COUNT(*) takes no argument, so it is never a group reference and
            // never reaches here (`agg_is_elementwise` returns false for it).
            return ExprResult::Failure("COUNT(*) is not an element-wise aggregate".into());
        };
        let elements = match self.run_expr(mu, expr) {
            ExprResult::Success(Value::List(items)) => items,
            // §20.12: a group reference whose value is neither a list nor null
            // is data exception 22G13. froGQL has no exception channel yet, so
            // this surfaces as null (the row survives, the cell is empty).
            ExprResult::Success(Value::Null) => Vec::new(),
            ExprResult::Success(_) => return ExprResult::Success(Value::Null),
            ExprResult::Failure(e) => return ExprResult::Failure(e),
        };
        let mut values: Vec<Value> = Vec::with_capacity(elements.len());
        let mut seen: HashSet<GroupKey> = HashSet::new();
        for v in elements {
            if v.is_null() {
                continue; // null-eliminated, as in the row-wise regime
            }
            if matches!(quantifier, SetQuantifier::Distinct) {
                let key = GroupKey::from_values(vec![v.clone()]);
                if !seen.insert(key) {
                    continue;
                }
            }
            values.push(v);
        }
        ExprResult::Success(reduce_general_set(*kind, values))
    }

    /// Whether this aggregate reduces *within* a match rather than across
    /// rows: true exactly when its argument mentions a group variable. The
    /// classification is static (it depends only on where the variable was
    /// declared), so it is stable across every row of one execution.
    fn agg_is_elementwise(&self, agg: &Aggregator) -> bool {
        match agg {
            // COUNT(*) counts rows by definition; it has no argument that
            // could carry group degree.
            Aggregator::CountStar => false,
            Aggregator::GeneralSet { expr, .. } => {
                let groups = self.group_vars.borrow();
                if groups.is_empty() {
                    return false;
                }
                let mut referenced = std::collections::BTreeSet::new();
                expr.referenced_vars(&mut referenced);
                referenced.iter().any(|v| groups.contains(v))
            }
        }
    }

    /// Whether a RETURN item still needs the grouping machinery. An
    /// element-wise aggregate does not: it is a per-row expression, so a
    /// projection made only of those keeps one row per match.
    fn item_has_row_aggregate(&self, item: &ReturnItem) -> bool {
        let ReturnItem::Expr { expr, .. } = item;
        self.expr_has_row_aggregate(expr)
    }

    fn expr_has_row_aggregate(&self, expr: &Expr) -> bool {
        let mut found = false;
        expr.walk_aggs(&mut |agg| {
            if !self.agg_is_elementwise(agg) {
                found = true;
            }
        });
        found
    }

    /// Evaluate inner expr per row, drop ISO nulls (Failure), optionally
    /// dedup via HashSet when quantifier is DISTINCT.
    fn collect_aggregate_values(
        &self,
        expr: &Expr,
        quantifier: SetQuantifier,
        row_idxs: &[usize],
        rows: &[ResultRow],
    ) -> Vec<Value> {
        let mut out: Vec<Value> = Vec::new();
        let mut seen: HashSet<GroupKey> = HashSet::new();
        for &idx in row_idxs {
            let v = match self.run_expr(&rows[idx].assignment, expr) {
                ExprResult::Success(Value::Null) => continue, // null-eliminated
                ExprResult::Success(v) => v,
                ExprResult::Failure(_) => continue, // null-eliminated
            };
            if matches!(quantifier, SetQuantifier::Distinct) {
                let key = GroupKey::from_values(vec![v.clone()]);
                if !seen.insert(key) {
                    continue;
                }
            }
            out.push(v);
        }
        out
    }

    fn limit_reached(&self, rows: &[ResultRow], limit: usize) -> bool {
        limit > 0 && rows.len() >= limit
    }

    fn run_path_pattern(&self, p: &PathPattern, limit: usize) -> IntermediateResult {
        match p {
            PathPattern::Node(_) => self.run_node_pattern(p, limit),
            PathPattern::EdgeRight(_)
            | PathPattern::EdgeLeft(_)
            | PathPattern::EdgeUndirected(_)
            | PathPattern::EdgeAnyDirection(_) => self.run_edge_pattern(p),
            PathPattern::Concat(p1, p2) => self.run_concat_pattern(p1, p2, limit),
            PathPattern::Union(p1, p2) => {
                let ir1 = self.run_path_pattern(p1, limit);
                let remaining = if limit > 0 {
                    limit.saturating_sub(ir1.rows.len())
                } else {
                    0
                };
                let ir2 = self.run_path_pattern(p2, remaining);
                let dom = p.freevars();
                let mut rows = Vec::new();
                for mut r in ir1.rows.into_iter().chain(ir2.rows) {
                    r.assignment.fill_nones(&dom);
                    rows.push(r);
                    if self.limit_reached(&rows, limit) {
                        break;
                    }
                }
                IntermediateResult::new(rows)
            }
            PathPattern::Filter(inner, expr) => {
                // For filters, we can't know how many pre-filter results we need,
                // so pass 0 (unlimited) to inner and filter+truncate after.
                let ir = self.run_path_pattern(inner, 0);
                let mut rows = Vec::new();
                for r in ir.rows {
                    if self.run_expr(&r.assignment, expr).get_bool() {
                        rows.push(r);
                        if self.limit_reached(&rows, limit) {
                            break;
                        }
                    }
                }
                IntermediateResult::new(rows)
            }
            PathPattern::Repeat { pattern, lb, ub } => match ub {
                Some(ub) => self.run_repetition_range(pattern, *lb, *ub, limit),
                None => match self.unbounded_policy.get() {
                    // Length-ordered k-shortest search.
                    UnboundedPolicy::Shortest { count, groups } => {
                        self.run_repetition_shortest(pattern, *lb, count, groups, limit, None)
                    }
                    // Finite enumeration of paths the mode admits.
                    UnboundedPolicy::Mode(mode) => {
                        self.run_repetition_unbounded_mode(pattern, *lb, mode, limit, None)
                    }
                    // Infinite under WALK/ALL; the typechecker
                    // (`check_unbounded_repetition`) rejects this, so
                    // reaching here is an invariant violation.
                    UnboundedPolicy::Forbidden => panic!(
                        "unbounded repetition reached the runtime without a finite-making \
                         prefix; this must be rejected by check_unbounded_repetition"
                    ),
                },
            },
            PathPattern::Questioned(inner) => {
                let ir_empty = self.run_path_pattern(&PathPattern::Node(None), limit);
                let remaining = if limit > 0 {
                    limit.saturating_sub(ir_empty.rows.len())
                } else {
                    0
                };
                let ir_inner = self.run_path_pattern(inner, remaining);
                ir_empty.union(ir_inner)
            }
            PathPattern::Join(q1, q2) => self.run_join(q1, q2, limit),
            PathPattern::Selected { prefix, pattern } => {
                // Node-dominated BFS fast-path for the common single-edge
                // SHORTEST shape; falls through to the generic selection
                // when its preconditions don't hold.
                if let Some(ir) = self.try_shortest_bfs(prefix, pattern, limit) {
                    return ir;
                }
                // Selection ranks the full candidate set, so the inner runs
                // without LIMIT and the caller limit is applied afterwards.
                let prev = self.unbounded_policy.get();
                self.unbounded_policy
                    .set(unbounded_policy_for(Some(*prefix)));
                let ir = self.run_path_pattern(pattern, 0);
                self.unbounded_policy.set(prev);
                let mut selected = apply_path_prefix(ir, *prefix);
                if limit > 0 && selected.rows.len() > limit {
                    selected.rows.truncate(limit);
                }
                selected
            }
            PathPattern::Named { var, pattern } => {
                // Evaluate the operand, then bind its matched path (the
                // single path each row carries — a Named operand never
                // contains a top-level Join, so `paths` has one entry) to
                // the path variable as a materialized `PathValue::Path`.
                let mut ir = self.run_path_pattern(pattern, limit);
                for row in &mut ir.rows {
                    let elems = row.path().0.clone();
                    row.assignment.extend(var.clone(), PathValue::Path(elems));
                }
                ir
            }
        }
    }

    // --- Optimized node pattern: uses label index when available ---

    fn run_node_pattern(&self, p: &PathPattern, limit: usize) -> IntermediateResult {
        let desc = p.descriptor();
        let candidates = self.get_candidate_nodes(desc);
        let var = desc.and_then(|d| d.var.as_deref());

        // Honor `limit` at scan time so a small cap doesn't enumerate
        // the full candidate set. `0` is unbounded per runtime convention.
        let mut rows: Vec<ResultRow> = Vec::new();
        for &id in &candidates {
            if !self.filter_node(id, desc) {
                continue;
            }
            let pv = PathValue::Node(id);
            rows.push(ResultRow::new(
                Path(vec![pv.clone()]),
                Assignment::from_optional(var, pv),
            ));
            if limit > 0 && rows.len() >= limit {
                break;
            }
        }
        IntermediateResult::new(rows)
    }

    /// Get candidate node IDs — the smallest set the descriptor names.
    ///
    /// An indexed equality is consulted before the label index, because a
    /// point lookup names a handful of nodes where a label names all of
    /// them. Without this a lone node pattern had no route to the
    /// secondary index at all: the only caller of `lookup_node_eq` was the
    /// LTJ constant-folding pre-pass, which needs the pattern to decompose
    /// into triples, and a pattern with no edges never does. So
    /// `MATCH (a:img) WHERE a.id = 1164163` scanned every node carrying
    /// the label — 0.6 s at a million of them, 56 s at a hundred and
    /// sixty million, with a hash index sitting unused throughout.
    fn get_candidate_nodes(&self, desc: Option<&Descriptor>) -> Vec<Id> {
        if let Some(desc) = desc {
            if let Some(var) = desc.var.as_deref() {
                if let Some(ids) = self.candidate_pins.borrow().get(var) {
                    return ids.as_ref().clone();
                }
            }
            if let Some(ids) = self.indexed_candidates(desc) {
                return ids;
            }
            if let Some(best) =
                self.smallest_label_set(&desc.dtype.label, |l| self.graph.nodes_with_label(l))
            {
                return best;
            }
        }
        self.graph.nodes()
    }

    /// Node ids an indexed `=` predicate on this descriptor names, if any.
    ///
    /// Only a *narrowing* is claimed here, never a decision: `filter_node`
    /// still runs over whatever comes back, so this may return a superset
    /// and may not return a subset. Two things make it a superset:
    ///
    /// - `required_labels()` yields the labels the node must carry, and is
    ///   empty for a disjunction, so `A|B` narrows to nothing rather than
    ///   wrongly to `A`.
    /// - An index on `(l, attr)` holds every `l`-node that carries `attr`.
    ///   One that does not carry it reads as null, which no `=` satisfies,
    ///   so its absence from the index costs no match.
    fn indexed_candidates(&self, desc: &Descriptor) -> Option<Vec<Id>> {
        let labels = desc.dtype.label.required_labels();
        if labels.is_empty() {
            return None;
        }
        for (attr, op, value) in &desc.value_preds {
            if *op != BinOp::Eq {
                continue;
            }
            for l in &labels {
                if let Some(hits) = self.graph.lookup_node_eq(l, attr, value) {
                    return Some(hits);
                }
            }
        }
        None
    }

    /// Whether some node of `pattern` is fixed, on every row, to a handful
    /// of nodes by an indexed equality — `(:Person {id: $p})`.
    ///
    /// The btree walk (`try_btree_ltj_real`) runs one pinned LTJ probe per
    /// id of the sort label it visits, and visits about `k · L / M` of them
    /// before it holds `k` rows, `L` being the ids in the label and `M` the
    /// ones in the answer. Running the join and sorting what it returns
    /// costs about `M`. An anchor confines the answer to the anchor's
    /// neighbourhood, so `M` is small and the matches are sparse in `L`:
    /// where the walk is slowest and the join cheapest. Without an anchor
    /// the answer spreads over the whole label and the walk wins by an
    /// order of magnitude. Measured on LDBC SF0.1: IC8 (anchored) 674 ms
    /// walking against 9 ms joining, while "the 20 most recent comments
    /// with their creators" (not anchored) is 12 ms walking against 803 ms
    /// joining.
    ///
    /// A cost estimate would also catch an anchor whose neighbourhood is
    /// large and dense in `L`; none of the LDBC shapes is one, and the
    /// anchor is a fact the planner already has rather than a guess.
    ///
    /// Only positions that bind on every row count: a union arm, a
    /// repetition or a `?` may not run, so an anchor inside one bounds
    /// nothing.
    fn pattern_is_anchored(&self, pattern: &PathPattern) -> bool {
        match pattern {
            PathPattern::Node(Some(d)) => self
                .indexed_candidates(d)
                .is_some_and(|ids| ids.len() <= ANCHOR_MAX_NODES),
            PathPattern::Concat(a, b) | PathPattern::Join(a, b) => {
                self.pattern_is_anchored(a) || self.pattern_is_anchored(b)
            }
            PathPattern::Filter(p, _)
            | PathPattern::Selected { pattern: p, .. }
            | PathPattern::Named { pattern: p, .. } => self.pattern_is_anchored(p),
            _ => false,
        }
    }

    // --- Optimized edge pattern: uses label index when available ---

    fn run_edge_pattern(&self, p: &PathPattern) -> IntermediateResult {
        match p {
            PathPattern::EdgeAnyDirection(d) => {
                let right = self.run_edge_pattern(&PathPattern::EdgeRight(d.clone()));
                let left = self.run_edge_pattern(&PathPattern::EdgeLeft(d.clone()));
                let undirected = self.run_edge_pattern(&PathPattern::EdgeUndirected(d.clone()));
                right.union(left).union(undirected)
            }
            PathPattern::EdgeRight(desc) | PathPattern::EdgeLeft(desc) => {
                let candidates = self.get_candidate_directed_edges(desc.as_ref());
                let is_right = matches!(p, PathPattern::EdgeRight(_));
                let var = desc.as_ref().and_then(|d| d.var.as_deref());

                // Cooperative cancellation on the global edge scan. This is
                // where an unbounded repetition spends most of its time:
                // `run_repetition_unbounded_mode` materialises every match
                // of its inner pattern before its worklist starts, so a
                // `-[:R]->*` over a 16.4 M-edge graph decodes and filters
                // every `:R` edge first. With the check only in the
                // worklist, a `.timeout 5` on that shape was honoured 31
                // seconds late (36.0 s), because the clock was never read
                // until the scan finished.
                let rows: Vec<ResultRow> = candidates
                    .iter()
                    .take_while(|_| !self.budget.expired())
                    .filter(|id| self.filter_edge(**id, desc.as_ref()))
                    .map(|&eid| {
                        let edge_pv = PathValue::EdgeDirectional(eid);
                        let (first, last) = if is_right {
                            (
                                PathValue::Node(self.graph.src(eid)),
                                PathValue::Node(self.graph.tgt(eid)),
                            )
                        } else {
                            (
                                PathValue::Node(self.graph.tgt(eid)),
                                PathValue::Node(self.graph.src(eid)),
                            )
                        };
                        ResultRow::new(
                            Path(vec![first, edge_pv.clone(), last]),
                            Assignment::from_optional(var, edge_pv),
                        )
                    })
                    .collect();
                IntermediateResult::new(rows)
            }
            PathPattern::EdgeUndirected(desc) => {
                let candidates = self.get_candidate_undirected_edges(desc.as_ref());
                let var = desc.as_ref().and_then(|d| d.var.as_deref());

                let mut rows = Vec::new();
                for &eid in candidates
                    .iter()
                    .filter(|id| self.filter_edge(**id, desc.as_ref()))
                {
                    let edge_pv = PathValue::EdgeUndirectional(eid);
                    let ep0 = self.graph.src(eid);
                    let ep1 = self.graph.tgt(eid);
                    rows.push(ResultRow::new(
                        Path(vec![
                            PathValue::Node(ep0),
                            edge_pv.clone(),
                            PathValue::Node(ep1),
                        ]),
                        Assignment::from_optional(var, edge_pv.clone()),
                    ));
                    rows.push(ResultRow::new(
                        Path(vec![
                            PathValue::Node(ep1),
                            edge_pv.clone(),
                            PathValue::Node(ep0),
                        ]),
                        Assignment::from_optional(var, edge_pv),
                    ));
                }
                IntermediateResult::new(rows)
            }
            _ => unreachable!(),
        }
    }

    fn get_candidate_directed_edges(&self, desc: Option<&Descriptor>) -> Vec<Id> {
        if let Some(desc) = desc {
            if let Some(best) = self.smallest_label_set(&desc.dtype.label, |l| {
                self.graph.directed_edges_with_label(l)
            }) {
                return best;
            }
        }
        self.graph.edges_directed()
    }

    fn get_candidate_undirected_edges(&self, desc: Option<&Descriptor>) -> Vec<Id> {
        if let Some(desc) = desc {
            if let Some(best) = self.smallest_label_set(&desc.dtype.label, |l| {
                self.graph.undirected_edges_with_label(l)
            }) {
                return best;
            }
        }
        self.graph.edges_undirected()
    }

    // --- Join: Q1, Q2 — cross-product with assignment unification ---

    fn run_join(&self, q1: &PathPattern, q2: &PathPattern, limit: usize) -> IntermediateResult {
        // Try LTJ for multi-way joins. The TripleIndex is shared via Arc;
        // built once per Runtime (or supplied by the connection that built
        // it at open) and reused across every subsequent query.
        let join_pattern = PathPattern::Join(Box::new(q1.clone()), Box::new(q2.clone()));
        let index = self.triple_index();
        if let Some(result) = pattern_extract::try_ltj(
            self.graph,
            &join_pattern,
            &index,
            limit,
            &self.cfg(),
            &self.budget,
        ) {
            return result;
        }
        // Any-direction join (pure or mixed with directed): route each
        // triple to the plain or mirrored index inside one LTJ. The kill
        // switch is checked here, not just inside `try_ltj_mixed`, so the
        // mirror is never built when it is disabled (see
        // `RuntimeCfg::anydir_ltj`).
        if pattern_extract::has_any_direction(&join_pattern) && self.cfg().anydir_ltj {
            if let Some(result) = pattern_extract::try_ltj_mixed(
                self.graph,
                &join_pattern,
                &index,
                &self.anydir_index(),
                limit,
                &self.cfg(),
                &self.budget,
            ) {
                return result;
            }
        }

        // Fallback to pairwise hash-join
        let ir1 = self.run_path_pattern(q1, 0);
        let ir2 = self.run_path_pattern(q2, 0);

        let shared_vars: Vec<String> = {
            let fv1 = q1.freevars();
            let fv2 = q2.freevars();
            fv1.intersection(&fv2).cloned().collect()
        };

        // If there are shared variables, build a hash index on ir2 for efficiency
        if let Some(join_var) = shared_vars.first() {
            let mut ir2_by_val: HashMap<&PathValue, Vec<usize>> = HashMap::new();
            for (i, r2) in ir2.rows.iter().enumerate() {
                if let Some(pv) = r2.assignment.get(join_var) {
                    ir2_by_val.entry(pv).or_default().push(i);
                }
            }

            let mut rows = Vec::new();
            'outer: for r1 in &ir1.rows {
                if let Some(pv) = r1.assignment.get(join_var) {
                    if let Some(indices) = ir2_by_val.get(pv) {
                        for &idx in indices {
                            let r2 = &ir2.rows[idx];
                            if r1.assignment.can_unify(&r2.assignment) {
                                rows.push(ResultRow::join(
                                    r1,
                                    r2,
                                    r1.assignment.unify(&r2.assignment),
                                ));
                                if self.limit_reached(&rows, limit) {
                                    break 'outer;
                                }
                            }
                        }
                    }
                }
            }
            return IntermediateResult::new(rows);
        }

        // No shared variables: full cross-product
        let mut rows = Vec::new();
        'outer2: for r1 in &ir1.rows {
            for r2 in &ir2.rows {
                rows.push(ResultRow::join(r1, r2, r1.assignment.unify(&r2.assignment)));
                if self.limit_reached(&rows, limit) {
                    break 'outer2;
                }
            }
        }
        IntermediateResult::new(rows)
    }

    // --- Optimized concatenation: uses adjacency when right side is edge/node ---

    fn run_concat_pattern(
        &self,
        p1: &PathPattern,
        p2: &PathPattern,
        limit: usize,
    ) -> IntermediateResult {
        // Try LTJ for chains of directed edges. Cached TripleIndex via Arc.
        let concat_pattern = PathPattern::Concat(Box::new(p1.clone()), Box::new(p2.clone()));
        let index = self.triple_index();
        if let Some(result) = pattern_extract::try_ltj(
            self.graph,
            &concat_pattern,
            &index,
            limit,
            &self.cfg(),
            &self.budget,
        ) {
            return result;
        }
        // Any-direction chain (pure or mixed with directed): route each
        // triple to the plain or mirrored index inside one LTJ. A
        // repetition is not decomposable, so a chain containing `-[e]-{n,m}`
        // still takes the seeded traversal below; this catches flat chains
        // like `(a)-[]-(b)-[]-(c)` and `(a)-[:X]->(b)-[]-(c)`.
        if pattern_extract::has_any_direction(&concat_pattern) && self.cfg().anydir_ltj {
            if let Some(result) = pattern_extract::try_ltj_mixed(
                self.graph,
                &concat_pattern,
                &index,
                &self.anydir_index(),
                limit,
                &self.cfg(),
                &self.budget,
            ) {
                return result;
            }
        }

        let ir1 = self.run_path_pattern(p1, 0);

        // Optimization: if p2 is a simple edge or node pattern, use adjacency-driven execution
        match p2 {
            PathPattern::EdgeRight(desc) => {
                return self.concat_with_directed_edge(&ir1, desc.as_ref(), true, limit);
            }
            PathPattern::EdgeLeft(desc) => {
                return self.concat_with_directed_edge(&ir1, desc.as_ref(), false, limit);
            }
            PathPattern::EdgeUndirected(desc) => {
                return self.concat_with_undirected_edge(&ir1, desc.as_ref(), limit);
            }
            PathPattern::EdgeAnyDirection(desc) => {
                let right = self.concat_with_directed_edge(&ir1, desc.as_ref(), true, limit);
                if self.limit_reached(&right.rows, limit) {
                    return right;
                }
                let remaining = if limit > 0 {
                    limit - right.rows.len()
                } else {
                    0
                };
                let left = self.concat_with_directed_edge(&ir1, desc.as_ref(), false, remaining);
                let combined = right.union(left);
                if self.limit_reached(&combined.rows, limit) {
                    return combined;
                }
                let remaining = if limit > 0 {
                    limit - combined.rows.len()
                } else {
                    0
                };
                let und = self.concat_with_undirected_edge(&ir1, desc.as_ref(), remaining);
                return combined.union(und);
            }
            PathPattern::Node(desc) => {
                return self.concat_with_node(&ir1, desc.as_ref(), limit);
            }
            // For Filter wrapping an edge pattern, we can still optimize the edge part
            PathPattern::Filter(inner, expr) => {
                if let Some(optimized) =
                    self.try_concat_with_filtered_edge(&ir1, inner, expr, limit)
                {
                    return optimized;
                }
            }
            // Bounded single-edge repetition: expand level-by-level from
            // the already-filtered left rows instead of materializing the
            // repetition globally (issue #57).
            PathPattern::Repeat { pattern, lb, ub } => {
                if let Some(seeded) =
                    self.try_concat_with_edge_repetition(&ir1, pattern, *lb, *ub, limit)
                {
                    return seeded;
                }
                if let Some(ir2) = self.try_seeded_unbounded_repetition(&ir1, pattern, *lb, *ub) {
                    return Self::hash_join(&ir1, &ir2, limit);
                }
            }
            _ => {}
        }

        // Fallback: cross-product for complex right-side patterns
        let ir2 = self.run_path_pattern(p2, 0);
        Self::hash_join(&ir1, &ir2, limit)
    }

    /// Seeded unbounded repetition: evaluate the right operand of
    /// `Concat(left, (inner){lb,})` with its finite search (§16.6
    /// `SHORTEST` or a restrictive mode) started only from the nodes the
    /// left rows end on, instead of from every node in the graph.
    ///
    /// The unseeded search computes one budget per `(first, last)` pair of
    /// the repetition over the whole graph, and the join that follows
    /// throws away every pair whose `first` the left side never reaches.
    /// On a 2 610-node street graph that is 6.8 M shortest walks, each a
    /// materialised row, held at once: several GB of RAM for a query whose
    /// left side pins a single corner. Seeding changes nothing but the
    /// start set. Walks rooted at different nodes never meet in either
    /// search (a walk extends only walks with its own `first`, and every
    /// budget is keyed by `first`), and restricting the seeds keeps their
    /// relative order, so each kept root sees exactly the pops, admissions
    /// and ties it saw before. The result is the old one minus rows the
    /// join would have dropped.
    ///
    /// `None` (→ the global search + join) for a bounded repetition, a
    /// `WALK ALL` context, or `FROGQL_DISABLE_SEEDED_REPEAT=1`.
    fn try_seeded_unbounded_repetition(
        &self,
        ir1: &IntermediateResult,
        pattern: &PathPattern,
        lb: usize,
        ub: Option<usize>,
    ) -> Option<IntermediateResult> {
        if ub.is_some() || !self.cfg().seeded_repeat {
            return None;
        }
        let seeds: HashSet<Id> = ir1
            .rows
            .iter()
            .filter_map(|r| r.path().last_node_id())
            .collect();
        match self.unbounded_policy.get() {
            UnboundedPolicy::Shortest { count, groups } => {
                Some(self.run_repetition_shortest(pattern, lb, count, groups, 0, Some(&seeds)))
            }
            UnboundedPolicy::Mode(mode) => {
                Some(self.run_repetition_unbounded_mode(pattern, lb, mode, 0, Some(&seeds)))
            }
            UnboundedPolicy::Forbidden => None,
        }
    }

    /// Seeded repetition traversal: evaluate `Concat(left, (edge){lb,ub})`
    /// by stepping the adjacency one level at a time from the left rows,
    /// instead of the legacy route (`run_repetition_range` materializes
    /// every length-`lb..=ub` walk in the whole graph, then `hash_join`
    /// keeps the ones whose first node matches). When the left side is
    /// selective (`WHERE n1.account_number = ...`), the legacy route's
    /// global enumeration is the issue-#57 OOM; the seeded walk touches
    /// only the neighborhood actually reachable from the seeds.
    ///
    /// Semantics mirror the legacy path exactly:
    ///   - a named edge variable binds to a `PathValue::Group` of the
    ///     `k` traversed edges (legacy: `to_group` + `concat_group`);
    ///   - `lb == 0` contributes each seed row unchanged with an empty
    ///     Group binding (legacy: the `run_repetition_pattern(p, 0)`
    ///     all-nodes baseline, join-filtered back to the seeds);
    ///   - levels expand with no limit — a row absent from the output at
    ///     level `k` is still a live frontier for level `k+1`; the caller
    ///     limit truncates accumulated output only.
    ///
    /// Bails out (`None` → legacy path) on: unbounded `ub` (that shape is
    /// §16.6-gated and routed to the finite searches), a non-single-edge
    /// inner (one step must append exactly one edge), or an edge variable
    /// already bound by the left side (Group-vs-flat unification is the
    /// legacy join's concern). Differential coverage against the legacy
    /// route lives in `tests/seeded_repetition_test.rs`; disable with
    /// `FROGQL_DISABLE_SEEDED_REPEAT=1`.
    fn try_concat_with_edge_repetition(
        &self,
        ir1: &IntermediateResult,
        edge_pat: &PathPattern,
        lb: usize,
        ub: Option<usize>,
        limit: usize,
    ) -> Option<IntermediateResult> {
        if !self.cfg().seeded_repeat {
            return None;
        }
        let ub = ub?;
        if !matches!(
            edge_pat,
            PathPattern::EdgeRight(_)
                | PathPattern::EdgeLeft(_)
                | PathPattern::EdgeUndirected(_)
                | PathPattern::EdgeAnyDirection(_)
        ) {
            return None;
        }
        if lb > ub {
            return Some(IntermediateResult::empty());
        }

        // The step evaluators bind a *flat* edge value per hop, but
        // repetition semantics bind the variable to a Group of all hops:
        // strip the var for the step calls and rebuild the Group from the
        // path suffix after each level.
        let mut step_pat = edge_pat.clone();
        let var_name = match &mut step_pat {
            PathPattern::EdgeRight(Some(d))
            | PathPattern::EdgeLeft(Some(d))
            | PathPattern::EdgeUndirected(Some(d))
            | PathPattern::EdgeAnyDirection(Some(d)) => d.var.take(),
            _ => None,
        };
        if let Some(ref name) = var_name {
            // Left side already binds the same name: the legacy join's
            // unification semantics apply; stay on that path.
            if ir1.rows.iter().any(|r| r.assignment.get(name).is_some()) {
                return None;
            }
        }

        let mut out: Vec<ResultRow> = Vec::new();

        // Level 0 (lb == 0 only): zero hops, empty Group binding.
        if lb == 0 {
            let dom = edge_pat.freevars();
            for r in &ir1.rows {
                let mut row = r.clone();
                row.assignment.fill_empty_list(&dom);
                out.push(row);
            }
            if limit > 0 && out.len() >= limit {
                out.truncate(limit);
                return Some(IntermediateResult::new(out));
            }
        }

        // Levels 1..=ub, each seeded by the previous one.
        let mut frontier: Option<IntermediateResult> = None;
        for k in 1..=ub {
            let seeds = frontier.as_ref().unwrap_or(ir1);
            let mut next = self.run_edge_step(seeds, &step_pat);
            if let Some(ref name) = var_name {
                for row in &mut next.rows {
                    // The step appended exactly [edge, node]; the group
                    // grows by that edge.
                    let Some(edge) = last_edge_of(row.path()) else {
                        continue;
                    };
                    let group = match row.assignment.get(name) {
                        Some(PathValue::Group(g)) => {
                            let mut g = g.clone();
                            g.push(edge);
                            g
                        }
                        _ => vec![edge],
                    };
                    row.assignment.extend(name.clone(), PathValue::Group(group));
                }
            }
            if k >= lb {
                out.extend(next.rows.iter().cloned());
                if limit > 0 && out.len() >= limit {
                    out.truncate(limit);
                    return Some(IntermediateResult::new(out));
                }
            }
            if next.rows.is_empty() {
                break;
            }
            frontier = Some(next);
        }

        Some(IntermediateResult::new(out))
    }

    /// One repetition level: append a single edge to every seed row via
    /// the adjacency-driven concat evaluators. `step_pat` must be one of
    /// the four single-edge variants (guaranteed by the caller's guard).
    fn run_edge_step(
        &self,
        seeds: &IntermediateResult,
        step_pat: &PathPattern,
    ) -> IntermediateResult {
        match step_pat {
            PathPattern::EdgeRight(desc) => {
                self.concat_with_directed_edge(seeds, desc.as_ref(), true, 0)
            }
            PathPattern::EdgeLeft(desc) => {
                self.concat_with_directed_edge(seeds, desc.as_ref(), false, 0)
            }
            PathPattern::EdgeUndirected(desc) => {
                self.concat_with_undirected_edge(seeds, desc.as_ref(), 0)
            }
            PathPattern::EdgeAnyDirection(desc) => {
                let r = self.concat_with_directed_edge(seeds, desc.as_ref(), true, 0);
                let l = self.concat_with_directed_edge(seeds, desc.as_ref(), false, 0);
                let u = self.concat_with_undirected_edge(seeds, desc.as_ref(), 0);
                r.union(l).union(u)
            }
            _ => unreachable!("guarded by try_concat_with_edge_repetition"),
        }
    }

    /// Adjacency-driven concat: left results → outgoing/incoming edges → target nodes.
    fn concat_with_directed_edge(
        &self,
        ir1: &IntermediateResult,
        desc: Option<&Descriptor>,
        is_right: bool,
        limit: usize,
    ) -> IntermediateResult {
        let var = desc.and_then(|d| d.var.as_deref());
        let mut rows = Vec::new();

        'outer: for r1 in &ir1.rows {
            let Some(last_node) = r1.path().last_node_id() else {
                continue;
            };

            let edge_ids = if is_right {
                self.graph.outgoing_edges(last_node)
            } else {
                self.graph.incoming_edges(last_node)
            };

            for &eid in &edge_ids {
                if !self.filter_edge(eid, desc) {
                    continue;
                }
                let edge_pv = PathValue::EdgeDirectional(eid);
                let other_node = if is_right {
                    self.graph.tgt(eid)
                } else {
                    self.graph.src(eid)
                };
                let edge_mu = Assignment::from_optional(var, edge_pv.clone());
                if !r1.assignment.can_unify(&edge_mu) {
                    continue;
                }
                rows.push(r1.extend_path(
                    &Path(vec![
                        PathValue::Node(last_node),
                        edge_pv,
                        PathValue::Node(other_node),
                    ]),
                    r1.assignment.unify(&edge_mu),
                ));
                if self.limit_reached(&rows, limit) {
                    break 'outer;
                }
            }
        }
        IntermediateResult::new(rows)
    }

    fn concat_with_undirected_edge(
        &self,
        ir1: &IntermediateResult,
        desc: Option<&Descriptor>,
        limit: usize,
    ) -> IntermediateResult {
        let var = desc.and_then(|d| d.var.as_deref());
        let mut rows = Vec::new();

        'outer: for r1 in &ir1.rows {
            let Some(last_node) = r1.path().last_node_id() else {
                continue;
            };

            for &eid in &self.graph.undirected_edges_of(last_node) {
                if !self.filter_edge(eid, desc) {
                    continue;
                }
                let edge_pv = PathValue::EdgeUndirectional(eid);
                let ep0 = self.graph.src(eid);
                let ep1 = self.graph.tgt(eid);
                let other_node = if ep0 == last_node { ep1 } else { ep0 };

                let edge_mu = Assignment::from_optional(var, edge_pv.clone());
                if !r1.assignment.can_unify(&edge_mu) {
                    continue;
                }
                rows.push(r1.extend_path(
                    &Path(vec![
                        PathValue::Node(last_node),
                        edge_pv,
                        PathValue::Node(other_node),
                    ]),
                    r1.assignment.unify(&edge_mu),
                ));
                // Second orientation: other_node → edge → last_node
                // But wait — the edge is attached to last_node already.
                // For undirected edges in run_edge_pattern, we emit both orientations.
                // Here we only emit the one where last_node is an endpoint (which it is).
                // We need both orientations: last→other AND last→other reversed
                // Actually no — the path starts from last_node, so we only produce
                // last_node → edge → other_node. The other orientation would mean
                // the path goes from last_node through the same edge to the same nodes,
                // just labeling the endpoints differently. But since last_node is fixed,
                // we get: last_node, edge, other_node.
                // For the case where both endpoints are relevant, undirected_edges_of
                // returns the edge for BOTH endpoints, so if a path can reach either
                // endpoint, both are handled.
                if self.limit_reached(&rows, limit) {
                    break 'outer;
                }
            }
        }
        IntermediateResult::new(rows)
    }

    /// Adjacency-driven concat with a node pattern: just check if the last node matches.
    fn concat_with_node(
        &self,
        ir1: &IntermediateResult,
        desc: Option<&Descriptor>,
        limit: usize,
    ) -> IntermediateResult {
        let var = desc.and_then(|d| d.var.as_deref());
        let mut rows = Vec::new();

        for r1 in &ir1.rows {
            let Some(last_node) = r1.path().last_node_id() else {
                continue;
            };
            if !self.filter_node(last_node, desc) {
                continue;
            }
            let node_pv = PathValue::Node(last_node);
            let node_mu = Assignment::from_optional(var, node_pv);
            if !r1.assignment.can_unify(&node_mu) {
                continue;
            }
            // Node concat: the last node already IS the node, so path doesn't grow
            rows.push(r1.with_same_paths(r1.assignment.unify(&node_mu)));
            if self.limit_reached(&rows, limit) {
                break;
            }
        }
        IntermediateResult::new(rows)
    }

    /// Try to optimize concat with Filter(edge_pattern, expr).
    fn try_concat_with_filtered_edge(
        &self,
        ir1: &IntermediateResult,
        inner: &PathPattern,
        expr: &Expr,
        limit: usize,
    ) -> Option<IntermediateResult> {
        match inner {
            PathPattern::EdgeRight(desc) => {
                let ir = self.concat_with_directed_edge(ir1, desc.as_ref(), true, 0);
                Some(self.apply_filter(ir, expr, limit))
            }
            PathPattern::EdgeLeft(desc) => {
                let ir = self.concat_with_directed_edge(ir1, desc.as_ref(), false, 0);
                Some(self.apply_filter(ir, expr, limit))
            }
            PathPattern::EdgeUndirected(desc) => {
                let ir = self.concat_with_undirected_edge(ir1, desc.as_ref(), 0);
                Some(self.apply_filter(ir, expr, limit))
            }
            PathPattern::EdgeAnyDirection(desc) => {
                let r = self.concat_with_directed_edge(ir1, desc.as_ref(), true, 0);
                let l = self.concat_with_directed_edge(ir1, desc.as_ref(), false, 0);
                let u = self.concat_with_undirected_edge(ir1, desc.as_ref(), 0);
                Some(self.apply_filter(r.union(l).union(u), expr, limit))
            }
            _ => None,
        }
    }

    fn apply_filter(
        &self,
        ir: IntermediateResult,
        expr: &Expr,
        limit: usize,
    ) -> IntermediateResult {
        let mut rows = Vec::new();
        for r in ir.rows {
            if self.run_expr(&r.assignment, expr).get_bool() {
                rows.push(r);
                if self.limit_reached(&rows, limit) {
                    break;
                }
            }
        }
        IntermediateResult::new(rows)
    }

    /// Hash-join on the concatenation key (last node of ir1 = first node of ir2).
    /// O(n + m) expected instead of O(n × m) cross-product.
    fn hash_join(
        ir1: &IntermediateResult,
        ir2: &IntermediateResult,
        limit: usize,
    ) -> IntermediateResult {
        // Build hash map: first_node_id → Vec<index into ir2.rows>
        let mut ir2_by_first: HashMap<Id, Vec<usize>> = HashMap::new();
        for (i, r2) in ir2.rows.iter().enumerate() {
            if let Some(first) = r2.path().first_node_id() {
                ir2_by_first.entry(first).or_default().push(i);
            }
        }

        let mut rows = Vec::new();
        'outer: for r1 in &ir1.rows {
            let Some(last) = r1.path().last_node_id() else {
                continue;
            };
            let Some(matches) = ir2_by_first.get(&last) else {
                continue;
            };
            for &idx in matches {
                let r2 = &ir2.rows[idx];
                if r1.assignment.can_unify(&r2.assignment) {
                    rows.push(r1.extend_path(r2.path(), r1.assignment.unify(&r2.assignment)));
                    if limit > 0 && rows.len() >= limit {
                        break 'outer;
                    }
                }
            }
        }
        IntermediateResult::new(rows)
    }

    fn run_repetition_pattern(&self, p: &PathPattern, n: usize) -> IntermediateResult {
        if n == 0 {
            let mut mu = Assignment::new();
            mu.fill_empty_list(&p.freevars());
            let all_nodes = self.graph.nodes();
            let rows: Vec<ResultRow> = all_nodes
                .iter()
                .map(|&id| ResultRow::new(Path(vec![PathValue::Node(id)]), mu.clone()))
                .collect();
            return IntermediateResult::new(rows);
        }

        let ir = self.run_path_pattern(p, 0);
        let grouped = ir.to_group();

        if n == 1 {
            return grouped;
        }

        // Build hash map once: first_node_id → indices in grouped.rows
        let mut grouped_by_first: HashMap<Id, Vec<usize>> = HashMap::new();
        for (i, r) in grouped.rows.iter().enumerate() {
            if let Some(first) = r.path().first_node_id() {
                grouped_by_first.entry(first).or_default().push(i);
            }
        }

        let mut res = grouped.clone();
        for _ in 1..n {
            let mut new_rows = Vec::new();
            for r in &res.rows {
                let Some(last) = r.path().last_node_id() else {
                    continue;
                };
                let Some(matches) = grouped_by_first.get(&last) else {
                    continue;
                };
                for &idx in matches {
                    new_rows.push(r.concat_group(&grouped.rows[idx]));
                }
            }
            res = IntermediateResult::new(new_rows);
        }
        res
    }

    /// Range-incremental repetition. Evaluates the inner pattern once,
    /// builds the first→indices hash map once, then walks every level
    /// 1..=ub appending rows directly to a single `acc` vector. The
    /// previous level's row range is reused (by index) as the source
    /// for the next level, so no level beyond level 1 is ever cloned —
    /// each row lives in `acc` exactly once. Levels below `lb` are
    /// built in-place and drained at the end via a single `Vec::drain`
    /// (one O(remaining) memmove). For `lb == ub` it does the same
    /// work as legacy minus 1 inner eval; for `lb < ub` it replaces the
    /// legacy O((ub-lb+1) * ub) build work with O(ub).
    fn run_repetition_range(
        &self,
        p: &PathPattern,
        lb: usize,
        ub: usize,
        limit: usize,
    ) -> IntermediateResult {
        if lb > ub {
            return IntermediateResult::empty();
        }

        // Length 0 is a special case: a row per node, with empty-list
        // bindings. Reuse the legacy n=0 codepath rather than
        // duplicating the all-nodes scan.
        let mut prefix_rows = if lb == 0 {
            self.run_repetition_pattern(p, 0).rows
        } else {
            Vec::new()
        };

        if ub == 0 {
            if limit > 0 && prefix_rows.len() > limit {
                prefix_rows.truncate(limit);
            }
            return IntermediateResult::new(prefix_rows);
        }
        if limit > 0 && prefix_rows.len() >= limit {
            prefix_rows.truncate(limit);
            return IntermediateResult::new(prefix_rows);
        }

        let grouped = self.run_path_pattern(p, 0).to_group();
        if grouped.rows.is_empty() {
            return IntermediateResult::new(prefix_rows);
        }

        let mut grouped_by_first: HashMap<Id, Vec<usize>> = HashMap::new();
        for (i, r) in grouped.rows.iter().enumerate() {
            if let Some(first) = r.path().first_node_id() {
                grouped_by_first.entry(first).or_default().push(i);
            }
        }

        // Single buffer for levels 1..=ub. level_ranges[k-1] = (start, end)
        // points to level k inside `rows`. The previous level's slice is
        // borrowed by index when building the next.
        let mut rows: Vec<ResultRow> = Vec::new();
        let mut level_ranges: Vec<(usize, usize)> = Vec::with_capacity(ub);

        // Level 1: cloned once from `grouped` (small — just the inner
        // pattern's result table). Subsequent levels live in `rows` only.
        rows.extend(grouped.rows.iter().cloned());
        level_ranges.push((0, rows.len()));

        for k in 2..=ub {
            let (prev_start, prev_end) = level_ranges[k - 2];
            if prev_start == prev_end {
                break;
            }
            let cur_start = rows.len();
            for i in prev_start..prev_end {
                // Cooperative cancellation. A bounded repetition always
                // terminates, which is not the same as terminating in a
                // time anyone will wait for: each level multiplies the row
                // count by the average out-degree, so `{1,8}` over a
                // 16 M-edge graph is finite and unbounded in practice.
                // Same reason the unbounded-mode worklist checks.
                if self.budget.expired() {
                    break;
                }
                let Some(last) = rows[i].path().last_node_id() else {
                    continue;
                };
                if let Some(matches) = grouped_by_first.get(&last) {
                    // `matches` borrows from grouped_by_first (HashMap),
                    // which is independent of `rows` — no borrow conflict.
                    // Each `concat_group` call is a short borrow of rows[i]
                    // that ends before the subsequent `rows.push`.
                    for &idx in matches {
                        let new_row = rows[i].concat_group(&grouped.rows[idx]);
                        rows.push(new_row);
                    }
                }
            }
            level_ranges.push((cur_start, rows.len()));

            // Early termination on limit (counts only levels >= lb that
            // have been built so far; we approximate by total rows minus
            // the soon-to-be-drained prefix).
            if limit > 0 {
                let drained_so_far: usize = level_ranges
                    .iter()
                    .take(lb.saturating_sub(1).min(level_ranges.len()))
                    .map(|(s, e)| e - s)
                    .sum();
                if rows.len().saturating_sub(drained_so_far) >= limit {
                    break;
                }
            }
        }

        // Drop levels [1, lb-1] from rows by draining the contiguous
        // prefix they occupy. Single memmove of the remaining tail.
        if lb > 1 {
            let drop_levels = (lb - 1).min(level_ranges.len());
            let drop_until = level_ranges
                .get(drop_levels - 1)
                .map(|(_, e)| *e)
                .unwrap_or(0);
            if drop_until > 0 {
                rows.drain(0..drop_until);
            }
        }

        // Splice the optional length-0 baseline at the front.
        if !prefix_rows.is_empty() {
            prefix_rows.extend(rows);
            rows = prefix_rows;
        }

        if limit > 0 && rows.len() > limit {
            rows.truncate(limit);
        }
        IntermediateResult::new(rows)
    }

    /// Unbounded repetition (`*` → `lb == 0`, `+` → `lb == 1`) under a
    /// SHORTEST-family search in WALK mode: the `count` shortest paths
    /// (`groups == false`) or the paths in the `count` shortest length
    /// groups (`groups == true`) per boundary pair `(first, last)`.
    ///
    /// **Why it terminates on cycles.** Under WALK an unbounded repeat is
    /// infinite (every extra lap is another match), but the k-shortest
    /// answer is finite: a length-ordered search admits at most `count`
    /// paths (or length groups) per boundary pair and then prunes, and on
    /// a cycle the per-pair lengths strictly grow so every reachable pair
    /// fills its quota in finitely many steps.
    ///
    /// **Why pruning is sound (optimal substructure).** If a path π to
    /// boundary pair `(s, u)` has a length among `u`'s `count` shortest,
    /// then its prefix π′ to the predecessor pair `(s, t)` also has a
    /// length among `t`'s `count` shortest: otherwise there would be ≥
    /// `count` strictly shorter prefixes to `t`, each extending to a
    /// strictly shorter path to `u`, contradicting π's rank. So a path
    /// whose pair is already full can never be the prefix of a wanted
    /// path and is dropped without expansion — for both PATHS (admit ≤
    /// `count` paths) and GROUPS (admit ≤ `count` distinct lengths). A
    /// min-heap on length feeds paths in non-decreasing order, so this
    /// per-pair budgeting is exact.
    ///
    /// `lb <= 1` is guaranteed by the caller (the typechecker routes
    /// `{n,}` with `n >= 2` to a restrictive mode instead).
    fn run_repetition_shortest(
        &self,
        p: &PathPattern,
        lb: usize,
        count: usize,
        groups: bool,
        limit: usize,
        seeds: Option<&HashSet<Id>>,
    ) -> IntermediateResult {
        // Admit `pair` at `len` against the per-pair budget, recording it.
        // Returns whether the path is wanted (and so worth expanding).
        fn admit(
            groups: bool,
            count: usize,
            taken: &mut HashMap<(Id, Id), usize>,
            lens: &mut HashMap<(Id, Id), Vec<usize>>,
            pair: (Id, Id),
            len: usize,
        ) -> bool {
            if groups {
                let v = lens.entry(pair).or_default();
                if v.contains(&len) {
                    return true; // another path in an already-counted group
                }
                if v.len() < count {
                    v.push(len);
                    return true; // a new (still within budget) length group
                }
                false
            } else {
                let c = taken.entry(pair).or_insert(0);
                if *c < count {
                    *c += 1;
                    return true;
                }
                false
            }
        }

        // `*` admits the length-0 match: one row per node (a == b), the
        // shortest possible path for every self pair.
        let mut result: Vec<ResultRow> = if lb == 0 {
            let mut rows = self.run_repetition_pattern(p, 0).rows;
            if let Some(seeds) = seeds {
                rows.retain(|r| starts_in(r, seeds));
            }
            rows
        } else {
            Vec::new()
        };

        let grouped = self.run_path_pattern(p, 0).to_group();
        if grouped.rows.is_empty() {
            if limit > 0 && result.len() > limit {
                result.truncate(limit);
            }
            return IntermediateResult::new(result);
        }

        let mut grouped_by_first: HashMap<Id, Vec<usize>> = HashMap::new();
        for (i, r) in grouped.rows.iter().enumerate() {
            if let Some(first) = r.path().first_node_id() {
                grouped_by_first.entry(first).or_default().push(i);
            }
        }

        let mut taken: HashMap<(Id, Id), usize> = HashMap::new();
        let mut lens: HashMap<(Id, Id), Vec<usize>> = HashMap::new();

        // The length-0 self matches occupy each self pair's first budget
        // slot, so a 1-lap cycle back to the start competes for what
        // remains (and is dropped under `count == 1`).
        if lb == 0 {
            for r in &result {
                if let Some(n) = r.path().first_node_id() {
                    admit(groups, count, &mut taken, &mut lens, (n, n), 0);
                }
            }
        }

        // Seed the heap with the single inner-pattern applications.
        let mut heap: BinaryHeap<ShortestEntry> = BinaryHeap::new();
        let mut seq = 0usize;
        for r in &grouped.rows {
            if seeds.is_some_and(|s| !starts_in(r, s)) {
                continue;
            }
            heap.push(ShortestEntry {
                len: path_edge_len(r.path()),
                seq,
                reps: 1,
                row: r.clone(),
            });
            seq += 1;
        }

        while let Some(entry) = heap.pop() {
            if limit > 0 && result.len() >= limit {
                break;
            }
            let (Some(f), Some(l)) = (
                entry.row.path().first_node_id(),
                entry.row.path().last_node_id(),
            ) else {
                continue;
            };
            if !admit(groups, count, &mut taken, &mut lens, (f, l), entry.len) {
                continue;
            }
            if entry.reps >= lb {
                result.push(entry.row.clone());
            }
            if let Some(idxs) = grouped_by_first.get(&l) {
                for &idx in idxs {
                    let new_row = entry.row.concat_group(&grouped.rows[idx]);
                    heap.push(ShortestEntry {
                        len: path_edge_len(new_row.path()),
                        seq,
                        reps: entry.reps + 1,
                        row: new_row,
                    });
                    seq += 1;
                }
            }
        }

        if limit > 0 && result.len() > limit {
            result.truncate(limit);
        }
        IntermediateResult::new(result)
    }

    /// Neighbors of `node` for the BFS, honoring the edge label and the
    /// traversal direction. `reverse` flips a directed edge's adjacency —
    /// used when the search is driven from the *target* endpoint set, so a
    /// forward `-[:L]->` is walked backwards. Yields `(edge_id, neighbor)`.
    fn bfs_neighbors(
        &self,
        node: Id,
        desc: Option<&Descriptor>,
        dir: BfsEdgeDir,
        reverse: bool,
    ) -> Vec<(Id, Id)> {
        let mut out = Vec::new();
        // For a directed edge, decide whether forward traversal follows the
        // outgoing (→tgt) or incoming (→src) adjacency; `reverse` swaps it.
        let follow_outgoing = match dir {
            BfsEdgeDir::Out => !reverse,
            BfsEdgeDir::In => reverse,
            BfsEdgeDir::Undirected => {
                for eid in self.graph.undirected_edges_of(node) {
                    if !self.filter_edge(eid, desc) {
                        continue;
                    }
                    let s = self.graph.src(eid);
                    let t = self.graph.tgt(eid);
                    out.push((eid, if s == node { t } else { s }));
                }
                return out;
            }
        };
        let edges = if follow_outgoing {
            self.graph.outgoing_edges(node)
        } else {
            self.graph.incoming_edges(node)
        };
        for eid in edges {
            if !self.filter_edge(eid, desc) {
                continue;
            }
            let nbr = if follow_outgoing {
                self.graph.tgt(eid)
            } else {
                self.graph.src(eid)
            };
            out.push((eid, nbr));
        }
        out
    }

    /// Resolve one endpoint pattern to a [`BfsEndpoint`]: the universal set
    /// for an unconstrained `(x)`, or a materialized candidate map.
    fn bfs_endpoint(&self, p: &PathPattern) -> BfsEndpoint {
        let pinned = endpoint_var(p).is_some_and(|v| self.candidate_pins.borrow().contains_key(&v));
        if is_unconstrained_node(p) && !pinned {
            return BfsEndpoint::All {
                var: endpoint_var(p),
            };
        }
        let ir = self.run_path_pattern(p, 0);
        let mut rows: HashMap<Id, ResultRow> = HashMap::with_capacity(ir.rows.len());
        for r in ir.rows {
            if let Some(id) = r.path().last_node_id() {
                rows.entry(id).or_insert(r);
            }
        }
        BfsEndpoint::Set { rows }
    }

    /// Fast-path for `[ANY|ALL] SHORTEST` (count 1) over a single repeated
    /// edge between two node endpoints: a node-dominated BFS instead of the
    /// walk-enumeration heap in [`run_repetition_shortest`]. Each node is
    /// settled once, so the cost is O(V + E) per source rather than `b^d`.
    ///
    /// Returns `None` (caller falls back to the generic selection path)
    /// whenever a precondition fails, so semantics never regress:
    ///   - prefix is not WALK + `SHORTEST 1 PATHS|GROUPS`
    ///     (`ANY SHORTEST` / `ALL SHORTEST`);
    ///   - the pattern is not `(src) [single-edge]{lb,ub} (tgt)`;
    ///   - the repeated edge binds a variable, is any-direction, or the
    ///     lower bound is ≥ 2 (shortest-walk-of-length-≥2 may revisit
    ///     nodes — outside the simple-BFS regime);
    ///   - both endpoints are unconstrained (a true all-pairs search).
    fn try_shortest_bfs(
        &self,
        prefix: &PathPrefix,
        pattern: &PathPattern,
        limit: usize,
    ) -> Option<IntermediateResult> {
        if !self.cfg().shortest_bfs {
            return None;
        }
        if prefix.mode != PathMode::Walk {
            return None;
        }
        let groups = match prefix.search {
            PathSearch::ShortestPaths { count: 1 } => false,
            PathSearch::ShortestGroups { count: 1 } => true,
            _ => return None,
        };

        // Shape: Concat(Concat(src, Repeat{single-edge, lb, ub}), tgt),
        // where src/tgt are node endpoints (possibly Filter-wrapped).
        let PathPattern::Concat(left, tgt) = pattern else {
            return None;
        };
        let PathPattern::Concat(src, rep) = left.as_ref() else {
            return None;
        };
        let PathPattern::Repeat {
            pattern: inner,
            lb,
            ub,
        } = rep.as_ref()
        else {
            return None;
        };
        let (lb, ub) = (*lb, *ub);
        if lb > 1 {
            return None;
        }
        let (edge_desc, dir) = single_edge_dir(inner)?;
        if edge_desc.and_then(|d| d.var.as_deref()).is_some() {
            return None;
        }
        // Validate both endpoints are node patterns; evaluate the full
        // (Filter-wrapped) sub-patterns so endpoint value predicates run.
        node_endpoint(src)?;
        node_endpoint(tgt)?;
        let src_end = self.bfs_endpoint(src);
        let tgt_end = self.bfs_endpoint(tgt);

        // A both-unconstrained pattern is a genuine all-pairs search; leave
        // it to the generic path rather than enumerate the whole graph.
        if src_end.finite_len().is_none() && tgt_end.finite_len().is_none() {
            return None;
        }

        let mut rows: Vec<ResultRow> = Vec::new();

        // `*` (lb == 0) admits the length-0 self match for every node that
        // satisfies BOTH endpoints — the unique shortest path for its
        // (n, n) partition, so no longer (n, n) path is ever emitted.
        // Coincident-endpoint pairs (a node satisfying BOTH endpoints).
        let self_ids: Vec<Id> = match (&src_end, &tgt_end) {
            (BfsEndpoint::Set { rows: s }, _) => s
                .keys()
                .copied()
                .filter(|id| tgt_end.contains(*id))
                .collect(),
            (_, BfsEndpoint::Set { rows: t }) => t
                .keys()
                .copied()
                .filter(|id| src_end.contains(*id))
                .collect(),
            _ => Vec::new(), // both All — excluded above
        };
        if lb == 0 {
            // `*` admits the length-0 self match — the unique shortest path
            // for each (n, n) partition.
            for &id in &self_ids {
                let a = src_end.row_for(id);
                let b = tgt_end.row_for(id);
                if !a.assignment.can_unify(&b.assignment) {
                    continue;
                }
                rows.push(ResultRow::with_paths(
                    vec![Path(vec![PathValue::Node(id)])],
                    a.assignment.unify(&b.assignment),
                ));
            }
        } else if !self_ids.is_empty() {
            // `+`/`{1,…}`: a coincident pair needs a closed walk of length
            // ≥ 1. Under WALK an undirected edge yields the trivial reuse
            // walk `n-e-m-e-n` (length 2, or 1 for a self-loop), matching the
            // generic enumerator. A directed closed walk is a genuine cycle
            // search; defer those to the generic path to stay exact.
            if dir == BfsEdgeDir::Undirected {
                for &id in &self_ids {
                    self.emit_undirected_self_cycles(
                        id, edge_desc, ub, groups, &src_end, &tgt_end, &mut rows,
                    );
                }
            } else {
                return None;
            }
        }

        // Drive the BFS from the side with fewer sources; that side must be
        // finite. When driving from the target endpoint, walk the adjacency
        // in reverse and re-orient reconstructed paths to src→tgt order.
        let drive_from_src = match (src_end.finite_len(), tgt_end.finite_len()) {
            (Some(s), Some(t)) => s <= t,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => unreachable!("both-All returned above"),
        };
        let (driving, other, reverse) = if drive_from_src {
            (&src_end, &tgt_end, false)
        } else {
            (&tgt_end, &src_end, true)
        };

        let driving_ids: Vec<Id> = match driving {
            BfsEndpoint::Set { rows } => rows.keys().copied().collect(),
            BfsEndpoint::All { .. } => unreachable!("driving side is finite"),
        };
        let other_ids: Option<HashSet<Id>> = match other {
            BfsEndpoint::Set { rows } => Some(rows.keys().copied().collect()),
            BfsEndpoint::All { .. } => None,
        };

        for s in driving_ids {
            self.bfs_from_source(
                s,
                edge_desc,
                dir,
                reverse,
                ub,
                groups,
                &other_ids,
                drive_from_src,
                &src_end,
                &tgt_end,
                &mut rows,
                limit,
            );
            if limit > 0 && rows.len() >= limit {
                break;
            }
        }

        if limit > 0 && rows.len() > limit {
            rows.truncate(limit);
        }
        Some(IntermediateResult::new(rows))
    }

    /// Emit the shortest closed walk(s) from `n` back to `n` over an
    /// undirected edge, for a coincident `(n, n)` pair under `+`/`{1,…}`.
    /// WALK allows edge and node reuse, so the minimum is a self-loop
    /// (length 1) when one exists, else the trivial `n-e-m-e-n` reuse walk
    /// (length 2) over every incident edge — emitted only if the upper bound
    /// `ub` admits that length. With `groups` all minimum-length walks are
    /// emitted; otherwise one. Mirrors the generic enumerator.
    #[allow(clippy::too_many_arguments)]
    fn emit_undirected_self_cycles(
        &self,
        n: Id,
        edge_desc: Option<&Descriptor>,
        ub: Option<usize>,
        groups: bool,
        src_end: &BfsEndpoint,
        tgt_end: &BfsEndpoint,
        rows: &mut Vec<ResultRow>,
    ) {
        // `ub.is_none_or(...)` open-coded to keep the crate MSRV at 1.71
        // (`Option::is_none_or` is stable only since 1.82).
        let admits = |len: usize| match ub {
            None => true,
            Some(u) => len <= u,
        };
        let a = src_end.row_for(n);
        let b = tgt_end.row_for(n);
        if !a.assignment.can_unify(&b.assignment) {
            return;
        }
        let mu = a.assignment.unify(&b.assignment);

        let mut self_loops: Vec<Id> = Vec::new();
        let mut spokes: Vec<(Id, Id)> = Vec::new(); // (edge_id, neighbor)
        for eid in self.graph.undirected_edges_of(n) {
            if !self.filter_edge(eid, edge_desc) {
                continue;
            }
            let s = self.graph.src(eid);
            let t = self.graph.tgt(eid);
            if s == n && t == n {
                self_loops.push(eid);
            } else {
                spokes.push((eid, if s == n { t } else { s }));
            }
        }

        let loop_path = |eid: Id| {
            Path(vec![
                PathValue::Node(n),
                PathValue::EdgeUndirectional(eid),
                PathValue::Node(n),
            ])
        };
        let spoke_path = |eid: Id, m: Id| {
            Path(vec![
                PathValue::Node(n),
                PathValue::EdgeUndirectional(eid),
                PathValue::Node(m),
                PathValue::EdgeUndirectional(eid),
                PathValue::Node(n),
            ])
        };

        let paths: Vec<Path> = if !self_loops.is_empty() && admits(1) {
            if groups {
                self_loops.into_iter().map(loop_path).collect()
            } else {
                vec![loop_path(self_loops[0])]
            }
        } else if !spokes.is_empty() && admits(2) {
            if groups {
                spokes
                    .into_iter()
                    .map(|(eid, m)| spoke_path(eid, m))
                    .collect()
            } else {
                let (eid, m) = spokes[0];
                vec![spoke_path(eid, m)]
            }
        } else {
            Vec::new()
        };
        for p in paths {
            rows.push(ResultRow::with_paths(vec![p], mu.clone()));
        }
    }

    /// One source's BFS over the (label-, direction-filtered) adjacency,
    /// settling each node once and recording shortest-path predecessors.
    /// Emits one row per reached qualifying endpoint (all minimum-length
    /// paths when `groups`, otherwise a single path).
    #[allow(clippy::too_many_arguments)]
    fn bfs_from_source(
        &self,
        s: Id,
        edge_desc: Option<&Descriptor>,
        dir: BfsEdgeDir,
        reverse: bool,
        ub: Option<usize>,
        groups: bool,
        other_ids: &Option<HashSet<Id>>,
        drive_from_src: bool,
        src_end: &BfsEndpoint,
        tgt_end: &BfsEndpoint,
        rows: &mut Vec<ResultRow>,
        limit: usize,
    ) {
        let mut dist: HashMap<Id, u32> = HashMap::new();
        dist.insert(s, 0);
        let mut preds: HashMap<Id, Vec<(Id, Id)>> = HashMap::new();
        let mut frontier: Vec<Id> = vec![s];
        // For a finite "other" side, stop once every target is settled.
        let mut remaining: Option<HashSet<Id>> = other_ids.as_ref().map(|ids| {
            let mut r = ids.clone();
            r.remove(&s);
            r
        });

        let mut level = 0u32;
        while !frontier.is_empty() {
            if let Some(u) = ub {
                if level as usize >= u {
                    break;
                }
            }
            let nd = level + 1;
            let mut next: Vec<Id> = Vec::new();
            for &node in &frontier {
                for (eid, nbr) in self.bfs_neighbors(node, edge_desc, dir, reverse) {
                    match dist.get(&nbr) {
                        None => {
                            dist.insert(nbr, nd);
                            preds.entry(nbr).or_default().push((node, eid));
                            next.push(nbr);
                            if let Some(r) = remaining.as_mut() {
                                r.remove(&nbr);
                            }
                        }
                        // Another equal-length predecessor: kept only when
                        // enumerating all-shortest groups.
                        Some(&d) if groups && d == nd => {
                            preds.entry(nbr).or_default().push((node, eid));
                        }
                        _ => {}
                    }
                }
            }
            level += 1;
            frontier = next;
            if matches!(&remaining, Some(r) if r.is_empty()) {
                break;
            }
        }

        // Reached endpoints: every settled node (dist ≥ 1) that satisfies
        // the *other* side. `lb` ≤ 1 here, so any dist ≥ 1 clears it.
        let other = if drive_from_src { tgt_end } else { src_end };
        let mut targets: Vec<Id> = dist
            .keys()
            .copied()
            .filter(|&id| id != s && other.contains(id))
            .collect();
        targets.sort_unstable(); // deterministic row order across runs
        for t in targets {
            let paths = reconstruct_bfs_paths(s, t, &preds, dir, groups);
            for seq in paths {
                // `seq` is in driving-source→target order. When driving from
                // the target endpoint, flip it back to src→tgt.
                let oriented = if drive_from_src {
                    seq
                } else {
                    let mut v = seq;
                    v.reverse();
                    v
                };
                let (src_id, tgt_id) = if drive_from_src { (s, t) } else { (t, s) };
                let a = src_end.row_for(src_id);
                let b = tgt_end.row_for(tgt_id);
                if !a.assignment.can_unify(&b.assignment) {
                    continue;
                }
                rows.push(ResultRow::with_paths(
                    vec![Path(oriented)],
                    a.assignment.unify(&b.assignment),
                ));
                if limit > 0 && rows.len() >= limit {
                    return;
                }
            }
        }
    }

    /// Enumerate unbounded repetition under a finite restrictive mode.
    fn run_repetition_unbounded_mode(
        &self,
        p: &PathPattern,
        lb: usize,
        mode: PathMode,
        limit: usize,
        seeds: Option<&HashSet<Id>>,
    ) -> IntermediateResult {
        // `*` admits the length-0 match (a lone node), which trivially
        // satisfies every mode.
        let mut result: Vec<ResultRow> = if lb == 0 {
            let mut rows = self.run_repetition_pattern(p, 0).rows;
            if let Some(seeds) = seeds {
                rows.retain(|r| starts_in(r, seeds));
            }
            rows
        } else {
            Vec::new()
        };

        let grouped = self.run_path_pattern(p, 0).to_group();
        if grouped.rows.is_empty() {
            if limit > 0 && result.len() > limit {
                result.truncate(limit);
            }
            return IntermediateResult::new(result);
        }

        // Both loops below walk the whole materialised inner result, so
        // both read the clock. See the `EdgeRight` scan for why the check
        // has to live outside the worklist too.
        let mut grouped_by_first: HashMap<Id, Vec<usize>> = HashMap::new();
        for (i, r) in grouped.rows.iter().enumerate() {
            if self.budget.expired() {
                break;
            }
            if let Some(first) = r.path().first_node_id() {
                grouped_by_first.entry(first).or_default().push(i);
            }
        }

        // Worklist of (partial path, repetition count). Seeded with the
        // mode-satisfying single applications (level 1).
        let mut worklist: Vec<(ResultRow, usize)> = Vec::new();
        for r in &grouped.rows {
            if self.budget.expired() {
                break;
            }
            if seeds.is_some_and(|s| !starts_in(r, s)) {
                continue;
            }
            if path_satisfies_mode(r.path(), mode) {
                if lb <= 1 {
                    result.push(r.clone());
                }
                worklist.push((r.clone(), 1));
            }
        }

        while let Some((row, reps)) = worklist.pop() {
            // Cooperative cancellation. TRAIL / SIMPLE / ACYCLIC bound this
            // search by |E| or |V|, which is finite and can still be
            // astronomically large: `SIMPLE (:Fpl)-[:REEMPLAZA_A]->*(:Fpl)`
            // over 16.4 M edges enumerates simple paths, and there is no
            // useful bound on how long that takes. Without this check the
            // REPL's Ctrl-C raised its flag and *nothing read it* — the
            // session was unkillable short of killing the process, and
            // `.timeout` was equally powerless, because the budget is
            // cooperative and this loop did not cooperate. `expired()`
            // reads the clock once every 4096 calls, so the check is free
            // next to a `concat_group` per iteration.
            if self.budget.expired() {
                break;
            }
            if limit > 0 && result.len() >= limit {
                break;
            }
            let Some(last) = row.path().last_node_id() else {
                continue;
            };
            let Some(idxs) = grouped_by_first.get(&last) else {
                continue;
            };
            for &idx in idxs {
                let new_row = row.concat_group(&grouped.rows[idx]);
                // Pruning on the *whole* extended path is what guarantees
                // termination: a path that already repeats a node/edge is
                // dropped and never extended further.
                if path_satisfies_mode(new_row.path(), mode) {
                    let new_reps = reps + 1;
                    if new_reps >= lb {
                        result.push(new_row.clone());
                    }
                    worklist.push((new_row, new_reps));
                }
            }
        }

        if limit > 0 && result.len() > limit {
            result.truncate(limit);
        }
        IntermediateResult::new(result)
    }

    // --- Helpers ---

    /// From all required labels in a label type, find the one with the smallest
    /// indexed set. Returns None if no label has an index entry.
    fn smallest_label_set(
        &self,
        label: &LabelType,
        lookup: impl Fn(&str) -> Option<Vec<Id>>,
    ) -> Option<Vec<Id>> {
        let required = label.required_labels();
        if required.is_empty() {
            return None;
        }
        required
            .iter()
            .filter_map(|l| lookup(l))
            .min_by_key(|v| v.len())
    }

    fn filter_node(&self, id: Id, desc: Option<&Descriptor>) -> bool {
        match desc {
            None => true,
            Some(d) => {
                let raw_props = self.graph.node_props(id);
                let actual_label = self.graph.node_labels(id);
                let actual_props = Self::check_record(&raw_props);
                let actual = DescriptorType::new(actual_label.clone(), actual_props);
                if !DescriptorType::is_subtype(&actual, &d.dtype) {
                    return false;
                }
                check_value_preds(&d.value_preds, &raw_props)
            }
        }
    }

    fn filter_edge(&self, id: Id, desc: Option<&Descriptor>) -> bool {
        match desc {
            None => true,
            Some(d) => {
                let raw_props = self.graph.edge_props(id);
                let actual_label = self.graph.edge_labels(id);
                let actual_props = Self::check_record(&raw_props);
                let actual = DescriptorType::new(actual_label.clone(), actual_props);
                if !DescriptorType::is_subtype(&actual, &d.dtype) {
                    return false;
                }
                check_value_preds(&d.value_preds, &raw_props)
            }
        }
    }

    fn check_record(props: &Props) -> PropertyType {
        let mut m = std::collections::BTreeMap::new();
        for (k, v) in props {
            m.insert(k.clone(), Self::value_type(v));
        }
        PropertyType::Closed(m)
    }

    /// Inferred SimpleType of a runtime Value. Empty lists widen to `List(Star)`
    /// since the element type is unobservable.
    fn value_type(v: &Value) -> SimpleType {
        match v {
            Value::Null => SimpleType::Zero,
            Value::Int(_) => SimpleType::Z,
            Value::Float(_) => SimpleType::F,
            Value::Str(_) => SimpleType::S,
            Value::Bool(_) => SimpleType::B,
            Value::Date(_) => SimpleType::Date,
            Value::LocalDatetime(_) => SimpleType::LocalDatetime,
            Value::List(items) => {
                if items.is_empty() {
                    SimpleType::List(Box::new(SimpleType::Star))
                } else {
                    let mut acc = SimpleType::Zero;
                    for it in items {
                        acc = SimpleType::union(&acc, &Self::value_type(it));
                    }
                    SimpleType::List(Box::new(acc))
                }
            }
            Value::Record(fields) => {
                let mut m = std::collections::BTreeMap::new();
                for (k, v) in fields {
                    m.insert(k.clone(), Self::value_type(v));
                }
                SimpleType::Record(m)
            }
            Value::Node(_) => SimpleType::Node,
            Value::Edge(_) => SimpleType::Edge,
            Value::Path(_) => SimpleType::Path,
        }
    }

    /// Resolve a name against the list-comprehension scope stack, most
    /// recent binding first (so inner comprehensions shadow outer ones).
    fn comprehension_lookup(&self, name: &str) -> Option<Value> {
        self.comprehension_scope
            .borrow()
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    }

    /// Resolve a name against the correlated-subquery scope stack
    /// (innermost last). Used as a fallback when the local `Assignment`
    /// does not bind a variable referenced inside a parameter-correlated
    /// subquery body.
    fn correlation_lookup(&self, name: &str) -> Option<PathValue> {
        self.correlation_scope
            .borrow()
            .iter()
            .rev()
            .find_map(|a| a.get(name).cloned())
    }

    /// Property/edge attribute read on a `PathValue` (the shared body of
    /// `AttrLookup` over a binding-table or correlated binding).
    fn attr_of_pathvalue(&self, pv: &PathValue, var: &str, attr: &str) -> ExprResult {
        // ISO §22.7, evaluation of an expression on a group variable: a
        // variable declared inside a quantified path primary and referenced
        // from outside it has *group* degree of reference, and the expression
        // evaluates element-wise into a LIST. `x.p` over a group of two edges
        // is `[1, 2]`, not an error. Nested quantifiers nest the groups, and
        // the recursion nests the lists to match — the shape the typechecker
        // already predicts via `VariableType::Group(t).get_attribute(a)`.
        // Element-wise evaluation cannot fail as a whole: a per-element
        // `Failure` becomes a null cell, keeping the list's length equal to
        // the group's (issue #90; before this, the whole read was a `Failure`
        // that `WHERE` silently dropped and aggregates silently null-eliminated).
        if let PathValue::Group(items) = pv {
            let elems = items
                .iter()
                .map(|item| match self.attr_of_pathvalue(item, var, attr) {
                    ExprResult::Success(v) => v,
                    ExprResult::Failure(_) => Value::Null,
                })
                .collect();
            return ExprResult::Success(Value::List(elems));
        }
        let id = match pv.id() {
            Some(id) => id,
            None => return ExprResult::Failure(format!("variable '{var}' has no id")),
        };
        let props = if pv.is_node() {
            self.graph.node_props(id)
        } else {
            self.graph.edge_props(id)
        };
        match props.get(attr) {
            Some(v) => ExprResult::Success(v.clone()),
            // FPPC rule (Ra): reading an absent property on a bound element is
            // `ok null`, not a stuck/error state. Missing key -> null so 3VL in
            // the connectives/comparisons sees a value, not a Failure (which is
            // reserved for genuine errors that must empty the path).
            None => ExprResult::Success(Value::Null),
        }
    }

    /// Attribute access on a comprehension element `Value`: graph element
    /// props for Node/Edge references, field access for a record. A missing
    /// attribute is null (3VL), consistent with `AttrLookup` on `mu`.
    fn attr_of_value(&self, v: &Value, attr: &str) -> ExprResult {
        match v {
            Value::Node(id) => match self.graph.node_props(*id).get(attr) {
                Some(v) => ExprResult::Success(v.clone()),
                None => ExprResult::Success(Value::Null),
            },
            Value::Edge(id) => match self.graph.edge_props(*id).get(attr) {
                Some(v) => ExprResult::Success(v.clone()),
                None => ExprResult::Success(Value::Null),
            },
            Value::Record(m) => match m.get(attr) {
                Some(v) => ExprResult::Success(v.clone()),
                None => ExprResult::Success(Value::Null),
            },
            other => ExprResult::Failure(format!(
                "attribute '{attr}' access on non-element value: {other}"
            )),
        }
    }

    /// Evaluate an `Expr` against a binding row. Public so the DML
    /// runtime (`runtime::dm`) can resolve `INSERT (b {who: a.name})`-
    /// style expressions in MVP-1.
    pub fn run_expr(&self, mu: &Assignment, expr: &Expr) -> ExprResult {
        match expr {
            Expr::Const(v) => ExprResult::Success(v.clone()),

            // ISO §20.12 + §4.4.4: a `<binding variable reference>`
            // resolves to a reference value (Node/Edge by id), or to
            // null when the variable is bound to `PathValue::Nothing`
            // (an OPTIONAL match that did not fire). Failure is
            // reserved for repetition-grouping and unbound names.
            Expr::Var(name) => {
                if let Some(v) = self.comprehension_lookup(name) {
                    return ExprResult::Success(v);
                }
                // A clause-bound scalar (the distance of `NEAREST ... AS
                // d`) is not in the binding table proper.
                if let Some(v) = mu.get_scalar(name) {
                    return ExprResult::Success(v.clone());
                }
                match mu.get(name) {
                    Some(pv) => ExprResult::Success(path_value_to_value(pv)),
                    None => match self.correlation_lookup(name) {
                        Some(pv) => ExprResult::Success(path_value_to_value(&pv)),
                        None => ExprResult::Failure(format!("variable '{name}' not bound")),
                    },
                }
            }

            Expr::AttrLookup { var, attr } => {
                // A comprehension-bound element resolves its attributes from
                // the element `Value` directly (the pattern `Assignment`
                // cannot hold a scalar/element Value).
                if let Some(v) = self.comprehension_lookup(var) {
                    return self.attr_of_value(&v, attr);
                }
                match mu.get(var) {
                    Some(pv) => self.attr_of_pathvalue(pv, var, attr),
                    None => match self.correlation_lookup(var) {
                        Some(pv) => self.attr_of_pathvalue(&pv, var, attr),
                        None => ExprResult::Failure(format!("variable '{var}' not bound")),
                    },
                }
            }

            Expr::FieldAccess { base, field } => match self.run_expr(mu, base) {
                // Missing record key -> null. Records/nested field access are a
                // froGQL extension beyond FPPC's flat property model; this
                // follows ISO §20.11 <property reference> for an OPEN,
                // nullable-by-default site. (A closed type would reject the key
                // at prep time; a NOT NULL site would raise 22G12 — both are the
                // tracked closed-schema / material-type gaps.)
                ExprResult::Success(Value::Record(m)) => {
                    ExprResult::Success(m.get(field).cloned().unwrap_or(Value::Null))
                }
                // Field access on a null base -> null (ISO §20.11: reading
                // through a null source yields null when the destination is
                // nullable — froGQL's default; mirrors FPPC Ra's null-bound
                // variable case).
                ExprResult::Success(Value::Null) => ExprResult::Success(Value::Null),
                ExprResult::Success(other) => {
                    ExprResult::Failure(format!("field access on non-record value: {other}"))
                }
                e @ ExprResult::Failure(_) => e,
            },

            Expr::Binop { op, left, right } => match op {
                BinOp::Is => {
                    let l = self.run_expr(mu, left);
                    match (&l, right.as_ref()) {
                        (ExprResult::Success(val), Expr::Type(ty)) => {
                            ExprResult::Success(Value::Bool(Expr::value_is_type(val, ty)))
                        }
                        (ExprResult::Failure(_), _) => l,
                        _ => ExprResult::Failure("invalid 'is' operands".into()),
                    }
                }
                BinOp::As => {
                    let l = self.run_expr(mu, left);
                    match (&l, right.as_ref()) {
                        // null inhabits every type: `null AS T` is null,
                        // regardless of target. A *failed* cast of a non-null
                        // value stays a Failure (error) below — the runtime
                        // relaxation lets null reach the 3VL logic without
                        // turning genuine cast errors into null.
                        (ExprResult::Success(Value::Null), Expr::Type(_)) => {
                            ExprResult::Success(Value::Null)
                        }
                        (ExprResult::Success(val), Expr::Type(ty)) => {
                            if Expr::value_is_type(val, ty) {
                                ExprResult::Success(val.clone())
                            } else {
                                ExprResult::Failure(format!("cannot cast {val} to {ty}"))
                            }
                        }
                        (ExprResult::Failure(_), _) => l,
                        _ => ExprResult::Failure("invalid 'as' operands".into()),
                    }
                }
                _ => {
                    let l = self.run_expr(mu, left);
                    let r = self.run_expr(mu, right);
                    let (lv, rv) = match (&l, &r) {
                        (ExprResult::Success(lv), ExprResult::Success(rv)) => (lv, rv),
                        (ExprResult::Failure(_), _) => return l,
                        (_, ExprResult::Failure(_)) => return r,
                    };
                    // Temporal operands bypass the numeric-cast coercion
                    // below: the §22.14 comparisons and the §20.26 datetime
                    // arithmetic are typed directly in `eval_binop`.
                    if temporal_binop_applies(op, lv, rv) {
                        return Self::eval_binop(op, lv, rv);
                    }
                    // Delta-driven coercion, inlined with the same semantics as
                    // the old `AS`-wrapping without re-evaluating the operands.
                    // The 3VL relaxation is preserved: null inhabits every type,
                    // so a null operand flows through to `eval_binop`'s 3VL
                    // logic; only a non-null value that fails the cast is an
                    // error.
                    let (ty_l, _, _) = op.delta(&SimpleType::Star, &SimpleType::Star);
                    let coerce = |v: &Value| -> Result<Value, String> {
                        if v.is_null() || Expr::value_is_type(v, &ty_l) {
                            Ok(v.clone())
                        } else {
                            Err(format!("cannot cast {v} to {ty_l}"))
                        }
                    };
                    match (coerce(lv), coerce(rv)) {
                        (Ok(lc), Ok(rc)) => Self::eval_binop(op, &lc, &rc),
                        (Err(e), _) | (_, Err(e)) => ExprResult::Failure(e),
                    }
                }
            },

            Expr::Unop { op, operand } => {
                let (expected_ty, _) = op.delta();
                let cast = Expr::Binop {
                    op: BinOp::As,
                    left: operand.clone(),
                    right: Box::new(Expr::Type(expected_ty)),
                };
                let r = self.run_expr(mu, &cast);
                match &r {
                    ExprResult::Success(val) => match op {
                        UnOp::Neg => match val {
                            Value::Int(n) => ExprResult::Success(Value::Int(-n)),
                            Value::Float(x) => ExprResult::Success(Value::Float(-x)),
                            // 3VL: -null = null.
                            Value::Null => ExprResult::Success(Value::Null),
                            _ => ExprResult::Failure("neg requires int or float".into()),
                        },
                        UnOp::Not => match val {
                            Value::Bool(b) => ExprResult::Success(Value::Bool(!b)),
                            // 3VL: NOT null = null. NOT has no short-circuit; a
                            // bottom (error) operand still propagates as Failure
                            // via the arm below.
                            Value::Null => ExprResult::Success(Value::Null),
                            _ => ExprResult::Failure("not requires bool".into()),
                        },
                    },
                    ExprResult::Failure(_) => r,
                }
            }

            Expr::IsNull { operand, negated } => {
                let is_null = match self.run_expr(mu, operand) {
                    ExprResult::Success(Value::Null) => true,
                    ExprResult::Success(_) => false,
                    // Failure (missing attribute, unbound variable) is
                    // treated as null — the same convention as the rest
                    // of the engine.
                    ExprResult::Failure(_) => true,
                };
                ExprResult::Success(Value::Bool(if *negated { !is_null } else { is_null }))
            }

            Expr::Coalesce(args) => {
                // ISO §20.7 SR 1c-1d: first non-null wins. Failure is
                // treated as null (3VL).
                for a in args {
                    match self.run_expr(mu, a) {
                        ExprResult::Success(Value::Null) | ExprResult::Failure(_) => continue,
                        ExprResult::Success(v) => return ExprResult::Success(v),
                    }
                }
                ExprResult::Success(Value::Null)
            }

            Expr::Case {
                branches,
                else_expr,
            } => {
                for (cond, value) in branches {
                    match self.run_expr(mu, cond) {
                        ExprResult::Success(Value::Bool(true)) => return self.run_expr(mu, value),
                        ExprResult::Success(Value::Bool(false) | Value::Null)
                        | ExprResult::Failure(_) => continue,
                        ExprResult::Success(other) => {
                            return ExprResult::Failure(format!(
                                "CASE WHEN condition must be bool, got {other}"
                            ))
                        }
                    }
                }
                match else_expr {
                    Some(value) => self.run_expr(mu, value),
                    None => ExprResult::Success(Value::Null),
                }
            }

            Expr::ListComprehension {
                var,
                source,
                filter,
                body,
            } => {
                let items = match self.run_expr(mu, source) {
                    ExprResult::Success(Value::List(items)) => items,
                    // A null/failed/empty source yields an empty list (a
                    // null source per ISO is the empty collection here).
                    ExprResult::Success(Value::Null) | ExprResult::Failure(_) => {
                        return ExprResult::Success(Value::List(Vec::new()))
                    }
                    ExprResult::Success(other) => {
                        return ExprResult::Failure(format!(
                            "list comprehension source is not a list: {other}"
                        ))
                    }
                };
                let mut out = Vec::new();
                for item in items {
                    self.comprehension_scope
                        .borrow_mut()
                        .push((var.clone(), item));
                    let keep = match filter {
                        Some(f) => {
                            matches!(self.run_expr(mu, f), ExprResult::Success(Value::Bool(true)))
                        }
                        None => true,
                    };
                    let result = if keep {
                        Some(self.run_expr(mu, body))
                    } else {
                        None
                    };
                    self.comprehension_scope.borrow_mut().pop();
                    if let Some(r) = result {
                        match r {
                            // A failing element maps to Null (3VL), so the
                            // list length still mirrors the kept elements.
                            ExprResult::Success(v) => out.push(v),
                            ExprResult::Failure(_) => out.push(Value::Null),
                        }
                    }
                }
                ExprResult::Success(Value::List(out))
            }

            Expr::Type(_) => ExprResult::Failure("bare type in expression".into()),

            Expr::Call { name, args } => self.eval_call(mu, name, args),

            Expr::Record { fields } => {
                // Construct a record value; a field that fails evaluates to
                // Null (3VL), consistent with the rest of the engine.
                let mut m = std::collections::BTreeMap::new();
                for (k, e) in fields {
                    let v = match self.run_expr(mu, e) {
                        ExprResult::Success(v) => v,
                        ExprResult::Failure(_) => Value::Null,
                    };
                    m.insert(k.clone(), v);
                }
                ExprResult::Success(Value::Record(m))
            }

            Expr::ValueSubquery { body } => self.eval_value_subquery(mu, body),

            Expr::Exists { body } => self.eval_exists(mu, body, /*negated=*/ false),
            Expr::NotExists { body } => self.eval_exists(mu, body, /*negated=*/ true),

            // An aggregate has no meaning against a single binding; it is
            // reduced over a group in `run_aggregated`, which folds every
            // `Agg` node to a constant before calling `run_expr`. Reaching
            // here means an aggregate appeared outside an aggregated
            // projection (e.g. in a WHERE) — treat as null (3VL).
            Expr::Agg(agg) if self.agg_is_elementwise(agg) => {
                self.apply_aggregator_elementwise(agg, mu)
            }
            Expr::Agg(_) => {
                ExprResult::Failure("aggregate not valid outside a RETURN projection".into())
            }
        }
    }

    /// Built-in scalar function evaluation. `FLOOR` returns a float;
    /// `CAST(x AS INTEGER|FLOAT)` converts the value (distinct from the
    /// `AS` type-assertion operator, which only checks). A failing or
    /// non-numeric argument surfaces as `Failure` (Null under 3VL).
    fn eval_call(&self, mu: &Assignment, name: &str, args: &[Expr]) -> ExprResult {
        match name {
            // Scalar math (issue #97), with ISO's `FLOOR` alongside them
            // because they answer the same way and differ only in which
            // production the grammar reaches them through.
            //
            // Three rules, shared by all of them:
            //
            // - **Null in, null out.** A missing property reads as null,
            //   and `sqrt(null)` is not an error, it is unknown. (Both
            //   spellings end as a null cell in `RETURN` and a dropped row
            //   in `WHERE`, so this is a clarity fix, not a behaviour one.)
            // - **A non-numeric argument is a `Failure`**, which empties
            //   the path rather than aborting the query — the same
            //   convention `CAST` and the path functions follow.
            // - **Float out, except where an integer answer is exact.**
            //   `ABS` and `SIGN` of an integer are integers; `FLOOR`,
            //   `CEIL` and `ROUND` return floats, which is what ISO says
            //   of `FLOOR` and what keeps the three of them consistent
            //   with each other. Wrap in `CAST(... AS INTEGER)` for an int.
            "FLOOR" | "CEIL" | "ROUND" | "SQRT" | "ABS" | "SIGN" | "SIN" | "COS" | "TAN"
            | "EXP" | "LN" | "RADIANS" | "DEGREES" => {
                let v = match self.run_expr(mu, &args[0]) {
                    ExprResult::Success(v) => v,
                    e @ ExprResult::Failure(_) => return e,
                };
                if matches!(v, Value::Null) {
                    return ExprResult::Success(Value::Null);
                }
                // `ABS` and `SIGN` keep an integer argument integral;
                // every other function is float-valued whatever came in.
                if let Value::Int(n) = v {
                    match name {
                        "ABS" => return ExprResult::Success(Value::Int(n.abs())),
                        "SIGN" => return ExprResult::Success(Value::Int(n.signum())),
                        _ => {}
                    }
                }
                let x = match numeric_arg(&v) {
                    Some(x) => x,
                    None => {
                        return ExprResult::Failure(format!("{name} requires a numeric argument"))
                    }
                };
                let out = match name {
                    "FLOOR" => x.floor(),
                    "CEIL" => x.ceil(),
                    // Away from zero at .5, the spelling every SQL engine
                    // and `f64::round` agree on.
                    "ROUND" => x.round(),
                    "SQRT" => x.sqrt(),
                    "ABS" => x.abs(),
                    "SIGN" => {
                        // `f64::signum` reports 1.0 for +0.0 and -1.0 for
                        // -0.0, which is not what a sign function means.
                        if x == 0.0 {
                            0.0
                        } else {
                            x.signum()
                        }
                    }
                    "SIN" => x.sin(),
                    "COS" => x.cos(),
                    "TAN" => x.tan(),
                    "EXP" => x.exp(),
                    "LN" => x.ln(),
                    "RADIANS" => x.to_radians(),
                    "DEGREES" => x.to_degrees(),
                    _ => unreachable!("guarded by the outer match arm"),
                };
                // `sqrt(-1)` and `ln(0)` are NaN and -inf. Neither is a
                // value this engine can store or compare, so they become
                // null — the same answer 3VL gives a division by zero.
                if out.is_finite() {
                    ExprResult::Success(Value::Float(out))
                } else {
                    ExprResult::Success(Value::Null)
                }
            }
            // Two-argument math. `POW(x, y)`; `LOG(base, x)`, base first,
            // the SQL order.
            "POW" | "LOG" => {
                let a = match self.run_expr(mu, &args[0]) {
                    ExprResult::Success(v) => v,
                    e @ ExprResult::Failure(_) => return e,
                };
                let b = match self.run_expr(mu, &args[1]) {
                    ExprResult::Success(v) => v,
                    e @ ExprResult::Failure(_) => return e,
                };
                if matches!(a, Value::Null) || matches!(b, Value::Null) {
                    return ExprResult::Success(Value::Null);
                }
                let (x, y) = match (numeric_arg(&a), numeric_arg(&b)) {
                    (Some(x), Some(y)) => (x, y),
                    _ => return ExprResult::Failure(format!("{name} requires numeric arguments")),
                };
                let out = match name {
                    "POW" => x.powf(y),
                    "LOG" => y.log(x),
                    _ => unreachable!("guarded by the outer match arm"),
                };
                if out.is_finite() {
                    ExprResult::Success(Value::Float(out))
                } else {
                    ExprResult::Success(Value::Null)
                }
            }
            "CAST" => {
                let v = match self.run_expr(mu, &args[0]) {
                    ExprResult::Success(v) => v,
                    e @ ExprResult::Failure(_) => return e,
                };
                let target = match args.get(1) {
                    Some(Expr::Type(t)) => t,
                    _ => return ExprResult::Failure("CAST missing target type".into()),
                };
                cast_value_to_type(&v, target)
            }
            // ISO §20.16 path functions (plus the non-standard NODES/EDGES
            // translation helpers). All take one PATH argument; a
            // non-path argument fails (→ Null under 3VL).
            "ELEMENTS" | "NODES" | "EDGES" | "PATH_LENGTH" | "CARDINALITY" => {
                let v = match self.run_expr(mu, &args[0]) {
                    ExprResult::Success(v) => v,
                    e @ ExprResult::Failure(_) => return e,
                };
                let items = match &v {
                    Value::Path(items) => items,
                    Value::Null => return ExprResult::Success(Value::Null),
                    _ => return ExprResult::Failure(format!("{name} requires a PATH argument")),
                };
                match name {
                    // ELEMENTS: every node and edge in match order.
                    "ELEMENTS" => ExprResult::Success(Value::List(items.clone())),
                    // NODES / EDGES: the node-only / edge-only projections.
                    "NODES" => ExprResult::Success(Value::List(
                        items
                            .iter()
                            .filter(|x| matches!(x, Value::Node(_)))
                            .cloned()
                            .collect(),
                    )),
                    "EDGES" => ExprResult::Success(Value::List(
                        items
                            .iter()
                            .filter(|x| matches!(x, Value::Edge(_)))
                            .cloned()
                            .collect(),
                    )),
                    // PATH_LENGTH: number of edges (relationships).
                    "PATH_LENGTH" => ExprResult::Success(Value::Int(
                        items.iter().filter(|x| matches!(x, Value::Edge(_))).count() as i64,
                    )),
                    // CARDINALITY: total element count (nodes + edges).
                    "CARDINALITY" => ExprResult::Success(Value::Int(items.len() as i64)),
                    _ => unreachable!("guarded by the outer match arm"),
                }
            }
            // ISO §20.27 temporal constructors. `DATE()` /
            // `LOCAL_DATETIME()` with no argument are the CURRENT_DATE /
            // LOCAL_TIMESTAMP equivalents (SR 1-3); with one argument they
            // accept a <date/datetime string> or a field record. A
            // malformed string or record fails (→ Null under 3VL), the
            // same failure-as-null convention as CAST.
            "DATE" => match args.first() {
                None => ExprResult::Success(Value::Date(now_epoch_days())),
                Some(a) => match self.run_expr(mu, a) {
                    ExprResult::Success(Value::Str(s)) => match parse_date_str(&s) {
                        Some(d) => ExprResult::Success(Value::Date(d)),
                        None => ExprResult::Failure(format!("malformed date string '{s}'")),
                    },
                    ExprResult::Success(Value::Record(fields)) => match date_from_record(&fields) {
                        Some(d) => ExprResult::Success(Value::Date(d)),
                        None => ExprResult::Failure(
                            "DATE record needs integer year/month/day fields".into(),
                        ),
                    },
                    ExprResult::Success(Value::Null) => ExprResult::Success(Value::Null),
                    ExprResult::Success(_) => {
                        ExprResult::Failure("DATE expects a string or a field record".into())
                    }
                    e @ ExprResult::Failure(_) => e,
                },
            },
            "LOCAL_DATETIME" => match args.first() {
                None => ExprResult::Success(Value::LocalDatetime(now_epoch_millis())),
                Some(a) => match self.run_expr(mu, a) {
                    ExprResult::Success(Value::Str(s)) => match parse_datetime_str(&s) {
                        Some(ms) => ExprResult::Success(Value::LocalDatetime(ms)),
                        None => ExprResult::Failure(format!("malformed datetime string '{s}'")),
                    },
                    ExprResult::Success(Value::Record(fields)) => {
                        match datetime_from_record(&fields) {
                            Some(ms) => ExprResult::Success(Value::LocalDatetime(ms)),
                            None => ExprResult::Failure(
                                "LOCAL_DATETIME record needs integer year/month/day \
                                 (and optional hour/minute/second/millisecond) fields"
                                    .into(),
                            ),
                        }
                    }
                    ExprResult::Success(Value::Null) => ExprResult::Success(Value::Null),
                    ExprResult::Success(_) => ExprResult::Failure(
                        "LOCAL_DATETIME expects a string or a field record".into(),
                    ),
                    e @ ExprResult::Failure(_) => e,
                },
            },
            // Non-ISO: read a stored vector, so a query can say "nearest
            // to the embedding of this entity" rather than inlining
            // hundreds of floats. The node argument is a node reference
            // or its internal id; the attribute argument names the
            // sidecar. Returns a list of floats, the same shape a
            // literal query vector has.
            "VECTOR" => {
                let node = match self.run_expr(mu, &args[0]) {
                    ExprResult::Success(v) => v,
                    e @ ExprResult::Failure(_) => return e,
                };
                let attr = match self.run_expr(mu, &args[1]) {
                    ExprResult::Success(Value::Str(s)) => s,
                    ExprResult::Success(v) => {
                        return ExprResult::Failure(format!(
                            "VECTOR expects a string attribute name, got {v:?}"
                        ))
                    }
                    e @ ExprResult::Failure(_) => return e,
                };
                let id = match node {
                    Value::Node(id) => id,
                    Value::Int(n) if n >= 0 && n <= u32::MAX as i64 => n as u32,
                    other => {
                        return ExprResult::Failure(format!(
                            "VECTOR expects a node or a node id, got {other:?}"
                        ))
                    }
                };
                let set = match self.graph.vectors(&attr) {
                    Some(s) => s,
                    None => {
                        return ExprResult::Failure(format!(
                            "no vector attribute `{attr}` is loaded for this database"
                        ))
                    }
                };
                match set.row(id) {
                    Some(v) => ExprResult::Success(Value::List(
                        v.iter().map(|x| Value::Float(*x as f64)).collect(),
                    )),
                    // A node with no vector is a null, not an error: the
                    // attribute is legitimately partial.
                    None => ExprResult::Success(Value::Null),
                }
            }
            other => ExprResult::Failure(format!("unknown built-in function `{other}`")),
        }
    }

    /// Evaluate a `VALUE { ... }` value subquery for the outer row `mu`.
    /// The body runs once per Runtime (cached by heap ptr): its rows are
    /// grouped by the correlation key, each group is projected through the
    /// body's single RETURN item, sorted by the body's ORDER BY, and the
    /// first row's value (LIMIT 1) is kept. Per outer row the result is a
    /// single hash probe; an absent correlation key yields Null.
    fn eval_value_subquery(&self, mu: &Assignment, body: &Query) -> ExprResult {
        let body_ptr = body as *const Query as usize;

        // Parameter correlation: outer vars referenced in the body but not
        // bound by its pattern. When present (and no shared pattern-variable
        // correlation to fold via the cache), evaluate per outer row with
        // those parameters bound as an ambient correlated scope.
        let outer_keys = mu.keys();
        let shared_empty = query_freevars(body).iter().all(|v| !outer_keys.contains(v));
        let params = param_correlation(body, &outer_keys);
        if !params.is_empty() && shared_empty {
            return self.eval_value_subquery_param_correlated(mu, body, &params);
        }

        // Correlation = body free vars also bound in the outer row.
        let body_vars = query_freevars(body);
        let mut keys: Vec<String> = body_vars
            .iter()
            .filter(|v| outer_keys.contains(*v))
            .cloned()
            .collect();
        keys.sort();

        // Probe key for this outer row.
        let mut probe: Vec<PathValue> = Vec::with_capacity(keys.len());
        for v in &keys {
            match mu.get(v) {
                Some(pv) => probe.push(pv.clone()),
                // Correlation var unbound in this outer row → no match.
                None => return ExprResult::Success(Value::Null),
            }
        }

        // Fast path: cache already exists for this body.
        {
            let cache = self.value_subquery_cache.borrow();
            if let Some(entry) = cache.get(&body_ptr) {
                if let Some(v) = entry.map.get(&probe) {
                    return ExprResult::Success(v.clone());
                }
                if entry.covers(&keys, &probe) {
                    // Materialised over this tuple: a miss is an empty bucket.
                    return ExprResult::Success(entry.empty.clone());
                }
                // Not computed yet (pinned mode, or outside a restricted
                // materialisation) → compute below.
            }
        }

        let cache_absent = !self.value_subquery_cache.borrow().contains_key(&body_ptr);

        // Pinned per-key probe: run the body restricted to this outer row's
        // correlation node ids instead of materialising it over the whole
        // graph. `None` ⇒ not pinnable here (a correlation value is not a
        // Node, the body groups/aggregates, or is non-decomposable); fall
        // back to the global materialisation, which is always correct.
        if cache_absent
            || matches!(
                self.value_subquery_cache.borrow().get(&body_ptr),
                Some(ValueSubqueryCache { pinned: true, .. })
            )
        {
            if let Some(value) = self.value_subquery_pinned(mu, body, &keys, &params) {
                let mut cache = self.value_subquery_cache.borrow_mut();
                match cache.get_mut(&body_ptr) {
                    Some(entry) if entry.pinned => {
                        entry.map.insert(probe.clone(), value.clone());
                    }
                    _ => {
                        let mut map = HashMap::new();
                        map.insert(probe.clone(), value.clone());
                        cache.insert(
                            body_ptr,
                            ValueSubqueryCache {
                                map,
                                pinned: true,
                                empty: Value::Null,
                                coverage: None,
                            },
                        );
                    }
                }
                return ExprResult::Success(value);
            }
            // Not pinnable for this row — fall through to materialise-once.
        }

        // Fallback: materialise the body once, bucket rows by correlation
        // tuple, project + ORDER BY + LIMIT 1 per bucket. Restricted to the
        // correlation values the projection will probe when it can be.
        let coverage = self.value_body_pins(body, &keys);
        let ir = match &coverage {
            Some(pins) => {
                let prev = self.candidate_pins.borrow().clone();
                let mut merged = prev.clone();
                merged.extend(pins.iter().map(|(k, v)| (k.clone(), v.clone())));
                *self.candidate_pins.borrow_mut() = merged;
                let ir = self.run_match_chain(body, /*limit=*/ 0);
                *self.candidate_pins.borrow_mut() = prev;
                ir
            }
            None => self.run_match_chain(body, /*limit=*/ 0),
        };
        let mut groups: HashMap<Vec<PathValue>, Vec<ResultRow>> = HashMap::new();
        for row in ir.rows {
            let mut key: Vec<PathValue> = Vec::with_capacity(keys.len());
            let mut complete = true;
            for v in &keys {
                match row.assignment.get(v) {
                    Some(pv) => key.push(pv.clone()),
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            if complete {
                groups.entry(key).or_default().push(row);
            }
        }

        let mut map: HashMap<Vec<PathValue>, Value> = HashMap::with_capacity(groups.len());
        for (key, rows) in groups {
            map.insert(key, self.project_value_body(body, &rows));
        }
        let empty = self.project_value_body(body, &[]);

        let result = map.get(&probe).cloned().unwrap_or_else(|| empty.clone());
        self.value_subquery_cache.borrow_mut().insert(
            body_ptr,
            ValueSubqueryCache {
                map,
                pinned: coverage.is_some(),
                empty,
                coverage,
            },
        );
        ExprResult::Success(result)
    }

    /// The single value a `VALUE { ... }` body yields over `rows`: its one
    /// RETURN item, grouped and aggregated when the body aggregates or has
    /// a GROUP BY, then ORDER BY + LIMIT 1.
    ///
    /// Every regime goes through here. The materialised one used to
    /// project row by row whatever the body said, so an aggregate was
    /// evaluated against a single row with no group to reduce over and
    /// came back `Null`: `VALUE { MATCH (x) RETURN COLLECT_LIST(x.k) }`
    /// was silently null, while the parameter-correlated regime answered
    /// the same body correctly.
    fn project_value_body(&self, body: &Query, rows: &[ResultRow]) -> Value {
        self.project_ordered_value_rows(body, rows)
            .first()
            .and_then(|cols| cols.first())
            .cloned()
            .unwrap_or(Value::Null)
    }

    /// A `VALUE` body's RETURN over `rows`, in its ORDER BY order.
    ///
    /// Makes the split `run_query` makes: a key the parser resolved to a
    /// RETURN column sorts the projected rows, and an expression key
    /// (`ORDER BY x.k`, the body returning `x.k` unaliased) sorts the
    /// binding rows before projecting. The body used to sort projected
    /// rows whatever the key was, so an expression key reached the
    /// `unreachable!` in `sort_projected_rows` and took the process down.
    fn project_ordered_value_rows(&self, body: &Query, rows: &[ResultRow]) -> Vec<Vec<Value>> {
        let items = body.returns.as_deref().unwrap_or(&[]);
        let needs_grouping = body.group_by.is_some() || items.iter().any(|it| it.is_aggregate());
        let specs = body.order_by.as_deref();
        let expr_keys =
            specs.is_some_and(|ss| ss.iter().all(|s| matches!(s.key, SortKey::Expr(_))));
        if let (Some(specs), true, false) = (specs, expr_keys, needs_grouping) {
            let mut sorted = rows.to_vec();
            self.sort_rows(&mut sorted, specs, /*limit=*/ 1);
            return self.run_row_by_row(items, &sorted, /*distinct=*/ false);
        }
        let mut projected = if needs_grouping {
            self.run_aggregated(items, body.group_by.as_deref(), rows)
        } else {
            self.run_row_by_row(items, rows, /*distinct=*/ false)
        };
        if let Some(specs) = specs {
            sort_projected_rows(
                &mut projected,
                specs,
                /*limit=*/ 1,
                self.cfg().order_by,
            );
        }
        projected
    }

    /// Probe a correlated `VALUE { ... }` subquery for one outer row by
    /// pinning the correlation variables to that row's node ids and running
    /// the body restricted, then projecting its single RETURN item with the
    /// body's ORDER BY + LIMIT 1 (arg-max). Returns `Some(value)` when the
    /// body is pinnable, `None` (→ global materialisation fallback) when a
    /// correlation value is not a `Node`, the body groups/aggregates or is
    /// OPTIONAL/`Selected`, there is a non-pinned parameter correlation, or
    /// the pattern is not LTJ-decomposable. Disable with
    /// `FROGQL_DISABLE_VALUE_SUBQUERY_PIN=1`.
    fn value_subquery_pinned(
        &self,
        mu: &Assignment,
        body: &Query,
        keys: &[String],
        params: &[String],
    ) -> Option<Value> {
        if !self.cfg().value_subquery_pin {
            return None;
        }
        // A parameter correlation (outer var referenced but not bound by the
        // body pattern) cannot be supplied through a pin; the materialise
        // path is the existing home for that shape. Grouping/aggregate
        // bodies take a different projection path (`run_aggregated`); keep
        // the pinned path to the plain arg-max shape it mirrors.
        if !params.is_empty() || body.group_by.is_some() {
            return None;
        }
        if body.has_any_optional() || body.has_any_selected() {
            return None;
        }
        let items = body.returns.as_deref().unwrap_or(&[]);
        if items.iter().any(|it| it.is_aggregate()) {
            return None;
        }
        let mut pins: Vec<(&str, u32)> = Vec::with_capacity(keys.len());
        for v in keys {
            match mu.get(v) {
                Some(PathValue::Node(id)) => pins.push((v.as_str(), *id)),
                _ => return None,
            }
        }
        let pattern = body.collapsed_pattern();
        // See `exists_body_pinned`: undirected-edge bodies are not soundly
        // pinnable, so defer them to the global materialisation.
        if pattern.has_undirected_edge() {
            return None;
        }
        let index = self.triple_index();
        let ir = self.pinned_run_multi(&pattern, &index, &pins, 0)?;
        Some(
            self.project_ordered_value_rows(body, &ir.rows)
                .first()
                .and_then(|cols| cols.first())
                .cloned()
                .unwrap_or(Value::Null),
        )
    }

    /// Per-outer-row evaluation of a parameter-correlated `VALUE { ... }`
    /// body: bind the correlated parameters as an ambient scope, run the
    /// body, project its single RETURN item (aggregating when the item is
    /// aggregate-bearing or a GROUP BY is present), apply ORDER BY + LIMIT 1,
    /// and keep the scalar. Not cached — depends on the outer row.
    fn eval_value_subquery_param_correlated(
        &self,
        mu: &Assignment,
        body: &Query,
        params: &[String],
    ) -> ExprResult {
        let mut amb = Assignment::new();
        for v in params {
            if let Some(pv) = mu.get(v) {
                amb.extend(v.clone(), pv.clone());
            }
        }
        self.correlation_scope.borrow_mut().push(amb);
        let ir = self.run_match_chain(body, /*limit=*/ 0);
        self.correlation_scope.borrow_mut().pop();

        ExprResult::Success(self.project_value_body(body, &ir.rows))
    }

    /// Runtime evaluation of `EXISTS L` and `NOT EXISTS L`. Uncorrelated
    /// bodies cache one bool; correlated bodies cache a semi/anti-join
    /// table keyed by the shared variables.
    fn eval_exists(&self, mu: &Assignment, body: &Query, negated: bool) -> ExprResult {
        let body_vars = query_freevars(body);
        let outer_keys = mu.keys();
        let mut correlation: Vec<String> = body_vars
            .iter()
            .filter(|v| outer_keys.contains(*v))
            .cloned()
            .collect();
        correlation.sort();

        let body_ptr = body as *const Query as usize;

        // Parameter correlation: outer variables the body references in its
        // WHERE/RETURN but does not bind in its own pattern. When present
        // (and there is no shared pattern-variable correlation to fold via
        // the cached semi-join), evaluate per outer row with those
        // parameters bound as an ambient correlated scope.
        let params = param_correlation(body, &outer_keys);
        if !params.is_empty() && correlation.is_empty() {
            return self.eval_exists_param_correlated(mu, body, &params, negated);
        }

        if correlation.is_empty() {
            return self.eval_exists_uncorrelated(body, body_ptr, negated);
        }
        self.eval_exists_correlated(mu, body, body_ptr, &correlation, negated)
    }

    /// Per-outer-row evaluation of a parameter-correlated EXISTS body: bind
    /// the correlated parameters as an ambient scope, run the body once
    /// (limit 1), and report non-emptiness. Not cached — the result depends
    /// on the outer row's parameter values.
    fn eval_exists_param_correlated(
        &self,
        mu: &Assignment,
        body: &Query,
        params: &[String],
        negated: bool,
    ) -> ExprResult {
        let mut amb = Assignment::new();
        for v in params {
            if let Some(pv) = mu.get(v) {
                amb.extend(v.clone(), pv.clone());
            }
        }
        self.correlation_scope.borrow_mut().push(amb);
        let ir = self.run_match_chain(body, 1);
        self.correlation_scope.borrow_mut().pop();
        let nonempty = !ir.rows.is_empty();
        let truth = if negated { !nonempty } else { nonempty };
        ExprResult::Success(Value::Bool(truth))
    }

    fn eval_exists_uncorrelated(&self, body: &Query, body_ptr: usize, negated: bool) -> ExprResult {
        if let Some(ExistsCache::Uncorrelated(b)) = self.exists_cache.borrow().get(&body_ptr) {
            let truth = if negated { !b } else { *b };
            return ExprResult::Success(Value::Bool(truth));
        }
        let ir = self.run_match_chain(body, /*limit=*/ 1);
        let nonempty = !ir.rows.is_empty();
        self.exists_cache
            .borrow_mut()
            .insert(body_ptr, ExistsCache::Uncorrelated(nonempty));
        let truth = if negated { !nonempty } else { nonempty };
        ExprResult::Success(Value::Bool(truth))
    }

    fn eval_exists_correlated(
        &self,
        mu: &Assignment,
        body: &Query,
        body_ptr: usize,
        correlation: &[String],
        negated: bool,
    ) -> ExprResult {
        // Build the probe key for this outer row up front.
        let mut probe_key: Vec<PathValue> = Vec::with_capacity(correlation.len());
        for v in correlation {
            match mu.get(v) {
                Some(pv) => probe_key.push(pv.clone()),
                None => {
                    // Should not happen — `correlation` was built from the
                    // intersection with `mu.keys()`. Treat as no match
                    // (drop EXISTS, satisfy NOT EXISTS).
                    return ExprResult::Success(Value::Bool(negated));
                }
            }
        }
        let verdict = |nonempty: bool| {
            ExprResult::Success(Value::Bool(if negated { !nonempty } else { nonempty }))
        };

        // Fast path: a strategy is already cached for this body.
        {
            let cache = self.exists_cache.borrow();
            match cache.get(&body_ptr) {
                Some(ExistsCache::Correlated { set, .. }) => {
                    return verdict(set.contains(&probe_key));
                }
                Some(ExistsCache::CorrelatedPinned { memo, .. }) => {
                    if let Some(&b) = memo.get(&probe_key) {
                        return verdict(b);
                    }
                    // Miss — compute below without holding the borrow.
                }
                _ => {}
            }
        }

        let pinned_active = matches!(
            self.exists_cache.borrow().get(&body_ptr),
            Some(ExistsCache::CorrelatedPinned { .. })
        );

        // Pinned semi-join: run the body restricted to this row's
        // correlation node ids instead of materialising it over the whole
        // graph. `None` ⇒ this row is not pinnable (a correlation var is
        // not a Node, or the body pattern is not LTJ-decomposable); fall
        // back to the global materialisation, which is always correct.
        if pinned_active || self.exists_cache.borrow().get(&body_ptr).is_none() {
            if let Some(nonempty) = self.exists_body_pinned(mu, body, correlation) {
                let mut cache = self.exists_cache.borrow_mut();
                match cache.get_mut(&body_ptr) {
                    Some(ExistsCache::CorrelatedPinned { memo, .. }) => {
                        memo.insert(probe_key.clone(), nonempty);
                    }
                    _ => {
                        let mut memo = HashMap::new();
                        memo.insert(probe_key.clone(), nonempty);
                        cache.insert(body_ptr, ExistsCache::CorrelatedPinned { memo });
                    }
                }
                return verdict(nonempty);
            }
            // Not pinnable for this row — fall through to materialise-once.
        }

        // Fallback: materialise the body once over the whole graph and
        // build the correlation-key set (the original semi-join path).
        let set = self.build_correlated_set(body, correlation);
        let nonempty = set.contains(&probe_key);
        self.exists_cache
            .borrow_mut()
            .insert(body_ptr, ExistsCache::Correlated { set });
        verdict(nonempty)
    }

    /// Probe a correlated EXISTS body for one outer row by pinning the
    /// correlation variables to that row's node ids and running the body's
    /// LTJ restricted. Returns `Some(non_empty)` when the body is pinnable
    /// (every correlation value is a `Node` and the pattern decomposes),
    /// `None` otherwise so the caller can fall back to the global
    /// materialisation. Disable with `FROGQL_DISABLE_EXISTS_PIN=1`.
    fn exists_body_pinned(
        &self,
        mu: &Assignment,
        body: &Query,
        correlation: &[String],
    ) -> Option<bool> {
        if !self.cfg().exists_pin {
            return None;
        }
        // Pinning collapses the body to a single pattern; an OPTIONAL or a
        // §16.6-selected body cannot be collapsed soundly.
        if body.has_any_optional() || body.has_any_selected() {
            return None;
        }
        let mut pins: Vec<(&str, u32)> = Vec::with_capacity(correlation.len());
        for v in correlation {
            match mu.get(v) {
                Some(PathValue::Node(id)) => pins.push((v.as_str(), *id)),
                // Edge / undirected / Group / Nothing: not pinnable.
                _ => return None,
            }
        }
        let pattern = body.collapsed_pattern();
        // Pinning both endpoints of an undirected edge does not constrain
        // the LTJ to that specific pair (false positives); leave those
        // bodies to the global materialisation.
        if pattern.has_undirected_edge() {
            return None;
        }
        let index = self.triple_index();
        let ir = self.pinned_run_multi(&pattern, &index, &pins, 0)?;
        Some(!ir.rows.is_empty())
    }

    /// Materialise a correlated EXISTS body over the whole graph and
    /// collect the set of correlation-key tuples its rows bind. The
    /// fallback build side of the semi-join when the body is not pinnable.
    fn build_correlated_set(
        &self,
        body: &Query,
        correlation: &[String],
    ) -> HashSet<Vec<PathValue>> {
        let ir = self.run_match_chain(body, /*limit=*/ 0);
        let mut set: HashSet<Vec<PathValue>> = HashSet::with_capacity(ir.rows.len());
        for row in &ir.rows {
            let mut key: Vec<PathValue> = Vec::with_capacity(correlation.len());
            let mut complete = true;
            for v in correlation {
                match row.assignment.get(v) {
                    Some(pv) => key.push(pv.clone()),
                    None => {
                        // Body row does not bind a correlation var (e.g. a
                        // left-joined OPTIONAL row); it cannot match any
                        // outer row on this key, so skip it.
                        complete = false;
                        break;
                    }
                }
            }
            if complete {
                set.insert(key);
            }
        }
        set
    }

    fn eval_binop(op: &BinOp, lv: &Value, rv: &Value) -> ExprResult {
        // Return (a, b, true) if both numeric; a/b as f64 if either operand is Float.
        // Returns None if either is non-numeric.
        /// Whether ISO §22.14 orders these two values against each
        /// other. Numbers compare across the int/float split, the rest
        /// only within their own kind; lists, records, nodes, edges and
        /// paths are equality-comparable and not ordered.
        ///
        /// Separate from `cmp_values`, which answers `false` for an
        /// undefined pair because it is a keep/drop verdict. Here the
        /// distinction matters: `false` would silently mean "not less
        /// than", and the honest answer is that the question is a type
        /// error.
        fn orderable_pair(lv: &Value, rv: &Value) -> bool {
            matches!(
                (lv, rv),
                (
                    Value::Int(_) | Value::Float(_),
                    Value::Int(_) | Value::Float(_)
                ) | (Value::Str(_), Value::Str(_))
                    | (Value::Bool(_), Value::Bool(_))
                    | (Value::Date(_), Value::Date(_))
                    | (Value::LocalDatetime(_), Value::LocalDatetime(_))
            )
        }
        fn as_num_pair(lv: &Value, rv: &Value) -> Option<(Value, Value)> {
            match (lv, rv) {
                (Value::Int(_), Value::Int(_)) => Some((lv.clone(), rv.clone())),
                (Value::Float(_), Value::Float(_)) => Some((lv.clone(), rv.clone())),
                (Value::Int(a), Value::Float(_)) => Some((Value::Float(*a as f64), rv.clone())),
                (Value::Float(_), Value::Int(b)) => Some((lv.clone(), Value::Float(*b as f64))),
                _ => None,
            }
        }
        match op {
            // Classic 3VL: arithmetic and comparison operators propagate null —
            // any null operand yields null (unknown). Errors do NOT reach here:
            // the operand-cast wrapper propagates a Failure before eval_binop,
            // so only genuine values (including null) arrive. Logical AND/OR are
            // handled below (null is absorbing-aware, not blanket-propagated).
            // This guard runs before the temporal arms below; temporal operands
            // are never null, so the two are mutually exclusive.
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Mod
            | BinOp::Gt
            | BinOp::Lt
            | BinOp::Ge
            | BinOp::Le
            | BinOp::Eq
            | BinOp::Ne
                if lv.is_null() || rv.is_null() =>
            {
                ExprResult::Success(Value::Null)
            }
            // §20.26 datetime arithmetic, MVP form: a LOCAL DATETIME plus /
            // minus an integer count of milliseconds (the form the
            // DURATION({...}) desugaring produces). DATE arithmetic and
            // typed durations are future work.
            BinOp::Add
                if matches!(
                    (lv, rv),
                    (Value::LocalDatetime(_), Value::Int(_))
                        | (Value::Int(_), Value::LocalDatetime(_))
                ) =>
            {
                let (ms, delta) = match (lv, rv) {
                    (Value::LocalDatetime(ms), Value::Int(n))
                    | (Value::Int(n), Value::LocalDatetime(ms)) => (*ms, *n),
                    _ => unreachable!("guarded above"),
                };
                ExprResult::Success(Value::LocalDatetime(ms.saturating_add(delta)))
            }
            BinOp::Sub if matches!((lv, rv), (Value::LocalDatetime(_), Value::Int(_))) => {
                match (lv, rv) {
                    (Value::LocalDatetime(ms), Value::Int(n)) => {
                        ExprResult::Success(Value::LocalDatetime(ms.saturating_sub(*n)))
                    }
                    _ => unreachable!("guarded above"),
                }
            }
            BinOp::Add => match as_num_pair(lv, rv) {
                Some((Value::Int(a), Value::Int(b))) => ExprResult::Success(Value::Int(a + b)),
                Some((Value::Float(a), Value::Float(b))) => {
                    ExprResult::Success(Value::Float(a + b))
                }
                _ => ExprResult::Failure("+ requires numeric operands".into()),
            },
            BinOp::Sub => match as_num_pair(lv, rv) {
                Some((Value::Int(a), Value::Int(b))) => ExprResult::Success(Value::Int(a - b)),
                Some((Value::Float(a), Value::Float(b))) => {
                    ExprResult::Success(Value::Float(a - b))
                }
                _ => ExprResult::Failure("- requires numeric operands".into()),
            },
            BinOp::Mul => match as_num_pair(lv, rv) {
                Some((Value::Int(a), Value::Int(b))) => ExprResult::Success(Value::Int(a * b)),
                Some((Value::Float(a), Value::Float(b))) => {
                    ExprResult::Success(Value::Float(a * b))
                }
                _ => ExprResult::Failure("* requires numeric operands".into()),
            },
            // ISO <solidus>. Int/Int truncates; mixed/Float widen to f64.
            // Division by zero yields Failure, surfaced as Null under 3VL.
            BinOp::Div => match as_num_pair(lv, rv) {
                Some((Value::Int(_), Value::Int(0))) => {
                    ExprResult::Failure("division by zero".into())
                }
                Some((Value::Int(a), Value::Int(b))) => ExprResult::Success(Value::Int(a / b)),
                Some((Value::Float(a), Value::Float(b))) => {
                    ExprResult::Success(Value::Float(a / b))
                }
                _ => ExprResult::Failure("/ requires numeric operands".into()),
            },
            BinOp::Mod => match (lv, rv) {
                (Value::Int(_), Value::Int(0)) => {
                    ExprResult::Failure("MOD divisor must not be zero".into())
                }
                (Value::Int(a), Value::Int(b)) => match a.checked_rem(*b) {
                    Some(r) => ExprResult::Success(Value::Int(r)),
                    None => ExprResult::Failure("MOD result out of range".into()),
                },
                _ => ExprResult::Failure("MOD requires integer operands".into()),
            },
            // ISO §22.14 ordering. Numbers (widening across the int/float
            // split), strings, booleans and same-type temporal values are
            // all totally ordered; lists, records and reference values are
            // equality-comparable only.
            //
            // Delegated to `cmp_values` so this path and the pushed-down
            // one cannot drift. They had: `cmp_values` ordered strings and
            // booleans, this arm rejected them, so whether `a.name <
            // b.name` matched depended on whether the optimizer could push
            // the predicate into the index — and in the residual case it
            // answered zero rows with no error the user could see.
            BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le => {
                if !orderable_pair(lv, rv) {
                    return ExprResult::Failure(format!(
                        "{op:?} is not defined between these operands"
                    ));
                }
                ExprResult::Success(Value::Bool(cmp_values(lv, *op, rv)))
            }
            // Eq/Ne recurse into composite values under 3VL: a null *inside*
            // a list or record makes that position unknown, so
            // `[1, null] = [1, null]` is null, not true (see `eq_verdict`).
            // The top-level null cases were already handled by the 3VL guard
            // above.
            //
            // This is the *top level*, so a mismatch is a type error rather
            // than `false`: `1 = 'a'` has no common domain. The error does not
            // abort the query — it reduces to `Failure` and propagates, which
            // drops the row in `WHERE` and gives a null cell in `RETURN`.
            // Inside a list the same pair is `false`, because down there no
            // domain check exists to report the mismatch against.
            BinOp::Eq | BinOp::Ne => match eq_verdict(lv, rv) {
                EqVerdict::Definite(b) => {
                    let b = if matches!(op, BinOp::Ne) { !b } else { b };
                    ExprResult::Success(Value::Bool(b))
                }
                EqVerdict::Unknown => ExprResult::Success(Value::Null),
                EqVerdict::Mismatch => {
                    ExprResult::Failure(format!("{op} is not defined between {lv} and {rv}"))
                }
            },
            // 3VL membership: `null IN xs` -> null; found -> true; not found but
            // the list carries a null -> null (unknown); else false. NB: `IN` as
            // a membership predicate is a froGQL extension — neither ISO GQL nor
            // FPPC has it; this matches the SQL `x=a OR x=b OR …` expansion. See
            // docs/internals/iso-gql-gaps.md §3.4.
            BinOp::In => match rv {
                Value::List(items) => {
                    // OR-fold of `lv = item` under 3VL: a definite hit wins,
                    // otherwise any unknown comparison (a null item, or an item
                    // whose composite contents disagree only at a null) makes
                    // the membership unknown.
                    // A definite hit is absorbing (this is an OR-fold), so
                    // it wins over a later unknown or mismatch. Otherwise a
                    // mismatch is a type error, for the same reason it is one
                    // under a bare `=`: `1 IN ['a']` compares across domains.
                    let mut unknown = false;
                    let mut mismatch: Option<&Value> = None;
                    let mut found = false;
                    for item in items {
                        match eq_verdict(lv, item) {
                            EqVerdict::Definite(true) => {
                                found = true;
                                break;
                            }
                            EqVerdict::Definite(false) => {}
                            EqVerdict::Unknown => unknown = true,
                            EqVerdict::Mismatch => mismatch = Some(item),
                        }
                    }
                    if found {
                        ExprResult::Success(Value::Bool(true))
                    } else if let Some(item) = mismatch {
                        ExprResult::Failure(format!("IN is not defined between {lv} and {item}"))
                    } else if unknown {
                        ExprResult::Success(Value::Null)
                    } else {
                        ExprResult::Success(Value::Bool(false))
                    }
                }
                Value::Null => ExprResult::Success(Value::Null),
                _ => ExprResult::Failure("'in' requires a list on the right".into()),
            },
            // Classic 3VL for the short-circuit connectives. `false` is
            // absorbing for AND, `true` for OR (so `false AND null = false`,
            // `true OR null = true`); otherwise a null operand yields null.
            // A non-bool, non-null operand is an error (a Failure never reaches
            // here — the wrapper empties the path first).
            BinOp::And => match (lv, rv) {
                (Value::Bool(false), _) | (_, Value::Bool(false)) => {
                    ExprResult::Success(Value::Bool(false))
                }
                (Value::Bool(true), Value::Bool(true)) => ExprResult::Success(Value::Bool(true)),
                (Value::Bool(true) | Value::Null, Value::Bool(true) | Value::Null) => {
                    ExprResult::Success(Value::Null)
                }
                _ => ExprResult::Failure("and requires bools".into()),
            },
            BinOp::Or => match (lv, rv) {
                (Value::Bool(true), _) | (_, Value::Bool(true)) => {
                    ExprResult::Success(Value::Bool(true))
                }
                (Value::Bool(false), Value::Bool(false)) => ExprResult::Success(Value::Bool(false)),
                (Value::Bool(false) | Value::Null, Value::Bool(false) | Value::Null) => {
                    ExprResult::Success(Value::Null)
                }
                _ => ExprResult::Failure("or requires bools".into()),
            },
            _ => ExprResult::Failure(format!("unexpected op {op} in eval_binop")),
        }
    }
}

/// Natural join of two intermediate result sets on shared assignment keys
/// Collect every variable name introduced anywhere inside the query
/// body (across all match clauses). Used by the existential evaluator
/// to decide whether a body is correlated with the surrounding scope:
/// the intersection with the outer `Assignment` keys gives the
/// correlation set.
fn query_freevars(q: &Query) -> HashSet<String> {
    let mut acc = HashSet::new();
    for m in &q.matches {
        acc.extend(m.pattern().freevars());
    }
    acc
}

/// Variables *referenced* (not declared) anywhere in a query's
/// expressions: the predicates of `Filter` patterns plus RETURN / GROUP BY
/// / ORDER BY exprs. `Expr::referenced_vars` does not descend into nested
/// subqueries (those handle their own correlation), so a returned name is
/// either bound locally or correlated from an enclosing scope.
fn walk_pattern_expr_vars(p: &PathPattern, acc: &mut std::collections::BTreeSet<String>) {
    match p {
        PathPattern::Filter(inner, expr) => {
            expr.referenced_vars(acc);
            walk_pattern_expr_vars(inner, acc);
        }
        PathPattern::Concat(a, b) | PathPattern::Union(a, b) | PathPattern::Join(a, b) => {
            walk_pattern_expr_vars(a, acc);
            walk_pattern_expr_vars(b, acc);
        }
        PathPattern::Repeat { pattern, .. }
        | PathPattern::Questioned(pattern)
        | PathPattern::Selected { pattern, .. }
        | PathPattern::Named { pattern, .. } => walk_pattern_expr_vars(pattern, acc),
        _ => {}
    }
}

/// Whether any predicate inside `p` contains a subquery. Such a pattern is
/// kept off the per-outer-row correlation path: the EXISTS / VALUE caches
/// are keyed by the body's address and the correlation tuple drawn from the
/// local assignment, neither of which distinguishes one ambient outer row
/// from the next.
fn pattern_filters_contain_subquery(p: &PathPattern) -> bool {
    match p {
        PathPattern::Filter(inner, expr) => {
            expr.contains_subquery() || pattern_filters_contain_subquery(inner)
        }
        PathPattern::Concat(a, b) | PathPattern::Union(a, b) | PathPattern::Join(a, b) => {
            pattern_filters_contain_subquery(a) || pattern_filters_contain_subquery(b)
        }
        PathPattern::Repeat { pattern, .. }
        | PathPattern::Questioned(pattern)
        | PathPattern::Selected { pattern, .. }
        | PathPattern::Named { pattern, .. } => pattern_filters_contain_subquery(pattern),
        _ => false,
    }
}

fn query_referenced_expr_vars(q: &Query) -> HashSet<String> {
    let walk_pattern = walk_pattern_expr_vars;
    let mut acc = std::collections::BTreeSet::new();
    for m in &q.matches {
        walk_pattern(m.pattern(), &mut acc);
    }
    if let Some(items) = &q.returns {
        for it in items {
            let ReturnItem::Expr { expr, .. } = it;
            expr.referenced_vars(&mut acc);
        }
    }
    if let Some(gb) = &q.group_by {
        for e in gb {
            e.referenced_vars(&mut acc);
        }
    }
    if let Some(ob) = &q.order_by {
        for spec in ob {
            if let crate::syntax::query::SortKey::Expr(e) = &spec.key {
                e.referenced_vars(&mut acc);
            }
        }
    }
    acc.into_iter().collect()
}

/// Outer variables a subquery body references in its expressions but does
/// *not* bind in its own pattern — true correlated parameters. The runtime
/// must make these available (as an ambient binding) while the body runs.
fn param_correlation(body: &Query, outer_keys: &HashSet<String>) -> Vec<String> {
    let declared = query_freevars(body);
    let mut params: Vec<String> = query_referenced_expr_vars(body)
        .into_iter()
        .filter(|v| !declared.contains(v) && outer_keys.contains(v))
        .collect();
    params.sort();
    params
}

/// (variables that appear on both sides). When no key is shared, the result
/// is the cross-product. Used by the per-match evaluator only when at least
/// one match is OPTIONAL — all-Simple queries still go through the LTJ /
/// hash-join path inside `run_path_pattern`.
fn natural_join(
    left: &IntermediateResult,
    right: &IntermediateResult,
    limit: usize,
) -> IntermediateResult {
    let shared: Vec<String> = {
        let lk: HashSet<String> = left
            .rows
            .first()
            .map(|r| r.assignment.keys())
            .unwrap_or_default();
        let rk: HashSet<String> = right
            .rows
            .first()
            .map(|r| r.assignment.keys())
            .unwrap_or_default();
        lk.intersection(&rk).cloned().collect()
    };

    let join_var = shared.first();
    let mut rows = Vec::new();

    if let Some(jv) = join_var {
        let mut by_val: HashMap<&PathValue, Vec<usize>> = HashMap::new();
        for (i, r) in right.rows.iter().enumerate() {
            if let Some(pv) = r.assignment.get(jv) {
                by_val.entry(pv).or_default().push(i);
            }
        }
        'outer: for r1 in &left.rows {
            let Some(pv) = r1.assignment.get(jv) else {
                continue;
            };
            let Some(idxs) = by_val.get(pv) else {
                continue;
            };
            for &idx in idxs {
                let r2 = &right.rows[idx];
                if r1.assignment.can_unify(&r2.assignment) {
                    rows.push(ResultRow::join(r1, r2, r1.assignment.unify(&r2.assignment)));
                    if limit > 0 && rows.len() >= limit {
                        break 'outer;
                    }
                }
            }
        }
    } else {
        'outer2: for r1 in &left.rows {
            for r2 in &right.rows {
                rows.push(ResultRow::join(r1, r2, r1.assignment.unify(&r2.assignment)));
                if limit > 0 && rows.len() >= limit {
                    break 'outer2;
                }
            }
        }
    }
    IntermediateResult::new(rows)
}

/// Left outer join — runtime counterpart of `TypeEnvironment::outer_join`.
///
/// For each row in `left`, find unifying rows in `right` (same predicate as
/// natural join). If at least one matches, emit all unified rows (success
/// branch). If none match, emit the left row alone with every variable in
/// `new_vars \ bound_vars` set to `PathValue::Nothing` (unsuccess branch).
/// `Nothing` flows into projection as `Value::Null` because `pv.id()`
/// returns `None`, which `AttrLookup` turns into `Failure`, which
/// `eval_expr_item` maps to `Value::Null`.
fn left_outer_join(
    left: &IntermediateResult,
    right: &IntermediateResult,
    bound_vars: &HashSet<String>,
    new_vars: &HashSet<String>,
) -> IntermediateResult {
    let pad_vars: Vec<String> = new_vars.difference(bound_vars).cloned().collect();
    let mut rows = Vec::new();

    for r1 in &left.rows {
        let mut matched_any = false;
        for r2 in &right.rows {
            if r1.assignment.can_unify(&r2.assignment) {
                matched_any = true;
                rows.push(ResultRow::join(r1, r2, r1.assignment.unify(&r2.assignment)));
            }
        }
        if !matched_any {
            let mut padded = r1.assignment.clone();
            for v in &pad_vars {
                padded.extend(v.clone(), PathValue::Nothing);
            }
            rows.push(ResultRow::with_paths(r1.paths.clone(), padded));
        }
    }
    IntermediateResult::new(rows)
}

// Aggregate reducers (ISO §20.9 GR 7a-iii..vi). Inputs already passed
// null-elimination and optional DISTINCT in collect_aggregate_values.
// Empty input → `Value::Null`.

fn null_value() -> Value {
    Value::Null
}

/// True for a record whose every field is null (and for a literal null).
/// COLLECT_LIST drops these: they are produced by the empty side of an
/// OPTIONAL MATCH (`RECORD { a: opt.x, b: opt.y }` with `opt` unmatched →
/// all fields null) and represent "no row", not a real collected value.
fn is_all_null_record(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Record(fields) => !fields.is_empty() && fields.values().all(|f| f.is_null()),
        _ => false,
    }
}

/// Int-preserving when all inputs are Int; promotes to Float on any
/// Float input. Non-numeric skipped (gradual tolerance). Empty → null.
/// Fold a collected multiset with one of the ISO §20.9 general-set
/// reducers. Shared by the row-wise regime (values gathered across a group's
/// rows) and the element-wise regime (values gathered from one group
/// reference's list) — the reducers are identical, only the source differs.
fn reduce_general_set(kind: GeneralSetKind, values: Vec<Value>) -> Value {
    match kind {
        GeneralSetKind::Count => Value::Int(values.len() as i64),
        GeneralSetKind::Sum => sum_values(&values),
        GeneralSetKind::Avg => avg_values(&values),
        GeneralSetKind::Min => min_values(&values),
        GeneralSetKind::Max => max_values(&values),
        // COLLECT_LIST gathers the values into a list instead of reducing.
        // The caller already dropped scalar nulls and applied DISTINCT.
        // Additionally drop all-null records: those come from the empty side
        // of an OPTIONAL MATCH (every projected field is null), carry no
        // information, and would otherwise pad the list with empty entries.
        GeneralSetKind::CollectList => Value::List(
            values
                .into_iter()
                .filter(|v| !is_all_null_record(v))
                .collect(),
        ),
    }
}

fn sum_values(values: &[Value]) -> Value {
    let mut int_acc: i64 = 0;
    let mut float_acc: f64 = 0.0;
    let mut had_float = false;
    let mut had_value = false;
    for v in values {
        match v {
            Value::Int(n) => {
                if had_float {
                    float_acc += *n as f64;
                } else {
                    int_acc = int_acc.wrapping_add(*n);
                }
                had_value = true;
            }
            Value::Float(f) => {
                if !had_float {
                    float_acc = int_acc as f64;
                    had_float = true;
                }
                float_acc += f;
                had_value = true;
            }
            _ => {} // skip non-numeric
        }
    }
    if !had_value {
        null_value()
    } else if had_float {
        Value::Float(float_acc)
    } else {
        Value::Int(int_acc)
    }
}

/// Always Float (averages of ints usually aren't ints). Empty → null.
/// Convert a `PathValue` (binding-table value) to a `Value` (projected
/// row value). Repetition `Group(...)` becomes `Value::List(...)` so a
/// `RETURN y` after `MATCH (x)-[y]->{1,n}()` lands as a list of edge
/// references instead of collapsing to NULL.
pub(crate) fn path_value_to_value(pv: &PathValue) -> Value {
    match pv {
        PathValue::Node(id) => Value::Node(*id),
        PathValue::EdgeDirectional(id) | PathValue::EdgeUndirectional(id) => Value::Edge(*id),
        PathValue::Nothing => Value::Null,
        PathValue::Group(items) => Value::List(items.iter().map(path_value_to_value).collect()),
        // A named path projects to `Value::Path` (alternating node/edge
        // reference values), keeping it distinct from a repetition group.
        PathValue::Path(items) => Value::Path(items.iter().map(path_value_to_value).collect()),
    }
}

fn avg_values(values: &[Value]) -> Value {
    let mut sum: f64 = 0.0;
    let mut count: u64 = 0;
    for v in values {
        let n = match v {
            Value::Int(n) => *n as f64,
            Value::Float(f) => *f,
            _ => continue, // skip non-numeric
        };
        sum += n;
        count += 1;
    }
    if count == 0 {
        null_value()
    } else {
        Value::Float(sum / count as f64)
    }
}

/// Smallest by `value_cmp`. Incomparable with running best → skipped.
fn min_values(values: &[Value]) -> Value {
    let mut best: Option<&Value> = None;
    for v in values {
        match best {
            None => best = Some(v),
            Some(current) => {
                if let Some(std::cmp::Ordering::Less) = value_cmp(v, current) {
                    best = Some(v);
                }
            }
        }
    }
    best.cloned().unwrap_or_else(null_value)
}

fn max_values(values: &[Value]) -> Value {
    let mut best: Option<&Value> = None;
    for v in values {
        match best {
            None => best = Some(v),
            Some(current) => {
                if let Some(std::cmp::Ordering::Greater) = value_cmp(v, current) {
                    best = Some(v);
                }
            }
        }
    }
    best.cloned().unwrap_or_else(null_value)
}

/// O(n) dedup preserving insertion order via HashSet membership.
fn dedup_preserving_order(rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    let mut seen: HashSet<GroupKey> = HashSet::with_capacity(rows.len());
    let mut out: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
    for row in rows {
        let key = GroupKey::from_values(row.clone());
        if seen.insert(key) {
            out.push(row);
        }
    }
    out
}

// `Value` lacks Hash/Eq because of `f64`. This wrapper is runtime-local;
// modifying `Value` would touch ~30 call sites. Floats are normalized so
// NaN==NaN and +0.0==-0.0 (consistent with our notion of "same group").

#[derive(Debug, Clone)]
struct GroupKey(Vec<Value>);

/// Whether a binary operator over these operand values is one of the
/// temporal forms that `eval_binop` types directly: same-type §22.14
/// comparisons, cross-type temporal equality (defined, always false),
/// and §20.26 datetime ± integer-millis arithmetic.
fn temporal_binop_applies(op: &BinOp, lv: &Value, rv: &Value) -> bool {
    let cmp = matches!(
        op,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
    );
    match (lv, rv) {
        (Value::Date(_), Value::Date(_))
        | (Value::LocalDatetime(_), Value::LocalDatetime(_))
        | (Value::Date(_), Value::LocalDatetime(_))
        | (Value::LocalDatetime(_), Value::Date(_)) => cmp,
        (Value::LocalDatetime(_), Value::Int(_)) => matches!(op, BinOp::Add | BinOp::Sub),
        (Value::Int(_), Value::LocalDatetime(_)) => matches!(op, BinOp::Add),
        _ => false,
    }
}

/// Days since 1970-01-01 for the current UTC instant (`DATE()` — the
/// CURRENT_DATE equivalent, §20.27 SR 1).
fn now_epoch_days() -> i32 {
    (now_epoch_millis() / 86_400_000) as i32
}

/// Milliseconds since 1970-01-01T00:00:00 UTC (`LOCAL_DATETIME()`).
///
/// Two implementations, because `wasm32-unknown-unknown` has no clock in
/// std at all. `SystemTime::now()` there does not return a wrong time, it
/// **panics** — "time not implemented on this platform" — and a wasm panic
/// unwinds as `RuntimeError: unreachable`, so a browser `RETURN DATE()`
/// took the module down rather than answering. `js_sys::Date::now()` is
/// the clock the host already has; the dependency is target-gated, so no
/// native, Python or Node build links it.
#[cfg(not(target_arch = "wasm32"))]
fn now_epoch_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(target_arch = "wasm32")]
fn now_epoch_millis() -> i64 {
    js_sys::Date::now() as i64
}

/// Read an integer field from a §20.27 constructor record.
fn record_int(fields: &std::collections::BTreeMap<String, Value>, key: &str) -> Option<i64> {
    match fields.get(key) {
        Some(Value::Int(n)) => Some(*n),
        _ => None,
    }
}

/// `DATE({year:, month:, day:})` — all three fields required.
fn date_from_record(fields: &std::collections::BTreeMap<String, Value>) -> Option<i32> {
    let (y, m, d) = (
        record_int(fields, "year")?,
        record_int(fields, "month")?,
        record_int(fields, "day")?,
    );
    if !crate::model::value::valid_civil(y, u32::try_from(m).ok()?, u32::try_from(d).ok()?) {
        return None;
    }
    i32::try_from(days_from_civil(y, m as u32, d as u32)).ok()
}

/// `LOCAL_DATETIME({year:, month:, day:, ...})` — date fields required,
/// time fields default to zero.
fn datetime_from_record(fields: &std::collections::BTreeMap<String, Value>) -> Option<i64> {
    let days = date_from_record(fields)? as i64;
    let h = record_int(fields, "hour").unwrap_or(0);
    let mi = record_int(fields, "minute").unwrap_or(0);
    let sec = record_int(fields, "second").unwrap_or(0);
    let ms = record_int(fields, "millisecond").unwrap_or(0);
    if !(0..24).contains(&h)
        || !(0..60).contains(&mi)
        || !(0..60).contains(&sec)
        || !(0..1000).contains(&ms)
    {
        return None;
    }
    Some(days * 86_400_000 + h * 3_600_000 + mi * 60_000 + sec * 1000 + ms)
}

fn hash_value<H: Hasher>(v: &Value, state: &mut H) {
    std::mem::discriminant(v).hash(state);
    match v {
        Value::Null => {} // discriminant alone identifies the variant
        Value::Int(n) => n.hash(state),
        Value::Float(f) => normalize_float_bits(*f).hash(state),
        Value::Str(s) => s.hash(state),
        Value::Bool(b) => b.hash(state),
        Value::List(items) => {
            items.len().hash(state);
            for item in items {
                hash_value(item, state);
            }
        }
        Value::Record(fields) => {
            fields.len().hash(state);
            for (k, v) in fields {
                k.hash(state);
                hash_value(v, state);
            }
        }
        Value::Node(id) | Value::Edge(id) => id.hash(state),
        Value::Date(d) => d.hash(state),
        Value::LocalDatetime(ms) => ms.hash(state),
        Value::Path(items) => {
            items.len().hash(state);
            for item in items {
                hash_value(item, state);
            }
        }
    }
}

fn eq_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Date(x), Value::Date(y)) => x == y,
        (Value::LocalDatetime(x), Value::LocalDatetime(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => normalize_float_bits(*x) == normalize_float_bits(*y),
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::List(x), Value::List(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| eq_value(a, b))
        }
        (Value::Record(x), Value::Record(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, vx)| y.get(k).is_some_and(|vy| eq_value(vx, vy)))
        }
        // Reference values compare by id (mirrors `hash_value`). Required
        // so GROUP BY a node/edge binding variable groups by identity.
        (Value::Node(x), Value::Node(y)) => x == y,
        (Value::Edge(x), Value::Edge(y)) => x == y,
        (Value::Path(x), Value::Path(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| eq_value(a, b))
        }
        (Value::Null, Value::Null) => true,
        _ => false,
    }
}

/// NaN → canonical NaN bits; -0.0 → +0.0 bits. Keeps Hash/Eq consistent
/// with our notion that NaN==NaN and +0.0==-0.0 for grouping.
fn normalize_float_bits(f: f64) -> u64 {
    if f.is_nan() {
        f64::NAN.to_bits()
    } else if f == 0.0 {
        0
    } else {
        f.to_bits()
    }
}

impl PartialEq for GroupKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .zip(other.0.iter())
                .all(|(a, b)| eq_value(a, b))
    }
}

impl Eq for GroupKey {}

impl Hash for GroupKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.len().hash(state);
        for v in &self.0 {
            hash_value(v, state);
        }
    }
}

impl GroupKey {
    fn from_values(vs: Vec<Value>) -> Self {
        GroupKey(vs)
    }
}

fn cast_value_to_type(v: &Value, target: &SimpleType) -> ExprResult {
    match (target, v) {
        (SimpleType::Z, Value::Int(n)) => ExprResult::Success(Value::Int(*n)),
        (SimpleType::Z, Value::Float(x)) => ExprResult::Success(Value::Int(*x as i64)),
        (SimpleType::Z, Value::Str(s)) => match s.trim().parse::<i64>() {
            Ok(n) => ExprResult::Success(Value::Int(n)),
            Err(_) => ExprResult::Failure(format!("cannot cast '{s}' to INTEGER")),
        },
        (SimpleType::F, Value::Int(n)) => ExprResult::Success(Value::Float(*n as f64)),
        (SimpleType::F, Value::Float(x)) => ExprResult::Success(Value::Float(*x)),
        (SimpleType::F, Value::Str(s)) => match s.trim().parse::<f64>() {
            Ok(x) => ExprResult::Success(Value::Float(x)),
            Err(_) => ExprResult::Failure(format!("cannot cast '{s}' to FLOAT")),
        },
        (_, Value::Null) => ExprResult::Success(Value::Null),
        _ => ExprResult::Failure(format!("cannot cast {v} to {target}")),
    }
}

/// Post-projection sort over already-projected rows. Caller
/// guarantees every spec is a projected-column sort key (typechecker
/// rejects the mixed case). `limit > 0` enables the top-k heap path.
fn sort_projected_rows(
    rows: &mut Vec<Vec<Value>>,
    specs: &[SortSpec],
    limit: usize,
    force: crate::runtime::cfg::OrderByForce,
) {
    let mut decorated: Vec<(Vec<Option<Value>>, Vec<Value>)> = std::mem::take(rows)
        .into_iter()
        .map(|projected| {
            let keys: Vec<Option<Value>> = specs
                .iter()
                .map(|s| match &s.key {
                    SortKey::Column(idx) => match projected.get(*idx) {
                        Some(Value::Null) | None => None,
                        Some(v) => Some(v.clone()),
                    },
                    SortKey::ColumnCast { col, ty } => match projected.get(*col) {
                        Some(Value::Null) | None => None,
                        Some(v) => match cast_value_to_type(v, ty) {
                            ExprResult::Success(Value::Null) | ExprResult::Failure(_) => None,
                            ExprResult::Success(v) => Some(v),
                        },
                    },
                    SortKey::ColumnField { col, path } => {
                        let mut cur = projected.get(*col);
                        for field in path {
                            cur = match cur {
                                Some(Value::Record(m)) => m.get(field),
                                _ => None,
                            };
                        }
                        match cur {
                            Some(Value::Null) | None => None,
                            Some(v) => Some(v.clone()),
                        }
                    }
                    SortKey::Expr(_) => unreachable!(
                        "Expr sort key reached post-projection path — typechecker \
                         should have rejected mixed Expr/Column"
                    ),
                })
                .collect();
            (keys, projected)
        })
        .collect();
    sort_decorated(&mut decorated, specs, limit, force);
    rows.extend(decorated.into_iter().map(|(_, p)| p));
}

/// The most nodes an indexed equality may name and still anchor a pattern
/// (`Runtime::pattern_is_anchored`). A unique index names one. The bound
/// only stops a non-unique index on a common value — `gender`, say — from
/// passing for an anchor.
const ANCHOR_MAX_NODES: usize = 16;

/// True when the pattern carries at least one edge of any direction.
/// LTJ requires triples and a triple requires an edge — without one,
/// `try_ltj` returns None and the BTree-LTJ-real path can't pin the
/// sort variable through the index-fold pipeline.
fn pattern_has_edge(p: &PathPattern) -> bool {
    match p {
        PathPattern::EdgeRight(_)
        | PathPattern::EdgeLeft(_)
        | PathPattern::EdgeUndirected(_)
        | PathPattern::EdgeAnyDirection(_) => true,
        PathPattern::Concat(a, b) | PathPattern::Union(a, b) | PathPattern::Join(a, b) => {
            pattern_has_edge(a) || pattern_has_edge(b)
        }
        PathPattern::Filter(p, _)
        | PathPattern::Repeat { pattern: p, .. }
        | PathPattern::Questioned(p)
        | PathPattern::Selected { pattern: p, .. }
        | PathPattern::Named { pattern: p, .. } => pattern_has_edge(p),
        PathPattern::Node(_) => false,
    }
}

/// One cursor in the btree-LTJ-real merge walk. Holds the per-label
/// sorted id stream from `lookup_node_ordered` plus the cached
/// primary-attr value of the head id. The merge driver advances the
/// cursor by stepping `pos` and re-reading `head_value` from the
/// graph; reads come from the page cache in the LDBC-class workloads
/// that motivate the merge.
///
/// Single-label paths use one cursor — the merge degenerates to the
/// original linear walk over the single btree's id list.
#[derive(Debug)]
struct BtreeMergeCursor {
    /// Label associated with this btree. Diagnostic only — the merge
    /// driver never has to disambiguate by label.
    _label: String,
    ids: Vec<Id>,
    pos: usize,
    head_value: Option<Value>,
}

impl BtreeMergeCursor {
    fn new<G: GraphAccess>(graph: &G, label: String, ids: Vec<Id>, attr: &str) -> Self {
        let head_value = ids
            .first()
            .and_then(|&id| graph.node_props(id).get(attr).cloned());
        Self {
            _label: label,
            ids,
            pos: 0,
            head_value,
        }
    }

    fn current_id(&self) -> Option<Id> {
        self.ids.get(self.pos).copied()
    }

    fn advance<G: GraphAccess>(&mut self, graph: &G, attr: &str) {
        self.pos += 1;
        self.head_value = self
            .ids
            .get(self.pos)
            .and_then(|&id| graph.node_props(id).get(attr).cloned());
    }

    fn is_done(&self) -> bool {
        self.pos >= self.ids.len()
    }
}

/// Pick the cursor whose `head_value` is best (smallest if `asc`,
/// largest otherwise). Returns the cursor index, or `None` when every
/// cursor is exhausted. Linear scan over the cursors — for the
/// expected `Or`-arity (2-3 labels) it beats a heap and avoids the
/// allocation. Cursors with `Some(value)` always rank ahead of those
/// with `None` (a missing primary attr): the latter still need to be
/// tried by the LTJ but only after every value-bearing id has been
/// processed, which the cohort-detection break never reaches in
/// practice on indexed workloads.
fn pick_best_cursor(cursors: &[BtreeMergeCursor], asc: bool) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, c) in cursors.iter().enumerate() {
        if c.is_done() {
            continue;
        }
        let Some(b) = best else {
            best = Some(i);
            continue;
        };
        // Compare via the runtime's `cmp_values`, which knows the
        // GQL ordering for `Int`/`Float`/`Str`/`Bool` (the only types
        // a btree indexes anyway). A `None` head ranks behind any
        // `Some` head — the LTJ may still want to try the id but
        // only after the value-bearing cursors are drained, which the
        // cohort early-exit never reaches in practice.
        let take_c = match (&cursors[b].head_value, &c.head_value) {
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (None, None) => false,
            (Some(bv), Some(cv)) => {
                if asc {
                    cmp_values(cv, BinOp::Lt, bv)
                } else {
                    cmp_values(cv, BinOp::Gt, bv)
                }
            }
        };
        if take_c {
            best = Some(i);
        }
    }
    best
}

/// Walk every `Descriptor` in `matches` and collect the required
/// labels declared on the descriptor whose `var` matches `target`.
/// Required labels are the conjunctive positive leaves
/// (`required_labels()` on `LabelType`); patterns under `Or` / `Neg`
/// don't constrain the variable enough to feed a btree lookup.
fn labels_for_var(matches: &[MatchStatement], target: &str) -> Vec<String> {
    fn walk(p: &PathPattern, target: &str, out: &mut Vec<String>) {
        match p {
            PathPattern::Node(Some(d))
            | PathPattern::EdgeRight(Some(d))
            | PathPattern::EdgeLeft(Some(d))
            | PathPattern::EdgeUndirected(Some(d))
            | PathPattern::EdgeAnyDirection(Some(d))
                if d.var.as_deref() == Some(target) =>
            {
                for l in d.dtype.label.required_labels() {
                    out.push(l.to_string());
                }
            }
            PathPattern::Concat(a, b) | PathPattern::Union(a, b) | PathPattern::Join(a, b) => {
                walk(a, target, out);
                walk(b, target, out);
            }
            PathPattern::Filter(p, _)
            | PathPattern::Repeat { pattern: p, .. }
            | PathPattern::Questioned(p) => walk(p, target, out),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for m in matches {
        walk(m.pattern(), target, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

/// Or-candidate labels for `target`, when its descriptor's label type
/// is a pure disjunction of bare labels (`A | B | …`). Returns `None`
/// for any other shape (And, Neg, Star, mixed). Collected across every
/// descriptor declaration of `target` in the chain; if any declaration
/// is non-Or-of-leaves, the whole result is `None` because we can't
/// safely under-cover the merge from one and over-cover from another.
///
/// Used by the btree-LTJ-real multi-label merge path; the existing
/// `labels_for_var` (required-labels) handles And / bare cases via a
/// single-btree pick.
fn or_candidate_labels_for_var(matches: &[MatchStatement], target: &str) -> Option<Vec<String>> {
    fn walk(p: &PathPattern, target: &str, out: &mut Option<Vec<String>>) {
        match p {
            PathPattern::Node(Some(d))
            | PathPattern::EdgeRight(Some(d))
            | PathPattern::EdgeLeft(Some(d))
            | PathPattern::EdgeUndirected(Some(d))
            | PathPattern::EdgeAnyDirection(Some(d))
                if d.var.as_deref() == Some(target) =>
            {
                if out.is_none() {
                    return;
                }
                let Some(cands) = d.dtype.label.or_candidate_labels() else {
                    *out = None;
                    return;
                };
                if let Some(acc) = out.as_mut() {
                    for l in cands {
                        acc.push(l.to_string());
                    }
                }
            }
            PathPattern::Concat(a, b) | PathPattern::Union(a, b) | PathPattern::Join(a, b) => {
                walk(a, target, out);
                walk(b, target, out);
            }
            PathPattern::Filter(p, _)
            | PathPattern::Repeat { pattern: p, .. }
            | PathPattern::Questioned(p) => walk(p, target, out),
            _ => {}
        }
    }
    let mut out: Option<Vec<String>> = Some(Vec::new());
    for m in matches {
        walk(m.pattern(), target, &mut out);
    }
    let mut v = out?;
    if v.is_empty() {
        return None;
    }
    v.sort();
    v.dedup();
    Some(v)
}

/// Build a btree-ordered output by bucketing rows on `mu[var_name].id()`
/// and walking `ordered_ids` in sort order. Rows whose binding for
/// `var_name` is missing or not a Node go to the "nulls" bucket and
/// are placed before / after the indexed run per `nulls_first`. So do
/// rows whose node the index does not hold: the index skips a node whose
/// property is null (or a value it cannot key), and the full sort places
/// that row with the nulls. Leaving it in its bucket would drop it.
/// `limit == 0` means no truncation.
fn btree_bucket_output(
    rows: Vec<ResultRow>,
    var_name: &str,
    ordered_ids: &[Id],
    limit: usize,
    nulls_first: bool,
) -> Vec<ResultRow> {
    let total = rows.len();
    let mut taken: Vec<Option<ResultRow>> = rows.into_iter().map(Some).collect();
    let mut by_id: HashMap<Id, Vec<usize>> = HashMap::new();
    let mut nulls: Vec<usize> = Vec::new();
    for (i, slot) in taken.iter().enumerate() {
        let row = slot.as_ref().expect("just-built buffer is fully populated");
        match row.assignment.get(var_name) {
            Some(PathValue::Node(id)) => by_id.entry(*id).or_default().push(i),
            _ => nulls.push(i),
        }
    }

    let cap = if limit == 0 { total } else { limit.min(total) };
    let mut out: Vec<ResultRow> = Vec::with_capacity(cap);

    let push_indexed = |out: &mut Vec<ResultRow>,
                        taken: &mut [Option<ResultRow>],
                        by_id: &mut HashMap<Id, Vec<usize>>|
     -> bool {
        for &id in ordered_ids {
            let Some(idxs) = by_id.remove(&id) else {
                continue;
            };
            for i in idxs {
                if let Some(r) = taken[i].take() {
                    out.push(r);
                    if out.len() >= cap {
                        return true;
                    }
                }
            }
        }
        false
    };
    let push_nulls =
        |out: &mut Vec<ResultRow>, taken: &mut [Option<ResultRow>], nulls: &[usize]| -> bool {
            for &i in nulls {
                if let Some(r) = taken[i].take() {
                    out.push(r);
                    if out.len() >= cap {
                        return true;
                    }
                }
            }
            false
        };

    if nulls_first {
        // The unindexed nodes have to be known before the indexed run.
        let indexed: HashSet<Id> = ordered_ids.iter().copied().collect();
        by_id.retain(|id, idxs| {
            indexed.contains(id) || {
                nulls.append(idxs);
                false
            }
        });
        nulls.sort_unstable();
        if push_nulls(&mut out, &mut taken, &nulls) {
            return out;
        }
        push_indexed(&mut out, &mut taken, &mut by_id);
    } else if !push_indexed(&mut out, &mut taken, &mut by_id) {
        // Whatever the walk left in `by_id` is a node the index lacks.
        // Only reached when the indexed run did not fill `cap`, so a
        // LIMIT that the index satisfies pays nothing for it.
        nulls.extend(by_id.into_values().flatten());
        nulls.sort_unstable();
        push_nulls(&mut out, &mut taken, &nulls);
    }
    out
}

/// Sort a decorated `[(keys, payload)]` buffer in-place. Routes to one
/// of three implementations:
///
/// - `pdqsort` — Rust's `sort_unstable_by`, O(n log n), in place. The
///   default for the full-sort path. (Since Rust 1.81 the unstable sort
///   is `ipnsort`; the name is kept for the env flag and history.)
/// - `topk` — bounded max-heap of size k, O(n log k). Used when the
///   query carries a usable `LIMIT k` and `k < n / 2`. The heap holds
///   the k entries that come earliest in output order; entries that
///   exceed the running max are dropped on sight.
/// - `driftsort` — Rust's stable `sort_by` (driftsort since 1.81: an
///   adaptive merge sort with the Powersort merge policy). Does fewer
///   comparisons than pdqsort and runs near O(n) on pre-sorted input,
///   at the cost of O(n) scratch. Benchmark-only via the force flag;
///   never auto-selected, since GQL leaves peer order
///   implementation-dependent (§16.17 GR 1k/US006) so stability buys
///   nothing the default path needs.
///
/// Override the heuristic with `force` (`FROGQL_ORDERBY_FORCE=pdqsort|topk|driftsort`) —
/// useful for benchmarking the worst case of each algorithm in
/// isolation. Force=topk silently degrades to pdqsort when `limit == 0`
/// or `limit >= n` (no top-k to extract).
fn sort_decorated<T>(
    decorated: &mut Vec<(Vec<Option<Value>>, T)>,
    specs: &[SortSpec],
    limit: usize,
    force: crate::runtime::cfg::OrderByForce,
) {
    use crate::runtime::cfg::OrderByForce;
    let n = decorated.len();
    let topk_applies = limit > 0 && limit < n;
    let use_topk = match force {
        OrderByForce::Topk => topk_applies,
        OrderByForce::Pdqsort | OrderByForce::Driftsort => false,
        OrderByForce::Auto | OrderByForce::Btree => topk_applies && limit * 2 < n,
    };
    if use_topk {
        let owned = std::mem::take(decorated);
        *decorated = select_topk_decorated(owned, specs, limit);
    } else if force == OrderByForce::Driftsort {
        decorated.sort_by(|(a, _), (b, _)| compare_sort_keys(a, b, specs));
    } else {
        decorated.sort_unstable_by(|(a, _), (b, _)| compare_sort_keys(a, b, specs));
    }
}

/// Hand-rolled max-heap of size `k` keyed by `compare_sort_keys`. Returns
/// the k earliest items in output order. We avoid `std::collections::
/// BinaryHeap` because its `Ord`-bound API doesn't let us thread a
/// borrowed `specs` slice into comparisons without per-entry cloning.
fn select_topk_decorated<T>(
    items: Vec<(Vec<Option<Value>>, T)>,
    specs: &[SortSpec],
    k: usize,
) -> Vec<(Vec<Option<Value>>, T)> {
    if k == 0 {
        return Vec::new();
    }
    let mut heap: Vec<(Vec<Option<Value>>, T)> = Vec::with_capacity(k);
    for (keys, row) in items {
        if heap.len() < k {
            heap.push((keys, row));
            if heap.len() == k {
                for i in (0..k / 2).rev() {
                    sift_down(&mut heap, i, specs);
                }
            }
        } else if compare_sort_keys(&keys, &heap[0].0, specs).is_lt() {
            heap[0] = (keys, row);
            sift_down(&mut heap, 0, specs);
        }
    }
    heap.sort_unstable_by(|(a, _), (b, _)| compare_sort_keys(a, b, specs));
    heap
}

fn sift_down<T>(heap: &mut [(Vec<Option<Value>>, T)], mut i: usize, specs: &[SortSpec]) {
    let n = heap.len();
    loop {
        let l = 2 * i + 1;
        let r = 2 * i + 2;
        let mut largest = i;
        if l < n && compare_sort_keys(&heap[l].0, &heap[largest].0, specs).is_gt() {
            largest = l;
        }
        if r < n && compare_sort_keys(&heap[r].0, &heap[largest].0, specs).is_gt() {
            largest = r;
        }
        if largest == i {
            break;
        }
        heap.swap(i, largest);
        i = largest;
    }
}

/// ISO §16.17 GR 1g comparator over pre-computed key tuples. `None`
/// is the null value; default null ordering is NULLS LAST per SR 6.
/// Cross-kind values fall back to Equal per US007.
fn compare_sort_keys(
    a: &[Option<Value>],
    b: &[Option<Value>],
    specs: &[SortSpec],
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    debug_assert_eq!(a.len(), specs.len());
    debug_assert_eq!(b.len(), specs.len());

    for (i, spec) in specs.iter().enumerate() {
        let nulls = spec.nulls.unwrap_or(NullsOrder::Last);
        let ord = match (&a[i], &b[i]) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => match nulls {
                NullsOrder::First => Ordering::Less,
                NullsOrder::Last => Ordering::Greater,
            },
            (Some(_), None) => match nulls {
                NullsOrder::First => Ordering::Greater,
                NullsOrder::Last => Ordering::Less,
            },
            (Some(av), Some(bv)) => match value_cmp(av, bv) {
                Some(o) => match spec.dir {
                    SortDir::Asc => o,
                    SortDir::Desc => o.reverse(),
                },
                None => Ordering::Equal,
            },
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// MIN/MAX ordering. Int<->Float promote; cross-kind returns None.
fn value_cmp(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y),
        (Value::Int(x), Value::Float(y)) => (*x as f64).partial_cmp(y),
        (Value::Float(x), Value::Int(y)) => x.partial_cmp(&(*y as f64)),
        (Value::Str(x), Value::Str(y)) => Some(x.cmp(y)),
        (Value::Date(x), Value::Date(y)) => Some(x.cmp(y)),
        (Value::LocalDatetime(x), Value::LocalDatetime(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Some(match (x, y) {
            (false, true) => Ordering::Less,
            (true, false) => Ordering::Greater,
            _ => Ordering::Equal,
        }),
        _ => None,
    }
}

/// A numeric argument as `f64`, or `None` for anything that is not a
/// number. Ints widen, which is the same widening `cmp_values` applies,
/// so a math function and a comparison cannot disagree about `3` and
/// `3.0`.
fn numeric_arg(v: &Value) -> Option<f64> {
    match v {
        Value::Int(n) => Some(*n as f64),
        Value::Float(x) => Some(*x),
        _ => None,
    }
}

/// Whether `row`'s path starts at one of `seeds` (the seeded repetition
/// searches keep only the walks the left operand can reach).
fn starts_in(row: &ResultRow, seeds: &HashSet<Id>) -> bool {
    row.path()
        .first_node_id()
        .is_some_and(|f| seeds.contains(&f))
}

#[cfg(test)]
mod group_key_tests {
    //! Tests for `GroupKey` — the Hash + Eq wrapper used for grouping
    //! and dedup. The key invariant: two GroupKeys that compare equal
    //! must hash equal (Rust's Hash/Eq contract). Float normalization
    //! is what makes this hold for NaN and -0.0.
    use super::*;
    use std::collections::HashMap;

    fn key(vs: Vec<Value>) -> GroupKey {
        GroupKey::from_values(vs)
    }

    fn hash_of(k: &GroupKey) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        let mut h = DefaultHasher::new();
        k.hash(&mut h);
        h.finish()
    }

    #[test]
    fn equal_ints_are_equal_and_hash_same() {
        let a = key(vec![Value::Int(42), Value::Str("x".into())]);
        let b = key(vec![Value::Int(42), Value::Str("x".into())]);
        assert_eq!(a, b);
        assert_eq!(hash_of(&a), hash_of(&b));
    }

    #[test]
    fn distinct_ints_are_unequal() {
        let a = key(vec![Value::Int(1)]);
        let b = key(vec![Value::Int(2)]);
        assert_ne!(a, b);
    }

    #[test]
    fn nan_equals_nan_under_group_key() {
        // IEEE 754 says NaN != NaN. For grouping we want them collapsed
        // into the same group, so GroupKey treats NaN as self-equal.
        let a = key(vec![Value::Float(f64::NAN)]);
        let b = key(vec![Value::Float(f64::NAN)]);
        assert_eq!(a, b);
        assert_eq!(hash_of(&a), hash_of(&b));
    }

    #[test]
    fn nan_payloads_are_normalized() {
        // Two NaNs constructed with different bit patterns still group
        // together — `normalize_float_bits` collapses them.
        let nan1 = f64::from_bits(0x7ff8_0000_0000_0001);
        let nan2 = f64::from_bits(0x7ff8_0000_0000_0002);
        assert!(nan1.is_nan() && nan2.is_nan());
        assert_ne!(nan1.to_bits(), nan2.to_bits()); // sanity: bit-distinct
        let a = key(vec![Value::Float(nan1)]);
        let b = key(vec![Value::Float(nan2)]);
        assert_eq!(a, b);
        assert_eq!(hash_of(&a), hash_of(&b));
    }

    #[test]
    fn positive_and_negative_zero_are_equal() {
        // IEEE: +0.0 == -0.0, but their bits differ. GroupKey must
        // treat them as the same group to stay consistent with `==`.
        let a = key(vec![Value::Float(0.0)]);
        let b = key(vec![Value::Float(-0.0)]);
        assert_eq!(a, b);
        assert_eq!(hash_of(&a), hash_of(&b));
    }

    #[test]
    fn distinct_floats_are_unequal() {
        let a = key(vec![Value::Float(1.5)]);
        let b = key(vec![Value::Float(1.6)]);
        assert_ne!(a, b);
    }

    #[test]
    fn nested_list_equality_is_structural() {
        let a = key(vec![Value::List(vec![Value::Int(1), Value::Int(2)])]);
        let b = key(vec![Value::List(vec![Value::Int(1), Value::Int(2)])]);
        assert_eq!(a, b);
        assert_eq!(hash_of(&a), hash_of(&b));
    }

    #[test]
    fn nested_record_equality_is_structural() {
        let mut r1 = std::collections::BTreeMap::new();
        r1.insert("k".into(), Value::Int(1));
        let mut r2 = std::collections::BTreeMap::new();
        r2.insert("k".into(), Value::Int(1));
        let a = key(vec![Value::Record(r1)]);
        let b = key(vec![Value::Record(r2)]);
        assert_eq!(a, b);
        assert_eq!(hash_of(&a), hash_of(&b));
    }

    #[test]
    fn cross_kind_values_are_unequal() {
        // Same numeric value, different kinds — not equal.
        let a = key(vec![Value::Int(1)]);
        let b = key(vec![Value::Float(1.0)]);
        assert_ne!(a, b);
    }

    #[test]
    fn works_as_hashmap_key() {
        // End-to-end smoke test of the actual use case.
        let mut m: HashMap<GroupKey, usize> = HashMap::new();
        m.insert(key(vec![Value::Int(1)]), 0);
        m.insert(key(vec![Value::Int(2)]), 1);
        assert_eq!(m.get(&key(vec![Value::Int(1)])), Some(&0));
        assert_eq!(m.get(&key(vec![Value::Int(2)])), Some(&1));
        assert_eq!(m.get(&key(vec![Value::Int(3)])), None);
    }
}
