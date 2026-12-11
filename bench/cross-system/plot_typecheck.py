#!/usr/bin/env python3
"""Plot type-checker cost against execution time, per LDBC IC.

Reads the CSV `ldbc_bench --typecheck-csv` writes (schema
`query;row;params;unchecked_ns;checked_ns;verdict;warnings;exec_ns;check_ns`).
Per parameter row, the checker's cost is `check_ns`, the checker timed
alone; a CSV from before that column falls back to
`checked_ns - unchecked_ns`. Per IC the figure shows the median over rows of that
cost next to the median execution time, on a log axis.

ICs whose query uses a construct of the query layer (OPTIONAL MATCH,
EXISTS / NOT EXISTS, records) get a dagger in their tick label; the set
is read from the query text in bench/ldbc-queries/, so it follows the
catalog.

Usage:
    python plot_typecheck.py <typecheck.csv> [--out <prefix>] [--latex]

Writes <prefix>.png, .svg and .pdf (default prefix: next to the CSV,
`typecheck`). `--latex` also prints a tabular with the per-IC numbers.

Requires matplotlib + pandas:
    pip install matplotlib pandas
"""

from __future__ import annotations

import argparse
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
QUERIES = HERE.parent / "ldbc-queries"
EXTENSION_RE = re.compile(r"OPTIONAL\s+MATCH|EXISTS\s*\{|RECORD\s*\{", re.IGNORECASE)


def extension_ics() -> set[str]:
    """ICs whose query text uses OPTIONAL MATCH, (NOT) EXISTS or RECORD."""
    out: set[str] = set()
    for toml in QUERIES.glob("ic*.toml"):
        text = toml.read_text()
        m = re.search(r'query\s*=\s*"""(.*?)"""', text, re.DOTALL)
        if m and EXTENSION_RE.search(m.group(1)):
            out.add("IC" + toml.stem[2:])
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("csv", type=Path)
    ap.add_argument("--out", type=Path, default=None)
    ap.add_argument("--latex", action="store_true")
    args = ap.parse_args()

    df = pd.read_csv(args.csv, sep=";")
    rejected = df[df["verdict"] != "ok"]
    if not rejected.empty:
        sys.stderr.write("warning: rows the checker did not pass as ok:\n"
                         + rejected[["query", "row", "verdict"]].to_string() + "\n")
    df["checker_ms"] = checker_ns(df) / 1e6
    df["exec_ms"] = df["exec_ns"] / 1e6
    df["overhead_pct"] = 100 * df["checker_ms"] / df["exec_ms"]
    per_ic = (df.groupby("query")[["checker_ms", "exec_ms", "overhead_pct"]].median())
    per_ic = per_ic.reindex(sorted(per_ic.index, key=lambda q: int(q[2:])))
    ext = extension_ics()

    plt.rcParams.update({"font.size": 8, "pdf.fonttype": 42, "ps.fonttype": 42})
    fig, ax = plt.subplots(figsize=(5.5, 2.4))
    ics = list(per_ic.index)
    w = 0.38
    xs = range(len(ics))
    ax.bar([x - w / 2 for x in xs], per_ic["exec_ms"], width=w,
           label="query execution", color="#2c8a3e", edgecolor="black", linewidth=0.4)
    # Same colours as froGQL's stacked bar in plot_results.py, so the two
    # figures read the same way side by side.
    ax.bar([x + w / 2 for x in xs], per_ic["checker_ms"], width=w,
           label="type checking", color="#b8e0c2", hatch="////",
           edgecolor="black", linewidth=0.4)
    ax.set_xticks(list(xs))
    ax.set_xticklabels([ic + ("$^\\dagger$" if ic in ext else "") for ic in ics])
    ax.set_yscale("log")
    ax.set_ylabel("median time (ms, log scale)")
    ax.grid(axis="y", alpha=0.3, linestyle="--")
    ax.set_axisbelow(True)
    ax.legend(frameon=True, ncol=2, loc="upper center",
              bbox_to_anchor=(0.5, -0.14), fontsize=7)
    fig.tight_layout()

    prefix = args.out or (args.csv.parent / "typecheck")
    for ext_ in (".png", ".svg", ".pdf"):
        fig.savefig(prefix.with_suffix(ext_), dpi=150, bbox_inches="tight")
    sys.stderr.write(f"wrote {prefix}.{{png,svg,pdf}}\n")

    sys.stderr.write("\nmedian per IC (checker = check_ns, the checker timed alone; checked - unchecked compile on older CSVs):\n")
    sys.stderr.write(per_ic.assign(
        checker_us=per_ic["checker_ms"] * 1e3).round(3).to_string() + "\n")
    sys.stderr.write(f"\nextension ICs (dagger): {sorted(ext, key=lambda q: int(q[2:]))}\n")

    if args.latex:
        print(r"\begin{tabular}{lrrr}")
        print(r"\toprule")
        print(r"Query & Type checking ($\mu$s) & Execution (ms) & Overhead (\%) \\")
        print(r"\midrule")
        for ic, r in per_ic.iterrows():
            mark = r"$^\dagger$" if ic in ext else ""
            print(f"{ic}{mark} & {r['checker_ms'] * 1e3:.0f} & {r['exec_ms']:.2f} "
                  f"& {r['overhead_pct']:.2f} \\\\")
        print(r"\bottomrule")
        print(r"\end{tabular}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
