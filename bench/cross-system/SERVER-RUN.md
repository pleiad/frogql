# Final benchmark runs for the ISWC revision — server playbook

Everything below was validated end-to-end on a dev machine with
`--iters 1` (single query per system, row-equivalence checked). This
playbook is the full-iteration re-run on the benchmark server. Total
unattended time estimate: 1.5–3 h for the main run (grafeo dominates),
plus the SF3 download/build (~10–20 GB disk) for the scaling sweep.

## 0. One-time setup

```bash
cd <repo>/gqlrust && git pull
cargo build --release            # frogql, ldbc_bench, bench_setup, dml_bench

# Python deps for all six runners (kuzu, graphqlite, grafeo, neo4j
# driver, duckdb, psutil). Use a venv whose `python` is on PATH:
python3 -m venv bench/cross-system/.venv
source bench/cross-system/.venv/bin/activate
pip install -r bench/cross-system/kuzu/requirements.txt \
            -r bench/cross-system/graphqlite/requirements.txt \
            -r bench/cross-system/grafeo/requirements.txt \
            -r bench/cross-system/neo4j/requirements.txt \
            -r bench/cross-system/duckdb/requirements.txt

# Neo4j needs docker. If the server has it, nothing else to do —
# run_server.sh auto-starts the container (neo4j/docker.sh up).
# Without docker, neo4j is dropped from the run automatically.
docker info >/dev/null && echo "docker OK"
```

MillenniumDB has no wheel; build its server from source once and export
the binary (details in `millenniumdb/README.md`):

```bash
git clone https://github.com/MillenniumDB/MillenniumDB ~/MillenniumDB
(cd ~/MillenniumDB && ./scripts/setup_millenniumdb.sh)
export MDB_BIN=~/MillenniumDB/build/Release/bin/mdb
```

Without `MDB_BIN` (or `mdb` on `PATH`), `run_server.sh` drops
millenniumdb from the run with a warning.

Notes:
- graphqlite needs a Python whose `sqlite3` allows extension loading
  (stock Debian/Ubuntu python3 is fine; macOS system python is not).
- `bench/data/` artifacts (LDBC CSVs, .gdb) are reused if present from
  previous runs; `run_server.sh` rebuilds anything missing.

## 1. Main cross-system run (review actions R1.5, R2.3, R3.2, R3.3)

13 ICs × {froGQL-lazy, froGQL-disk, GraphQLite, Kuzu, Grafeo, Neo4j,
DuckDB}, 10 iters + 2 warmup, 10 GiB RSS cap, 600 s/runner timeout:

```bash
source bench/cross-system/.venv/bin/activate
nohup bench/cross-system/run_server.sh > /tmp/frogql-bench.out 2>&1 &
tail -f /tmp/frogql-bench.out
```

Outputs land in `bench/cross-system/results/<ts>/`:
`comparison.txt` (per-IC latency tables + row-hash oracle),
`memory.csv` (peak RSS per system×IC), `setup_times.txt`,
`run_info.txt` (now includes cpu_model/cpu_cores/ram_gb).

Expected skips (visible in `skipped.log`, not errors):
- graphqlite on IC1/3/4/7/12/13 (no translations — documented carve-out)
- duckdb on everything except IC2/6/11 (in-situ baseline is 3 ICs by design)

## 1a. TOPLAS figures (one command)

Both figures of the TOPLAS article — cross-system latency on every IC
froGQL implements (froGQL lazy vs Neo4j, Kuzu, MillenniumDB, Grafeo) and
the type checker's cost per IC beside execution — plus their plots:

```bash
source bench/cross-system/.venv/bin/activate
export MDB_BIN=~/MillenniumDB/build/Release/bin/mdb
nohup bench/cross-system/run_toplas.sh > /tmp/toplas-bench.out 2>&1 &
tail -f /tmp/toplas-bench.out
```

froGQL runs twice: through its Python package (`frogql-py`, the bar in
the figure, timed through the same interface as every other engine) and
through its Rust API (`gqlite`, kept in the CSV for reference). The
first needs `maturin` in the venv (`pip install maturin`, or pass
`--install-deps`); `run_server.sh` rebuilds the package on every run.

The results directory it prints holds `latency-paper.pdf`,
`typecheck.pdf` and `typecheck-table.tex`. `--skip-cross` runs the
type-checker figure alone (no external engine needed);
`--systems` / `--ics` / `--iters` narrow the run.

It also times the rewrites table (`rewrites.csv`, `rewrites-table.tex`).
To run that table alone, into an existing results directory:

```bash
bench/cross-system/rewrites_bench.sh --out bench/cross-system/results/<timestamp>
```

The plots need `matplotlib` and `pandas` in the active Python. The script
checks for them before the benchmark starts; `--install-deps` installs
them. To redraw the plots of a finished run without running it again:

```bash
bench/cross-system/run_toplas.sh --plots-only bench/cross-system/results/<timestamp>
```

## 1b. froGQL vs MillenniumDB only

```bash
export MDB_BIN=~/MillenniumDB/build/Release/bin/mdb
nohup bash bench/cross-system/run_server.sh --systems gqlite,millenniumdb \
    --ics 2,6,8,11,12,13 > /tmp/frogql-vs-mdb.out 2>&1 &
tail -f /tmp/frogql-vs-mdb.out
```

The first run builds MillenniumDB's database (`millenniumdb/setup.py`,
~8 s on the benchmark server). IC2, IC6, IC8, IC11 and IC13 must report
every system agreeing on every row; IC12 cannot (list column) and its
content was checked separately. Leaving `--ics` out runs every IC, and the
seven MillenniumDB cannot answer show up as `[FAIL] millenniumdb.icN` in
`skipped.log`. Why each one is out: `millenniumdb/DIVERGENCES.md`.

## 2. Ablation run (R1.1, R2.1 — "which optimization buys what")

gqlite-only, 5 modes (baseline, no-fold, no-unroll, no-pin, no-bfs):

```bash
bash bench/cross-system/run_all.sh --only gqlite --backends lazy \
    --ablate --iters 10 --warmup 2 --timeout-s 900
```

The interesting cells: no-pin on IC4/IC7, no-bfs on IC1/IC13,
no-fold on IC2/IC8, no-unroll on IC6/IC11-shaped chains.

## 3. Ingest-cost table (R4.2)

Run AFTER the main run finishes (it force-rebuilds every system's DB):

```bash
bash bench/cross-system/ingest_bench.sh        # add --only ... to subset
```

Produces `results/ingest_<ts>.csv` (system;elapsed_seconds;db_bytes;status).
Local SF0.1 references (Apple M3 Max): gqlite 20.6 s / 1.49 GB,
kuzu 2.9 s / 94 MB, graphqlite 16.8 s / 347 MB, grafeo 39.0 s / 92 MB,
neo4j 44.3 s over bolt (incl. wipe).

## 4. Break-even analysis (R4.2)

```bash
python bench/cross-system/duckdb/breakeven.py \
    bench/cross-system/results/ingest_<ts>.csv \
    bench/cross-system/results/<main-run-ts>/
```

Prints, per IC, after how many queries each engine's ingest pays for
itself vs DuckDB scanning the CSVs in place.

## 5. Scaling sweep (R2.6) — SF0.1 → SF3

Downloads + builds SF3 on first run (large: dataset ~1.4 GB compressed,
.gdb build needs several GB of disk/RAM; check `df -h` first):

```bash
bash bench/scaling/run_scaling.sh --sfs 0.1,3 --iters 5 --warmup 1 \
    --mem-limit-gb 28
# SF10 too, if disk/RAM allow:
#   bash bench/scaling/run_scaling.sh --sfs 10 --iters 3 --warmup 1
```

Outputs `bench/scaling/results/<ts>/`: per-(SF, backend) latency CSVs,
`*.open.txt` (open-time phase breakdown), `*.mem.txt` (peak RSS —
works on Linux; was -1 on the macOS validation).

## 6. DML micro-benchmark (R1.3)

```bash
./target/release/dml_bench bench/data/ldbc-sf0.1.gdb \
    --n 1000 --probe-iters 7 > bench/cross-system/results/dml_bench.csv
```

Local references: INSERT ~800 K stmts/s (overlay append), MATCH+SET
~8.6 K/s, MATCH+DETACH DELETE ~15.6 K/s, post-DML first-query penalty
~660 ms (TripleIndex rebuild).

## 7. Plots

```bash
python bench/cross-system/plot_results.py \
    bench/cross-system/results/<main-run-ts>/cross_system.csv
```

`plot_results.py` already knows the new labels (froGQL (disk), Neo4j,
DuckDB (in-situ), the no-* ablation modes).

## Measurement caveat (quote when quoting numbers)

External systems are benched through their Python drivers (~1–2 ms
FFI per call); Neo4j additionally pays a bolt round-trip to a local
dockerized server. froGQL is benched both through its Rust binary
(`gqlite`, evaluation only) and through its Python package
(`frogql-py`, one `execute` call, the same interface as the others);
compare engines through `frogql-py`. The row-equivalence oracle is the
apples-to-apples part of the answer check.
