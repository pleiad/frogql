#!/usr/bin/env bash
# The rewrites table of the TOPLAS article (tab:impl-rewrites): three
# queries the type checker proves empty, or proves have an empty
# subquery, each timed with the checker on and off.
#
#   (1) a WHERE condition that cannot be Boolean -> the match is skipped
#   (2) EXISTS over a body the schema rules out  -> folded to false
#   (3) NOT EXISTS over the same body            -> folded to true
#   (4) OPTIONAL MATCH over a body that cannot match -> not evaluated;
#       its new variables are bound to null
#   (c) NOT EXISTS over a body that can match    -> control: no rewrite,
#       so both modes should take the same time
#
# Each run opens the database in the froGQL REPL, once checked and once
# with --no-typecheck, and reads the time the REPL reports per query
# (evaluation only; compilation is not in it). A warm-up query runs
# first in every process and is not recorded. The script also compares
# the answers of the two modes: a rewrite must not change one.
#
# Usage:
#   bench/cross-system/rewrites_bench.sh [--runs N] [--gdb PATH] [--out DIR]
#
#   --runs N    processes per mode (default 10)
#   --gdb PATH  database (default bench/data/ldbc-sf0.1.gdb)
#   --out DIR   where to write (default: a new results/<ts>-rewrites/);
#               pass an existing results dir to keep it with that run
#
# Output in DIR:
#   rewrites.csv        one line per (mode, run, query): ms, rows, answer
#   rewrites-table.tex  the table's four body rows, medians, ready to paste

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

RUNS=10
GDB="bench/data/ldbc-sf0.1.gdb"
OUT=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --runs) RUNS="$2"; shift 2 ;;
        --gdb)  GDB="$2"; shift 2 ;;
        --out)  OUT="$2"; shift 2 ;;
        -h|--help)
            awk 'NR==1{next} /^#/{sub(/^# ?/,""); print; next} {exit}' "$0"
            exit 0 ;;
        *) echo "unknown flag: $1" >&2; exit 2 ;;
    esac
done

cd "$REPO_ROOT"
BIN=./target/release/frogql
# Always build: a stale binary would time an older engine (a no-op when fresh).
cargo build --release --bin frogql
[[ -f "$GDB" ]] || { echo "FATAL: no database at $GDB (run bench_setup)" >&2; exit 1; }
OUT="${OUT:-$SCRIPT_DIR/results/$(date +%Y%m%d_%H%M%S)-rewrites}"
OUT="${OUT%/}"
mkdir -p "$OUT"
PY=$(command -v python3 || command -v python)

QUERIES="$OUT/rewrites-queries.gql"
cat > "$QUERIES" <<'EOF'
.pager off
MATCH (p:Person) RETURN COUNT(*)
MATCH (p:Person)~[:knows]~(f:Person)<-[:hasCreator]-(m:Comment) WHERE m.length > 'a' RETURN COUNT(*)
MATCH (p:Person)~[:knows]~(f:Person) WHERE EXISTS { MATCH (f)-[:workAt]->(t:Tag) } RETURN COUNT(*)
MATCH (p:Person)~[:knows]~(f:Person) WHERE NOT EXISTS { MATCH (f)-[:workAt]->(t:Tag) } RETURN COUNT(*)
MATCH (p:Person)~[:knows]~(f:Person) OPTIONAL MATCH (f)-[:workAt]->(t:Tag) RETURN COUNT(t)
MATCH (p:Person)~[:knows]~(f:Person) WHERE NOT EXISTS { MATCH (f)-[:workAt]->(t:Company) } RETURN COUNT(*)
.quit
EOF

RAW="$OUT/rewrites-raw.txt"
: > "$RAW"
for mode in checked unchecked; do
    flag=""
    [[ $mode == unchecked ]] && flag="--no-typecheck"
    for i in $(seq 1 "$RUNS"); do
        echo "=== $mode $i" >> "$RAW"
        # shellcheck disable=SC2086
        "$BIN" "$GDB" $flag < "$QUERIES" 2>&1 | sed 's/\x1b\[[0-9;]*m//g' >> "$RAW"
        printf '.'
    done
done
echo ""

"$PY" -I - "$RAW" "$OUT" <<'EOF'
import re, statistics as st, sys
from pathlib import Path

raw, out = Path(sys.argv[1]), Path(sys.argv[2])
NAMES = ["warmup", "q1", "q2", "q3", "q4", "control"]
# The REPL appends a note when the checker proved the match empty and the
# runtime skipped it; the query still runs (a COUNT(*) answers 0).
RESULT = re.compile(r"^(\d+) rows \(([\d.]+)s(; typechecker: match guaranteed empty, not evaluated)?\)")

# Split the log into (mode, run) blocks, and each block into results:
# a result is the data lines since the last result, then its "N rows (...)".
records = []
for block in raw.read_text().split("=== ")[1:]:
    head, *lines = block.splitlines()
    mode, run = head.split()
    after_pager = False
    data, k = [], 0
    for line in lines:
        if line.startswith("pager: off"):
            after_pager = True
            continue
        if not after_pager:
            continue
        m = RESULT.match(line)
        if m:
            answer = "|".join(d.strip() for d in data
                              if d.strip() and not set(d.strip()) <= {"-"}
                              and d.strip() not in ("COUNT(*)", "COUNT(t)"))
            ms = "skip" if m.group(3) else f"{float(m.group(2)) * 1000:.0f}"
            if k < len(NAMES):
                records.append((mode, run, NAMES[k], ms, m.group(1), answer))
            k += 1
            data = []
        elif not line.startswith("warning:"):
            data.append(line)
    if k != len(NAMES):
        sys.exit(f"FATAL: {mode} run {run} produced {k} results, expected {len(NAMES)}; see {raw}")

with open(out / "rewrites.csv", "w") as f:
    f.write("mode;run;query;ms;rows;answer\n")
    for r in records:
        f.write(";".join(r) + "\n")

def med(mode, q):
    v = [r[3] for r in records if r[0] == mode and r[2] == q]
    return "skip" if all(x == "skip" for x in v) else st.median(float(x) for x in v if x != "skip")

def answers(mode, q):
    return sorted({(r[4], r[5]) for r in records if r[0] == mode and r[2] == q})

def tex(v):
    if v == "skip":
        return "skipped"
    if v >= 1000:
        return f"{v:,.0f}".replace(",", "{,}") + r"\,ms"
    return (f"{v:.0f}" if v >= 10 else f"{v:.1f}") + r"\,ms"

print(f"{'query':8} {'checked':>10} {'unchecked':>10}   answers (rows|value) checked / unchecked")
bad = []
for q in NAMES[1:]:
    c, u = med("checked", q), med("unchecked", q)
    ac, au = answers("checked", q), answers("unchecked", q)
    flag = "" if ac == au else "   <-- ANSWERS DIFFER"
    if flag:
        bad.append(q)
    fmt = lambda v: v if v == "skip" else f"{v:.1f}"
    print(f"{q:8} {fmt(c):>10} {fmt(u):>10}   {ac} / {au}{flag}")

rows = {"q1": r"(1) & empty clause sequence $\Rightarrow$ empty table & \cref{theorem:clauses-emptiness}",
        "q2": r"(2) & $\pexists{Q}$, $Q$ empty $\Rightarrow$ \textsf{false} & \cref{theorem:query-emptiness}",
        "q3": r"(3) & $\pnotexists{Q}$, $Q$ empty $\Rightarrow$ \textsf{true} & \cref{theorem:query-emptiness}",
        "q4": r"(4) & $\qoptional{Q}$, $Q$ empty $\Rightarrow$ nulls & \cref{theorem:query-emptiness}"}
with open(out / "rewrites-table.tex", "w") as f:
    for q, lead in rows.items():
        f.write(f"    {lead} & {tex(med('checked', q))} & {tex(med('unchecked', q))} \\\\\n")
print(f"\nwrote {out}/rewrites.csv and {out}/rewrites-table.tex")
if bad:
    print(f"WARNING: the checker changed the answer of {', '.join(bad)}", file=sys.stderr)
EOF
