#!/usr/bin/env bash
# The type checker under schemas of decreasing precision, and against
# injected errors (see src/bin/precision_sweep.rs and mutants.toml).
#
#   bench/precision/run.sh
#
# Runs one process per configuration (a blur level and a sampled schema),
# JOBS at a time, then merges their CSVs and draws the figures. Each
# process is single-threaded, so the processes do not compete for a core
# as long as JOBS stays at or below the number of physical cores.
#
# Environment (defaults in brackets):
#   DB       database                    [bench/data/ldbc-sf0.1.gdb]
#   OUT      results directory           [bench/precision/results/<timestamp>]
#   LEVELS   blur levels, in percent     [0 10 20 30 40 50 60 70 80 90 100]
#   SAMPLES  sampled schemas per level   [10]
#   ITERS    timings per check, at most  [21; a check stops repeating
#                                         after one second in total]
#   JOBS     processes at a time         [physical cores minus one]
#   MAX_GB   memory limit per process    [8]
#   VERIFY_UPTO  highest level whose verdicts are recomputed with full
#            paths and compared                              [20]
#   PYTHON   interpreter for the plots    [the cross-system venv if it
#                                         exists, else python3]
#
# Results, figures, a LaTeX table and run_info.txt (machine, commit) land
# in $OUT. The run measures froGQL against itself; say in the paper which
# machine it ran on.
set -euo pipefail
cd "$(dirname "$0")/../.."

DB=${DB:-bench/data/ldbc-sf0.1.gdb}
OUT=${OUT:-bench/precision/results/$(date +%Y%m%d-%H%M%S)}
LEVELS=${LEVELS:-"0 10 20 30 40 50 60 70 80 90 100"}
SAMPLES=${SAMPLES:-10}
ITERS=${ITERS:-21}
MAX_GB=${MAX_GB:-8}
VERIFY_UPTO=${VERIFY_UPTO:-20}
if [ -z "${PYTHON:-}" ]; then
  if [ -x bench/cross-system/.venv/bin/python ]; then PYTHON=bench/cross-system/.venv/bin/python
  else PYTHON=python3; fi
fi
if [ -z "${JOBS:-}" ]; then
  # Physical cores, not hardware threads: two checks sharing a core time
  # each other.
  if command -v lscpu >/dev/null; then
    cores=$(lscpu -p=Core,Socket | grep -v '^#' | sort -u | wc -l)
  else cores=$(sysctl -n hw.physicalcpu); fi
  JOBS=$(( cores > 1 ? cores - 1 : 1 ))
fi

if [ ! -f "$DB" ]; then
  echo "no database at $DB; build it with: cargo run --release --bin bench_setup" >&2
  exit 1
fi

cargo build --release --bin precision_sweep
mkdir -p "$OUT/parts"
{
  echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "host: $(uname -srm)"
  if [ -r /proc/cpuinfo ]; then
    echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  else
    echo "cpu: $(sysctl -n machdep.cpu.brand_string 2>/dev/null || echo unknown)"
  fi
  echo "commit: $(git rev-parse --short HEAD)$(git diff --quiet || echo '+dirty')"
  echo "db: $DB"
  echo "levels: $LEVELS; samples: $SAMPLES; iters: $ITERS; jobs: $JOBS"
} > "$OUT/run_info.txt"
cat "$OUT/run_info.txt"

# One line per configuration: level and sample. Levels 0 and 100 have one
# configuration; the tool skips the others itself, so listing them is free.
for level in $LEVELS; do
  for sample in $(seq 0 $((SAMPLES - 1))); do
    echo "$level $sample"
  done
done > "$OUT/configs.txt"

# The 80 % level is the slowest; starting the longest jobs first keeps the
# last minutes from running on one core.
sort -k1,1nr -k2,2n "$OUT/configs.txt" -o "$OUT/configs.txt"

run_one() {
  local level=$1 sample=$2 dir="$OUT/parts/$1-$2"
  mkdir -p "$dir"
  # ulimit -v bounds a regression that blows the path types up again.
  ( ulimit -v $((MAX_GB * 1024 * 1024)) 2>/dev/null || true
    ./target/release/precision_sweep "$DB" --out "$dir" --levels "$level" \
      --first-sample "$sample" --samples 1 --iters "$ITERS" --verify-upto "$VERIFY_UPTO" \
      > "$dir/log.txt" 2>&1 ) || echo "FAILED level $level sample $sample (see $dir/log.txt)"
  grep -h "^level" "$dir/log.txt" || true
}
export -f run_one
export OUT DB ITERS MAX_GB VERIFY_UPTO

xargs -P "$JOBS" -L 1 bash -c 'run_one "$@"' _ < "$OUT/configs.txt"

# Merge: one header, then every part's rows.
for f in sweep mutants; do
  first=$(ls "$OUT"/parts/*/$f.csv | head -1)
  { head -1 "$first"; for p in "$OUT"/parts/*/$f.csv; do tail -n +2 "$p"; done; } > "$OUT/$f.csv"
done
cp "$(ls "$OUT"/parts/*/sites.txt | head -1)" "$OUT/sites.txt"
cp "$(ls "$OUT"/parts/*/schema.txt | head -1)" "$OUT/schema.txt"
grep -h "DISAGREE\|FAILED" "$OUT"/parts/*/log.txt > "$OUT/problems.txt" || true

"$PYTHON" bench/precision/plot_precision.py "$OUT" --latex > "$OUT/table.tex"
if [ -s "$OUT/problems.txt" ]; then
  echo "PROBLEMS (see $OUT/problems.txt):"; cat "$OUT/problems.txt"
fi
echo "results in $OUT"
