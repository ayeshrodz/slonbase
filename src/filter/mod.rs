//! PocketBase-compatible filter expressions, used for the `filter` query parameter and for
//! collection API rules.

pub mod compile;
#[cfg(test)]
mod fixed_sql;
pub mod parser;
pub mod sort;

pub use compile::{
    CompileError, Params, RequestContext, RequestInfo, Scope, compile, json_key, json_text,
    quote_ident,
};
pub use parser::{Expr, Operand, ParseError, parse, parse_with_params};
pub use sort::{SortKey, compile_sort, sort_keys};

/// The arguments of every call of `function` in an expression.
pub(crate) fn calls<'a>(expr: &'a Expr, function: &str) -> Vec<&'a [parser::Operand]> {
    fn operand<'a>(o: &'a parser::Operand, function: &str, out: &mut Vec<&'a [parser::Operand]>) {
        if let parser::Operand::Call { name, args } = o {
            if name == function {
                out.push(args);
            }
            for arg in args {
                operand(arg, function, out);
            }
        }
    }
    fn walk<'a>(e: &'a Expr, function: &str, out: &mut Vec<&'a [parser::Operand]>) {
        match e {
            Expr::And(a, b) | Expr::Or(a, b) => {
                walk(a, function, out);
                walk(b, function, out);
            }
            Expr::Cmp(cmp) => {
                operand(&cmp.left, function, out);
                operand(&cmp.right, function, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(expr, function, &mut out);
    out
}

/// The paths the `jsonPath()` calls of an expression are given; empty if it doesn't parse.
pub(crate) fn json_paths(input: &str) -> Vec<String> {
    let Ok(expr) = parse(input) else {
        return Vec::new();
    };
    calls(&expr, "jsonPath")
        .into_iter()
        .filter_map(|args| match args.get(1) {
            Some(parser::Operand::Text(path)) => Some(path.clone()),
            _ => None,
        })
        .collect()
}

/// Parses and compiles an expression in one step.
pub fn to_sql(input: &str, scope: &Scope, params: &mut Params) -> Result<String, CompileError> {
    let expr = parse(input).map_err(|e| CompileError(e.0))?;
    compile(&expr, scope, params)
}

/// Like [`to_sql`], for a stored rule (see [`compile::compile_stored`]).
pub(crate) fn rule_to_sql(
    input: &str,
    scope: &Scope,
    params: &mut Params,
) -> Result<String, CompileError> {
    let expr = parse(input).map_err(|e| CompileError(e.0))?;
    compile::compile_stored(&expr, scope, params)
}

/// Like [`to_sql_with_params`], for the filter of a stored job (see
/// [`compile::compile_job`]).
pub(crate) fn to_sql_for_job(
    input: &str,
    values: &serde_json::Map<String, serde_json::Value>,
    scope: &Scope,
    params: &mut Params,
) -> Result<String, CompileError> {
    let expr = parse_with_params(input, values).map_err(|e| CompileError(e.0))?;
    compile::compile_job(&expr, scope, params)
}

/// Like [`to_sql`], with `{:name}` placeholders replaced by `values`.
pub fn to_sql_with_params(
    input: &str,
    values: &serde_json::Map<String, serde_json::Value>,
    scope: &Scope,
    params: &mut Params,
) -> Result<String, CompileError> {
    let expr = parse_with_params(input, values).map_err(|e| CompileError(e.0))?;
    compile(&expr, scope, params)
}
