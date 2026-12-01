# froGQL through its Python package

`run.py` times froGQL through `frogql`, the PyO3 bindings in
`python/`, the same interface every other engine in this harness is
timed through (their Python drivers). `gqlite/run.sh` times froGQL
through its Rust API instead, and only the evaluation: no parse, no type
check, no FFI, no Python objects. On an IC that answers in about a
millisecond those are a large share of what the other engines pay, so
the Rust number flatters froGQL. The TOPLAS figure plots this runner.

What one timed `Connection.execute` call covers: parse, elaborate, type
check (with the rewrites it licenses), optimize, evaluate, and build the
list of dicts. `frogql.open` runs once per IC, outside the timing, as
every other runner opens its database once.

## Setup

The module must be this checkout's build:

```bash
source bench/cross-system/.venv/bin/activate
pip install maturin
(cd python && maturin develop --release)
```

`run_server.sh` does this itself whenever `frogql-py` is among the
systems, on every run, so a stale build cannot be timed.

## Divergences

None in the query: the runner runs the canonical GQL of
`bench/ldbc-queries/ic<n>.toml`, with the parameters substituted into
the text exactly as `ldbc_bench` does. The row hash prints list and
record cells in froGQL's Rust Debug form (`_lib/frogql_debug.py`), like
`ldbc_bench` and the Neo4j and Kuzu runners, so its hashes are
comparable with theirs.
