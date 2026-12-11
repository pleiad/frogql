//! precision_sweep — the type checker under schemas of decreasing precision.
//!
//! The LDBC benchmark checks every query against the schema inferred from
//! the data, which is fully precise. This tool asks what the checker costs,
//! and what it still catches, when that schema loses precision, in the style
//! of Grift's evaluation (Kuhlenschmidt, Almahallawi and Siek, PLDI 2019):
//! the same programs under configurations sampled at increasing shares of
//! imprecise annotations.
//!
//!   precision_sweep <db.gdb> --out <dir>
//!       [--queries-dir bench/ldbc-queries] [--params-dir <dir>]
//!       [--mutants bench/precision/mutants.toml]
//!       [--levels 0,10,20,...,100] [--samples 10] [--first-sample 0]
//!       [--iters 21] [--seed 1] [--ics 1,2,...] [--verify-upto 40]
//!       [--dump-schemas]
//!
//! **The baseline** is `infer_simple_schema` run on the database now, not
//! the DEFAULT persisted in its catalog, so a `.gdb` written by an older
//! binary cannot hand the sweep a stale, partly open schema.
//!
//! **A site** is one place of that schema that can lose precision, in the
//! three ways the calculus has: a label becomes `★`, a property type becomes
//! `★`, a closed record becomes open. A node type's sites belong to the node
//! type, not to each copy of it: an edge entry carries its endpoints in
//! full, and blurring `Person` blurs it at every endpoint too, so the schema
//! never describes one node type two ways. An edge entry's own sites (its
//! label, its properties, its record) are its own. `sites.txt` lists them.
//!
//! **A configuration** blurs `k` sites drawn uniformly without replacement,
//! `k = round(level · N / 100)`, from a generator seeded by `(seed, level,
//! sample)` alone, so a run repeats exactly and any part of it can run on
//! its own: `--levels 80 --first-sample 3 --samples 1` draws the same sites
//! as sample 3 of a full run. `bench/precision/run.sh` uses that to run one
//! process per configuration in parallel. Levels 0 and 100 have one
//! configuration each, sample 0: every draw is the same set.
//!
//! **What is measured**, per configuration:
//!
//! - `sweep.csv` — every implemented IC template with every parameter row:
//!   the checker alone (a fresh `Typechecker` and `check_query` on the
//!   elaborated query, as `compile_parsed` runs it), median of `--iters`
//!   runs, and its verdict. The query is parsed and elaborated once;
//!   elaboration does not read the schema.
//! - `mutants.csv` — each mutant of `--mutants` (an IC template with one
//!   injected error of the classes of the article's §2.2), on its template's
//!   first parameter row: verdict and warnings, and whether that counts as
//!   caught (rejected, proven empty, or warned about).
//!
//! **Path summaries are checked against full paths** at every level up
//! to `--verify-upto`: each instance's and each mutant's verdict, warning
//! count and first message are recomputed under `with_full_paths` and any
//! disagreement is printed. Above that level full paths grow exponentially, which is why
//! the checker summarises them.
//!
//! The runtime is not involved: froGQL never reads the schema while it
//! evaluates, so imprecision cannot change what evaluation costs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Deserialize;

use frogql::elaborate::elaborate_query;
use frogql::parser::parse_query;
use frogql::store::lazy::LazyGraphStore;
use frogql::syntax::query::Query;
use frogql::typing::checker::Typechecker;
use frogql::typing::descriptor_type::DescriptorType;
use frogql::typing::inference::infer_simple_schema;
use frogql::typing::label_type::LabelType;
use frogql::typing::path_type::{with_full_paths, PathType};
use frogql::typing::property_type::PropertyType;
use frogql::typing::simple_type::SimpleType;
use frogql::typing::variable_type::{Schema, VariableType};

// ------------------------------------------------------------------ inputs ---

/// The fields of `bench/ldbc-queries/ic<n>.toml` this tool reads; the rest
/// (spec URL, divergences, ...) is ignored.
#[derive(Deserialize)]
struct IcToml {
    id: u32,
    status: String,
    params_file: Option<String>,
    param_types: Option<Vec<String>>,
    query: Option<String>,
}

struct Template {
    id: u32,
    text: String,
    /// One rendered query per parameter row.
    rows: Vec<String>,
}

#[derive(Deserialize)]
struct MutantFile {
    mutant: Vec<Mutant>,
}

/// One injected error: the IC template with the first occurrence of `find`
/// replaced by `replace`. `find` must occur, or the run stops: a mutation
/// that silently did not apply would count as a miss.
#[derive(Deserialize, Clone)]
struct Mutant {
    ic: u32,
    class: String,
    find: String,
    replace: String,
    /// `error` (the checker must reject it) or `empty` (it must prove the
    /// query, or the subquery that holds the error, empty).
    expect: String,
    #[allow(dead_code)]
    note: Option<String>,
}

fn load_templates(queries_dir: &Path, params_dir: &Path, ics: &Option<Vec<u32>>) -> Vec<Template> {
    let mut out = Vec::new();
    for entry in fs::read_dir(queries_dir)
        .unwrap_or_else(|e| die(&format!("{}: {e}", queries_dir.display())))
    {
        let p = entry.unwrap().path();
        if p.extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        let raw = fs::read_to_string(&p).unwrap();
        let t: IcToml =
            toml::from_str(&raw).unwrap_or_else(|e| die(&format!("{}: {e}", p.display())));
        if t.status != "implemented" {
            continue;
        }
        if let Some(ics) = ics {
            if !ics.contains(&t.id) {
                continue;
            }
        }
        let text = t.query.unwrap();
        let params = params_dir.join(t.params_file.unwrap());
        let raw = fs::read_to_string(&params)
            .unwrap_or_else(|e| die(&format!("{}: {e}", params.display())));
        let mut lines = raw.lines();
        let header: Vec<String> = lines
            .next()
            .unwrap()
            .split('|')
            .map(str::to_string)
            .collect();
        let types = t.param_types.unwrap_or_default();
        let rows = lines
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let vals: Vec<&str> = l.split('|').collect();
                substitute(&text, &header, &vals, &types)
            })
            .collect();
        out.push(Template {
            id: t.id,
            text,
            rows,
        });
    }
    out.sort_by_key(|t| t.id);
    out
}

/// `{col}` → the row's value, quoted when the column is a string; the same
/// rule as `ldbc_bench`.
fn substitute(template: &str, header: &[String], row: &[&str], types: &[String]) -> String {
    let mut out = template.to_string();
    for (i, (h, v)) in header.iter().zip(row).enumerate() {
        let v = if types.get(i).map(String::as_str) == Some("string") {
            format!("'{v}'")
        } else {
            v.to_string()
        };
        out = out.replace(&format!("{{{h}}}"), &v);
    }
    out
}

// ------------------------------------------------------------------- sites ---

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
enum Owner {
    /// A node type, keyed by its label as the schema prints it.
    Node(String),
    /// An edge entry, by its position in the schema.
    Edge(usize),
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum What {
    Label,
    Prop(String),
    Open,
}

type Site = (Owner, What);

fn node_key(d: &DescriptorType) -> String {
    d.label.to_string()
}

fn record_sites(owner: &Owner, d: &DescriptorType, out: &mut Vec<Site>) {
    out.push((owner.clone(), What::Label));
    match &d.props {
        PropertyType::Closed(m) => {
            for k in m.keys() {
                out.push((owner.clone(), What::Prop(k.clone())));
            }
            out.push((owner.clone(), What::Open));
        }
        PropertyType::Open(m) => {
            for k in m.keys() {
                out.push((owner.clone(), What::Prop(k.clone())));
            }
        }
        PropertyType::Zero => {}
    }
}

fn sites_of(schema: &Schema) -> Vec<Site> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for n in schema.nodes.iter() {
        if let VariableType::Node(d) = n {
            let key = node_key(d);
            if seen.insert(key.clone()) {
                record_sites(&Owner::Node(key), d, &mut out);
            }
        }
    }
    for (i, e) in schema.edges.iter().enumerate() {
        if let VariableType::EdgeDirectional { desc, .. }
        | VariableType::EdgeNonDirectional { desc, .. } = e
        {
            record_sites(&Owner::Edge(i), desc, &mut out);
        }
    }
    out
}

fn show_site((o, w): &Site) -> String {
    let o = match o {
        Owner::Node(k) => format!("node {k}"),
        Owner::Edge(i) => format!("edge #{i}"),
    };
    let w = match w {
        What::Label => "label".to_string(),
        What::Prop(k) => format!("property {k}"),
        What::Open => "record (open)".to_string(),
    };
    format!("{o}: {w}")
}

/// The blurred sites, grouped by owner.
type Blur = HashMap<Owner, Vec<What>>;

fn blur_descriptor(d: &DescriptorType, ws: &[What]) -> DescriptorType {
    let mut d = d.clone();
    for w in ws {
        match w {
            What::Label => d.label = LabelType::Star,
            What::Prop(k) => match &mut d.props {
                PropertyType::Open(m) | PropertyType::Closed(m) => {
                    if let Some(t) = m.get_mut(k) {
                        *t = SimpleType::Star;
                    }
                }
                PropertyType::Zero => {}
            },
            What::Open => {
                if let PropertyType::Closed(m) = &d.props {
                    d.props = PropertyType::Open(m.clone());
                }
            }
        }
    }
    d
}

/// A node type wherever it occurs: as an entry, or as an edge's endpoint.
fn blur_node(v: &VariableType, blur: &Blur) -> VariableType {
    match v {
        VariableType::Node(d) => match blur.get(&Owner::Node(node_key(d))) {
            Some(ws) => VariableType::Node(blur_descriptor(d, ws)),
            None => v.clone(),
        },
        VariableType::Union(a, b) => {
            VariableType::Union(Box::new(blur_node(a, blur)), Box::new(blur_node(b, blur)))
        }
        other => other.clone(),
    }
}

fn blur_schema(schema: &Schema, blur: &Blur) -> Schema {
    let nodes = schema.nodes.iter().map(|n| blur_node(n, blur)).collect();
    let edges = schema
        .edges
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let own = blur.get(&Owner::Edge(i)).map(Vec::as_slice).unwrap_or(&[]);
            match e {
                VariableType::EdgeDirectional { desc, left, right } => {
                    VariableType::EdgeDirectional {
                        desc: blur_descriptor(desc, own),
                        left: Box::new(blur_node(left, blur)),
                        right: Box::new(blur_node(right, blur)),
                    }
                }
                VariableType::EdgeNonDirectional { desc, left, right } => {
                    VariableType::EdgeNonDirectional {
                        desc: blur_descriptor(desc, own),
                        left: Box::new(blur_node(left, blur)),
                        right: Box::new(blur_node(right, blur)),
                    }
                }
                other => other.clone(),
            }
        })
        .collect();
    Schema::from_parts(nodes, edges)
}

// --------------------------------------------------------------------- rng ---

/// SplitMix64: enough for sampling, and no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// The generator for one configuration: a function of the seed, the
    /// level and the sample only, so a configuration does not depend on
    /// which others ran before it in the same process.
    fn for_config(seed: u64, level: u32, sample: usize) -> Rng {
        let mut r = Rng(seed);
        let a = r.next();
        let mut r = Rng(a ^ u64::from(level));
        let b = r.next();
        Rng(b ^ sample as u64)
    }

    /// `k` distinct indices out of `0..n`, by a partial Fisher–Yates.
    fn choose(&mut self, n: usize, k: usize) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..n).collect();
        for i in 0..k {
            let j = i + (self.next() % (n - i) as u64) as usize;
            idx.swap(i, j);
        }
        idx.truncate(k);
        idx
    }
}

// ------------------------------------------------------------------- check ---

struct Verdict {
    label: &'static str,
    warnings: usize,
    first_message: String,
    /// Alternatives in the query's path type: how far the unions a blurred
    /// schema introduces have multiplied.
    alts: usize,
}

fn alternatives(p: &PathType) -> usize {
    match p {
        PathType::Union(a, b) => alternatives(a) + alternatives(b),
        PathType::Zero => 0,
        _ => 1,
    }
}

fn check(schema: &Schema, q: &Query) -> Verdict {
    let mut tc = Typechecker::new(schema.clone());
    let r = tc.check_query(q);
    let label = if !r.ok {
        "rejected"
    } else if r.empty {
        "empty"
    } else {
        "ok"
    };
    let first_message = tc
        .errors
        .first()
        .or(tc.warnings.first())
        .map(|m| m.replace([';', '\n'], " "))
        .unwrap_or_default();
    Verdict {
        label,
        warnings: tc.warnings.len(),
        first_message,
        alts: alternatives(&r.path),
    }
}

/// Median of up to `iters` timed checks. Repetition stops once the runs so
/// far add up to a second: a check that slow is not one whose median
/// moves by noise, and 21 of them at a heavily blurred level would turn a
/// sweep of minutes into one of hours.
fn time_check(schema: &Schema, q: &Query, iters: usize) -> u128 {
    const BUDGET_NS: u128 = 1_000_000_000;
    let mut ts = Vec::with_capacity(iters);
    for _ in 0..iters {
        if ts.iter().sum::<u128>() >= BUDGET_NS {
            break;
        }
        let t = Instant::now();
        let mut tc = Typechecker::new(schema.clone());
        let r = tc.check_query(std::hint::black_box(q));
        ts.push(t.elapsed().as_nanos());
        drop(std::hint::black_box((r, tc)));
    }
    ts.sort_unstable();
    ts[ts.len() / 2]
}

fn elaborated(text: &str, what: &str) -> Query {
    let q =
        parse_query(text).unwrap_or_else(|e| die(&format!("{what} does not parse: {e}\n{text}")));
    elaborate_query(q)
}

// -------------------------------------------------------------------- main ---

fn die(msg: &str) -> ! {
    eprintln!("precision_sweep: {msg}");
    std::process::exit(1)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 || args[1] == "-h" || args[1] == "--help" {
        eprintln!("usage: precision_sweep <db.gdb> --out <dir> [--queries-dir d] [--params-dir d] [--mutants f] [--levels 0,10,...] [--samples n] [--first-sample n] [--iters n] [--seed n] [--ics 1,2,...] [--verify-upto level] [--dump-schemas]");
        std::process::exit(2);
    }
    let db = PathBuf::from(&args[1]);
    let mut out_dir: Option<PathBuf> = None;
    let mut queries_dir = PathBuf::from("bench/ldbc-queries");
    let mut params_dir =
        PathBuf::from("bench/data/substitution_parameters-sf0.1/substitution_parameters-sf0.1");
    let mut mutants_path = PathBuf::from("bench/precision/mutants.toml");
    let mut levels: Vec<u32> = (0..=10).map(|i| i * 10).collect();
    let mut samples = 10usize;
    let mut first_sample = 0usize;
    let mut iters = 21usize;
    let mut seed = 1u64;
    let mut ics: Option<Vec<u32>> = None;
    let mut dump_schemas = false;
    let mut verify_upto = 40u32;
    let mut i = 2;
    while i < args.len() {
        if args[i] == "--dump-schemas" {
            dump_schemas = true;
            i += 1;
            continue;
        }
        let v = args
            .get(i + 1)
            .cloned()
            .unwrap_or_else(|| die(&format!("{} needs a value", args[i])));
        match args[i].as_str() {
            "--out" => out_dir = Some(PathBuf::from(v)),
            "--queries-dir" => queries_dir = PathBuf::from(v),
            "--params-dir" => params_dir = PathBuf::from(v),
            "--mutants" => mutants_path = PathBuf::from(v),
            "--levels" => levels = v.split(',').map(|s| s.parse().unwrap()).collect(),
            "--samples" => samples = v.parse().unwrap(),
            "--first-sample" => first_sample = v.parse().unwrap(),
            "--iters" => iters = v.parse().unwrap(),
            "--seed" => seed = v.parse().unwrap(),
            "--ics" => ics = Some(v.split(',').map(|s| s.parse().unwrap()).collect()),
            "--verify-upto" => verify_upto = v.parse().unwrap(),
            other => die(&format!("unknown flag {other}")),
        }
        i += 2;
    }
    let out_dir = out_dir.unwrap_or_else(|| die("--out <dir> is required"));
    fs::create_dir_all(&out_dir).unwrap();

    // Baseline schema, inferred now.
    eprintln!("opening {} ...", db.display());
    let store =
        LazyGraphStore::open(&db).unwrap_or_else(|e| die(&format!("{}: {e}", db.display())));
    let t = Instant::now();
    let base = infer_simple_schema(&store);
    eprintln!(
        "inferred schema: {} node entries, {} edge entries ({:.1}s)",
        base.nodes.len(),
        base.edges.len(),
        t.elapsed().as_secs_f64()
    );
    let sites = sites_of(&base);
    let n = sites.len();
    {
        let mut f = fs::File::create(out_dir.join("sites.txt")).unwrap();
        writeln!(f, "# {n} sites of the inferred schema").unwrap();
        for s in &sites {
            writeln!(f, "{}", show_site(s)).unwrap();
        }
        let mut f = fs::File::create(out_dir.join("schema.txt")).unwrap();
        writeln!(f, "{}", frogql::typing::format::format_schema(&base)).unwrap();
    }
    eprintln!("{n} sites");

    // Workload.
    let templates = load_templates(&queries_dir, &params_dir, &ics);
    let instances: Vec<(u32, usize, Query)> = templates
        .iter()
        .flat_map(|t| {
            t.rows
                .iter()
                .enumerate()
                .map(move |(r, text)| (t.id, r, elaborated(text, &format!("IC{} row {r}", t.id))))
        })
        .collect();
    eprintln!(
        "{} templates, {} instances",
        templates.len(),
        instances.len()
    );

    // Mutants, on each template's first parameter row.
    let mutants: Vec<(Mutant, Query)> = if mutants_path.exists() {
        let raw = fs::read_to_string(&mutants_path).unwrap();
        let file: MutantFile = toml::from_str(&raw)
            .unwrap_or_else(|e| die(&format!("{}: {e}", mutants_path.display())));
        let by_id: BTreeMap<u32, &Template> = templates.iter().map(|t| (t.id, t)).collect();
        file.mutant
            .into_iter()
            .filter_map(|m| {
                let t = by_id.get(&m.ic)?;
                if !t.text.contains(&m.find) {
                    die(&format!(
                        "mutant IC{} {}: {:?} not in the template",
                        m.ic, m.class, m.find
                    ));
                }
                let mutated = t.text.replacen(&m.find, &m.replace, 1);
                // Render with the first row's values: substitute on the
                // mutated template, exactly as the row was rendered.
                let row0 = render_first_row(&templates, t.id, &mutated, &params_dir, &queries_dir);
                let q = elaborated(&row0, &format!("mutant IC{} {}", m.ic, m.class));
                Some((m, q))
            })
            .collect()
    } else {
        eprintln!(
            "no mutants file at {}; skipping detection",
            mutants_path.display()
        );
        Vec::new()
    };
    eprintln!("{} mutants", mutants.len());

    let mut sweep = fs::File::create(out_dir.join("sweep.csv")).unwrap();
    writeln!(
        sweep,
        "level;sample;blurred;query;row;check_ns;verdict;warnings;path_alts"
    )
    .unwrap();
    let mut mcsv = fs::File::create(out_dir.join("mutants.csv")).unwrap();
    writeln!(
        mcsv,
        "level;sample;blurred;ic;class;expect;verdict;warnings;caught;check_ns;message"
    )
    .unwrap();

    for &level in &levels {
        let k = ((level as f64) * (n as f64) / 100.0).round() as usize;
        let k = k.min(n);
        let configs = if k == 0 || k == n {
            0..usize::from(first_sample == 0)
        } else {
            first_sample..first_sample + samples
        };
        for sample in configs {
            let chosen = Rng::for_config(seed, level, sample).choose(n, k);
            let mut blur: Blur = HashMap::new();
            for &j in &chosen {
                let (o, w) = sites[j].clone();
                blur.entry(o).or_default().push(w);
            }
            let schema = blur_schema(&base, &blur);
            if dump_schemas {
                let mut f =
                    fs::File::create(out_dir.join(format!("schema-{level}-{sample}.txt"))).unwrap();
                writeln!(f, "{}", frogql::typing::format::format_schema(&schema)).unwrap();
            }
            let t = Instant::now();
            let mut verdicts: BTreeMap<&str, usize> = BTreeMap::new();
            let mut disagree = 0usize;
            for (ic, row, q) in &instances {
                let v = check(&schema, q);
                if level <= verify_upto {
                    let full = with_full_paths(|| check(&schema, q));
                    if (full.label, full.warnings, &full.first_message)
                        != (v.label, v.warnings, &v.first_message)
                    {
                        disagree += 1;
                        eprintln!(
                            "  DISAGREE IC{ic} row {row}: summary {} / full paths {}",
                            v.label, full.label
                        );
                    }
                }
                let ns = time_check(&schema, q, iters);
                *verdicts.entry(v.label).or_default() += 1;
                writeln!(
                    sweep,
                    "{level};{sample};{k};IC{ic};{row};{ns};{};{};{}",
                    v.label, v.warnings, v.alts
                )
                .unwrap();
            }
            let mut caught = 0;
            let mut mutant_disagree = 0usize;
            for (m, q) in &mutants {
                let v = check(&schema, q);
                if level <= verify_upto {
                    let full = with_full_paths(|| check(&schema, q));
                    if (full.label, full.warnings, &full.first_message)
                        != (v.label, v.warnings, &v.first_message)
                    {
                        mutant_disagree += 1;
                        eprintln!(
                            "  DISAGREE mutant IC{} {}: summary {} / full paths {}",
                            m.ic, m.class, v.label, full.label
                        );
                    }
                }
                let ns = time_check(&schema, q, iters.min(5));
                let hit = v.label != "ok" || v.warnings > 0;
                caught += hit as usize;
                writeln!(
                    mcsv,
                    "{level};{sample};{k};IC{};{};{};{};{};{};{ns};{}",
                    m.ic, m.class, m.expect, v.label, v.warnings, hit as u8, v.first_message
                )
                .unwrap();
            }
            let verified = if level <= verify_upto {
                format!(
                    ", summary = full paths on {}/{} (mutants {}/{})",
                    instances.len() - disagree,
                    instances.len(),
                    mutants.len() - mutant_disagree,
                    mutants.len()
                )
            } else {
                String::new()
            };
            eprintln!(
                "level {level:>3}% sample {sample} ({k}/{n} sites): {verdicts:?}{verified}, mutants caught {caught}/{} [{:.1}s]",
                mutants.len(),
                t.elapsed().as_secs_f64()
            );
        }
    }
    eprintln!("wrote {}", out_dir.display());
}

/// The first parameter row of IC `id`, rendered into `template`.
fn render_first_row(
    _templates: &[Template],
    id: u32,
    template: &str,
    params_dir: &Path,
    queries_dir: &Path,
) -> String {
    let raw = fs::read_to_string(queries_dir.join(format!("ic{id}.toml"))).unwrap();
    let t: IcToml = toml::from_str(&raw).unwrap();
    let params = params_dir.join(t.params_file.unwrap());
    let raw = fs::read_to_string(&params).unwrap();
    let mut lines = raw.lines();
    let header: Vec<String> = lines
        .next()
        .unwrap()
        .split('|')
        .map(str::to_string)
        .collect();
    let row: Vec<&str> = lines
        .find(|l| !l.trim().is_empty())
        .unwrap()
        .split('|')
        .collect();
    substitute(template, &header, &row, &t.param_types.unwrap_or_default())
}
