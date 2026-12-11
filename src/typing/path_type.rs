//! Path types — the shape of a sequence of nodes and edges.
//!
//! Ported from `fppc/src/typechecker/path_type.rs` per option 1 of the
//! migration plan: a parallel module alongside `variable_type.rs`. The path
//! shape is computed by the checker in `check_path_pattern`; consumers
//! (Concat, Union, Repeat) operate on the parallel `PathType` lattice.
//!
//! The known costs of this representation (clones at concat/union, parallel
//! info with `VariableType` at every edge position) are documented in
//! `docs/internals/typechecker_migration.md` and accepted for phase 1.

use std::cell::{Cell, RefCell};
use std::hash::{Hash, Hasher};
use std::rc::{Rc, Weak};

use super::descriptor_type::DescriptorType;
use super::fast_hash::{hash_of, FastMap, WordHasher};
use super::variable_type::{Schema, VariableType};

/// Direction at which an edge is observed in a path. Mirrors fppc's
/// `ast::EdgeDirection`. `None` means "no direction declared at this
/// position" — gqlite's `EdgeUndirected` lowers to this; `Any` covers
/// `EdgeAnyDirection`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeDir {
    Right,
    Left,
    Any,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodePathType {
    /// A hash of `desc`, computed once. Declared first so the derived
    /// equality rejects two different descriptors on it before walking
    /// them, and read by [`Hash`] in place of the descriptor: hashing a
    /// descriptor walks its label tree and every property type, and the
    /// alternatives of a union are keyed by their first and last node,
    /// so rehashing them per lookup was most of the checker's time
    /// against an imprecise schema.
    hash: u64,
    /// The node's descriptor, **shared**: the same node type lands at the
    /// end of many alternatives, and `extend` puts it under every one. A
    /// descriptor is a label tree plus a record of property types, so a
    /// copy per alternative made copying and freeing them most of the
    /// checker's time against an imprecise schema.
    pub desc: Rc<DescriptorType>,
    /// `desc.is_empty()`, computed once. `is_unsatisfiable` asks it of
    /// every node along a chain, every time a union is filtered.
    empty: bool,
}

impl NodePathType {
    pub fn new(desc: DescriptorType) -> Self {
        let empty = desc.is_empty();
        let hash = hash_of(&desc);
        NodePathType {
            hash,
            desc: intern(hash, desc),
            empty,
        }
    }

    /// Whether the descriptor describes no node.
    pub fn is_empty(&self) -> bool {
        self.empty
    }
}

thread_local! {
    /// Descriptors live in some node path type, by hash. Held weakly, so
    /// the table keeps no descriptor alive.
    static INTERNED: RefCell<Interned> = RefCell::new(Interned::default());
}

#[derive(Default)]
struct Interned {
    by_hash: FastMap<u64, Vec<Weak<DescriptorType>>>,
    inserts: usize,
}

/// The shared copy of `desc`: an equal descriptor already held by a live
/// node path type, or a new one.
///
/// The meet refines each alternative's last node against the schema, so
/// under `★` labels the same node type is rebuilt once per alternative,
/// each a separate allocation. Deduplicating alternatives then compared
/// those copies field by field — label tree, every property name, every
/// property type — on every lookup, and that was most of the checker's
/// time against an imprecise schema. Interned, equal descriptors share
/// one `Rc`, so the comparison stops at the pointer (`Rc`'s equality
/// tests it first), and the walk is paid once per node type built.
fn intern(hash: u64, desc: DescriptorType) -> Rc<DescriptorType> {
    INTERNED.with(|t| {
        let mut t = t.borrow_mut();
        t.inserts += 1;
        if t.inserts % 4096 == 0 {
            // Drop the entries of descriptors no node holds any more.
            t.by_hash.retain(|_, b| {
                b.retain(|w| w.strong_count() > 0);
                !b.is_empty()
            });
        }
        let bucket = t.by_hash.entry(hash).or_default();
        bucket.retain(|w| w.strong_count() > 0);
        if let Some(rc) = bucket
            .iter()
            .filter_map(Weak::upgrade)
            .find(|rc| **rc == desc)
        {
            return rc;
        }
        let rc = Rc::new(desc);
        bucket.push(Rc::downgrade(&rc));
        rc
    })
}

/// The cached hash of the descriptor, consistent with the derived
/// equality: equal descriptors hash alike.
impl Hash for NodePathType {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgePathType {
    /// The path before this edge, **shared**: `cons` extends one prefix
    /// by every alternative of the node it lands on, and a meet re-uses
    /// a prefix unchanged, so the same prefix sits under many edges. A
    /// `Box` copied it once per edge, which made the size of a path type
    /// the product of the alternatives along it; an `Rc` makes it their
    /// sum. `Rc`'s equality compares pointers first, so deduplicating
    /// alternatives that share a prefix does not walk it either.
    pub p1: Rc<PathType>,
    pub n2: NodePathType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathType {
    /// A single node in the path.
    Node(NodePathType),
    /// An edge connecting a path to a node: `path - node`.
    Edge(EdgePathType),
    /// Union of two path types.
    Union(Box<PathType>, Box<PathType>),
    /// Bottom — empty / inconsistent path.
    Zero,
}

impl Default for PathType {
    fn default() -> Self {
        PathType::Node(NodePathType::new(DescriptorType::star()))
    }
}

impl PathType {
    pub fn node(desc: DescriptorType) -> Self {
        PathType::Node(NodePathType::new(desc))
    }

    /// Build a `PathType` from a `VariableType` and the direction at which
    /// the corresponding edge is observed. Mirrors fppc's
    /// `From<(&VariableType, EdgeDirection)>`.
    pub fn from_variable(t: &VariableType, dir: EdgeDir) -> PathType {
        match t {
            VariableType::Node(d) => PathType::node(d.clone()),
            VariableType::EdgeDirectional { left, right, .. } => {
                directed_edge_to_path(left, right, dir)
            }
            VariableType::EdgeNonDirectional { left, right, .. } => {
                // Treat undirected as both orientations regardless of dir.
                directed_edge_to_path(left, right, EdgeDir::Any)
            }
            VariableType::Union(t1, t2) => PathType::union(
                PathType::from_variable(t1, dir),
                PathType::from_variable(t2, dir),
            ),
            VariableType::Group(..)
            | VariableType::Null
            | VariableType::Path
            | VariableType::Scalar(_)
            | VariableType::Zero => PathType::Zero,
        }
    }

    /// Number of edges in the path (0 for a single node).
    pub fn len(&self) -> usize {
        match self {
            PathType::Node(_) => 0,
            PathType::Edge(e) => e.p1.len() + 1,
            PathType::Union(p1, p2) => p1.len().min(p2.len()),
            PathType::Zero => 0,
        }
    }

    /// True when the path has no edges.
    pub fn is_empty(&self) -> bool {
        match self {
            PathType::Node(_) | PathType::Zero => true,
            PathType::Edge(_) => false,
            PathType::Union(p1, p2) => p1.is_empty() || p2.is_empty(),
        }
    }

    /// Bottom check.
    pub fn is_unsatisfiable(&self) -> bool {
        match self {
            PathType::Zero => true,
            PathType::Node(n) => n.empty,
            PathType::Edge(e) => e.n2.empty || e.p1.is_unsatisfiable(),
            PathType::Union(p1, p2) => p1.is_unsatisfiable() && p2.is_unsatisfiable(),
        }
    }

    /// `fst(P)` — the node type the path starts at.
    ///
    /// Returns a **variable** type, not a `NodePathType`. `⊔` is one
    /// operator, and node types have neither a `⊥` nor a union, so they
    /// cannot be its codomain. Reading these as node types forces a join
    /// of node types, whose record part has to fall back to the open
    /// empty record when the two records differ; that throws away every
    /// key and is not monotone in precision, and the repetition case of
    /// the static gradual guarantee fails.
    pub fn first(&self) -> VariableType {
        match self {
            PathType::Node(n) => VariableType::Node((*n.desc).clone()),
            PathType::Edge(e) => e.p1.first(),
            PathType::Union(a, b) => VariableType::join(a.first(), b.first()),
            PathType::Zero => VariableType::Zero,
        }
    }

    /// `lst(P)` — the node type the path ends at. Same codomain argument
    /// as [`PathType::first`].
    pub fn last(&self) -> VariableType {
        match self {
            PathType::Node(n) => VariableType::Node((*n.desc).clone()),
            PathType::Edge(e) => VariableType::Node((*e.n2.desc).clone()),
            PathType::Union(a, b) => VariableType::join(a.last(), b.last()),
            PathType::Zero => VariableType::Zero,
        }
    }

    /// `P ⌢ T` — extend a path by one edge landing on `T`.
    ///
    /// This is the `Edge` constructor with a **variable** type on the
    /// right, which is what a node refinement can hand back: refining one
    /// node type against the schema produces a join of every entry it
    /// meets, so the right operand is routinely a union and sometimes
    /// `⊥`. The plain constructor takes a single node type and has
    /// nowhere to put either.
    pub fn cons(p: PathType, t: &VariableType) -> PathType {
        let prefixes: Vec<Rc<PathType>> = if summarizing() {
            p.into_alternatives().into_iter().map(Rc::new).collect()
        } else {
            vec![Rc::new(p)]
        };
        let mut nodes = Vec::new();
        landing_nodes(t, &mut nodes);
        let mut out = Vec::with_capacity(nodes.len() * prefixes.len());
        for d in nodes {
            let n2 = NodePathType::new(d.clone());
            for pre in &prefixes {
                out.push(nf(PathType::Edge(EdgePathType {
                    p1: Rc::clone(pre),
                    n2: n2.clone(),
                })));
            }
        }
        PathType::union_from_list(out)
    }

    /// `P · n` — one edge from every alternative of `P` to the node `n`.
    ///
    /// Summarising, the prefix's alternatives are distributed (`(P₁ ⊔ P₂)
    /// · n = P₁ · n ⊔ P₂ · n`), so an `Edge` never sits on a union and
    /// every alternative is a chain the union can compare by its summary.
    fn extend(prefix: PathType, n2: &NodePathType) -> PathType {
        if !summarizing() {
            return nf(PathType::Edge(EdgePathType {
                p1: Rc::new(prefix),
                n2: n2.clone(),
            }));
        }
        PathType::union_from_list(
            prefix
                .into_alternatives()
                .into_iter()
                .map(|alt| {
                    nf(PathType::Edge(EdgePathType {
                        p1: Rc::new(alt),
                        n2: n2.clone(),
                    }))
                })
                .collect(),
        )
    }

    /// `P₁ ⊔ P₂` — the alternatives of both, each once.
    ///
    /// **Alternatives are compared by their summary**, first node, last
    /// node and length, and two that agree are one. That is exact, not an
    /// approximation, because nothing the checker asks of a path type
    /// reads anything else: `first`, `last`, `len` and `is_empty` read the
    /// summary by definition; `meet` glues one path's last node to the
    /// next one's first and leaves every other node as it found it; and a
    /// node in the middle of a derived path is inhabited, since it was the
    /// junction of a meet and the meet keeps only inhabited refinements,
    /// so `is_unsatisfiable` cannot tell two such alternatives apart. Two
    /// summaries that agree are still checked for agreeing on
    /// `is_unsatisfiable`, so an alternative built by hand with an empty
    /// node in the middle is never merged with an inhabited one.
    ///
    /// Without the summary the number of alternatives is the number of
    /// node-type *sequences* a pattern can traverse, exponential in its
    /// length. With a precise schema that number is small, since a
    /// labelled step matches one entry; against an imprecise one a `★`
    /// label matches many, and LDBC IC1's three-step repetition checked
    /// in 8.5 s at 70 % imprecision. With the summary the count is bounded
    /// by (node types)² × (lengths), whatever the pattern.
    ///
    /// The absorption looks through both spines, not only at the roots:
    /// `cons` and `meet` distribute over every alternative, so a duplicate
    /// left in is extended again at every step. With nothing absorbed the
    /// result is `Union(P₁, P₂)`, exactly as before.
    /// [`with_full_paths`] turns the summary off, leaving structural
    /// equality, for the differential test.
    pub fn union(p1: PathType, p2: PathType) -> PathType {
        match (&p1, &p2) {
            (PathType::Zero, _) => return p2,
            (_, PathType::Zero) => return p1,
            _ if p1 == p2 => return p1,
            _ => {}
        }
        let fresh: Option<Vec<PathType>> = {
            let mut held = Alternatives::new();
            held.add(&p1);
            let mut more = Alternatives::new();
            more.add(&p2);
            let fresh: Vec<&PathType> = more
                .items
                .iter()
                .filter(|(q, k)| !held.holds(q, k))
                .map(|(q, _)| *q)
                .collect();
            if fresh.len() == more.items.len() {
                None
            } else {
                Some(fresh.into_iter().cloned().collect())
            }
        };
        match fresh {
            None => PathType::Union(Box::new(p1), Box::new(p2)),
            Some(fresh) => match fresh
                .into_iter()
                .rev()
                .reduce(|acc, l| PathType::Union(Box::new(l), Box::new(acc)))
            {
                None => p1,
                Some(rest) => PathType::Union(Box::new(p1), Box::new(rest)),
            },
        }
    }

    /// The summary `(fst, lst, len)` of a chain — a path type with no
    /// union under it; `None` otherwise.
    fn chain_key(&self) -> Option<Summary<'_>> {
        match self {
            PathType::Node(n) => Some((n, n, 0)),
            PathType::Edge(e) => {
                let (first, _, len) = e.p1.chain_key()?;
                Some((first, &e.n2, len + 1))
            }
            _ => None,
        }
    }

    /// The alternatives of a union spine, left to right, without `⊥`.
    fn into_alternatives(self) -> Vec<PathType> {
        fn go(p: PathType, out: &mut Vec<PathType>) {
            match p {
                PathType::Union(a, b) => {
                    go(*a, out);
                    go(*b, out);
                }
                PathType::Zero => {}
                other => out.push(other),
            }
        }
        let mut out = Vec::new();
        go(self, &mut out);
        out
    }

    /// `⨆ paths`, in one pass: every alternative of every element,
    /// each once, as a left-nested union. A fold of [`PathType::union`]
    /// re-collected the accumulated alternatives at every step, `n²`
    /// summary comparisons per element.
    pub fn union_from_list(paths: Vec<PathType>) -> PathType {
        let flat: Vec<PathType> = paths
            .into_iter()
            .flat_map(PathType::into_alternatives)
            .collect();
        let keep: Vec<bool> = {
            let mut held = Alternatives::new();
            flat.iter()
                .map(|p| {
                    let before = held.items.len();
                    held.add(p);
                    held.items.len() > before
                })
                .collect()
        };
        let distinct: Vec<PathType> = flat
            .into_iter()
            .zip(keep)
            .filter_map(|(p, k)| k.then_some(p))
            .collect();
        let kept = if summarizing() {
            absorb(distinct)
        } else {
            distinct
        };
        kept.into_iter()
            .reduce(|acc, p| PathType::Union(Box::new(acc), Box::new(p)))
            .unwrap_or(PathType::Zero)
    }

    /// The alternatives of a union spine, without `⊥`, by reference.
    fn leaves<'a>(&'a self, out: &mut Vec<&'a PathType>) {
        match self {
            PathType::Union(a, b) => {
                a.leaves(out);
                b.leaves(out);
            }
            PathType::Zero => {}
            other => out.push(other),
        }
    }

    /// Greatest lower bound. Combines two path fragments — used by `Concat`
    /// in the checker. The implementation walks both shapes structurally and
    /// uses the schema to refine the descriptors at each shared node
    /// position.
    pub fn meet(schema: &Schema, p1: &PathType, p2: &PathType) -> PathType {
        match (p1, p2) {
            (PathType::Zero, _) | (_, PathType::Zero) => PathType::Zero,

            (PathType::Node(n1), PathType::Node(n2)) => {
                let met = VariableType::Node(DescriptorType::meet(&n1.desc, &n2.desc));
                let nodes = VariableType::refine_to_nodes(schema, &met);
                PathType::union_from_list(
                    nodes
                        .into_iter()
                        .filter_map(node_descriptor)
                        .map(PathType::node)
                        .collect(),
                )
            }

            (PathType::Edge(p1_edge), PathType::Node(n2)) => {
                let met = VariableType::Node(DescriptorType::meet(&p1_edge.n2.desc, &n2.desc));
                let nodes = VariableType::refine_to_nodes(schema, &met);
                PathType::union_from_list(
                    nodes
                        .into_iter()
                        .filter_map(node_descriptor)
                        .map(|d| {
                            PathType::Edge(EdgePathType {
                                p1: Rc::clone(&p1_edge.p1),
                                n2: NodePathType::new(d),
                            })
                        })
                        .collect(),
                )
            }

            (_, PathType::Edge(p2_edge)) => {
                PathType::extend(PathType::meet(schema, p1, &p2_edge.p1), &p2_edge.n2)
            }

            // A union on the right: meet the whole left side with each
            // alternative, and merge once. Pairing every left alternative
            // with every right one rebuilt the right chain once per left
            // alternative; meeting the whole left side lets the arm above
            // walk each right chain once, merging the left alternatives at
            // every step on the way down.
            (_, PathType::Union(..)) => {
                let mut right = Vec::new();
                p2.leaves(&mut right);
                let out = right
                    .into_iter()
                    .map(|b| PathType::meet(schema, p1, b))
                    .filter(|m| !m.is_unsatisfiable())
                    .collect();
                PathType::union_from_list(out)
            }

            // A union on the left, a node on the right (a right `Edge` took
            // the arm above). Each alternative's last node meets the node
            // and is refined against the schema; alternatives that end on
            // the same node type share that refinement, so it is computed
            // once per distinct last node rather than once per alternative.
            (PathType::Union(..), PathType::Node(n2)) => {
                let mut left = Vec::new();
                p1.leaves(&mut left);
                let mut refined: FastMap<&NodePathType, Vec<NodePathType>> = FastMap::default();
                let mut out = Vec::new();
                for a in left {
                    let last = match a {
                        PathType::Node(n) => n,
                        PathType::Edge(e) => &e.n2,
                        _ => unreachable!("leaves are chains"),
                    };
                    let nodes = refined.entry(last).or_insert_with(|| {
                        let met = VariableType::Node(DescriptorType::meet(&last.desc, &n2.desc));
                        VariableType::refine_to_nodes(schema, &met)
                            .into_iter()
                            .filter_map(node_descriptor)
                            .map(NodePathType::new)
                            .collect()
                    });
                    for n in nodes.iter() {
                        let m = match a {
                            PathType::Edge(e) => PathType::Edge(EdgePathType {
                                p1: Rc::clone(&e.p1),
                                n2: n.clone(),
                            }),
                            _ => PathType::Node(n.clone()),
                        };
                        if !m.is_unsatisfiable() {
                            out.push(m);
                        }
                    }
                }
                PathType::union_from_list(out)
            }
        }
    }
}

/// `(fst, lst, len)` of a chain: all the checker reads of it.
type Summary<'a> = (&'a NodePathType, &'a NodePathType, usize);

thread_local! {
    static SUMMARIZE: Cell<bool> = const { Cell::new(true) };
}

fn summarizing() -> bool {
    SUMMARIZE.with(Cell::get)
}

/// Run `f` with path summaries off: alternatives are merged only when
/// structurally equal, and an `Edge` may sit on a union. This is the
/// checker before summaries, kept as the baseline a differential test
/// compares verdicts against. Thread-local, so a test that uses it cannot
/// change the checker under the tests running beside it.
pub fn with_full_paths<R>(f: impl FnOnce() -> R) -> R {
    let prev = SUMMARIZE.with(|c| c.replace(false));
    let r = f();
    SUMMARIZE.with(|c| c.set(prev));
    r
}

/// The node types a variable type can land on, left to right.
fn landing_nodes<'a>(t: &'a VariableType, out: &mut Vec<&'a DescriptorType>) {
    match t {
        VariableType::Node(d) => out.push(d),
        VariableType::Union(a, b) => {
            landing_nodes(a, out);
            landing_nodes(b, out);
        }
        VariableType::Group(inner, _) => landing_nodes(inner, out),
        // An edge, a null, a path, a scalar or ⊥ is not a node to land
        // on, so there is no path to build.
        _ => {}
    }
}

/// Node equality, by address first: alternatives that share a prefix
/// share its first node.
fn same_node(a: &NodePathType, b: &NodePathType) -> bool {
    Rc::ptr_eq(&a.desc, &b.desc) || a == b
}

/// A summary with its hash, so equal summaries are found by lookup.
type Keyed<'a> = (Summary<'a>, u64);

fn keyed(s: Summary<'_>) -> Keyed<'_> {
    let mut h = WordHasher::default();
    s.0.hash(&mut h);
    s.1.hash(&mut h);
    h.write_usize(s.2);
    let digest = h.finish();
    (s, digest)
}

/// The distinct alternatives of one or more union spines.
///
/// Summarised alternatives are bucketed by the hash of their summary, so
/// adding `n` alternatives costs `n` hashes and the comparisons within a
/// bucket. A linear scan made every union `n²` deep comparisons, which at
/// the hundreds of alternatives a `★`-heavy schema produces was most of
/// the checker's time. Alternatives without a summary (an `Edge` on a
/// union, or everything under [`with_full_paths`]) are compared
/// structurally, among themselves.
struct Alternatives<'a> {
    items: Vec<(&'a PathType, Option<Keyed<'a>>)>,
    by_summary: FastMap<u64, Vec<usize>>,
    unsummarized: Vec<usize>,
    summarize: bool,
}

impl<'a> Alternatives<'a> {
    fn new() -> Self {
        Alternatives {
            items: Vec::new(),
            by_summary: FastMap::default(),
            unsummarized: Vec::new(),
            summarize: summarizing(),
        }
    }

    fn holds(&self, p: &PathType, k: &Option<Keyed<'_>>) -> bool {
        match k {
            Some((a, digest)) => self.by_summary.get(digest).is_some_and(|ix| {
                ix.iter().any(|&i| {
                    let (q, kq) = &self.items[i];
                    let (b, _) = kq.as_ref().expect("bucketed items are summarised");
                    a.2 == b.2
                        && same_node(a.1, b.1)
                        && same_node(a.0, b.0)
                        && q.is_unsatisfiable() == p.is_unsatisfiable()
                })
            }),
            None => self.unsummarized.iter().any(|&i| self.items[i].0 == p),
        }
    }

    fn add(&mut self, p: &'a PathType) {
        match p {
            PathType::Union(a, b) => {
                self.add(a);
                self.add(b);
            }
            PathType::Zero => {}
            other => {
                let k = if self.summarize {
                    other.chain_key().map(keyed)
                } else {
                    None
                };
                if !self.holds(other, &k) {
                    let i = self.items.len();
                    match &k {
                        Some((_, digest)) => self.by_summary.entry(*digest).or_default().push(i),
                        None => self.unsummarized.push(i),
                    }
                    self.items.push((other, k));
                }
            }
        }
    }
}

/// Drop every alternative that a satisfiable alternative kept beside it
/// subsumes: same length, and a first and a last node type each at least
/// as precise as the kept one's (`⊑`, [`DescriptorType::prec`]).
///
/// The checker reads a chain only through its summary and whether it is
/// satisfiable, so an alternative `B` subsumed by a satisfiable `A` adds
/// nothing a verdict can see. A union is empty when every alternative
/// is, and emptiness is antimonotone in precision (`pathTypePrec_empty`
/// in the Lean development), so `empty(A)` implies `empty(B)`: the union
/// with `B` is empty exactly when the union without it is. The meet that
/// later extends either one is monotone in precision (the static gradual
/// guarantee), so the same holds of everything derived from them. `A`
/// must be satisfiable because its interior is not part of its summary.
///
/// Under `★` labels this is what keeps a path type small. A step lands on
/// every node type whose descriptor admits it, and the meet of two such
/// types is again a type, more precise than both: without the cut, one
/// pattern of IC14 carried 131 distinct first nodes by 107 distinct last
/// ones, nearly all of them such meets.
///
/// Greedy and order-preserving: a new alternative is dropped if a kept
/// one subsumes it, and otherwise evicts the kept ones it subsumes.
/// Every dropped alternative stays below a kept one, by transitivity.
fn absorb(alts: Vec<PathType>) -> Vec<PathType> {
    let mut prec_memo: FastMap<(*const DescriptorType, *const DescriptorType), bool> =
        FastMap::default();
    let mut prec = |a: &NodePathType, b: &NodePathType| -> bool {
        if Rc::ptr_eq(&a.desc, &b.desc) {
            return true;
        }
        *prec_memo
            .entry((Rc::as_ptr(&a.desc), Rc::as_ptr(&b.desc)))
            .or_insert_with(|| a.desc.prec(&b.desc))
    };
    // Per alternative: its summary, if it has one, and whether it can
    // subsume (is satisfiable).
    let info: Vec<(Option<Summary<'_>>, bool)> = alts
        .iter()
        .map(|p| (p.chain_key(), !p.is_unsatisfiable()))
        .collect();
    let last = |j: usize| info[j].0.expect("kept alternatives are summarised").1;
    let mut alive = vec![true; alts.len()];
    // The kept summarised alternatives, by length, grouped by first node:
    // a new alternative is compared only with the groups whose first node
    // is comparable to its own, and there are few distinct first nodes.
    let mut kept: FastMap<usize, Vec<(&NodePathType, Vec<usize>)>> = FastMap::default();
    for (i, (key, sat)) in info.iter().enumerate() {
        let Some((f, l, n)) = *key else { continue };
        let groups = kept.entry(n).or_default();
        let subsumed = groups
            .iter()
            .any(|(fj, ids)| prec(f, fj) && ids.iter().any(|&j| info[j].1 && prec(l, last(j))));
        if subsumed {
            alive[i] = false;
            continue;
        }
        if *sat {
            for (fj, ids) in groups.iter_mut() {
                if prec(fj, f) {
                    ids.retain(|&j| {
                        let gone = prec(last(j), l);
                        if gone {
                            alive[j] = false;
                        }
                        !gone
                    });
                }
            }
            groups.retain(|(_, ids)| !ids.is_empty());
        }
        match groups
            .iter_mut()
            .find(|(fj, _)| Rc::ptr_eq(&fj.desc, &f.desc))
        {
            Some((_, ids)) => ids.push(i),
            None => groups.push((f, vec![i])),
        }
    }
    drop(kept);
    drop(info);
    alts.into_iter()
        .zip(alive)
        .filter_map(|(p, a)| a.then_some(p))
        .collect()
}

/// `⌊·⌋nf` — send a path type that describes nothing to `⊥`.
///
/// Every cons the meet builds goes through this. Without it a `Concat`
/// whose prefix is dead produces a live-looking `Edge` wrapped around a
/// `⊥`, so `is_unsatisfiable` and `== Zero` disagree on a type the system
/// derives. Normalising here is what lets emptiness of a path type be
/// read off its shape, and what turns the emptiness theorem into a
/// two-line corollary of soundness instead of a separate induction.
fn nf(p: PathType) -> PathType {
    if p.is_unsatisfiable() {
        PathType::Zero
    } else {
        p
    }
}

fn directed_edge_to_path(left: &VariableType, right: &VariableType, dir: EdgeDir) -> PathType {
    let left_desc = match left {
        VariableType::Node(d) => d.clone(),
        _ => return PathType::Zero,
    };
    let right_desc = match right {
        VariableType::Node(d) => d.clone(),
        _ => return PathType::Zero,
    };

    let forward = PathType::Edge(EdgePathType {
        p1: Rc::new(PathType::node(left_desc.clone())),
        n2: NodePathType::new(right_desc.clone()),
    });
    let reversed = PathType::Edge(EdgePathType {
        p1: Rc::new(PathType::node(right_desc)),
        n2: NodePathType::new(left_desc),
    });

    match dir {
        EdgeDir::Right => forward,
        EdgeDir::Left => reversed,
        EdgeDir::Any | EdgeDir::None => PathType::union(forward, reversed),
    }
}

fn node_descriptor(v: VariableType) -> Option<DescriptorType> {
    match v {
        VariableType::Node(d) => Some(d),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::typing::label_type::LabelType;
    use crate::typing::property_type::PropertyType;

    // is_unsatisfiable — bottom check for paths.
    #[test]
    fn test_zero_is_unsatisfiable() {
        assert!(PathType::Zero.is_unsatisfiable());
    }
    #[test]
    fn test_node_unsat_iff_descriptor_empty() {
        let empty_d = DescriptorType::new(LabelType::Star, PropertyType::Zero);
        assert!(PathType::node(empty_d).is_unsatisfiable());
        assert!(!PathType::node(DescriptorType::star()).is_unsatisfiable());
    }
    #[test]
    fn test_union_unsat_iff_both_unsat() {
        // Different from `is_empty` (which uses OR for length min) —
        // `is_unsatisfiable` uses AND for Union.
        let n = || PathType::node(DescriptorType::star());
        assert!(
            PathType::Union(Box::new(PathType::Zero), Box::new(PathType::Zero)).is_unsatisfiable()
        );
        assert!(!PathType::Union(Box::new(PathType::Zero), Box::new(n())).is_unsatisfiable());
        assert!(!PathType::Union(Box::new(n()), Box::new(PathType::Zero)).is_unsatisfiable());
    }

    // union — Zero is identity for join.
    #[test]
    fn test_union_drops_left_zero() {
        let n = PathType::node(DescriptorType::star());
        assert_eq!(PathType::union(PathType::Zero, n.clone()), n);
    }
    #[test]
    fn test_union_drops_right_zero() {
        let n = PathType::node(DescriptorType::star());
        assert_eq!(PathType::union(n.clone(), PathType::Zero), n);
    }
}
