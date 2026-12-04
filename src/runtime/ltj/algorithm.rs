use std::collections::HashMap;

use crate::model::graph_access::GraphAccess;
use crate::model::value::Value;
use crate::runtime::cmp_values;
use crate::syntax::expr::BinOp;
use crate::typing::label_type::LabelType;

use super::iterator::{LtjIterator, SpoPos};
use super::veo::{IterSizes, Veo};
use crate::runtime::budget::Budget;
use crate::runtime::vsearch::topk::DistThreshold;
use crate::vector::cursor::NnStream;

/// Iterate every combination across `lists`. Empty `lists` yields one
/// empty combo; a single empty inner vector kills the product. Used at
/// the LTJ base case to fan out parallel-edge entries per triple.
fn cartesian(lists: &[Vec<u32>]) -> impl Iterator<Item = Vec<u32>> + '_ {
    let lens: Vec<usize> = lists.iter().map(|l| l.len()).collect();
    let total: usize = if lens.is_empty() {
        1
    } else if lens.contains(&0) {
        0
    } else {
        lens.iter().product()
    };
    (0..total).map(move |idx| {
        let mut out = Vec::with_capacity(lists.len());
        let mut k = idx;
        for (list, &len) in lists.iter().zip(lens.iter()) {
            let pick = k % len;
            k /= len;
            out.push(list[pick]);
        }
        out
    })
}

/// A filter placed at a specific level in the VEO.
/// Evaluated after binding the variable at that level, before descending further.
#[derive(Clone)]
pub struct PlacedFilter {
    /// Level in the VEO where this filter should be evaluated
    /// (= index of the last variable it depends on)
    pub eval_at_level: usize,
    /// The filter to evaluate
    pub kind: FilterKind,
}

#[derive(Clone)]
pub enum FilterKind {
    /// Node label: check that the node has a specific label
    NodeLabel { var_id: u8, label: String },
    /// A node label expression that is not a plain conjunction of labels
    /// (`!A`, `A|B`, `A&!B`), checked whole against the node's label set
    /// with the same `is_subtype` test the scan runs. `NodeLabel` only
    /// carries the labels every match must have; without this the rest
    /// of the expression — a negation, an alternative — was dropped.
    NodeLabelExpr { var_id: u8, label: LabelType },
    /// Node property: check that the node has a property of a given type
    NodeProperty { var_id: u8, prop: String },
    /// Node attribute compared against a literal: `var.attr <op> value`.
    /// Pushed down from WHERE conjuncts by the optimizer; evaluated at the
    /// VEO level where `var_id` is bound, before descending further.
    NodeAttrCmp {
        var_id: u8,
        attr: String,
        op: BinOp,
        value: Value,
    },
    /// Node membership in a precomputed set. Built by the optimizer from a
    /// BTree secondary-index range query: the original `var.attr <op> literal`
    /// predicate is replaced by membership in the set of node IDs the btree
    /// returned, which is O(log N) per candidate and avoids reading the
    /// node's property from the page cache. The set is sorted ascending.
    NodeInSet {
        var_id: u8,
        /// Sorted ascending so membership is a binary search.
        set: std::sync::Arc<Vec<u32>>,
    },
}

/// What a pattern edge requires of the stored edge it matches.
///
/// LTJ decomposes every pattern edge into a forward triple and queries one
/// index that holds directed edges in their physical sense and undirected
/// edges in **both** senses (`triple_index.rs`, `push_both`). The triple
/// keeps no record of which kind it came from, so without this the join
/// matched any pattern edge against any stored edge — in both directions
/// of the mistake: `-[:L]->` found undirected edges and `~[:L]~` found
/// directed ones.
///
/// The reference semantics is the scan's (`run_edge_pattern`): `-[]->` and
/// `<-[]-` take their candidates from `edges_directed` alone, `~[]~` from
/// `edges_undirected` alone, and `-[]-` is the union of all three — a
/// union that would be redundant if a directed pattern edge already
/// matched an undirected stored one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EdgeDirReq {
    /// `-[]->` / `<-[]-`.
    Directed,
    /// `~[]~`.
    Undirected,
    /// `-[]-`, which is meant to see everything.
    Any,
}

impl EdgeDirReq {
    fn admits<G: GraphAccess>(self, graph: &G, eid: u32) -> bool {
        match self {
            EdgeDirReq::Any => true,
            EdgeDirReq::Directed => graph.is_directed(eid),
            EdgeDirReq::Undirected => !graph.is_directed(eid),
        }
    }
}

/// What a triple's pattern edge requires of the stored edge's **labels**.
///
/// The index holds one triple per label, and the search binds the
/// predicate position to one label at a time. When the pattern names a
/// single label that position is a constant, the search visits only that
/// label, and a stored edge reaching the base case satisfies the pattern
/// by construction.
///
/// It is the other case that needs this type. `A|B`, `A&B` and "no label
/// at all" have no single required name, the index has no "label in this
/// set" cursor, and so the predicate is left **free** — the search then
/// walks every label every edge carries. Two things go wrong without a
/// check here, and both went wrong in silence:
///
/// - the expression was never enforced, so `-[:A|B]->` matched *every*
///   edge between the endpoints (and `-[:A&B]->` likewise);
/// - an edge carrying two labels was reached through two different
///   triples and counted **twice**, so even the unlabelled `-[r]->`
///   over-counted it.
///
/// The scan / hash-join path checks labels with `DescriptorType::
/// is_subtype` and always answered correctly, so which answer a query
/// got depended on which join strategy the optimizer picked.
#[derive(Debug, Clone)]
pub enum EdgeLabelReq {
    /// The predicate is a constant and it is the pattern's *whole* label
    /// expression. Nothing to re-check.
    Pinned,
    /// The predicate is pinned to **one of several** labels the pattern
    /// requires — a conjunction, `A&B`. An edge satisfying the whole
    /// expression necessarily carries the pinned one, so the pin loses no
    /// match and narrows the search to that label's slice instead of
    /// walking every label in the graph. Being pinned, the edge is
    /// visited exactly once and there is no duplicate to remove; what is
    /// left is the rest of the conjunction.
    PinnedPartial { label: LabelType },
    /// The predicate is a free variable — a disjunction (`A|B`), or no
    /// label at all. Neither names a label every match must carry, so
    /// there is nothing to pin to. `label` is the pattern's expression;
    /// `p_var` is where the current label sits in the tuple.
    Free { label: LabelType, p_var: u8 },
}

/// A result tuple: variable bindings as (var_id, value), plus the source
/// edge id per triple. `triple_eids[i]` is the edge id of the index entry
/// that produced the binding for triple `i`. Replaces the older
/// `find_edge(src, tgt)` reconstruction, which ignored the bound label
/// and aliased parallel edges of different labels onto a single eid.
#[derive(Debug, Clone, Default)]
pub struct ResultTuple {
    pub vars: Vec<(u8, u32)>,
    pub triple_eids: Vec<u32>,
    /// Distance from the vector-search query to this tuple's binding of
    /// the search variable. `None` for every ordinary query. Carried here
    /// because the search knows it and the row does not yet exist — rows
    /// are built from tuples only after the search returns.
    pub dist: Option<f32>,
}

impl ResultTuple {
    pub fn new(vars: Vec<(u8, u32)>, triple_eids: Vec<u32>) -> Self {
        ResultTuple {
            vars,
            triple_eids,
            dist: None,
        }
    }
}

/// Live state for a vector-search level, threaded through the recursion.
///
/// It is a parameter rather than a field of `LtjAlgorithm` on purpose:
/// `search` is `&mut self` and recurses on `self`, so a `&mut` borrow of
/// a field held across the recursive call is an aliasing error, and a
/// `RefCell` would turn that compile error into a runtime panic.
pub struct VecCtx<'v> {
    /// Neighbours, nearest first, shared across every visit to the
    /// level. Unused when `local` is set — a local ranking has nothing
    /// to share between visits, since each visit ranks its own set.
    pub stream: NnStream<'v>,
    /// Rank only the current visit's candidates instead of walking a
    /// corpus-wide stream. This is the axis that separates the two
    /// exact sources: `false` re-scans a global ranking on every visit,
    /// `true` never looks at a node outside the level.
    pub local: bool,
    /// The attribute the search reads.
    pub set: &'v crate::vector::store::VectorSet,
    /// The query vector when the clause is uncorrelated.
    pub q: &'v [f32],
    /// **Correlated `NEAREST`.** The LTJ var id of the anchor — the
    /// variable whose stored vector *is* the query vector. `None` for the
    /// ordinary clause, whose vector is fixed before the search runs.
    ///
    /// The anchor is guaranteed to bind above the search variable (see
    /// `VeoOverride::pin_at_after`), so by the time a visit reaches the
    /// search level the anchor is in the tuple and its vector is
    /// readable. Everything the ranking depends on then changes per
    /// anchor rather than per query: the vector, the corpus stream that
    /// walks from it, and the top-`k` threshold, which counts `k` per
    /// anchor and not `k` overall.
    pub anchor_var: Option<u8>,
    /// The anchor binding the state below currently describes;
    /// `u32::MAX` before the first one.
    pub cur_anchor: u32,
    /// The current anchor's vector. Owned, because it is replaced as the
    /// search backtracks into a new anchor.
    pub q_owned: Vec<f32>,
    /// Whether a rebuilt stream should use the metric index. Only the
    /// correlated path rebuilds, and it has to reproduce the source the
    /// caller chose.
    pub use_hnsw: bool,
    /// The running top-k threshold, updated as matches are accepted.
    pub cut: DistThreshold,
    /// Slack on the threshold: an approximate cursor's order is only
    /// approximately sorted, so an exact cut can drop a neighbour the
    /// stream was about to reveal.
    pub tau_eps: f32,
    /// `Memo` only: keep the two walk cuts of `walk_ranking`. Set from
    /// `VecCfg::memo_cuts`; false is the baseline a differential test
    /// A/Bs the cuts against.
    pub cuts: bool,
    /// The candidate currently being descended into.
    pub cur_id: u32,
    pub cur_dist: f32,
    /// Which of the two in-LTJ algorithms is running.
    pub mode: NnMode,
    /// `Memo` only. The table phase 1 fills and phase 2 drains: every
    /// binding of the search variable that survives the levels above it,
    /// mapped to **all** the prefixes that reach it. One node is
    /// reachable by many paths, so a key holds several prefixes and
    /// phase 2 has to resume every one of them, not just the first.
    pub table: PrefixTable,
    /// `Memo` + **correlated** only. One such table per anchor, in
    /// first-seen order, because a correlated clause has one ranking per
    /// anchor and phase 2 walks each separately.
    ///
    /// Interleaving cannot use this and does not need it: it consults the
    /// ranking inside the visit, so it only ever holds the anchor it is
    /// standing on. Memo has to hold every anchor's candidates at once,
    /// because phase 2 does not begin until phase 1 has walked the whole
    /// join — that is the memory this arm trades for the single walk.
    pub anchor_tables: Vec<(u32, PrefixTable)>,
    /// Anchor id → its index in `anchor_tables`.
    pub anchor_index: std::collections::HashMap<u32, usize>,
    /// Instrumentation.
    pub visits: u64,
    pub candidates_hashed: u64,
    pub nn_pops: u64,
    /// Cursor work done by streams this context has already discarded.
    ///
    /// A correlated clause replaces its stream on every anchor, and the
    /// counters a cursor keeps go with it. Without carrying them forward,
    /// `nn_expanded` (and the replay/extend pair) report the **last**
    /// anchor's walk as though it were the query's — under-reporting by
    /// the anchor count, on the one metric the whole experiment is about.
    pub retired_expanded: u64,
    pub retired_replays: u64,
    pub retired_extends: u64,
    /// `Memo` only. Prefixes resumed in phase 2, against
    /// `candidates_hashed` as the number phase 1 collected. The gap is
    /// what consulting the neighbour order saved.
    pub resumes: u64,
}

/// The two ways to combine a nearest-first ranking with the join, and
/// the reason `in_ltj` is one module holding two algorithms rather than
/// one algorithm with a flag: they differ in *when* the ranking is
/// consulted, which is the whole question the benchmark asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NnMode {
    /// Consult it inside the join. Every visit to the search level hashes
    /// that visit's candidates and walks the ranking from the nearest.
    /// The visits are each sorted but their concatenation is not, so a
    /// visit cannot stop early on distance until a later one has
    /// contributed — the ranking gets re-walked once per visit.
    Interleave,
    /// Consult it after the join's prefix. Phase 1 collects every
    /// candidate with the prefixes reaching it; phase 2 walks the ranking
    /// once, globally, and resumes only what it accepts. Trades the
    /// re-walks for materialising the prefix.
    Memo,
}

/// Search-variable binding → the prefixes that reach it.
pub type PrefixTable = std::collections::HashMap<u32, Prefixes>;

/// The prefixes reaching one binding, stored flat.
///
/// A prefix is the path that reached the candidate: what every level
/// *above* the search level was bound to. Phase 2 replays it to put the
/// iterators back where phase 1 left them before finishing the join
/// below.
///
/// Each entry is a `(variable, value)` pair and each prefix carries its
/// own length, which is what lets the variable order be decided *during*
/// the search. Under an adaptive order two branches can bind different
/// variables at the same level — that is the whole point of one — so a
/// stored value's variable can no longer be recovered by asking the VEO
/// what sits at that position. Storing the pair also makes the prefix's
/// length its level, so no level has to be fixed before the search runs.
///
/// Still flat, for the reason it always was: the obvious
/// `Vec<Vec<(u8, u32)>>` costs one allocation per prefix, and at a deep
/// level there are as many prefixes as the join has partial rows —
/// 39 880 allocations on a 3 000-item fixture, against two growable
/// buffers here.
#[derive(Debug, Default, Clone)]
pub struct Prefixes {
    pub count: usize,
    flat: Vec<(u8, u32)>,
    /// End offset into `flat` of each prefix; `ends[i]` closes prefix `i`.
    ends: Vec<u32>,
}

impl Prefixes {
    /// Append one prefix: the bindings of levels `0..j`, in order.
    pub fn push(&mut self, bindings: impl Iterator<Item = (u8, u32)>) {
        self.flat.extend(bindings);
        self.ends.push(self.flat.len() as u32);
        self.count += 1;
    }

    /// The `i`-th prefix. Empty for a search variable at level 0, where
    /// there is nothing above it and `count` alone carries the arity.
    pub fn get(&self, i: usize) -> &[(u8, u32)] {
        let end = self.ends[i] as usize;
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        &self.flat[start..end]
    }
}

impl<'v> VecCtx<'v> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stream: NnStream<'v>,
        cut: DistThreshold,
        tau_eps: f32,
        local: bool,
        set: &'v crate::vector::store::VectorSet,
        q: &'v [f32],
        mode: NnMode,
    ) -> VecCtx<'v> {
        VecCtx {
            stream,
            local,
            set,
            q,
            anchor_var: None,
            cur_anchor: u32::MAX,
            q_owned: Vec::new(),
            use_hnsw: false,
            cut,
            tau_eps,
            cuts: true,
            cur_id: 0,
            cur_dist: 0.0,
            mode,
            table: PrefixTable::new(),
            anchor_tables: Vec::new(),
            anchor_index: std::collections::HashMap::new(),
            retired_expanded: 0,
            retired_replays: 0,
            retired_extends: 0,
            visits: 0,
            candidates_hashed: 0,
            nn_pops: 0,
            resumes: 0,
        }
    }

    /// Rank against the anchor's vector when correlated, the clause's
    /// fixed one otherwise.
    pub fn query_vector(&self) -> &[f32] {
        if self.anchor_var.is_some() {
            &self.q_owned
        } else {
            self.q
        }
    }

    /// The table this anchor's candidates are filed under, created the
    /// first time the anchor is seen.
    ///
    /// Creation order is the order phase 2 walks the anchors in, so the
    /// output does not depend on hash iteration order — the same reason
    /// the partitioning arm remembers a first-seen order of its own.
    fn anchor_slot(&mut self, anchor: u32) -> usize {
        if let Some(&slot) = self.anchor_index.get(&anchor) {
            return slot;
        }
        let slot = self.anchor_tables.len();
        self.anchor_tables.push((anchor, PrefixTable::new()));
        self.anchor_index.insert(anchor, slot);
        slot
    }

    /// Point the context at `anchor`, if it is not already there.
    ///
    /// Returns false when the anchor carries no vector: nothing is among
    /// the `k` nearest to a node that has none, so the visit produces
    /// nothing rather than ranking against a stale vector.
    ///
    /// Three things are per-anchor and all three are reset here. The
    /// vector is obvious. The threshold is `k` *per anchor*, so carrying
    /// one anchor's cut into the next would prune the next anchor's
    /// neighbours against distances that have nothing to do with it. And
    /// the corpus stream walks *from* the query vector, so a new vector
    /// means a new walk — which is precisely why the corpus-walking
    /// sources cost so much more here than the local one, and why that
    /// cost is the thing worth measuring.
    ///
    /// **An anchor's visits are not generally contiguous.** The VEO puts
    /// the anchor above the search variable and says nothing about what
    /// sits above the anchor, so at any level past 0 the join revisits an
    /// anchor once per binding of those outer variables and this runs
    /// once per *visit*, not once per anchor. Correctness is unaffected —
    /// a reset threshold only under-prunes — but the cost is not: on a
    /// 60 k corpus with thirty outer bindings per anchor, `Interleave`
    /// rebuilt its stream six hundred times against `Memo`'s twenty.
    fn retarget(&mut self, anchor: u32) -> bool {
        if self.cur_anchor == anchor {
            return true;
        }
        let Some(row) = self.set.row(anchor) else {
            self.cur_anchor = anchor;
            self.q_owned.clear();
            return false;
        };
        self.cur_anchor = anchor;
        self.q_owned.clear();
        self.q_owned.extend_from_slice(row);
        self.cut.reset();
        if !self.local {
            // Bank the outgoing stream's counters before dropping it.
            self.retired_expanded += self.stream.expanded();
            self.retired_replays += self.stream.replays;
            self.retired_extends += self.stream.extends;
            self.stream = NnStream::new(self.set.cursor_owned(self.q_owned.clone(), self.use_hnsw));
        }
        true
    }

    /// Cursor work across every stream this context has driven, the
    /// retired ones included.
    pub fn total_expanded(&self) -> u64 {
        self.retired_expanded + self.stream.expanded()
    }

    pub fn total_replays(&self) -> u64 {
        self.retired_replays + self.stream.replays
    }

    pub fn total_extends(&self) -> u64 {
        self.retired_extends + self.stream.extends
    }
}

/// Main LTJ algorithm.
/// Holds iterators, variable-to-iterator mapping, VEO, and placed filters.
pub struct LtjAlgorithm<'a> {
    iterators: Vec<LtjIterator<'a>>,
    /// var_id → indices into `iterators` that contain this variable
    var_to_iterators: Vec<Vec<usize>>,
    /// var_id → the SpoPos of this variable in each iterator
    var_to_positions: Vec<Vec<SpoPos>>,
    /// Variable ordering. Excludes any variables that were pinned to a
    /// constant by index-resolved equality before search; those don't need
    /// to be bound by leapfrog because their NodeId is already known.
    veo: Box<dyn Veo>,
    /// Filters indexed by VEO level
    filters_at_level: Vec<Vec<PlacedFilter>>,
    /// Number of variables (including pinned ones).
    num_vars: usize,
    /// (var_id, node_id) bindings resolved by secondary-index lookup before
    /// search starts. These slots are pre-populated in the result tuple and
    /// never written to by the search loop.
    pinned: Vec<(u8, u32)>,
    /// The vector-search variable. `None` for every ordinary query.
    ///
    /// A variable and not a level: the search level is wherever the order
    /// happens to bind it, which an order decided during the search only
    /// knows when it gets there. `FROGQL_VEC_LEVEL` still pins it, but it
    /// does so by moving the variable in the order (`VeoOverride`), which
    /// is a fact about the order rather than something the search has to
    /// be told twice.
    nn_var: Option<u8>,
    /// Filters keyed by the search variables they depend on, for an
    /// adaptive VEO. `filters_at_level` resolves each filter to the level
    /// its last dependency binds at, which an order decided during the
    /// search cannot know in advance; here the level is found per binding
    /// instead. An empty dependency list means every dependency was pinned
    /// before the search, so the filter is due immediately.
    filters_dyn: Vec<(Vec<u8>, FilterKind)>,
    /// Candidate bindings the search descended into, across every level.
    /// Reported under `FROGQL_DEBUG_VEO` so two orders can be compared on
    /// work done and not only on wall clock.
    visits: u64,
    /// What each triple's pattern edge requires of the stored edge, in
    /// `iterators` order. Empty means "no requirement", which is what a
    /// caller that builds triples by hand gets.
    triple_dir: Vec<EdgeDirReq>,
    /// What each triple's pattern edge requires of the stored edge's
    /// labels, in `iterators` order. Empty means "no requirement".
    triple_label: Vec<EdgeLabelReq>,
    /// The label dictionary, for turning a stored edge's label names back
    /// into the ids the search binds. Needed only by the canonical-label
    /// rule below. `None` leaves that rule off, which is what a caller
    /// building triples by hand gets.
    label_dict: Option<&'a HashMap<String, u32>>,
    /// Pairs `(i, k)` of triples whose pattern edges carry the same edge
    /// variable, `k` the first triple to name it. Empty means every edge
    /// variable is named once, which is what a caller building triples by
    /// hand gets. See `with_shared_edges`.
    same_edge: Vec<(usize, usize)>,
}

impl<'a> LtjAlgorithm<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        iterators: Vec<LtjIterator<'a>>,
        var_to_iterators: Vec<Vec<usize>>,
        var_to_positions: Vec<Vec<SpoPos>>,
        veo: Box<dyn Veo>,
        filters_at_level: Vec<Vec<PlacedFilter>>,
        num_vars: usize,
        pinned: Vec<(u8, u32)>,
    ) -> Self {
        LtjAlgorithm {
            iterators,
            var_to_iterators,
            var_to_positions,
            veo,
            filters_at_level,
            num_vars,
            pinned,
            nn_var: None,
            filters_dyn: Vec::new(),
            visits: 0,
            triple_dir: Vec::new(),
            triple_label: Vec::new(),
            label_dict: None,
            same_edge: Vec::new(),
        }
    }

    /// Declare which triples name the same edge variable: each pair
    /// `(i, k)` says triple `i` must bind the edge triple `k` binds.
    ///
    /// The search binds node variables only. An edge is chosen at the base
    /// case, one candidate list per triple, so two triples naming the same
    /// `e` picked their edges independently and `()-[e]->(), ()-[e]->()`
    /// returned every pair of edges, as if the second `e` were a fresh
    /// variable. The hash join already unified edge variables
    /// (`Assignment::can_unify`), so the answer depended on which strategy
    /// ran.
    pub fn with_shared_edges(mut self, pairs: Vec<(usize, usize)>) -> Self {
        self.same_edge = pairs;
        self
    }

    /// Declare what each triple's pattern edge requires of the stored edge
    /// it matches. Parallel to the iterators; see `EdgeDirReq`.
    pub fn with_edge_directions(mut self, dirs: Vec<EdgeDirReq>) -> Self {
        self.triple_dir = dirs;
        self
    }

    /// Declare what each triple's pattern edge requires of the stored
    /// edge's labels, and supply the dictionary the canonical-label rule
    /// reads. Parallel to the iterators; see `EdgeLabelReq`.
    pub fn with_edge_labels(
        mut self,
        labels: Vec<EdgeLabelReq>,
        dict: &'a HashMap<String, u32>,
    ) -> Self {
        self.triple_label = labels;
        self.label_dict = Some(dict);
        self
    }

    /// Whether this stored edge is a match for a triple whose predicate
    /// was left free, with the current label bound to `p`.
    ///
    /// Two conditions. The edge's own labels must satisfy the pattern's
    /// expression — the same `is_subtype` test the scan path uses, so the
    /// two strategies cannot disagree. And the edge must be emitted at
    /// exactly **one** of its labels, or a two-label edge would be one
    /// match per label: the canonical one is the smallest id, which is a
    /// choice of representative and not a preference, since every label
    /// of the edge leads the search here.
    fn free_label_admits<G: GraphAccess>(
        &self,
        graph: &G,
        want: &LabelType,
        eid: u32,
        p: u32,
    ) -> bool {
        let actual = graph.edge_labels(eid);
        if !LabelType::is_subtype(&actual, want) {
            return false;
        }
        let Some(dict) = self.label_dict else {
            return true;
        };
        let names = actual.required_labels();
        let canonical = if names.is_empty() {
            // An unlabelled edge is stored under the empty label.
            dict.get("").copied()
        } else {
            names.iter().filter_map(|n| dict.get(*n).copied()).min()
        };
        match canonical {
            Some(c) => c == p,
            // A label the index does not know cannot have led the search
            // here; keeping the row is the conservative answer.
            None => true,
        }
    }

    /// Supply the per-variable filter table an adaptive VEO needs.
    pub fn with_dynamic_filters(mut self, filters: Vec<(Vec<u8>, FilterKind)>) -> Self {
        self.filters_dyn = filters;
        self
    }

    /// Candidate bindings descended into, across every level.
    pub fn visits(&self) -> u64 {
        self.visits
    }

    /// Bind `var` to the neighbour stream at whatever level the order
    /// puts it.
    pub fn with_nn_var(mut self, var: u8) -> Self {
        self.nn_var = Some(var);
        self
    }

    /// Run the LTJ algorithm against `graph`. Returns result tuples.
    ///
    /// `G` is a method-level generic on purpose: the search state above
    /// (iterators, VEO, placed filters, pins) never mentions the backend,
    /// so parameterizing the struct would spread `G` across every field
    /// for the sole benefit of `check_filters`. Taking the graph as an
    /// argument keeps the state backend-agnostic without the wrapper type
    /// this used to need — `LtjRunner`, whose only job was to hold this
    /// reference, and which carried a second copy of `search` that drifted
    /// out of sync (see the pinned-slot comment below).
    pub fn run<G: GraphAccess>(
        &mut self,
        graph: &G,
        limit: usize,
        budget: &Budget,
    ) -> Vec<ResultTuple> {
        let mut results = Vec::new();
        let mut tuple = self.fresh_tuple();
        self.search(graph, 0, &mut tuple, &mut results, limit, None, budget);
        results
    }

    /// Run with the vector-search level active. Every returned tuple
    /// carries the distance of its search-variable binding.
    ///
    /// `Interleave` is one ordinary pass: the search level walks the
    /// ranking itself, so there is nothing to do here beyond starting
    /// the search. `Memo` is the two-phase algorithm below.
    pub fn run_nearest<G: GraphAccess>(
        &mut self,
        graph: &G,
        ctx: &mut VecCtx<'_>,
        budget: &Budget,
    ) -> Vec<ResultTuple> {
        match ctx.mode {
            NnMode::Interleave => {
                let mut results = Vec::new();
                let mut tuple = self.fresh_tuple();
                // No limit: an arrival-order cut has nothing to do with
                // distance. `ctx.cut` is what bounds the work instead.
                self.search(graph, 0, &mut tuple, &mut results, 0, Some(ctx), budget);
                results
            }
            NnMode::Memo => self.run_nearest_memo(graph, ctx, budget),
        }
    }

    /// A result tuple with the index-folded bindings pre-populated.
    ///
    /// Those slots sit beyond the VEO and the search loop never writes
    /// them, so omitting this leaves index-folded variables at the
    /// default `(0, 0)` and produces wrong bindings — it surfaces through
    /// the BTree-LTJ-real ORDER BY path. The bug was live for as long as
    /// there were two copies of the search function; keeping the
    /// pre-population in one place is what stops it coming back.
    fn fresh_tuple(&self) -> Vec<(u8, u32)> {
        let mut tuple = vec![(0u8, 0u32); self.num_vars];
        for (i, &binding) in self.pinned.iter().enumerate() {
            let slot = self.veo.size() + i;
            if slot < tuple.len() {
                tuple[slot] = binding;
            }
        }
        tuple
    }

    /// The `Memo` algorithm, in two phases.
    ///
    /// **Phase 1** runs the ordinary search down to the level the search
    /// variable occupies and stops there, recording every surviving
    /// candidate against the prefix that reached it. One pass, so a
    /// candidate reachable by many prefixes is enumerated once per
    /// prefix and no prefix is ever recomputed.
    ///
    /// **Phase 2** walks the nearest-first ranking once, globally, and
    /// resumes the search below the level only for the candidates the
    /// table holds. A miss costs a hash lookup; a hit costs the suffix
    /// of the join, once per stored prefix.
    ///
    /// The gain over interleaving the walk into phase 1 is that the
    /// distance cut becomes global. `ctx.cut` holds the `k` best
    /// distances accepted so far and the walk is non-decreasing, so once
    /// it passes the threshold nothing further can be accepted and the
    /// whole search stops — instead of every visit re-walking the
    /// ranking because the best candidate might still be under the last
    /// prefix.
    ///
    /// **Correlated**, "once, globally" becomes "once per anchor". The
    /// query vector is the anchor's, so there is no global ranking to
    /// walk; phase 1 files each visit's candidates under the anchor that
    /// reached them, and phase 2 runs the same single walk per anchor,
    /// against that anchor's vector, threshold and stream. What the arm
    /// still buys over interleaving is the same thing it buys
    /// uncorrelated: the ranking is walked once per anchor rather than
    /// once per *visit*, and at a deep level an anchor has many visits.
    fn run_nearest_memo<G: GraphAccess>(
        &mut self,
        graph: &G,
        ctx: &mut VecCtx<'_>,
        budget: &Budget,
    ) -> Vec<ResultTuple> {
        let Some(var_id) = self.nn_var else {
            return Vec::new();
        };

        let mut tuple = self.fresh_tuple();

        // Phase 1. `search` stops at the search level and fills
        // `ctx.table` (or, correlated, `ctx.anchor_tables`), so it
        // produces no tuples of its own.
        let mut discarded = Vec::new();
        self.search(graph, 0, &mut tuple, &mut discarded, 0, Some(ctx), budget);
        debug_assert!(
            discarded.is_empty(),
            "phase 1 stops above the search level and must not emit tuples"
        );

        let mut results = Vec::new();
        if ctx.anchor_var.is_none() {
            self.walk_ranking(graph, var_id, &mut tuple, &mut results, ctx, budget);
            return results;
        }

        // Correlated: one walk per anchor, in first-seen order.
        for slot in 0..ctx.anchor_tables.len() {
            if budget.expired() {
                break;
            }
            let anchor = ctx.anchor_tables[slot].0;
            ctx.table = std::mem::take(&mut ctx.anchor_tables[slot].1);
            // Retargeting is what resets the vector, the threshold and —
            // for a corpus source — the stream. It is done here, once per
            // anchor, rather than in phase 1, which consults no ranking
            // and would only have rebuilt the stream to leave it unread.
            //
            // A false return is an anchor with no vector of its own:
            // nothing is among the `k` nearest to a node that has none,
            // so its candidates are dropped rather than ranked against
            // the previous anchor's vector.
            if !ctx.retarget(anchor) {
                ctx.table.clear();
                continue;
            }
            self.walk_ranking(graph, var_id, &mut tuple, &mut results, ctx, budget);
        }
        results
    }

    /// Phase 2 over whatever `ctx.table` currently holds: one walk of the
    /// ranking, resuming the prefixes of every candidate it accepts.
    ///
    /// Split out of `run_nearest_memo` because a correlated clause runs
    /// it once per anchor and an uncorrelated one exactly once, and the
    /// two must not drift apart on when the walk stops.
    ///
    /// Three cuts end it, and the last two are what bound the walk by the
    /// *candidate set* rather than by the corpus:
    ///
    /// 1. **past the threshold** — `k` are held and the stream has moved
    ///    beyond the worst of them (with `tau_eps` slack for an
    ///    approximate cursor, whose order is only approximately sorted).
    /// 2. **`k` held, at the threshold** — the same fact one entry
    ///    earlier. Every accepted result is at least as near as this
    ///    entry and `TopK` refuses a tie once full, so nothing later can
    ///    enter. Only sound against an exactly sorted stream, so a caller
    ///    that asked for slack keeps walking.
    /// 3. **every candidate seen** — the table is empty, so no remaining
    ///    entry of the stream can be in it, whatever the threshold says.
    ///    This is the load-bearing one: it caps the walk at the depth of
    ///    the *last* candidate instead of at the end of the corpus, which
    ///    is the same discipline `post_filter::walk_global` applies with
    ///    its `remaining` counter.
    #[allow(clippy::too_many_arguments)]
    fn walk_ranking<G: GraphAccess>(
        &mut self,
        graph: &G,
        var_id: u8,
        tuple: &mut Vec<(u8, u32)>,
        results: &mut Vec<ResultTuple>,
        ctx: &mut VecCtx<'_>,
        budget: &Budget,
    ) {
        if ctx.table.is_empty() {
            return;
        }
        // `LocalSort` ranks the table's keys directly: they are the only
        // nodes that can contribute, so nothing outside the domain is
        // ever touched and no membership test is needed. The corpus-wide
        // sources walk their stream and test membership.
        let ranked: Option<Vec<(u32, f32)>> = if ctx.local {
            let keys: Vec<u32> = ctx.table.keys().copied().collect();
            Some(ctx.set.rank_candidates(ctx.query_vector(), &keys))
        } else {
            None
        };

        let mut rank = 0usize;
        loop {
            if budget.expired() {
                break;
            }
            let next = match &ranked {
                Some(v) => v.get(rank).copied(),
                None => ctx.stream.at(rank),
            };
            let Some((id, dist)) = next else {
                break;
            };
            rank += 1;
            ctx.nn_pops += 1;

            // Re-read the threshold every iteration: resuming a candidate
            // can accept matches and tighten it.
            let tau = ctx.cut.get();
            if tau.is_finite() && dist > tau * (1.0 + ctx.tau_eps) {
                break;
            }

            // Taken, not borrowed: the resume below needs `ctx` mutably,
            // and the ranking visits each id once so the entry is dead
            // after this.
            let Some(prefixes) = ctx.table.remove(&id) else {
                continue;
            };
            ctx.cur_id = id;
            ctx.cur_dist = dist;
            for i in 0..prefixes.count {
                // The prefix carries its own length, so it says which
                // level it reached the search variable at.
                let context = prefixes.get(i);
                self.resume(graph, var_id, id, context, tuple, results, ctx, budget);
            }

            if ctx.cuts && ctx.tau_eps == 0.0 && ctx.cut.is_full() {
                break;
            }
            if ctx.cuts && ctx.table.is_empty() {
                break;
            }
        }
        // Whatever the cut left behind belongs to this walk alone; a
        // correlated clause reuses the slot for the next anchor.
        ctx.table.clear();
    }

    /// Complete one stored prefix: replay the descent phase 1 already
    /// proved valid, search the levels below, then undo the descent.
    ///
    /// Replaying is sound because `down` is self-sufficient — it needs no
    /// preceding `seek`, which is why phase 1's own level could call it
    /// straight after collecting candidates — and because `leap` is a
    /// pure query against state only `down`/`up` mutate. The iterators
    /// land exactly where the collecting pass left them.
    ///
    /// The filters at and above `level` are not re-evaluated: phase 1
    /// already ran them, and a stored prefix is one that passed.
    #[allow(clippy::too_many_arguments)]
    fn resume<G: GraphAccess>(
        &mut self,
        graph: &G,
        var_id: u8,
        id: u32,
        context: &[(u8, u32)],
        tuple: &mut Vec<(u8, u32)>,
        results: &mut Vec<ResultTuple>,
        ctx: &mut VecCtx<'_>,
        budget: &Budget,
    ) {
        // The prefix's length is the level the search variable sat at on
        // the branch that stored it, and each entry names its own
        // variable — neither is read back off the VEO, which under an
        // adaptive order has long since moved on.
        let level = context.len();
        let mut descended: Vec<(usize, SpoPos)> = Vec::new();
        for (l, &(v, val)) in context.iter().enumerate() {
            tuple[l] = (v, val);
            // The order has to be replayed alongside the iterators. An
            // adaptive one would otherwise re-pick a variable this prefix
            // already bound; see `Veo::force`.
            self.veo.force(v);
            for k in 0..self.var_to_iterators[v as usize].len() {
                let it = self.var_to_iterators[v as usize][k];
                let pos = self.var_to_positions[v as usize][k];
                self.iterators[it].down(pos, val);
                descended.push((it, pos));
            }
        }
        tuple[level] = (var_id, id);
        self.veo.force(var_id);
        for k in 0..self.var_to_iterators[var_id as usize].len() {
            let it = self.var_to_iterators[var_id as usize][k];
            let pos = self.var_to_positions[var_id as usize][k];
            self.iterators[it].down(pos, id);
            descended.push((it, pos));
        }

        ctx.resumes += 1;
        // No limit: an arrival-order cut has nothing to do with distance.
        self.search(graph, level + 1, tuple, results, 0, Some(ctx), budget);

        for &(it, pos) in descended.iter().rev() {
            self.iterators[it].up(pos);
        }
        // One `done` per `force`: the prefix plus the search variable.
        for _ in 0..=level {
            self.veo.done();
        }
    }

    /// Leapfrog seek: intersect across all iterators containing `var_id`.
    /// Finds the smallest value that all iterators agree on (>= `c`).
    fn seek(&mut self, var_id: u8, c: Option<u32>) -> Option<u32> {
        let iter_indices = &self.var_to_iterators[var_id as usize];
        let positions = &self.var_to_positions[var_id as usize];

        if iter_indices.is_empty() {
            return None;
        }

        // Single iterator — just leap directly
        if iter_indices.len() == 1 {
            let idx = iter_indices[0];
            let pos = positions[0];
            return match c {
                Some(cv) => self.iterators[idx].leap(pos, cv),
                None => self.iterators[idx].leap(pos, 0),
            };
        }

        // Multiple iterators — leapfrog intersection
        let n = iter_indices.len();
        let mut current_c = c.unwrap_or(0);
        let mut n_ok = 0usize;
        let mut i = 0;
        let mut prev_val: Option<u32> = None;

        loop {
            let idx = iter_indices[i];
            let pos = positions[i];
            let val = self.iterators[idx].leap(pos, current_c)?;

            if Some(val) == prev_val {
                n_ok += 1;
            } else {
                n_ok = 1;
            }

            if n_ok >= n {
                return Some(val);
            }

            current_c = val;
            prev_val = Some(val);
            i = (i + 1) % n;
        }
    }

    /// Every value the leapfrog would produce for `var_id` under the
    /// current partial binding, materialised.
    ///
    /// The ordinary search consumes candidates one at a time and in
    /// ascending order; the vector-search level needs the whole set up
    /// front so it can visit them in distance order instead. That is
    /// legal because `leap` is a pure query against state only
    /// `down`/`up` mutate: draining the candidates leaves the iterators
    /// exactly as it found them, and they may then be descended into in
    /// any order.
    fn collect_candidates(&mut self, var_id: u8) -> Vec<u32> {
        let iters = &self.var_to_iterators[var_id as usize];
        if iters.len() == 1 && self.iterators[iters[0]].in_last_level() {
            let idx = iters[0];
            let pos = self.var_to_positions[var_id as usize][0];
            return self.iterators[idx].seek_all(pos);
        }
        let mut out = Vec::new();
        let mut c = self.seek(var_id, None);
        while let Some(v) = c {
            out.push(v);
            // The live loop below advances with a bare `val + 1`;
            // u32::MAX is a real sentinel in this codebase (an unknown
            // label folds to it), so guard the wrap here.
            c = match v.checked_add(1) {
                Some(next) => self.seek(var_id, Some(next)),
                None => None,
            };
        }
        out
    }

    /// Recursive search: bind the variable at level `j`, evaluate the
    /// filters placed there, descend, backtrack.
    #[allow(clippy::too_many_arguments)]
    fn search<G: GraphAccess>(
        &mut self,
        graph: &G,
        j: usize,
        tuple: &mut Vec<(u8, u32)>,
        results: &mut Vec<ResultTuple>,
        limit: usize,
        ctx: Option<&mut VecCtx<'_>>,
        budget: &Budget,
    ) -> bool {
        if limit > 0 && results.len() >= limit {
            return false;
        }
        // The one place the join is bounded. `false` is the same signal
        // the limit uses, so the recursion unwinds through the existing
        // path and the iterators are ascended on the way out.
        if budget.expired() {
            return false;
        }

        // Base case: all variables bound. Every triple fans out one tuple
        // per parallel entry sharing the bound (s,p,o), whether or not the
        // edge variable is projected — GQL binding tables are bags, so two
        // parallel edges with the same (src, label, tgt) are two matches
        // (issue #71). The cartesian product across triples preserves
        // multi-triple joins — typically all but one factor is a singleton,
        // so this stays O(rows) in practice. Users who want set semantics
        // ask for `RETURN DISTINCT`.
        if j >= self.veo.size() {
            // Every triple is fully bound here, so an iterator with no
            // edge id means its triple does not exist and this tuple is
            // not a match.
            //
            // The ordinary search can never see that: the leapfrog only
            // descends into values the index actually holds, so by the
            // base case every triple has at least one entry. It happens
            // when *all* the variables were fixed before the search — the
            // secondary-index constant fold plus caller-supplied pins —
            // which bypasses the leapfrog entirely and leaves nothing to
            // validate the combination. Emitting a row there invented an
            // edge: `(a)-[:follows]->(b) WHERE a.id = 0 AND b.id = 3`
            // returned a match whether or not that edge existed.
            //
            // The same place also enforces edge **direction**. The index
            // cannot: it holds one triple space for both kinds, so a
            // forward lookup finds an undirected edge as readily as a
            // directed one. Filtering here rather than in the index costs
            // a descent into values that will be rejected, and buys the
            // scan's semantics without a second index or a direction bit
            // per triple.
            let mut eid_lists: Vec<Vec<u32>> = Vec::with_capacity(self.iterators.len());
            for (i, it) in self.iterators.iter().enumerate() {
                let mut eids = it.current_eids_all();
                if let Some(&req) = self.triple_dir.get(i) {
                    eids.retain(|&e| req.admits(graph, e));
                }
                // The index cannot express a label *expression* either —
                // it holds one triple per label — so a predicate the
                // pattern could not pin is checked here, against the
                // stored edge. See `EdgeLabelReq`.
                match self.triple_label.get(i) {
                    // Pinned to one conjunct, so each edge is seen once
                    // and only the rest of the conjunction is open.
                    Some(EdgeLabelReq::PinnedPartial { label }) => {
                        eids.retain(|&e| LabelType::is_subtype(&graph.edge_labels(e), label));
                    }
                    Some(EdgeLabelReq::Free { label, p_var }) => {
                        // `tuple` is indexed by *level*, not by variable
                        // id — the order is chosen per query and, under
                        // the adaptive VEO, per binding. So the
                        // predicate's current value is found by its id,
                        // not its position.
                        if let Some(&(_, p)) =
                            tuple[..self.num_vars].iter().find(|(v, _)| v == p_var)
                        {
                            eids.retain(|&e| self.free_label_admits(graph, label, e, p));
                        }
                    }
                    _ => {}
                }
                if eids.is_empty() {
                    return true;
                }
                eid_lists.push(eids);
            }
            // A repeated edge variable is one edge. Narrow each list of a
            // pair to the ids its partner can also bind, so an empty one
            // rejects the tuple before the product, then keep only the
            // combinations that agree. Filtering the product rather than
            // deduplicating keeps the multiplicity `WHERE e = f` gives: an
            // entry listed twice (an any-direction self-loop) still counts
            // twice on each side.
            for &(i, k) in &self.same_edge {
                let other = eid_lists[k].clone();
                eid_lists[i].retain(|e| other.contains(e));
                if eid_lists[i].is_empty() {
                    return true;
                }
                let mine = eid_lists[i].clone();
                eid_lists[k].retain(|e| mine.contains(e));
            }
            let var_bindings = tuple[..self.num_vars].to_vec();
            let dist = ctx.as_ref().map(|c| c.cur_dist);
            for combo in cartesian(&eid_lists) {
                if !self.same_edge.iter().all(|&(i, k)| combo[i] == combo[k]) {
                    continue;
                }
                let mut rt = ResultTuple::new(var_bindings.clone(), combo);
                rt.dist = dist;
                results.push(rt);
                if limit > 0 && results.len() >= limit {
                    return false;
                }
            }
            // Tighten the threshold as soon as a match exists, so the
            // sibling candidates of this very visit are already pruned
            // against it. Reading `cut` after the descent instead would
            // waste the whole subtree's worth of narrowing.
            if let Some(c) = ctx {
                let (id, d) = (c.cur_id, c.cur_dist);
                c.cut.accept(id, d);
            }
            return true;
        }

        let var_id = self.veo.next(j);
        let ok = self.search_level(graph, j, var_id, tuple, results, limit, ctx, budget);
        self.veo.done();
        ok
    }

    /// Re-weigh the order against the index, now that the current level's
    /// value is bound and every iterator holding it has descended.
    ///
    /// A no-op for a materialised order. It reads three fields and mutates
    /// a fourth, which is why `IterSizes` exists at all: the sizes have to
    /// be borrowed out of `self` separately from the VEO.
    fn veo_down(&mut self) {
        let sizes = IterSizes::new(
            &self.iterators,
            &self.var_to_iterators,
            &self.var_to_positions,
        );
        self.veo.down(&sizes);
    }

    /// One level of the search: enumerate the candidates for `var_id`,
    /// descend into each, backtrack.
    ///
    /// Split out of `search` so that `next` and `done` bracket *every*
    /// exit from the level. An adaptive order takes the variable out of
    /// its pool in `next` and puts it back in `done`; a path that returned
    /// without the second would leave it bound for the rest of the search.
    #[allow(clippy::too_many_arguments)]
    fn search_level<G: GraphAccess>(
        &mut self,
        graph: &G,
        j: usize,
        var_id: u8,
        tuple: &mut Vec<(u8, u32)>,
        results: &mut Vec<ResultTuple>,
        limit: usize,
        mut ctx: Option<&mut VecCtx<'_>>,
        budget: &Budget,
    ) -> bool {
        let iter_indices: Vec<usize> = self.var_to_iterators[var_id as usize].clone();
        let positions: Vec<SpoPos> = self.var_to_positions[var_id as usize].clone();

        // The vector-search level. What happens here is the entire
        // difference between the two in-LTJ algorithms.
        if self.nn_var == Some(var_id) {
            if let Some(vc) = ctx {
                vc.visits += 1;

                // Correlated clause: the query vector is the anchor's,
                // and the anchor is bound above this level by
                // construction (`VeoOverride::pin_at_after`).
                //
                // `Interleave` reads a vector right here, so it points
                // the context at the anchor first — the ranking, the
                // threshold and, for a corpus source, the stream itself
                // all belong to this anchor and not to the query.
                // `Memo` reads none: phase 1 only files candidates, so
                // the anchor is a table key and nothing else, and
                // whether it carries a vector at all is a question
                // phase 2 asks once per anchor instead of once per visit.
                let mut memo_slot: Option<usize> = None;
                if let Some(anchor_var) = vc.anchor_var {
                    let bound = (0..j).find_map(|l| {
                        let (v, id) = tuple[l];
                        (v == anchor_var).then_some(id)
                    });
                    let Some(a) = bound else {
                        // Unreachable while the VEO guarantees the anchor
                        // binds first; treated as "no ranking possible"
                        // rather than ranked against a stale vector.
                        return true;
                    };
                    if vc.mode == NnMode::Memo {
                        memo_slot = Some(vc.anchor_slot(a));
                    } else if !vc.retarget(a) {
                        // No vector for this anchor: nothing is among the
                        // k nearest to a node that has none.
                        return true;
                    }
                }

                let candidates = self.collect_candidates(var_id);
                if candidates.is_empty() {
                    return true;
                }
                vc.candidates_hashed += candidates.len() as u64;

                // `Memo`, phase 1: record this visit's candidates with
                // the prefix that reached them, and stop. The descent
                // below this level is phase 2's job, after the ranking
                // has been walked once, globally.
                //
                // The filters placed at this level still run, so a
                // candidate that cannot survive never enters the table.
                if vc.mode == NnMode::Memo {
                    for id in candidates {
                        tuple[j] = (var_id, id);
                        if !self.check_filters(graph, j, tuple) {
                            continue;
                        }
                        // Correlated: file under the anchor this visit
                        // sits below, so phase 2 can walk one ranking per
                        // anchor. Uncorrelated: the one table.
                        let table = match memo_slot {
                            Some(slot) => &mut vc.anchor_tables[slot].1,
                            None => &mut vc.table,
                        };
                        // The prefix is what every level above this one
                        // is bound to, variable and value both: an
                        // adaptive order can bind a different variable
                        // here on the next branch, so the position no
                        // longer names the variable.
                        table.entry(id).or_default().push((0..j).map(|l| tuple[l]));
                    }
                    return true;
                }

                // `Interleave`: enumerate this visit's candidates
                // nearest-first and descend into them here.
                //
                // Two ways to do that:
                //
                // - local: rank just this visit's set. Every element is
                //   a candidate, so no membership test is needed and
                //   nothing outside the level is ever touched.
                // - global: walk the corpus-wide stream from the top and
                //   test membership. Costs however deep the threshold
                //   lets the scan run, which has nothing to do with how
                //   many candidates this visit has.
                //
                // The threshold cut is what keeps this bounded. Within
                // one visit the stream is non-decreasing, so once a
                // neighbour is past the running top-k threshold every
                // later one is too, and the visit stops. It is re-read
                // on every iteration rather than hoisted: the recursive
                // descent between two iterations can accept matches and
                // tighten it. Across visits there is no such order, which
                // is why the ranking gets re-walked and why `Memo`
                // exists.
                let ranked: Option<Vec<(u32, f32)>> = if vc.local {
                    Some(vc.set.rank_candidates(vc.query_vector(), &candidates))
                } else {
                    None
                };
                let hits: Option<std::collections::HashSet<u32>> = if vc.local {
                    None
                } else {
                    Some(candidates.into_iter().collect())
                };

                let mut rank = 0usize;
                loop {
                    if budget.expired() {
                        return false;
                    }
                    let tau = vc.cut.get();
                    let next = match &ranked {
                        Some(v) => v.get(rank).copied(),
                        None => vc.stream.at(rank),
                    };
                    let Some((id, dist)) = next else {
                        break;
                    };
                    rank += 1;
                    vc.nn_pops += 1;
                    if tau.is_finite() && dist > tau * (1.0 + vc.tau_eps) {
                        break;
                    }
                    if let Some(h) = &hits {
                        if !h.contains(&id) {
                            continue;
                        }
                    }

                    tuple[j] = (var_id, id);
                    if !self.check_filters(graph, j, tuple) {
                        continue;
                    }
                    vc.cur_id = id;
                    vc.cur_dist = dist;

                    for k in 0..iter_indices.len() {
                        self.iterators[iter_indices[k]].down(positions[k], id);
                    }
                    self.veo_down();
                    self.visits += 1;
                    let ok = self.search(graph, j + 1, tuple, results, limit, Some(vc), budget);
                    self.veo.up();
                    for k in 0..iter_indices.len() {
                        self.iterators[iter_indices[k]].up(positions[k]);
                    }
                    if !ok {
                        return false;
                    }
                }
                return true;
            }
        }

        // Optimization: lonely variable at last level — use seek_all
        if iter_indices.len() == 1 && self.iterators[iter_indices[0]].in_last_level() {
            let idx = iter_indices[0];
            let pos = positions[0];
            let values = self.iterators[idx].seek_all(pos);

            for val in values {
                tuple[j] = (var_id, val);

                if !self.check_filters(graph, j, tuple) {
                    continue;
                }

                self.iterators[idx].down(pos, val);
                self.veo_down();
                self.visits += 1;
                let ok = self.search(
                    graph,
                    j + 1,
                    tuple,
                    results,
                    limit,
                    ctx.as_deref_mut(),
                    budget,
                );
                self.veo.up();
                self.iterators[idx].up(pos);

                if !ok {
                    return false;
                }
            }
            return true;
        }

        // General case: leapfrog intersection
        let mut c = self.seek(var_id, None);

        while let Some(val) = c {
            tuple[j] = (var_id, val);

            if self.check_filters(graph, j, tuple) {
                // Descend in all iterators containing this variable
                for k in 0..iter_indices.len() {
                    self.iterators[iter_indices[k]].down(positions[k], val);
                }
                self.veo_down();
                self.visits += 1;

                let ok = self.search(
                    graph,
                    j + 1,
                    tuple,
                    results,
                    limit,
                    ctx.as_deref_mut(),
                    budget,
                );

                // Ascend in all iterators
                self.veo.up();
                for k in 0..iter_indices.len() {
                    self.iterators[iter_indices[k]].up(positions[k]);
                }

                if !ok {
                    return false;
                }
            }

            c = self.seek(var_id, Some(val + 1));
        }

        true
    }

    /// Evaluate the filters due at level `j` against the graph. Called
    /// after binding the level's variable and before descending, so a
    /// rejected candidate prunes its whole subtree.
    fn check_filters<G: GraphAccess>(&self, graph: &G, j: usize, tuple: &[(u8, u32)]) -> bool {
        if self.veo.is_adaptive() {
            return self.check_filters_dyn(graph, j, tuple);
        }
        if j >= self.filters_at_level.len() {
            return true;
        }
        for filter in &self.filters_at_level[j] {
            if !self.eval_filter(graph, &filter.kind, tuple) {
                return false;
            }
        }
        true
    }

    /// The same decision for an adaptive order, which cannot precompute a
    /// level per filter because it has not decided the levels yet.
    ///
    /// A filter is due exactly once: at the level where its **last**
    /// dependency binds. That is the level whose variable it names and at
    /// which every other dependency is already bound — dependencies only
    /// ever accumulate as the search descends, so no other level satisfies
    /// both halves. A filter naming no search variable at all had every
    /// dependency pinned before the search, and is due at level 0.
    fn check_filters_dyn<G: GraphAccess>(&self, graph: &G, j: usize, tuple: &[(u8, u32)]) -> bool {
        let var_id = tuple[j].0;
        for (deps, kind) in &self.filters_dyn {
            let due = if deps.is_empty() {
                j == 0
            } else {
                deps.contains(&var_id) && deps.iter().all(|&d| self.is_bound_at(d, j, tuple))
            };
            if due && !self.eval_filter(graph, kind, tuple) {
                return false;
            }
        }
        true
    }

    /// Whether `var` already has a value: bound at a level at or above
    /// `j`, or pinned to a constant before the search started.
    fn is_bound_at(&self, var: u8, j: usize, tuple: &[(u8, u32)]) -> bool {
        tuple[..=j].iter().any(|&(v, _)| v == var) || self.pinned.iter().any(|&(v, _)| v == var)
    }

    /// Evaluate one filter against the current bindings.
    fn eval_filter<G: GraphAccess>(
        &self,
        graph: &G,
        kind: &FilterKind,
        tuple: &[(u8, u32)],
    ) -> bool {
        match kind {
            FilterKind::NodeLabel { var_id, label } => {
                // Find the bound value for this variable
                if let Some(&(_, node_id)) = tuple.iter().find(|(v, _)| *v == *var_id) {
                    let actual = graph.node_labels(node_id);
                    let required = crate::typing::label_type::LabelType::Label(label.clone());
                    if !crate::typing::label_type::LabelType::is_subtype(&actual, &required) {
                        return false;
                    }
                }
            }
            FilterKind::NodeLabelExpr { var_id, label } => {
                if let Some(&(_, node_id)) = tuple.iter().find(|(v, _)| *v == *var_id) {
                    let actual = graph.node_labels(node_id);
                    if !LabelType::is_subtype(&actual, label) {
                        return false;
                    }
                }
            }
            FilterKind::NodeProperty { var_id, prop } => {
                if let Some(&(_, node_id)) = tuple.iter().find(|(v, _)| *v == *var_id) {
                    let props = graph.node_props(node_id);
                    if !props.contains_key(prop) {
                        return false;
                    }
                }
            }
            FilterKind::NodeAttrCmp {
                var_id,
                attr,
                op,
                value,
            } => {
                if let Some(&(_, node_id)) = tuple.iter().find(|(v, _)| *v == *var_id) {
                    let props = graph.node_props(node_id);
                    match props.get(attr) {
                        Some(actual) => {
                            if !cmp_values(actual, *op, value) {
                                return false;
                            }
                        }
                        // Missing property → predicate is null → reject
                        None => return false,
                    }
                }
            }
            FilterKind::NodeInSet { var_id, set } => {
                if let Some(&(_, node_id)) = tuple.iter().find(|(v, _)| *v == *var_id) {
                    if set.binary_search(&node_id).is_err() {
                        return false;
                    }
                }
            }
        }
        true
    }
}
