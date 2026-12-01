pub mod connection;
pub mod elaborate;
pub mod model;
pub mod optimizer;
pub mod pager;
pub mod parser;
pub mod runtime;
#[cfg(feature = "sparql")]
pub mod sparql;
pub mod store;
pub mod syntax;
pub mod typing;
pub mod vector;

pub use connection::{Connection, Element, Error, Modified, Outcome, Row, Rows};
pub use model::value::Value;

use optimizer::OptimizerCfg;
use syntax::path_pattern::PathPattern;
use syntax::query::{MatchStatement, Query};
use typing::checker::Typechecker;
use typing::variable_type::Schema;

/// Optimize the query while preserving OPTIONAL and §16.6 prefix boundaries.
fn optimize_query(q: Query, schema: &Schema, cfg: &OptimizerCfg) -> Query {
    // Selected patterns are evaluated in isolation; do not collapse across them.
    let mut q = if !q.has_any_optional() && !q.has_any_selected() {
        let pattern = optimizer::compile_with(q.collapsed_pattern(), cfg);
        Query {
            matches: vec![MatchStatement::Simple { pattern }],
            ..q
        }
    } else {
        let matches = q
            .matches
            .into_iter()
            .map(|m| match m {
                MatchStatement::Simple { pattern } => MatchStatement::Simple {
                    pattern: optimizer::compile_with(pattern, cfg),
                },
                MatchStatement::Optional {
                    pattern,
                    known_empty,
                } => MatchStatement::Optional {
                    pattern: optimizer::compile_with(pattern, cfg),
                    known_empty,
                },
            })
            .collect();
        Query { matches, ..q }
    };
    optimizer::existential::fold_empty_existentials(&mut q, schema);
    optimizer::order_by_alias::optimize(&mut q);
    q
}

/// Phase-tagged compile failure.
#[derive(Debug, Clone, PartialEq)]
pub enum CompileError {
    Parse(String),
    Type(Vec<String>),
}

impl CompileError {
    pub fn message(&self) -> String {
        match self {
            CompileError::Parse(s) => format!("Parse error: {s}"),
            CompileError::Type(es) => format!("Type error: {}", es.join("; ")),
        }
    }
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

/// Successful compile. `guaranteed_empty` is the typechecker's
/// emptiness verdict (§10): the match chain binds no row. It is also
/// recorded on the query (`Query::match_known_empty`), so the runtime
/// skips the chain on its own. Callers must still run the query: over an
/// empty binding table a RETURN with a row aggregate yields one row
/// (`COUNT(*)` is 0), and skipping the query would drop it.
#[derive(Debug, Clone)]
pub struct CompileResult {
    pub query: Query,
    pub warnings: Vec<String>,
    pub guaranteed_empty: bool,
}

/// Canonical compile pipeline. `compile_query` and the REPL both use this.
/// The typechecker uses `Schema::star()`; callers with a custom catalog
/// schema should use [`compile_query_with_diagnostics_with`].
pub fn compile_query_with_diagnostics(input: &str) -> Result<CompileResult, CompileError> {
    compile_query_with_diagnostics_with(&Schema::star(), input)
}

/// Same as [`compile_query_with_diagnostics`] but typechecks against the
/// supplied schema. Used by the REPL / Python bindings to honor the
/// active GRAPH TYPE.
pub fn compile_query_with_diagnostics_with(
    schema: &Schema,
    input: &str,
) -> Result<CompileResult, CompileError> {
    compile_query_with_cfg(schema, input, &OptimizerCfg::from_env())
}

/// Same as [`compile_query_with_diagnostics_with`] but with the optimizer's
/// switches given rather than read from the environment — what a
/// differential test uses to compile one query both ways.
pub fn compile_query_with_cfg(
    schema: &Schema,
    input: &str,
    cfg: &OptimizerCfg,
) -> Result<CompileResult, CompileError> {
    let ast = parser::parse_query(input).map_err(CompileError::Parse)?;
    compile_parsed(schema, ast, cfg)
}

/// The pipeline after parsing: elaborate → typecheck → optimize. Shared
/// by every frontend that produces a `Query` AST of its own (SPARQL).
fn compile_parsed(
    schema: &Schema,
    ast: Query,
    cfg: &OptimizerCfg,
) -> Result<CompileResult, CompileError> {
    let mut q = elaborate::elaborate_query(ast);
    let mut tc = Typechecker::new(schema.clone());
    let r = tc.check_query(&q);
    if !r.ok {
        return Err(CompileError::Type(tc.errors));
    }
    record_verdicts(&mut q, &tc);
    let warnings = tc.warnings;
    let guaranteed_empty = r.empty;
    let mut query = optimize_query(q, schema, cfg);
    query.match_known_empty = guaranteed_empty;
    Ok(CompileResult {
        query,
        warnings,
        guaranteed_empty,
    })
}

/// Copy the checker's emptiness verdicts onto the nodes they are about,
/// before the optimizer clones anything (the checker keys them by node
/// address): an OPTIONAL clause whose body cannot match under the clauses
/// before it, which the runtime then skips and null-extends; and an
/// EXISTS / NOT EXISTS body empty under its outer environment, which the
/// fold pass turns into a constant. Both are decided under the
/// environment the formal rules give the node; the optimizer has none.
fn record_verdicts(q: &mut Query, tc: &Typechecker) {
    for m in &mut q.matches {
        let proven = tc.optional_proven_empty(m);
        if let MatchStatement::Optional { known_empty, .. } = m {
            *known_empty = proven;
        }
    }
    optimizer::existential::for_each_existential_body(q, &mut |body| {
        if tc.exists_body_proven_empty(body) {
            body.match_known_empty = true;
        }
    });
}

/// Compile a SPARQL `SELECT` query: translate to the GQL AST, then the same
/// elaborate → typecheck → optimize pipeline a GQL query takes. A
/// translation error (syntax, or a construct not supported yet) is a
/// `CompileError::Parse`. See `docs/internals/sparql-frontend.md`.
#[cfg(feature = "sparql")]
pub fn compile_sparql_with(
    schema: &Schema,
    input: &str,
    mapping: &sparql::SparqlMapping,
) -> Result<CompileResult, CompileError> {
    let ast = sparql::translate(input, mapping).map_err(CompileError::Parse)?;
    compile_parsed(schema, ast, &OptimizerCfg::from_env())
}

/// Compile a GQL path pattern string: parse → elaborate → typecheck → optimize.
///
/// Typechecking uses the permissive `Schema::star()` and rejects the query if
/// the checker reports errors (unbound variables, irreconcilable contexts).
/// Use [`compile_unchecked`] to skip typechecking.
pub fn compile(query: &str) -> Result<PathPattern, String> {
    let ast = parser::parse(query)?;
    let q = Query::pattern_only(ast);
    let q = elaborate::elaborate_query(q);
    let mut tc = Typechecker::untyped();
    let r = tc.check_query(&q);
    if !r.ok {
        return Err(tc.errors.join("; "));
    }
    Ok(optimize_query(q, &Schema::star(), &OptimizerCfg::from_env()).collapsed_pattern())
}

/// Compile a full GQL query: parse → elaborate → typecheck → optimize.
/// Thin wrapper over [`compile_query_with_diagnostics`].
/// Use [`compile_query_unchecked`] to skip typechecking.
pub fn compile_query(input: &str) -> Result<Query, String> {
    compile_query_with_diagnostics(input)
        .map(|r| r.query)
        .map_err(|e| e.message())
}

/// Compile a full GQL query against an explicit schema. Identical to
/// [`compile_query`] but consults the supplied schema instead of the
/// permissive default. Used by the REPL after a `USE GRAPH TYPE` to
/// honor the active type.
pub fn compile_query_with(schema: &Schema, input: &str) -> Result<Query, String> {
    compile_query_with_diagnostics_with(schema, input)
        .map(|r| r.query)
        .map_err(|e| e.message())
}

/// Compile a path pattern without typechecking. Same plan as
/// [`compile`] would have produced before the typechecker landed.
pub fn compile_unchecked(query: &str) -> Result<PathPattern, String> {
    let ast = parser::parse(query)?;
    let q = Query::pattern_only(ast);
    let q = elaborate::elaborate_query(q);
    Ok(optimize_query(q, &Schema::star(), &OptimizerCfg::from_env()).collapsed_pattern())
}

/// Compile a full GQL query without typechecking. Same plan as
/// [`compile_query`] would have produced before the typechecker landed.
pub fn compile_query_unchecked(input: &str) -> Result<Query, String> {
    let q = parser::parse_query(input)?;
    let q = elaborate::elaborate_query(q);
    Ok(optimize_query(
        q,
        &Schema::star(),
        &OptimizerCfg::from_env(),
    ))
}
