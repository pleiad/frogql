#!/usr/bin/env python3
"""Run a chosen IC against froGQL through its Python package (`frogql`,
the PyO3 bindings in python/), for every substitution-param row,
emitting per-iter CSV in the cross-system schema.

Why this runner exists next to gqlite/run.sh: that one times froGQL
through its Rust API (`ldbc_bench`), evaluation only, while every other
engine is timed through its Python driver, which pays a call across the
FFI boundary and the conversion of each row into Python objects. Timing
froGQL the same way puts every engine on one interface. What one
`Connection.execute` call covers is what a Python user waits for:
parse, elaborate, type check, optimize, evaluate, and build the list of
dicts.

Output schema (matches src/bin/ldbc_bench.rs):
    query;backend;params;row;iter;result_count;elapsed_ns

`backend` is fixed to `frogql-python`.

The query is the canonical GQL in bench/ldbc-queries/ic<n>.toml, with
the parameters substituted into the text exactly as ldbc_bench does
(`int` raw, `string` single-quoted), so both froGQL runners run the
same statement.

Prereq: the `frogql` module of THIS checkout is installed in the active
venv (`cd python && maturin develop --release`); a wheel from PyPI
would time another engine. bench/data/ldbc-sf0.1.gdb exists
(bench_setup).

Usage:
    python run.py <out_csv> [--ic <n>] [--iters N] [--warmup N]
"""

from __future__ import annotations

import argparse
import re
import sys
import time
from pathlib import Path

try:
    import frogql
except ImportError:
    sys.stderr.write(
        "frogql not installed. From the repository root:\n"
        "  pip install maturin && (cd python && maturin develop --release)\n"
    )
    sys.exit(1)


HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent.parent.parent

sys.path.insert(0, str(HERE.parent / "_lib"))
from row_hash import canonicalize_and_hash, append_rows_jsonl  # noqa: E402
from frogql_debug import encode_rows_for_hash  # noqa: E402

PARAMS_DIR = (
    REPO_ROOT
    / "bench/data/substitution_parameters-sf0.1/substitution_parameters-sf0.1"
)
GDB = REPO_ROOT / "bench/data/ldbc-sf0.1.gdb"
LDBC_QUERIES_DIR = REPO_ROOT / "bench/ldbc-queries"
BACKEND_LABEL = "frogql-python"
PLACEHOLDER = re.compile(r"\{([A-Za-z_][A-Za-z0-9_]*)\}")


def load_toml(path: Path) -> dict:
    import tomllib
    with path.open("rb") as f:
        return tomllib.load(f)


def load_params(path: Path) -> tuple[list[str], list[list[str]]]:
    with path.open(encoding="utf-8") as f:
        lines = [ln.rstrip("\n\r") for ln in f if ln.strip()]
    if len(lines) < 2:
        raise RuntimeError(f"params file too short: {path}")
    return lines[0].split("|"), [ln.split("|") for ln in lines[1:]]


def substitute(template: str, header: list[str], row: list[str], types: list[str]) -> str:
    """Mirror of `substitute` in src/bin/ldbc_bench.rs: the param file's
    header names the placeholders, `param_types` (default `int`) says
    whether a value goes in raw or single-quoted."""
    out = template
    for i, (h, v) in enumerate(zip(header, row)):
        ty = types[i] if i < len(types) else "int"
        if ty == "int":
            formatted = v
        elif ty == "string":
            if "'" in v:
                raise ValueError(f"param {h!r} holds a single quote: {v!r}")
            formatted = f"'{v}'"
        else:
            raise ValueError(f"unknown param type {ty!r} for {h!r}")
        out = out.replace("{" + h + "}", formatted)
    stray = PLACEHOLDER.search(out)
    if stray:
        raise ValueError(f"unsubstituted placeholder {stray.group(0)} (header: {header})")
    return out


def shape_of_value(v) -> str:
    """Mirror of `shape_of_value` in src/bin/ldbc_bench.rs."""
    if v is None:
        return "n"
    if isinstance(v, bool):
        return "b"
    if isinstance(v, int):
        return "i"
    if isinstance(v, float):
        return "f"
    if isinstance(v, str):
        return "s"
    if isinstance(v, list):
        return "l"
    return "r"


def shape_of_rows(rows: list[dict], columns: list[str]) -> str:
    if not rows:
        return "empty"
    cols: list[set[str]] = [set() for _ in columns]
    for r in rows:
        for i, c in enumerate(columns):
            cols[i].add(shape_of_value(r.get(c)))
    return ",".join("/".join(sorted(s)) for s in cols)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("out_csv", type=Path)
    ap.add_argument("--ic", type=int, default=2)
    ap.add_argument("--iters", type=int, default=10)
    ap.add_argument("--warmup", type=int, default=2)
    args = ap.parse_args()

    if args.iters < 1:
        sys.stderr.write("--iters must be >= 1\n")
        return 1

    ic = args.ic
    toml_path = LDBC_QUERIES_DIR / f"ic{ic}.toml"
    if not toml_path.is_file():
        sys.stderr.write(f"  toml missing: {toml_path}\n")
        return 1
    toml = load_toml(toml_path)
    if toml.get("status") != "implemented":
        sys.stderr.write(f"  ic{ic}.toml status is {toml.get('status')!r}. Skipping.\n")
        return 0
    params_file = PARAMS_DIR / toml["params_file"]
    if not params_file.is_file():
        sys.stderr.write(f"  params file missing: {params_file} (run bench_setup)\n")
        return 1
    if not GDB.is_file():
        sys.stderr.write(f"  missing {GDB} (run bench_setup)\n")
        return 1

    template = toml["query"]
    types = toml.get("param_types", [])
    header, params_rows = load_params(params_file)
    sys.stderr.write(
        f"  frogql-python ic{ic}: {len(params_rows)} param rows x {args.iters} iters "
        f"(+ {args.warmup} warmup), module {frogql.__file__}\n"
    )

    try:
        import psutil
        _proc = psutil.Process()
        _rss_baseline_mib = _proc.memory_info().rss / (1024 * 1024)
        sys.stderr.write(f"RSS baseline: {_rss_baseline_mib:.1f} MiB\n")
    except ImportError:
        _proc = None
        _rss_baseline_mib = 0.0
        sys.stderr.write("RSS baseline: psutil not installed (skipping)\n")

    # `open` also warms the LTJ index, once, as a Python user's open does.
    conn = frogql.open(str(GDB))
    peak_rss_mib = _rss_baseline_mib
    if _proc is not None:
        cur = _proc.memory_info().rss / (1024 * 1024)
        sys.stderr.write(f"  RSS after open: {cur:.1f} MiB (+{cur - _rss_baseline_mib:.1f} MiB)\n")

    rows_jsonl = args.out_csv.with_suffix(".rows.jsonl")
    if rows_jsonl.exists():
        rows_jsonl.unlink()

    query_label = f"IC{ic}"
    with args.out_csv.open("w", encoding="utf-8", newline="") as out:
        out.write("query;backend;params;row;iter;result_count;elapsed_ns\n")
        for row_idx, raw_row in enumerate(params_rows):
            query = substitute(template, header, raw_row, types)
            joined = "|".join(raw_row)

            for _ in range(args.warmup):
                conn.execute(query)

            iter0_rows: list[dict] = []
            elapsed_ns = 0
            for n in range(args.iters):
                t = time.perf_counter_ns()
                rows = conn.execute(query)
                elapsed_ns = time.perf_counter_ns() - t
                out.write(
                    f"{query_label};{BACKEND_LABEL};{joined};{row_idx};{n};"
                    f"{len(rows)};{elapsed_ns}\n"
                )
                if n == 0:
                    iter0_rows = rows

            if _proc is not None:
                cur = _proc.memory_info().rss / (1024 * 1024)
                peak_rss_mib = max(peak_rss_mib, cur)

            # Rows are dicts keyed by RETURN alias, in RETURN order. A
            # list or record cell is printed in froGQL's Rust Debug form,
            # as ldbc_bench and the Neo4j runner print it, so equal
            # answers hash equal across the three.
            columns = list(iter0_rows[0].keys()) if iter0_rows else []
            positional = [[r.get(c) for c in columns] for r in iter0_rows]
            rows_blob, row_hash = canonicalize_and_hash(encode_rows_for_hash(positional))
            count = len(iter0_rows)
            sys.stderr.write(
                f"  ROW row={row_idx} count={count} "
                f"shape={shape_of_rows(iter0_rows, columns)} hash={row_hash}\n"
            )
            append_rows_jsonl(rows_jsonl, ic, joined, row_idx, count, rows_blob, row_hash)
            sys.stderr.write(f"  row {row_idx}: rc={count} last_iter_ms={elapsed_ns / 1e6:.2f}\n")

    if _proc is not None:
        sys.stderr.write(
            f"Peak RSS during query loop: {peak_rss_mib:.1f} MiB "
            f"(+{peak_rss_mib - _rss_baseline_mib:.1f} MiB over baseline)\n"
        )
    sys.stderr.write(f"  done -> {args.out_csv}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
