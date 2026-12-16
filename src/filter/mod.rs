//! PocketBase-compatible filter expressions, used for the `filter` query parameter and for
//! collection API rules.

pub mod compile;
pub mod parser;
pub mod sort;

pub use compile::{
    CompileError, Params, RequestContext, RequestInfo, Scope, compile, json_key, json_text,
    quote_ident,
};
pub use parser::{Expr, Operand, ParseError, parse, parse_with_params};
pub use sort::compile_sort;

/// The paths the `jsonPath()` calls of an expression are given; empty if it doesn't parse.
pub(crate) fn json_paths(input: &str) -> Vec<String> {
    fn operand(o: &parser::Operand, out: &mut Vec<String>) {
        if let parser::Operand::Call { name, args } = o {
            if name == "jsonPath"
                && let Some(parser::Operand::Text(path)) = args.get(1)
            {
                out.push(path.clone());
            }
            args.iter().for_each(|a| operand(a, out));
        }
    }
    fn walk(e: &Expr, out: &mut Vec<String>) {
        match e {
            Expr::And(a, b) | Expr::Or(a, b) => {
                walk(a, out);
                walk(b, out);
            }
            Expr::Cmp(cmp) => {
                operand(&cmp.left, out);
                operand(&cmp.right, out);
            }
        }
    }
    let mut out = Vec::new();
    if let Ok(expr) = parse(input) {
        walk(&expr, &mut out);
    }
    out
}

/// Parses and compiles an expression in one step.
pub fn to_sql(input: &str, scope: &Scope, params: &mut Params) -> Result<String, CompileError> {
    let expr = parse(input).map_err(|e| CompileError(e.0))?;
    compile(&expr, scope, params)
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
