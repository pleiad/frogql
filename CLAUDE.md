# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What This Is

froGQL — a Rust graph database implementing ISO GQL path pattern matching with single-file storage. Distributed as a CLI binary (`frogql`, modelled on `sqlite3`), an embeddable library, and PyO3 Python bindings published to PyPI as `frogql`. Part of an academic research project (test names occasionally reference paper sections, e.g. `test_paper_example_s2_4`); a separate Python reference interpreter exists in a sister project but is not required to develop or use this crate.

The crate package, the user-facing binary, the Python module and the PyPI package are all `frogql`; the bindings import the library as `frogql_core` (a rename of the `frogql` package, so it does not clash with their own `frogql` module), the repository directory is still `gqlrust` for legacy reasons, and every environment variable is prefixed `FROGQL_`. Some internal identifiers and doc-comments still say "gqlite"; they are not part of any user surface and should be renamed opportunistically.

## Commands

```bash
# Local dev shortcuts (see `justfile`; these wrap the commands below).
# Install the runner once: `cargo install just` (or `winget install Casey.Just`).
# `just` with no args lists every recipe.
just lint        # fmt --check + cargo check + clippy -D warnings (CI parity)
just lint-fix    # rewrite formatting + apply machine-applicable clippy fixes
just fmt         # format only, no compile
just t [targets] # fast: lib unit tests + the targets you touched (~5 s)
just test        # full sweep, warmed in parallel — the pre-commit gate
just repl movies.gdb [--import-csv dir/ | --no-typecheck]   # rebuild + open REPL

# Underlying commands (what the recipes wrap):
# Full test sweep — lib unit tests + every integration test. Use the
# unqualified form so the set never drifts as tests are added:
cargo test                       # everything (lib + tests/it + bench_test + bin harnesses)
cargo test --lib                 # just the in-crate unit tests (fast)
# Every integration test is a module of ONE binary, `tests/it/` (its
# main.rs says why). A file in `tests/` is a crate of its own, linked
# separately, and macOS charges a first-execution cost per freshly linked
# test binary (~5-8 s each, at 0% CPU) — the tests themselves total ~5.5 s.
# 97 files were 97 links and 97 of those costs, serialised. What remains is
# five binaries (lib, `it`, `bench_test`, `ldbc_bench`'s harness, the
# doctests): every other bin says `test = false` (see *Conventions*).
# `just test` still links everything and warms them in parallel first.
#
# Do NOT re-diagnose this as "macOS rescanning" without measuring — an
# earlier version of this note claimed that and was wrong.
cargo test --test it -- runtime_test:: typecheck_test:: parser_test::

# Single test / single file: filters are module paths inside `it`
cargo test --test it runtime_test::test_join_star_any_label -- --exact
cargo test --test it parallel_edge_test::     # one integration file

# Strict clippy (run before every commit)
cargo clippy --workspace --all-targets -- -D clippy::all

# Build all binaries (defaults: `repl` + `bench` features on)
cargo build --release

# Interactive REPL
./target/release/frogql movies.gdb --import-csv path/to/csv_dir/   # create + open
./target/release/frogql movies.gdb                                 # open existing
./target/release/frogql movies.gdb --no-typecheck                  # skip typecheck for the session
./target/release/frogql movies.gdb --no-auto-indexes               # skip the secondary-index auto-build at open

# Python bindings (builds cdylib, installs `frogql` into the active venv)
cd python && source <your-venv>/bin/activate && pip install maturin && maturin develop --release
# For wheels to ship to other machines:
cd python && maturin build --release   # output in target/wheels/

# Browser WASM bindings (frogql-wasm)
rustup target add wasm32-unknown-unknown            # one-time
cargo test -p frogql-wasm                           # host tests of the engine core (query_json/dm_json)
cargo build -p frogql-wasm --target wasm32-unknown-unknown
# Generate the publishable npm package (web target); release-wasm.yml runs the same:
cargo install wasm-pack && wasm-pack build wasm --target web --out-dir pkg
```

### Diagnostic env vars

Runtime/store toggles for A/B testing and tracing (set to `1` unless noted). Each optimization has a kill switch so a differential test can pin "optimized ≡ baseline". User-facing tutorial with measured costs per mode: `docs/modes-options.md`.

**A switch a `Runtime` consults is also a value**: a field of
`runtime::cfg::RuntimeCfg`, which `Runtime::new` fills from these
variables (`RuntimeCfg::from_env`) and `Runtime::set_cfg` overrides per
runtime. `FROGQL_DISABLE_REPEAT_UNROLL` is `optimizer::OptimizerCfg`
(`compile_query_with_cfg`), the vector knobs are `VecCfg`, and
`FROGQL_DISABLE_VECTORS` is `VectorStore::disable`. The rest — the store's
open-time choices and the trace/debug prints — stay environment-only.
**Tests set the field, never the variable**: an environment variable is
process-global, and every integration test shares one process
(`tests/it/`). A test that needs the variable itself runs as a child
process, as `overlay_index_test` does.

| Var | Effect |
|---|---|
| `FROGQL_LTJ_SOURCE=build` | ignore `<db>.ltj` and rebuild the LTJ index from the graph (the kill switch the persistence differential test A/Bs against) |
| `FROGQL_DISABLE_LTJ_DELTA` | drop the cached LTJ index after every DML instead of maintaining a delta beside it — the kill switch `tests/it/ltj_delta_test.rs` A/Bs against |
| `FROGQL_LTJ_PERSIST=0` | build the LTJ index but do not write `<db>.ltj`. The index is written automatically the first time a database is opened without a usable sidecar; this declines the file, not the index |
| `FROGQL_LTJ_REPR=compact\|array` | which physical representation the LTJ `TripleIndex` is built in (**default `compact`**): six LOUDS succinct tries (issue #66) or six sorted arrays — compact is ~2.9× smaller and, since the succ-0 tables landed, within noise of array on most LDBC IC (IC5 1.5×, IC8 3.4×, the rest 0.5–1.0×); differential suite `tests/it/compact_ltj_test.rs`, size/build stats via the `ltj_index_stats` bin. `FROGQL_LTJ_COMPACT` is honoured as a legacy alias (`0` means arrays) |
| `FROGQL_DISABLE_ANYDIR_LTJ` | force the hash-join fallback for any-direction (`-[e]-`) patterns instead of the mirrored-index LTJ (`try_ltj_mixed`); checked at the *call site* (`RuntimeCfg::anydir_ltj`) so the mirror is never built when disabled |
| `FROGQL_DISABLE_SEEDED_REPEAT` | force the legacy global repetition path instead of the seeded adjacency traversal |
| `FROGQL_DISABLE_REPEAT_UNROLL` | keep bounded `{n,m}` repetitions as `Repeat` instead of unrolling to a Union |
| `FROGQL_DISABLE_SHORTEST_BFS` | force the generic k-shortest-walk enumerator instead of the BFS fast-path |
| `FROGQL_DISABLE_INDEX_FOLD` | skip the LTJ secondary-index constant-folding / range-folding pre-pass |
| `FROGQL_VEO=simple\|adaptive` | which variable elimination order runs (**default `adaptive`**). `adaptive` re-picks the next variable per binding from the subtree sizes the iterators report; `simple` fixes the order before the search and is the escape hatch the differential suite `tests/it/veo_adaptive_test.rs` A/Bs against |
| `FROGQL_DEBUG_VEO` | print the executed VEO and the candidate bindings the search descended into |
| `FROGQL_DISABLE_OPTIONAL_PUSHDOWN` | evaluate OPTIONAL MATCH globally + left-join instead of per-row bind-pushdown |
| `FROGQL_DISABLE_MATCH_PUSHDOWN` | run a later plain MATCH clause as if nothing were bound, then join, instead of restricting its shared node variables to the values the earlier clauses bound — the kill switch `tests/it/match_pushdown_test.rs` A/Bs against |
| `FROGQL_DISABLE_EXISTS_PIN` | force materialise-once for correlated EXISTS instead of pinned LTJ probes |
| `FROGQL_DISABLE_VALUE_SUBQUERY_PIN` | force an unrestricted materialise-once for `VALUE { … }` subqueries: turns off both the per-row pinned regime and the restriction of a materialised body to the projected rows' correlation values — the kill switch `tests/it/value_subquery_pushdown_test.rs` A/Bs against |
| `FROGQL_DISABLE_AUTO_INDEXES` | skip the secondary-index auto-build at open |
| `FROGQL_DISABLE_OVERLAY_INDEX` | drop the overlay-side secondary-index delta, so any staged node mutation sends every indexed lookup to a scan — the kill switch `tests/it/overlay_index_test.rs` A/Bs against |
| `FROGQL_AUTO_INDEX_KINDS=both\|hash\|btree\|none` | which kinds the auto-builder produces (default `both`). `hash` serves `=`, `btree` serves ranges and ORDER BY; the pair is two full copies of the postings, so an equality-only workload can decline half. CLI sugar: `--auto-indexes <k>` |
| `FROGQL_ORDERBY_FORCE=pdqsort\|topk\|btree` | force one ORDER BY strategy: `pdqsort` / `topk` bypass the btree-LTJ-real top-k; `btree` takes it even on an anchored pattern, which the default declines (the kill switch for the anchor rule) |
| `FROGQL_DEBUG_INDEXES` | print auto-built indexes + pinned variables |
| `FROGQL_TRACE_OPEN` | print per-phase open latency (see *Open-time performance*) |
| `FROGQL_VEC_STRATEGY=post\|pre\|interleave\|memo` | which vector-search evaluation strategy runs (default `post`). `interleave` and `memo` are the two in-LTJ algorithms; `inltj` is an accepted alias for `interleave`. See `docs/internals/vector-search.md` |
| `FROGQL_VEC_SOURCE=hnsw\|localsort\|globalsort` | where the nearest-first ranking comes from. `hnsw` and `globalsort` share the same walk and differ only in build cost + exactness; `localsort` ranks just the current visit's candidates and never re-scans. The two exact sources are what the strategies are pinned equivalent in |
| `FROGQL_VEC_LEVEL=<n>` | VEO position of the vector-search variable (`interleave` / `memo` only, clamped to just before the first lonely var) |
| `FROGQL_VEC_TAU_EPS=<f>` | relative slack on the top-k threshold cut; an approximate cursor's order is only approximately sorted |
| `FROGQL_DISABLE_MEMO_CUTS` | drop `memo`'s two phase-2 walk cuts (`k` held, every candidate seen), leaving only the threshold cut — the kill switch the differential test A/Bs against |
| `FROGQL_DISABLE_VECTORS` | ignore every vector sidecar; queries see no vector attribute |
| `FROGQL_DEBUG_VEC` | print the executed vector-search arm and its counters |

### While iterating

`just t [targets...]` — the in-crate unit tests plus whichever integration
targets you touched. **~5 seconds.** This is what runs between edits.

The full sweep is a **pre-commit** gate and not a per-edit one. Running it
after every change costs minutes for no information: its wall clock is not
the tests (they total ~5 s), it is a first-execution cost macOS charges per
freshly linked binary, and a one-line edit under `store/` relinks every
test binary.

### Pre-commit checklist for Rust changes (non-negotiable)

1. `just fmt` (or `just lint-fix` to also apply clippy fixes)
2. `just lint` — fmt-check + `cargo check` + clippy `-D warnings`
3. **`just test`** — the full sweep. It links every target, warms them 16-wide
   in parallel, then runs; the warming is what turns ~30 minutes of serial
   waiting into ~30 seconds (see the recipe for why). Skipping the sweep has
   burned commits before, e.g. a `--` line-comment lexer change broke `-->`
   edge sugar across three test suites. fmt + clippy alone do not catch
   lexer/grammar regressions.
4. Stage + commit.

**Before a *class* of failure, grep instead of iterating.** When the sweep
reports a test asserting behaviour a change deliberately altered, search the
whole test tree for that construct and fix every site at once. Re-running the
sweep to discover the next one costs a full sweep per site — four of them,
in the `-->` case.

## Workspace layout

Cargo workspace with four members and `resolver = "2"`:
- `.` (root) — the `frogql` library crate + CLI binaries under `src/bin/`:
  - `frogql` — interactive REPL with line editing (rustyline). **Requires `repl` feature.**
  - `bench_queries` — generic benchmark runner
  - `bench_setup` — downloads + extracts LDBC datasets via ureq + zstd + tar. **Requires `bench` feature.**
  - `ldbc_bench` — LDBC interactive-complete benchmark driver (queries in `bench/ldbc-queries/*.toml`). **Requires `bench` feature.**
  - `internal_bench` — gqlite-only diagnostic bench (typechecker on/off, lazy/disk backend, RSS, scaling)
  - `convert_edgelist` — edge-list format converter
  - `ltj_build` — build the LTJ index once and write it to `<db>.ltj`, so
    opening the database reads it instead of recomputing it
  - `import_ttl` — streaming N-Triples/Turtle importer for literal-free
    triple dumps (IMGpedia shape: `img:S img:Pnn img:O .`). Writes the
    modern format (CSR + name table + node locs + edge topo) record by
    record as it reads, so it never builds a `MemoryGraphStore`; peak RSS
    is ~20 B/edge + 16 B/node. `--nodes-from <file>` additionally creates a
    node per subject of another dump — for the vector file, an image with a
    descriptor but no triple, which otherwise shrinks the *search corpus*
    without changing any answer (only `globalsort`/`hnsw` read the corpus;
    `localsort` ranks the pattern's candidates and cannot tell). See
    `wikidata/README.md`
  - `sparql_query` — run one SPARQL `SELECT` against a `.gdb`
    (`--import-ttl` for the layout `import_ttl` writes, `--explain` for
    the GQL it translates to, `--gql` for an A/B). **Requires `sparql`
    feature.** See *SPARQL frontend* below
  - `vec_build` — offline builder for a vector-attribute sidecar (`<db>.vec.<attr>`) + its HNSW
  - `vec_bench` — post-filter vs pre-filter vs in-LTJ vector-search harness
  - `vec_sweep` — the same comparison over a *real* database and a file of
    queries: opens once, switches arms via `Runtime::set_vec_cfg`, emits
    CSV with the executed arm alongside the requested one. Defaults to the
    study's eight arms and a **five-minute budget per run** (`--timeout
    off` removes it), since an arm that cannot finish is the case it
    exists to survive; `--levels` defaults to `0`, where `memo` cannot win
    by construction, and takes `auto` for no pin at all. Emits a
    **`recall`** column measured against one exact reference run per query
    (`post+localsort`, taken before the sweep; one suffices because every
    strategy agrees under an exact source). Without it an `hnsw` row and a
    `localsort` row are not comparable — `hnsw` is approximate, so a lower
    latency can mean it skipped answers, and `rows` does not catch that
    because an approximate walk can return the same *number* of rows and a
    different *set*. `--no-recall` skips the reference pass
- `python/` — the `frogql-py` crate: a `cdylib` exposing a PyO3 extension module named `frogql`. Depends on `frogql_core = { package = "frogql", path = "..", default-features = false }` so the wheel ships only the library half (no rustyline/ureq/etc.). Built and installed with maturin (`maturin develop` for local dev, `maturin build --release` for wheels). Maturin installs into whichever venv is active.
- `node/` — the `frogql-node` crate: a `cdylib` exposing a napi-rs extension named `frogql`. Same `default-features = false` discipline as `python/`. Built and packaged via `@napi-rs/cli` (see `node/package.json` scripts). Distributed on npm as a host package (`frogql`) plus five platform sub-packages (`frogql-darwin-x64`, `frogql-darwin-arm64`, `frogql-linux-x64-gnu`, `frogql-linux-arm64-gnu`, `frogql-win32-x64-msvc`) declared in `optionalDependencies`; npm picks the right one at install time. The host's `index.js` (platform dispatcher) and `index.d.ts` (TS types) are auto-generated by `napi build` but **checked into git** — required so the publish job can ship them without rebuilding. Toolchain is **@napi-rs/cli 3.x** with Rust crates `napi = "3.10"` / `napi-derive = "3.5"` (`napi-build` stays `"2"` — no 3.x is published). The 3.x config in `package.json` uses `napi.binaryName` + `napi.targets` (the 2.x `napi.name` + `napi.triples.additional` are deprecated). The 3.x-generated loader detects musl through a guarded three-strategy chain (filesystem → `process.report` → child-process `ldd`), each falling back to `null`/glibc; this replaced the 2.x loader whose unguarded `process.report.getReport().header` threw `Cannot read properties of undefined` in embedded hosts like the VS Code extension host on Linux, aborting activation before any frogql call. **Keep `napi` at ≥3.10**: `napi-derive` 3.5's generated code references `bindgen_prelude` symbols absent from `napi` 3.8, so a looser `"3"` can resolve an incompatible runtime (the committed `Cargo.lock` pins the exact pair).
- `wasm/` — the `frogql-wasm` crate: a `cdylib` (+ `rlib` for host tests) exposing a `wasm-bindgen` module for the **browser**. Same `default-features = false` discipline. Wraps **`MemoryGraphStore`** only (no filesystem in the browser): `open_json(json)` → `Connection` with `execute(query, limit?)`, `to_json()`, `schema()`, `node_count`, `edge_count`. Read queries return row objects; INSERT/SET/DELETE work in RAM via the overlay; DDL / `CREATE INDEX` are rejected (no catalog/index in-memory). Persistence is the JSON string from `to_json()` round-tripped through `open_json` (store it in IndexedDB). Build for the browser with `wasm-pack build --target bundler` (needs `wasm-pack` + the `wasm32-unknown-unknown` target); the engine core (`query_json`/`dm_json`) has host-target unit tests runnable via `cargo test -p frogql-wasm`. See `docs/internals/wasm-browser-plan.md`.

`resolver = "2"` is required: with v1, building the python crate `--target X` (cross-compile) unifies features globally and drags in the library's default `repl` + `bench` features even when `default-features = false` is set on the dep. That pulled `ureq → ring`, which fails to cross-build on the manylinux2014 aarch64 container. Resolver v2 computes features per-target and isolates the wheel build. Same trick keeps the node crate's wheels clean.

Top-level dirs: `src/` (library: parser, elaborate, typing, optimizer, runtime, model, store), `tests/` (integration), `examples/*.gdb` (committed sample databases), `docs/internals/` (architecture write-ups — see `JOIN_STRATEGY_NOTES.md`, `implemented-optimizations.md`, `storage-architecture.md`, `iso-gql-gaps.md`), `bench/` (LDBC scaffolding; `bench/data/` is gitignored, downloaded via `bench_setup`).

**Python API** (`python/src/lib.rs`): `frogql.open(path)`, `frogql.import_json`, `frogql.import_json_str`, `frogql.import_csv`, and a `Connection` class (`execute(query, limit)`, `schema()`, `graph_types()`, `node_count`, `edge_count`). `execute` returns a list of dicts: `{alias: value}` rows when `RETURN` is present (unaliased projections fall back to `col0`, `col1`, …); otherwise `{var: {kind, id, labels, props}}` per pattern variable plus a `_paths` key (list per comma-join sub-pattern, each a list of node/edge dicts in match order). `Connection` is `unsendable` (not thread-safe). `frogql.open` is SQLite-style create-on-open (`LazyGraphStore::open_or_create`): a missing path yields an empty DB (DEFAULT active) ready for `INSERT` + `save()`, mirroring `sqlite3.connect`. It also eagerly warms the LTJ TripleIndex; the Arc is reused across every `execute`.

**Node API** (`node/src/lib.rs`): same module + class surface as Python, camelCased per napi-rs convention: `open(path)`, `importJson`, `importJsonString`, `importCsv`, and `Connection` with `execute(query, limit?)`, `save()`, `schema()`, `graphTypes()`, `nodeCount`, `edgeCount`. Polymorphic `execute()` returns `unknown` in TS; cast to one of the exported interfaces (`SchemaSummary`, `GraphTypeSummary`, `NodeRef`, `EdgeRef`, `DmCounters`, `DdlOk`, `IndexResult`, `IndexSummary`) per statement kind. `schema()` and `graphTypes()` return strongly-typed structs directly. `Connection` is `unsafe impl Send` — napi runtime is single-threaded per V8 isolate so Sync is not required. `open()` is SQLite-style create-on-open (missing path → empty DB) and eagerly warms the TripleIndex, same as Python.

## Dependencies and feature gating

Always-on: `serde` + `serde_json` (model serialization), `thiserror` (error types). These are the only deps the Python wheel pulls.

Optional, behind features (default on for local `cargo build`):
- `repl = ["dep:rustyline", "dep:signal-hook"]` — only `src/bin/frogql.rs` uses them. `signal-hook` is there so Ctrl-C stops the running query instead of the process; std has no signal API.
- `bench = ["dep:sysinfo", "dep:toml", "dep:ureq", "dep:zstd", "dep:tar"]` — `bench_setup` (download/extract) and `ldbc_bench` (RSS reporting + TOML query specs) only.

- `sparql = ["dep:spargebra"]` — the SPARQL frontend (`src/sparql/`, `compile_sparql_with`, `Connection::query_sparql`, the `sparql_query` bin). `spargebra` needs Rust 1.87, above the library's 1.71 floor, which is why it is a feature and `rust-version` stayed put: that floor covers the library *without* features.

`default = ["repl", "bench", "sparql"]` so plain `cargo build`, CI, and local dev see the same dependency surface, and `cargo test` covers the SPARQL tests (`tests/it/main.rs` gates `sparql_test` on the feature). The `python/Cargo.toml` opts out via `default-features = false`; combined with workspace `resolver = "2"`, the wheel build never touches `ring/ureq/zstd/tar/rustyline/sysinfo/toml`. **Do not** add a new always-on dep for a bench- or REPL-only crate; gate it behind the appropriate feature and add `required-features = [...]` to the bin entry.

Dev: `proptest` (used by `aggregates_proptest`, `lattice_proptest`, `multi_match_proptest`).

## Releases (PyPI + npm in lock-step)

One git tag fires all four registries (crates.io crate, PyPI wheel, native npm, browser WASM npm) plus the standalone CLI binaries. Pushing `v*` triggers:
- `.github/workflows/release.yml` → **owned by [`dist`](https://axodotdev.github.io/cargo-dist) (cargo-dist); do not hand-edit.** Builds the `frogql` CLI for five targets on native runners (`macos-14`, `macos-15-intel`, `ubuntu-22.04`, `ubuntu-22.04-arm`, `windows-2022` — no cross-compilation), packages `.tar.xz` / `.zip` archives, emits `frogql-installer.sh` + `frogql-installer.ps1`, and creates the GitHub Release every other artifact hangs off. Config lives in `dist-workspace.toml` (workspace-level: targets, installers, `install-path = "~/.local/bin"`) and `[package.metadata.dist]` in the root `Cargo.toml` (package-level: `default-features = false`, `features = ["repl"]`, and `binaries."*" = ["frogql"]` so the bench/dev bins stay out of the archives). Turning off `bench` here is load-bearing for the same reason the Python crate does it — it pulls `ureq → ring`. Regenerate with `dist init` (bumps `cargo-dist-version` and rewrites the workflow) after editing either config; `dist plan` reports drift, `dist build` builds the host target locally.
- `.github/workflows/release-pypi.yml` → builds wheels (Linux x86_64+aarch64, macOS x86_64+arm64, Windows x86_64; manylinux2014, abi3-py38) + sdist, uploads via `MATURIN_PYPI_TOKEN`, runs in the `pypi` GitHub Environment for required-reviewers gating. **Also** carries the `crates-io` job: publishes the root library crate (`frogql` on crates.io) via `cargo publish --locked` with `CARGO_REGISTRY_TOKEN`, runs in the `crates-io` GitHub Environment, idempotent (skips if the version is already on crates.io). The crate ships only the library half via the `include` whitelist in the root `Cargo.toml` (no `examples/*.gdb`, `tests/`, or `bench/` — those blow past crates.io's 10 MiB compressed limit).
- `.github/workflows/release-npm.yml` → 5-target build matrix (mac arm64 native, mac x64 cross-compiled from arm64, linux x64 native, linux arm64 via zig, windows x64 native), publishes the host `frogql` package plus the 5 platform sub-packages via **trusted publishing** (see below), runs in the `npm` GitHub Environment. Pre-release versions (any with a `-` like `0.2.0-rc.3`) land on dist-tag `next`; clean `v0.2.0` lands on `latest`.
- `.github/workflows/release-wasm.yml` → single platform-independent build (`wasm-pack build wasm --target web`), publishes the **`frogql-wasm`** npm package (unscoped, consumed as `import init, { open_json } from "frogql-wasm"`). Reuses the `npm` Environment and the same trusted-publishing setup. WebAssembly is portable, so there's no build matrix. Same dist-tag logic and idempotent skip-if-exists as the napi job. The `web` target (not `bundler`) is deliberate: it needs no `vite-plugin-wasm` in the consumer.

Cut a release by bumping **six files** in lock-step plus regenerating `Cargo.lock` (auto on any `cargo build`):
- `Cargo.toml` (root crate, semver — this is the version `cargo publish` ships to crates.io; the source of truth)
- `python/pyproject.toml` (PEP 440 form: `0.2.0rc3`)
- `python/Cargo.toml` (semver: `0.2.0-rc.3`)
- `node/Cargo.toml`
- `node/package.json` (host version + the 5 `optionalDependencies` versions)
- `wasm/Cargo.toml` (semver; the published `frogql-wasm` version is derived from it by wasm-pack)

Also run **`just embed-wasm`** and commit the result. `frogql --serve`
compiles `explorer/embed/` into the binary so it works from a bare
`cargo install`, which means that copy is what ships and nothing
rebuilds it — the same trap `node/index.js` has, and 0.5.6/0.5.7 are
what it looks like unhandled: both shipped a `--serve` that printed
build instructions instead of serving. CI diffs the generated JS shim
against the committed one, which catches a changed *surface*; a change
confined to the engine's internals it cannot see, so the bump is where
the refresh has to happen.

Then `git tag vX.Y.Z && git push origin vX.Y.Z`. All four registries reject re-publishing, so always bump. The npm release also requires `node/index.js` + `node/index.d.ts` to be committed at the tagged SHA; **regenerate them with `npm run build` inside `node/` on every version bump**, not only when the API surface changes, and commit the diff.

The "every bump" part is easy to miss and was: `napi build` bakes the version into the loader's `NAPI_RS_ENFORCE_VERSION_CHECK` guard, one copy per platform, so a committed `index.js` generated at `0.4.2` still said `0.4.2` at `0.5.1` — fourteen stale literals in a file nobody re-reads. It is dormant because the check is opt-in (`NAPI_RS_ENFORCE_VERSION_CHECK` unset means skip), which is exactly why it survived two releases: a consumer who *does* set it gets "Native binding package version mismatch, expected 0.4.2" on a correctly-installed 0.5.1.

**`import_json_str` / `importJsonString` take the JSON itself, not a path.**
`import_json` wraps `MemoryGraphStore::from_file`, so a caller holding a
graph it just built in memory had to serialise it to a temporary file
purely so this library could read it back. That intermediate file is the
concrete complaint people building a loader arrive with, and
`MemoryGraphStore::from_json_str` — which the WASM binding has used since
it existed — removes the need for it; the two native bindings simply never
exposed it. Same format, same overwrite-the-destination behaviour. Worth
reaching for whenever a loader would otherwise write a file it does not
want: on 2 400 nodes / 4 000 edges the JSON route costs 33 ms against
560 ms for the best statement-based loader and 13 426 ms for the naive one.

**npm auth is trusted publishing (OIDC), not a token.** All seven npm
packages have a trusted publisher configured on npmjs.com, each pinned to
three things: the repo `pleiad/frogql`, the **workflow filename**
(`release-npm.yml` for the six native packages, `release-wasm.yml` for
`frogql-wasm`), and the GitHub Environment `npm`. At publish time the npm
CLI trades the job's OIDC identity for a short-lived, package-scoped
token, so there is no `NPM_TOKEN` secret in either workflow.

What breaks it, all of it silently until a release runs:
- **Renaming either workflow file.** The publisher is keyed on the
  filename. The config is immutable on npm's side, so recovery is delete
  and recreate, once per package.
- **Dropping `environment: npm` from the publish job, or `id-token:
  write` from the workflow permissions.** Both are part of the identity
  the publisher matches.
- **Pinning npm below 11.5.1.** OIDC publishing landed there, and Node 20
  ships npm 10 — `check-latest: true` tracks the latest Node 20.x, not a
  newer npm, so each publish job runs `npm install -g npm@latest` first.
  Without it npm falls back to looking for a token and fails **E404**,
  which reads as a permissions problem rather than a too-old client.
- **A new platform sub-package.** It needs its own trusted publisher
  before its first publish, with **Allow `npm publish`** ticked: the
  workflows run `npm publish`, and the default grant only covers
  `npm stage publish`.

Historical note, because the error is misleading: npm answers an
unauthorised `PUT` with **404, not 403**, so as not to leak whether a
package exists. A `404 Not Found - PUT .../frogql` on a package you own
means the credential was rejected, not that the name is wrong. That is
how the v0.4.0 release failed on all seven packages at once, when the
granular token minted 2026-05-20 hit its 90-day ceiling between the
0.3.0 release (2026-08-14, day 86) and 0.4.0 (2026-09-04, day 107).
Trusted publishing removes that expiry class entirely.

**npm publish quirks** to know about:
- The host's `npm publish` runs with `--ignore-scripts`. A `prepublishOnly` hook would call `napi pre-publish` (3.x; `prepublish` in 2.x) which recursively re-publishes every platform sub-package and trips 409s on re-runs.
- The platform sub-packages publish from `npm/<triple>/` dirs created at workflow time by `napi create-npm-dirs` (napi 3.x; reads `napi.targets` from `node/package.json`); `napi artifacts --output-dir artifacts --npm-dir npm` then moves the downloaded `.node` binaries into each. The aarch64-linux-gnu cell cross-compiles with `napi build … --use-napi-cross` (3.x replacement for the 2.x `--zig` flag).
- The publish step is idempotent: each candidate is checked with `npm view <pkg>@<version>` first and skipped if already on the registry. Platform publish failures are soft (warning) so a temporary block on one target doesn't kill the run; the host publish always proceeds.
- **First-time publish of any `*-win32-*` platform package can trip npm's anti-squatting spam filter.** When that happens, open a ticket at https://www.npmjs.com/support describing the multi-package release pattern; whitelisting takes 24–72 h.

Local downstream dev:
- Python: `cd python && maturin develop --release` from the venv replaces the pip-installed wheel with a local build; drop `--release` for fast debug iteration.
- Node: `cd node && npm install && npm run build` produces `frogql.<platform>.node` + refreshes `index.js`/`index.d.ts` in place; `npm test` runs the smoke suite, `npm run typecheck` runs `tsc --noEmit` against `__test__/types.test.ts`.

## Architecture

### Compiler pipeline

`parse → elaborate → typecheck → optimize → run`. Elaboration (`src/elaborate/`) performs ISO-mandated semantic lowering: `(x:L {k: v})` becomes `(x:L) WHERE x.k = v`. The `:` vs `is` split inside descriptors distinguishes value filters from type ascriptions — `{name is str}` stays in the descriptor's `PropertyType`, while `{name: 'Alice'}` is hoisted. Descriptors carry a `value_filters` field that the parser populates and elaboration drains; after elaboration it is always empty. Elaboration also **hoists every filter to the scope ISO evaluates it in** (`src/elaborate/hoist.rs`, issue #99): a descriptor lowers to a filter on its own element, but §16.4 GR 9 / §22.6 evaluate it over the combined multi-path binding, so `Join(n, Filter(m, m.k = n.k))` becomes `Filter(Join(n, m), m.k = n.k)` and a run of simple clauses merges when a predicate crosses the boundary between them (§14.3). Union arms, repetitions and `Selected` are opaque to it; an unplaceable filter stays put so an unbound reference is still a type error. Because it runs near the end of `elaborate_query`, both the typechecker and the runtime see the corrected scope without a special case of their own.

**A `WHERE` conjunct teaches the checker what the inline filter does** (`src/elaborate/where_types.rs`, the last step of `elaborate_query`, after `hoist` fixes each filter's scope). The checker learns an element's type from its descriptor alone — (Tcon)/(Tfail) leave the environment unchanged — so the inline `{k: 'a'}` recorded `k : str` in the descriptor and the equivalent `WHERE x.k = 'a'` recorded nothing: `WHERE t.k = 'a' AND t.k = 3` ran while `(t {k: 'a'}), (t {k: 3})` was proven empty. Each top-level conjunct `x.k = <literal>` or `x.k IS T` now meets its type into every descriptor binding `x` **inside the filtered pattern**, and the conjunct stays, so a row the descriptor rejects is one the condition rejects. The limits are what keep that true: conjuncts only (not under `OR`/`NOT`); no type that admits null; never into a `Repeat`/`Questioned` (group degree) or a selective `Selected` interior (only its endpoints); a closed record gains no key. The `WHERE` of an OPTIONAL or EXISTS body narrows the body's copy of a shared variable, never the outer binding. `tests/it/where_types_test.rs` pins every limit against an oracle that hides each conjunct as `(c OR false)`. Note the AND typing still declares a condition impossible only when *both* operands are, so `WHERE t.k = 'a' AND t.k > 5` warns but runs.

The optimizer is reserved for performance-preserving transforms (predicate pushdown, label-index selection, LTJ join rewriting).

### Entry points

- `Connection::open(path)` (`src/connection.rs`) — **the embedded Rust API**, the counterpart of the Python/Node `Connection`: `execute` / `query` / `save`, routes queries, DML and DDL, keeps the TripleIndex warm and delta-refreshed across DML. User guide `docs/rust-embedding.md`, tests `tests/it/connection_test.rs`. The bindings still carry their own copy of this dispatch; a change to it belongs in all three
- `compile_sparql_with(&Schema, input, &SparqlMapping) → CompileResult` and `Connection::query_sparql` — the SPARQL frontend (feature `sparql`; see *SPARQL frontend*)
- `compile(query) → PathPattern` — parse + elaborate + typecheck + optimize a path pattern string
- `compile_query(input) → Query` — parse a full `MATCH ... WHERE ... RETURN` query
- `compile_query_with(&Schema, input) → Query` — same, but typechecks against a custom schema (used by REPL/Python bindings to honor the active GRAPH TYPE)
- `compile_query_with_diagnostics(input) → CompileResult` and `compile_query_with_diagnostics_with(&Schema, input)` — same as above but return structured `CompileError` with span info; used by tooling that wants more than a `String`
- `compile_unchecked` / `compile_query_unchecked` — skip the typechecker (escape hatch for bench/test scaffolding)
- `parser::parse_statement(input) → Statement` — top-level parser that distinguishes a query from catalog DDL (`CREATE` / `USE` / `DROP / SHOW / VALIDATE GRAPH TYPE`)
- `Runtime::new(graph).run(&pattern)` — execute against any `GraphAccess` backend
- `Runtime::with_triple_index(graph, Arc<TripleIndex>)` — construct with a pre-built shared index (REPL / Python `Connection` build once at open and pass the same Arc to every Runtime)
- `Runtime::warm_triple_index() -> Arc<TripleIndex>` — force the cache to build now and hand back the Arc for sharing
- `Runtime::run_query(&query, limit)` — execute with RETURN projection
- `Runtime::run_with_limit(&pattern, limit)` — early termination after N results
- `Runtime::invalidate_caches()` — brings the cached `TripleIndex` (and the any-direction mirror) up to date with a `TripleDelta` and clears the EXISTS / value-subquery memos; called after every successful DML. Falls back to dropping the index when no delta can express the change
- `runtime::dm::run_dm(&store, &dm, schema_for_validation)` — execute one ISO §13 data-modifying statement (INSERT / DELETE / DETACH DELETE). `schema_for_validation` is `Some(&Schema)` only when G2000 should fire (active type is neither DEFAULT nor absent)
- `LazyGraphStore::open_or_create(path)` — sqlite3-style; creates an empty `.gdb` if `path` doesn't exist, then opens it
- `LazyGraphStore::save(path)` — atomic save of the merged base+overlay view (tmp+rename); refreshes DEFAULT before persisting
- `LazyGraphStore::materialize_to_graph()` — decode the merged view into an in-RAM `MemoryGraphStore` with compacted IDs; used by `save` and the dump utility
- `LazyGraphStore::refresh_default_if_dirty()` — re-run `infer_simple_schema` if the catalog's `default_dirty` flag is set; idempotent

### Graph-type catalog

`LazyGraphStore` owns a `RefCell<GraphTypeCatalog>` (`src/runtime/catalog.rs`) loaded from the page chain at `header.catalog_root` on open. The REPL and the bindings route input via `parse_statement`, dispatch DDL through `catalog_mut()`, and compile queries with `catalog.active_schema()`. **A catalog change persists only with `save`**, written beside the data, like DML and `CREATE INDEX`; no dispatcher calls `save_catalog()` (see its doc comment for the two bugs the immediate write caused, issue #103). The reserved name `DEFAULT` is auto-populated by `infer_simple_schema(&store)` (`src/typing/inference.rs`) at import time and on `USE GRAPH TYPE DEFAULT`; both `CREATE` and `DROP` of `DEFAULT` are rejected. Persistence detail lives in `docs/internals/storage-architecture.md` §3.5.

DDL surface today: `CREATE / USE / DROP GRAPH TYPE`, plus inspection / validation:

- `SHOW GRAPH TYPES` — list all entries with active markers
- `SHOW GRAPH TYPE <name>` — pretty-print one entry (uses `typing::format::format_schema`)
- `SHOW CURRENT GRAPH TYPE` — name + content of the active entry
- `VALIDATE GRAPH TYPE <name>` — walks the data via `typing::validate::validate_against_data` and caches the verdict in `catalog.validations`

**Inference states an optional property, it does not hide one.**
`infer_simple_schema` takes the **union** of every key a label's instances
carry: the type at a key is the union of the types seen there, plus `NULL`
when some instance lacked it, and the record is **closed** because the
walk saw every element. It used to take the intersection — a key missing
from one instance, or typed differently on another, was dropped and the
record left open so it stayed reachable as `Star` — which reported
`(:Aerodromo {oaci STRING, *})` where the data supports
`(:Aerodromo {oaci STRING, nombre STRING | NULL})`. The `*` named no
property in particular and said nothing about the one a reader came for.
A missing key is not an unknown key: it reads as null, and `SimpleType::
Null` is a type the lattice can state. Closing the record also sharpens
reading an unlisted key from `Star` to `NULL`, which is what a closed
record means (see the `PropertyType::get` note under *Alignment with the
Lean mechanisation*). A `.gdb` written earlier keeps its **persisted**
DEFAULT until something marks it dirty; `USE GRAPH TYPE DEFAULT`
re-infers on demand.

**The union fold must absorb a member it already holds.** Inference
unions one instance at a time, so `SimpleType::union` checks the whole
union spine, not only the root: `(S | Z) ∪ S` is `S | Z`. v0.5.0–v0.6.0
checked the root only, and a property typed `str` on most nodes and
`int` on a few (LDBC `Tag.name`) nested one level per node — 20 758 at
SF0.1, past serde_json's recursion limit, so a freshly imported LDBC
database could not be reopened. `catalog_io::read_catalog` repairs such
a file on read (parse without the limit on a big-stack thread, flatten
and de-duplicate each `Union` spine) and the next `save` stores the
repaired form; `catalog_io` tests pin both halves.

**What inference prints, the DDL accepts and the validator admits.** The
schema-type parser takes `NULL` as an atom, a parenthesised union
(`(STRING | INT) | NULL`, the renderer's form for a nested union) and a
trailing `*` that leaves a record open. `typing::validate` checks labels
by mutual subtyping but properties **one way, key by key**, reading a
missing key as `NULL` — so `T | NULL` and `ANY` admit an element without
the key and `T` requires it. It used mutual subtyping on the whole type,
which demands equal key sets: the DEFAULT inferred from a graph failed
`VALIDATE` against that same graph for every element missing an optional
property, and for every edge touching one. G2000 shares the check. An
element with **no labels** is described by `Star` (there is no label type
for "exactly none"), and `Star` is compatible with every label, so it
passed any node type; `labels_admit` instead evaluates the schema label
on the empty set, which only a type written without a label satisfies.

DEFAULT is re-inferred lazily, so every reader of it calls
`refresh_default_if_dirty` first: `active_schema`, and the `SHOW` /
`SHOW CURRENT` / `SHOW GRAPH TYPES` / `VALIDATE` handlers in all four
dispatchers. The bindings' handlers skipped it, so a fresh database
answered `graph type 'DEFAULT' not found` after its first `INSERT`.

**The schema renderers name node types.** A node type with a dozen
properties was printed once per edge that touches it, so the part that
differs between two edge lines — the label — sat buried between two long
ones. `typing::format::NodeTypeNames` derives a name from the labels
(`Copiloto&Persona` → `copiloto_persona`), `format_schema` prints
`fpl = (:Fpl {...})` and the edge lines read `(fpl)-[:SALE_DE]->(aerodromo)`.
The REPL's colored renderer (`print_schema_colored`) uses the same
`NodeTypeNames`, so the two cannot disagree about what a type is called.
Names appear only when the schema has edges to reference them from, and
only for endpoints that **render identically** to a declared node type —
an endpoint carrying a weaker type prints in full rather than borrowing a
name that would misdescribe it. The named form does not re-parse as a
CREATE body; an unnamed one still does (`tests/it/graph_type_test.rs`).

`USE` does not validate. The walk is opt-in because it is O(N + E); the typechecker still constrains queries against the active schema either way.

REPL meta-commands follow the SQLite dot-prefix convention (see `src/bin/frogql.rs`): `.schema` aliases `SHOW GRAPH TYPE DEFAULT`, `.schema simple` switches to the grouped by-label renderer in `print_schema_simple` (which lists every node type unconditionally — the earlier "standalone-only" filter hid all nodes on connected graphs and was removed in commit `e23d04d`), `.graph-types` aliases `SHOW GRAPH TYPES`, `.save` materialises the merged base+overlay view to the open `.gdb` atomically (see *Data Modification*), `.dump-json <path>` writes a pg_dump-style JSON snapshot, `.dump-gql <path>` writes a GQL script that recreates the graph, `.vec` reads or writes one vector-search knob (`strategy` / `source` / `level` / `tau-eps` / `memo-cuts` / `debug`) and bare `.vec` also prints the last `NEAREST` query's counters, `.timeout <secs>` bounds each query (`.timeout off` removes it), `.pager on|off|always` routes results through `$PAGER` (default `on` — psql's naming and psql's meaning: page when stdout is a terminal) and `.limit <n>|off` caps how many rows the engine produces (default off), `.help` lists meta-commands and DDL surface, and `.quit` / `.exit` (plus bare `quit` / `exit`) leave the REPL.

**A projected element prints its labels and properties, not its id.**
`RETURN x` used to render `n123`, because `Display` on `Value` has no
graph to ask — the right answer for a type that travels without one, and
the wrong thing to show someone who named the variable precisely to see
what is in it (an internal id is also not stable: `save` renumbers). The
REPL has the store, so `format_value_rich` resolves nodes and edges to
`Label {k: v, ...}`, recursing through lists, records and paths so a
`COLLECT_LIST(x)` column is not a list of ids either. This is what a
bare pattern (`(x:Movie)`, no RETURN) already showed via
`format_pathvalue_rich`; the two paths now agree, and both sort the
properties, which a `HashMap` was otherwise reordering per run. The
Python, Node and WASM bindings already resolved elements this way.

`.vec` exists because the knobs are read from the environment at startup, which is right for a benchmark process and wrong for a session: a database that costs minutes to open cannot be reopened once per arm.

`.pager` and `.limit` replaced a hard-wired `run_query(&query, 100)`. That was not a display cap but an execution one, and it told two lies: a 172-row answer printed 100 and reported `100 rows`, which reads as *there are exactly 100*; and an explicit `LIMIT 200` came back with 100, because the runtime takes the smaller of the caller's cap and the query's. Now an explicit `LIMIT` is passed alone (the session cap gets no vote — it is a default for when the user did not say), and a session cap that actually bit says so. Paging is delegated to `$PAGER` rather than implemented, exactly as psql does: the keys people expect from a pager are `less`'s, and reimplementing them would be reimplementing `less`. A bare `less` is given `-F -R -S -X` **as arguments, not through the `LESS` environment variable** — `less` reads `LESS` as if it preceded the command line, so psql's set-it-only-if-unset trick silently does nothing for anyone who already has one, and a `LESS=-R` in a shell profile was enough to make a three-row answer stop at `(END)`.

### Query budget and cancellation

`Runtime::set_query_budget(Option<Duration>)` arms a **cooperative** wall-clock budget (`src/runtime/budget.rs`), re-armed at every top-level execution; `Runtime::set_cancel_flag(Arc<AtomicBool>)` registers a flag any embedder can raise. Either one stopping the search sets `Runtime::query_timed_out()`.

Three things about it are load-bearing:

- **The result is partial, not shorter.** Nothing armed by default, and the REPL *discards* the rows and prints why. A partial result handed back unlabelled is indistinguishable from an answer; `vec_sweep` writes `timeout` in the `fallback` column for the same reason `stats.arm` reports the executed arm.
- **Coverage is a list, not a guarantee.** Honoured in `LtjAlgorithm::search` (per candidate at every level, so the join and the descents `memo` and `interleave` make are all bounded), `walk_ranking`, the interleave walk, and the post-/pre-filter and correlated walks. The hash-join fallback, repetition enumerators and shortest-path searches do **not** consult it. Claiming otherwise would be worse than no budget.
- **Granularity is coarse on purpose.** `Instant::now()` costs tens of nanoseconds against loops that run billions of times, so the clock is read once every 4096 asks and a budget can overrun by that much work.

The REPL registers SIGINT to the cancel flag (`signal-hook`, gated behind the `repl` feature — std has no signal API), so Ctrl-C stops the query and leaves the session alive. Before that, the default disposition took the process down, which on a database that costs two and a half minutes to open is the whole session.

### Data Modification (ISO §13, MVP-0 + MVP-1)

DML is a layered overlay on `LazyGraphStore`: mutations live in `RefCell<MutationOverlay>` (`src/store/overlay.rs`); the on-disk `.gdb` stays untouched until `.save`. Compiler shares the parser path with queries — `parse_statement` returns `Statement::Query` or `Statement::DataModification(DmStatement)`, dispatched to `Runtime::run_query` or `runtime::dm::run_dm`.

Surface today: `INSERT`, `SET <x.prop = expr | x = {...}>`, `REMOVE x.prop`, `SET / REMOVE <x:Label | x IS Label>`, `[DETACH | NODETACH] DELETE <expr-list>`, optional trailing `RETURN`. At most one DML op per statement; multi-DML chains (`MATCH … INSERT … SET …`) deferred. Full surface and per-feature semantics in `docs/data-modification.md`.

Operational invariants Claude must keep in mind:
- **Atomicity**: a failed statement leaves no trace, but the rollback is coarser than the statement. `run_dm` collects bindings first, applies in a closure, on error calls `store.rollback_session()`, which returns the overlay to **the last `save`** (`LazyGraphStore::saved_overlay`, a clone taken by `save`) or empties it before the first one. Every unsaved statement goes with the failed one, and the error string says so (`(rolled back: every unsaved change was undone, not only this statement)`). `save` is the only transaction boundary until a per-statement undo or a WAL. Before the snapshot, the rollback emptied the overlay even after a `save`; since `save` does not clear the overlay (the session keeps reading the image it opened), that discarded *saved* rows, and the next `save` erased them from the file. Pinned by `tests/it/dm_rollback_test.rs`.
- **A rollback breaks every offset into the overlay**: it shrinks the overlay and hands the same ids out again, to other elements. The LTJ `TripleDelta` (watermark `next_edge_id`) and the `OverlayNodeIndex` (offset into `touched_node_log`) both read by offset, so `MutationOverlay::epoch` is bumped on `clear` / `restore` and both compare it: the delta refuses an older-epoch stamp unless it is pristine (the opened image), the overlay index re-absorbs from the start. A new structure that keeps a delta over the overlay must do the same. Before the epoch, a rollback left a phantom edge the next LTJ walk panicked on (`index out of bounds` in `LazyGraphStore::src`), and an equality lookup missed a node inserted after it.
- **Match-chain elaboration *and optimization***: `run_dm` runs the MATCH chain through `elaborate::elaborate_query` and then `optimizer::compile`, both inside `prepare_match_pattern`. Each half is load-bearing for a different reason. **Skipping elaboration silently drops `value_filters` on descriptors** (`{name: 'Alice'}` becomes equivalent to `{}`) and matches too many rows — a correctness bug. **Skipping the optimizer costs the index**: elaboration lowers the filter into a `WHERE` conjunct, and it is the optimizer's value-predicate pushdown that puts it back on the descriptor as a `value_pred`, which is the field `Runtime::indexed_candidates` reads. `run_dm` elaborated and stopped until 2026-09, so a DM's MATCH could not use an index at all: it scanned every node carrying the label and decoded its properties, once per pattern variable, per statement. Measured on 1 200 nodes, 2 000 `MATCH (x:ACCOUNT {account_number: 'A…'}), (y:…) INSERT (x)-[:PAYS]->(y)` statements took **5.6 s against 0.04 s** for the same 2 000 `MATCH`es run as plain queries — 130×, and the larger half of why loading a graph by `INSERT` looked quadratic. The optimize half is guarded exactly as `lib::optimize_query` guards it (OPTIONAL and §16.6 prefixes are evaluated in isolation and are not collapsed across). Pinned by `tests/it/dm_match_optimized_test.rs`.
- **The DM's own `Runtime` must be handed the session's index**: `run_dm` evaluates the MATCH chain through a `Runtime` it constructs, and the `TripleIndex` is cached **on the `Runtime`** (`RefCell<Option<Arc<TripleIndex>>>`), not on the store — `Runtime::new` starts it empty. A comma-join in a DM's MATCH takes the ordinary LTJ path and asks for that index, so until 2026-09 **every such statement rebuilt all six orderings from the graph**. The `<db>.ltj` sidecar does not rescue it: `index_sidecar_key` returns `None` once the overlay holds a triple-affecting mutation, so from the first insert onwards the file is refused for the rest of the session. That is what made the cost *flat* — proportional to the base graph, not to what had been inserted, which is exactly the shape a user reports as "one mutation makes everything slow forever". Measured on 26 178 nodes / 90 132 edges, one `MATCH (f:Fpl {fplId: …}), (a:Aerodromo {oaci: …}) INSERT (f)-[:R]->(a)` cost **118 ms against 0.0 ms**, while the same comma-join as a plain *query* cost 0.02 ms and a single-pattern MATCH + INSERT cost nothing. The edge is incidental — a comma-join with a *node* insert costs the same, and a standalone `INSERT (:A)-[:R]->(:B)` costs nothing. `run_dm_with_index` takes the caller's `Option<Arc<TripleIndex>>`; the REPL passes `Runtime::triple_index_handle()`, the Python and Node `Connection`s pass their own. Plain `run_dm` still exists and delegates with `None`. Pinned by `tests/it/dm_shares_triple_index_test.rs`, whose guard is a *ratio* against the same join run as a query (three orders of magnitude when broken, so a 25× bound cannot flake).
- **G2000 validation**: per-element check via `typing::validate::*`, fires from `apply_insert_pattern` only when the active GRAPH TYPE is non-DEFAULT (DEFAULT is data-derived).
- **DEFAULT lifecycle**: `GraphTypeCatalog.default_dirty` (in-RAM only, `#[serde(skip)]`) flips after every successful DML; `refresh_default_if_dirty` re-runs `infer_simple_schema` lazily on `handle_show("DEFAULT")` and `LazyGraphStore::save`. Eager refresh would cost O(N+E) per mutation.
- **Cache invalidation**: every DML statement, **successful or not**, calls `Runtime::invalidate_caches()` (REPL) or the equivalent `ltj::delta::refresh` on `Connection.triple_index` (Rust `Connection`, Python, Node; WASM drops its index). A failed one rolled the overlay back, which changes the triples as much as a successful one; refreshing only on `Ok` is what left the phantom edge above. The six-ordering index is *kept* and a delta recomputed beside it; a full rebuild happens only when no delta can express the change. See *Join strategy → Maintained incrementally across DML*.
- **Counts**: `LazyGraphStore::node_count()` / `edge_count()` are the **opened image's** and bound the base id space; a user-facing count is `live_node_count()` / `live_edge_count()`. The native bindings' getters read the base ones through 0.5.11, so after an `INSERT` they disagreed with `COUNT(n)` on the same connection, and kept disagreeing after `save`.

**Persistence (`.save`).** `LazyGraphStore::save(path)` materialises merged base+overlay into a temporary `MemoryGraphStore` and calls `save_graph_with_catalog_and_indexes_atomic` (writes graph + catalog + persisted DDL index list to `<path>.tmp`, atomic `rename`). `LazyGraphStore::open_or_create(path)` mirrors SQLite — non-existent path writes an empty `.gdb` first.

**Auto-commit is OFF by design.** Forgetting `.save` loses the overlay (DML) AND any DDL declared this session: `CREATE INDEX` / `DROP INDEX` only mutate the in-memory `RefCell<SecondaryIndex>` via `build_declared` (the persisted list at `header.secondary_index_root` rewrites only on `.save`), and `CREATE` / `USE` / `DROP` / `VALIDATE GRAPH TYPE` only mutate the in-RAM catalog. Same trade-off as SQLite's explicit-commit model — lets users experiment without writing. Through 0.5.11 the graph-type statements were the exception and wrote the catalog at once (issue #103).

**Dump**: `store::dump::dump_to_json_file` (round-trips through `MemoryGraphStore::from_json_value`) and `dump_to_gql_file` (emits an `INSERT`-per-node + `MATCH+INSERT`-per-edge script; uses a synthetic `_dump_id` property). Available via `.dump-json` / `.dump-gql` REPL meta-commands.

Tests: `parser_dm_test.rs`, `lazy_mut_test.rs`, `dm_runtime_test.rs`, `dm_persistence_test.rs`, `dm_schema_test.rs`, `dm_default_test.rs`, `dump_test.rs`, `dm_set_test.rs`, `dm_remove_test.rs`, `dm_label_test.rs`, `dm_delete_expr_test.rs`.

### ID system

All node/edge IDs are `u32` internally (`pub type Id = u32` in `model/value.rs`). String names exist only for display via `node_name(id)` / `edge_name(id)` on the trait. `PathValue` variants are `Node(u32)`, `EdgeDirectional(u32)`, `EdgeUndirectional(u32)`, `Nothing`, and `Group(Vec<PathValue>)` — the last is reserved for repetition grouping (`{n,m}` quantifiers) and is NOT a user-facing list. User lists live in `Value::List`. PathValue is NOT Copy because of the Group variant.

### GraphAccess trait

The runtime is generic over `GraphAccess`. Node and edge methods are separate: `node_labels(id)` / `edge_labels(id)`, `node_props(id)` / `edge_props(id)`. The runtime knows which to call from context (filtering nodes vs edges). Three backends:
- `MemoryGraphStore` — in-memory from JSON, all data in RAM. Full read + DML backend: implements `GraphAccess` and `GraphAccessMut` via the same `RefCell<MutationOverlay>` as `LazyGraphStore` (reads merge base + overlay; mutations stage in the overlay). Parity covered by `tests/it/memory_mut_test.rs`.
- `LazyGraphStore` — topology (edge_src/tgt) + label index in RAM, labels/props read from disk via LRU page cache. **Element names are not resident**: node and edge external names live in their own page chain (`PageType::NameTable`, `header.names_root`) and `open` reads only its page numbers. They are ~90% of a graph's string data and no query resolves them — the only callers of `node_name` / `edge_name` are `materialize_to_graph` (behind `.save`) and the dump utilities, all full graph walks. The first such call loads the whole table in one pass and caches it; a query session never pays it. A legacy file has `names_root == 0` and keeps names in the main string table, so resolution falls back there. What *is* resident is the shared dictionary: labels, property keys, and every distinct string property value — 43.7 MiB at SF0.3 against 219.5 before the split, of which the labels and keys a match actually touches are 3 727 entries and 0.1%. (The `str_to_id` dedup map is lazy on top of that and stays empty on a read-only session; anything that interns doubles the dictionary's cost.)
- `DiskGraphStore` — topology in RAM, everything else from disk

### Parser grammar hierarchy

```
full_query   = MATCH? query (WHERE expr)? (RETURN items)? (GROUP BY ...)? (ORDER BY ...)? (LIMIT INT)?
query        = operand ("," operand)*               ← Join (lowest precedence)
operand      = path_prefix? path_pattern            ← Selected (ISO §16.6 path-pattern prefix)
path_pattern = path_term ("|" path_term)*           ← Union
path_term    = path_factor+                         ← Concat (juxtaposition)
path_factor  = path_primary quantifier?             ← Repeat {n,m} / `*` / `+` / `?`
```

`MATCH` keyword is optional — bare path patterns like `(x)-[]->(y)` still work. `OPTIONAL MATCH` is supported as a top-level match clause. `is` and `IS` are aliases for the `typed`/`TYPED` type-predicate keyword; `IS NULL` / `IS NOT NULL` are dedicated null tests detected via lookahead before the type-predicate path. The `AS` keyword is ambiguous between type cast (in expressions) and alias (in RETURN); `return_comparison()` excludes `AS` from operators so it's available for aliases.

#### Path-pattern prefixes (ISO §16.6)

A `path_prefix` is parsed per comma operand (`parse_path_prefix` in `path_pattern_operand`), so it scopes to one `<path pattern>` and does not leak across a comma-join or union. A non-trivial prefix wraps its pattern in `PathPattern::Selected { prefix, pattern }`; the trivial `WALK ALL` is dropped (stored as a plain pattern) so the runtime skips the materialize-and-select pass. The prefix carries a `PathMode` (restrictive) and a `PathSearch` (selective), both in `src/syntax/path_prefix.rs`:

- **Path modes** (`WALK` default, `TRAIL`, `SIMPLE`, `ACYCLIC`) constrain which walks count: TRAIL forbids repeated edges, ACYCLIC forbids repeated nodes, SIMPLE forbids repeated nodes except a closing first==last cycle.
- **Path searches** (`ALL` default, `ANY [N]`, `SHORTEST [N] [PATHS]`, `SHORTEST N GROUPS`) pick a subset per `(first node, last node)` boundary partition. The surface forms `ANY SHORTEST` / `ALL SHORTEST` normalize to `SHORTEST 1 PATHS` / `SHORTEST 1 GROUPS` (ISO §16.6 SR 2c).

`ANY` lexes to its own `Token::Any` (so `ANY <pattern>` is distinct from a `*` type wildcard); in label position `(x:ANY)` it stays an alias for the `*` any-label wildcard (`label_primary` accepts both). `TRAIL/SIMPLE/ACYCLIC/SHORTEST/GROUPS/PATHS/WALK` are soft keywords, matched case-insensitively only in prefix position, so they remain usable as labels and variable names elsewhere. Tests in `tests/it/path_prefix_test.rs`.

`LIMIT N` populates `Query.limit: Option<u32>`; the runtime combines it with any caller-supplied cap via `min` (smaller wins). `LIMIT 0` short-circuits to an empty binding table per ISO/IEC 39075:2024.

#### Comments and operator aliases (ISO §3.10)

The lexer's `skip_whitespace` consumes both forms of GQL comments:
- `-- ...` to end of line. **Disambiguation:** `--` followed by `>` is NOT a comment — it's the start of `-->` (unlabeled forward-edge sugar from §5.x). The lexer peeks the third char and falls through to the `-` arm if it's `>`.
- `/* ... */` block, non-nesting.

Operator aliases lexed to the same token:
- `<>` and `!=` both produce `Token::Ne` (ISO §3.10 lists `<>` as the canonical form).
- `is` / `IS` are aliases for `typed`/`TYPED`; `IS NULL` / `IS NOT NULL` are dedicated null tests via lookahead.

Regression tests for these live in `tests/it/parser_test.rs` (`test_lexer_*`).

### Typechecker

The checker walks each `PathPattern` and produces a `(PathType, TypeEnvironment)` pair. `PathType` tracks the *shape* of a single concatenation and is the source of the `guaranteed_empty` short-circuit. `TypeEnvironment` tracks variable bindings.

**`guaranteed_empty` empties the binding table, not the answer.** The
verdict is recorded on the compiled query (`Query::match_known_empty`) and
`Runtime::run_query` skips evaluating the match chain on its own; every
caller still runs the query. Over an empty table a RETURN with a row
aggregate and no GROUP BY yields one row (`COUNT(*)` is 0, `SUM` null).
Until 2026-12 the REPL, `Connection` and the three bindings each returned
before running the query, so `MATCH … WHERE 1 RETURN COUNT(*)` answered no
rows with the checker on and one row with it off. A new frontend must not
reintroduce that early return. Pinned by
`tests/it/known_empty_projection_test.rs`.

For multi-clause queries (`MATCH … MATCH …`, with or without `OPTIONAL`), `check_match_chain` threads the environment through the chain but does NOT propagate `PathType` across matches — joins and left-joins produce independent paths. The first match's path stays as the chain's path for short-circuit purposes; later matches contribute only via the environment.

Two key environment operators (`src/typing/type_environment.rs`):
- `meet` (TJoin rule): for shared keys `x_i`, bind `refine(schema, meet(T_{i1}, T_{i2}))`. Singletons in either side are kept as-is.
- `outer_join` (TLEFTJOIN rule): for shared keys, `T_{i1} ⊔ refine(schema, meet(T_{i1}, T_{i2}))` — left's type joined with the refined meet so an unsatisfiable optional collapses gracefully to the left binding instead of poisoning the env. Left-only keys stay; right-only keys become `T_k ⊔ Null`.

The `refine` operation (the `S ⊢ T ▷ T'` judgment) is `VariableType::refine(schema, &meet)`: meet first, then refine against the schema. Used inside both env operators.

`VariableType` has two **terminal** variants that carry no descriptor,
never refine against the schema, and stay inert under every lattice
operation: `Path` (a named path variable, §16.6) and `Scalar(SimpleType)`
(a value bound by a clause rather than by the pattern — today only the
distance of `NEAREST ... AS d`). Both exist so such a variable is
projectable and orderable like any other; adding one is ~8 small arms
across `variable_type.rs`, `path_type.rs`, `checker.rs`, `format.rs`, and
a registration in `tests/it/lattice_proptest.rs`. Reach for a terminal
`VariableType` before a new `SimpleType`: a new terminal *value* type
ripples through the whole lattice and is only warranted when the language
must actually distinguish it (vectors, for instance, stay plain float
lists).

#### Alignment with the Lean mechanisation (`latex/fppcLean.tex`)

The Lean 4 development found several printed rules that do not carry the
metatheory. Where froGQL now follows Lean rather than the paper, each
divergence is pinned by `tests/it/lean_alignment_test.rs` and carries the
argument in a doc comment at the definition. The ones that change
observable behaviour:

- **A missing key on a closed record projects to `Null`, not `⊥`**
  (`PropertyType::get`, and `VariableType::Null::get_attribute` for the
  same reason). A closed record says the element definitely has no such
  property, so the projection is definitely *null*. With `⊥` the join in
  `VariableType::get_attribute` swallowed exactly the summand carrying the
  null, so a union over one branch that has the key and one that does not
  reported the bare value type while the runtime handed back NULL. The
  "attribute not found" diagnostic now keys off the null rather than off
  emptiness.
- **`VariableType::Group` carries the repetition's lower bound**, and
  `empty([T]ₙ)` is `empty(T) ∧ n > 0`. Without the index a `{0,m}`
  repetition over an impossible inner was short-circuited to zero rows,
  though zero laps is a match. The index is a *minimal* cardinality, so
  the meet takes `max(n₁,n₂)` and subtyping requires `n₂ ≤ n₁`.
- **`LabelType::meet` is plain `&`.** The clause `ℓ ⊓ ★ = ℓ` is what makes
  the static gradual guarantee false; `★` is the unknown label, not a top.
  Shortcutting on `is_subtype` is the same mistake, since that relation is
  *consistent* subtyping (`A|B <: A` holds). `Top` keeps its clause, and
  repeated conjuncts are deduplicated — idempotence is a genuine identity,
  unlike the `★` clause. Diagnostics therefore print `(Person & *)` where
  they used to print `Person`; assert on `required_labels()` or mutual
  subtyping, not on the syntax.
- **`e as τ` types as `τ ⊓ τ'`** rather than the target alone. Returning
  the target let a value survive a cast to a type that rejects it.
  `Expr::value_is_type` (the runtime cast) already walks a list
  element-wise, which is what agrees with the meet.
- **`refine` skips an empty contribution and `PathType::meet` normalises
  through `⌊·⌋nf`**, so `is_empty` and `== Zero` coincide on every type
  the system derives. Consistent subtyping is optimistic, so an entry can
  pass the gate while its meet describes nothing.
- **(Trep) is two judgments, not `Path^min(n,2)`.** A gate
  `⨆_{k=min(n,2)}^{min(m,2)} Path^k` answers *can it match at all*, and
  the endpoints come from the body (`fst`/`lst`/`⌢`) with no iteration, so
  an unbounded upper bound is free. At `n = 0` the empty path is joined in
  as a branch of its own; the old rule collapsed to it and forgot that the
  repetition can traverse edges. `fst`/`lst` return **variable** types —
  `⊔` is one operator and node types have neither a `⊥` nor a union.
- **The (Trep) premise `n = 0 ∨ len(patts) > 0` reads the length off the
  *pattern*** (`PathPattern::min_len`), not the path type, which is not
  monotone in precision. Consequence: `(x){1,3}` is now a **type error**
  rather than a warning, since a body that traverses no edge can never
  complete a lap. `(x){0,3}` and `(x)?` stay fine.

Known remaining divergence: the formal semantics requires each lap of a
repetition to have positive length (`R n..m`'s `len(pathv₂) > 0`
premise); froGQL's evaluator does not enforce it, so
`compile_query_unchecked` on `(x){1,3}` still yields singleton groups.
The typechecker rejects that pattern, so the gap is unreachable through
the normal path. The unbounded-with-empty-inner error is a froGQL-specific
termination guard, not a premise of the rule.

#### Path types are summarised, not enumerated (`src/typing/path_type.rs`)

A path type is a union of alternatives, one per way the schema lets the
pattern match. Under a schema with `★` labels every node type is a
candidate at every step, so a chain of `n` edges over `k` node types has
up to `kⁿ` alternatives. With the LDBC schema 70% blurred (see
`precision_sweep` below) IC1 took 8.5 s to check, and an unguarded sweep
reached 34 GB of RAM.

The checker reads only five things of a path type: `is_unsatisfiable`,
`meet` (which glues the last node of one path to the first of the next
and never looks at the middle), `union`, `first`/`last`, and
`from_variable`. The environment is computed separately
(`TypeEnvironment::meet`). So two alternatives with the same first
descriptor, last descriptor, length and `is_unsatisfiable` are
interchangeable, and `union` keeps one (`Alternatives`, bucketed by a hash
of that summary). To make the summary available, `cons`/`extend`
distribute a union prefix so an `Edge` never sits on a union, and edge
prefixes are `Rc`-shared (`EdgePathType::p1: Rc<PathType>`).
`VariableType::join` likewise drops a member already in the union, and
`meet`/`refine` over a union flatten it once instead of re-joining
pairwise.

**A subsumed alternative is dropped too** (`absorb`, run by
`union_from_list`). If a satisfiable alternative `A` has the same length
as `B` and a first and a last node at most as precise (`B ⊑ A` on both,
`DescriptorType::prec`, the paper's precision relation), `B` goes:
emptiness is antimonotone in precision (`pathTypePrec_empty` in the Lean
development), so the union is empty exactly when it would be with `B`,
and the meet that later extends either is monotone in precision.
**Keep the less precise one** — keeping `B` would be unsound, since `B`
can be empty while `A` is not — and `A` must be satisfiable, because its
interior is not in its summary. Under `★` labels the meet of two node
types is a third, more precise than both, so without the cut IC14 at 90%
carried 131 first nodes × 107 last nodes, nearly all such meets, and took
5 s; with it, 55 ms. `prec` is a *sufficient* check (it may say `false`
where the relation holds, never `true` where it fails);
`lattice_proptest::precision` pins reflexivity, that it sees the blurring
the sweep applies, and the antimonotonicity the cut depends on.

Three things keep the rest cheap, each found by profiling the same case:
`NodePathType` caches its descriptor's hash (hashing a descriptor walks
every property), descriptors are **interned** (`intern`, a thread-local
weak table) so equal ones share an `Rc` and compare by pointer, and the
checker's tables use `fast_hash::WordHasher` instead of SipHash.

**The summary must not change a verdict.** `with_full_paths(|| …)` turns
both cuts off for the current thread; `tests/it/path_summary_test.rs`
checks with and without them on 512 random schemas and queries (same
`ok`, `empty`, errors and warnings), and `precision_sweep --verify-upto
<level>` does the same on the LDBC templates, instances and mutants. A
new reader of `PathType` that looks inside a path (past `first`/`last`)
breaks the argument: widen the summary key, or read it from the pattern
instead.

#### Precision sweep (`precision_sweep`, `bench/precision/`)

Grift-style experiment (Kuhlenschmidt et al., PLDI 2019) over the 13 LDBC
IC templates: start from the inferred DEFAULT schema, blur `L%` of its 126
sites (a label to `★`, a property type to `★`, a closed record to open),
check every query instance and the 65 injected errors of
`bench/precision/mutants.toml` (13 templates × the five error classes of
the paper's §2.2), and record time and verdicts. `bench/precision/run.sh`
runs it and plots it (`plot_precision.py`); results go to
`bench/precision/results/` (gitignored). It measures the checker against
itself, so it runs on any machine — say which in the paper. Run it under
a memory limit if you change `PathType`: the blow-up above is what a
regression looks like.

### Join strategy: Leapfrog Triejoin (LTJ)

Primary strategy for joins and concatenations of directed/undirected edges. Worst-case-optimal multi-way join: each directed edge is a triple `(src, label, tgt)` indexed in six sorted orderings (`TripleIndex`: SPO, SOP, POS, PSO, OSP, OPS); LTJ binds variables one at a time by leapfrog-intersecting candidate lists across triples, no intermediate materialisation. CompactLTJ paper (Arroyuelo et al., VLDBJ 2025). Module structure: `runtime/ltj/{triple_index, compact, iterator, veo, algorithm, pattern_extract}.rs`. Full algorithm walkthrough, examples, and benchmark numbers in `docs/internals/JOIN_STRATEGY_NOTES.md`.

**Persisted to a sidecar, automatically** (`runtime/ltj/persist.rs`):
`Runtime::load_or_build_triple_index` reads `<db>.ltj` when one describes
the graph in front of it, and **writes one when it has to build instead**.
`ltj_build <db.gdb> [--array | --compact] [--force]` does the same thing
ahead of time, for a database somebody would rather warm than wait on.
Building is `O(E log E)` and lands entirely at open — 670 ms at SF0.1, and
**252 s measured on a 617 M-edge RDF dump**, every session, for a pure
function of a graph that did not change. Measured on a 3.85 M-edge graph:
1.69 s -> 0.07 s (array, 24×) and 1.99 s -> 0.03 s (compact, 66×), with
the 100 IMGpedia benchmark queries byte-identical either way. A sidecar,
not a header root, so the `.gdb` format is untouched, the file can be
deleted to force a rebuild, and the `.gdb` does not grow. The layout is
little-endian with every array 8-byte aligned — not needed by this reader,
which fills the same `Vec`s the builder produces, but it is what would let
a later mmap hand out `&[u64]` views with no copy.

Only the **plain six-ordering index** is written. The mirrored
any-direction index (`from_graph_anydir`, every edge in both senses,
roughly twice the triples) stays lazy: a workload without `-[e]-` never
builds it, and writing it would double the sidecar for a query shape that
may never be asked. `FROGQL_LTJ_PERSIST=0` declines the write for a
session that wants the index and not the file; a write that fails (a
read-only directory, a full disk) is not an error — the index is in hand
and the query runs — and the reason prints under `FROGQL_TRACE_OPEN`.

**`.save` deletes the sidecar.** `materialize_to_graph` compacts ids, so
the saved file is a new image and every id in the old index may name a
different element. The identity stamp in the new header already makes
that file unusable; the delete is so the disk comes back. It is not
rebuilt there — that would put the whole build inside `.save` for a
session that may never query again — so the next open pays it, which is
where the cost already lived.

**Every rejection is a rebuild, never an error**: absent, wrong magic,
unknown version, other word size, other endianness, other representation,
truncated, or a fingerprint that no longer matches. A stale index would
answer with edges that are gone and miss edges that are new, and nothing
downstream re-checks it. The reason prints under `FROGQL_TRACE_OPEN`, so
a sidecar that is silently never used is diagnosable.
`FROGQL_LTJ_SOURCE=build` forces the rebuild; tests in
`tests/it/ltj_persist_test.rs`.

**The fingerprint is `(graph_id, node_count, edge_count)`**, and the
first part is the one that earns its place. `FileHeader::graph_id` (bytes
108-115, `0` on a legacy file) is stamped fresh on every save. Counts
alone miss the case that matters: delete one edge, insert another, save —
both counts come back exactly as they were while every id past the
deletion has moved, so the sidecar is accepted and answers about other
elements, silently. Two further guards close the same class in-session:
`LazyGraphStore::index_sidecar_key` returns `None` while the overlay
holds a mutation that can change a triple (`MutationOverlay::
affects_triples`), because the counts it would report are the *base*
ones and the pre-mutation sidecar would match them; and `.save` deletes
the file outright. Not a content hash: hashing the graph to decide
whether the index is stale costs a pass over the graph, which is the
order of rebuilding the index it was meant to save.

**Two physical representations** (issue #66), selected at index-build time; both drive the same `LtjAlgorithm` through the `LtjIterator` enum:
- **Array** (`FROGQL_LTJ_REPR=array`): six fully-materialized sorted `Vec<(u32,u32,u32,u32)>`. The iterator recomputes its range from scratch per call (simple, cache-friendly).
- **Compact CLTJ** (the default): a port of the reference `cltj_index_spo_basic` — six LOUDS succinct tries (`compact.rs`: topology bitvector with sampled select-0 + bit-packed symbol sequence), navigated by a stateful handle-stack iterator (`CompactLtjIterator`, ported from `ltj_iterator_basic.hpp`). Property-graph divergence from the RDF reference: parallel edges collapse into one trie leaf, so the index keeps an SPO-ordered eid side table (`leaf_offsets`/`leaf_eids`) that the base case consults for ISO bag multiplicity. At SF0.1 (1.49 M triples): 47.6 MiB vs 136.6 MiB (**2.87× smaller**), build 1.13 s vs 0.92 s.

  **Navigation is `succ0`, and `succ0` used to scan.** `children(it)` is
  `succ0(it + 1) - it`, called once per candidate inside a `leap`; the port
  gave `select0` its samples and left `succ0` walking the bitvector word by
  word. That is fine while every trie node is small and ruinous the moment
  one is not — an unlabelled edge (`-[]->`, or an `A|B` label expression)
  puts every edge of the graph under a single predicate node. Measured on a
  3.85 M-node / 16.4 M-edge database, `MATCH (:Persona {documento: '…'})
  -[]->(x:Fpl) RETURN x.fplId` took **67.9 s** compact against 2.58 s array,
  95% of the profile inside `CompactLtjIterator::child_block`; the same
  query with a named label answered in 0.006 s. The two-level table ported
  from `cltj/include/cds/succ_support_v.hpp` (see `build_succ_tables`)
  answers in three arithmetic branches and brings that query to **2.5 s**,
  at parity with array. It is rebuilt on load rather than serialised — one
  linear pass, 3 ms for this database's six tries, printed as its own
  `FROGQL_TRACE_OPEN` phase.

  The IC medians this section used to quote (1.4–2.1× slower) predate that
  fix, and no LDBC IC uses a free edge label, which is why the case never
  entered the evidence. Re-measured at SF0.1 after it, the same suite moves
  1.3–1.8× in compact's favour (IC5 488 → 272 ms, IC8 242 → 193 ms, IC9
  2458 → 1632 ms, IC14 857 → 508 ms) and the ratios against array become:
  IC4 0.69×, IC11 0.46×, IC12 0.81×, IC2/IC3/IC7 0.91–0.94×, IC1/IC6/IC9/
  IC13/IC14 within 5% either way, **IC5 1.51× and IC8 3.42×** — two
  genuinely slower shapes rather than a uniform tax.

  **Compact is the default**: the ratio does not stay abstract at scale — a 617 M-edge RDF dump is ~20 GB compact against ~59 GB in arrays, and the arrays stop fitting long before the tries do, at which point the faster representation is infinitely slower than the smaller one. Arrays remain the opt-in for a workload with the memory to spend. Equivalence pinned by `tests/it/compact_ltj_test.rs`; per-repr size/build stats via the `ltj_index_stats` bin. The metatrie tier (root-sharing across ordering pairs) and the paper's RDF/BGP benchmark remain open in #66.

**Maintained incrementally across DML** (`runtime/ltj/delta.rs`). A
successful mutation used to drop the cached index, so the next query
rebuilt all six orderings from the whole graph — `O(E log E)` to account
for a change of a handful of edges. `Runtime::invalidate_caches` now keeps
the static payload (behind an `Arc`, so a version that differs only in its
delta shares it) and recomputes a small `TripleDelta`: six sorted arrays
of the triples added since, plus the set of edge ids removed.
`DeltaLtjIterator` merges the two — a leap is the smaller of the two
sides' leaps, a descent is offered to both — and deletions are enforced
at the base case, where `current_eids_all` drops the removed ids and an
empty result is already a rejection. The search still descends into a
triple whose every edge is gone; that costs a visit and never a row.

Measured on LDBC SF0.3 (908 K nodes / 4.58 M edges, `dml_bench`), first
query after one DML statement:

| | delta | `FROGQL_DISABLE_LTJ_DELTA=1` |
|---|---|---|
| after a node insert | 474 ms | 2879 ms |
| after an edge insert | 458 ms | 3155 ms |
| the query after that | 455 ms | 461 ms |

The third row is the cost the design moves onto the query path — every
`leap` asks two sources — and at this delta size it is under the noise.

Four things fall back to the old full rebuild, because no delta can
express them: a backend with no overlay to read (`GraphAccess::
edge_mutations` returns `None`), an edge whose **labels** moved (the
delta adds and removes, it does not relabel), a delta grown past
`MAX_DELTA_TRIPLES`, and a rollback under an index built mid-session
(its stamp names ids the rollback handed out again; see *Data
Modification*). An index built at open has a pristine stamp and survives
a rollback with its delta recomputed. A delta is always measured from `OverlayStamp` —
where the overlay stood when the base was built — not from the previous
delta, so refreshing twice is the same as refreshing once. Compact tries
are static structures with no insert, which is why "incremental" here
cannot mean "edit the index" and has to mean a second one alongside.

**Activation** (`run_join`, `run_concat_pattern`): kicks in automatically when the pattern decomposes into triples — chains / comma-joins of directed (`-[]->`), reverse (`<-[]-`), and undirected (`~[e]~`) edges, with or without labels. **Any-direction** (`-[e]-`) chains / comma-joins also run through LTJ — pure *and* mixed with directed / `~` edges. `try_ltj_mixed` decomposes with a per-triple `EdgeKind::AnyDir` tag and routes each iterator to the index its edge kind selects: any-direction triples query a separate mirrored index (`TripleIndex::from_graph_anydir`, every edge stored in both senses), the rest the plain index. The leapfrog intersection joins candidates across the two indexes transparently (node ids are global; both indexes assign label ids in the same edge order). `has_any_direction` gates the choice between `try_ltj` (plain only, mirror stays lazy) and `try_ltj_mixed`; `FROGQL_DISABLE_ANYDIR_LTJ=1` forces the fallback. Falls back to pairwise hash-join only for Unions and Repeats not handled by the unroll optimiser.

**Base-case validation is load-bearing.** The leapfrog only descends into
values the index holds, so a tuple reaching the base case is a real match
*by construction* — nothing downstream re-checks it. That guarantee
disappears when every variable is fixed before the search (the
secondary-index constant fold plus caller pins), because then there is no
leapfrog at all. The base case therefore rejects any tuple whose iterator
reports no edge id. Removing that check silently invents edges:
`(a)-[:follows]->(b) WHERE a.id = 0 AND b.id = 3` returned a match whether
or not the edge existed. Pinned by `tests/it/ltj_all_pinned_test.rs`.

**ISO bag multiplicity** (issue #71): the base case (`algorithm.rs`) emits one result row per physical edge at the bound `(s, p, o)` — parallel edges sharing `(src, label, tgt)` are distinct matches even when the edge variable is not projected, and a directed edge yields two matches under `-[e]-` (one per endpoint binding). `RETURN DISTINCT` is the way to set-dedup. Oracles: `tests/it/{iso_multiplicity,anydir_iso}_test.rs`. The scan/hash-join and seeded-repetition paths iterate physical edge ids and are ISO-consistent with LTJ across shapes (`tests/it/anydir_path_consistency_test.rs`).

**A repeated edge variable is one edge, and only the base case can say so.** The search binds node variables; each triple's edge is picked at the base case from its own candidate list. Two triples naming the same `e` therefore chose independently until `LtjAlgorithm::with_shared_edges` (fed by `pattern_extract::shared_edge_pairs`): `MATCH ()-[e]->(), ()-[e]->()` returned every *pair* of edges, and `(x)-[e]->(y)-[e]->(z)` every walk of length two, while the hash join (`Assignment::can_unify`) and `MATCH … OPTIONAL MATCH …` answered correctly. The base case now narrows each pair's lists to common ids and keeps only agreeing combinations of the product, which preserves the multiplicity `WHERE e = f` gives (an any-direction self-loop is listed once per sense). Pinned against that `WHERE e = f` twin by `tests/it/shared_edge_var_test.rs`.

**`decompose_flat_chain` accepts adjacent / trailing edges**: when two edges sit adjacent (`~[:knows]~~[:knows]~`, written by users or produced by the unroll pass) it synthesises a fresh anonymous variable as the boundary, mirroring the runtime `Concat` evaluator's `last_node_id` / `first_node_id` path-merge. Without this, two consecutive edges fell off the LTJ path entirely — 270× regression on `(person)~[:knows]~~[:knows]~(other)<-[:hasCreator]-(msg)` style chains.

**In-loop filters** (`FilterKind`): `NodeLabel`, `NodeProperty`, `NodeAttrCmp` (`=`, `!=`, `<`, `<=`, `>`, `>=`), `NodeInSet` (btree-resolved range). Placed at the VEO level where all dependencies are bound; pushed down by the optimizer from WHERE conjuncts.

**Current limits**:
1. Repetitions `{n,m}`: unrolled by `optimizer::unroll_repeat` for bounded ranges with no named inner variables and a single-edge inner of **any orientation** (directed, `~`-undirected, or any-direction `-[]-` — the last routes each unrolled arm through the mirrored index via `try_ltj_mixed`, issue #71). Shapes that can't unroll (named edge/node vars, range > `MAX_UNROLL = 8`, `lb = 0`) stay on the repetition path; when such a repetition is the right operand of a concat with a seed on the left (`(a)-[e]-{1,3}(b)` with `e` **projected**), `run_concat_pattern`'s `try_concat_with_edge_repetition` expands it level-by-level from the already-filtered left rows instead of materializing the whole graph's walk set (the issue-#57 OOM fix; `FROGQL_DISABLE_SEEDED_REPEAT=1` forces the legacy global path; differential coverage in `tests/it/seeded_repetition_test.rs`). The seeded traversal is ISO bag-correct — the adjacency evaluators iterate physical edge ids, so it agrees with the unrolled-LTJ path (`tests/it/anydir_path_consistency_test.rs`). Unbounded repetition (`*`/`+`/`{n,}`) is not an LTJ shape; it requires a §16.6 prefix and runs through the dedicated finite searches (`run_repetition_shortest` / `run_repetition_unbounded_mode`, see *Path-pattern prefixes*).
2. Any-direction edges (without tilde): pure **and mixed** directed+any-direction chains / joins are LTJ-eligible via per-triple index routing (`try_ltj_mixed`, see *Activation*), and bounded unused-edge any-direction **repetitions** unroll into mirror-LTJ arms (limit 1). All any-direction paths — mixed LTJ, the seeded adjacency traversal, and the plain adjacency/hash-join fallback — are ISO bag-consistent (`tests/it/anydir_path_consistency_test.rs`). Mixed LTJ is a real WCO win: `(t1)-[:USED_DEVICE]->(d)-[]-(t2)` on the fraud DB runs ~4.7× faster / ~2× less RSS than the fallback. Full status in `docs/internals/anydir-ltj-plan.md`.
3. WHERE: label and pushed value predicates run inside the loop; arbitrary WHERE post-filters. Var-vs-var predicates (`a <> b`) are not pushed into the LTJ filter set yet — they evaluate post-pattern via `PathPattern::Filter`.
4. TripleIndex lifetime: cached on `Runtime` via `RefCell<Option<Arc<TripleIndex>>>` and built once per Runtime (eagerly at REPL/Connection open via `warm_triple_index()`); across sessions it is read back from the `<db>.ltj` sidecar (see *Persisted to a sidecar* above).
5. VEO: `AdaptiveVeo` is the **default**; `FROGQL_VEO=simple` restores `VeoSimple`, which fixes the variable order before the search from a syntactic weight — which filter a variable carries. The adaptive order (issue #101, ported from `cltj/include/veo/veo_adaptive.hpp`): `next` takes the lightest unbound variable, `down` re-weighs its neighbours with the subtree sizes the iterators report under the current binding, `up` restores them on backtracking. Leapfrog is order-agnostic, so the two return the same bag of rows in a different order — `tests/it/veo_adaptive_test.rs` pins that across both index representations, and every LDBC IC returns identical row counts under either. Two things the port needs that the reference does not. The measured size is a property of the **triple**, not of the variable (both endpoints of `(a)-[:L]->(b)` report the same subtree), so it must not overwrite the syntactic weight — `min(syntactic, measured)` **with the syntactic weight as the tiebreak**; without the tiebreak IC5's `(otherPerson)<-[:hasMember]-(forum:Forum)` collapsed 1 492 038 and 373 009 into a tie at 123 268 and bound the unfiltered side first, costing 1.36×. And `veo::order_is_forced` (≤1 non-lonely, ≤1 lonely) short-circuits to `VeoSimple`, whose order it provably equals: the LTJ runs once per outer row under a correlated subquery, so IC8's 148 323 runs were paying for a VEO that could not change their order. Which order wins is per query: **IC4 runs ~170× faster adaptive** (43 264 candidate visits down to 1 783 — a correlated anti-join whose pins make each triple's cardinality genuinely different, which is where the measurement informs), IC11 0.53×, IC14 0.96×, while **IC9 runs 1.10× slower** on essentially the same visit count — a different order, the same number of descents, more work per descent. Numbers per IC in `docs/internals/JOIN_STRATEGY_NOTES.md` §11. Promoted to the default on that evidence — the full sweep returns identical results under either order — with the caveat that LDBC SF0.1 is the whole of the evidence and the RDF corpus is not measured. The vector-search arms stay on the static order: they *set* the level their search variable binds at (`VeoOverride`), and `Memo`'s phase 2 replays a prefix by reading `var_at` for levels the search has left, which an order decided during the search cannot answer. With secondary indexes, `Eq` predicates on indexed `(label, prop)` are point lookups via constant-folding; vars without an index scan their position.

When LTJ can't decompose, the pairwise hash-join takes over: both sides evaluated fully, hash index on first shared variable, filtered cross-product. Multi-way joins like `Q1, Q2, Q3` are left-associative: `Join(Join(Q1, Q2), Q3)`. Guarantees no regression vs the pre-LTJ runtime.

### Repetition and PathValue::Group

`-[x]->{n,m}` binds `x` to a `Group` of matched edges, not a single edge. `to_group()` wraps each value in a singleton group; `concat_group()` concatenates groups. Nested repetitions produce nested groups: `(-[x]->{1,2}){1,2}` gives `x ↦ [[e1], [e2, e3]]`. The zero-repetition base case fills variables with empty groups.

`engine.rs::run_repetition_range` evaluates bounded `{lb,ub}` in a single pass: the inner pattern runs once, the `first → indices` hash is built once, and every level `1..=ub` grows in a single `rows` buffer reusing the previous level's slice by index. Levels below `lb` get drained at the end via one `Vec::drain`. Replaces an earlier per-length loop that scaled as `O((ub-lb+1) × ub)` with `O(ub)`.

**Unbounded repetition** (`*`, `+`, `{n,}` with no upper bound) is infinite under plain `WALK ALL`, so the typechecker rejects it unless a §16.6 prefix makes it finite (see *Path-pattern prefixes* below). The `Repeat` arm of `run_path_pattern` dispatches on `Runtime::unbounded_policy` (a `Cell` set while evaluating a `Selected` operand): `Shortest { count, groups }` routes to `run_repetition_shortest`, `Mode(mode)` to `run_repetition_unbounded_mode`, and `Forbidden` panics (an invariant the typechecker guarantees, so it is only reachable via `compile_query_unchecked`). **The inner pattern must contribute ≥1 edge per application**: an empty-matching inner (e.g. a bare `(x)` node) under unbounded repetition is a hard typecheck error, since a zero-length lap never advances the length-ordered search and would loop forever (the bounded case stays a warning, since it terminates regardless).

### Group variables (ISO §4.11.5 + §22.7, Feature GQ17)

A variable declared inside a quantified path primary and referenced from *outside* it has **group degree of reference**: it denotes the whole list of elements bound over the repetitions, and any expression over it evaluates **element-wise** into a list. `(a)-[x:R]->{1,2}(b) RETURN x.p` yields `[1]`, `[2]`, `[1,2]` — one row per match. Nested quantifiers nest the lists. The bounds are irrelevant: `{1,1}` confers group degree exactly as `{1,2}` does.

The **local** reference inside the element pattern keeps singleton degree, so `-[x:R WHERE x.p > 1]->{1,2}` still filters each repetition with a scalar comparison. That singleton/group split is ISO NOTE 78.

Three pieces implement it:
- `PathPattern::group_vars()` (`src/syntax/path_pattern.rs`) — the variables under a `Repeat`, however deeply nested. Purely syntactic, so classification is static.
- `attr_of_pathvalue`'s `PathValue::Group` arm (`engine.rs`) — maps the read over the group's elements and returns `Value::List`. A per-element `Failure` becomes a null cell, so the list length always equals the group's.
- `Runtime::agg_is_elementwise` — an aggregate whose argument mentions a group variable reduces **within** the match (`apply_aggregator_elementwise`, NOTE 78's `SUM(E.P)`), keeping one row per match; with a singleton argument it stays the ordinary row aggregate that collapses the rows. The two produce different row counts, so `run_query`'s `has_aggs` counts only *row* aggregates, `fold_aggs` leaves element-wise nodes for `run_expr` to evaluate on the representative row, and `eval_expr_item` projects them per row. `reduce_general_set` is the reducer both regimes share.

**Every site that asks "is this item an aggregate?" must ask the sharper question "is it a *row* aggregate?"** (issue #95). Two predate group variables and got it wrong: `checker::check_no_implicit_group_by` demanded a GROUP BY for `RETURN t.name, SUM(x.p)` although nothing collapses there, and the grouped projection fed the group's list to the scalar reducer and returned a silent `NULL` — while the *same* aggregate written `SUM(x.p) + 0` took a different arm and answered correctly. (That second arm is gone: RETURN items are all `ReturnItem::Expr` now, see below.) The classification is syntactic and duplicated on purpose (`Typechecker::agg_is_elementwise` mirrors `Runtime::agg_is_elementwise`); if they disagree, the typechecker demands a grouping the runtime then has no rows to collapse with. `ReturnItem::is_aggregate()` answers the *coarse* question and is right only where row arity is not what is being decided.

The typechecker already modelled this (`VariableType::Group(t).get_attribute(a)` is `group<T>`); `check_aggregator` unwraps `group<T>` to `T` so `MIN`/`COLLECT_LIST` over a group report the element type. **Not yet done**: ISO §20.12's `22G13 invalid group variable value` — a non-list, non-null group value surfaces as null instead of aborting (issue #90; see `docs/internals/iso-gql-gaps.md` §3.4).

### Path-pattern prefixes (ISO §16.6): modes, search, unbounded repetition

`PathPattern::Selected { prefix, pattern }` is evaluated in `engine.rs::run_path_pattern` and `src/runtime/path_select.rs`. The inner pattern runs with no LIMIT (selection ranks the full candidate set), then `apply_path_prefix` filters by mode and reduces by search, and any caller LIMIT is applied afterward. Selection partitions rows by the `(first node id, last node id)` boundary key and acts per partition:

- **Mode filter** (`path_satisfies_mode`): drops rows whose path repeats an edge (TRAIL) or node (ACYCLIC; SIMPLE allows only a closing first==last).
- **`ANY N`** (`select_any`): keep up to `N` rows per partition in production order.
- **`SHORTEST N [PATHS]`** (`select_shortest_paths`): the `N` shortest rows per partition, stable-sorted by edge length (ties broken by production order).
- **`SHORTEST N GROUPS`** (`select_shortest_groups`): every row whose length is among the `N` shortest distinct lengths in its partition.

For **bounded** patterns, `apply_path_prefix` materializes all rows then selects. For **unbounded** repetition, a dedicated finite search avoids materializing the infinite walk set:

- `run_repetition_shortest` (WALK + SHORTEST) is a length-ordered k-shortest **walk** search: a `BinaryHeap` (min-heap on path length, monotone `seq` tie-break) expands paths in non-decreasing length, with a per-`(first,last)` budget that admits ≤`count` paths (PATHS) or ≤`count` distinct lengths (GROUPS) and prunes the rest. It terminates on cycles because per-pair lengths strictly grow, and pruning is sound by optimal substructure (the prefix of a k-shortest walk to a node is itself among the k-shortest walks to its predecessor — `first` is fixed along a concat chain, so the per-pair budget is the per-node k-shortest-walk budget).
- `run_repetition_unbounded_mode` (TRAIL / SIMPLE / ACYCLIC) enumerates with a worklist, pruning any partial path that already violates the mode; bounded by `|E|` (TRAIL) or `|V|` (SIMPLE/ACYCLIC). A restrictive mode takes precedence over a co-present search (`SHORTEST 2 TRAIL …*` enumerates TRAIL-valid paths, then `apply_path_prefix` reduces that finite set by `SHORTEST 2`).

**BFS fast-path for single-edge shortest** (`try_shortest_bfs`, runtime side, `engine.rs`). The walk-enumeration heap above grows like `b^d` and OOMs on social graphs, so the `Selected` arm first tries a node-dominated BFS that settles each node once (O(V+E) per source). It activates only for the canonical `(src) [single-edge]{lb,ub} (tgt)` shape under WALK + `SHORTEST 1 PATHS|GROUPS` (`ANY`/`ALL SHORTEST`), with `lb ≤ 1` and an unlabelled-or-single-label edge that binds no variable; any other shape returns `None` and falls back to `run_repetition_shortest`, so semantics never regress. It drives the BFS from the smaller endpoint set (reverse-walking the adjacency when driven from the target), reconstructs paths through a predecessor DAG (all minimum-length paths for `GROUPS`, one for `PATHS`), and reproduces the generic enumerator's coincident-endpoint behavior under `+`/`{1,…}` — the length-0 self path for `*`, and the trivial undirected closed walk (`n-e-m-e-n`, ub-gated) under a non-zero lower bound; a directed coincident pair defers to the generic path. `FROGQL_DISABLE_SHORTEST_BFS=1` forces it off (the `shortest_bfs_test` differential suite asserts BFS ≡ generic). Collapses LDBC IC1/IC13 from tens of seconds to ~20–30 ms and unblocks IC14's OOM (now ~0.7 s median, real results).

**Typechecker gates** (`src/typing/checker.rs`): `check_unbounded_repetition` rejects an unbounded repeat whose nearest enclosing prefix does not license it (`PathPrefix::unbounded_support`), and rejects `SHORTEST` over `{n,}` with `n ≥ 2` (only `*`/`+` are supported; use a restrictive mode for higher lower bounds). `check_selective_isolation` enforces ISO §16.6 SR 5–8: a selective pattern (any non-`ALL` search) may share only its boundary (endpoint) variables with the rest of the query, so it stays evaluable in isolation; sharing an interior variable is an error. A `Selected` wrapper does not change variable types (`check_path_pattern` recurses through it).

### EXISTS / NOT EXISTS

`Expr::Exists { body }` and `Expr::NotExists { body }` are two distinct AST variants (the optimiser folds each to a different constant). Body is a `Box<Query>` accepting `MATCH`+`WHERE` clauses (one or more, including `OPTIONAL MATCH`); `RETURN`, `GROUP BY`, `LIMIT`, and `DISTINCT` are rejected by the parser since the body's purpose is proving non-emptiness, not projecting.

**Scoping** (typechecker `check_subquery_body`): the body is checked under a clone of the outer environment so outer-bound variables resolve via correlation, then the inner environment is discarded. References to inner-only vars from `RETURN` / outer `WHERE` produce the existing "variable not found" error. Both predicates type as `SimpleType::B`.

**Optimisation** (`src/optimizer/existential.rs`): runs after the per-pattern pushdown passes. Walks every `Expr` reachable from `Query` (WHERE filters, GROUP BY, RETURN, recursive into nested existentials), and rewrites empty bodies to literals — `false` for `Exists`, `true` for `NotExists`. The verdict is (Texists)'s, decided under the **outer environment**: the checker records it per body (`Typechecker::exists_body_proven_empty`, keyed by node address) and `lib::record_verdicts` copies it onto the body as `Query::match_known_empty` before the optimizer clones anything. A body is folded when Γ clashes with its own type for a shared variable, or when its pattern is empty and its WHERE names an outer variable (checked alone, that variable is unbound and the old fold gave up). An adjacent edge does **not** refine a variable — neither (Tnode)/(Tcat) nor the checker do that — so `MATCH (f:Tag) WHERE EXISTS { MATCH (f)-[:workAt]->(c) }` stays. A query compiled without the checker falls back to checking each body alone. **Keyed by address means the checker must type the query's own nodes**: `check_query` types a plain chain with `check_simple_chain`, not on the clone `collapsed_pattern()` returns; a clone there silently drops every verdict. No literal-Boolean propagation, so an inner-only fold inside an outer body does not collapse the outer.

The same mechanism serves the **optional equation**: an `OPTIONAL MATCH` whose body cannot match under the clauses before it gets `MatchStatement::Optional { known_empty: true }`, and `run_match_chain` null-extends every incoming row without evaluating the body (36 ms against 360 ms on LDBC SF0.1 for `(p)~[:knows]~(f) OPTIONAL MATCH (f)-[:workAt]->(t:Tag)`). Tests: `tests/it/outer_env_emptiness_test.rs`.

**Runtime** (`engine.rs::eval_exists`): three regimes share `Runtime::exists_cache: RefCell<HashMap<usize, ExistsCache>>` keyed by the body's heap address.
- *Uncorrelated* (no shared variable with outer μ): `run_match_chain(body, limit=1)` once, cache the bool; subsequent rows reuse it.
- *Correlated — pinned* (`ExistsCache::CorrelatedPinned`, the default when the body is LTJ-pinnable): per outer row, collapse the body to one pattern and run it with the correlation variables pinned to that row's node ids via `try_ltj_with_pins` (`pinned_run_multi`, which unwraps the `Filter` carrying the body's WHERE so the predicate still runs), then memoise the non-emptiness verdict by correlation tuple. The body is evaluated once per *distinct correlation tuple*, never over the whole graph. This is the LDBC IC4 / IC10 anti-join shape (one person → a handful of friends): collapses the per-param IC4 cost from a fixed full-graph materialisation (~3 s on a slow host, the old floor) to a few targeted probes. `exists_body_pinned` returns `None` (→ fall back to materialise-once) when a correlation value is not a `Node`, the body is OPTIONAL/`Selected`/non-decomposable, **or the body contains an undirected edge** (`PathPattern::has_undirected_edge` — pinning both endpoints of a `~[...]~` does not constrain the LTJ to that specific pair, so it would yield false positives; the undirected `~[:knows]~` in IC7's `isNew` takes this fallback). Force off with `FROGQL_DISABLE_EXISTS_PIN=1`.
- *Correlated — materialise-once* (`ExistsCache::Correlated`, fallback): `build_correlated_set` runs `run_match_chain(body, 0)` once (full body), projects every row onto the correlation set (sorted variable names), stores a `HashSet<Vec<PathValue>>`. Per outer row, build the probe key from μ and check membership — semi-join for `EXISTS`, anti-join for `NOT EXISTS`. Wins when the outer side binds many distinct correlation tuples (amortises the one scan); the pinned regime wins when it binds few.

The four phases live in commits `4d13327` (parse + typecheck), `163ee30` (fold optimiser), `134890f` (uncorrelated runtime), `d5b4a45` (correlated runtime). Tests in `tests/it/parser_test.rs`, `tests/it/typecheck_test.rs`, `tests/it/exists_fold_test.rs`, `tests/it/exists_runtime_test.rs`. Formal type rules in `latex/extension/main.tex` (`\textsc{TExists}`, `\textsc{TNotExists}`, plus `\isEmpty(\matchseq) \equiv e \lor \mathsf{empty}(\Gamma')` and the rewrite rules `\textsc{ExistsEmpty}` / `\textsc{NotExistsEmpty}`).

### Aggregates and RETURN arithmetic

`RETURN` has **one** item shape, `ReturnItem::Expr { expr, alias }`. Aggregates are ordinary expressions (`Expr::Agg(Box<Aggregator>)`) recognised in `primary_expr`, so they compose inside arithmetic — `COUNT(DISTINCT x) + COUNT(DISTINCT y) AS total` — and a bare `COUNT(x)` is simply a lone `Expr::Agg`. `Expr::contains_agg()` classifies a RETURN expr as reduced-over-group (not a grouping key).

A second variant, `ReturnItem::Aggregate`, used to hold the bare form. It bought nothing: every consumer immediately re-unified the two (`Aggregate => true, Expr => expr.contains_agg()`, roughly twenty times), so the split cost two arms per predicate and correctness depended on them agreeing — which is exactly how #95 happened, and why `SUM(x.p)` and `SUM(x.p) + 0` could disagree. Two behaviours had been resting on the split accidentally, and are now stated outright: `resolve_group_key` (`elaborate/mod.rs`) must skip an alias naming an aggregate, since an aggregate result is not a grouping key; and `parse_sort_key`'s direct-aggregate matcher (`ORDER BY COUNT(*)`) compares against `Expr::Agg` at the root of a RETURN item. `tests/it/return_item_shape_test.rs` pins both, plus grouping arity, DISTINCT, and ORDER BY typing through the reducer's result.

Runtime (`engine.rs::run_aggregated`): an aggregate-bearing RETURN expr is evaluated per group by `fold_aggs` — each `Expr::Agg` node is reduced over the group to an `Expr::Const`, then the residual arithmetic runs against the group's representative row (so non-aggregate leaves like `otherPerson.firstName` resolve to their grouped value). The typechecker types `Expr::Agg` as the reducer's result (`COUNT`→Int, `AVG`→Float, `SUM`→numeric, `MIN`/`MAX`→element type) and exempts aggregate-bearing exprs from the GROUP BY key check. This unblocked LDBC IC3 (`COUNT(DISTINCT messageX) + COUNT(DISTINCT messageY) AS totalCount`). Tests in `tests/it/count_test.rs`.

### Value subqueries, RECORD, scalar builtins, GROUP BY by variable (IC7 cluster)

Six value-expression primitives added together to unblock LDBC IC7 (`bench/ldbc-queries/ic7.toml`, `tests/ic7_test.rs`):

- **Division `/`** — ISO `<solidus>`; `Token::Slash`, `BinOp::Div`, lexed past the `/* */` comment (consumed earlier in `skip_whitespace`). Runtime `eval_binop`: Int/Int truncates, mixed/Float widen, div-by-zero → `Failure` → Null (3VL).
- **`FLOOR` / `CAST`** — a generic `Expr::Call { name, args }` with dispatch in `engine.rs::eval_call`. `FLOOR(x)→Float`. `CAST(x AS INTEGER|FLOAT)` *converts* the value (the target rides as `Expr::Type` in `args[1]`); distinct from `BinOp::As`, which only type-*asserts*. Both are soft keywords (only before `(`). Parser parses the CAST operand with `return_comparison()` so the `AS` separator is not swallowed. This is the home for future builtins (CEIL/ABS/SIZE/…); the path functions (`ELEMENTS`/`PATH_LENGTH`/`CARDINALITY`) also live in this dispatch — see *Named paths and path functions*.
- **`RECORD { k: <expr>, ... }`** — `Expr::Record { fields: Vec<(String, Expr)> }` with expression values. `RECORD` keyword optional (soft, before `{`); shares the brace parser with the bare `{k: v}` literal via `parse_brace_record`, keeping the `:`-lookahead value-vs-type split and a const fast-path (all-`Const` fields fold to `Value::Record`). Types as `SimpleType::Record`; `FieldAccess` already resolves fields.
- **`VALUE { MATCH ... RETURN <1 item> ORDER BY ... LIMIT 1 }`** — `Expr::ValueSubquery { body: Box<Query> }`, a correlated scalar/record subquery (arg-max per group). Parser `parse_value_body` (allows RETURN/ORDER BY/LIMIT, rejects GROUP BY/DISTINCT, exactly one item). Typecheck reuses `check_subquery_body` then types the single RETURN item. Runtime `eval_value_subquery` has two regimes, same split as correlated EXISTS (`ValueSubqueryCache { map, pinned }`, keyed by body heap ptr, cleared per top-level `run_query`): **pinned** (default when pinnable, `value_subquery_pinned`) runs the body per outer row with the correlation vars pinned to that row's node ids (`pinned_run_multi`), projects + ORDER BY + LIMIT 1, and memoises the value by correlation tuple — body evaluated once per *distinct tuple*, never globally; **materialise-once** (fallback) runs the body once, buckets all rows by correlation key, projects each bucket. When the `VALUE` sits in a RETURN item, the fallback runs **restricted**: `value_hint_scope` records the node ids each variable holds across the rows being projected, and `value_body_pins` hands the correlation variables' sets to `candidate_pins` (the MATCH-chain bind-pushdown's mechanism, same exclusions), so a body holding a shortest search starts from the probed nodes only — the SOSAFE shape `MATCH (c) WHERE EXISTS {…} RETURN VALUE { MATCH p = ANY SHORTEST (c)~*… RETURN MIN(path_length(p)) }` went 27.9 s → 0.17 s on a 1 600-street grid. The cache entry then carries `coverage`, so a miss *inside* it is an empty bucket and a miss outside it (a `VALUE` probed from a row the hint never saw) recomputes rather than answering empty. Pinned bails (→ materialise-once) on the same conditions as `exists_body_pinned` (non-Node correlation value, OPTIONAL/`Selected`, non-decomposable, undirected edge) plus a parameter correlation or a grouping/aggregate body (those need `run_aggregated`, not the plain arg-max projection). Force off with `FROGQL_DISABLE_VALUE_SUBQUERY_PIN=1`. This is IC7's dominant cost: its `VALUE { (person)<-[:hasCreator]-(m)<-[l:likes]-(liker) ... LIMIT 1 }` body, run uncorrelated, materialised the whole graph's like relation (109 k triples / param); pinned to `(person, liker)` it touches a handful — IC7 1.3 s → ~9 ms.
- **`GROUP BY <binding variable>`** — ISO `<grouping element> ::= <binding variable reference>`, so `GROUP BY liker, person` groups by node identity. `run_query` routes a GROUP-BY-without-aggregates query through `run_aggregated` (`needs_grouping = has_aggs || group_by.is_some()`). The typechecker's functional-dependency check (`check_returns_match_group_by`) accepts a non-aggregate projection when it structurally equals a key OR references only bare-`Expr::Var` grouping keys; subquery/aggregate-bearing items are exempt (evaluated on the group's representative row). **Grouping by a property** (`GROUP BY x.city`) only licenses the structural-match shape, not sibling attributes.
- **`ORDER BY <alias>.<field>`** — `SortKey::ColumnField { col, path }` (post-projection): walks a record-valued projected column. Needed because IC7 orders by `latestLike.likeCreationDate` where `latestLike` is a VALUE-subquery record column.

Latent fix made here: `eq_value` (the `GroupKey` equality backing grouping/DISTINCT) had no `Value::Node`/`Edge`/`Null` arms, so two equal nodes compared unequal — grouping by a node variable never collapsed. Now compares reference values by id. Elaboration recurses into subquery bodies (`elaborate_expr` over RETURN / ORDER BY / Filter exprs) so a subquery's own descriptor `value_filters` lower. Tests: `tests/{division,builtin_floor_cast,record_expr,group_by_var,value_subquery,ic7}_test.rs`. Remaining LDBC IC blockers + roadmap in `docs/internals/iso-gql-gaps.md`.

### Named paths and path functions (ISO §16.6 + §20.16)

`MATCH p = (a)-[:knows]->(b)` binds a whole comma operand's matched path to a path variable, materialized as a `Value::Path` for the §20.16 path functions. Unblocks the shared prerequisite of LDBC IC1 / IC13 / IC14 (each still has one further gap: `COLLECT_LIST`, `CASE WHEN`, list comprehension).

- **AST**: `PathPattern::Named { var, pattern }` wraps one operand, *outside* any §16.6 prefix (`Named { var, Selected { prefix, pattern } }`). Parsed in `path_pattern_operand` by an ISO `<path variable declaration>` lookahead (`Name` `=` at the operand start — a comparison `=` never begins an operand). The wrapper is transparent everywhere it is walked (elaborate, optimizer pushdown, the typechecker's isolation/unbounded/var-count passes); it never appears below a Concat, so LTJ on a single operand still fires and only a comma-joined Named operand falls back to hash-join.
- **Value model**: `PathValue::Path(Vec<PathValue>)` (binding-table form, distinct from `Group` so it projects to `Value::Path`, not `Value::List`) and `Value::Path(Vec<Value>)` (projected form, alternating node/edge reference values in match order). Both wired into `path_value_to_value`, `hash_value`, `eq_value`. A path is never a property value — `value_to_prop` (store) errors on it.
- **Runtime** (`engine.rs::run_path_pattern` `Named` arm): evaluate the inner operand, then bind `var → PathValue::Path(row.path().0.clone())` per row. The path is captured from the `ResultRow.paths` the runtime already builds (including the LTJ and SHORTEST paths), not recomputed.
- **Path functions** (`eval_call`): `ELEMENTS` (all elements), `PATH_LENGTH` (edge count), `CARDINALITY` (node + edge count) are ISO §20.16. `NODES` / `EDGES` (node-only / edge-only projections) are **not** ISO — they are a documented translation divergence for the LDBC queries; mark them as such in the toml. All are soft keywords resolved by `path_function_name` (only `NAME(` is special, so `nodes`/`elements`/… stay usable as variables and labels).
- **Types**: terminal `SimpleType::Path` + `VariableType::Path` (only meets/subtypes itself, never refines against schema, `is_empty == false` so a path binding never empties an environment). The checker binds `var → VariableType::Path` in the `TypeEnvironment` and requires each path-function argument to type as `Path` — a provably non-path argument (e.g. a node variable) is a hard type error.

Tests in `tests/it/named_path_test.rs`. Full ISO context + roadmap in `docs/internals/iso-gql-gaps.md` §2.9.

### Null semantics

`Value::Null` is a first-class variant, and the 3VL *unknown* truth value **is** the null value (ISO: no separate `Unknown`). A missing property/record key on a bound element reads as `Success(Value::Null)` — FPPC rule `Ra` "ok null" — so 3VL sees a null (lenient), while a genuine type error stays a `Failure`. Explicit nulls round-trip through the on-disk format.

- **Residual `WHERE` / general expressions** (`engine.rs` `run_expr` / `eval_binop`): classic 3VL. Arithmetic / comparison / `IN` propagate null (any null operand → null); `AND`/`OR` use the SQL truth tables (`false` absorbing for `AND`, `true` for `OR`; else null); `NOT null → null`; `null AS T → null` for any (nullable-by-default) target. A genuine **type error** (non-bool in boolean position, failed non-null cast, div-by-zero) is a `Failure` and **empties the path** — dropped in `WHERE`, null cell in `RETURN` — regardless of essential/inessential position (the strict subset of ISO `UA004`; we never short-circuit-suppress an inessential error). The typechecker's `cod` override for `OR`/`AND` (result `Bool` unless *both* operands meet ⊥ against `Bool`) keeps the static emptiness judgment an under-approximation. Known ISO gap: an *essential* type error and a `NOT NULL`-site null should raise a hard data exception (`22G12`/`22G03`); froGQL empties instead (FPPC "type errors yield empty outputs") — tracked as a future *ISO data-exceptions* workstream in `docs/internals/iso-gql-gaps.md`.
- **Composite equality is element-wise 3VL** (`runtime::eq_verdict`): `=` / `<>` / `IN` recurse through lists and records, so a null *inside* a composite makes that position unknown — `[1, null] = [1, null]` is `1 = 1 AND null = null`, i.e. null, not true (the same verdict SQL gives a row comparison whose only disagreement is a null). Structure is decided before contents: a length or key-set mismatch is a definite `false` whatever the nulls say, and within a matching shape one definitely-disagreeing position wins over any unknown one. Distinct from `eq_value`, which backs GROUP BY / DISTINCT and deliberately treats null as *equal* to null so grouping keys collapse (ISO §14.6) — equality-as-a-predicate and equality-as-a-grouping-key are different relations; do not merge them. Pinned by `tests/it/null_test.rs`.
- **A type mismatch is an error at the top, `false` inside a composite** (`EqVerdict::Mismatch`): `1 = 'a'` has no common domain, so it reduces to `ExprResult::Failure` — which does not abort the query, it propagates outward and empties the path (row dropped in `WHERE`, null cell in `RETURN`). The *same* pair inside a list is `false`: `[1] = ['a']` is a definite bool, because the element-wise comparison has no domain check to report a mismatch against and must be total. Numbers compare across the int/float split (`1 = 1.0` is true) so the pushed-down and residual paths agree on a float-valued property; node-vs-edge is a definite `false` per ISO §4.4.4 (different referents), not a mismatch. Since operands are evaluated before the connective runs, an error is **never** suppressed by an absorbing operand: `true OR 1 = 'a'` empties the path, while `true OR null` is true. ISO §UA004 permits suppressing an error in an inessential position; froGQL declines that latitude (a strict subset — it rejects what ISO would accept, never the reverse).
- **3VL in `cmp_values`** (`runtime/mod.rs`): null on either side yields `false`, so a *pushed-down* predicate involving null is dropped from the result. Used by the LTJ filter loop (`NodeAttrCmp`) and the standard scan (`filter_node`/`filter_edge`); the residual-`WHERE` path above yields `null` (which likewise drops the row via `get_bool`), so the two agree on the keep/drop decision.
- **Aggregate null elimination** (`engine.rs` `collect_aggregate_values`): both `ExprResult::Failure` and `Success(Value::Null)` are dropped before the reducer runs. Empty aggregates emit `Value::Null`.
- **Wire format**: `PropValue::Null` carries tag byte 6 (no payload). Nested nulls inside lists / records survive the round-trip. Top-level nulls are encoded as key absence — the property is omitted from the on-disk record.
- **Surface syntax**: the lexer accepts `null` / `NULL`. The parser emits `Expr::Const(Value::Null)`. The typechecker maps the literal to `SimpleType::Star` so `WHERE x = null` does not collapse the surrounding type derivation. `IS NULL` and `IS NOT NULL` (parsed via `try_is_null` lookahead) produce an `Expr::IsNull { operand, negated }` that returns `Value::Bool` regardless of operand type; a missing attribute reads as `Value::Null` (so `IS NULL` matches it), and an unbound-variable `Failure` is likewise treated as null for the test.

### CSV loader

`csv_loader::load_from_csv_dir(path)` reads `spanner_import_config.json` to discover node/edge files. Node files are identified by NOT having SRC_ID/DST_ID columns (case-insensitive). The ID column is found by trying: `vid`, `<Label>_id` (case-insensitive), any `*_id` column, then first column. Edge labels are inferred by stripping known node type names from the config's `label` field or the filename. All column lookups are case-insensitive.

### Storage format (.gdb files)

4 KB pages, slotted-page layout for variable-length records. Header page 0 stores root pointers to string table, label indexes, adjacency index, a CSR adjacency root, and an **element-name table root** (`names_root`, bytes 104-107). Node/edge records reference strings by ID; the `user_id_str_id` field indexes the *name* table, everything else the shared string table. The split exists so `open` can skip the names — see *GraphAccess trait* above. `names_root == 0` marks a legacy file whose names sit in the shared table. Property values are tagged with `VALUE_TYPE_*` constants in `store/record.rs` (Int=0, Str=1, Bool=2, Float=3, List=4, Record=5, Null=6).

Adjacency has two on-disk representations. The current writer emits **only CSR**; the legacy format is read-only-supported for backward compat:

- **CSR (written, header `csr_adjacency_root`)** — six `Vec<u32>` page chains: `[out_offsets, out_flat, in_offsets, in_flat, und_offsets, und_flat]`. Loaded in O(N + E) total via six big sequential reads; node `n`'s edges are `flat[offsets[n]..offsets[n+1]]`. Stored in memory as three `AdjCsr { offsets: Vec<u32>, flat: Vec<u32> }` on `LazyGraphStore`. Built and written by every `save_graph` call (added commit `34d97c0`).
- **Legacy per-node chains (header `adjacency_root`)** — one page chain per node listing `(edge_id, other_node, kind)` triples (kind 0=out, 1=in, 2=und). **No longer written**: it spent one 4KB page per node, ~93% of them near-empty (1.33 GiB of 1.42 GiB at SF0.1). Dropping it took the SF0.1 `.gdb` from 1.39 GiB to 136 MiB (~10.5×), comparable to the 89 MiB source CSV. `LazyGraphStore` still reads it (rebuilding CSR via bucket-sort) for pre-CSR files; `DiskGraphStore` now builds adjacency in RAM from the edge-topology arrays it already loads, so it ignores both on-disk adjacency roots. Re-save old files to shrink them.

See `docs/internals/storage-architecture.md` for the full spec.

`StringTable::str_to_id` (the String→ID dedup map used for writes and label-index lookups) is built lazily on first access. `load()` only fills `id_to_str`; the dedup map is `RefCell<Option<HashMap>>` and populated by the first `intern` or `id_for_str` call. Read-only LazyGraphStore queries never trigger the build, saving ~50% of the load cost.

### Open-time performance

`LazyGraphStore::open` runs a fixed pipeline of phases. Each contributes to total open latency; bottlenecks have moved as the format and in-memory layout evolved. Current breakdown on `bench/data/ldbc-sf0.1.gdb` (CSR-format, 327K nodes / 1.5M edges, warm OS cache):

| Phase | Cost | Where |
|---|---|---|
| pager open | ~0 ms | `Pager::open_with_cache` |
| string table | ~80 ms | `StringTable::load` (id_to_str only — see lazy str_to_id) |
| topology + indexes | ~70 ms | `load_from_indexes` — six CSR sub-chains read sequentially |
| catalog | ~0 ms | `catalog_io::read_catalog` |
| secondary index auto-build | ~420 ms | `build_auto_indexes_bulk` — single pass over node records, u32-keyed buckets |
| secondary index DDL replay | ~per-DDL | `secondary_index_io::read_specs` + `build_declared` per persisted entry; `0 ms` when the file has no DDL list (legacy or no `CREATE INDEX`) |
| LTJ TripleIndex (eager) | ~670 ms | `Runtime::warm_triple_index` — six sorted orderings of all triples |
| LTJ succ0 tables | ~1 ms | `compact::build_succ_tables` — one linear pass per trie, on the compact representation only, on both the build and the sidecar-load path. 3 ms on a 16.4 M-edge graph. Traced separately on purpose: the sidecar exists because open-time work on a large graph once cost two minutes, so nothing added to open should be able to grow back into that invisibly |
| **total** | **~570 ms warm** | (from a 6.30 s baseline before the optimisation series) |

`FROGQL_TRACE_OPEN=1` prints the per-phase timings. The current dominant phases (TripleIndex, secondary index) are both cheap to write to disk and would drop to a memory-map at the cost of ~12% (TripleIndex) and ~3% (secondary index) extra `.gdb` file size — not yet implemented.

Existing `.gdb` files written before commit `34d97c0` lack the CSR adjacency root and load via the legacy per-node chains (~5 s topology phase). Re-import or re-save to upgrade in place.

### Vector search (`NEAREST`)

Non-ISO extension for "which nodes satisfy this pattern **and** are among
the k nearest to a query vector". Built to compare three evaluation
strategies, not as a product feature. Full write-up in
`docs/internals/vector-search.md`.

**The similarity arc.** A correlated `NEAREST k b.attr TO VECTOR(a, 'attr')` relates `a` to `b` the way an edge does — with `a` bound, `b` ranges over at most `k` values — so the variable order treats the pair as joined: neither is lonely, and binding one re-weighs the other. What it is **not** is symmetric: "`b` is among `a`'s `k` nearest" does not imply the reverse, and no index answers the reverse, so the arc can only be traversed from the anchor. That makes it a *constraint* on the order (`VarInfo::prereq`) and not merely a weight, and it is load-bearing rather than an optimisation: the search answers a visit whose anchor is unbound with **no rows**, so a free order that picked the search variable first would return fewer rows in silence. With a pinned level `VeoOverride::pin_at_after` enforced the same thing.

**Correlated form** (`runtime/vsearch/correlated.rs`): when `<expr>` names
a pattern variable — `NEAREST 50 v11.hog TO VECTOR(v00, 'hog')` — the
query vector is a function of the row, so the clause is a similarity
*join*: one ranking per distinct anchor binding. The surface needed
nothing new (that spelling always parsed and typechecked); what was
missing was the evaluation, and until this arm existed such a clause
returned **zero rows in silence**, because `resolve_spec` evaluates the
query vector against an empty assignment. The arm runs the pattern once,
partitions rows by the anchor, and ranks each partition through
`post_filter::rank_buckets` so the two arms share one definition of "the
k nearest of this candidate set". `FROGQL_VEC_SOURCE` still picks the
per-partition stream; `FROGQL_VEC_STRATEGY` does not apply (the in-LTJ
arms hook a single ranking into a VEO level and a correlated clause has
one per anchor). `stats.arm` reports `correlated+<source>` and
`stats.anchor_groups` the partition count.

**Both in-LTJ arms have a correlated form** (`correlated::run_correlated`
→ `in_ltj`): force the anchor above the search variable in the VEO
(`VeoOverride::pin_at_after`) and the anchor is bound by the time a visit
reaches the search level. Vector, top-`k` threshold and corpus stream all
become per-anchor and reset together in `VecCtx::retarget`; selection is
per anchor too (`in_ltj::select_per_anchor`). **An anchor's visits are
not generally contiguous** — `pin_at_after` constrains the anchor only
relative to the search variable, so at a level past 0 the join revisits
an anchor once per binding of the variables above it and `retarget` fires
per *visit*. A reset threshold only under-prunes, so the answer is
unchanged; the cost is not, and `memo` sidesteps it by construction (one
retarget per anchor, whatever order the join used). `interleave` holds
one anchor at a time;
`memo` files phase 1's candidates per anchor (`VecCtx::anchor_tables`,
first-seen order) and runs its single walk once per anchor in phase 2 —
"once, globally" becomes "once per anchor", at the cost of holding every
anchor's candidates at once. Retargeting happens in phase 2, since phase
1 consults no ranking. `pre` does not: it would need the minimal
sub-pattern binding the anchor, which is query planning this engine does
not do; it partitions and records why. Tests:
`tests/it/correlated_nearest_test.rs`.

**`memo`'s phase-2 walk carries three cuts** (`walk_ranking`): past the
threshold (the original, with `tau_eps` slack); **`k` held** — the same
fact one entry earlier, sound only against an exactly sorted stream so a
caller asking for slack keeps walking; and **every candidate seen** — the
table is empty, so no remaining stream entry can be in it whatever the
threshold says. The third is load-bearing: it caps the walk at the rank
of the *last* candidate instead of at the end of the corpus, the same
discipline `post_filter::walk_global` applies with its `remaining`
counter. What it is worth depends on where that last candidate sits in
the ranking — a few percent with the pattern's images interleaved through
the corpus, an order of magnitude with them clustered ahead of it.
`FROGQL_DISABLE_MEMO_CUTS=1` is the kill switch the differential test
A/Bs both against, on the answer as well as the pop counts.

**The in-LTJ arms decline a residual `WHERE`.** `decompose_pattern` drops
a `PathPattern::Filter`'s predicate — sound through `run_path_pattern`,
which re-applies it, unsound for `in_ltj`, which decomposes directly and
returned rows the `WHERE` excluded. Post-filtering the output would not
repair it: the search prunes with a running top-`k` threshold, so a
rejected row has already tightened the cut and excluded neighbours that
belonged in the answer. `PathPattern::has_residual_filter()` gates it;
widening the value-predicate pushdown is what would re-admit those shapes.

Surface: `NEAREST <k> [ROWS] <var>.<attr> TO <expr> [AS <distvar>]`, a
clause between the MATCH chain and RETURN (so the distance variable is in
scope for projection / GROUP BY / ORDER BY). Modelled on the SPARQL
magic-predicate idiom `?img proc:hnswIterator ("idx" ?v ?d)`. `<expr>` is
a float list or `VECTOR(<node id>, '<attr>')`. `NEAREST`/`ROWS`/`TO` are
grammar-level soft keywords; `VECTOR` follows the `ELEMENTS`/`DATE` rule.
Two k-modes: distinct bindings (default) or rows (`ROWS`).

Vectors live in **sidecar files** (`<db>.vec.<attr>`), one per attribute,
outside the `.gdb` — a node record has no extra area, so per-node vectors
would otherwise become properties that every `node_props()` call decodes.
`src/vector/` holds metric, sidecar format, `VectorSet`/`VectorStore`, the
`NnCursor` trait, and HNSW (build + an unbounded best-first cursor that
emits on an `ef` lookahead). Reached from the runtime via
`GraphAccess::vectors(attr)`, defaulted to `None` — the LTJ
pattern-extraction functions hold only `graph: &G`, so anything on
`Runtime` would be unreachable from where candidate sets are produced.

Orthogonal to the strategy is `VecSource` — where the nearest-first
ranking comes from. `Hnsw` and `GlobalSort` produce a corpus-wide
ranking and share their walk exactly (every visit re-scans from rank 0
testing membership); they differ only in build cost and exactness.
`LocalSort` ranks only the current visit's candidates, so it never looks
outside the level. Pre-filter has no per-visit set and serves `LocalSort`
as `GlobalSort`, reporting the source that actually ran.

The two axes generate **eleven runnable arms**, covering five algorithms:
post-filter (1), `interleave` (2), the global pre-sort variant of it
(3, `interleave+globalsort`), pre-filter (4), and `memo` (5). Algorithms
2 and 3 share one module and differ only in the source — which is why the
source is a first-class axis and not an index/no-index flag.

Strategies in `src/runtime/vsearch/`: `post_filter` (run then rank; the
universal fallback and, with an exact source, the recall oracle),
`pre_filter` (pin the search variable per neighbour and re-run), and
`in_ltj`, which holds **two** algorithms selected by `NnMode`. All return
`IntermediateResult` so everything downstream is identical across arms.

`interleave` and `memo` bind the same variable at the same VEO level and
differ only in **when the ranking is consulted**, which is the axis under
study — hence two named strategies rather than one with a flag. The level
is reached once per binding of everything above it. `interleave` walks
the ranking inside each visit; the visits are each sorted but their
concatenation is not, so the cut is per visit and the ranking is
re-walked. `memo` hoists it out: phase 1 collects every candidate with
**all** the prefixes reaching it (one node is reachable by many paths, so
a key holds several and phase 2 must resume every one), phase 2 walks the
ranking once and resumes only what it accepts, making the cut global.

Measured on 20 000 items (`docs/internals/vector-search.md` §Results):
off level 0 `memo` pops 4 163 neighbours against `interleave`'s 198 964,
**48× fewer, and is still 1.4× slower in wall clock** — the join
dominates, so the ranking was never the bottleneck it looked like. At
level 0 there is one visit, nothing to re-walk, and `memo`'s table is
pure overhead. Both in-LTJ arms beat post-filter and pre-filter by 10×+.
Do not delete either arm: the pair is the result.

Two invariants worth not breaking: the sidecar **fingerprint** (ids are
graph-internal and `save()` renumbers them, so a stale sidecar points at
the wrong nodes — `vectors()` also returns `None` under unsaved node
insert/delete), and the **VEO override happening before filter placement**
(reordering afterwards leaves filters reading unbound variables, which is
silently wrong). `tests/it/vector_strategy_equiv_test.rs` pins all four
strategies equal under the exact sources, at every VEO level.

### SPARQL frontend (`src/sparql/`, feature `sparql`)

A SPARQL 1.1 `SELECT` becomes the same `Query` AST the GQL parser
produces and then takes the ordinary pipeline (`lib::compile_parsed`, the
half of `compile_query_with_cfg` after parsing). Parsing is `spargebra`'s;
`src/sparql/mod.rs` only translates its algebra. Design, coverage table,
open phases and measurements: `docs/internals/sparql-frontend.md`.

Load-bearing choices:
- **`SparqlMapping` says how RDF was laid out**, because the graph does
  not: predicate → edge label (whole IRI or local name), which node
  property is the key (`iri` string, or `import_ttl`'s integer `id`), and
  an optional common node label (without one, a constant IRI cannot use
  the `(label, key)` index and scans). `SparqlMapping::import_ttl("img",
  "id")` matches what `import_ttl` writes.
- **A variable denotes the term, not the node**: in expressions and
  projections it reads `x.<key>`. The key is unique, so equality on it is
  node identity.
- **Every unsupported construct is a named error**, never an
  approximation. Notably a `FILTER` over a variable only an `OPTIONAL`
  binds (a clause's WHERE belongs to that clause, so the chain cannot
  filter the left join's result), and a predicate variable mentioned more
  than once (it would denote the label; see the doc's phase 2).
- **`*` `+` `?` become `ANY SHORTEST` over only the closure**: a sequence
  holding one is split into comma operands at a hidden node, or the
  prefix would collapse the multiplicity of the plain steps.
- Hidden variables use a prefix chosen to occur nowhere in the input.

Tests: `tests/it/sparql_test.rs` checks each query against the answer
SPARQL defines and, where GQL can say the same, against that GQL on the
same graph.

### Optimizer

Pipeline (`src/optimizer/mod.rs`): `pushdown` → `unroll_repeat` per pattern; then `existential::fold_empty_existentials` and `order_by_alias::optimize` over the full Query. Detailed per-pass write-ups (rationale, before/after numbers, file lists) in `docs/internals/implemented-optimizations.md`.

Passes the runtime relies on (each one-line summary; flags + file refs are the operational bits):
- **LTJ multi-way join + concat** — see *Join strategy* above.
- **Type-predicate pushdown** (`is T` → descriptor `PropertyType`).
- **Value-predicate pushdown** (`x.attr <op> literal` for `=`, `!=`, `<`, `<=`, `>`, `>=` → `value_preds` on node descriptor; emitted as `FilterKind::NodeAttrCmp`; nodes only).
- **Selected-path boundary pushdown** (`pushdown.rs`, ISO §16.6) — into a `Selected` pattern, a mode-only prefix (`PathSearch::All`, e.g. `ACYCLIC`) admits *all* constraints, but a selective prefix (`ANY`/`SHORTEST`) admits **only boundary (endpoint) variable** constraints; interior-node predicates stay as a post-selection `Filter`. Sound because selection partitions per `(source, target)` pair: restricting endpoints before the search equals filtering after, whereas filtering an interior node before would change which paths are shortest. `Constraints::retain_vars` keeps only the boundary vars; `walk_kinds` and `merge_constraints` carry the split.
- **Index-driven constant folding** — `Eq` predicates that hit a hash index pre-bind the variable and drop it from VEO; empty hit short-circuits to zero rows. `pattern_extract::fold_indexed_constants`.
- **Range index folding** — `<` / `<=` / `>` / `>=` predicates that hit a btree precompute the matching set and replace `NodeAttrCmp` with `FilterKind::NodeInSet`. `pattern_extract::fold_range_filters`.
- **Repeat unrolling** (`unroll_repeat.rs`) — `(P){lb, ub}` → `Union(P^lb..P^ub)` for bounded ranges with a single-edge inner and empty freevars, of **any orientation** (directed / `~`-undirected / any-direction; any-direction arms route to the mirrored index via `try_ltj_mixed`, issue #71 — before that index existed they were excluded because they fell to the global hash-join, the issue-#57 OOM). Inserts anonymous `Node(None)` boundaries and distributes Union over Concat. `MAX_UNROLL = 8` (covers `{1,8}` and tighter). Fixed-length `lb == ub` short-circuits to a single flat concat with no Union envelope. `FROGQL_DISABLE_REPEAT_UNROLL=1`.
- **Seeded repetition traversal** (`engine.rs::try_concat_with_edge_repetition`, runtime side) — for `Concat(left, (edge){lb,ub})` where the inner is a single edge and `ub` is bounded, expands level-by-level from the filtered `left` rows via the adjacency `concat_with_*` steps, binding a named edge var as `PathValue::Group` (legacy `to_group`/`concat_group` semantics). Avoids `run_repetition_range`'s global materialization when the left side is selective. `FROGQL_DISABLE_SEEDED_REPEAT=1`; differential suite `tests/it/seeded_repetition_test.rs`.
- **ORDER BY alias resolution** (`order_by_alias.rs`) — `SortKey::Column(idx)` → `SortKey::Expr(AttrLookup)` when the alias is a pure attr lookup. All-or-nothing: aggregates / `GROUP BY` / non-resolvable specs bail.
- **MATCH-chain bind-pushdown** (`engine.rs::match_pushdown_pins`, runtime side) — a later plain `MATCH` clause runs with each shared node variable restricted to the ids the earlier clauses bound (`candidate_pins`, read by `get_candidate_nodes` and `bfs_endpoint`), instead of running unrestricted and being joined afterwards. Sound because rows are produced independently except under a selective prefix, which may share only its endpoints (§16.6 SR 7); interior variables of a selective pattern, group variables and variables bound to a non-node in any row are left alone. `MATCH (r:Reclamo)-[:EN_CALLE]->(c) MATCH p = ANY SHORTEST (c)~[:CRUZA_CON]~*(b)` on a 1 600-street grid: 26.5 s → 0.12 s. Order matters: the restriction flows left to right, so the selective clause must come *after* the one that binds its endpoint. `FROGQL_DISABLE_MATCH_PUSHDOWN=1`.
- **OPTIONAL MATCH bind-pushdown** (`engine.rs::optional_via_bind_pushdown`, runtime side) — per outer row, pin shared Node-typed vars via `pinned_run_multi` instead of evaluating the inner globally then left-outer-joining. SQLite-style correlated nested-loop. `FROGQL_DISABLE_OPTIONAL_PUSHDOWN=1`. Cuts LDBC IS5 ~93× on SF0.1. **Through `pinned_run_multi`, never `try_ltj_with_pins` directly**: the decomposition drops a top-level `Filter`'s predicate, so until 2026-12 a WHERE the optimizer could not push into a descriptor was ignored (`OPTIONAL MATCH (p)~[:knows]~(f) WHERE f.firstName = 'zzz' OR false` counted every friend). Pinned by `where_types_test::optional_pushdown_keeps_a_residual_where`.
- **BTree-LTJ-real top-k** (`engine.rs::try_btree_ltj_real`, runtime side) — drive the sort variable from a btree, run `pinned_run` per id (handles Union/Filter wrappers), early-exit at `LIMIT k` (single-spec) or first cohort boundary past `k` (multi-spec). For `Or`-of-leaves descriptors (`Comment|Post`), `or_candidate_labels_for_var` + `BtreeMergeCursor` k-way-merge per-label btrees in interleaved key order. The pin retains `NodeAttrCmp` / `NodeInSet` filters (pin fixes the NodeId, not the property value). `FROGQL_ORDERBY_FORCE=pdqsort|topk` forces it off. **It declines an anchored pattern** (`Runtime::pattern_is_anchored`: a node fixed on every row by an indexed equality, `(:Person {id: …})`). The walk costs about `k · L / M` pinned probes (`L` ids in the sort label, `M` in the answer) and the join about `M`; an anchor makes `M` small and sparse in `L`, so the join wins: LDBC IC8 674 ms → 8 ms, IC2 31 → 19 ms, while an unanchored "latest 20 comments" stays at 12 ms against 803 ms for the join. Before the rule, froGQL's default `lazy` backend lost IC2 and IC8 to its own `disk` backend, which has no btree and so never walked. `FROGQL_ORDERBY_FORCE=btree` restores the old choice; `Runtime::last_query_walked_btree()` says which ran, and `tests/it/order_by_optimization_test.rs` pins both directions.
- **DISTINCT dedup** — both projection paths use `HashSet<GroupKey>` for O(N). Non-aggregate path was O(N²) via `Vec::contains` until commit `f6f6519`. `GroupKey` (`engine.rs`) wraps `Vec<Value>` because `Value::Float(f64)` can't directly derive `Hash`.

### Secondary indexes

`LazyGraphStore` owns a `RefCell<SecondaryIndex>` (`src/store/secondary_index.rs`). On open, `build_auto_indexes_bulk` (single O(N) pass over node records) builds **hash + btree** for every `(label, prop)` whose values are unique within the label — captures LDBC's `*_id` columns and the temporal `creationDate`s. Hash and BTree coexist on the same `(label, prop)`. `IndexKey` covers `Int`, `Float`, `Str` and `Bool`; lists and records are not indexable, and a null property is absent from the record so there is nothing to index (issue #96).

**Numbers are one key domain, not two.** A float whose value is an exact integer within `i64` is canonicalized to `IndexKey::Int`, so `3` and `3.0` share a key — they must, since `3 = 3.0` is true in `eq_verdict` and `cmp_values`. Every other float is held as its order-preserving bit image (sign bit flipped for non-negatives, all bits inverted for negatives), which makes it `Hash + Eq + Ord` and keeps the `BTreeMap` in float order; `Ord` compares an `Int` against a `Float` by widening to `f64`, the same widening `cmp_values` applies, and NaN sorts last. That agreement is the invariant: **whether a predicate is answered from an index or from a scan must not change the answer**, so anything that changes `cmp_values`' numeric semantics has to change `IndexKey::Ord` with it.

Before this, a mixed int/float property produced a *partial* index that every consumer read as complete: `build_declared` skipped the unindexable values silently, and rows holding a float then vanished from range filters, `ORDER BY` (via `ordered_ids`) and equality — `p.m = 3` did not find a node holding `3.0`. The auto-builder escaped this only by accident, since its `total_present == label_count` guard means one float disabled the whole index. `tests/it/float_index_test.rs` pins every arm against a `MemoryGraphStore` scan oracle.

DDL: `CREATE [HASH | BTREE] INDEX [<name>] ON :Label(prop) [USING HASH | BTREE]`, `DROP INDEX <name>`, `SHOW INDEXES` (or `.indexes`). Both prefix and suffix syntaxes work; HASH is the default kind. Re-declaring the same kind on the same `(label, prop)` is the only conflict.

GraphAccess trait methods: `lookup_node_eq(label, prop, value) -> Option<Vec<Id>>`, `lookup_node_range(label, prop, lo, hi) -> Option<Vec<Id>>`, `lookup_node_ordered(label, prop, asc) -> Option<Vec<Id>>`. `MemoryGraphStore` (in-RAM JSON backend) returns `None` from all three and falls back to scan — it has no secondary index, so queries stay correct but unaccelerated.

**Postings are inline when single** (`Posting`): a value's node ids are an
`enum { One(Id), Many(Box<Vec<Id>>) }`, 16 bytes, heap-free in the `One`
case. The auto-builder only indexes a `(label, prop)` whose values are
*unique within the label*, so on an auto index every posting is `One` by
construction — the `Vec<Id>` it replaced cost 24 bytes of header plus a
heap block the allocator rounds to 32, to carry four, once per node, in
both the hash and the btree. Free at SF0.1; ~9.6 GiB of allocator padding
around 1.2 GiB of ids at 160 M nodes. `as_slice` uses `slice::from_ref`,
so every reader keeps its `&[Id]` and cannot tell the two apart.

**A node-only pattern reaches the index** via
`Runtime::indexed_candidates` (`engine.rs`), consulted by
`get_candidate_nodes` ahead of the label sets. Before it, `lookup_node_eq`
had exactly one caller in the engine — the LTJ constant-folding pre-pass —
which needs the pattern to decompose into triples, and a pattern with no
edges never does. So `MATCH (a:img) WHERE a.id = 1164163` scanned every
node carrying the label with a hash index sitting unused: 0.6 s at 1 M
nodes, 56 s at 160 M. The narrowing is a superset claim only (`filter_node`
still runs), and `required_labels()` is empty for a disjunction, so `A|B`
narrows to nothing rather than wrongly to `A`. Pinned by
`tests/it/auto_index_memory_test.rs`.

**Persistence (commit `2153319`).** Auto entries are memory-only (rebuilt every open, deterministic). DDL entries (`auto = false`) ARE persisted in the `.gdb` via `header.secondary_index_root` → chained `PageType::SecondaryIndex` pages → JSON-encoded `Vec<PersistedSpec>`. Save side: `save_graph_with_catalog_and_indexes_atomic` (`store/io.rs`). Load side: `LazyGraphStore::open` reads the list and replays each entry via `build_declared` after the auto-build. See `store/secondary_index_io.rs` and `docs/secondary-indexes.md`.

**Maintained across the overlay, not abandoned at the first mutation**
(`store/overlay_index.rs`). The base index is built from the on-disk
records at open and never updated, so anything staged in the overlay makes
it lie. The store used to answer that by declining the index outright —
`lookup_node_eq` returned `None`, the caller scanned. Correct, and
ruinous: the overlay lives until `.save`, so **one `INSERT` sent every
later lookup of the session to a full label scan with a per-node property
decode**, permanently. That is what made loading a graph by `INSERT`
quadratic — each edge needs a `MATCH` for its endpoints, and each of those
`MATCH`es pays the scan.

Now the base index is kept and an `OverlayNodeIndex` delta maintained
beside it, the same shape `runtime::ltj::delta` uses for the triple index.
A lookup is `base − {deleted} − {shadowed} + overlay`. *Shadowed* is the
subtle half: a base node the overlay touched may no longer hold the value
it was filed under, so it leaves **every** base answer, and the delta
re-files **all** of its indexed pairs so whatever still matches comes back.
Only the `(label, prop)` pairs the base index already covers are filed —
any other pair scans regardless.

Absorption is incremental by offset over
`MutationOverlay::touched_node_log`, so a sync costs only the nodes touched
since the last one. Measured on `examples/fraud_detection.gdb`, N rounds of
(point lookup + insert):

| N | delta | `FROGQL_DISABLE_OVERLAY_INDEX=1` |
|---|---|---|
| 300 | 0.04 s | 0.48 s |
| 1200 | 0.07 s | 2.00 s |
| 4800 | 0.21 s | 10.16 s |

Linear against quadratic: ×16 the rounds costs ×5 with the delta and ×21
without, so the speed-up grows with the load (12× → 29× → 48×).

**Two silent wrong answers came from the same gap**, and are what the
guard's *completeness* now closes. `lookup_node_eq` / `lookup_node_range`
checked only `new_nodes` / `deleted_nodes`, never `mod_node_props`: after
`SET a.k = 'new'`, a lookup of `'new'` returned **nothing** while the node
sat right there — and inserting any unrelated node made it appear, because
that tripped the other half. And `lookup_node_ordered` had no guard at
all, so a btree-driven `ORDER BY … DESC LIMIT 3` over a freshly inserted
maximum returned the three runners-up. Hence `sync_overlay_index` is one
predicate consulted by all three, and it carries a **witness**: the sizes
of the overlay's four node-state collections are recorded per sync, and a
change with no new log entry means some path mutated without calling
`MutationOverlay::touch_node`, which declines the index rather than
answering from a stale one. A detector, not a proof — but it catches the
"added a method, forgot the hook" case that produced both bugs.

Still open (the `C` half): a bulk-load mode that declines the indexes
outright and rebuilds them at `.save`, SQLite's "create the indexes after
the load" advice. The delta makes the general case linear; that would take
the per-insert index maintenance out of a load that knows it does not need
lookups yet.

**Backward compat**: legacy `.gdb` files have `secondary_index_root == 0` (the slot was previously reserved + zeroed); `read_specs` reports an empty list, behaviour identical to the pre-persistence path. TODO comment in `pager/header.rs` to drop the legacy interpretation eventually.

Diagnostic env vars: `FROGQL_DEBUG_INDEXES=1` (auto-built indexes + pinned variables), `FROGQL_DISABLE_INDEX_FOLD=1` (LTJ pre-pass off, A/B), `FROGQL_DISABLE_AUTO_INDEXES=1` (skip the auto-build at open), `FROGQL_DISABLE_OVERLAY_INDEX=1` (overlay delta off, A/B), `FROGQL_TRACE_OPEN=1` (per-phase open timings).

LDBC IC2 on `bench/data/ldbc-sf0.1.gdb` (15 params × 3 iters, lazy backend, `--limit 20`): 2417 ms (no indexes) → 1377 ms (auto hash+btree) → **8.7 ms** (TripleIndex cached + warmed at open, 276× total). Reference: GraphQLite (SQLite + Cypher) measures 32.8 ms median on the same query.

## Benchmarks

Two benches, deliberately split (full operational doc in `bench/cross-system/README.md`):

- **Internal bench** (`internal_bench` bin, `bench/INTERNAL_BENCHMARK.md`) — gqlite's own components in isolation (typechecker on/off, lazy/disk backend, RSS). Engine diagnostics, not cross-engine comparisons.
- **External / cross-system bench** (`bench/cross-system/`) — gqlite vs other graph databases on LDBC SNB Interactive Complex (IC) query latency. The headline numbers.

**Rebuild the `.gdb` with the binary under measurement** (`bench_setup --rebuild --skip-download`, ~10 s) before any run whose numbers matter. A `.gdb` built by an older binary keeps its old persisted DEFAULT schema in the catalog, and a stale schema can degrade compile-time numbers with no visible error — a 2026-07 run against a stale file measured `compile_chk` at 129 ms on a case that typechecks in 41 µs against a freshly built file (~3000×). Same reason the harness scripts must be preceded by `cargo build --release` after every pull (they only compile if the binary is *missing*, not stale).

### Cross-system harness (`bench/cross-system/`)

`run_all.sh` orchestrates **systems on the outer loop, ICs on the inner**: per system, set up once (load full LDBC SF0.1 into its native format), run each requested IC, then exit (per-system memory reclaimed at process exit). Output lands in `results/<timestamp>/` — per-(system,IC) CSV (`query;backend;params;row;iter;result_count;elapsed_ns`), `comparison.txt`, `setup_times.txt`, `run_info.txt`.

- **IC source-of-truth** is `bench/ldbc-queries/ic<n>.toml` — the canonical GQL the gqlite path runs directly via `ldbc_bench`. Each external system translates it to its own dialect file (`<system>/ic<n>.cypher` or `.gql`); per-system deviations live in `<system>/DIVERGENCES.md`. Only ICs with `status = "implemented"` run (currently IC2,5,6,8,9,11).
- **Row-equivalence oracle**: every runner sha256-hashes its iter-0 result and emits a `ROW … hash=<hex>` stderr line. `_lib/row_hash.py` **must byte-mirror** the `canonicalize_*` functions in `src/bin/ldbc_bench.rs` so all runners produce identical hashes for the same logical rows; `compare_results.py` cross-checks them. A mismatch is a real per-system translation bug, not noise — with ORDER BY in every toml the iter-0 result is deterministic, so byte-equal blobs ⇒ byte-equal results. This is what makes a cross-system latency comparison legitimate.
- **Measurement interface** (quote it when quoting numbers): external systems are timed through their Python drivers (~1–2 ms FFI per call plus row conversion). froGQL is timed two ways: `gqlite` (`ldbc_bench`, Rust API, evaluation only, checker off) and `frogql-py` (`frogql-py/run.py`, the PyO3 package, one `execute` call: parse, check, run, build Python rows). Compare froGQL with the others through `frogql-py`; the Rust number leaves out exactly the costs the others pay, which is a large share on the millisecond ICs. `run_server.sh` rebuilds the package with maturin on every run so a stale or PyPI wheel is never timed. List and record cells are hashed in froGQL's Rust Debug form by every runner (`_lib/frogql_debug.py`), and `ldbc_bench` prints floats with `{:?}` so `13.0` hashes like Python's `repr`.

**Adding a system**: create `bench/cross-system/<sys>/` with `setup.py` (load the full LDBC SF0.1, IC-agnostic — counts must match gqlite's 327 588 nodes / 1 477 965 edges), `run.py` (emit the CSV schema + the ROW hash via `_lib/row_hash.py`), `requirements.txt`, `ic<n>.{cypher,gql}` translations, `README.md`, `DIVERGENCES.md`; then register it in `run_all.sh` (`ALL_SYSTEMS`, `SETUP_CMD`, `SETUP_MARKER`, `RUNNER`, `REBUILD_FLAG`) and add the `backend`→system mapping in `compare_results.py`'s `_normalize`. `kuzu/` is the closest template for an embedded Python engine; `grafeo/` is the GQL-native one (and shows the dialect carve-outs: no second top-level `MATCH`, no `(:A|B)` pattern alternation, `GROUP BY` by property-expression not alias, sub-labels via `type=` filter).

Run + chart: `bench_setup` (downloads LDBC SF0.1) → `install_python_deps.sh` → `bench/cross-system/run_all.sh --only gqlite,<sys> --ics 2,5,6,8,9,11` → `python bench/cross-system/plot_results.py` (median-per-IC grouped bars, PNG + SVG). A separate synthetic micro-bench (same-data, same-query, result-verified latency on a generated social graph) lives in `bench/grafeo-vs-frogql/`. `bench/data/` and `results/` are gitignored.

## Conventions

- Labels in patterns require the `:` prefix: `-[:Transfer]->`, not `-[Transfer]->`.
- **Bins without tests say `test = false`** in their `[[bin]]` entry in `Cargo.toml` — all but `ldbc_bench`. Otherwise `cargo test` links and runs an empty test harness per bin, and each costs the macOS first-run charge (~72 s measured in an agent session) to report "0 tests". **If you add a `#[test]` to one of those bins, remove its `test = false` in the same change**, or the test never runs in the sweep. A new bin without tests gets a `[[bin]]` entry with `test = false`.
- **A new integration test goes in `tests/it/`, plus a `mod` line in `tests/it/main.rs`.** A file left directly in `tests/` compiles as a binary of its own again, which is the cost the merge removed. The one deliberate exception is `bench_test`.
- The `bench_test` integration target is slow (~1 min — it opens the committed example `.gdb` files and measures RSS). It stays a separate binary because it installs a `#[global_allocator]`, and a binary has only one. It currently passes; skip it during tight iteration, but `cargo test` (the full sweep) does include it.
- `bench/data/` is gitignored (large datasets, downloaded via `cargo run --bin bench_setup`).
- Example databases in `examples/*.gdb` ARE committed (small, useful for testing).
- Property values are tagged with `VALUE_TYPE_*` constants in `store/record.rs` (Int=0, Str=1, Bool=2, Float=3, List=4, Record=5, Null=6); changing the order is a breaking on-disk format change.

## Extending the surface

- **New DML op** (e.g. `MERGE`): lexer (token), grammar (`parse_*` arm), `src/syntax/dm.rs` (variant in `DmOp`), `src/runtime/dm.rs` (`apply_*` per binding), `GraphAccessMut` (if it touches disk), test file `tests/dm_<op>_test.rs`. The MATCH chain must run through `elaborate::elaborate_query` before iteration so descriptor `value_filters` lower into WHERE.
- **New built-in expression**: `Token` + lexer arm, parser of `factor` / `call`, `Expr::*`, runtime in `engine.rs::run_expr`, typechecker in `typing/` if it returns a non-trivial type.
- **New query clause** (e.g. `NEAREST`): field on `Query` in `src/syntax/query.rs`, parsed in `grammar.rs::finish_query_after_matches`, recursed in `elaborate::elaborate_query`, validated in `checker::check_query`, dispatched in `engine::run_query`. Every `Query { .. }` literal ends with `..Query::empty()` for exactly this reason — adding a field should not touch a dozen construction sites. Prefer a **grammar-level soft keyword** (`eat_keyword`, the `TRAIL`/`SHORTEST` treatment) over a lexer token, so the word stays usable as a variable, label, or property name.
- **New clause-bound scalar**: goes in `Assignment.scalars`, not a new `PathValue` variant. `PathValue` models graph elements and is matched exhaustively in a dozen places that have nothing sensible to do with a float; `scalars` is confined to `assignment.rs` plus one branch in `engine.rs`'s `Expr::Var`.
- **ISO syntactic sugar**: lives in `src/elaborate/`. Anything that changes *which* rows the query produces. The optimizer is reserved for performance-preserving transforms only.
- **Persisting something new in `.gdb`**: `pager/header.rs` (root `u32`), `store/io.rs::save_graph_*` (write side), `store/lazy.rs::open` (load side), `docs/internals/storage-architecture.md` (spec), and `fig:layout` in `latex/main.tex` if it ships in the paper.

## Anti-patterns

- Do **not** call `std::env::set_var` / `remove_var` in a test. Every integration test shares one process, so the variable changes the code path of whatever runs beside it — silently, and only sometimes. Set the field on `RuntimeCfg` / `OptimizerCfg` instead; a new kill switch gets a field there, not only a variable.

- Do **not** add an always-on dep for a bench- or REPL-only crate. Gate it behind the `bench` / `repl` feature and add `required-features = [...]` to the bin entry. The Python wheel (`frogql` on PyPI) MUST stay independent of `repl` / `bench` — never reference `rustyline`, `ureq`, `zstd`, `tar`, `sysinfo`, or `toml` from library code.
- Do **not** put semantic lowering in `src/optimizer/`. The optimizer is performance-preserving; anything that changes which rows the query produces belongs in `src/elaborate/`.
- Do **not** put a rebuilt structure in the `.gdb`, and do **not** persist one without a fingerprint that refuses a graph it no longer describes. "Cheap to rebuild" is a statement about a scale, not about a structure: the TripleIndex is 670 ms on 1.5 M edges and 252 s on 617 M, and the auto-built secondary indexes are 420 ms on 327 K nodes and ~74 s on 160 M. The LTJ index is therefore written to a **sidecar** — `<db>.ltj`, written automatically the first time a database is opened without a usable one — so the format is untouched, the file can be deleted to force a rebuild, and the `.gdb` does not grow. Every rejection (absent, stale fingerprint, other representation, truncated) is a rebuild and never an error, and a write that fails is neither.

  This rule used to read "do not persist by default … nobody pays 25 GiB of disk they did not ask for", and the change is deliberate: both sides of that trade moved. The default representation is now the compact one, roughly a third the size, and what the write buys is 252 seconds at *every* open of a large graph rather than one. Disk that can be deleted, against minutes that cannot be recovered, is not the trade the rule was written against. What survives from it: the `.gdb` is still untouched, deleting the sidecar is still the whole recovery story, and `FROGQL_LTJ_PERSIST=0` is the opt-out. The auto-built secondary indexes still have no escape at all.
- Do **not** skip `cargo test` before commit even if `cargo fmt` and `cargo clippy` pass. Lexer / grammar regressions slip past linters; the `--` line-comment change that broke `-->` edge sugar across three suites is the standing precedent.
- Do **not** call `run_dm` on a raw query, and do **not** hand it a merely *elaborated* one. The MATCH chain goes through `prepare_match_pattern`, which elaborates **and** optimizes. Without elaboration, descriptor `value_filters` (`{name: 'Alice'}`) are silently ignored and the DM matches too many rows. Without the optimizer, the filter never becomes a `value_pred`, `Runtime::indexed_candidates` has nothing to read, and every DM MATCH is a full label scan with a per-node property decode — 130× on the measured bulk-load shape, silently.
- Do **not** re-gitignore `node/index.js` or `node/index.d.ts`. They're auto-generated by `napi build` but committed to git (canonical napi-rs pattern). The npm publish job needs them at the checked-out SHA; the platform `.node` binaries arrive via build-job artifacts but the dispatcher JS + TS types do not. `0.2.0-rc.2` shipped a broken host package on npm because they were excluded from the tarball — only LICENSE + README + package.json reached the registry, and `require('frogql')` returned "Cannot find module".
- Do **not** hand-edit `.github/workflows/release.yml`. `dist` regenerates it wholesale from `dist-workspace.toml` + `[package.metadata.dist]`, and `dist plan` fails the moment the file drifts. Change the config, then run `dist init`. The PyPI/crates.io half of the release lives in `release-pypi.yml`.
- Do **not** add a `[[bin]]` that uses an optional dep without `required-features`. Auto-discovery leaves it ungated, and it builds fine locally (defaults are on) while breaking the CLI release, which builds `--no-default-features --features repl`. `internal_bench` shipped that way until the `dist` build caught it.
- Do **not** add a `prepublishOnly` script to `node/package.json` or any platform sub-package. npm fires the hook from `npm publish`, which would shell out to `napi pre-publish` (3.x; `prepublish` in 2.x) and recursively republish every platform — bypassing the workflow's idempotency loop and tripping 409 on whichever sub-package landed first.

## Pending and roadmap

`docs/frogql-for-agents.md` is the whole user-facing surface in one file,
written for an AI agent consuming froGQL rather than developing it: the
Cypher-isms that do not parse, the functions that do exist, the start-up
options, and an explicit list of what froGQL lacks. **Every example in it
was executed before it was written down.** Keep it that way — a guide
that is confidently wrong is worse for its reader than no guide, and its
whole reason for existing is that agents invent surface. Update it in the
same commit as any change to the query language, the DML surface, the
builtin functions, the CLI flags or the env vars.

ISO/IEC 39075:2024 features and known carve-outs live in `docs/internals/iso-gql-gaps.md`. Storage-format roadmap (incremental secondary indexes under DML overlay, WAL) lives in `docs/internals/storage-architecture.md`. Persisting the TripleIndex and maintaining it under DML are done — see *Join strategy* above.
