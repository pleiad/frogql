//! Interactive GQL REPL (like sqlite3 but for graphs).
//!
//! Usage:
//!   frogql <database.gdb> [--no-typecheck]                          # open existing
//!   frogql <database.gdb> --import-csv <dir> [--no-typecheck]       # create from CSV (spanner_import_config.json)
//!   frogql <database.gdb> --import-ldbc-csv <dir> [--no-typecheck]  # create from LDBC SNB CsvBasic dataset
//!   frogql <database.gdb> --import-json <file> [--no-typecheck]     # create from JSON
//!   frogql --serve <database.gdb> [--port N]                    # open it in a browser
//!   frogql --help | --version
//!
//! `--no-auto-indexes` is CLI sugar for `FROGQL_DISABLE_AUTO_INDEXES=1`
//! (see `docs/modes-options.md`): it skips the secondary-index auto-build
//! at open, trading query acceleration for open latency and RSS.
//! `--auto-indexes <both|hash|btree|none>` is the finer control, sugar for
//! `FROGQL_AUTO_INDEX_KINDS`: the two kinds serve different predicates
//! (`hash` for `=`, `btree` for ranges and ORDER BY) and cost about the
//! same to hold, so a workload of pure equality can decline half the
//! memory without losing a lookup.

use std::env;
use std::io::{IsTerminal, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use rustyline::DefaultEditor;

use frogql::model::csv_loader;
use frogql::model::graph::MemoryGraphStore;
use frogql::model::graph_access::GraphAccess;
use frogql::model::value::PathValue;
use frogql::parser::parse_statement;
use frogql::runtime::catalog::ValidationStatus;
use frogql::runtime::engine::Runtime;
use frogql::runtime::result::{IntermediateResult, QueryResult};
use frogql::store::lazy::LazyGraphStore;
use frogql::syntax::statement::{Statement, TypeElement};
use frogql::typing::descriptor_type::DescriptorType;
use frogql::typing::format::NodeTypeNames;
use frogql::typing::inference::infer_simple_schema;
use frogql::typing::label_type::LabelType;
use frogql::typing::property_type::PropertyType;
use frogql::typing::simple_type::SimpleType;
use frogql::typing::validate::{validate_against_data, ElementKind, ValidationReport};
use frogql::typing::variable_type::{Schema, VariableType};

/// The usage block, shared by `--help` (stdout, exit 0) and the
/// no-arguments error (stderr, exit 1).
fn usage(prog: &str) -> String {
    format!(
        "Usage:
  {prog} <database.gdb> [--no-typecheck]                          # open existing
  {prog} <database.gdb> --import-csv <dir> [--no-typecheck]       # create from CSV (spanner_import_config.json)
  {prog} <database.gdb> --import-ldbc-csv <dir> [--no-typecheck]  # create from LDBC SNB CsvBasic dataset
  {prog} <database.gdb> --import-json <file> [--no-typecheck]     # create from JSON
  {prog} --serve <database.gdb> [--port N]                        # open it in a browser

A database that does not exist yet is created empty, sqlite3-style.

Options:
  --serve             serve the browser explorer with this database loaded,
                      on 127.0.0.1 (default port 8777). Needs the wasm
                      package; the error says how to build it
  --port <n>          port for --serve (default 8777)
  --explorer-pkg <d>  where the explorer's wasm package lives
  --no-typecheck      skip the typechecker for this session (default: on)
  --no-auto-indexes   skip the secondary-index auto-build at open (default: on)
  --auto-indexes <k>  which kinds to auto-build: both (default), hash, btree, none
                      hash serves `=`; btree serves ranges and ORDER BY
  -h, --help          print this help and exit
  -V, --version       print the version and exit"
    )
}

// In a subdirectory, not `src/bin/serve.rs`: cargo auto-discovers every
// `src/bin/*.rs` as its own binary, and this one has no `main`. A
// directory without `main.rs` is not a target, so it stays what it is —
// a module of the REPL binary.
#[path = "serve/mod.rs"]
mod serve;

fn main() {
    let mut args: Vec<String> = env::args().collect();

    // The binary name as invoked, so the usage block reads `frogql ...`
    // rather than the installer's absolute path.
    let prog = args
        .first()
        .and_then(|a| Path::new(a).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("frogql")
        .to_string();

    // `--version` / `--help` answer and exit before anything touches the
    // filesystem. Without this they fell through to the positional dispatch
    // below and were taken as the database path — and since the open is
    // create-on-open (sqlite3-style), `frogql --version` created a database
    // file literally named `--version` in the working directory.
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("frogql {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", usage(&prog));
        return;
    }

    // Strip the mode flags so positional dispatch below stays simple.
    let typecheck = !args.iter().any(|a| a == "--no-typecheck");
    args.retain(|a| a != "--no-typecheck");

    // `--no-auto-indexes` is sugar for the env var the store already reads
    // (`store/lazy.rs`), set before the open below so it takes effect. The
    // env var stays the single source of truth: every kill switch in the
    // engine is env-driven so a differential test can A/B one flag without
    // a rebuild.
    // `--serve` takes over entirely: it never opens the database in this
    // process, it hands the bytes to a browser that opens its own copy.
    if let Some(i) = args.iter().position(|a| a == "--serve") {
        let take_after = |flag: &str| -> Option<String> {
            args.iter()
                .position(|a| a == flag)
                .and_then(|j| args.get(j + 1).cloned())
        };
        let port: u16 = take_after("--port")
            .and_then(|p| p.parse().ok())
            .unwrap_or(8777);
        let pkg = take_after("--explorer-pkg");
        // The database is the positional argument, wherever it sits
        // relative to the flags.
        let flags: std::collections::HashSet<String> = [
            "--serve".into(),
            "--port".into(),
            "--explorer-pkg".into(),
            port.to_string(),
            pkg.clone().unwrap_or_default(),
        ]
        .into_iter()
        .collect();
        let db = args[1..]
            .iter()
            .find(|a| !a.starts_with("--") && !flags.contains(*a));
        let Some(db) = db else {
            eprintln!("usage: {prog} --serve <database.gdb> [--port N] [--explorer-pkg <dir>]");
            std::process::exit(2);
        };
        let db = Path::new(db);
        if !db.is_file() {
            eprintln!("error: {} does not exist", db.display());
            std::process::exit(2);
        }
        let _ = i;
        if let Err(e) = serve::serve(db, port, pkg.as_deref().map(Path::new)) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let auto_indexes = !args.iter().any(|a| a == "--no-auto-indexes");
    args.retain(|a| a != "--no-auto-indexes");
    if !auto_indexes {
        env::set_var("FROGQL_DISABLE_AUTO_INDEXES", "1");
    }

    // `--auto-indexes <kinds>`: same env-var-is-the-source-of-truth rule as
    // above, so a differential run can A/B it without a rebuild.
    if let Some(i) = args.iter().position(|a| a == "--auto-indexes") {
        match args.get(i + 1) {
            Some(kinds) => {
                let kinds = kinds.clone();
                env::set_var("FROGQL_AUTO_INDEX_KINDS", &kinds);
                args.drain(i..=i + 1);
            }
            None => {
                eprintln!("error: --auto-indexes needs one of both|hash|btree|none");
                std::process::exit(2);
            }
        }
    }

    if args.len() < 2 {
        eprintln!("{}", usage(&prog));
        std::process::exit(1);
    }

    // Same trap as `--version`: any unrecognised flag in the path position
    // would otherwise be created as a database file named after the flag.
    if args[1].starts_with('-') {
        eprintln!("Unknown option: {}", args[1]);
        eprintln!();
        eprintln!("{}", usage(&prog));
        std::process::exit(2);
    }

    let db_path = Path::new(&args[1]);

    // Import if requested
    let creating_fresh = if args.len() >= 4 {
        let mode = &args[2];
        let source = &args[3];
        import(db_path, mode, source);
        false
    } else {
        // SQLite-style: opening a path that doesn't exist creates an
        // empty database. The user can then INSERT and `.save`.
        !db_path.exists()
    };
    if creating_fresh {
        eprintln!("creating new database: {}", db_path.display());
    }

    // Open
    eprintln!("Opening {}...", db_path.display());
    let t0 = Instant::now();
    // Reported, not panicked: the commonest reason to land here is a
    // database written by a newer build, and a backtrace helps nobody
    // read the version message it already carries.
    let store = match LazyGraphStore::open_or_create(db_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cannot open {}: {e}", db_path.display());
            std::process::exit(1);
        }
    };
    eprintln!(
        "Loaded {} nodes, {} edges in {:.2}s",
        store.node_count(),
        store.edge_count(),
        t0.elapsed().as_secs_f64()
    );
    eprintln!("Typechecker: {}", if typecheck { "on" } else { "off" });
    eprintln!(
        "Secondary indexes: {}",
        if !auto_indexes {
            "off (--no-auto-indexes)".to_string()
        } else {
            // Report what was actually built, not what was asked for: an
            // unrecognised kinds value falls back to both, and a run that
            // names the requested setting would misreport it.
            match frogql::store::secondary_index::auto_index_kinds() {
                (true, true) => "auto-built (hash + btree)".to_string(),
                (true, false) => "auto-built (hash only)".to_string(),
                (false, true) => "auto-built (btree only)".to_string(),
                (false, false) => "off (--auto-indexes none)".to_string(),
            }
        }
    );
    match store.catalog().active_name() {
        Some(name) => eprintln!("Active GRAPH TYPE: {name}."),
        None => eprintln!("Active GRAPH TYPE: (none — schema-permissive)."),
    }
    eprintln!("Type a GQL query, '.help' for meta-commands, or '.quit' to exit.");
    eprintln!();

    let rt = Runtime::new(&store);

    // Ctrl-C stops the running query, not the session.
    //
    // rustyline handles ^C while it is reading the prompt (it returns
    // `Interrupted`), but during a query nothing is reading the terminal
    // and the default disposition takes the process down — which on a
    // database that costs two and a half minutes to open is the whole
    // session. Registering the flag replaces that disposition, so the
    // signal now sets a bool the search consults on its amortised
    // schedule. An interrupted query yields a *partial* result, so the
    // loop below discards it and says so rather than printing rows that
    // look like an answer.
    let interrupt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    match signal_hook::flag::register(signal_hook::consts::SIGINT, interrupt.clone()) {
        Ok(_) => rt.set_cancel_flag(Some(interrupt.clone())),
        // Nothing here is worth failing to open a database over; the
        // session simply keeps the default disposition.
        Err(e) => eprintln!("warning: Ctrl-C will not stop a running query ({e})"),
    }

    // Build the LTJ TripleIndex up-front so the first user query doesn't
    // pay the ~700ms (SF0.1) / multi-second (SF1) cold-build cost. The
    // load-time line below covers it.
    let t_idx = Instant::now();
    rt.warm_triple_index();
    eprintln!(
        "LTJ TripleIndex built in {:.2}s",
        t_idx.elapsed().as_secs_f64()
    );
    let mut rl = DefaultEditor::new().expect("failed to init readline");
    // Session output settings, both `.`-commands like `.timeout`.
    //
    // No row cap by default. The REPL used to pass a hard-wired 100 into
    // `run_query`, which was not a display cap but an execution one: a
    // 172-row answer printed 100 rows and reported `100 rows`, which
    // reads as "there are exactly 100", and an explicit `LIMIT 200` came
    // back with 100 because the runtime takes the smaller of the two.
    // Truncating an answer without saying so is the thing this REPL
    // already refuses to do on the timeout path.
    let mut row_limit: usize = 0;
    let mut pager = PagerMode::default();

    loop {
        let line = match rl.readline("gql> ") {
            Ok(l) => l,
            Err(rustyline::error::ReadlineError::Interrupted) => continue,
            Err(rustyline::error::ReadlineError::Eof) => break,
            Err(e) => {
                eprintln!("Error: {e}");
                break;
            }
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        rl.add_history_entry(line).ok();

        // SQLite-style dot-commands. All REPL meta-commands start with `.`
        // so they don't collide with valid GQL syntax. `quit`/`exit` without
        // the dot also work because they're nearly universal.
        if line == ".quit" || line == ".exit" || line == "quit" || line == "exit" {
            break;
        }

        if line == ".help" {
            print_help();
            continue;
        }

        if let Some(rest) = line.strip_prefix(".schema") {
            let arg = rest.trim();
            match arg {
                // Bare `.schema` aliases `SHOW GRAPH TYPE DEFAULT`: prints the
                // auto-derived schema entry from the catalog with active markers
                // and validation status.
                "" => handle_show(&store, "DEFAULT"),
                "simple" => print_schema_simple(&store),
                _ => eprintln!("Unknown .schema arg. Use '.schema' or '.schema simple'."),
            }
            continue;
        }

        // `.vec` — the vector-search knobs, switchable without reopening
        // the database. They are read from the environment at startup
        // like every other diagnostic toggle, but a two-and-a-half-minute
        // open makes "one process per arm" the wrong way to compare arms.
        if let Some(rest) = line.strip_prefix(".vec") {
            handle_vec(&rt, rest.trim());
            continue;
        }

        // `.timeout` — a wall-clock budget per query. Off by default:
        // an expired query returns a partial result, and that is only
        // safe when somebody asked for it.
        if let Some(rest) = line.strip_prefix(".timeout") {
            match parse_timeout(rest.trim()) {
                Ok(v) => {
                    // The Runtime owns it from here; it re-arms the clock
                    // at every execution so one setting bounds each query
                    // rather than the session.
                    rt.set_query_budget(v);
                    match v {
                        Some(d) => println!("query timeout: {:.3}s", d.as_secs_f64()),
                        None => println!("query timeout: off"),
                    }
                }
                Err(e) => eprintln!("{e}"),
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix(".pager") {
            match parse_pager(rest.trim()) {
                Ok(Some(m)) => pager = m,
                Ok(None) => {}
                Err(e) => {
                    eprintln!("{e}");
                    continue;
                }
            }
            println!("pager: {}", pager.name());
            continue;
        }

        if let Some(rest) = line.strip_prefix(".limit") {
            match parse_row_limit(rest.trim()) {
                Ok(Some(n)) => row_limit = n,
                Ok(None) => {}
                Err(e) => {
                    eprintln!("{e}");
                    continue;
                }
            }
            match row_limit {
                0 => println!("row limit: off"),
                n => println!("row limit: {n}"),
            }
            continue;
        }

        if line == ".graph-types" {
            print_graph_types(&store);
            continue;
        }

        if line == ".indexes" {
            print_indexes(&store);
            continue;
        }

        // `.dump-json <path>` — pg_dump-style snapshot of the merged
        // base+overlay view to a JSON file the same shape `import_json`
        // consumes. Useful for backup / inter-version transport without
        // depending on the binary `.gdb` format.
        if let Some(rest) = line.strip_prefix(".dump-json") {
            let target = rest.trim();
            if target.is_empty() {
                eprintln!("usage: .dump-json <path>");
                continue;
            }
            let t = Instant::now();
            match frogql::store::dump::dump_to_json_file(&store, Path::new(target)) {
                Ok(()) => eprintln!("Dumped to {target} ({:.3}s).", t.elapsed().as_secs_f64()),
                Err(e) => eprintln!("Dump failed: {e}"),
            }
            continue;
        }

        // `.dump-gql <path>` — emit a GQL script that recreates the
        // graph (`INSERT` per node, `MATCH+INSERT` per edge, final
        // `REMOVE` to strip the synthetic `_dump_id` key). MVP-1.F.
        if let Some(rest) = line.strip_prefix(".dump-gql") {
            let target = rest.trim();
            if target.is_empty() {
                eprintln!("usage: .dump-gql <path>");
                continue;
            }
            let t = Instant::now();
            match frogql::store::dump::dump_to_gql_file(&store, Path::new(target)) {
                Ok(()) => eprintln!("Dumped to {target} ({:.3}s).", t.elapsed().as_secs_f64()),
                Err(e) => eprintln!("Dump failed: {e}"),
            }
            continue;
        }

        // SQLite-style `.save` — atomically writes the merged base+overlay
        // state to `db_path`. Until the user invokes this, DML mutations
        // live only in the in-RAM overlay (no auto-commit).
        if line == ".save" {
            let t = Instant::now();
            match store.save(db_path) {
                Ok(()) => eprintln!(
                    "Saved {} ({:.3}s).",
                    db_path.display(),
                    t.elapsed().as_secs_f64()
                ),
                Err(e) => eprintln!("Save failed: {e}"),
            }
            continue;
        }

        // Parse top-level statement: query or DDL.
        let stmt = match parse_statement(line) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Parse error: {e}");
                continue;
            }
        };

        let query = match stmt {
            Statement::CreateGraphType { name, body } => {
                handle_create(&store, &name, &body);
                continue;
            }
            Statement::UseGraphType {
                name,
                refresh_default,
            } => {
                handle_use(&store, &name, refresh_default);
                continue;
            }
            Statement::DropGraphType { name } => {
                handle_drop(&store, &name);
                continue;
            }
            Statement::ShowGraphTypes => {
                print_graph_types(&store);
                continue;
            }
            Statement::ShowGraphType { name } => {
                handle_show(&store, &name);
                continue;
            }
            Statement::ShowCurrentGraphType => {
                handle_show_current(&store);
                continue;
            }
            Statement::ValidateGraphType { name } => {
                handle_validate(&store, &name);
                continue;
            }
            Statement::CreateIndex {
                name,
                label,
                prop,
                kind,
            } => {
                handle_create_index(&store, name, &label, &prop, kind);
                continue;
            }
            Statement::DropIndex { name } => {
                handle_drop_index(&store, &name);
                continue;
            }
            Statement::ShowIndexes => {
                print_indexes(&store);
                continue;
            }
            Statement::DataModification(dm) => {
                let t = Instant::now();
                // ISO §13 G2000: validate against the active GRAPH TYPE
                // unless it's DEFAULT (DEFAULT is data-derived; see Fase 7).
                let active_name = store.catalog().active_name().map(str::to_string);
                let schema_for_validation = match active_name.as_deref() {
                    None | Some("DEFAULT") => None,
                    _ => Some(store.active_schema()),
                };
                // Hand the DM the session's warm LTJ index: a comma-join
                // in its MATCH takes the ordinary LTJ path, and building a
                // fresh index per statement costs 37 ms on a 90 k-edge
                // graph (see `run_dm_with_index`).
                match frogql::runtime::dm::run_dm_with_index(
                    &store,
                    &dm,
                    schema_for_validation.as_ref(),
                    rt.triple_index_handle(),
                ) {
                    Ok(exec) => {
                        rt.invalidate_caches();
                        // ISO §13 doesn't mention DEFAULT specifically, but
                        // gqlite re-infers it lazily on next access (Fase 7).
                        store.catalog_mut().mark_default_dirty();
                        eprintln!(
                            "OK ({} nodes inserted, {} edges inserted, {} nodes deleted, \
                             {} edges deleted, {} nodes modified, {} edges modified, \
                             {} rows; {:.3}s)",
                            exec.nodes_inserted,
                            exec.edges_inserted,
                            exec.nodes_deleted,
                            exec.edges_deleted,
                            exec.nodes_modified,
                            exec.edges_modified,
                            exec.rows.len(),
                            t.elapsed().as_secs_f64()
                        );
                    }
                    Err(e) => {
                        // The failed statement rolled the overlay back to
                        // the last `.save`, which can remove edges the
                        // index's delta still holds.
                        rt.invalidate_caches();
                        store.catalog_mut().mark_default_dirty();
                        eprintln!("DML error: {e}");
                    }
                }
                continue;
            }
            Statement::Query(q) => {
                if typecheck {
                    let active = store.active_schema();
                    match frogql::compile_query_with_diagnostics_with(&active, line) {
                        Ok(r) => {
                            for w in &r.warnings {
                                eprintln!("warning: {w}");
                            }
                            // A checker-proved empty match still runs the
                            // query: `run_query` skips the match itself
                            // (`Query::match_known_empty`), and a row
                            // aggregate answers one row over the empty table.
                            r.query
                        }
                        Err(frogql::CompileError::Parse(e)) => {
                            eprintln!("Parse error: {e}");
                            continue;
                        }
                        Err(frogql::CompileError::Type(es)) => {
                            eprintln!("Type error: {}", es.join("; "));
                            continue;
                        }
                    }
                } else {
                    // The query AST is already parsed; just run optimizer
                    // unchecked. Round-trip through the helper to keep the
                    // pipeline canonical.
                    let _ = q;
                    match frogql::compile_query_unchecked(line) {
                        Ok(q) => q,
                        Err(e) => {
                            eprintln!("Parse error: {e}");
                            continue;
                        }
                    }
                }
            }
        };

        // A ^C typed at the prompt also raises the flag; clear it so it
        // does not abandon the query the user typed next.
        interrupt.store(false, std::sync::atomic::Ordering::Relaxed);
        // An explicit `LIMIT` is the user saying how many rows they
        // want, so the session cap does not get a vote — passing both
        // would let the runtime take the smaller and silently answer a
        // different question than the one typed.
        let effective_limit = if query.limit.is_some() { 0 } else { row_limit };
        let start = Instant::now();
        let result = rt.run_query(&query, effective_limit);
        let elapsed = start.elapsed();

        // An abandoned search returns what it had reached, which is a
        // partial result and not a shorter answer. Printing those rows
        // would be indistinguishable from printing an answer, so they are
        // dropped and the reason is stated.
        if rt.query_timed_out() {
            let why = if interrupt.load(std::sync::atomic::Ordering::Relaxed) {
                "interrupted"
            } else {
                "out of time"
            };
            eprintln!(
                "query abandoned after {:.3}s ({why}) — no rows shown: an abandoned \
                 search returns a partial result, not a shorter one",
                elapsed.as_secs_f64()
            );
            continue;
        }

        // Say when the checker spared the match, so the time printed is
        // not read as the cost of evaluating it.
        let skipped = if query.match_known_empty {
            "; typechecker: match guaranteed empty, not evaluated"
        } else {
            ""
        };
        // A cap the engine actually hit: the answer may go on past here,
        // and a bare row count would read as the whole of it.
        let capped = |n: usize| -> String {
            if effective_limit > 0 && n >= effective_limit {
                " — stopped at the .limit; there may be more".to_string()
            } else {
                String::new()
            }
        };

        match result {
            QueryResult::Projected(rows) => {
                if let Some(returns) = &query.returns {
                    let headers: Vec<String> = returns
                        .iter()
                        .map(|r| {
                            r.alias()
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!("{r}"))
                        })
                        .collect();
                    let str_rows: Vec<Vec<String>> = rows
                        .iter()
                        .map(|row| row.iter().map(|v| format_value_rich(&store, v)).collect())
                        .collect();
                    emit(&render_table(&headers, &str_rows), pager);
                }
                eprintln!(
                    "{} rows ({:.3}s{skipped}){}",
                    rows.len(),
                    elapsed.as_secs_f64(),
                    capped(rows.len())
                );
            }
            QueryResult::Raw(ir) => {
                emit(&render_raw_table(&store, &ir), pager);
                eprintln!(
                    "{} rows ({:.3}s{skipped}){}",
                    ir.rows.len(),
                    elapsed.as_secs_f64(),
                    capped(ir.rows.len())
                );
            }
        }
        println!();
    }
}

fn import(db_path: &Path, mode: &str, source: &str) {
    if db_path.exists() {
        eprintln!(
            "{} already exists. Delete it first to reimport.",
            db_path.display()
        );
        std::process::exit(1);
    }

    eprintln!("Importing from {}...", source);
    let t0 = Instant::now();

    let graph = match mode {
        "--import-csv" => {
            csv_loader::load_from_csv_dir(Path::new(source)).expect("failed to load CSV")
        }
        "--import-ldbc-csv" => {
            csv_loader::load_from_ldbc_csv_dir(Path::new(source)).expect("failed to load LDBC CSV")
        }
        "--import-json" => {
            MemoryGraphStore::from_file(Path::new(source)).expect("failed to load JSON")
        }
        _ => {
            eprintln!(
                "Unknown import mode: {mode}. Use --import-csv, --import-ldbc-csv, or --import-json"
            );
            std::process::exit(1);
        }
    };

    // Phase 1: parse the CSV/JSON source into an in-memory graph. This
    // is only the parse cost; the .gdb is not written yet.
    let parse_s = t0.elapsed().as_secs_f64();
    eprintln!(
        "Parsed {} nodes, {} edges in {:.2}s",
        graph.node_count(),
        graph.edge_count(),
        parse_s
    );

    // Phase 2: write the .gdb (serialize, build CSR adjacency + string
    // table, flush to disk). This is the dominant ingest cost on large
    // datasets and was previously untimed — `Saved (… MB)` printed no
    // duration. Time it so the end-to-end "CSV -> .gdb" cost (parse +
    // save) is readable from one log, e.g. for the bulk-load benchmark.
    eprintln!("Saving to {}...", db_path.display());
    let t_save = Instant::now();
    graph.save(db_path).expect("failed to save database");
    let save_s = t_save.elapsed().as_secs_f64();
    let size = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    eprintln!(
        "Saved ({:.1} MB) in {save_s:.2}s",
        size as f64 / 1_048_576.0
    );
    eprintln!(
        "Import total (parse + save): {:.2}s",
        t0.elapsed().as_secs_f64()
    );

    // Populate the DEFAULT graph type from the freshly-loaded data and
    // mark it active. Any errors here are non-fatal — the .gdb is still
    // usable, the user can refresh DEFAULT later via `USE GRAPH TYPE
    // DEFAULT`.
    match LazyGraphStore::open(db_path) {
        Ok(store) => {
            let schema = infer_simple_schema(&store);
            let node_count = schema.nodes.len();
            let edge_count = schema.edges.len();
            store.catalog_mut().install_default(schema);
            if let Err(e) = store.save_catalog() {
                eprintln!("warning: failed to persist DEFAULT graph type: {e}");
            } else {
                eprintln!(
                    "Inferred DEFAULT graph type: {node_count} node types, {edge_count} edge types"
                );
            }
        }
        Err(e) => eprintln!("warning: failed to reopen db for DEFAULT inference: {e}"),
    }
}

/// Print raw results as a table with columns [path, var1, var2, ...].
/// Resolves internal IDs to user-facing names.
/// How a result reaches the terminal. The three values and their names
/// are psql's `\pset pager`, because the behaviour is the same and a
/// second vocabulary for it would help nobody.
///
/// A result too tall for the screen is unreadable when it just scrolls
/// past, and a result that fits should not make anyone press `q`. `On`
/// is both: it hands the output to the pager, and the pager's own `-F`
/// quits immediately when it already fits.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum PagerMode {
    /// Page when stdout is a terminal. The default. A redirect or a pipe
    /// writes straight through, so `frogql db.gdb < s.gql > out.txt` is
    /// unaffected.
    #[default]
    On,
    /// Never page; write straight to stdout.
    Off,
    /// Page even when stdout is not a terminal.
    Always,
}

impl PagerMode {
    fn name(self) -> &'static str {
        match self {
            PagerMode::On => "on",
            PagerMode::Off => "off",
            PagerMode::Always => "always",
        }
    }
}

/// The pager to run: `FROGQL_PAGER`, else `PAGER`, else the platform
/// default. An empty setting disables paging, the same escape hatch psql
/// gives.
fn pager_command() -> Option<(String, Vec<String>)> {
    let configured = env::var("FROGQL_PAGER").or_else(|_| env::var("PAGER")).ok();
    let spec = match configured {
        Some(s) if s.trim().is_empty() => return None,
        Some(s) => s,
        None if cfg!(windows) => "more".to_string(),
        None => "less".to_string(),
    };
    let mut parts = spec.split_whitespace().map(str::to_string);
    let cmd = parts.next()?;
    Some((cmd, parts.collect()))
}

/// Pipe `text` through the pager. Returns false when there is no pager to
/// run or it could not be spawned, so the caller can fall back to
/// printing rather than swallow the result.
fn page(text: &str) -> bool {
    let Some((cmd, args)) = pager_command() else {
        return false;
    };
    let mut c = Command::new(&cmd);
    c.args(&args).stdin(Stdio::piped());
    // Bare `less` would hold a three-line answer on screen until someone
    // presses `q`, and would print the colour escapes as text. `-F` quits
    // when the output already fits, `-R` passes the colours through, `-S`
    // stops a wide table from wrapping into unreadable ribbons (the arrow
    // keys scroll sideways instead), and `-X` leaves the result in the
    // scrollback on exit instead of wiping it.
    //
    // Passed as arguments rather than through the `LESS` environment
    // variable, which is what this first tried. `less` reads `LESS` as if
    // it preceded the command line, so setting it only when it is unset —
    // psql's approach — silently does nothing for anyone who already has
    // one. A `LESS=-R` in the shell profile was enough to make a
    // three-row answer stop at `(END)`. As arguments the two combine, and
    // the user's own `LESS` still applies.
    //
    // Only for a bare `less`: arguments in `PAGER` mean the user has
    // configured it, and second-guessing that is not ours to do.
    let stem = Path::new(&cmd).file_stem().and_then(|s| s.to_str());
    if stem == Some("less") && args.is_empty() {
        c.args(["-F", "-R", "-S", "-X"]);
    }
    let Ok(mut child) = c.spawn() else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        // A write error is the user quitting the pager early. That is a
        // normal way to leave `less`, not a failure to report.
        let _ = stdin.write_all(text.as_bytes());
    }
    let _ = child.wait();
    true
}

/// Send rendered output to the pager or to stdout, per `mode`.
fn emit(text: &str, mode: PagerMode) {
    if text.is_empty() {
        return;
    }
    let wanted = match mode {
        PagerMode::Off => false,
        PagerMode::Always => true,
        PagerMode::On => std::io::stdout().is_terminal(),
    };
    if wanted && page(text) {
        return;
    }
    print!("{text}");
}

/// `.pager on|off|always`; bare `.pager` reports the current mode.
/// `auto` is accepted as a synonym for `on`, since that is what the mode
/// does and the word is the one people reach for.
fn parse_pager(arg: &str) -> Result<Option<PagerMode>, String> {
    match arg {
        "" => Ok(None),
        "on" | "auto" => Ok(Some(PagerMode::On)),
        "off" => Ok(Some(PagerMode::Off)),
        "always" => Ok(Some(PagerMode::Always)),
        other => Err(format!("usage: .pager on|off|always (got `{other}`)")),
    }
}

/// `.limit <n>` / `.limit off`; bare `.limit` reports the current cap.
/// `0` and `off` are the same request, and both mean "no cap" — the
/// runtime's own convention.
fn parse_row_limit(arg: &str) -> Result<Option<usize>, String> {
    match arg {
        "" => Ok(None),
        "off" | "none" | "0" => Ok(Some(0)),
        other => other
            .parse::<usize>()
            .map(Some)
            .map_err(|_| format!("usage: .limit <n> | off (got `{other}`)")),
    }
}

/// Lay out a table with one padded column per header.
fn render_table(headers: &[String], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.len());
            }
        }
    }
    let pad = |cells: &[String]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{:width$}", c, width = widths.get(i).copied().unwrap_or(0)))
            .collect::<Vec<_>>()
            .join(" | ")
    };
    let mut out = String::new();
    out.push_str(&pad(headers));
    out.push('\n');
    out.push_str(
        &widths
            .iter()
            .map(|w| "-".repeat(*w))
            .collect::<Vec<_>>()
            .join("-+-"),
    );
    out.push('\n');
    for row in rows {
        out.push_str(&pad(row));
        out.push('\n');
    }
    out
}

fn render_raw_table(store: &LazyGraphStore, ir: &IntermediateResult) -> String {
    if ir.rows.is_empty() {
        return String::new();
    }

    // Collect variable names (sorted, consistent across rows)
    let var_names: Vec<String> = {
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for row in &ir.rows {
            for k in row.assignment.m.keys() {
                names.insert(k.clone());
            }
        }
        names.into_iter().collect()
    };

    // Build headers
    let mut headers = vec!["path".to_string()];
    headers.extend(var_names.iter().cloned());

    // Build cell values for each row
    let display_rows: Vec<Vec<String>> = ir
        .rows
        .iter()
        .map(|row| {
            let mut cells = Vec::new();

            // Path column: tuple of paths, separated by " | "
            let path_str = row
                .paths
                .iter()
                .map(|p| format!("{}", p))
                .collect::<Vec<_>>()
                .join(" | ");
            cells.push(path_str);

            // Variable columns: labels + properties
            for var in &var_names {
                let val = row
                    .assignment
                    .m
                    .get(var)
                    .map(|pv| format_pathvalue_rich(store, pv))
                    .unwrap_or_else(|| "-".to_string());
                cells.push(val);
            }

            cells
        })
        .collect();

    render_table(&headers, &display_rows)
}

/// An element as `Label {k: v, ...}` — what a user asked to see when they
/// named the variable.
///
/// Properties are sorted by key. They live in a `HashMap`, so without
/// this the column would come out in a different order on every run and
/// two rows of the same table would not line up.
///
/// Falls back to `n123` / `e123` only when the element carries no label,
/// because then there is nothing else to call it.
fn format_element_rich(
    prefix: char,
    id: u32,
    label_strs: Vec<&str>,
    props: &std::collections::HashMap<String, frogql::model::value::Value>,
) -> String {
    let label_part = if label_strs.is_empty() {
        format!("{prefix}{id}")
    } else {
        label_strs.join("&")
    };
    if props.is_empty() {
        return label_part;
    }
    let mut keys: Vec<&String> = props.keys().collect();
    keys.sort();
    let prop_parts: Vec<String> = keys.iter().map(|k| format!("{k}: {}", props[*k])).collect();
    format!("{label_part} {{{}}}", prop_parts.join(", "))
}

fn format_node_rich(store: &LazyGraphStore, id: u32) -> String {
    let labels = store.node_labels(id);
    format_element_rich('n', id, labels.required_labels(), &store.node_props(id))
}

fn format_edge_rich(store: &LazyGraphStore, id: u32) -> String {
    let labels = store.edge_labels(id);
    format_element_rich('e', id, labels.required_labels(), &store.edge_props(id))
}

/// A projected `Value` with its elements resolved.
///
/// `Display` on `Value` can only print `n123`: it has no graph to ask.
/// That is the right answer for a type that travels without one, and the
/// wrong thing to show someone who wrote `RETURN x` — an internal id is
/// not what they were looking at the row for, and it is not even stable,
/// since `save` renumbers. The REPL *has* the store, so it resolves.
///
/// Elements nested inside a list, a record or a path resolve too: a
/// `COLLECT_LIST(x)` column would otherwise be a list of ids.
fn format_value_rich(store: &LazyGraphStore, v: &frogql::model::value::Value) -> String {
    use frogql::model::value::Value;
    match v {
        Value::Node(id) => format_node_rich(store, *id),
        Value::Edge(id) => format_edge_rich(store, *id),
        Value::List(items) => {
            let parts: Vec<String> = items.iter().map(|i| format_value_rich(store, i)).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Record(fields) => {
            let parts: Vec<String> = fields
                .iter()
                .map(|(k, i)| format!("{k}: {}", format_value_rich(store, i)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        Value::Path(items) => {
            let parts: Vec<String> = items.iter().map(|i| format_value_rich(store, i)).collect();
            format!("<{}>", parts.join(", "))
        }
        // Everything else is already self-describing.
        other => format!("{other}"),
    }
}

/// Format a PathValue with labels and properties (for variable columns).
fn format_pathvalue_rich(store: &LazyGraphStore, pv: &PathValue) -> String {
    match pv {
        PathValue::Node(id) => format_node_rich(store, *id),
        PathValue::EdgeDirectional(id) | PathValue::EdgeUndirectional(id) => {
            format_edge_rich(store, *id)
        }
        PathValue::Nothing => "-".to_string(),
        PathValue::Group(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(|v| format_pathvalue_rich(store, v))
                .collect();
            format!("[{}]", parts.join(", "))
        }
        PathValue::Path(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(|v| format_pathvalue_rich(store, v))
                .collect();
            format!("<{}>", parts.join(", "))
        }
    }
}

// --- ANSI color helpers ---

const C_RESET: &str = "\x1b[0m";
const C_BOLD: &str = "\x1b[1m";
const C_DIM: &str = "\x1b[2m";
const C_CYAN: &str = "\x1b[36m";
const C_GREEN: &str = "\x1b[32m";
const C_YELLOW: &str = "\x1b[33m";
const C_MAGENTA: &str = "\x1b[35m";

fn color_label(labels: &[String]) -> String {
    if labels.is_empty() {
        String::new()
    } else {
        format!("{C_BOLD}{C_CYAN}:{}{C_RESET}", labels.join("&"))
    }
}

#[allow(dead_code)] // kept for `schema` legacy renderer; reintroduced if needed
fn color_props(props: &std::collections::BTreeMap<String, &str>) -> String {
    if props.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = props
        .iter()
        .map(|(k, t)| format!("{k}: {C_GREEN}{t}{C_RESET}"))
        .collect();
    format!(" {{{}}}", parts.join(", "))
}

fn color_props_with_star(
    props: &std::collections::BTreeMap<String, &str>,
    has_opt: bool,
) -> String {
    if props.is_empty() && !has_opt {
        return String::new();
    }
    let mut parts: Vec<String> = props
        .iter()
        .map(|(k, t)| format!("{k}: {C_GREEN}{t}{C_RESET}"))
        .collect();
    if has_opt {
        parts.push(format!("{C_MAGENTA}*{C_RESET}"));
    }
    format!(" {{{}}}", parts.join(", "))
}

fn color_node(labels: &[String], props_str: &str) -> String {
    format!("({}{props_str})", color_label(labels))
}

fn color_arrow(labels: &[String], props_str: &str, directed: bool) -> String {
    let label_str = color_label(labels);
    if directed {
        format!("{C_YELLOW}-[{C_RESET}{label_str}{props_str}{C_YELLOW}]->{C_RESET}")
    } else {
        format!("{C_YELLOW}~[{C_RESET}{label_str}{props_str}{C_YELLOW}]~{C_RESET}")
    }
}

fn color_count(count: usize, kind: &str) -> String {
    format!("{C_DIM}({count} {kind}){C_RESET}")
}

/// A node type: label combination + property name→type map.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct NodeType {
    labels: Vec<String>,                                     // sorted
    props: std::collections::BTreeMap<String, &'static str>, // prop_name → "str"|"int"|"bool"
}

/// An edge type: label + props + src/tgt node types + directed?
#[allow(dead_code)] // kept for `schema` legacy renderer; reintroduced if needed
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct EdgeType {
    labels: Vec<String>,
    props: std::collections::BTreeMap<String, &'static str>,
    src: NodeType,
    tgt: NodeType,
    directed: bool,
}

impl NodeType {
    #[allow(dead_code)] // kept for `schema` legacy renderer; reintroduced if needed
    fn from_graph_element(store: &LazyGraphStore, id: u32, is_node: bool) -> Self {
        let lt = if is_node {
            store.node_labels(id)
        } else {
            store.edge_labels(id)
        };
        let mut labels = MemoryGraphStore::label_strings(&lt);
        labels.sort();

        let raw_props = if is_node {
            store.node_props(id)
        } else {
            store.edge_props(id)
        };
        let mut props = std::collections::BTreeMap::new();
        for (k, v) in &raw_props {
            let t = match v {
                frogql::model::value::Value::Null => "null",
                frogql::model::value::Value::Int(_) => "int",
                frogql::model::value::Value::Float(_) => "float",
                frogql::model::value::Value::Str(_) => "str",
                frogql::model::value::Value::Bool(_) => "bool",
                frogql::model::value::Value::Date(_) => "date",
                frogql::model::value::Value::LocalDatetime(_) => "datetime",
                frogql::model::value::Value::List(_) => "list",
                frogql::model::value::Value::Record(_) => "record",
                frogql::model::value::Value::Node(_) => "node",
                frogql::model::value::Value::Edge(_) => "edge",
                frogql::model::value::Value::Path(_) => "path",
            };
            props.insert(k.clone(), t);
        }

        NodeType { labels, props }
    }

    #[allow(dead_code)]
    fn format(&self) -> String {
        let label_part = if self.labels.is_empty() {
            String::new()
        } else {
            format!(":{}", self.labels.join("&"))
        };

        if self.props.is_empty() {
            format!("({label_part})")
        } else {
            let prop_parts: Vec<String> = self
                .props
                .iter()
                .map(|(k, t)| format!("{k}: {t}"))
                .collect();
            format!("({label_part} {{{}}})", prop_parts.join(", "))
        }
    }
}

#[allow(dead_code)] // bare `schema` now aliases `SHOW GRAPH TYPE DEFAULT`; this
                    // legacy renderer is preserved for future re-binding
fn print_schema(store: &LazyGraphStore) {
    use std::collections::{BTreeSet, HashMap};

    // 1. Infer node types: group by (labels, prop_types)
    let mut node_type_counts: HashMap<NodeType, usize> = HashMap::new();
    let mut node_id_to_type: Vec<NodeType> = Vec::with_capacity(store.node_count() as usize);

    for nid in 0..store.node_count() {
        let nt = NodeType::from_graph_element(store, nid, true);
        *node_type_counts.entry(nt.clone()).or_default() += 1;
        node_id_to_type.push(nt);
    }

    // 2. Infer edge types: group by (labels, props, src_type, tgt_type, directed)
    let mut edge_type_counts: HashMap<EdgeType, usize> = HashMap::new();

    for eid in 0..store.edge_count() {
        let src_id = store.src(eid);
        let tgt_id = store.tgt(eid);
        let directed = store.is_directed(eid);

        let lt = store.edge_labels(eid);
        let mut labels = MemoryGraphStore::label_strings(&lt);
        labels.sort();

        let raw_props = store.edge_props(eid);
        let mut props = std::collections::BTreeMap::new();
        for (k, v) in &raw_props {
            let t = match v {
                frogql::model::value::Value::Null => "null",
                frogql::model::value::Value::Int(_) => "int",
                frogql::model::value::Value::Float(_) => "float",
                frogql::model::value::Value::Str(_) => "str",
                frogql::model::value::Value::Bool(_) => "bool",
                frogql::model::value::Value::Date(_) => "date",
                frogql::model::value::Value::LocalDatetime(_) => "datetime",
                frogql::model::value::Value::List(_) => "list",
                frogql::model::value::Value::Record(_) => "record",
                frogql::model::value::Value::Node(_) => "node",
                frogql::model::value::Value::Edge(_) => "edge",
                frogql::model::value::Value::Path(_) => "path",
            };
            props.insert(k.clone(), t);
        }

        let et = EdgeType {
            labels,
            props,
            src: node_id_to_type[src_id as usize].clone(),
            tgt: node_id_to_type[tgt_id as usize].clone(),
            directed,
        };
        *edge_type_counts.entry(et).or_default() += 1;
    }

    // 3. Collect node types that appear as edge endpoints
    let mut endpoint_types: BTreeSet<NodeType> = BTreeSet::new();
    for et in edge_type_counts.keys() {
        endpoint_types.insert(et.src.clone());
        endpoint_types.insert(et.tgt.clone());
    }

    // 4. Print node types NOT already visible as edge endpoints
    let mut standalone_nodes: Vec<(&NodeType, &usize)> = node_type_counts
        .iter()
        .filter(|(nt, _)| !endpoint_types.contains(nt))
        .collect();
    standalone_nodes.sort_by_key(|(nt, _)| (*nt).clone());

    if !standalone_nodes.is_empty() {
        println!("{C_BOLD}Node types:{C_RESET}");
        for (nt, count) in &standalone_nodes {
            let node_str = color_node(&nt.labels, &color_props(&nt.props));
            println!("  {node_str} {}", color_count(**count, "nodes"));
        }
    }

    // 5. Print edge types
    if !edge_type_counts.is_empty() {
        if !standalone_nodes.is_empty() {
            println!();
        }
        println!("{C_BOLD}Edge types:{C_RESET}");
        let mut edge_types: Vec<(&EdgeType, &usize)> = edge_type_counts.iter().collect();
        edge_types.sort_by_key(|(et, _)| (*et).clone());

        for (et, count) in &edge_types {
            let src = color_node(&et.src.labels, &color_props(&et.src.props));
            let tgt = color_node(&et.tgt.labels, &color_props(&et.tgt.props));
            let arrow = color_arrow(&et.labels, &color_props(&et.props), et.directed);
            println!("  {src} {arrow} {tgt} {}", color_count(**count, "edges"));
        }
    }

    // 6. Print summary
    println!();
    println!(
        "{C_DIM}{} node types, {} edge types ({} nodes, {} edges){C_RESET}",
        node_type_counts.len(),
        edge_type_counts.len(),
        store.node_count(),
        store.edge_count()
    );
}

/// Simplified schema: group by labels, intersect properties across all instances.
/// Properties common to all instances of a label combo are shown; optional ones become `*`.
fn print_schema_simple(store: &LazyGraphStore) {
    use std::collections::{BTreeMap, HashMap};

    // --- Node types: group by labels, intersect props ---

    // For each label combo: collect (intersection of prop names with consistent types, total count)
    #[allow(clippy::type_complexity)]
    let mut node_groups: HashMap<Vec<String>, (Option<BTreeMap<String, &'static str>>, usize)> =
        HashMap::new();

    for nid in store.nodes() {
        let mut labels = MemoryGraphStore::label_strings(&store.node_labels(nid));
        labels.sort();

        let raw_props = store.node_props(nid);
        let mut prop_types: BTreeMap<String, &'static str> = BTreeMap::new();
        for (k, v) in &raw_props {
            let t = match v {
                frogql::model::value::Value::Null => "null",
                frogql::model::value::Value::Int(_) => "int",
                frogql::model::value::Value::Float(_) => "float",
                frogql::model::value::Value::Str(_) => "str",
                frogql::model::value::Value::Bool(_) => "bool",
                frogql::model::value::Value::Date(_) => "date",
                frogql::model::value::Value::LocalDatetime(_) => "datetime",
                frogql::model::value::Value::List(_) => "list",
                frogql::model::value::Value::Record(_) => "record",
                frogql::model::value::Value::Node(_) => "node",
                frogql::model::value::Value::Edge(_) => "edge",
                frogql::model::value::Value::Path(_) => "path",
            };
            prop_types.insert(k.clone(), t);
        }

        let entry = node_groups.entry(labels.clone()).or_insert((None, 0));
        entry.1 += 1;
        match &mut entry.0 {
            None => entry.0 = Some(prop_types),
            Some(common) => {
                // Intersect: keep only props present in both with same type
                let keys: Vec<String> = common.keys().cloned().collect();
                for k in keys {
                    match prop_types.get(&k) {
                        Some(t) if *t == common[&k] => {} // same type, keep
                        _ => {
                            common.remove(&k);
                        } // missing or different type, drop
                    }
                }
            }
        }
    }

    // Check if there are optional props (i.e., the full schema had more than the intersection)
    // We track this by checking if any node had props beyond the common set
    let mut node_has_optional: HashMap<Vec<String>, bool> = HashMap::new();
    for nid in store.nodes() {
        let mut labels = MemoryGraphStore::label_strings(&store.node_labels(nid));
        labels.sort();
        let raw_props = store.node_props(nid);
        let common = node_groups[&labels].0.as_ref().unwrap();
        if raw_props.len() > common.len() {
            node_has_optional.insert(labels, true);
        }
    }

    // --- Edge types: group by (edge_labels, src_labels, tgt_labels, directed), intersect props ---

    #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
    struct SimpleEdgeKey {
        edge_labels: Vec<String>,
        src_labels: Vec<String>,
        tgt_labels: Vec<String>,
        directed: bool,
    }

    // edge_key -> (intersection of prop name+types across instances, total count)
    #[allow(clippy::type_complexity)]
    let mut edge_groups: HashMap<
        SimpleEdgeKey,
        (Option<BTreeMap<String, &'static str>>, usize),
    > = HashMap::new();
    let mut edge_has_optional: HashMap<SimpleEdgeKey, bool> = HashMap::new();

    for eid in live_edges(store) {
        let mut edge_labels = MemoryGraphStore::label_strings(&store.edge_labels(eid));
        edge_labels.sort();
        let mut src_labels = MemoryGraphStore::label_strings(&store.node_labels(store.src(eid)));
        src_labels.sort();
        let mut tgt_labels = MemoryGraphStore::label_strings(&store.node_labels(store.tgt(eid)));
        tgt_labels.sort();
        let directed = store.is_directed(eid);

        let raw_props = store.edge_props(eid);
        let mut prop_types: BTreeMap<String, &'static str> = BTreeMap::new();
        for (k, v) in &raw_props {
            let t = match v {
                frogql::model::value::Value::Null => "null",
                frogql::model::value::Value::Int(_) => "int",
                frogql::model::value::Value::Float(_) => "float",
                frogql::model::value::Value::Str(_) => "str",
                frogql::model::value::Value::Bool(_) => "bool",
                frogql::model::value::Value::Date(_) => "date",
                frogql::model::value::Value::LocalDatetime(_) => "datetime",
                frogql::model::value::Value::List(_) => "list",
                frogql::model::value::Value::Record(_) => "record",
                frogql::model::value::Value::Node(_) => "node",
                frogql::model::value::Value::Edge(_) => "edge",
                frogql::model::value::Value::Path(_) => "path",
            };
            prop_types.insert(k.clone(), t);
        }

        let key = SimpleEdgeKey {
            edge_labels,
            src_labels,
            tgt_labels,
            directed,
        };
        let entry = edge_groups.entry(key.clone()).or_insert((None, 0));
        entry.1 += 1;
        match &mut entry.0 {
            None => entry.0 = Some(prop_types),
            Some(common) => {
                let keys: Vec<String> = common.keys().cloned().collect();
                for k in keys {
                    match prop_types.get(&k) {
                        Some(t) if *t == common[&k] => {}
                        _ => {
                            common.remove(&k);
                        }
                    }
                }
            }
        }
    }

    for eid in live_edges(store) {
        let mut edge_labels = MemoryGraphStore::label_strings(&store.edge_labels(eid));
        edge_labels.sort();
        let mut src_labels = MemoryGraphStore::label_strings(&store.node_labels(store.src(eid)));
        src_labels.sort();
        let mut tgt_labels = MemoryGraphStore::label_strings(&store.node_labels(store.tgt(eid)));
        tgt_labels.sort();
        let directed = store.is_directed(eid);
        let key = SimpleEdgeKey {
            edge_labels,
            src_labels,
            tgt_labels,
            directed,
        };
        let raw_props = store.edge_props(eid);
        let common = edge_groups[&key].0.as_ref().unwrap();
        if raw_props.len() > common.len() {
            edge_has_optional.insert(key, true);
        }
    }

    // --- Format helpers ---

    let format_simple_node =
        |labels: &[String], common: &BTreeMap<String, &str>, has_opt: bool| -> String {
            color_node(labels, &color_props_with_star(common, has_opt))
        };

    // --- Print ---

    // Always list every node type, even when it appears as an edge endpoint.
    // The redundancy with the endpoint descriptors below is intentional: it
    // gives parity with `.schema` (which lists all node types unconditionally)
    // and with the DEFAULT catalog entry, which is built from the same source.
    let mut all_nodes: Vec<_> = node_groups.iter().collect();
    all_nodes.sort_by_key(|(labels, _)| (*labels).clone());

    if !all_nodes.is_empty() {
        println!("{C_BOLD}Node types:{C_RESET}");
        for (labels, (common, count)) in &all_nodes {
            let has_opt = node_has_optional.get(*labels).copied().unwrap_or(false);
            println!(
                "  {} {}",
                format_simple_node(labels, common.as_ref().unwrap(), has_opt),
                color_count(*count, "nodes")
            );
        }
    }

    // Edge types
    if !edge_groups.is_empty() {
        if !all_nodes.is_empty() {
            println!();
        }
        println!("{C_BOLD}Edge types:{C_RESET}");

        let mut edges: Vec<_> = edge_groups.iter().collect();
        edges.sort_by_key(|(k, _)| (*k).clone());

        for (key, (common, count)) in &edges {
            let src_common = node_groups
                .get(&key.src_labels)
                .and_then(|(c, _)| c.as_ref())
                .cloned()
                .unwrap_or_default();
            let src_opt = node_has_optional
                .get(&key.src_labels)
                .copied()
                .unwrap_or(false);
            let tgt_common = node_groups
                .get(&key.tgt_labels)
                .and_then(|(c, _)| c.as_ref())
                .cloned()
                .unwrap_or_default();
            let tgt_opt = node_has_optional
                .get(&key.tgt_labels)
                .copied()
                .unwrap_or(false);

            let src_str = format_simple_node(&key.src_labels, &src_common, src_opt);
            let tgt_str = format_simple_node(&key.tgt_labels, &tgt_common, tgt_opt);

            let edge_common = common.as_ref().unwrap();
            let e_has_opt = edge_has_optional.get(key).copied().unwrap_or(false);
            let arrow = color_arrow(
                &key.edge_labels,
                &color_props_with_star(edge_common, e_has_opt),
                key.directed,
            );

            println!(
                "  {src_str} {arrow} {tgt_str} {}",
                color_count(*count, "edges")
            );
        }
    }

    let node_type_count = node_groups.len();
    let edge_type_count = edge_groups.len();
    println!();
    println!(
        "{C_DIM}{} node types, {} edge types ({} nodes, {} edges){C_RESET}",
        node_type_count,
        edge_type_count,
        store.live_node_count(),
        store.live_edge_count()
    );
}

/// Every live edge in the merged base + overlay view. `0..edge_count()`
/// walks the opened image only, so it missed inserted edges and listed
/// deleted ones.
fn live_edges(store: &LazyGraphStore) -> Vec<frogql::model::value::Id> {
    let mut ids = store.edges_directed();
    ids.extend(store.edges_undirected());
    ids
}

// ===== Catalog DDL handlers =====

fn build_schema_from_body(body: &[TypeElement]) -> Schema {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for el in body {
        match el {
            TypeElement::Node(vt) => nodes.push(vt.clone()),
            TypeElement::Edge(vt) => edges.push(vt.clone()),
        }
    }
    Schema::from_parts(nodes, edges)
}

fn handle_create(store: &LazyGraphStore, name: &str, body: &[TypeElement]) {
    // Catalog changes persist with `save`, like data (see
    // `LazyGraphStore::save_catalog` for why not right away).
    let schema = build_schema_from_body(body);
    let node_count = schema.nodes.len();
    let edge_count = schema.edges.len();
    {
        let mut cat = store.catalog_mut();
        if let Err(e) = cat.register(name.to_string(), schema) {
            eprintln!("error: {e}");
            return;
        }
    }
    println!("GRAPH TYPE '{name}' created ({node_count} node types, {edge_count} edge types).");
}

fn handle_use(store: &LazyGraphStore, name: &str, refresh_default: bool) {
    if refresh_default {
        let schema = infer_simple_schema(store);
        let node_count = schema.nodes.len();
        let edge_count = schema.edges.len();
        store.catalog_mut().install_default(schema);
        println!(
            "GRAPH TYPE 'DEFAULT' refreshed ({node_count} node types, {edge_count} edge types) and activated."
        );
    } else {
        if let Err(e) = store.catalog_mut().set_active(name) {
            eprintln!("error: {e}");
            return;
        }
        println!("Active GRAPH TYPE: {name}.");
    }
}

fn handle_drop(store: &LazyGraphStore, name: &str) {
    {
        let mut cat = store.catalog_mut();
        if let Err(e) = cat.drop(name) {
            eprintln!("error: {e}");
            return;
        }
    }
    println!("GRAPH TYPE '{name}' dropped.");
}

fn print_help() {
    println!("REPL meta-commands (sqlite-style, all start with '.'):");
    println!("  .schema             show DEFAULT GRAPH TYPE (alias for SHOW GRAPH TYPE DEFAULT)");
    println!("  .schema simple      grouped by-label renderer of the inferred schema");
    println!("  .graph-types        list all GRAPH TYPEs (alias for SHOW GRAPH TYPES)");
    println!("  .indexes            list secondary indexes (alias for SHOW INDEXES)");
    println!("  .save               persist overlay to the open .gdb (atomic tmp+rename)");
    println!("  .dump-json <path>   write a JSON snapshot (round-trips with import_json)");
    println!("  .dump-gql <path>    write a GQL script that recreates the graph");
    println!("  .vec                show the vector-search knobs and last-query counters");
    println!("  .vec <k> <v>        set one: strategy|source|level|tau-eps|memo-cuts|debug");
    println!(
        "  .timeout <secs>     abandon a query that runs longer ('.timeout off' to stop)
  .pager <mode>       on|off|always — page results through $PAGER (default: on)
  .limit <n>          cap rows the engine produces ('.limit off' for all)"
    );
    println!("  .help               this message");
    println!("  .quit / .exit       exit the REPL");
    println!();
    println!("Catalog DDL (full ISO statements, terminated by ';' optional in REPL):");
    println!("  CREATE GRAPH TYPE <name> AS {{ <type-elements> }}");
    println!("  USE GRAPH TYPE <name>            (USE GRAPH TYPE DEFAULT re-infers from data)");
    println!("  DROP GRAPH TYPE <name>           (DEFAULT cannot be dropped)");
    println!("  SHOW GRAPH TYPES");
    println!("  SHOW GRAPH TYPE <name>");
    println!("  SHOW CURRENT GRAPH TYPE");
    println!("  VALIDATE GRAPH TYPE <name>       (walks the graph, O(N+E), result cached)");
    println!();
    println!("Index DDL:");
    println!("  CREATE [HASH | BTREE] INDEX [<name>] ON :Label(prop) [USING HASH | BTREE]");
    println!("  DROP INDEX <name>                (auto-inferred indexes cannot be dropped)");
    println!("  SHOW INDEXES                     (kind, label, prop, entry count)");
    println!();
    println!("Queries: MATCH? <pattern> [WHERE <expr>] [RETURN <items>]");
    println!("         OPTIONAL MATCH ...        left-join semantics");
    println!("         WHERE x.attr IS NULL      / IS NOT NULL");
}

fn print_graph_types(store: &LazyGraphStore) {
    // A DML statement only marks DEFAULT dirty; bring it up to date before
    // reading it (a no-op unless dirty). Without this a fresh database
    // answered `graph type 'DEFAULT' not found` after its first INSERT.
    store.refresh_default_if_dirty();
    let cat = store.catalog();
    let entries = cat.list();
    if entries.is_empty() {
        println!("(no graph types)");
        return;
    }
    for (name, is_active) in entries {
        if is_active {
            println!("* {name}");
        } else {
            println!("  {name}");
        }
    }
}

fn handle_show(store: &LazyGraphStore, name: &str) {
    if name.eq_ignore_ascii_case("DEFAULT") {
        // Lazy refresh: pull the current schema from the live store
        // before pretty-printing. No-op when nothing has changed.
        store.refresh_default_if_dirty();
    }
    let cat = store.catalog();
    let lookup_key = if name.eq_ignore_ascii_case("DEFAULT") {
        "DEFAULT"
    } else {
        name
    };
    match cat.types.get(lookup_key) {
        Some(schema) => {
            let active_marker = if cat.active_name() == Some(lookup_key) {
                format!(" {C_DIM}(active){C_RESET}")
            } else {
                String::new()
            };
            println!("{C_BOLD}GRAPH TYPE {lookup_key}{C_RESET}{active_marker}");
            print_schema_colored(schema);
            if let Some(v) = cat.validation_for(lookup_key) {
                print_validation_summary(v);
            }
        }
        None => eprintln!("error: graph type '{name}' not found"),
    }
}

fn handle_show_current(store: &LazyGraphStore) {
    // A DML statement only marks DEFAULT dirty; bring it up to date before
    // reading it (a no-op unless dirty). Without this a fresh database
    // answered `graph type 'DEFAULT' not found` after its first INSERT.
    store.refresh_default_if_dirty();
    let cat = store.catalog();
    match cat.active_name() {
        None => println!("CURRENT GRAPH TYPE: (none)"),
        Some(name) => {
            // Lookup uses the canonical key — `active` already holds it.
            match cat.types.get(name) {
                Some(schema) => {
                    println!("{C_BOLD}CURRENT GRAPH TYPE: {name}{C_RESET}");
                    print_schema_colored(schema);
                    if let Some(v) = cat.validation_for(name) {
                        print_validation_summary(v);
                    }
                }
                None => eprintln!("error: active graph type '{name}' is missing from the catalog"),
            }
        }
    }
}

// ---- Colored schema renderer ----
//
// Mirrors `typing::format::format_schema` but emits ANSI codes consistent
// with the rest of the REPL output (labels bold cyan, type names green,
// arrows yellow, open-record marker magenta).

fn print_schema_colored(schema: &Schema) {
    // Same naming rule as `typing::format::format_schema`, so the two
    // renderers cannot disagree about what a node type is called: names
    // once there are edges to reference them from, none otherwise.
    let names = if schema.edges.is_empty() {
        None
    } else {
        Some(NodeTypeNames::of(schema))
    };
    if !schema.nodes.is_empty() {
        println!("{C_BOLD}Node types:{C_RESET}");
        for vt in schema.nodes.iter() {
            let label = match (&names, vt) {
                (Some(names), VariableType::Node(d)) => names
                    .get(d)
                    .map(|n| format!("{C_BOLD}{n}{C_RESET} = "))
                    .unwrap_or_default(),
                _ => String::new(),
            };
            println!("    {label}{}", color_variable(vt));
        }
    }
    if !schema.edges.is_empty() {
        if !schema.nodes.is_empty() {
            println!();
        }
        println!("{C_BOLD}Edge types:{C_RESET}");
        for vt in schema.edges.iter() {
            println!("    {}", color_variable_with(vt, names.as_ref()));
        }
    }
    if schema.nodes.is_empty() && schema.edges.is_empty() {
        println!("{C_DIM}(empty schema){C_RESET}");
    }
}

fn color_variable(vt: &VariableType) -> String {
    color_variable_with(vt, None)
}

fn color_variable_with(vt: &VariableType, names: Option<&NodeTypeNames>) -> String {
    match vt {
        VariableType::Node(d) => color_node_descriptor(d),
        VariableType::EdgeDirectional { desc, left, right } => format!(
            "{}{}{}",
            color_endpoint_with(left, names),
            color_edge_arrow(desc, true),
            color_endpoint_with(right, names),
        ),
        VariableType::EdgeNonDirectional { desc, left, right } => format!(
            "{}{}{}",
            color_endpoint_with(left, names),
            color_edge_arrow(desc, false),
            color_endpoint_with(right, names),
        ),
        VariableType::Union(a, b) => {
            format!("({}) | ({})", color_variable(a), color_variable(b))
        }
        VariableType::Group(t, _) => format!("group<{}>", color_variable(t)),
        VariableType::Null => "Null".to_string(),
        VariableType::Path => format!("{C_GREEN}PATH{C_RESET}"),
        VariableType::Scalar(t) => format!("{C_GREEN}{t}{C_RESET}"),
        VariableType::Zero => "⊥".to_string(),
    }
}

fn color_endpoint_with(vt: &VariableType, names: Option<&NodeTypeNames>) -> String {
    match vt {
        VariableType::Node(d) => match names.and_then(|n| n.get(d)) {
            Some(name) => format!("({C_BOLD}{name}{C_RESET})"),
            None => color_node_descriptor(d),
        },
        _ => format!("({})", color_variable(vt)),
    }
}

fn color_node_descriptor(d: &DescriptorType) -> String {
    let label = color_label_type(&d.label);
    let props = color_property_record(&d.props);
    match (label.is_empty(), props.is_empty()) {
        (true, true) => "()".to_string(),
        (false, true) => format!("(:{label})"),
        (true, false) => format!("({props})"),
        (false, false) => format!("(:{label} {props})"),
    }
}

fn color_edge_arrow(d: &DescriptorType, directed: bool) -> String {
    let body = color_edge_descriptor(d);
    let (open, close) = if directed {
        (
            format!("{C_YELLOW}-[{C_RESET}"),
            format!("{C_YELLOW}]->{C_RESET}"),
        )
    } else {
        (
            format!("{C_YELLOW}~[{C_RESET}"),
            format!("{C_YELLOW}]~{C_RESET}"),
        )
    };
    format!("{open}{body}{close}")
}

fn color_edge_descriptor(d: &DescriptorType) -> String {
    let label = color_label_type(&d.label);
    let props = color_property_record(&d.props);
    match (label.is_empty(), props.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!(":{label}"),
        (true, false) => props,
        (false, false) => format!(":{label} {props}"),
    }
}

/// Render a `LabelType` without a leading colon. Empty for `Star`/`Top`.
/// Composite labels (And/Or/Neg) are colored token-by-token.
fn color_label_type(lt: &LabelType) -> String {
    match lt {
        LabelType::Label(s) => format!("{C_BOLD}{C_CYAN}{s}{C_RESET}"),
        LabelType::Star | LabelType::Top => String::new(),
        LabelType::Empty => format!("{C_DIM}ε{C_RESET}"),
        LabelType::And(a, b) => {
            format!("{}&{}", color_label_inner(a), color_label_inner(b))
        }
        LabelType::Or(a, b) => {
            format!("{}|{}", color_label_inner(a), color_label_inner(b))
        }
        LabelType::Neg(inner) => format!("!{}", color_label_inner(inner)),
    }
}

fn color_label_inner(lt: &LabelType) -> String {
    match lt {
        LabelType::And(_, _) | LabelType::Or(_, _) => format!("({})", color_label_type(lt)),
        _ => color_label_type(lt),
    }
}

fn color_property_record(pt: &PropertyType) -> String {
    match pt {
        PropertyType::Open(m) if m.is_empty() => String::new(),
        PropertyType::Closed(m) if m.is_empty() => "{}".to_string(),
        PropertyType::Open(m) => format!("{{{}, {C_MAGENTA}*{C_RESET}}}", color_field_map(m)),
        PropertyType::Closed(m) => format!("{{{}}}", color_field_map(m)),
        PropertyType::Zero => format!("{C_DIM}⊥{C_RESET}"),
    }
}

fn color_field_map(m: &std::collections::BTreeMap<String, SimpleType>) -> String {
    m.iter()
        .map(|(k, v)| format!("{k} {}", color_simple_type(v)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn color_simple_type(t: &SimpleType) -> String {
    match t {
        SimpleType::Z => format!("{C_GREEN}INT{C_RESET}"),
        SimpleType::F => format!("{C_GREEN}FLOAT{C_RESET}"),
        SimpleType::B => format!("{C_GREEN}BOOL{C_RESET}"),
        SimpleType::S => format!("{C_GREEN}STRING{C_RESET}"),
        SimpleType::Star => format!("{C_MAGENTA}ANY{C_RESET}"),
        SimpleType::Zero => format!("{C_DIM}⊥{C_RESET}"),
        SimpleType::Null => format!("{C_MAGENTA}NULL{C_RESET}"),
        SimpleType::Date => format!("{C_GREEN}DATE{C_RESET}"),
        SimpleType::LocalDatetime => format!("{C_GREEN}LOCAL DATETIME{C_RESET}"),
        SimpleType::Union(a, b) => format!(
            "{} | {}",
            color_simple_type_atom(a),
            color_simple_type_atom(b)
        ),
        SimpleType::List(inner) => format!("{C_GREEN}LIST{C_RESET}<{}>", color_simple_type(inner)),
        SimpleType::Group(inner) => format!("group<{}>", color_simple_type(inner)),
        SimpleType::Record(fields) => format!("{{{}}}", color_field_map(fields)),
        SimpleType::Node => format!("{C_GREEN}NODE{C_RESET}"),
        SimpleType::Edge => format!("{C_GREEN}EDGE{C_RESET}"),
        SimpleType::Path => format!("{C_GREEN}PATH{C_RESET}"),
    }
}

fn color_simple_type_atom(t: &SimpleType) -> String {
    match t {
        SimpleType::Union(_, _) => format!("({})", color_simple_type(t)),
        _ => color_simple_type(t),
    }
}

fn handle_create_index(
    store: &LazyGraphStore,
    name: Option<String>,
    label: &str,
    prop: &str,
    kind: frogql::syntax::statement::IndexKindStmt,
) {
    use frogql::store::secondary_index::IndexKind;
    let store_kind = match kind {
        frogql::syntax::statement::IndexKindStmt::Hash => IndexKind::Hash,
        frogql::syntax::statement::IndexKindStmt::BTree => IndexKind::BTree,
    };
    let final_name = name.unwrap_or_else(|| {
        let suffix = match store_kind {
            IndexKind::Hash => "hash",
            IndexKind::BTree => "btree",
        };
        format!("{label}_{prop}_{suffix}")
    });
    let start = Instant::now();
    let result = store
        .secondary_indexes_mut()
        .build_declared(store, final_name, label, prop, store_kind);
    let elapsed = start.elapsed();
    match result {
        Ok(spec) => {
            let kind_str = match spec.kind {
                IndexKind::Hash => "HASH",
                IndexKind::BTree => "BTREE",
            };
            println!(
                "INDEX '{}' created ({} on (:{} {{{}}}), {} entries) in {:.3}s.",
                spec.name,
                kind_str,
                spec.label,
                spec.prop,
                spec.entries,
                elapsed.as_secs_f64(),
            );
        }
        Err(e) => eprintln!("error: {e}"),
    }
}

fn handle_drop_index(store: &LazyGraphStore, name: &str) {
    let dropped = store.secondary_indexes_mut().drop_named(name);
    if dropped {
        println!("INDEX '{name}' dropped.");
    } else {
        eprintln!("error: index '{name}' not found");
    }
}

fn print_indexes(store: &LazyGraphStore) {
    let idx = store.secondary_indexes();
    let specs = idx.list();
    if specs.is_empty() {
        println!("(no secondary indexes)");
        return;
    }
    use frogql::store::secondary_index::IndexKind;
    println!(
        "{:<40}  {:<6}  {:<22}  {:<14}  origin",
        "name", "kind", "label", "entries"
    );
    println!("{}", "-".repeat(100));
    for spec in specs {
        let kind = match spec.kind {
            IndexKind::Hash => "HASH",
            IndexKind::BTree => "BTREE",
        };
        let origin = if spec.auto { "auto" } else { "declared" };
        println!(
            "{:<40}  {:<6}  :{:<21}  {:>14}  {origin}",
            spec.name,
            kind,
            format!("{} {{{}}}", spec.label, spec.prop),
            spec.entries,
        );
    }
}

fn handle_validate(store: &LazyGraphStore, name: &str) {
    // A DML statement only marks DEFAULT dirty; bring it up to date before
    // reading it (a no-op unless dirty). Without this a fresh database
    // answered `graph type 'DEFAULT' not found` after its first INSERT.
    store.refresh_default_if_dirty();
    let lookup_key = if name.eq_ignore_ascii_case("DEFAULT") {
        "DEFAULT"
    } else {
        name
    };
    let schema = match store.catalog().types.get(lookup_key).cloned() {
        Some(s) => s,
        None => {
            eprintln!("error: graph type '{name}' not found");
            return;
        }
    };
    let start = Instant::now();
    let report = validate_against_data(store, &schema);
    let elapsed = start.elapsed();

    print_validation_report(&report, lookup_key, elapsed);

    let status = ValidationStatus {
        against_node_count: report.nodes_checked,
        against_edge_count: report.edges_checked,
        violations: report.total_violations(),
        validated_at_unix: now_unix(),
    };
    store.catalog_mut().record_validation(lookup_key, status);
}

fn print_validation_report(
    report: &ValidationReport,
    type_name: &str,
    elapsed: std::time::Duration,
) {
    println!(
        "Validated {} nodes, {} edges against GRAPH TYPE '{type_name}' in {:.3}s",
        report.nodes_checked,
        report.edges_checked,
        elapsed.as_secs_f64()
    );
    if report.ok() {
        println!("  OK: every element fits the schema.");
        return;
    }
    println!(
        "  Violations: {} node(s), {} edge(s)",
        report.node_violations, report.edge_violations
    );
    if !report.samples.is_empty() {
        println!("  Samples:");
        for v in &report.samples {
            let kind = match v.kind {
                ElementKind::Node => "node",
                ElementKind::Edge => "edge",
            };
            let label_part = if v.labels.is_empty() {
                "()".to_string()
            } else {
                format!(":{}", v.labels.join("&"))
            };
            let prop_part = if v.props.is_empty() {
                String::new()
            } else {
                let parts: Vec<String> = v.props.iter().map(|(k, t)| format!("{k}: {t}")).collect();
                format!(" {{{}}}", parts.join(", "))
            };
            println!("    {kind} {} ({}{}) ", v.id, label_part, prop_part);
        }
    }
}

fn print_validation_summary(v: &ValidationStatus) {
    let verdict = if v.violations == 0 {
        "OK".to_string()
    } else {
        format!("{} violation(s)", v.violations)
    };
    println!(
        "Last validated: {verdict} (against {} nodes, {} edges)",
        v.against_node_count, v.against_edge_count
    );
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `.timeout <secs>` / `.timeout off` / bare `.timeout` (which reports by
/// setting nothing, handled by the caller printing the result).
fn parse_timeout(arg: &str) -> Result<Option<std::time::Duration>, String> {
    match arg {
        "" | "off" | "none" | "0" => Ok(None),
        other => match other.parse::<f64>() {
            Ok(secs) if secs > 0.0 && secs.is_finite() => {
                Ok(Some(std::time::Duration::from_secs_f64(secs)))
            }
            _ => Err(format!(
                "'{other}' is not a positive number of seconds. Use '.timeout 60' or '.timeout off'."
            )),
        },
    }
}

/// `.vec` — read or write one vector-search knob.
///
/// The knobs come from the environment at startup, which is the right
/// default for a benchmark process and the wrong one for a session: on a
/// database that costs minutes to open, comparing arms cannot mean
/// reopening it per arm. Bare `.vec` prints the current setting together
/// with the counters of the last `NEAREST` query, so "which arm actually
/// ran" is one keystroke rather than an environment variable and a
/// restart.
fn handle_vec<G: frogql::model::graph_access::GraphAccess>(rt: &Runtime<'_, G>, arg: &str) {
    use frogql::runtime::vsearch::{Strategy, VecSource};

    let mut cfg = rt.vec_cfg();
    let parts: Vec<&str> = arg.split_whitespace().collect();
    match parts.as_slice() {
        [] => {
            println!(
                "strategy={} source={} level={} tau-eps={} memo-cuts={} debug={}",
                cfg.strategy.name(),
                cfg.source.name(),
                level_label(cfg.level),
                cfg.tau_eps,
                cfg.memo_cuts,
                cfg.debug
            );
            let s = rt.last_vec_stats();
            if s.arm.is_empty() {
                println!("(no NEAREST query has run in this session yet)");
            } else {
                s.print();
            }
            return;
        }
        [key, value] => {
            let ok = match *key {
                "strategy" => match Strategy::parse(value) {
                    Some(v) => {
                        cfg.strategy = v;
                        true
                    }
                    None => {
                        eprintln!("unknown strategy '{value}'. Use post|pre|interleave|memo.");
                        false
                    }
                },
                "source" => match VecSource::parse(value) {
                    Some(v) => {
                        cfg.source = v;
                        true
                    }
                    None => {
                        eprintln!("unknown source '{value}'. Use hnsw|localsort|globalsort.");
                        false
                    }
                },
                "level" => {
                    if value.eq_ignore_ascii_case("auto") || value.eq_ignore_ascii_case("free") {
                        cfg.level = None;
                        true
                    } else {
                        match value.parse() {
                            Ok(v) => {
                                cfg.level = Some(v);
                                true
                            }
                            Err(_) => {
                                eprintln!(
                                    "level wants a non-negative integer or 'auto', got '{value}'."
                                );
                                false
                            }
                        }
                    }
                }
                "tau-eps" | "tau_eps" => match value.parse() {
                    Ok(v) => {
                        cfg.tau_eps = v;
                        true
                    }
                    Err(_) => {
                        eprintln!("tau-eps wants a number, got '{value}'.");
                        false
                    }
                },
                "memo-cuts" | "memo_cuts" => match parse_bool(value) {
                    Some(v) => {
                        cfg.memo_cuts = v;
                        true
                    }
                    None => {
                        eprintln!("memo-cuts wants on|off, got '{value}'.");
                        false
                    }
                },
                "debug" => match parse_bool(value) {
                    Some(v) => {
                        cfg.debug = v;
                        true
                    }
                    None => {
                        eprintln!("debug wants on|off, got '{value}'.");
                        false
                    }
                },
                other => {
                    eprintln!(
                        "unknown knob '{other}'. Use strategy|source|level|tau-eps|memo-cuts|debug."
                    );
                    false
                }
            };
            if !ok {
                return;
            }
        }
        _ => {
            eprintln!("usage: .vec  |  .vec <knob> <value>");
            return;
        }
    }
    println!(
        "strategy={} source={} level={} tau-eps={} memo-cuts={} debug={}",
        cfg.strategy.name(),
        cfg.source.name(),
        level_label(cfg.level),
        cfg.tau_eps,
        cfg.memo_cuts,
        cfg.debug
    );
    rt.set_vec_cfg(cfg);
}

/// `auto` for an un-pinned search level, so a printed `0` never stands
/// for "nothing was pinned".
fn level_label(level: Option<usize>) -> String {
    match level {
        Some(n) => n.to_string(),
        None => "auto".to_string(),
    }
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}
