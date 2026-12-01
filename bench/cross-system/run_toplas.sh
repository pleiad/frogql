#!/usr/bin/env bash
# The two figures of the TOPLAS article, in one unattended command:
#
#   1. cross-system latency on every IC froGQL implements, froGQL on
#      its default (lazy) backend against Neo4j, Kuzu, MillenniumDB and
#      Grafeo — run_server.sh does the work (dataset, engine setup,
#      memory cap, row-equivalence oracle);
#   2. the type checker's cost per IC beside the execution time, on
#      froGQL alone (ldbc_bench --typecheck-csv);
#   3. both plots as PNG/SVG/PDF, plus a LaTeX table of (2).
#
# Prereqs: the same as SERVER-RUN.md §0 — a Rust toolchain, a Python
# venv with the engines' deps active, docker for Neo4j, and MDB_BIN
# pointing at a MillenniumDB server build. A system whose prerequisite
# is missing is dropped with a warning, not a failure.
#
# Usage (typical, unattended):
#   source bench/cross-system/.venv/bin/activate
#   export MDB_BIN=~/MillenniumDB/build/Release/bin/mdb
#   nohup bench/cross-system/run_toplas.sh > /tmp/toplas-bench.out 2>&1 &
#   tail -f /tmp/toplas-bench.out
#
# Flags:
#   --systems a,b,c   engines for figure 1 (default:
#                     gqlite,neo4j,kuzu,millenniumdb,grafeo)
#   --ics 1,2,...     ICs (default: every implemented one, 1-9 and 11-14)
#   --iters N         measured iterations per parameter row (default 10)
#   --warmup N        warmup iterations per parameter row (default 2)
#   --tc-iters N      compiles each way per row for figure 2 (default 500)
#   --skip-cross      only figure 2 (no external engines needed)
#   anything else     passed through to run_server.sh (e.g. --install-deps)
#
# Output: bench/cross-system/results/<timestamp>/ with
#   cross_system.csv, comparison.txt, memory.csv   (figure 1 data)
#   latency-paper.{png,svg,pdf}                    (figure 1)
#   typecheck.csv, typecheck.log                   (figure 2 data)
#   typecheck.{png,svg,pdf}, typecheck-table.tex   (figure 2)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

SYSTEMS="gqlite,neo4j,kuzu,millenniumdb,grafeo"
ICS="1,2,3,4,5,6,7,8,9,11,12,13,14"
ITERS=10
WARMUP=2
TC_ITERS=500
SKIP_CROSS=0
PASSTHROUGH=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        --systems)    SYSTEMS="$2"; shift 2 ;;
        --ics|--ic)   ICS="$2"; shift 2 ;;
        --iters)      ITERS="$2"; shift 2 ;;
        --warmup)     WARMUP="$2"; shift 2 ;;
        --tc-iters)   TC_ITERS="$2"; shift 2 ;;
        --skip-cross) SKIP_CROSS=1; shift ;;
        -h|--help)
            awk 'NR==1{next} /^#/{sub(/^# ?/,""); print; next} {exit}' "$0"
            exit 0 ;;
        *) PASSTHROUGH+=("$1"); shift ;;
    esac
done

cd "$REPO_ROOT"
GDB="bench/data/ldbc-sf0.1.gdb"

# CSV `backend` name each runner writes, for the plot's --systems.
backend_of() {
    case "$1" in
        gqlite)       echo lazy ;;
        neo4j)        echo neo4j-cypher ;;
        kuzu)         echo kuzu-cypher ;;
        millenniumdb) echo millenniumdb-gql ;;
        grafeo)       echo grafeo-gql ;;
        graphqlite)   echo graphqlite-cypher ;;
        duckdb)       echo duckdb-sql ;;
        *)            echo "$1" ;;
    esac
}

# --- Figure 1: cross-system latency ---------------------------------
if [[ $SKIP_CROSS -eq 0 ]]; then
    before=$(ls -1d "$SCRIPT_DIR"/results/*/ 2>/dev/null | sort | tail -1 || true)
    bash "$SCRIPT_DIR/run_server.sh" --systems "$SYSTEMS" --ics "$ICS" \
        --iters "$ITERS" --warmup "$WARMUP" --backends lazy \
        "${PASSTHROUGH[@]+"${PASSTHROUGH[@]}"}"
    OUT=$(ls -1d "$SCRIPT_DIR"/results/*/ | sort | tail -1)
    OUT="${OUT%/}"
    if [[ "$OUT/" == "$before" ]]; then
        echo "FATAL: run_server.sh produced no new results directory" >&2
        exit 1
    fi
else
    # run_server.sh builds the binaries and the dataset; do it here.
    cargo build --release --bin frogql --bin ldbc_bench --bin bench_setup
    [[ -f "$GDB" ]] || ./target/release/bench_setup
    OUT="$SCRIPT_DIR/results/$(date +%Y%m%d_%H%M%S)-typecheck"
    mkdir -p "$OUT"
fi
echo "results: $OUT"

# --- Figure 2: type-checker cost per IC -----------------------------
echo ""
echo "=== Type checker vs execution (froGQL, lazy) ==="
./target/release/ldbc_bench "$GDB" --backend lazy --ic "$ICS" \
    --iters "$ITERS" --warmup "$WARMUP" \
    --typecheck-csv "$OUT/typecheck.csv" --typecheck-iters "$TC_ITERS" \
    > "$OUT/typecheck-exec.csv" 2> "$OUT/typecheck.log"
grep -E "REJECTED|IC[0-9]+: [0-9]+ rows|done" "$OUT/typecheck.log" || true

# --- Plots -----------------------------------------------------------
echo ""
echo "=== Plots ==="
if [[ $SKIP_CROSS -eq 0 ]]; then
    plot_systems=""
    for s in ${SYSTEMS//,/ }; do
        plot_systems+="${plot_systems:+,}$(backend_of "$s")"
    done
    # froGQL's bar stacks its type-checking time (figure 2's data) under
    # its evaluation time; the other systems' bars are single blocks.
    python "$SCRIPT_DIR/plot_results.py" "$OUT/cross_system.csv" --paper \
        --systems "$plot_systems" --typecheck "$OUT/typecheck.csv" \
        --out "$OUT/latency-paper"
fi
python "$SCRIPT_DIR/plot_typecheck.py" "$OUT/typecheck.csv" --latex \
    --out "$OUT/typecheck" > "$OUT/typecheck-table.tex"

echo ""
echo "done: $OUT"
