#!/usr/bin/env bash
# The two figures of the TOPLAS article, in one unattended command:
#
#   1. cross-system latency on every IC froGQL implements, froGQL on
#      its default (lazy) backend against Neo4j, Kuzu, MillenniumDB and
#      Grafeo — run_server.sh does the work (dataset, engine setup,
#      memory cap, row-equivalence oracle);
#   2. the type checker's cost per IC beside the execution time, on
#      froGQL alone (ldbc_bench --typecheck-csv);
#   3. the rewrites table: three queries the checker proves empty (or
#      with an empty subquery), timed with the checker on and off
#      (rewrites_bench.sh);
#   4. both plots as PNG/SVG/PDF, plus a LaTeX table of (2).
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
#                     frogql-py,gqlite,neo4j,kuzu,millenniumdb,grafeo).
#                     froGQL runs twice: through its Python package
#                     (frogql-py, the interface every other engine is
#                     timed through, and the bar in the figure) and
#                     through its Rust API (gqlite, kept in the CSV for
#                     reference)
#   --ics 1,2,...     ICs (default: every implemented one, 1-9 and 11-14)
#   --iters N         measured iterations per parameter row (default 10)
#   --warmup N        warmup iterations per parameter row (default 2)
#   --tc-iters N      compiles each way per row for figure 2 (default 500)
#   --skip-cross      only figure 2 (no external engines needed)
#   --plots-only DIR  redraw the plots of an earlier run's results dir
#                     (no benchmark; needs matplotlib + pandas only)
#   --install-deps    also install matplotlib + pandas if missing; passed
#                     through to run_server.sh, which installs the engines'
#   anything else     passed through to run_server.sh
#
# Output: bench/cross-system/results/<timestamp>/ with
#   cross_system.csv, comparison.txt, memory.csv   (figure 1 data)
#   latency-paper.{png,svg,pdf}                    (figure 1)
#   typecheck.csv, typecheck.log                   (figure 2 data)
#   typecheck.{png,svg,pdf}, typecheck-table.tex   (figure 2)
#   rewrites.csv, rewrites-table.tex               (rewrites table)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

SYSTEMS="frogql-py,gqlite,neo4j,kuzu,millenniumdb,grafeo"
ICS="1,2,3,4,5,6,7,8,9,11,12,13,14"
ITERS=10
WARMUP=2
TC_ITERS=500
SKIP_CROSS=0
PLOTS_ONLY=""
INSTALL_DEPS=0
PASSTHROUGH=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        --systems)    SYSTEMS="$2"; shift 2 ;;
        --ics|--ic)   ICS="$2"; shift 2 ;;
        --iters)      ITERS="$2"; shift 2 ;;
        --warmup)     WARMUP="$2"; shift 2 ;;
        --tc-iters)   TC_ITERS="$2"; shift 2 ;;
        --skip-cross) SKIP_CROSS=1; shift ;;
        --plots-only) PLOTS_ONLY="$2"; shift 2 ;;
        --install-deps) INSTALL_DEPS=1; PASSTHROUGH+=("$1"); shift ;;
        -h|--help)
            awk 'NR==1{next} /^#/{sub(/^# ?/,""); print; next} {exit}' "$0"
            exit 0 ;;
        *) PASSTHROUGH+=("$1"); shift ;;
    esac
done

cd "$REPO_ROOT"
GDB="bench/data/ldbc-sf0.1.gdb"

# The plots run last, after hours of benchmark. Check their deps first,
# so a missing one fails now and not at the end.
PY=$(command -v python || command -v python3)
if ! "$PY" -c "import matplotlib, pandas" 2>/dev/null; then
    if [[ $INSTALL_DEPS -eq 1 ]]; then
        "$PY" -m pip install matplotlib pandas
    else
        echo "FATAL: the plots need matplotlib + pandas in $PY. Run:" >&2
        echo "  $PY -m pip install matplotlib pandas" >&2
        echo "or pass --install-deps." >&2
        exit 1
    fi
fi

# CSV `backend` name each runner writes, for the plot's --systems.
backend_of() {
    case "$1" in
        gqlite)       echo lazy ;;
        frogql-py)    echo frogql-python ;;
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
if [[ -n "$PLOTS_ONLY" ]]; then
    OUT="${PLOTS_ONLY%/}"
    [[ -f "$OUT/typecheck.csv" ]] || { echo "FATAL: no $OUT/typecheck.csv" >&2; exit 1; }
    [[ -f "$OUT/cross_system.csv" ]] || SKIP_CROSS=1
elif [[ $SKIP_CROSS -eq 0 ]]; then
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
if [[ -z "$PLOTS_ONLY" ]]; then
    echo ""
    echo "=== Type checker vs execution (froGQL, lazy) ==="
    ./target/release/ldbc_bench "$GDB" --backend lazy --ic "$ICS" \
        --iters "$ITERS" --warmup "$WARMUP" \
        --typecheck-csv "$OUT/typecheck.csv" --typecheck-iters "$TC_ITERS" \
        > "$OUT/typecheck-exec.csv" 2> "$OUT/typecheck.log"
    grep -E "REJECTED|IC[0-9]+: [0-9]+ rows|done" "$OUT/typecheck.log" || true

    # --- Table: rewrites licensed by emptiness ----------------------
    echo ""
    echo "=== Rewrites (EXISTS / NOT EXISTS folds, skipped match) ==="
    bash "$SCRIPT_DIR/rewrites_bench.sh" --gdb "$GDB" --out "$OUT"
fi

# --- Plots -----------------------------------------------------------
echo ""
echo "=== Plots ==="
if [[ $SKIP_CROSS -eq 0 ]]; then
    plot_systems=""
    for s in ${SYSTEMS//,/ }; do
        # One froGQL bar: the Python one when it ran, the Rust one otherwise.
        if [[ $s == gqlite && ",$SYSTEMS," == *",frogql-py,"* ]]; then
            continue
        fi
        plot_systems+="${plot_systems:+,}$(backend_of "$s")"
    done
    # froGQL's bar shows its type-checking time (figure 2's data) as its
    # bottom block; the other systems' bars are single blocks.
    "$PY" "$SCRIPT_DIR/plot_results.py" "$OUT/cross_system.csv" --paper \
        --systems "$plot_systems" --typecheck "$OUT/typecheck.csv" \
        --out "$OUT/latency-paper"
fi
"$PY" "$SCRIPT_DIR/plot_typecheck.py" "$OUT/typecheck.csv" --latex \
    --out "$OUT/typecheck" > "$OUT/typecheck-table.tex"

echo ""
echo "done: $OUT"
