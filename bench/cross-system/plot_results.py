#!/usr/bin/env python3
"""Plot cross-system bench results into grouped bar charts.

Reads a `cross_system.csv` (the unified per-iter file `run_all.sh`
writes, schema `query;backend;params;row;iter;result_count;elapsed_ns`)
and renders median per-IC latency, grouped by system. Writes both PNG
(for quick viewing) and SVG (crisp for the website / paper).

Usage:
    python plot_results.py [results/<timestamp>/cross_system.csv] \
                           [--out bench/cross-system/results/latency] \
                           [--log]

With no CSV arg it picks the newest results/<timestamp>/cross_system.csv.
`--log` uses a log y-axis (useful when ICs span orders of magnitude).

Paper figure (log axis, no value labels, legend under the plot, PDF too):

    python plot_results.py results/<ts>/cross_system.csv --paper \
        --systems lazy,neo4j-cypher,kuzu-cypher,millenniumdb-gql,grafeo-gql

`--systems` takes the CSV's `backend` names, in legend order. A cell
with no measurement draws no bar. With `--paper`, a `*` over a bar
marks an IC where that system's answer disagrees with the majority of
the plotted systems on at least one parameter row, so its latency is
not for the same answer. The answer is the row-content hash the
runners print (`ROW ... hash=` in `<system>.ic<n>.stderr.log`, next to
the CSV) on ICs with scalar columns only, and the row count on ICs with
a list or record column, which engines print differently.

`--typecheck <csv>` (the file `ldbc_bench --typecheck-csv` writes) splits
froGQL's bar in two: its median type-checking time at the bottom, the
rest on top. Which rest depends on the runner. `ldbc_bench` (backend
`lazy`) times evaluation only, so the checking block is added under it.
The Python runner (backend `frogql-python`, the same interface every
other engine is timed through) times the whole call, checking included,
so the checking block is carved out of its bar and the bar's top is the
measured time. Plot one of the two: with both, the Rust one is labelled
`froGQL (Rust)`.

Requires matplotlib + pandas:
    pip install matplotlib pandas
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

try:
    import pandas as pd
    import matplotlib
    matplotlib.use("Agg")  # headless
    import matplotlib.pyplot as plt
except ImportError as e:
    sys.stderr.write(f"missing dep ({e}). Install:\n  pip install matplotlib pandas\n")
    sys.exit(1)


def checker_ns(df):
    """The checker's time per row: `check_ns`, which times the checker
    alone, when the CSV has it; otherwise (a CSV from before that column)
    the checked compile minus the unchecked one."""
    if "check_ns" in df.columns:
        return df["check_ns"]
    return (df["checked_ns"] - df["unchecked_ns"]).clip(lower=0)

HERE = Path(__file__).resolve().parent

# Friendly display names + a stable colour per system. Backend labels
# come from the CSV's `backend` column (set by each runner / ldbc_bench).
SYSTEM_LABEL = {
    "frogql-python": "froGQL",
    "lazy": "froGQL",
    "lazy-baseline": "froGQL",
    "lazy-no-fold": "froGQL (no-fold)",
    "lazy-no-unroll": "froGQL (no-unroll)",
    "lazy-no-pin": "froGQL (no-pin)",
    "lazy-no-bfs": "froGQL (no-bfs)",
    "disk": "froGQL (disk)",
    "memory": "froGQL (mem)",
    "graphqlite-cypher": "GraphQLite",
    "kuzu-cypher": "Kuzu",
    "grafeo-gql": "Grafeo",
    "neo4j-cypher": "Neo4j",
    "duckdb-sql": "DuckDB (in-situ)",
    "millenniumdb-gql": "MillenniumDB",
}
SYSTEM_COLOR = {
    "froGQL": "#2c8a3e",
    "froGQL (Rust)": "#1f5e2b",
    "froGQL (no-fold)": "#7fc08c",
    "froGQL (no-unroll)": "#a8d4b2",
    "froGQL (no-pin)": "#cfe8d5",
    "froGQL (no-bfs)": "#5fae72",
    "froGQL (disk)": "#1f5e2b",
    "froGQL (mem)": "#56a86a",
    "GraphQLite": "#3b6ea5",
    "Kuzu": "#c2792e",
    "Grafeo": "#9b59b6",
    "Neo4j": "#0a6e8a",
    "DuckDB (in-situ)": "#b5a642",
    "MillenniumDB": "#b03a48",
}


def latest_csv() -> Path:
    results = HERE / "results"
    cands = sorted(results.glob("*/cross_system.csv"))
    if not cands:
        sys.stderr.write(
            f"no results found under {results}/. Run run_all.sh first, or pass a CSV path.\n"
        )
        sys.exit(1)
    return cands[-1]


FROGQL = "froGQL"
CHECKER_COLOR = "#b8e0c2"
# Backends whose time already includes type checking (one Python call
# compiles and runs); for the others the checking block is added.
TIMES_INCLUDE_CHECKING = {"frogql-python"}
# Stem of the Python runner's stderr logs (`frogql-py.ic<n>.stderr.log`).
FROGQL_PY_STEM = "frogql-py"


def load_checker(path: Path) -> dict[str, float]:
    """Median type-checking time (ms) per IC: per parameter row, the
    checker's time (`checker_ns`), then the median over rows."""
    tc = pd.read_csv(path, sep=";")
    tc["checker_ms"] = checker_ns(tc) / 1e6
    return tc.groupby("query")["checker_ms"].median().to_dict()


def _stem_label(stem: str) -> str:
    """Display label for a stderr-log stem (`gqlite-lazy`, `neo4j`, ...)."""
    if stem == FROGQL_PY_STEM:
        return SYSTEM_LABEL["frogql-python"]
    if stem.startswith("gqlite"):
        return SYSTEM_LABEL["lazy"]
    for backend, label in SYSTEM_LABEL.items():
        if backend.split("-")[0] == stem:
            return label
    return stem


# A cell (after a row start or the \x1f cell separator) holding a list,
# record or path: Rust's Debug (`List(`, ...) from ldbc_bench, Python's
# repr (`[`, `{`) from the Python runner.
STRUCTURED_RE = re.compile(r"(?:^|[\x1f\n])(?:List\(|Record\(|Path\(|\[|\{)")


def load_answers(results_dir: Path) -> tuple[dict, set[str]]:
    """Per-row answer hashes from the runners' `ROW ... hash=` stderr
    lines, keyed `{(IC, row): {label: hash}}`, plus the ICs whose
    froGQL rows hold a list, record or path cell. Engines print those
    cells differently, so on such an IC equal answers can hash apart
    and only the row count is comparable."""
    from compare_results import collect_row_hashes
    answers: dict[tuple[str, int], dict[str, str]] = {}
    for stem, rows in collect_row_hashes(results_dir).items():
        for key, (_count, h) in rows.items():
            answers.setdefault(key, {})[_stem_label(stem)] = h
    structured: set[str] = set()
    froGQL_logs = [*results_dir.glob("gqlite*.ic*.rows.jsonl"),
                   *results_dir.glob(f"{FROGQL_PY_STEM}.ic*.rows.jsonl")]
    for f in froGQL_logs:
        ic = "IC" + f.name.split(".ic")[1].split(".")[0]
        for line in f.read_text(errors="replace").splitlines():
            try:
                blob = json.loads(line).get("rows", "")
            except ValueError:
                continue
            if STRUCTURED_RE.search(blob):
                structured.add(ic)
                break
    return answers, structured


def divergent_cells(df: "pd.DataFrame", answers: dict | None = None,
                    structured: set[str] = frozenset()) -> set[tuple[str, str]]:
    """(IC, system) pairs whose answer disagrees with the majority of
    the plotted systems on at least one parameter row. The answer is the
    row-content hash where every system on that row has one and the IC
    has only scalar columns, the row count otherwise (a same-count wrong
    answer, e.g. a constant, is caught only by the hash). Rows without a
    strict majority mark nobody: a tie names no reference answer."""
    counts = (df[df["iter"] == df.groupby(["query", "system", "row"])["iter"]
                 .transform("min")]
              .groupby(["query", "row", "system"])["result_count"].first())
    marked: set[tuple[str, str]] = set()
    for (ic, row), per_sys in counts.groupby(level=["query", "row"]):
        per_sys = per_sys.droplevel(["query", "row"])
        if len(per_sys) < 2:
            continue
        hashes = (answers or {}).get((ic, int(row)), {})
        if ic not in structured and all(s in hashes for s in per_sys.index):
            per_sys = pd.Series({s: hashes[s] for s in per_sys.index})
        top = per_sys.value_counts()
        if len(top) > 1 and top.iloc[0] == top.iloc[1]:
            continue
        majority = top.index[0]
        for sysname, ans in per_sys.items():
            if ans != majority:
                marked.add((ic, sysname))
    return marked


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("csv", nargs="?", type=Path, default=None)
    ap.add_argument("--out", type=Path, default=None,
                    help="output path prefix (writes <prefix>.png and .svg)")
    ap.add_argument("--log", action="store_true", help="log y-axis")
    ap.add_argument("--systems", default=None,
                    help="comma list of CSV backend names to plot, in legend "
                         "order (e.g. lazy,neo4j-cypher,kuzu-cypher)")
    ap.add_argument("--paper", action="store_true",
                    help="paper style: log axis, no value labels, no title, "
                         "legend below, * on divergent cells, also writes PDF")
    ap.add_argument("--typecheck", type=Path, default=None,
                    help="CSV from `ldbc_bench --typecheck-csv`: stack froGQL's "
                         "median type-checking time under its evaluation time")
    args = ap.parse_args()
    checker = load_checker(args.typecheck) if args.typecheck else None

    csv_path = args.csv or latest_csv()
    if not csv_path.is_file():
        sys.stderr.write(f"not found: {csv_path}\n")
        return 1
    out_prefix = args.out or (csv_path.parent / ("latency-paper" if args.paper else "latency"))

    df = pd.read_csv(csv_path, sep=";")
    if args.systems:
        wanted = [s.strip() for s in args.systems.split(",") if s.strip()]
        missing = [b for b in wanted if b not in set(df["backend"])]
        if missing:
            sys.stderr.write(f"warning: no rows for {missing} in {csv_path}\n")
        df = df[df["backend"].isin(wanted)]
        order = [SYSTEM_LABEL.get(b, b) for b in wanted]
    else:
        order = None
    df["ms"] = df["elapsed_ns"] / 1e6
    backends = set(df["backend"])
    if "frogql-python" in backends and backends & {"lazy", "lazy-baseline"}:
        # Two froGQL measurements in one figure: name the Rust one.
        SYSTEM_LABEL["lazy"] = SYSTEM_LABEL["lazy-baseline"] = "froGQL (Rust)"
        if order:
            order = [SYSTEM_LABEL.get(b, b) for b in wanted]
    df["system"] = df["backend"].map(lambda b: SYSTEM_LABEL.get(b, b))
    checking_included = bool(backends & TIMES_INCLUDE_CHECKING)

    # Median latency per (IC, system) across all param rows × iters.
    med = (df.groupby(["query", "system"])["ms"].median()
             .unstack("system"))
    # Order ICs numerically (IC2, IC5, ...) and systems by a stable order.
    med = med.reindex(sorted(med.index, key=lambda q: int(q.replace("IC", ""))))
    if order:
        systems = [s for s in order if s in med.columns]
    else:
        systems = [s for s in SYSTEM_COLOR if s in med.columns] + \
                  [s for s in med.columns if s not in SYSTEM_COLOR]
    if args.paper:
        answers, structured = load_answers(csv_path.parent)
        marked = divergent_cells(df, answers, structured)
    else:
        marked = set()

    ics = list(med.index)
    n_sys = len(systems)
    bar_w = 0.8 / max(n_sys, 1)

    if args.paper:
        plt.rcParams.update({"font.size": 8, "pdf.fonttype": 42, "ps.fonttype": 42})
        # The text width of a one-column paper (ACM acmsmall), so LaTeX
        # does not shrink the 8 pt labels; a wider canvas came out tiny.
        fig, ax = plt.subplots(figsize=(5.5, 2.8))
    else:
        fig, ax = plt.subplots(figsize=(max(7, 1.6 * len(ics) + 2), 4.8))
    edge = dict(edgecolor="black" if args.paper else None,
                linewidth=0.4 if args.paper else 0)
    for i, sysname in enumerate(systems):
        xs = [j + (i - (n_sys - 1) / 2) * bar_w for j in range(len(ics))]
        ys = [med.loc[ic, sysname] for ic in ics]
        if checker is not None and sysname == FROGQL:
            # One bar, two blocks: checking at the bottom, so on a log
            # axis the boundary reads off as the checking time and the
            # top as checking + evaluation.
            chk = [checker.get(ic, float("nan")) for ic in ics]
            if checking_included:
                # The measured call already holds the checking: carve it
                # out, so the bar's top stays the measured time.
                rest = [max(y - c, 0.0) for y, c in zip(ys, chk)]
                rest_label = f"{FROGQL} (rest of the call)"
            else:
                rest = ys
                rest_label = f"{FROGQL} (evaluation)"
            ax.bar(xs, chk, width=bar_w, label=f"{FROGQL} (type checking)",
                   color=CHECKER_COLOR, hatch="////", **edge)
            ax.bar(xs, rest, bottom=chk, width=bar_w, label=rest_label,
                   color=SYSTEM_COLOR[FROGQL], **edge)
            ys = [r + c for r, c in zip(rest, chk)]
        else:
            ax.bar(xs, ys, width=bar_w, label=sysname,
                   color=SYSTEM_COLOR.get(sysname, "#888"), **edge)
        for ic, x, y in zip(ics, xs, ys):
            if y != y:  # NaN: no measurement, no bar, no label
                continue
            if args.paper:
                if (ic, sysname) in marked:
                    ax.annotate("*", (x, y), ha="center", va="bottom", fontsize=9)
            else:
                ax.annotate(f"{y:.1f}", (x, y), ha="center", va="bottom",
                            fontsize=7, rotation=0)

    ax.set_xticks(range(len(ics)))
    ax.set_xticklabels(ics)
    log = args.log or args.paper
    ax.set_ylabel("median latency (ms" + (", log scale)" if log else ")"))
    if log:
        ax.set_yscale("log")
        if checker:
            # The checking block starts at the axis; below its smallest
            # value the block would not show at all.
            smallest = min((c for c in checker.values() if c > 0), default=None)
            if smallest is not None and smallest / 2 < ax.get_ylim()[0]:
                ax.set_ylim(bottom=smallest / 2)
    if args.paper:
        ax.legend(frameon=True, ncol=min(n_sys, 4), loc="upper center",
                  bbox_to_anchor=(0.5, -0.12), fontsize=7)
        ax.grid(axis="y", alpha=0.3, linestyle="--")
        ax.set_axisbelow(True)
    else:
        ax.set_title("LDBC SNB Interactive — cross-system median latency")
        ax.legend(frameon=False, ncol=min(n_sys, 4), fontsize=9)
        ax.spines[["top", "right"]].set_visible(False)
        ax.grid(axis="y", alpha=0.25)
    fig.tight_layout()

    png = out_prefix.with_suffix(".png")
    svg = out_prefix.with_suffix(".svg")
    fig.savefig(png, dpi=150, bbox_inches="tight")
    fig.savefig(svg, bbox_inches="tight")
    sys.stderr.write(f"wrote {png}\n      {svg}\n")
    if args.paper:
        pdf = out_prefix.with_suffix(".pdf")
        fig.savefig(pdf, bbox_inches="tight")
        sys.stderr.write(f"      {pdf}\n")
        if marked:
            sys.stderr.write("divergent answers (*): "
                             + ", ".join(f"{s}@{ic}" for ic, s in sorted(marked)) + "\n")
    # Also print the median table as text.
    sys.stderr.write("\nmedian ms per IC × system:\n")
    sys.stderr.write(med.round(2).to_string() + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
