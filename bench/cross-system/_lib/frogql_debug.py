"""froGQL `Value` Debug encoding for structured cells (lists, records).

ldbc_bench's row-hash blob embeds a list or record cell as Rust's `{:?}`
of froGQL's `Value` (`List([Str("a"), Int(1)])`, `Record({"k": ...})`).
A Python runner that hashes the same logical value has to print it the
same way, or equal answers hash apart. Scalar cells pass through: the
shared canonicalizer in row_hash.py already prints them identically.

Moved here from neo4j/run.py so every Python runner that wants the
froGQL form (Neo4j, froGQL's own Python runner) shares one encoder.
"""
from __future__ import annotations

_RUST_ESCAPE_SPECIAL = {
    "\\": "\\\\", '"': '\\"',
    "\n": "\\n", "\r": "\\r", "\t": "\\t", "\0": "\\0",
}

# Unicode general categories Rust's `char::escape_debug` treats as
# non-printable (escaped as `\u{hex}`): control, format, surrogate,
# private-use, unassigned, and the separator categories except the
# ASCII space itself. The practical LDBC case is U+00A0 NBSP inside
# message content (`\u{a0}` in gqlite's blob).
_RUST_NONPRINTABLE_CATS = {"Cc", "Cf", "Cs", "Co", "Cn", "Zl", "Zp", "Zs"}


def _escape_rust_str(s: str) -> str:
    """Match Rust's `{:?}` for str (escape_debug): backslash, double
    quote, the named control escapes, and `\\u{hex}` for
    non-printables. Printable Unicode passes through unchanged."""
    import unicodedata
    out = []
    for ch in s:
        if ch in _RUST_ESCAPE_SPECIAL:
            out.append(_RUST_ESCAPE_SPECIAL[ch])
        elif ch != " " and unicodedata.category(ch) in _RUST_NONPRINTABLE_CATS:
            out.append(f"\\u{{{ord(ch):x}}}")
        else:
            out.append(ch)
    return "".join(out)


def _encode_value(v) -> str:
    """Python value → froGQL `Value` Debug string (the form
    `format!(\"{:?}\")` produces in src/bin/ldbc_bench.rs for
    structured cells). Record keys are sorted because Value::Record
    is a BTreeMap."""
    if v is None:
        return "Null"
    if isinstance(v, bool):
        return "Bool(true)" if v else "Bool(false)"
    if isinstance(v, int):
        return f"Int({v})"
    if isinstance(v, float):
        return f"Float({v!r})"
    if isinstance(v, str):
        # rstrip mirrors the top-level cell normalization in
        # row_hash.canonicalize_cell ("loaders disagree on trailing
        # whitespace") — gqlite's CSV loader trims trailing blanks,
        # ours stores the field verbatim, and inside a structured
        # cell the canonicalizer can't normalize for us.
        return f'Str("{_escape_rust_str(v.rstrip())}")'
    if isinstance(v, list):
        return "List([" + ", ".join(_encode_value(x) for x in v) + "])"
    if isinstance(v, dict):
        inner = ", ".join(
            f'"{_escape_rust_str(k)}": {_encode_value(v[k])}'
            for k in sorted(v)
        )
        return "Record({" + inner + "})"
    return repr(v)


def _encode_cell(v):
    """Scalars pass through (row_hash canonicalizes them identically
    on both sides); lists/dicts become the Rust Debug string that the
    gqlite blob embeds for Value::List / Value::Record cells."""
    if isinstance(v, (list, dict)):
        return _encode_value(v)
    return v


def encode_rows_for_hash(rows: list[list]) -> list[list]:
    return [[_encode_cell(v) for v in r] for r in rows]
