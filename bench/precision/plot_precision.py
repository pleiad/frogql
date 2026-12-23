#!/usr/bin/env python3
"""Plot the precision sweep in the style of Grift's evaluation.

Reads the directory `precision_sweep --out <dir>` writes:

    sweep.csv    level;sample;blurred;query;row;check_ns;verdict;warnings;path_alts
    mutants.csv  level;sample;blurred;ic;class;expect;verdict;warnings;caught;check_ns;message

and draws two figures, each with the share of imprecise schema sites on
the x axis:

    precision_time    one boxplot per level over every query instance and
                      sampled schema, the checker's time on a log axis.
    precision_detect  the share of injected errors the checker catches
                      (rejects, proves empty, or warns about), one line per
                      error class, one point per sampled schema.

Usage:
    python plot_precision.py <dir> [--latex]

Writes <dir>/precision_time.{png,svg,pdf} and
<dir>/precision_detect.{png,svg,pdf}; `--latex` prints the per-level
numbers as a tabular.

Requires matplotlib + pandas:
    pip install matplotlib pandas
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

try:
    import numpy as np
    import pandas as pd
    import matplotlib
    matplotlib.use("Agg")  # headless
    import matplotlib.pyplot as plt
    from matplotlib.ticker import FuncFormatter
except ImportError as e:
    sys.stderr.write(f"missing dep ({e}). Install:\n  pip install matplotlib pandas\n")
    sys.exit(1)

CLASSES = [
    ("shape", "incompatible shapes"),
    ("types", "incompatible types"),
    ("attr", "nonexistent attributes"),
    ("usage", "incorrect attribute usage"),
    ("unbound", "unbound variables"),
]
COLORS = ["#1b6ca8", "#2c8a3e", "#c0392b", "#8e44ad", "#d68910"]


def save(fig, prefix: Path) -> None:
    for ext in (".png", ".svg", ".pdf"):
        fig.savefig(prefix.with_suffix(ext), dpi=150, bbox_inches="tight")
    sys.stderr.write(f"wrote {prefix}.{{png,svg,pdf}}\n")


def plot_time(sweep: pd.DataFrame, out: Path) -> pd.DataFrame:
    sweep = sweep.assign(check_ms=sweep["check_ns"] / 1e6)
    levels = sorted(sweep["level"].unique())
    fig, ax = plt.subplots(figsize=(5.5, 2.6))
    # Quartile box, median line, whiskers to the last check within 1.5
    # interquartile ranges (measured in ms, not in log ms), and every check
    # beyond them as a point.
    thin = dict(color="#333333", linewidth=0.8)
    ax.boxplot([sweep.loc[sweep["level"] == lv, "check_ms"].to_numpy() for lv in levels],
               positions=levels, widths=5, whis=1.5, manage_ticks=False, patch_artist=True,
               boxprops=dict(facecolor="#d9d9d9", edgecolor="#333333", linewidth=0.8),
               medianprops=dict(color="black", linewidth=1.6),
               whiskerprops=thin, capprops=thin,
               flierprops=dict(marker="o", markersize=2, markerfacecolor="none",
                               markeredgecolor="#555555", markeredgewidth=0.4))
    stats = sweep.groupby("level")["check_ms"].agg(
        median="median", p90=lambda s: s.quantile(0.9), max="max", n="size")
    ax.set_yscale("log")
    # Plain numbers, not powers of ten: "10^2" on a milliseconds axis
    # reads as a hundred seconds at a glance.
    ax.yaxis.set_major_formatter(FuncFormatter(lambda v, _: f"{v:g}"))
    ax.set_xticks(levels)
    ax.set_xlim(min(levels) - 5, max(levels) + 5)
    ax.set_xlabel("imprecise schema sites (%)")
    ax.set_ylabel("type checking (ms, log scale)")
    ax.grid(axis="y", alpha=0.3, linestyle="--")
    ax.set_axisbelow(True)
    fig.tight_layout()
    save(fig, out)
    return stats


def plot_detect(mutants: pd.DataFrame, out: Path) -> pd.DataFrame:
    per = (mutants.groupby(["level", "sample", "class"])["caught"].mean() * 100).reset_index()
    levels = sorted(mutants["level"].unique())
    rng = np.random.default_rng(1)
    fig, ax = plt.subplots(figsize=(5.5, 2.6))
    for (cls, label), color in zip(CLASSES, COLORS):
        d = per[per["class"] == cls]
        if d.empty:
            continue
        ax.scatter(d["level"] + rng.uniform(-1.2, 1.2, len(d)), d["caught"], s=6,
                   alpha=0.35, color=color, linewidths=0)
        m = d.groupby("level")["caught"].mean()
        # Shapes and unbound variables need no schema, so both sit at 100 %
        # on every level; dashing one keeps the other visible beneath it.
        dashed = cls == "shape"
        ax.plot(m.index, m.values, color=color, marker="s" if dashed else "o",
                markersize=4 if dashed else 3, linewidth=1.6 if dashed else 1.2,
                linestyle=(0, (4, 3)) if dashed else "-", zorder=3 if dashed else 2,
                label=label)
    ax.set_xticks(levels)
    ax.set_ylim(-3, 103)
    ax.set_xlabel("imprecise schema sites (%)")
    ax.set_ylabel("injected errors caught (%)")
    ax.grid(axis="y", alpha=0.3, linestyle="--")
    ax.set_axisbelow(True)
    ax.legend(frameon=True, fontsize=7, ncol=3, loc="upper center",
              bbox_to_anchor=(0.5, -0.27))
    fig.tight_layout()
    save(fig, out)
    return (mutants.groupby(["level", "class"])["caught"].mean() * 100).unstack("class")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("dir", type=Path)
    ap.add_argument("--latex", action="store_true")
    args = ap.parse_args()

    plt.rcParams.update({"font.size": 8, "pdf.fonttype": 42, "ps.fonttype": 42})
    sweep = pd.read_csv(args.dir / "sweep.csv", sep=";")
    stats = plot_time(sweep, args.dir / "precision_time")
    sys.stderr.write("\nchecker time per level (ms):\n" + stats.round(3).to_string() + "\n")

    verdicts = sweep.groupby(["level", "verdict"]).size().unstack(fill_value=0)
    sys.stderr.write("\nverdicts of the unmodified queries:\n" + verdicts.to_string() + "\n")

    detect = None
    mpath = args.dir / "mutants.csv"
    if mpath.exists():
        mutants = pd.read_csv(mpath, sep=";")
        if not mutants.empty:
            detect = plot_detect(mutants, args.dir / "precision_detect")
            sys.stderr.write("\ncaught per level and class (%):\n"
                             + detect.round(1).to_string() + "\n")
            how = mutants.assign(how=np.where(
                mutants["verdict"] != "ok", mutants["verdict"],
                np.where(mutants["warnings"] > 0, "warned", "missed")))
            sys.stderr.write("\nhow each mutant was caught, per level:\n"
                             + how.groupby(["level", "how"]).size()
                             .unstack(fill_value=0).to_string() + "\n")

    if args.latex:
        cols = [c for c, _ in CLASSES if detect is not None and c in detect.columns]
        print(r"\begin{tabular}{r" + "r" * 3 + "r" * len(cols) + "}")
        print(r"\toprule")
        head = ["Imprecise (\\%)", "Median (ms)", "p90 (ms)", "Max (ms)"]
        head += [dict(CLASSES)[c] for c in cols]
        print(" & ".join(head) + r" \\")
        print(r"\midrule")
        for level, r in stats.iterrows():
            cells = [str(level), f"{r['median']:.2f}", f"{r['p90']:.2f}", f"{r['max']:.2f}"]
            cells += [f"{detect.loc[level, c]:.0f}" for c in cols]
            print(" & ".join(cells) + r" \\")
        print(r"\bottomrule")
        print(r"\end{tabular}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
