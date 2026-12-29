//! Compiles parsed filters into parameterized PostgreSQL conditions.
//!
//! SQLite (and so PocketBase) compares values of different types loosely; PostgreSQL
//! rejects such comparisons. Every comparison is therefore given a single type here:
//! literals are converted to the column's type when possible, and otherwise both sides
//! are compared as text. All literals are bound as `text` parameters, never inlined.
//!
//! Values that aren't there follow PocketBase. An operand a request doesn't give (`null`,
//! `@request.auth.*` of a guest, a query parameter that wasn't sent) matches nothing but `=`
//! and `!=`, which take it as empty. A stored NULL (an empty date, a record without the
//! relation) is empty too: it equals `""` and another empty value.
//!
//! Multi-valued fields (multi select/relation): plain operators must match **all** items,
//! `?`-prefixed operators match **any** item, and an empty list behaves like a single empty
//! string. A list on its own (a field or a request value, not `:each` or a path through
//! several records) is as in PocketBase: `~` holds when any item matches, `!~` and `?!~` when
//! none does, and `"[]"` is the empty list.

use std::collections::HashMap;
use std::iter::Peekable;
use std::str::Chars;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Timelike, Utc};
use serde_json::Value;

use super::parser::{Cmp, Expr, Op, Operand};
use crate::collections::indexes::{Expression, Index, search_vector};
use crate::collections::model::{
    Collection, FIELD_EMAIL, FIELD_EMAIL_VISIBILITY, Field, FieldKind, Storage,
};
use crate::collections::schema::table_ref;
use crate::collections::store::Registry;
use crate::datetime;
use crate::geo;
use crate::records::values;

/// Where a rule is checked, as `@request.context` names it (PocketBase's names).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequestContext {
    /// A request that is none of the others.
    #[default]
    Default,
    /// The records of an `expand`.
    Expand,
    /// A realtime event.
    Realtime,
    /// The download of a protected file.
    ProtectedFile,
    /// A request of a batch.
    Batch,
    /// An OAuth2 sign-in, and the sign-up it makes.
    OAuth2,
    /// A one-time password sign-in.
    Otp,
    /// A password sign-in.
    Password,
}

impl RequestContext {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Expand => "expand",
            Self::Realtime => "realtime",
            Self::ProtectedFile => "protectedFile",
            Self::Batch => "batch",
            Self::OAuth2 => "oauth2",
            Self::Otp => "otp",
            Self::Password => "password",
        }
    }
}

/// Request data available to rules as `@request.*`.
#[derive(Debug, Clone)]
pub struct RequestInfo {
    pub method: String,
    /// What the rule is being checked for (`@request.context`).
    pub context: RequestContext,
    /// The authenticated caller, `None` for guests.
    pub auth: Option<AuthInfo>,
    pub query: HashMap<String, String>,
    /// Keys are lowercase with `-` replaced by `_` (`@request.headers.x_api_key`).
    pub headers: HashMap<String, String>,
    pub body: serde_json::Map<String, Value>,
    pub now: DateTime<Utc>,
    /// Collections reachable through relation paths (`author.name`). Without it,
    /// relation paths can only point back to the scope's own collection.
    pub registry: Option<std::sync::Arc<Registry>>,
}

impl RequestInfo {
    pub fn new(method: &str) -> Self {
        Self {
            method: method.to_string(),
            context: RequestContext::Default,
            auth: None,
            query: HashMap::new(),
            headers: HashMap::new(),
            body: serde_json::Map::new(),
            now: Utc::now(),
            registry: None,
        }
    }
}

/// The caller as seen by rules: `@request.auth.id`, `.collectionId`, `.collectionName`
/// and the record's fields.
#[derive(Debug, Clone)]
pub struct AuthInfo {
    pub id: String,
    pub collection_id: String,
    pub collection_name: String,
    pub values: serde_json::Map<String, Value>,
}

/// Positional query parameters. Every parameter is sent as text and cast in SQL. The flag
/// says whether the SQL uses the request's time (`@now` and the like, `strftime()`'s now),
/// so its result can change without any write.
#[derive(Debug, Default, Clone)]
pub struct Params(
    pub Vec<Option<String>>,
    bool,
    /// What `strftime()` has compiled to with `to_char()` (see [`STRFTIME_FAST_SQL`]).
    usize,
);

impl Params {
    /// Whether the SQL depends on the request's time.
    pub fn time_dependent(&self) -> bool {
        self.1
    }

    fn mark_time_dependent(&mut self) {
        self.1 = true;
    }

    /// Adds a parameter and returns its placeholder (`$n::text`).
    pub fn push(&mut self, value: impl Into<String>) -> String {
        self.0.push(Some(value.into()));
        format!("${}::text", self.0.len())
    }

    pub fn push_null(&mut self) -> String {
        self.0.push(None);
        format!("${}::text", self.0.len())
    }

    /// The parameters with their (text) type, for `query_typed`.
    pub fn typed(
        &self,
    ) -> Vec<(
        &(dyn tokio_postgres::types::ToSql + Sync),
        tokio_postgres::types::Type,
    )> {
        self.0
            .iter()
            .map(|p| {
                (
                    p as &(dyn tokio_postgres::types::ToSql + Sync),
                    tokio_postgres::types::Type::TEXT,
                )
            })
            .collect()
    }

    pub fn as_refs(&self) -> Vec<&(dyn tokio_postgres::types::ToSql + Sync)> {
        self.0
            .iter()
            .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect()
    }
}

/// What an expression may reference.
pub struct Scope<'a> {
    pub collection: &'a Collection,
    /// SQL alias of the collection table.
    pub alias: &'a str,
    pub request: &'a RequestInfo,
    /// Hidden fields may be used in rules and by superusers, not in client filters.
    pub allow_hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError(pub String);

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CompileError {}

/// How the error of a back-relation (`comments_via_user`) starts.
pub(crate) const BACK_RELATION: &str = "back-relations are not supported in rules and filters";

impl CompileError {
    /// Whether the expression was refused for reading a back-relation.
    pub(crate) fn is_back_relation(&self) -> bool {
        self.0.starts_with(BACK_RELATION)
    }
}

/// The collection and the relation field that `name` names, if it is written as a
/// back-relation (`{collection}_via_{field}`).
fn back_relation_parts(name: &str) -> Option<(&str, &str)> {
    name.rsplit_once("_via_")
        .filter(|(collection, field)| !collection.is_empty() && !field.is_empty())
}

fn back_relation(name: &str) -> CompileError {
    CompileError(format!("{BACK_RELATION} ({name:?})"))
}

/// The error for a name that `collection` has no usable field for.
fn unusable_field(collection: &Collection, name: &str, message: String) -> CompileError {
    if back_relation_parts(name).is_some() && collection.field(name).is_none() {
        return back_relation(name);
    }
    CompileError(message)
}

/// What an exact number is compared with in place of a text that isn't a number: no
/// comparison with it is true (and `!=` is).
const NO_NUMBER: &str = "(NULL::numeric)";

/// Most `@collection` lookups in one expression.
const MAX_LOOKUPS: usize = 6;
/// What a client's filter may join: each `@collection` alias without a condition of its own
/// multiplies the rows to look at, so a client gets few (the rules a superuser writes get more).
const MAX_CLIENT_LOOKUPS: usize = 2;

fn fail<T>(msg: impl Into<String>) -> Result<T, CompileError> {
    Err(CompileError(msg.into()))
}

pub fn compile(expr: &Expr, scope: &Scope, params: &mut Params) -> Result<String, CompileError> {
    let mut compiler = Compiler::new(scope, params);
    let sql = compiler.expr(expr)?;
    Ok(compiler.finish(sql))
}

/// Compiles a rule as it is stored: one an earlier release saved, which couldn't be saved now,
/// is answered rather than refused.
pub(crate) fn compile_stored(
    expr: &Expr,
    scope: &Scope,
    params: &mut Params,
) -> Result<String, CompileError> {
    let mut compiler = Compiler {
        stored: true,
        ..Compiler::new(scope, params)
    };
    let sql = compiler.expr(expr)?;
    Ok(compiler.finish(sql))
}

/// How an expression is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// A filter, or a stored rule: what can't be read matches nothing.
    Rule,
    /// A rule being saved: what can't be read is an error.
    Saving,
    /// A check constraint. A table's definition compares its own columns as PostgreSQL does,
    /// so that an empty date doesn't break it: neither two empty values nor the text of one
    /// are compared.
    Check,
    /// A rule that adds protection when it holds (`mfa.rule`): what can't be read holds.
    Protection,
    /// As releases up to 2.8.1 read a rule (see [`compile_protection`]).
    Previous,
}

fn compile_as(
    expr: &Expr,
    scope: &Scope,
    params: &mut Params,
    reading: Reading,
) -> Result<String, CompileError> {
    let mut compiler = Compiler {
        reading,
        ..Compiler::new(scope, params)
    };
    let sql = compiler.expr(expr)?;
    Ok(compiler.finish(sql))
}

/// Compiles the filter of a stored job, which changes or deletes what it matches: a record
/// without a date isn't before any, so that an upgrade doesn't make a job delete records it
/// kept.
pub(crate) fn compile_job(
    expr: &Expr,
    scope: &Scope,
    params: &mut Params,
) -> Result<String, CompileError> {
    let mut compiler = Compiler {
        empty_dates_below: false,
        ..Compiler::new(scope, params)
    };
    let sql = compiler.expr(expr)?;
    Ok(compiler.finish(sql))
}

/// Compiles a check constraint's expression.
pub(crate) fn compile_check(
    expr: &Expr,
    scope: &Scope,
    params: &mut Params,
) -> Result<String, CompileError> {
    compile_as(expr, scope, params, Reading::Check)
}

/// Compiles a rule that is being saved.
pub(crate) fn compile_saving(
    expr: &Expr,
    scope: &Scope,
    params: &mut Params,
) -> Result<String, CompileError> {
    compile_as(expr, scope, params, Reading::Saving)
}

/// Compiles a rule whose being false means less protection. It holds when it does as rules
/// are read now, with `scope`'s request, or as releases up to 2.8.1 read it, which saw none of
/// the request's query, headers and body (`before`): an upgrade must not drop the protection.
pub(crate) fn compile_protection(
    expr: &Expr,
    scope: &Scope,
    before: &Scope,
    params: &mut Params,
) -> Result<String, CompileError> {
    let now = compile_as(expr, scope, params, Reading::Protection)?;
    let bound = params.0.len();
    Ok(match compile_as(expr, before, params, Reading::Previous) {
        Ok(then) => format!("(({now}) OR ({then}))"),
        // (those releases couldn't read it either)
        Err(_) => {
            params.0.truncate(bound);
            now
        }
    })
}

/// Refuses, when a rule is saved, comparisons of two lists that have no meaning: a list of the
/// request against another one, or against a list of the record, can only be `=`, `!=` or `?=`.
/// (A request value is unknown then, so this reads the fields' types. A stored rule with such a
/// comparison matches nothing.)
pub(crate) fn check_list_comparisons(expr: &Expr, scope: &Scope) -> Result<(), CompileError> {
    match expr {
        Expr::And(a, b) | Expr::Or(a, b) => {
            check_list_comparisons(a, scope)?;
            check_list_comparisons(b, scope)
        }
        Expr::Cmp(cmp) => {
            if matches!((cmp.op, cmp.any), (Op::Eq, _) | (Op::Neq, false)) {
                return Ok(());
            }
            let multi = |c: &Collection, name: &str| {
                c.field(name).is_some_and(|f| f.storage() == Storage::Multi)
            };
            // (of the request, of the record)
            let list = |operand: &Operand| {
                let Operand::Ident(ident) = operand else {
                    return (false, false);
                };
                if let Some(name) = ident.strip_prefix("@request.body.") {
                    (multi(scope.collection, name), false)
                } else if let Some(name) = ident.strip_prefix("@request.auth.") {
                    let registry = scope.request.registry.iter().flat_map(|r| r.all().iter());
                    let found = registry.filter(|c| c.is_auth()).any(|c| multi(c, name));
                    (found, false)
                } else {
                    (false, multi(scope.collection, ident))
                }
            };
            let (left, right) = (list(&cmp.left), list(&cmp.right));
            if (left.0 && (right.0 || right.1)) || (right.0 && left.1) {
                return fail("two lists can only be compared with =, != or ?=");
            }
            Ok(())
        }
    }
}

/// What `sort=@rank` orders by: how well each record matches the `fts()` calls of the
/// filter.
pub(super) fn search_rank(
    scope: &Scope,
    params: &mut Params,
    filter: Option<&Expr>,
) -> Result<String, CompileError> {
    let mut compiler = Compiler::new(scope, params);
    let ranks = filter
        .map(|filter| super::calls(filter, "fts"))
        .unwrap_or_default()
        .into_iter()
        .map(|args| {
            let (vector, query) = compiler.search(args)?;
            Ok(format!("ts_rank_cd({vector}, {query})"))
        })
        .collect::<Result<Vec<_>, CompileError>>()?;
    if ranks.is_empty() {
        return fail("sorting by @rank needs an fts() in the filter");
    }
    Ok(format!("({})", ranks.join(" + ")))
}

/// What a dotted `sort` field (`meta.price`, `author.name`) orders by: a scalar, read with the
/// same visibility as in a filter. JSON values stay JSON, so numbers sort as numbers.
pub(super) fn sort_value(
    scope: &Scope,
    params: &mut Params,
    path: &str,
) -> Result<String, CompileError> {
    let mut compiler = Compiler {
        json_values: true,
        ..Compiler::new(scope, params)
    };
    match compiler.field_value(path, None)? {
        Val::Scalar { sql, .. } => Ok(sql),
        _ => fail(format!("can't sort by {path:?}, which has multiple values")),
    }
}

/// Splits `@collection.name[:alias].path[:modifier]`.
fn collection_ref(rest: &str) -> Result<(&str, &str, &str), CompileError> {
    let end = rest.find(['.', ':']).unwrap_or(rest.len());
    let name = &rest[..end];
    let mut tail = &rest[end..];
    let mut alias = "";
    if let Some(after) = tail.strip_prefix(':') {
        let dot = after.find('.').unwrap_or(after.len());
        alias = &after[..dot];
        tail = &after[dot..];
    }
    let path = tail
        .strip_prefix('.')
        .filter(|p| !p.is_empty())
        .ok_or_else(|| CompileError(format!("@collection.{rest} needs a field")))?;
    if name.is_empty() {
        return fail("@collection needs a collection name");
    }
    Ok((name, alias, path))
}

pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ty {
    Text,
    Number,
    /// `bigint` and `numeric` columns, whose values a float would round.
    Exact,
    Bool,
    Date,
    /// Text that may hold anything (JSON values); compared as a number when needed.
    Dyn,
}

#[derive(Debug, Clone)]
enum Lit {
    Text(String),
    Num(f64),
    Bool(bool),
    Date(DateTime<Utc>),
}

#[derive(Debug, Clone)]
enum Val {
    Null,
    Lit(Lit),
    Scalar {
        sql: String,
        ty: Ty,
        nullable: bool,
    },
    /// SQL evaluating to a JSONB array of strings.
    Multi {
        source: String,
        /// NULL when an `@collection` lookup has no row.
        nullable: bool,
        /// The field itself, rather than `:each` of it.
        bare: bool,
    },
    /// Literal list (from `@request.body`), kept as JSON text.
    List(String),
    /// Values reached through a multi-valued relation path: a query returning column `v`.
    Set {
        rows: String,
        ty: Ty,
        /// A JSONB array (a column of the record, or the caller's value) holding every value
        /// `rows` can return: the relation itself, for `relation.id`. (When it is NULL, `rows`
        /// is empty and any comparison with a text is false.)
        within: Option<String>,
        /// A list field reached through single relations: a list on its own, like a field.
        bare: bool,
        /// Reached from the request (`@request.auth.*`, `@request.body.*`).
        request: bool,
    },
}

impl Val {
    /// A list on its own, which `~`, `!~` and `"[]"` read as a whole.
    fn is_bare_list(&self) -> bool {
        matches!(
            self,
            Val::List(_) | Val::Multi { bare: true, .. } | Val::Set { bare: true, .. }
        )
    }

    fn is_list(&self) -> bool {
        matches!(self, Val::List(_) | Val::Multi { .. } | Val::Set { .. })
    }

    fn is_from_request(&self) -> bool {
        matches!(self, Val::List(_) | Val::Set { request: true, .. })
    }

    /// Marks values reached from the request.
    fn of_request(self) -> Self {
        match self {
            Val::Set {
                rows,
                ty,
                within,
                bare,
                ..
            } => Val::Set {
                rows,
                ty,
                within,
                bare,
                request: true,
            },
            other => other,
        }
    }
}

/// The most SQL the `strftime()` calls of one statement compile to with `to_char()`, which
/// writes its time value again for each shift and computed code. Calls past it use the
/// function, which names the time once.
const STRFTIME_FAST_SQL: usize = 64 * 1024;

/// How the rows of `strftime()` over many values start, so that they are still known as times
/// once they are part of other SQL.
const TIMES: &str = "SELECT /* times */ ";

struct Compiler<'a, 'p> {
    scope: &'a Scope<'a>,
    params: &'p mut Params,
    aliases: usize,
    /// `@collection` lookups: (collection name, alias) -> (SQL alias, table, join condition)
    lookups: Vec<(String, String, String, String)>,
    /// The case-insensitive columns read, whose order comparisons keep their collation.
    ignoring_case: Vec<String>,
    /// Whether some text read may have a non-deterministic collation, which `LIKE` can't use.
    loose_text: bool,
    /// Read JSON paths as JSON rather than as text (for sorting).
    json_values: bool,
    reading: Reading,
    /// Whether the expression is a stored rule.
    stored: bool,
    /// The comparison being compiled reads something it can't.
    unreadable: bool,
    /// Compare without taking two empty values as equal: the items of a list on its own with
    /// a column or path.
    plain_equality: bool,
    /// Whether the left and the right side of the comparison being compiled are the request's.
    from_request: (bool, bool),
    /// Read dates as the text the API returns, empty for an empty one: for `~` and `!~`.
    dates_as_text: bool,
    /// Whether an empty date is below every date, as in PocketBase. Not for a job's filter.
    empty_dates_below: bool,
    /// The values read from a record that may not be there (of relation paths and
    /// `@collection` lookups, and what is made of them), each by its SQL with the condition
    /// that the record is. Noted where the value is made: see [`Compiler::read_from`].
    presence: Vec<(String, String)>,
    /// The lengths of lists read from `@collection` lookups, NULL where there is no row.
    lookup_lengths: Vec<String>,
    /// The `geoPoint`s read whole from `@collection` lookups and their relations, which compare
    /// as JSON: each by its SQL (the rows, for one through a multiple relation) with the
    /// condition that there is one to compare.
    lookup_points: Vec<(String, String)>,
    /// What else is read from `@collection` lookups and their relations.
    lookup_reads: Vec<String>,
    /// The results of `strftime()`, empty for what isn't a time: nothing is ordered against
    /// such a result, and `~` and `!~` don't match it.
    times: Vec<String>,
    /// Those results as they are ordered and matched: NULL without a time.
    no_times: Vec<String>,
    /// The lengths of texts read from `@collection` lookups, 0 where there is no row.
    lookup_text_lengths: Vec<String>,
    /// The date values that are compared without the case of an empty one: of fields filled
    /// for every record.
    filled_dates: Vec<String>,
    /// The record's own date columns that the expression around the comparison asks to have
    /// a date (`due != "" && ...`).
    asked_dates: Vec<String>,
}

impl<'a, 'p> Compiler<'a, 'p> {
    fn new(scope: &'a Scope<'a>, params: &'p mut Params) -> Self {
        Self {
            scope,
            params,
            aliases: 0,
            lookups: Vec::new(),
            json_values: false,
            reading: Reading::Rule,
            stored: false,
            unreadable: false,
            plain_equality: false,
            from_request: (false, false),
            dates_as_text: false,
            empty_dates_below: true,
            presence: Vec::new(),
            lookup_lengths: Vec::new(),
            lookup_points: Vec::new(),
            lookup_reads: Vec::new(),
            times: Vec::new(),
            no_times: Vec::new(),
            lookup_text_lengths: Vec::new(),
            filled_dates: Vec::new(),
            asked_dates: Vec::new(),
            ignoring_case: Vec::new(),
            loose_text: false,
        }
    }

    /// The compiled expression, with its `@collection` lookups joined.
    fn finish(&self, sql: String) -> String {
        if self.lookups.is_empty() {
            return sql;
        }
        // `@collection` references share one row per (collection, alias), like PocketBase's
        // LEFT JOIN: the condition holds when some combination of rows matches it, and
        // parts that don't use a lookup still work when its collection is empty
        let joins: Vec<String> = self
            .lookups
            .iter()
            .map(|(_, sql_alias, table, on)| format!("LEFT JOIN {table} {sql_alias} ON {on}"))
            .collect();
        format!(
            "EXISTS (SELECT 1 FROM (SELECT 1) __one {} WHERE {sql})",
            joins.join(" ")
        )
    }

    /// A client's filter only sees the other collections' records that the client could list:
    /// relation paths and `@collection` lookups get the collection's list rule as a condition
    /// (`FALSE` when only superusers may list it). Rules and superusers see every record.
    fn client_rule(
        &mut self,
        collection: &Collection,
        alias: &str,
    ) -> Result<Option<String>, CompileError> {
        if self.scope.allow_hidden {
            return Ok(None);
        }
        let rule = match collection.list_rule.as_deref().map(str::trim) {
            None => return Ok(Some("FALSE".into())),
            Some("") => return Ok(None),
            Some(rule) => rule,
        };
        let Ok(expr) = super::parser::parse(rule) else {
            return Ok(Some("FALSE".into()));
        };
        let scope = Scope {
            collection,
            alias,
            request: self.scope.request,
            allow_hidden: true,
        };
        let mut inner = Compiler {
            // aliases keep counting, so the rule's never shadow the filter's
            aliases: self.aliases,
            stored: true,
            ..Compiler::new(&scope, &mut *self.params)
        };
        let compiled = inner.expr(&expr).map(|sql| inner.finish(sql));
        self.aliases = inner.aliases + 1;
        Ok(Some(compiled.unwrap_or_else(|_| "FALSE".into())))
    }

    /// An auth record's email, for a client's filter: only where the record shows it
    /// (`emailVisibility`) or it's the caller's own. Other columns are as they are.
    fn visible_column(
        &mut self,
        collection: &Collection,
        alias: &str,
        field: &Field,
        column: String,
    ) -> String {
        if self.scope.allow_hidden || !collection.is_auth() || field.name != FIELD_EMAIL {
            return column;
        }
        let mut shown = vec![format!("{alias}.{}", quote_ident(FIELD_EMAIL_VISIBILITY))];
        if let Some(auth) = &self.scope.request.auth
            && auth.collection_id == collection.id
        {
            let me = self.params.push(auth.id.clone());
            shown.push(format!("{alias}.\"id\" = {me}"));
        }
        // managers see the email, as in the records they get
        if let Some(manage) = self.manage_rule(collection, alias) {
            shown.push(manage);
        }
        // (a hidden email is empty text, as the record shows it: `email = ''` matches it and
        // `email != ''` doesn't, where NULL would answer neither)
        format!(
            "(CASE WHEN {} THEN {column} ELSE '' END)",
            shown.join(" OR ")
        )
    }

    /// The manage rule of an auth collection as a condition on `alias`: `None` when nobody
    /// manages its records (only superusers), `TRUE` for an empty rule.
    fn manage_rule(&mut self, collection: &Collection, alias: &str) -> Option<String> {
        let rule = collection.auth_options()?.manage_rule.as_deref()?.trim();
        if rule.is_empty() {
            return Some("TRUE".into());
        }
        let Ok(expr) = super::parser::parse(rule) else {
            return Some("FALSE".into());
        };
        let scope = Scope {
            collection,
            alias,
            request: self.scope.request,
            allow_hidden: true,
        };
        let mut inner = Compiler {
            aliases: self.aliases,
            stored: true,
            ..Compiler::new(&scope, &mut *self.params)
        };
        let compiled = inner.expr(&expr).map(|sql| inner.finish(sql));
        self.aliases = inner.aliases + 1;
        Some(compiled.unwrap_or_else(|_| "FALSE".into()))
    }

    fn expr(&mut self, expr: &Expr) -> Result<String, CompileError> {
        match expr {
            Expr::And(a, b) => {
                let asked = self.asked_dates.len();
                self.note_asked_dates(expr);
                let sql = format!("({} AND {})", self.expr(a)?, self.expr(b)?);
                self.asked_dates.truncate(asked);
                Ok(sql)
            }
            Expr::Or(a, b) => Ok(format!("({} OR {})", self.expr(a)?, self.expr(b)?)),
            Expr::Cmp(cmp) => self.cmp(cmp),
        }
    }

    /// Notes the record's date fields that the conjunction `expr` asks not to be empty, so
    /// that its other comparisons of them are ones an index serves as a range.
    fn note_asked_dates(&mut self, expr: &Expr) {
        match expr {
            Expr::And(a, b) => {
                self.note_asked_dates(a);
                self.note_asked_dates(b);
            }
            Expr::Cmp(cmp) if cmp.op == Op::Neq && !cmp.any => {
                let empty = |operand: &Operand| match operand {
                    Operand::Text(text) => text.is_empty(),
                    Operand::Ident(name) => name == "null",
                    _ => false,
                };
                let name = match (&cmp.left, &cmp.right) {
                    (Operand::Ident(name), other) | (other, Operand::Ident(name))
                        if empty(other) =>
                    {
                        name
                    }
                    _ => return,
                };
                let collection = self.scope.collection;
                if let Some(field) = collection.field(name)
                    && field.storage() == Storage::Date
                {
                    self.asked_dates.push(format!(
                        "{}.{}",
                        self.scope.alias,
                        quote_ident(&field.name)
                    ));
                }
            }
            _ => {}
        }
    }

    /// Remembers `column` if it is a date that every record has: an autodate set on create
    /// (records from before the field have none, and aren't before any date) or the time of
    /// a time-series collection.
    fn note_filled_date(&mut self, collection: &Collection, field: &Field, column: &str) {
        let set_on_create =
            matches!(&field.kind, FieldKind::Autodate(options) if options.on_create);
        if field.storage() == Storage::Date
            && !collection.is_view()
            && (set_on_create || !collection.sorts_empty_first(field))
        {
            self.filled_dates.push(column.to_string());
        }
    }

    fn cmp(&mut self, cmp: &Cmp) -> Result<String, CompileError> {
        if let Some(sql) = self.condition_cmp(cmp)? {
            return Ok(sql);
        }
        self.dates_as_text = matches!(cmp.op, Op::Like | Op::NotLike)
            && !matches!(self.reading, Reading::Check | Reading::Previous);
        self.unreadable = false;
        self.from_request = (of_request(&cmp.left), of_request(&cmp.right));
        let left = self.operand(&cmp.left)?;
        let right = self.operand(&cmp.right)?;
        self.dates_as_text = false;
        if std::mem::take(&mut self.unreadable) {
            return Ok(self.undecided());
        }
        // (a set is compared item by item: what its rows require goes around the comparison)
        let set = matches!(left, Val::Set { .. }) || matches!(right, Val::Set { .. });
        let required = match set && self.reading != Reading::Previous {
            true => self.required_rows(&left, cmp.op, &right),
            false => Vec::new(),
        };
        let sql = with_rows(required, self.compare(left, cmp.op, cmp.any, right)?);
        Ok(match self.within_box(cmp) {
            Some(narrowed) => format!("({sql} AND {narrowed})"),
            None => sql,
        })
    }

    /// For `geoDistance(point.lon, point.lat, lon, lat) < km` with a `geoPoint` field and
    /// numbers: that the point is in the box around the place, which holds whenever the
    /// comparison does and which a GiST index of the field answers.
    fn within_box(&mut self, cmp: &Cmp) -> Option<String> {
        let (call, radius) = match (&cmp.left, cmp.op, &cmp.right) {
            (call, Op::Lt | Op::Lte, radius) | (radius, Op::Gt | Op::Gte, call) => (call, radius),
            _ => return None,
        };
        let number = |operand: &Operand| match operand {
            Operand::Number(n) | Operand::Text(n) => {
                n.trim().parse::<f64>().ok().filter(|n| n.is_finite())
            }
            _ => None,
        };
        let Operand::Call { name, args } = call else {
            return None;
        };
        let [a, b, c, d] = args.as_slice() else {
            return None;
        };
        if name != "geoDistance" {
            return None;
        }
        // the field whose lon and lat these two are
        let field_of = |lon: &Operand, lat: &Operand| {
            let (Operand::Ident(lon), Operand::Ident(lat)) = (lon, lat) else {
                return None;
            };
            let name = lon.strip_suffix(".lon")?;
            if lat.strip_suffix(".lat") != Some(name) {
                return None;
            }
            let field = self.scope.collection.field(name)?;
            matches!(field.kind, FieldKind::GeoPoint(_)).then(|| field.name.clone())
        };
        // (the distance is the same either way around)
        let (field, lon, lat) = match field_of(a, b) {
            Some(field) => (field, number(c)?, number(d)?),
            None => (field_of(c, d)?, number(a)?, number(b)?),
        };
        let [west, south, east, north] = geo::around(lon, lat, number(radius)?)?;
        let mut bound = |n: f64| format!("({})::double precision", self.params.push(n.to_string()));
        let (west, south) = (bound(west), bound(south));
        let (east, north) = (bound(east), bound(north));
        let column = format!("{}.{}", self.scope.alias, quote_ident(&field));
        Some(format!(
            "{} <@ box(point({west}, {south}), point({east}, {north}))",
            geo::point_sql(&column)
        ))
    }

    /// `fts(...) = true`, `jsonContains(...) = true` and the like: the condition itself, which an index can
    /// serve, rather than a boolean compared with another.
    /// What a comparison that can't be read comes to.
    fn undecided(&self) -> String {
        if self.reading == Reading::Protection {
            "TRUE".into()
        } else {
            "FALSE".into()
        }
    }

    fn condition_cmp(&mut self, cmp: &Cmp) -> Result<Option<String>, CompileError> {
        // (the whole comparison, or `!= true` of such a path would let everything through)
        if [&cmp.left, &cmp.right].into_iter().any(calls_with_variable) {
            // releases before 2.8.7 saved such rules: they let nothing through
            if self.stored || matches!(self.reading, Reading::Protection | Reading::Previous) {
                return Ok(Some(self.undecided()));
            }
            return fail("jsonPath() can't use variables");
        }
        let is_condition = |o: &Operand| matches!(o, Operand::Call { name, .. } if matches!(name.as_str(), "fts" | "jsonContains" | "jsonPath"));
        let (call, other) = match (&cmp.left, &cmp.right) {
            (call, other) | (other, call) if is_condition(call) => (call, other),
            _ => return Ok(None),
        };
        let expected = match other {
            Operand::Ident(v) if v == "true" => true,
            Operand::Ident(v) if v == "false" => false,
            _ => return Ok(None),
        };
        if cmp.any || !matches!(cmp.op, Op::Eq | Op::Neq) {
            return Ok(None);
        }
        let Val::Scalar { sql, .. } = self.operand(call)? else {
            unreachable!("conditions compile to a scalar");
        };
        Ok(Some(if expected == (cmp.op == Op::Eq) {
            sql
        } else {
            // a missing path is unknown, which counts as not matching
            format!("({sql} IS NOT TRUE)")
        }))
    }

    /// The `tsvector` and `tsquery` of an `fts('title,body', 'words')` call, over the
    /// collection's full-text index of those fields.
    fn search(&mut self, args: &[Operand]) -> Result<(String, String), CompileError> {
        let [Operand::Text(fields), Operand::Text(words)] = args else {
            return fail("fts() takes 2 arguments: the fields, like 'title,body', and the words");
        };
        let collection = self.scope.collection;
        let mut wanted: Vec<String> = fields.split(',').map(|f| f.trim().to_lowercase()).collect();
        wanted.sort_unstable();
        let found = collection
            .indexes
            .iter()
            .filter_map(|raw| Index::parse(raw).ok())
            .find_map(|index| {
                let item = index.columns.into_iter().next()?;
                let Expression::Search { language, rest } = item.expression else {
                    return None;
                };
                let columns: Vec<String> = std::iter::once(item.name).chain(rest).collect();
                let mut names: Vec<String> = columns.iter().map(|c| c.to_lowercase()).collect();
                names.sort_unstable();
                (names == wanted).then_some((language, columns))
            });
        let usable = |name: &String| {
            collection
                .field(name)
                .is_some_and(|f| !f.is_secret() && (!f.hidden || self.scope.allow_hidden))
        };
        // (one message, so that it doesn't say which hidden fields are indexed)
        let Some((language, columns)) = found.filter(|(_, columns)| columns.iter().all(usable))
        else {
            return fail(format!(
                "fts() needs a full-text index on the fields {fields:?}"
            ));
        };
        let columns: Vec<String> = columns
            .iter()
            .map(|c| format!("{}.{}", self.scope.alias, quote_ident(c)))
            .collect();
        let words = self.params.push(words.clone());
        Ok((
            search_vector(&language, &columns),
            format!("websearch_to_tsquery('{language}'::regconfig, {words})"),
        ))
    }

    /// The JSONB value a `json*()` function works on: a JSON field or a path in one, or a
    /// multi-valued field of the record itself.
    fn json_arg(&mut self, arg: &Operand, function: &str) -> Result<String, CompileError> {
        let invalid = || {
            CompileError(format!(
                "{function}() takes a JSON or multi-valued field, or a path in a JSON field"
            ))
        };
        let Operand::Ident(ident) = arg else {
            return Err(invalid());
        };
        let mut parts = ident.split('.');
        let name = parts.next().unwrap_or_default();
        let keys: Vec<&str> = parts.collect();
        let (collection, alias) = (self.scope.collection, self.scope.alias);
        let Some(field) = collection
            .field(name)
            .filter(|f| !f.is_secret() && (!f.hidden || self.scope.allow_hidden))
        else {
            return Err(invalid());
        };
        let column = format!("{alias}.{}", quote_ident(&field.name));
        match field.storage() {
            Storage::Json if keys.is_empty() => Ok(column),
            Storage::Json if keys.iter().all(|k| json_key(k)) => Ok(json_value(&column, &keys)),
            Storage::Multi if keys.is_empty() => Ok(column),
            _ => Err(invalid()),
        }
    }

    /// `jsonContains(field, '{"a":1}')`: the value holds the given JSON (PostgreSQL's `@>`).
    fn json_contains(&mut self, args: &[Operand]) -> Result<Val, CompileError> {
        let [target, wanted] = args else {
            return fail("jsonContains() takes 2 arguments: a field and a JSON value");
        };
        let target = self.json_arg(target, "jsonContains")?;
        let wanted = match wanted {
            Operand::Text(json) | Operand::Number(json) => json.clone(),
            Operand::Ident(word) if matches!(word.as_str(), "true" | "false" | "null") => {
                word.clone()
            }
            _ => return fail("jsonContains() takes its value as a JSON literal"),
        };
        match serde_json::from_str::<Value>(&wanted) {
            Err(_) => return fail(format!("jsonContains(): {wanted:?} is not JSON")),
            // (which `jsonb` refuses)
            Ok(value) if holds_nul(&value) => {
                return fail("jsonContains() can't take the character U+0000");
            }
            Ok(_) => {}
        }
        let wanted = self.params.push(wanted);
        Ok(condition(format!("({target} @> ({wanted})::jsonb)")))
    }

    /// `jsonPath(field, '$.a ? (@ > 1)')`: the SQL/JSON path finds something (`@?`).
    fn json_path(&mut self, args: &[Operand]) -> Result<Val, CompileError> {
        let [target, Operand::Text(path)] = args else {
            return fail("jsonPath() takes 2 arguments: a field and a path string");
        };
        let target = self.json_arg(target, "jsonPath")?;
        // a client's regular expression could keep the database busy
        if !self.scope.allow_hidden && uses_like_regex(path) {
            return fail("jsonPath() can't use like_regex in a request's filter");
        }
        // (nothing gives one a value, and PostgreSQL says so only when there is a row)
        if names_variable(path) {
            return fail("jsonPath() can't use variables");
        }
        let calls = calls_method(path);
        let path = self.params.push(path.clone());
        // (a method can fail the statement on a stored value, even through `@?`, which
        // `.datetime()` does on a time with a zone compared with one without. No index serves
        // what a method makes, and a check constraint keeps the operator)
        Ok(condition(if calls && self.reading != Reading::Check {
            format!("_slonbase.path_exists({target}, ({path})::jsonpath)")
        } else {
            format!("({target} @? ({path})::jsonpath)")
        }))
    }

    /// `jsonType(field.path)`: `object`, `array`, `string`, `number`, `boolean` or `null`, and
    /// empty when there is nothing at the path.
    fn json_type(&mut self, args: &[Operand]) -> Result<Val, CompileError> {
        let [target] = args else {
            return fail("jsonType() takes 1 argument: a field");
        };
        // (a field that holds `null` is a NULL column)
        let nothing = match target {
            Operand::Ident(ident) if !ident.contains('.') => "null",
            _ => "",
        };
        let target = self.json_arg(target, "jsonType")?;
        Ok(Val::Scalar {
            sql: format!("coalesce(jsonb_typeof({target}), '{nothing}')"),
            ty: Ty::Text,
            nullable: false,
        })
    }

    fn compare(
        &mut self,
        left: Val,
        op: Op,
        any: bool,
        right: Val,
    ) -> Result<String, CompileError> {
        // a value that isn't there matches nothing but `=` and `!=`, which take it as empty
        let previous = self.reading == Reading::Previous;
        if !previous
            && !matches!(op, Op::Eq | Op::Neq)
            && (matches!(left, Val::Null) || matches!(right, Val::Null))
        {
            return Ok("FALSE".into());
        }
        // a lookup without a row has no list: nothing is found in it, or missing from it, and
        // nothing in it is ordered against anything
        let equality = matches!(op, Op::Eq | Op::Neq);
        let absent: Vec<String> = [&left, &right]
            .into_iter()
            .filter_map(|v| match v {
                Val::Multi {
                    source,
                    nullable: true,
                    ..
                } if !previous && (!equality || left.is_list() && right.is_list()) => {
                    Some(source.clone())
                }
                _ => None,
            })
            .collect();
        let there = |sql: String| {
            absent.iter().fold(sql, |sql, source| {
                format!("({source} IS NOT NULL AND {sql})")
            })
        };
        if !previous && left.is_list() && right.is_list() {
            let compared = self.compare_lists(left, op, any, right)?;
            return Ok(there(compared));
        }
        // `"[]"` is the empty list
        let empty_list = match (&left, &right) {
            (list, Val::Lit(Lit::Text(text))) | (Val::Lit(Lit::Text(text)), list)
                if !previous
                    && text == "[]"
                    && list.is_bare_list()
                    && matches!(op, Op::Eq | Op::Neq) =>
            {
                Some(list.clone())
            }
            _ => None,
        };
        if let Some(list) = empty_list {
            let empty = match list {
                // (only an empty list has an empty item; no related record has no list)
                Val::Set { rows, .. } => {
                    format!("EXISTS (SELECT 1 FROM ({rows}) AS __x WHERE v = '')")
                }
                list => self.is_empty(&list),
            };
            return Ok(if op == Op::Eq {
                empty
            } else {
                format!("NOT {empty}")
            });
        }
        // a list on its own contains what any of its items contains, and doesn't contain what
        // none of them does
        let any = match op {
            Op::Like if !previous && left.is_bare_list() => true,
            Op::NotLike if !previous && left.is_bare_list() => false,
            _ => any,
        };
        // for `=` with a text, the comparison can only hold when the operand's array lists that
        // text: said first, in a form a GIN index serves (the comparison itself decides, as
        // before); the pair is the array and the text. The NULL array of a lookup without a row
        // isn't the empty one `=` compares it as, so its `=` is left to the comparison
        let containment = match (&left, &right) {
            (values, Val::Lit(Lit::Text(text))) | (Val::Lit(Lit::Text(text)), values)
                if op == Op::Eq && !text.is_empty() =>
            {
                match values {
                    Val::Multi {
                        source, nullable, ..
                    } if any || !nullable => Some((source.clone(), text.clone())),
                    Val::Set {
                        within: Some(array),
                        ..
                    } => Some((array.clone(), text.clone())),
                    _ => None,
                }
            }
            _ => None,
        };
        // an empty list has no item that a missing column or related value could equal
        self.plain_equality = !previous
            && op == Op::Eq
            && matches!(
                (&left, &right),
                (list, Val::Scalar { nullable: true, .. })
                    | (Val::Scalar { nullable: true, .. }, list)
                    if list.is_bare_list()
            );
        // where every item has to match, the list of a lookup without a row is an empty one, not
        // a list whose (no) items all match
        let every = !previous && !any && equality;
        let or_empty = |list: Val| match list {
            Val::Multi {
                source,
                nullable: true,
                bare,
            } if every => Val::Multi {
                source: format!("COALESCE({source}, '[]'::jsonb)"),
                nullable: true,
                bare,
            },
            other => other,
        };
        let (left, right) = (or_empty(left), or_empty(right));
        // multi-valued operands are compared item by item
        let left_set = self.set_of(&left);
        let right_set = self.set_of(&right);
        let compared = match (left_set, right_set) {
            (Some(_), Some(_)) => fail("both operands can't be multi-valued"),
            (Some((from, item)), None) => self.compare_items(from, item, op, any, right, false),
            (None, Some((from, item))) => self.compare_items(from, item, op, any, left, true),
            (None, None) => self.compare_scalars(left, op, right),
        }?;
        self.plain_equality = false;
        Ok(there(match containment {
            Some((array, text)) => {
                let text = self.params.push(text);
                format!("({array} @> jsonb_build_array({text}) AND {compared})")
            }
            None => compared,
        }))
    }

    /// Two lists, one of them from the request. Two lists on their own are equal when they are
    /// the same list, and `?=` asks for an item in common. Two lists of items (relation paths
    /// and `:each`) are compared in pairs (every pair, or some for `?`), an empty one being a
    /// single missing value. A list on its own with a list of items matches nothing.
    fn compare_lists(
        &mut self,
        left: Val,
        op: Op,
        any: bool,
        right: Val,
    ) -> Result<String, CompileError> {
        if !left.is_from_request() && !right.is_from_request() {
            return fail("both operands can't be multi-valued");
        }
        if left.is_bare_list() && right.is_bare_list() {
            // (a path that leads to nothing has no list to be the same as an empty one)
            let path = matches!(left, Val::Set { .. }) || matches!(right, Val::Set { .. });
            let (left, right) = (self.list_array(left), self.list_array(right));
            return Ok(match (op, any) {
                (Op::Eq, false) if path => {
                    format!("({left} = {right} AND {left} <> '[]'::jsonb)")
                }
                (Op::Eq, false) => format!("({left} = {right})"),
                (Op::Neq, false) => format!("({left} IS DISTINCT FROM {right})"),
                (Op::Eq, true) => format!(
                    "EXISTS (SELECT 1 FROM jsonb_array_elements_text({left}) AS __a(v) JOIN jsonb_array_elements_text({right}) AS __b(v) ON __a.v = __b.v)"
                ),
                _ => self.undecided(),
            });
        }
        if left.is_bare_list() || right.is_bare_list() {
            return Ok(self.undecided());
        }
        // in pairs, a list without items has nothing to be equal to or contained in (where
        // holding protects, it is read as a single empty value)
        let in_pairs_only = matches!(op, Op::Eq | Op::Like)
            && matches!(self.reading, Reading::Rule | Reading::Saving);
        let (left, right) = if in_pairs_only {
            (without_empty_items(left), without_empty_items(right))
        } else {
            (left, right)
        };
        let (left_from, left) = self.rows_of(left);
        let (right_from, right) = self.rows_of(right);
        // numbers and texts have no order here: compared as text, "9" would be above "10"
        let number = |v: &Val| {
            matches!(
                v,
                Val::Scalar {
                    ty: Ty::Number | Ty::Exact | Ty::Bool,
                    ..
                }
            )
        };
        if !matches!(op, Op::Eq | Op::Neq | Op::Like | Op::NotLike)
            && number(&left) != number(&right)
        {
            return Ok(self.undecided());
        }
        let there = match (&left, &right) {
            (Val::Scalar { sql: left, .. }, Val::Scalar { sql: right, .. }) if in_pairs_only => {
                Some(format!("{left} IS NOT NULL AND {right} IS NOT NULL"))
            }
            _ => None,
        };
        let mut condition = self.compare_scalars(left, op, right)?;
        if let Some(there) = there {
            condition = format!("{there} AND {condition}");
        }
        let from = format!("{left_from}, {right_from}");
        Ok(if any {
            format!("EXISTS (SELECT 1 FROM {from} WHERE {condition})")
        } else {
            format!("NOT EXISTS (SELECT 1 FROM {from} WHERE ({condition}) IS NOT TRUE)")
        })
    }

    /// A list on its own as a JSONB array.
    fn list_array(&mut self, list: Val) -> String {
        match list {
            Val::Multi { source, .. } => source,
            Val::List(json) => format!("({})::jsonb", self.params.push(json)),
            Val::Set { rows, .. } => format!(
                "(SELECT COALESCE(jsonb_agg(v) FILTER (WHERE v <> ''), '[]'::jsonb) FROM ({rows}) AS __x)"
            ),
            _ => unreachable!("not a list"),
        }
    }

    /// The `FROM` item and the element of a list compared with another: an empty one has a
    /// single missing item.
    fn rows_of(&mut self, list: Val) -> (String, Val) {
        let source = match list {
            Val::Multi { source, .. } => source,
            Val::List(json) => format!("({})::jsonb", self.params.push(json)),
            set => return self.set_of(&set).expect("a list"),
        };
        self.aliases += 1;
        let alias = format!("__e{}", self.aliases);
        let from = format!(
            "jsonb_array_elements_text(CASE WHEN jsonb_array_length({source}) = 0 THEN '[null]'::jsonb ELSE {source} END) AS {alias}(v)"
        );
        let item = Val::Scalar {
            sql: format!("{alias}.v"),
            ty: Ty::Text,
            nullable: true,
        };
        (from, item)
    }

    /// The `FROM` item and the element of a multi-valued operand, `None` for scalars.
    fn set_of(&mut self, val: &Val) -> Option<(String, Val)> {
        let source = match val {
            Val::Multi { source, .. } => source.clone(),
            Val::List(json) => format!("({})::jsonb", self.params.push(json.clone())),
            Val::Set { rows, ty, .. } => {
                self.aliases += 1;
                let alias = format!("__e{}", self.aliases);
                // no related records behave like a single NULL value
                let sql = format!("{alias}.v");
                if self.filled_dates.contains(rows) {
                    self.filled_dates.push(sql.clone());
                }
                if rows.starts_with(TIMES) {
                    self.times.push(sql.clone());
                }
                // (`there` tells the placeholder from a related record's empty value)
                self.presence.push((sql.clone(), format!("{alias}.there")));
                let from = format!(
                    "(SELECT v, TRUE FROM ({rows}) AS __x UNION ALL SELECT NULL, FALSE WHERE NOT EXISTS ({rows})) AS {alias}(v, there)"
                );
                // each item compares as the case-insensitive field it reads
                if self
                    .ignoring_case
                    .iter()
                    .any(|column| rows.contains(column))
                {
                    self.ignoring_case.push(sql.clone());
                }
                let item = Val::Scalar {
                    sql,
                    ty: *ty,
                    nullable: true,
                };
                return Some((from, item));
            }
            _ => return None,
        };
        self.aliases += 1;
        let alias = format!("__e{}", self.aliases);
        // an empty list behaves like [""] (so "tags = ''" matches empty lists)
        let from = format!(
            "jsonb_array_elements_text(CASE WHEN jsonb_array_length({source}) = 0 THEN '[\"\"]'::jsonb ELSE {source} END) AS {alias}(v)"
        );
        let item = Val::Scalar {
            sql: format!("{alias}.v"),
            ty: Ty::Text,
            nullable: false,
        };
        Some((from, item))
    }

    #[allow(clippy::too_many_arguments)]
    fn compare_items(
        &mut self,
        from: String,
        item: Val,
        op: Op,
        any: bool,
        other: Val,
        items_on_right: bool,
    ) -> Result<String, CompileError> {
        let condition = match (&other, op) {
            // "= null" means empty: a missing related record or an empty string
            (Val::Null, Op::Eq) => self.is_empty(&item),
            (Val::Null, Op::Neq) => format!("NOT {}", self.is_empty(&item)),
            _ => {
                // (releases up to 2.8.1 read a missing value as empty text)
                let other = match other {
                    Val::Null => Val::Lit(Lit::Text(String::new())),
                    v => v,
                };
                if items_on_right {
                    self.compare_scalars(other, op, item)?
                } else {
                    self.compare_scalars(item, op, other)?
                }
            }
        };
        Ok(if any {
            format!("EXISTS (SELECT 1 FROM {from} WHERE {condition})")
        } else {
            format!("NOT EXISTS (SELECT 1 FROM {from} WHERE ({condition}) IS NOT TRUE)")
        })
    }

    fn compare_scalars(&mut self, left: Val, op: Op, right: Val) -> Result<String, CompileError> {
        if self.reading == Reading::Previous {
            return self.compare_values(left, op, right);
        }
        if op != Op::Neq {
            let required = self.required_rows(&left, op, &right);
            let compared = self.compare_values(left, op, right)?;
            return Ok(with_rows(required, compared));
        }
        // the list of a lookup without a row has no items: its length differs from no zero
        let counted = |val: Val| match val {
            Val::Scalar { sql, ty, nullable } if self.lookup_lengths.contains(&sql) => {
                Val::Scalar {
                    sql: format!("COALESCE({sql}, 0)"),
                    ty,
                    nullable,
                }
            }
            other => other,
        };
        let (left, right) = (counted(left), counted(right));
        // `!= ""` and `!= null` ask for a value, and a record that isn't there has none, also
        // for a column that is never NULL where the record is. (What may be NULL anyway is
        // asked whether it is empty; a JSON key that isn't there differs from "".)
        let empty = |v: &Val| match v {
            Val::Null => true,
            Val::Lit(Lit::Text(text)) => text.is_empty(),
            _ => false,
        };
        let asked = match (&left, &right) {
            (value, other) | (other, value) if empty(other) => Some(value),
            _ => None,
        };
        let there = asked
            .filter(|v| {
                matches!(
                    v,
                    Val::Scalar {
                        nullable: false,
                        ..
                    }
                )
            })
            .and_then(|v| self.there(v));
        let mut required: Vec<String> = there.into_iter().collect();
        required.extend(self.required_rows(&left, op, &right));
        let compared = self.compare_values(left, op, right)?;
        Ok(with_rows(required, compared))
    }

    /// What else must hold for a lookup without a row not to pass: the length of its text is no
    /// number to compare, and its point, which compares as JSON and so differs from "", differs
    /// from no empty value.
    fn required_rows(&self, left: &Val, op: Op, right: &Val) -> Vec<String> {
        let mut required = Vec::new();
        for (value, other) in [(left, right), (right, left)] {
            let (Val::Scalar { sql, .. } | Val::Set { rows: sql, .. }) = value else {
                continue;
            };
            if op != Op::Neq {
                if self.lookup_text_lengths.contains(sql)
                    && let Some(there) = self.there(value)
                {
                    required.push(there);
                }
                continue;
            }
            let Some((_, there)) = self.lookup_points.iter().find(|(read, _)| read == sql) else {
                continue;
            };
            match other {
                Val::Null => required.push(there.clone()),
                Val::Lit(Lit::Text(text)) if text.is_empty() => required.push(there.clone()),
                Val::Scalar { sql, ty, .. } => required.push(format!(
                    "({there} OR COALESCE({}, '') <> '')",
                    scalar_text(sql, *ty)
                )),
                _ => {}
            }
        }
        required
    }

    fn compare_values(&mut self, left: Val, op: Op, right: Val) -> Result<String, CompileError> {
        if matches!(op, Op::Like | Op::NotLike) {
            return self.like(left, op, right);
        }
        let equality = matches!(op, Op::Eq | Op::Neq);
        let previous = self.reading == Reading::Previous;
        let (left, right) = match equality {
            true => (left, right),
            false => (self.no_time(left), self.no_time(right)),
        };

        // an empty value the request gives is no bound, level or limit: nothing is ordered
        // against it (where holding protects, it is ordered as any empty text)
        if !equality && matches!(self.reading, Reading::Rule | Reading::Saving) {
            let (left_of_request, right_of_request) = self.from_request;
            let mut there = Vec::new();
            for (value, other, of_request) in [
                (&left, &right, left_of_request),
                (&right, &left, right_of_request),
            ] {
                let number = matches!(
                    other,
                    Val::Scalar {
                        ty: Ty::Number | Ty::Exact | Ty::Bool,
                        ..
                    } | Val::Lit(Lit::Num(_) | Lit::Bool(_))
                );
                match value {
                    Val::Lit(Lit::Text(text)) if of_request && number && text.is_empty() => {
                        return Ok("FALSE".into());
                    }
                    Val::Scalar { sql, ty, .. } if of_request && number => {
                        there.push(format!("COALESCE({}, '') <> ''", scalar_text(sql, *ty)));
                    }
                    _ => {}
                }
            }
            if !there.is_empty() {
                let checked = std::mem::take(&mut self.from_request);
                let compared = self.compare_scalars(left, op, right)?;
                self.from_request = checked;
                return Ok(format!("({} AND {compared})", there.join(" AND ")));
            }
        }

        // `= ""` asks for no value, as `= null` does: an empty date, or no related record. (A
        // JSON key that holds "" differs from one that isn't there.)
        if equality && !previous {
            let asked = match (&left, &right) {
                (value, Val::Lit(Lit::Text(text))) | (Val::Lit(Lit::Text(text)), value)
                    if text.is_empty() =>
                {
                    matches!(value, Val::Scalar { nullable: true, ty, .. } if *ty != Ty::Dyn)
                        .then_some(value)
                }
                _ => None,
            };
            if let Some(value) = asked {
                return Ok(self.negated_unless(op == Op::Eq, value));
            }
        } else if !previous && let Some(sql) = number_and_text(&left, op, &right) {
            return Ok(sql);
        }

        let (left, right) = match (left, right) {
            // (only releases up to 2.8.1 have a missing value here that isn't `=` or `!=`,
            // which they read as empty text)
            (Val::Null, Val::Null) => {
                let holds = matches!(op, Op::Eq | Op::Lte | Op::Gte);
                return Ok(if holds { "TRUE" } else { "FALSE" }.into());
            }
            (Val::Null, other) | (other, Val::Null) if equality => {
                return Ok(self.negated_unless(op == Op::Eq, &other));
            }
            (Val::Null, other) => (Val::Lit(Lit::Text(String::new())), other),
            (other, Val::Null) => (other, Val::Lit(Lit::Text(String::new()))),
            pair => pair,
        };

        // two empty values are equal, whether they are stored as '' or NULL
        // a value of a record that may not be there (a lookup without a row) is NULL too,
        // however it is read: taken as empty by `!=`, so that it doesn't differ from another
        // empty value
        let may_be_missing = |v: &Val| op == Op::Neq && self.there(v).is_some();
        // (then the other side is taken as empty too: it may be NULL without being marked so,
        // as a column of a view is)
        let missing = may_be_missing(&left) || may_be_missing(&right);
        let may_be_null = match (&left, &right) {
            (
                Val::Scalar {
                    ty: a, nullable: x, ..
                },
                Val::Scalar {
                    ty: b, nullable: y, ..
                },
            ) if equality
                && !self.plain_equality
                && !matches!(self.reading, Reading::Check | Reading::Previous)
                && *a != Ty::Dyn
                && *b != Ty::Dyn
                && (*x || *y || missing) =>
            {
                Some((*x || missing, *y || missing))
            }
            _ => None,
        };
        let empty_date = self.empty_date_below(&left, op, &right);
        let (mut l, mut r, ty) = self.unify(left, right)?;
        if let Some((x, y)) = may_be_null
            && l != NO_NUMBER
            && r != NO_NUMBER
        {
            if ty != Ty::Text {
                let not = if op == Op::Eq { "NOT " } else { "" };
                return Ok(format!("({l} IS {not}DISTINCT FROM {r})"));
            }
            // (only where needed: a plain column can still use its index)
            if x {
                l = format!("COALESCE({l}, '')");
            }
            if y {
                r = format!("COALESCE({r}, '')");
            }
        }
        let sql_op = match op {
            Op::Eq => "=",
            Op::Neq => "IS DISTINCT FROM",
            Op::Lt => "<",
            Op::Lte => "<=",
            Op::Gt => ">",
            Op::Gte => ">=",
            Op::Like | Op::NotLike => unreachable!(),
        };
        // byte order for text (like SQLite), independent of the database collation; a
        // case-insensitive field is ordered by its own. (An operand reads such a field when
        // its SQL contains the column as `alias."name"`, or the item of a set of it as
        // `alias.v`: aliases are unique per query and names are quoted, so one column's SQL
        // isn't part of another's.)
        let ignores_case = self
            .ignoring_case
            .iter()
            .any(|column| l.contains(column) || r.contains(column));
        let collate = if ty == Ty::Text && !matches!(op, Op::Eq | Op::Neq) && !ignores_case {
            " COLLATE \"C\""
        } else {
            ""
        };
        let compared = format!("({l}{collate} {sql_op} {r})");
        Ok(match empty_date {
            Some(empty) => format!("({empty} OR {compared})"),
            None => compared,
        })
    }

    /// The condition under which an ordering comparison with a date holds because one side is
    /// empty: an empty date is below every date, as PocketBase's `""` is. `None` where it
    /// can't be, and in check constraints, which an empty date doesn't break anyway.
    fn empty_date_below(&mut self, left: &Val, op: Op, right: &Val) -> Option<String> {
        let date = |v: &Val| matches!(v, Val::Scalar { ty: Ty::Date, .. } | Val::Lit(Lit::Date(_)));
        if !self.empty_dates_below
            || matches!(self.reading, Reading::Check | Reading::Previous)
            || !(date(left) || date(right))
        {
            return None;
        }
        let (of_left, of_right) = self.from_request;
        let (lesser, greater, lesser_of_request, greater_of_request, or_equal) = match op {
            Op::Lt => (left, right, of_left, of_right, false),
            Op::Lte => (left, right, of_left, of_right, true),
            Op::Gt => (right, left, of_right, of_left, false),
            Op::Gte => (right, left, of_right, of_left, true),
            Op::Eq | Op::Neq | Op::Like | Op::NotLike => return None,
        };
        // (an empty value of the request is no limit)
        if lesser_of_request {
            return None;
        }
        // (a date every record has, or one the filter asks for: the comparison stays a range)
        if let Val::Scalar { sql, .. } = lesser
            && (self.filled_dates.contains(sql) || self.asked_dates.contains(sql))
        {
            return None;
        }
        let empty = self.is_empty(lesser);
        if empty == "FALSE" {
            return None;
        }
        let mut parts = vec![empty];
        // no time at all is not an empty date, and is below nothing
        if let Val::Scalar { sql, .. } = lesser
            && self.no_times.contains(sql)
        {
            parts.push(format!("{sql} IS NOT NULL"));
        }
        if !or_equal || greater_of_request {
            let empty = self.is_empty(greater);
            if empty != "FALSE" {
                parts.push(format!("NOT {empty}"));
            }
        }
        // a related record that isn't there has no date, not an empty one
        parts.extend([lesser, greater].into_iter().filter_map(|v| self.there(v)));
        Some(format!("({})", parts.join(" AND ")))
    }

    /// Whether the record `value` is read from exists, for one that may not.
    fn there(&self, value: &Val) -> Option<String> {
        let Val::Scalar { sql, .. } = value else {
            return None;
        };
        self.presence
            .iter()
            .find(|(read, _)| read == sql)
            .map(|(_, there)| there.clone())
    }

    /// Notes that `val` is read from a record that is only there when `there` holds, `None` for
    /// one that always is.
    fn read_from(&mut self, val: Val, there: Option<String>) -> Val {
        if let (Val::Scalar { sql, .. }, Some(there)) = (&val, there) {
            self.presence.push((sql.clone(), there));
        }
        val
    }

    /// A `strftime()` result without a time as NULL, which is neither ordered nor matched.
    fn no_time(&mut self, val: Val) -> Val {
        if !matches!(&val, Val::Scalar { sql, .. } if self.times.contains(sql)) {
            return val;
        }
        let there = self.there(&val);
        let Val::Scalar { sql, ty, .. } = val else {
            unreachable!("a scalar");
        };
        let sql = format!("NULLIF({sql}, '')");
        self.no_times.push(sql.clone());
        let val = Val::Scalar {
            sql,
            ty,
            nullable: true,
        };
        self.read_from(val, there)
    }

    /// `~` and `!~`. Neither matches a NULL: a related record or JSON key that isn't there.
    fn like(&mut self, left: Val, op: Op, right: Val) -> Result<String, CompileError> {
        let previous = self.reading == Reading::Previous;
        let (left, right) = (self.no_time(left), self.no_time(right));
        let left = self.as_text(left)?;
        let pattern = match right {
            Val::Null if previous => self.params.push("%"),
            Val::Lit(lit) => {
                let raw = lit_text(&lit);
                let pattern = if raw.contains('%') {
                    ending_in_a_whole_escape(raw)
                } else {
                    format!("%{}%", escape_like(&raw))
                };
                self.params.push(pattern)
            }
            v => format!("('%' || {} || '%')", self.as_text(v)?),
        };
        // (ILIKE ignores case by itself, and refuses the collation of a field that does)
        let left = if self.loose_text {
            format!("({left}) COLLATE \"default\"")
        } else {
            left
        };
        if previous && op == Op::NotLike {
            return Ok(format!(
                "(({left} ILIKE {pattern} ESCAPE '\\') IS NOT TRUE)"
            ));
        }
        let not = if op == Op::Like { "" } else { "NOT " };
        Ok(format!("({left} {not}ILIKE {pattern} ESCAPE '\\')"))
    }

    /// Converts both sides to one type. Returns their SQL and the chosen type.
    fn unify(&mut self, left: Val, right: Val) -> Result<(String, String, Ty), CompileError> {
        match (left, right) {
            (Val::Lit(a), Val::Lit(b)) => {
                let ty = match (&a, &b) {
                    (Lit::Num(_), Lit::Num(_)) => Ty::Number,
                    (Lit::Date(_), _) | (_, Lit::Date(_)) => Ty::Date,
                    (Lit::Bool(_), _) | (_, Lit::Bool(_)) => Ty::Bool,
                    _ => Ty::Text,
                };
                if convert(&a, ty).is_some() && convert(&b, ty).is_some() {
                    let l = self.lit_as(&a, ty).expect("convertible");
                    let r = self.lit_as(&b, ty).expect("convertible");
                    Ok((l, r, ty))
                } else {
                    let l = self.params.push(lit_text(&a));
                    let r = self.params.push(lit_text(&b));
                    Ok((l, r, Ty::Text))
                }
            }
            (Val::Scalar { sql, ty, .. }, Val::Lit(lit)) => {
                let (s, l, t) = self.scalar_vs_lit(sql, ty, &lit);
                Ok((s, l, t))
            }
            (Val::Lit(lit), Val::Scalar { sql, ty, .. }) => {
                let (s, l, t) = self.scalar_vs_lit(sql, ty, &lit);
                Ok((l, s, t))
            }
            (Val::Scalar { sql: a, ty: ta, .. }, Val::Scalar { sql: b, ty: tb, .. }) => {
                Ok(match (ta, tb) {
                    (x, y) if x == y => (a, b, if x == Ty::Dyn { Ty::Text } else { x }),
                    (Ty::Number, Ty::Dyn) => (a, to_num(&b), Ty::Number),
                    (Ty::Dyn, Ty::Number) => (to_num(&a), b, Ty::Number),
                    (Ty::Exact, Ty::Number) => (a, float_numeric(&b), Ty::Exact),
                    (Ty::Number, Ty::Exact) => (float_numeric(&a), b, Ty::Exact),
                    (Ty::Exact, Ty::Dyn) => (a, text_numeric(&b), Ty::Exact),
                    (Ty::Dyn, Ty::Exact) => (text_numeric(&a), b, Ty::Exact),
                    _ => (scalar_text(&a, ta), scalar_text(&b, tb), Ty::Text),
                })
            }
            _ => fail("invalid comparison operands"),
        }
    }

    fn scalar_vs_lit(&mut self, sql: String, ty: Ty, lit: &Lit) -> (String, String, Ty) {
        let target = match (ty, lit) {
            (Ty::Dyn, Lit::Num(_)) => Ty::Number,
            (Ty::Dyn, _) => Ty::Text,
            (t, _) => t,
        };
        let column = if ty == Ty::Dyn && target == Ty::Number {
            to_num(&sql)
        } else {
            sql.clone()
        };
        match self.lit_as(lit, target) {
            Some(value) => (column, value, target),
            // an exact number is never ordered as text (`10 <= '5'`)
            None if ty == Ty::Exact => (column, NO_NUMBER.into(), Ty::Exact),
            // the literal can't be converted: compare the text forms
            None => (
                scalar_text(&sql, ty),
                self.params.push(lit_text(lit)),
                Ty::Text,
            ),
        }
    }

    /// SQL for a literal as the given type, `None` if it can't be converted.
    /// Nothing is bound unless the conversion succeeds.
    fn lit_as(&mut self, lit: &Lit, ty: Ty) -> Option<String> {
        Some(match convert(lit, ty)? {
            Converted::Param(value, "") => self.params.push(value),
            Converted::Param(value, cast) => format!("({}){cast}", self.params.push(value)),
            Converted::Inline(sql) => sql.to_string(),
        })
    }

    fn as_text(&mut self, val: Val) -> Result<String, CompileError> {
        match val {
            Val::Lit(lit) => Ok(self.params.push(lit_text(&lit))),
            Val::Scalar { sql, ty, .. } => Ok(scalar_text(&sql, ty)),
            Val::Null => Ok(self.params.push("")),
            Val::Multi { source, .. } => Ok(format!("({source})::text")),
            Val::List(json) => Ok(self.params.push(json)),
            Val::Set { .. } => fail("multi-valued relation paths can't be used here"),
        }
    }

    fn is_empty(&mut self, val: &Val) -> String {
        match val {
            Val::Null => "TRUE".into(),
            Val::Lit(Lit::Text(s)) => if s.is_empty() { "TRUE" } else { "FALSE" }.into(),
            Val::Lit(_) => "FALSE".into(),
            Val::Scalar { sql, ty, nullable } => match (ty, nullable) {
                (Ty::Text | Ty::Dyn, true) => format!("({sql} IS NULL OR {sql} = '')"),
                (Ty::Text | Ty::Dyn, false) => format!("({sql} = '')"),
                (_, true) => format!("({sql} IS NULL)"),
                (_, false) => "FALSE".into(),
            },
            Val::Multi { source, .. } => format!("(jsonb_array_length({source}) = 0)"),
            Val::List(json) => if json == "[]" { "TRUE" } else { "FALSE" }.into(),
            Val::Set { rows, .. } => format!("(NOT EXISTS ({rows}))"),
        }
    }

    /// Whether `value` is empty, or isn't.
    fn negated_unless(&mut self, empty: bool, value: &Val) -> String {
        let sql = self.is_empty(value);
        if empty { sql } else { format!("NOT {sql}") }
    }

    fn operand(&mut self, operand: &Operand) -> Result<Val, CompileError> {
        match operand {
            Operand::Text(s) => Ok(Val::Lit(Lit::Text(s.clone()))),
            Operand::Number(n) => match n.parse::<f64>() {
                Ok(n) if n.is_finite() => Ok(Val::Lit(Lit::Num(n))),
                _ => fail(format!("invalid number {n}")),
            },
            Operand::Ident(ident) => self.ident(ident),
            Operand::Call { name, args } => self.call(name, args),
        }
    }

    fn call(&mut self, name: &str, args: &[Operand]) -> Result<Val, CompileError> {
        // a function reads its arguments as they are, whatever its result is compared with
        let dates_as_text = std::mem::take(&mut self.dates_as_text);
        let val = self.function(name, args);
        self.dates_as_text = dates_as_text;
        val
    }

    fn function(&mut self, name: &str, args: &[Operand]) -> Result<Val, CompileError> {
        match name {
            // the great-circle distance in kilometers (PocketBase's geoDistance)
            "geoDistance" => {
                let [lon1, lat1, lon2, lat2] = args else {
                    return fail("geoDistance() takes 4 arguments: lonA, latA, lonB, latB");
                };
                let mut n = Vec::with_capacity(4);
                let mut there = Vec::new();
                for arg in [lon1, lat1, lon2, lat2] {
                    let val = self.operand(arg)?;
                    there.extend(self.there(&val));
                    n.push(self.number_arg(val, name)?);
                }
                let sql = geo::distance_sql(&n[0], &n[1], &n[2], &n[3]);
                // (NULL for a missing place: an empty relation, or a view's outer join)
                let val = Val::Scalar {
                    sql,
                    ty: Ty::Number,
                    nullable: true,
                };
                let there = (!there.is_empty()).then(|| there.join(" AND "));
                Ok(self.read_from(val, there))
            }
            "fts" => {
                let (vector, query) = self.search(args)?;
                Ok(condition(format!("(({vector}) @@ {query})")))
            }
            "jsonContains" => self.json_contains(args),
            "jsonPath" => self.json_path(args),
            "jsonType" => self.json_type(args),
            "strftime" => self.strftime(args),
            "vectorDistance" => self.vector_distance(args),
            "geoWithin" => self.geo_relation(name, "ST_CoveredBy", false, args),
            "geoIntersects" => self.geo_relation(name, "ST_Intersects", false, args),
            "geoDWithin" => self.geo_relation(name, "ST_DWithin", true, args),
            other => fail(format!("unknown function {other}()")),
        }
    }

    /// `vectorDistance(field, "[...]")`: how far a vector field is from a vector, by the
    /// field's metric.
    fn vector_distance(&mut self, args: &[Operand]) -> Result<Val, CompileError> {
        let [Operand::Ident(name), Operand::Text(vector)] = args else {
            return fail("vectorDistance() takes a vector field and a list of numbers as text");
        };
        let Some((column, o)) = self
            .scope
            .collection
            .vector_field(name, self.scope.allow_hidden)
        else {
            return fail(format!("{name:?} is not a vector field"));
        };
        let literal = o.literal(vector).map_err(CompileError)?;
        let sql = format!(
            "({}.{} {} ({})::vector)",
            self.scope.alias,
            quote_ident(column),
            o.operator().0,
            self.params.push(literal)
        );
        Ok(Val::Scalar {
            sql,
            ty: Ty::Number,
            nullable: true,
        })
    }

    /// `geoWithin(field, "{…}")`, `geoIntersects(…)` and `geoDWithin(field, "{…}", meters)`:
    /// how a geography field lies to a GeoJSON geometry. `within`: the function takes meters.
    fn geo_relation(
        &mut self,
        name: &str,
        function: &str,
        within: bool,
        args: &[Operand],
    ) -> Result<Val, CompileError> {
        let usage = || {
            CompileError(format!(
                "{name}() takes a geography field and GeoJSON as text{}",
                if within { ", and meters" } else { "" }
            ))
        };
        let (field, text, meters) = match args {
            [Operand::Ident(field), Operand::Text(text)] if !within => (field, text, None),
            [
                Operand::Ident(field),
                Operand::Text(text),
                Operand::Number(meters) | Operand::Text(meters),
            ] if within => (field, text, Some(meters)),
            _ => return Err(usage()),
        };
        let column = self
            .scope
            .collection
            .field(field)
            .filter(|f| !f.hidden || self.scope.allow_hidden)
            .filter(|f| matches!(f.kind, FieldKind::Geography(_)))
            .map(|f| format!("{}.{}", self.scope.alias, quote_ident(&f.name)))
            .ok_or_else(|| CompileError(format!("{field:?} is not a geography field")))?;
        let value = serde_json::from_str(text).map_err(|_| usage())?;
        let shape = geo::geometry(&value, "").map_err(CompileError)?;
        let shape = self.params.push(shape.to_string());
        let meters = match meters {
            Some(meters) => {
                let meters = meters.trim().parse::<f64>().ok();
                let meters = meters.filter(|m| *m >= 0.0 && m.is_finite());
                let meters = meters.ok_or_else(usage)?;
                format!(
                    ", ({})::double precision",
                    self.params.push(meters.to_string())
                )
            }
            None => String::new(),
        };
        Ok(Val::Scalar {
            sql: format!("{function}({column}, ({shape})::geometry::geography{meters})"),
            ty: Ty::Bool,
            nullable: true,
        })
    }

    /// `strftime(format, [time-value, modifiers...])`: SQLite's strftime, which PocketBase's
    /// filters expose (`_slonbase.strftime`), with NULL results as `''`. Date fields with the
    /// common formats and modifiers compile to `to_char()` instead, which is much faster.
    fn strftime(&mut self, args: &[Operand]) -> Result<Val, CompileError> {
        let Some(Operand::Text(format_text)) = args.first() else {
            return fail("strftime() takes a format string first");
        };
        if args.len() > 10 {
            return fail("strftime() takes at most 10 arguments");
        }
        let mut modifier_texts = Vec::new();
        for arg in args.iter().skip(2) {
            let Operand::Text(modifier) = arg else {
                return fail("strftime() modifiers must be strings");
            };
            modifier_texts.push(modifier.as_str());
        }
        let format = self.params.push(format_text.clone());
        let modifiers: Vec<String> = modifier_texts
            .iter()
            .map(|m| self.params.push(*m))
            .collect();
        let modifiers = format!("ARRAY[{}]::text[]", modifiers.join(", "));
        // its time value can be 'now', or relative to it
        self.params.mark_time_dependent();
        let now = format!(
            "({})::bigint",
            self.params
                .push(self.scope.request.now.timestamp_millis().to_string())
        );
        let plan = strftime_plan(format_text, &modifier_texts);
        let call = |c: &mut Self, value: &str, ty: Ty| {
            let mut time = scalar_text(value, ty);
            // (strftime() matches patterns, which the collation of a case-insensitive field
            // refuses. The sub-select keeps the collation named here off the result, which would
            // clash with the one a comparison with a number names)
            if c.loose_text && matches!(ty, Ty::Text | Ty::Dyn) {
                time = format!("(SELECT ({time}) COLLATE \"default\")");
            }
            let slow =
                format!("coalesce(_slonbase.strftime({format}, {time}, {modifiers}, {now}), '')");
            match &plan {
                Some(plan) if ty == Ty::Date => c.strftime_fast(plan, value, &slow).unwrap_or(slow),
                _ => slow,
            }
        };
        // (a check constraint, and a rule as old releases read it, take no time as the empty
        // text)
        let as_times = !matches!(self.reading, Reading::Check | Reading::Previous);
        let select = if as_times { TIMES } else { "SELECT " };
        // (of a record that may not be there, neither is what is made of it)
        let mut there = None;
        let (sql, ty) = match args.get(1) {
            None => (self.params.push("now"), Ty::Text),
            Some(Operand::Call { .. }) => {
                return fail("strftime() takes a date, a number or a field as its time value");
            }
            Some(arg) => match self.operand(arg)? {
                // of a value that isn't there, there is none
                Val::Null if self.reading != Reading::Previous => return Ok(Val::Null),
                Val::Null => ("NULL::text".to_string(), Ty::Text),
                // booleans are 1 and 0 to SQLite
                Val::Lit(Lit::Bool(b)) => (self.params.push(if b { "1" } else { "0" }), Ty::Text),
                Val::Lit(lit) => (self.params.push(lit_text(&lit)), Ty::Text),
                val @ Val::Scalar { .. } => {
                    there = self.there(&val);
                    match val {
                        Val::Scalar {
                            sql, ty: Ty::Bool, ..
                        } => (
                            format!("(CASE WHEN {sql} THEN '1' WHEN NOT {sql} THEN '0' END)"),
                            Ty::Text,
                        ),
                        Val::Scalar { sql, ty, .. } => (sql, ty),
                        _ => unreachable!("a scalar"),
                    }
                }
                // multi-valued: each value, as a multi-valued result
                Val::Set {
                    rows, ty, request, ..
                } => {
                    let v = call(self, "__s.v", ty);
                    return Ok(Val::Set {
                        rows: format!("{select}{v} AS v FROM ({rows}) AS __s"),
                        ty: Ty::Text,
                        within: None,
                        bare: false,
                        request,
                    });
                }
                Val::Multi { source, .. } => {
                    let v = call(self, "__s.v", Ty::Text);
                    return Ok(Val::Set {
                        rows: format!(
                            "{select}{v} AS v FROM jsonb_array_elements_text({source}) AS __s(v)"
                        ),
                        ty: Ty::Text,
                        within: None,
                        bare: false,
                        request: false,
                    });
                }
                Val::List(json) => {
                    let json = self.params.push(json);
                    let v = call(self, "__s.v", Ty::Text);
                    return Ok(Val::Set {
                        rows: format!(
                            "{select}{v} AS v FROM jsonb_array_elements_text(({json})::jsonb) AS __s(v)"
                        ),
                        ty: Ty::Text,
                        within: None,
                        bare: false,
                        request: true,
                    });
                }
            },
        };
        let result = call(self, &sql, ty);
        if as_times {
            self.times.push(result.clone());
        }
        let val = Val::Scalar {
            sql: result,
            ty: Ty::Text,
            nullable: false,
        };
        Ok(self.read_from(val, there))
    }

    /// `strftime()` of a date column with `to_char()`. Every intermediate time must be within
    /// years 2-9999, where PostgreSQL's calendar and SQLite's agree; `slow` handles the rest.
    /// None when the SQL would be more than [`STRFTIME_FAST_SQL`] has left.
    fn strftime_fast(&mut self, plan: &StrftimePlan, column: &str, slow: &str) -> Option<String> {
        let left = STRFTIME_FAST_SQL.saturating_sub(self.params.2);
        let params = self.params.0.len();
        let mut times = vec![format!(
            "date_trunc('milliseconds', ({column}) AT TIME ZONE 'UTC')"
        )];
        for shift in &plan.shifts {
            let x = times.last().unwrap();
            times.push(match shift {
                StrftimeShift::By(n, unit) => format!("({x} + interval '{n} {unit}')"),
                // SQLite's month arithmetic: days past the month's end overflow into the next
                StrftimeShift::Months(n) => format!(
                    "(date_trunc('month', {x}) + interval '{n} months' + ({x} - date_trunc('month', {x})))"
                ),
                StrftimeShift::StartOf(unit) => format!("date_trunc('{unit}', {x})"),
                StrftimeShift::Weekday(n) => format!(
                    "({x} + ((({n} - extract(dow FROM {x})::int) + 7) % 7) * interval '1 day')"
                ),
            });
        }
        let x = times.last().unwrap().clone();
        if x.len() > left {
            return None;
        }
        let mut out = Vec::new();
        let mut pattern = String::new();
        for piece in &plan.pieces {
            match piece {
                StrftimePiece::Pattern(p) => {
                    // keep adjacent patterns apart ("ID" "DDD" isn't "IDDD")
                    if !pattern.is_empty() && !pattern.ends_with('"') {
                        pattern.push_str("\"\"");
                    }
                    pattern.push_str(p);
                }
                StrftimePiece::Literal(text) => {
                    pattern.push('"');
                    for c in text.chars() {
                        if c == '"' || c == '\\' {
                            pattern.push('\\');
                        }
                        pattern.push(c);
                    }
                    pattern.push('"');
                }
                StrftimePiece::Expr(expr) => {
                    if !pattern.is_empty() {
                        let p = self.params.push(std::mem::take(&mut pattern));
                        out.push(format!("to_char({x}, {p})"));
                    }
                    out.push(expr(&x));
                    // (each computed code writes the time again, so a long format is
                    // given up on before it is all written)
                    if out.iter().map(String::len).sum::<usize>() > left {
                        self.params.0.truncate(params);
                        return None;
                    }
                }
            }
        }
        if !pattern.is_empty() {
            let p = self.params.push(pattern);
            out.push(format!("to_char({x}, {p})"));
        }
        let fast = if out.is_empty() {
            "''".to_string()
        } else {
            out.join(" || ")
        };
        // each time is checked before the next is computed, so none can overflow
        let mut result = fast;
        for t in times.iter().rev() {
            result = format!(
                "CASE WHEN {t} >= '0002-01-01' AND {t} < '10000-01-01' THEN {result} ELSE {slow} END"
            );
        }
        let result = format!("CASE WHEN ({column}) IS NULL THEN '' ELSE {result} END");
        if result.len() > left {
            self.params.0.truncate(params);
            return None;
        }
        self.params.2 += result.len();
        Some(result)
    }

    fn number_arg(&mut self, val: Val, function: &str) -> Result<String, CompileError> {
        let literal = match &val {
            Val::Lit(Lit::Num(n)) => Some(*n),
            // (bound as the number read here: a cast refuses a text such as "1e-999", which
            // this reads as 0)
            Val::Lit(Lit::Text(t)) => t.trim().parse().ok().filter(|n: &f64| n.is_finite()),
            _ => None,
        };
        if let Some(n) = literal {
            let param = self.params.push(n.to_string());
            return Ok(format!("({param})::double precision"));
        }
        match val {
            Val::Scalar {
                sql,
                ty: Ty::Number,
                ..
            } => Ok(sql),
            Val::Scalar {
                sql, ty: Ty::Exact, ..
            } => Ok(format!("({sql})::double precision")),
            Val::Scalar {
                sql, ty: Ty::Dyn, ..
            } => Ok(to_num(&sql)),
            _ => fail(format!("{function}() arguments must be numbers")),
        }
    }

    fn ident(&mut self, ident: &str) -> Result<Val, CompileError> {
        if let Some(rest) = ident.strip_prefix("@collection.") {
            return self.collection_value(rest);
        }
        let (path, modifier) = match ident.split_once(':') {
            Some((path, modifier)) => {
                if modifier.contains(':') {
                    return fail(format!("only one modifier is allowed ({ident})"));
                }
                (path, Some(modifier))
            }
            None => (ident, None),
        };

        match path {
            "null" if modifier.is_none() => return Ok(Val::Null),
            "true" if modifier.is_none() => return Ok(Val::Lit(Lit::Bool(true))),
            "false" if modifier.is_none() => return Ok(Val::Lit(Lit::Bool(false))),
            _ => {}
        }

        if let Some(rest) = path.strip_prefix("@request.") {
            return self.request_value(rest, modifier);
        }
        if path.starts_with('@') {
            if modifier.is_some() {
                return fail(format!("modifiers can't be used with {path}"));
            }
            return self.macro_value(path);
        }
        self.field_value(path, modifier)
    }

    /// `@collection.name[:alias].path`: a field of another collection's rows.
    fn collection_value(&mut self, rest: &str) -> Result<Val, CompileError> {
        let (name, alias, path) = collection_ref(rest)?;
        let collection = self
            .scope
            .request
            .registry
            .as_ref()
            .and_then(|r| r.get(name).cloned())
            .or_else(|| {
                (self.scope.collection.name == name || self.scope.collection.id == name)
                    .then(|| std::sync::Arc::new(self.scope.collection.clone()))
            })
            .ok_or_else(|| CompileError(format!("unknown collection {name:?}")))?;
        let sql_alias = match self
            .lookups
            .iter()
            .find(|(key, _, _, _)| *key == format!("{}:{alias}", collection.id))
        {
            Some((_, sql_alias, _, _)) => sql_alias.clone(),
            None => {
                let max = if self.scope.allow_hidden {
                    MAX_LOOKUPS
                } else {
                    MAX_CLIENT_LOOKUPS
                };
                if self.lookups.len() >= max {
                    return fail(format!("at most {max} @collection lookups are allowed"));
                }
                self.aliases += 1;
                let sql_alias = format!("__c{}", self.aliases);
                let on = self
                    .client_rule(&collection, &sql_alias)?
                    .unwrap_or_else(|| "TRUE".into());
                self.lookups.push((
                    format!("{}:{alias}", collection.id),
                    sql_alias.clone(),
                    table_ref(&collection.name),
                    on,
                ));
                sql_alias
            }
        };
        let (path, modifier) = match path.split_once(':') {
            Some((path, modifier)) => (path, Some(modifier)),
            None => (path, None),
        };
        self.field_value_in(&collection, &sql_alias, path, modifier)
    }

    /// Notes how the text of a column compares.
    fn read_text(&mut self, collection: &Collection, field: &Field, column: &str) {
        if field.is_case_insensitive() {
            self.ignoring_case.push(column.to_string());
            self.loose_text = true;
        }
        // (a view's columns have the collations of what it selects from)
        if collection.is_view() {
            self.loose_text = true;
        }
    }

    fn field_value(&mut self, path: &str, modifier: Option<&str>) -> Result<Val, CompileError> {
        let (collection, alias) = (self.scope.collection, self.scope.alias);
        self.field_value_in(collection, alias, path, modifier)
    }

    fn field_value_in(
        &mut self,
        collection: &Collection,
        base_alias: &str,
        path: &str,
        modifier: Option<&str>,
    ) -> Result<Val, CompileError> {
        let mut parts = path.split('.');
        let name = parts.next().unwrap_or_default();
        let rest: Vec<&str> = parts.collect();

        let field = match collection.field(name) {
            Some(f) if !f.is_secret() && (!f.hidden || self.scope.allow_hidden) => f,
            _ => {
                let message = format!("unknown field {name:?}");
                return Err(unusable_field(collection, name, message));
            }
        };
        let column = format!("{base_alias}.{}", quote_ident(&field.name));
        let column = self.visible_column(collection, base_alias, field, column);
        self.read_text(collection, field, &column);
        self.note_filled_date(collection, field, &column);
        // a `@collection` lookup may be without a row
        let row = self
            .lookups
            .iter()
            .any(|l| l.1 == base_alias)
            .then(|| format!("{base_alias}.\"id\" IS NOT NULL"));

        if !rest.is_empty() {
            return match field.kind {
                FieldKind::Json(_) => {
                    if !rest.iter().all(|k| json_key(k)) {
                        return fail(format!("invalid JSON path {path:?}"));
                    }
                    let sql = if self.json_values {
                        json_value(&column, &rest)
                    } else {
                        json_text(&column, &rest)
                    };
                    let val = Val::Scalar {
                        sql,
                        ty: Ty::Dyn,
                        nullable: true,
                    };
                    if row.is_some()
                        && let Val::Scalar { sql, .. } = &val
                    {
                        self.lookup_reads.push(sql.clone());
                    }
                    let val = self.read_from(val, row);
                    self.apply_modifier(val, modifier)
                }
                FieldKind::Relation(_) => {
                    let column = format!("{base_alias}.{}", quote_ident(&field.name));
                    self.relation_path(field, column, &rest, modifier)
                }
                FieldKind::GeoPoint(_) => match rest.as_slice() {
                    [key @ ("lon" | "lat")] => {
                        let val = Val::Scalar {
                            sql: format!("(({column} ->> '{key}')::double precision)"),
                            ty: Ty::Number,
                            nullable: false,
                        };
                        let val = self.read_from(val, row);
                        self.apply_modifier(val, modifier)
                    }
                    _ => fail(format!("{name:?} only has lon and lat")),
                },
                _ => fail(format!("{name:?} has no nested fields")),
            };
        }

        let val = match field.storage() {
            Storage::Multi => {
                return match modifier {
                    None | Some("each") => Ok(Val::Multi {
                        source: column,
                        nullable: self.lookups.iter().any(|l| l.1 == base_alias),
                        bare: modifier.is_none(),
                    }),
                    Some("length") => {
                        let sql = format!("jsonb_array_length({column})");
                        if row.is_some() {
                            self.lookup_lengths.push(sql.clone());
                        }
                        let val = Val::Scalar {
                            sql,
                            ty: Ty::Number,
                            nullable: false,
                        };
                        Ok(self.read_from(val, row))
                    }
                    Some(m) => fail(format!("the :{m} modifier is not supported for {name:?}")),
                };
            }
            Storage::Text => Val::Scalar {
                sql: column,
                ty: Ty::Text,
                nullable: false,
            },
            Storage::Integer | Storage::Decimal => Val::Scalar {
                sql: column,
                ty: Ty::Exact,
                nullable: false,
            },
            Storage::Number => Val::Scalar {
                sql: column,
                ty: Ty::Number,
                nullable: false,
            },
            Storage::Bool => Val::Scalar {
                sql: column,
                ty: Ty::Bool,
                nullable: false,
            },
            // (a lookup without a row has no date at all, not an empty one)
            Storage::Date if self.dates_as_text && modifier.is_none() => {
                let lookup = self.lookups.iter().any(|l| l.1 == base_alias);
                let text = date_text(&column);
                Val::Scalar {
                    sql: if lookup {
                        format!("(CASE WHEN {base_alias}.\"id\" IS NOT NULL THEN {text} END)")
                    } else {
                        text
                    },
                    ty: Ty::Text,
                    nullable: lookup,
                }
            }
            Storage::Date => Val::Scalar {
                sql: column,
                ty: Ty::Date,
                nullable: true,
            },
            Storage::Json => Val::Scalar {
                sql: format!("({column} #>> '{{}}')"),
                ty: Ty::Dyn,
                nullable: true,
            },
            // (as text, which tells whether there is one; distances are vectorDistance()'s)
            Storage::Vector | Storage::Geography => Val::Scalar {
                sql: format!("coalesce(({column})::text, '')"),
                ty: Ty::Text,
                nullable: false,
            },
        };
        if modifier == Some("each") {
            return fail(format!(
                "the :each modifier requires a multi-valued field ({name:?})"
            ));
        }
        if let Some(there) = &row
            && let Val::Scalar { sql, .. } = &val
        {
            self.lookup_reads.push(sql.clone());
            if matches!(field.kind, FieldKind::GeoPoint(_)) {
                self.lookup_points.push((sql.clone(), there.clone()));
            }
        }
        let val = self.read_from(val, row);
        self.apply_modifier(val, modifier)
    }

    /// Whether the field `key` of the caller's auth collection may not be read by this filter:
    /// it is secret, or hidden and the filter is a client's.
    fn auth_field_hidden(&self, collection_id: &str, key: &str) -> bool {
        self.related_collection(collection_id)
            .and_then(|c| c.field(key).cloned())
            .is_some_and(|f| f.is_secret() || (f.hidden && !self.scope.allow_hidden))
    }

    fn related_collection(&self, collection_id: &str) -> Option<std::sync::Arc<Collection>> {
        if collection_id == self.scope.collection.id {
            return Some(std::sync::Arc::new(self.scope.collection.clone()));
        }
        self.scope
            .request
            .registry
            .as_ref()
            .and_then(|r| r.by_id(collection_id).cloned())
    }

    /// `relation.field[.field...]`: a correlated subquery over the related tables. The
    /// result is a scalar when every hop is single-valued, a set otherwise. The related
    /// collections' API rules don't apply (as in PocketBase); hidden fields still do.
    ///
    /// `first_column` is the SQL of the first relation's value (a column, or the caller's
    /// value for `@request.auth` paths).
    fn relation_path(
        &mut self,
        first: &Field,
        first_column: String,
        rest: &[&str],
        modifier: Option<&str>,
    ) -> Result<Val, CompileError> {
        const MAX_HOPS: usize = 6;

        fn target_of(f: &Field) -> String {
            match &f.kind {
                FieldKind::Relation(o) => o.collection_id.clone(),
                _ => String::new(),
            }
        }
        let missing =
            |name: &str| CompileError(format!("the related collection of {name:?} doesn't exist"));

        let mut multi = first.is_multi();
        // whether a relation on the way has many records
        let mut many = multi;
        let mut collection = self
            .related_collection(&target_of(first))
            .ok_or_else(|| missing(&first.name))?;
        self.aliases += 1;
        let mut alias = format!("__r{}", self.aliases);
        let from = format!("{} {alias}", table_ref(&collection.name));
        let mut condition = link(&alias, &first_column, first.is_multi());
        if let Some(rule) = self.client_rule(&collection, &alias)? {
            condition = format!("({condition}) AND ({rule})");
        }
        let mut joins = Vec::new();
        let mut hops = 1;
        // the alias of the lookup the path starts at
        let lookup = self
            .lookups
            .iter()
            .map(|l| l.1.clone())
            .find(|l| first_column.starts_with(&format!("{l}.")));
        let mut point = false;

        let mut i = 0;
        let mut last_is_list = false;
        let mut filled = false;
        let (value, ty) = loop {
            let part = rest[i];
            let last = i == rest.len() - 1;
            let field = match collection.field(part) {
                Some(f) if !f.is_secret() && (!f.hidden || self.scope.allow_hidden) => f.clone(),
                _ => {
                    let message = format!("unknown field {part:?} in {:?}", collection.name);
                    return Err(unusable_field(&collection, part, message));
                }
            };
            let column = format!("{alias}.{}", quote_ident(&field.name));
            let column = self.visible_column(&collection, &alias, &field, column);
            self.read_text(&collection, &field, &column);
            self.note_filled_date(&collection, &field, &column);

            if !last {
                match &field.kind {
                    FieldKind::Relation(_) => {
                        hops += 1;
                        if hops > MAX_HOPS {
                            return fail(format!(
                                "relation paths are limited to {MAX_HOPS} levels"
                            ));
                        }
                        multi |= field.is_multi();
                        many |= field.is_multi();
                        collection = self
                            .related_collection(&target_of(&field))
                            .ok_or_else(|| missing(part))?;
                        self.aliases += 1;
                        let next = format!("__r{}", self.aliases);
                        let mut on = link(&next, &column, field.is_multi());
                        if let Some(rule) = self.client_rule(&collection, &next)? {
                            on = format!("({on}) AND ({rule})");
                        }
                        joins.push(format!(
                            "JOIN {} {next} ON {on}",
                            table_ref(&collection.name)
                        ));
                        alias = next;
                        i += 1;
                        continue;
                    }
                    FieldKind::Json(_) => {
                        let keys = &rest[i + 1..];
                        if !keys.iter().all(|k| json_key(k)) {
                            return fail("invalid JSON path");
                        }
                        let value = if self.json_values {
                            json_value(&column, keys)
                        } else {
                            json_text(&column, keys)
                        };
                        break (value, Ty::Dyn);
                    }
                    // a related record's location: `venue.location.lon`
                    FieldKind::GeoPoint(_) => match &rest[i + 1..] {
                        [key @ ("lon" | "lat")] => {
                            break (
                                format!("(({column} ->> '{key}')::double precision)"),
                                Ty::Number,
                            );
                        }
                        _ => return fail(format!("{part:?} only has lon and lat")),
                    },
                    _ => return fail(format!("{part:?} has no nested fields")),
                }
            }

            point = matches!(field.kind, FieldKind::GeoPoint(_));
            last_is_list = field.storage() == Storage::Multi;
            filled = self.filled_dates.contains(&column);
            break match field.storage() {
                Storage::Date if self.dates_as_text && modifier.is_none() => {
                    (date_text(&column), Ty::Text)
                }
                Storage::Multi => {
                    // the items of a multi-valued field of the related record
                    multi = true;
                    self.aliases += 1;
                    let items = format!("__i{}", self.aliases);
                    // (an empty list is [""], as for the record's own fields in `set_of`: a related
                    // record with none still counts, so that `authors.tags = 'x'` isn't true when
                    // one of the authors has no tags, and `author.tags = ''` matches none)
                    joins.push(format!(
                        "CROSS JOIN LATERAL jsonb_array_elements_text(CASE WHEN jsonb_array_length({column}) = 0 THEN {EMPTY_AS_AN_ITEM} ELSE {column} END) AS {items}(v)"
                    ));
                    (format!("{items}.v"), Ty::Text)
                }
                Storage::Text => (column, Ty::Text),
                Storage::Number => (column, Ty::Number),
                Storage::Integer | Storage::Decimal => (column, Ty::Exact),
                Storage::Bool => (column, Ty::Bool),
                Storage::Date => (column, Ty::Date),
                Storage::Json if self.json_values => (column, Ty::Dyn),
                Storage::Json => (format!("({column} #>> '{{}}')"), Ty::Dyn),
                Storage::Vector | Storage::Geography => {
                    (format!("coalesce(({column})::text, '')"), Ty::Text)
                }
            };
        };

        let rows = format!(
            "SELECT {value} AS v FROM {from} {} WHERE {condition}",
            joins.join(" ")
        );
        if multi {
            if filled {
                self.filled_dates.push(rows.clone());
            }
            if modifier.is_some_and(|m| m != "each") {
                return fail("modifiers are not supported on multi-valued relation paths");
            }
            if point && let Some(lookup) = &lookup {
                let row = format!("{lookup}.\"id\" IS NOT NULL");
                self.lookup_points.push((rows.clone(), row));
            }
            // `relation.id` returns only ids the relation column lists
            let within = (first.is_multi() && rest == ["id"]).then_some(first_column);
            return Ok(Val::Set {
                rows,
                ty,
                within,
                bare: last_is_list && !many && modifier.is_none(),
                request: false,
            });
        }
        let sql = format!("({rows} LIMIT 1)");
        if filled {
            self.filled_dates.push(sql.clone());
        }
        let there = format!("EXISTS (SELECT 1 FROM {sql} AS __r)");
        if lookup.is_some() {
            self.lookup_reads.push(sql.clone());
            if point {
                self.lookup_points.push((sql.clone(), there.clone()));
            }
        }
        let val = Val::Scalar {
            sql,
            ty,
            nullable: true,
        };
        let val = self.read_from(val, Some(there));
        self.apply_modifier(val, modifier)
    }

    fn apply_modifier(&mut self, val: Val, modifier: Option<&str>) -> Result<Val, CompileError> {
        // what may not be there may not be there modified either
        let there = self.there(&val);
        let read_from_lookup =
            matches!(&val, Val::Scalar { sql, .. } if self.lookup_reads.contains(sql));
        let modified = self.modified(val, modifier)?;
        if modifier == Some("length")
            && read_from_lookup
            && let Val::Scalar { sql, .. } = &modified
        {
            self.lookup_text_lengths.push(sql.clone());
        }
        Ok(self.read_from(modified, there))
    }

    fn modified(&mut self, val: Val, modifier: Option<&str>) -> Result<Val, CompileError> {
        match (modifier, val) {
            (None, v) => Ok(v),
            // a value that isn't there stays so
            (Some("lower"), Val::Null) => Ok(Val::Null),
            (
                Some("lower"),
                Val::Scalar {
                    sql,
                    ty: Ty::Text | Ty::Dyn,
                    nullable,
                },
            ) => Ok(Val::Scalar {
                sql: format!("lower({sql})"),
                ty: Ty::Text,
                nullable,
            }),
            (Some("lower"), Val::Lit(Lit::Text(s))) => Ok(Val::Lit(Lit::Text(s.to_lowercase()))),
            (
                Some("length"),
                Val::Scalar {
                    sql,
                    ty: Ty::Text | Ty::Dyn,
                    ..
                },
            ) => Ok(Val::Scalar {
                sql: format!("COALESCE(char_length({sql}), 0)"),
                ty: Ty::Number,
                nullable: false,
            }),
            (Some(m), _) => fail(format!("the :{m} modifier is not supported here")),
        }
    }

    fn request_value(&mut self, path: &str, modifier: Option<&str>) -> Result<Val, CompileError> {
        let req = self.scope.request;
        let (section, key) = match path.split_once('.') {
            Some((s, k)) => (s, Some(k)),
            None => (path, None),
        };

        let val = match (section, key) {
            ("method", None) => Val::Lit(Lit::Text(req.method.clone())),
            ("context", None) => Val::Lit(Lit::Text(req.context.as_str().into())),
            // (never read as a missing field, which is empty: an empty value admits)
            ("auth", Some(key)) if self.is_auth_back_relation(key) => {
                return Err(back_relation(key.split('.').next().unwrap_or_default()));
            }
            ("auth", Some(key)) if key.contains('.') => return self.auth_path(key, modifier),
            ("auth", Some(key)) => {
                match &req.auth {
                    None => Val::Null,
                    Some(auth) => match key {
                        "id" => Val::Lit(Lit::Text(auth.id.clone())),
                        "collectionId" => Val::Lit(Lit::Text(auth.collection_id.clone())),
                        "collectionName" => Val::Lit(Lit::Text(auth.collection_name.clone())),
                        // secrets are never exposed to rules
                        "password" | "tokenKey" => Val::Null,
                        // nor are the other secret fields (a custom password field), or, to a
                        // client's filter, the hidden ones: a filter on them would tell their
                        // value, one prefix at a time
                        _ if self.auth_field_hidden(&auth.collection_id, key) => Val::Null,
                        _ => json_val(auth.values.get(key)),
                    },
                }
            }
            ("query", Some(key)) => text_or_null(req.query.get(key)),
            ("headers", Some(key)) => text_or_null(req.headers.get(&key.to_ascii_lowercase())),
            ("body", Some(key)) => {
                if self.reading != Reading::Previous
                    && let Some(val) = self.body_path(key, modifier)?
                {
                    return Ok(val);
                }
                let mut parts = key.split('.');
                let first = parts.next().unwrap_or_default();
                let mut value = req.body.get(first);
                for part in parts {
                    value = value.and_then(|v| v.get(part));
                }
                match modifier {
                    Some("isset") => return Ok(Val::Lit(Lit::Bool(value.is_some()))),
                    Some("length") => {
                        // an empty text is neither nothing nor something: no comparison with
                        // its length holds, so that `:length > 0` doesn't take it for a value
                        // and `:length = 0` doesn't take it as not sent
                        if self.reading != Reading::Previous
                            && matches!(value, Some(Value::String(s)) if s.is_empty())
                        {
                            self.unreadable = true;
                            return Ok(Val::Null);
                        }
                        let len = match value {
                            Some(Value::Array(items)) => items.len(),
                            Some(Value::Null) | None => 0,
                            Some(_) => 1,
                        };
                        return Ok(Val::Lit(Lit::Num(len as f64)));
                    }
                    _ => {}
                }
                match (value, self.exact_field(first)) {
                    (Some(raw), Some(field)) if key == first => self.exact_body(&field, raw),
                    _ => json_val(value),
                }
            }
            _ => return fail(format!("unknown request field @request.{path}")),
        };

        if matches!(modifier, Some("isset") | Some("length")) {
            return fail(format!(
                "the :{} modifier can only be used with @request.body",
                modifier.unwrap()
            ));
        }
        self.apply_modifier(val, modifier)
    }

    /// Whether an `@request.auth` path starts with a back-relation: a name written as one that
    /// leads back to the caller's collection, or that no auth collection has a field for.
    fn is_auth_back_relation(&self, key: &str) -> bool {
        let name = key.split('.').next().unwrap_or_default();
        let Some((source, via)) = back_relation_parts(name) else {
            return false;
        };
        let registry = self.scope.request.registry.as_deref();
        if let Some(auth) = &self.scope.request.auth {
            let own = self.related_collection(&auth.collection_id);
            if auth.values.contains_key(name) || own.is_some_and(|c| c.field(name).is_some()) {
                return false;
            }
            if self.leads_back(source, via, &auth.collection_id) {
                return true;
            }
        }
        // the auth collections, the one whose rule this is as it is now
        let own = self.scope.collection;
        let others = registry.map(|r| r.all()).unwrap_or_default();
        let auths = others
            .iter()
            .map(|c| c.as_ref())
            .filter(|c| c.id != own.id)
            .chain([own])
            .filter(|c| c.is_auth());
        // a rule being saved has no caller: it is refused if it would be for one of them
        if self.scope.request.auth.is_none()
            && self.reading == Reading::Saving
            && auths
                .clone()
                .any(|c| c.field(name).is_none() && self.leads_back(source, via, &c.id))
        {
            return true;
        }
        !auths.into_iter().any(|c| c.field(name).is_some())
    }

    /// Whether `source.via` is a relation to the collection `target`.
    fn leads_back(&self, source: &str, via: &str, target: &str) -> bool {
        let own = self.scope.collection;
        let source = if source == own.name {
            Some(own)
        } else {
            let registry = self.scope.request.registry.as_deref();
            registry.and_then(|r| r.get(source)).map(|c| c.as_ref())
        };
        source
            .and_then(|c| c.field(via))
            .is_some_and(|f| matches!(&f.kind, FieldKind::Relation(o) if o.collection_id == target))
    }

    /// `@request.auth.relation.field[...]` (and `@request.auth.json.key`): the caller's
    /// relation values, joined like a record's relation path. A guest, or a caller whose
    /// collection doesn't have the field, gets null. Without a caller (a rule being saved),
    /// the path is checked against every auth collection that has the field.
    fn auth_path(&mut self, key: &str, modifier: Option<&str>) -> Result<Val, CompileError> {
        let (first, rest) = key.split_once('.').expect("a path");
        let rest: Vec<&str> = rest.split('.').collect();
        let allow_hidden = self.scope.allow_hidden;
        let usable = |c: &Collection| {
            c.field(first)
                .filter(|f| !f.is_secret() && (!f.hidden || allow_hidden))
                .cloned()
        };
        // the path is checked against every auth collection that has the field: all of it
        // when there is no caller, and for back-relations whoever the caller is
        let auth = self.scope.request.auth.clone();
        let registry = self.scope.request.registry.clone();
        let checked = self.params.0.len();
        for c in registry
            .iter()
            .flat_map(|r| r.all().iter())
            .filter(|c| c.is_auth())
        {
            if let Some(field) = usable(c)
                && let Err(err) = self.auth_field_path(&field, None, &rest, modifier)
                && (auth.is_none() || err.is_back_relation())
            {
                return Err(err);
            }
        }
        self.params.0.truncate(checked);
        let Some(auth) = auth else {
            return Ok(Val::Null);
        };
        let field = self
            .related_collection(&auth.collection_id)
            .and_then(|c| usable(&c));
        match field {
            Some(field) => Ok(self
                .auth_field_path(&field, auth.values.get(first), &rest, modifier)?
                .of_request()),
            None => Ok(Val::Null),
        }
    }

    /// `@request.body.relation.field[...]`: the submitted ids, followed like the caller's in
    /// [`Self::auth_path`]. `None` when `key` isn't a path through a relation field. A relation
    /// that wasn't sent gives null; the path is compiled all the same, so that a rule being
    /// saved has its fields checked. A path that can't be followed, or has a modifier that
    /// can't be applied to it (`:length` and `:isset` read the request alone), is refused when
    /// a rule is saved; a stored rule's comparison with it doesn't hold.
    fn body_path(
        &mut self,
        key: &str,
        modifier: Option<&str>,
    ) -> Result<Option<Val>, CompileError> {
        let Some((first, rest)) = key.split_once('.') else {
            return Ok(None);
        };
        let Some(field) = self.scope.collection.field(first).filter(|f| {
            matches!(f.kind, FieldKind::Relation(_))
                && !f.is_secret()
                && (!f.hidden || self.scope.allow_hidden)
        }) else {
            return Ok(None);
        };
        let field = field.clone();
        let rest: Vec<&str> = rest.split('.').collect();
        // (the body has the field under its own name, however the rule writes it)
        let sent = self
            .scope
            .request
            .body
            .get(&field.name)
            .filter(|v| !v.is_null());
        // as the write stores it (a value the field refuses fails the write anyway)
        let stored = sent.and_then(|v| values::normalize(&field, v).ok());
        let checked = self.params.0.len();
        let mut val = self.auth_field_path(&field, stored.as_ref(), &rest, None);
        if let Some(m) = modifier
            && !val.as_ref().is_err_and(CompileError::is_back_relation)
        {
            val = fail(format!(
                "the :{m} modifier can't be used on @request.body.{key}"
            ));
        }
        let val = match val {
            Ok(val) => val,
            // (a back-relation refuses the request, as anywhere else)
            Err(err) if self.reading == Reading::Saving || err.is_back_relation() => {
                return Err(err);
            }
            Err(_) => {
                self.params.0.truncate(checked);
                self.unreadable = true;
                return Ok(Some(Val::Null));
            }
        };
        if sent.is_none() {
            self.params.0.truncate(checked);
            return Ok(Some(Val::Null));
        }
        Ok(Some(val.of_request()))
    }

    fn auth_field_path(
        &mut self,
        field: &Field,
        value: Option<&Value>,
        rest: &[&str],
        modifier: Option<&str>,
    ) -> Result<Val, CompileError> {
        match &field.kind {
            FieldKind::Relation(_) => {
                let first = if field.is_multi() {
                    let ids = match value {
                        Some(v @ Value::Array(_)) => v.to_string(),
                        _ => "[]".into(),
                    };
                    format!("({})::jsonb", self.params.push(ids))
                } else {
                    let id = value.and_then(Value::as_str).unwrap_or_default();
                    self.params.push(id.to_string())
                };
                self.relation_path(field, first, rest, modifier)
            }
            FieldKind::Json(_) => {
                let mut value = value;
                for key in rest {
                    value = value.and_then(|v| v.get(key));
                }
                let val = json_val(value);
                self.apply_modifier(val, modifier)
            }
            // the signed-in record's location: `@request.auth.home.lat`
            FieldKind::GeoPoint(_) => match rest {
                [key @ ("lon" | "lat")] => {
                    let number = value
                        .and_then(|v| v.get(*key))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let val = json_val(Some(&serde_json::json!(number)));
                    self.apply_modifier(val, modifier)
                }
                _ => fail(format!("{:?} only has lon and lat", field.name)),
            },
            _ => fail(format!("{:?} has no nested fields", field.name)),
        }
    }

    /// The collection's field `name` if it is a number stored exactly.
    fn exact_field(&self, name: &str) -> Option<Field> {
        self.scope
            .collection
            .field(name)
            .filter(|f| f.storage().is_exact())
            .cloned()
    }

    /// A submitted value of an exact field as the number it is stored as (`null` and `""` as
    /// 0), however it was sent: `10`, `"10"` and `true` alike, and an integer with every digit.
    /// A value the field refuses (so the write fails) is still compared as a number if it is
    /// one; anything else matches no comparison. Never compared as text.
    fn exact_body(&mut self, field: &Field, raw: &Value) -> Val {
        let text = match values::normalize(field, raw) {
            Ok(Value::String(s)) => s,
            Ok(normalized) => normalized.to_string(),
            Err(_) => match raw {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            },
        };
        let sql = self
            .lit_as(&Lit::Text(text), Ty::Exact)
            .unwrap_or_else(|| NO_NUMBER.into());
        Val::Scalar {
            sql,
            ty: Ty::Exact,
            nullable: false,
        }
    }

    fn macro_value(&mut self, name: &str) -> Result<Val, CompileError> {
        self.params.mark_time_dependent();
        let now = self.scope.request.now;
        let day_start = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
        let month_start = NaiveDate::from_ymd_opt(now.year(), now.month(), 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let next_month = if now.month() == 12 {
            NaiveDate::from_ymd_opt(now.year() + 1, 1, 1)
        } else {
            NaiveDate::from_ymd_opt(now.year(), now.month() + 1, 1)
        }
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
        let year_start = NaiveDate::from_ymd_opt(now.year(), 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let next_year = NaiveDate::from_ymd_opt(now.year() + 1, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let ms = Duration::milliseconds(1);

        let lit = match name {
            "@now" => Lit::Date(now),
            "@yesterday" => Lit::Date(now - Duration::days(1)),
            "@tomorrow" => Lit::Date(now + Duration::days(1)),
            "@todayStart" => Lit::Date(day_start),
            "@todayEnd" => Lit::Date(day_start + Duration::days(1) - ms),
            "@monthStart" => Lit::Date(month_start),
            "@monthEnd" => Lit::Date(next_month - ms),
            "@yearStart" => Lit::Date(year_start),
            "@yearEnd" => Lit::Date(next_year - ms),
            "@second" => Lit::Num(now.second().into()),
            "@minute" => Lit::Num(now.minute().into()),
            "@hour" => Lit::Num(now.hour().into()),
            "@weekday" => Lit::Num(now.weekday().num_days_from_sunday().into()),
            "@day" => Lit::Num(now.day().into()),
            "@month" => Lit::Num(now.month().into()),
            "@year" => Lit::Num(now.year().into()),
            _ => return fail(format!("unknown macro {name}")),
        };
        Ok(Val::Lit(lit))
    }
}

enum Converted {
    /// A text parameter and the cast applied to it.
    Param(String, &'static str),
    Inline(&'static str),
}

fn convert(lit: &Lit, ty: Ty) -> Option<Converted> {
    match ty {
        Ty::Text | Ty::Dyn => Some(Converted::Param(lit_text(lit), "")),
        Ty::Number => {
            let n = match lit {
                Lit::Num(n) => *n,
                Lit::Text(s) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite())?,
                Lit::Bool(b) => f64::from(u8::from(*b)),
                Lit::Date(_) => return None,
            };
            Some(Converted::Param(n.to_string(), "::double precision"))
        }
        // as text, so that nothing is rounded: an integer as a bigint, which a bigint column
        // can use its index for
        Ty::Exact => {
            let text = match lit {
                Lit::Num(n) => n.to_string(),
                Lit::Text(s) => s.trim().to_string(),
                Lit::Bool(b) => u8::from(*b).to_string(),
                Lit::Date(_) => return None,
            };
            if text.parse::<i64>().is_ok() {
                return Some(Converted::Param(text, "::bigint"));
            }
            numeric_text(&text).then_some(Converted::Param(text, "::numeric"))
        }
        Ty::Bool => {
            let b = match lit {
                Lit::Bool(b) => *b,
                Lit::Num(n) if *n == 1.0 => true,
                Lit::Num(n) if *n == 0.0 => false,
                Lit::Text(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" => true,
                    "false" | "0" | "" => false,
                    _ => return None,
                },
                _ => return None,
            };
            Some(Converted::Inline(if b { "TRUE" } else { "FALSE" }))
        }
        Ty::Date => {
            let dt = match lit {
                Lit::Date(d) => *d,
                Lit::Text(s) => datetime::parse(s)?,
                _ => return None,
            };
            // (PostgreSQL can't read a year past 9999 as it is written; no date is stored with
            // one, so every date is before it)
            let written = match dt.year() {
                10_000.. => "infinity".to_string(),
                _ => dt.to_rfc3339(),
            };
            Some(Converted::Param(written, "::timestamptz"))
        }
    }
}

/// Whether a JSON path calls a method, such as `.datetime()`.
fn calls_method(path: &str) -> bool {
    // (a comment may stand wherever a space may)
    let mut plain = String::with_capacity(path.len());
    let mut rest = path;
    while let Some((before, after)) = rest.split_once("/*") {
        plain.push_str(before);
        plain.push(' ');
        rest = after.split_once("*/").map_or("", |(_, rest)| rest);
    }
    plain.push_str(rest);
    plain.match_indices('(').any(|(at, _)| {
        let head = plain[..at].trim_end();
        // (letters of a name can be written as escapes: `\u0065`, `\x65`, `\u{65}`)
        let before = head
            .trim_end_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | '\\' | '{' | '}'));
        before.len() < head.len() && before.trim_end().ends_with('.')
    })
}

/// Whether a JSON path names a variable (`$name`, `$1`, `$"name"`): a `$` with a name after it,
/// outside strings, comments and escapes.
fn names_variable(path: &str) -> bool {
    // (a name takes any character that is neither special nor blank)
    let ends_name = |c: char| "?%$.[]{}()|&!=<>@#,*:-+/\\\" \t\n\r\x0c".contains(c);
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => drop(chars.next()),
                        '"' => break,
                        _ => {}
                    }
                }
            }
            // (of a key: an escaped quote starts no string)
            '\\' => drop(chars.next()),
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut star = false;
                for c in chars.by_ref() {
                    if star && c == '/' {
                        break;
                    }
                    star = c == '*';
                }
            }
            '$' if chars.peek().is_some_and(|&n| n == '"' || !ends_name(n)) => return true,
            _ => {}
        }
    }
    false
}

/// Whether the operand is a `jsonPath()` whose path names a variable.
fn calls_with_variable(operand: &Operand) -> bool {
    matches!(operand, Operand::Call { name, args } if name == "jsonPath"
        && matches!(args.get(1), Some(Operand::Text(path)) if names_variable(path)))
}

/// Whether `text` is a number (`-1.5`, `.5`, `2e-3`) that PostgreSQL's `numeric` holds: its
/// digits and exponent are kept far below numeric's limits (131072 digits before the point,
/// 16383 after), beyond which a cast fails.
fn numeric_text(text: &str) -> bool {
    const MAX: usize = 1000;
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (
            m,
            e.parse::<i32>()
                .ok()
                .filter(|e| e.unsigned_abs() as usize <= MAX),
        ),
        None => (text, Some(0)),
    };
    let digits = mantissa.strip_prefix(['+', '-']).unwrap_or(mantissa);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let all_digits = |part: &str| part.len() <= MAX && part.bytes().all(|b| b.is_ascii_digit());
    exponent.is_some()
        && whole.len() + fraction.len() > 0
        && all_digits(whole)
        && all_digits(fraction)
}

/// Joins a related table (`alias`) to a relation column of the previous one.
fn link(alias: &str, relation_column: &str, multi: bool) -> String {
    if multi {
        format!("{alias}.\"id\" IN (SELECT jsonb_array_elements_text({relation_column}))")
    } else {
        format!("{alias}.\"id\" = {relation_column}")
    }
}

/// Whether `key` can be a key of a JSON path: letters, digits and `_`.
pub fn json_key(key: &str) -> bool {
    !key.is_empty() && key.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// The text at a JSON path. The path is written into the SQL, not bound, so that the planner
/// can match it with an expression index, which is built from this too (see
/// [`crate::collections::indexes`]). The keys pass [`json_key`], as the callers have checked;
/// each is quoted, so that a key such as `null` isn't read as a NULL element.
pub fn json_text(column: &str, keys: &[impl AsRef<str>]) -> String {
    format!("({column} #>> {})", path_literal(keys))
}

/// The JSON at a path, written into the SQL like [`json_text`].
fn json_value(column: &str, keys: &[&str]) -> String {
    format!("({column} #> {})", path_literal(keys))
}

/// A JSON path's keys as a `text[]` literal, each quoted.
fn path_literal(keys: &[impl AsRef<str>]) -> String {
    let keys: Vec<String> = keys.iter().map(|k| format!("\"{}\"", k.as_ref())).collect();
    format!("'{{{}}}'::text[]", keys.join(","))
}

/// A boolean a `json*()` function answers with.
fn condition(sql: String) -> Val {
    Val::Scalar {
        sql,
        ty: Ty::Bool,
        nullable: true,
    }
}

/// Whether a JSON value has U+0000 in one of its strings or keys.
fn holds_nul(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains('\0'),
        Value::Array(items) => items.iter().any(holds_nul),
        Value::Object(map) => map.iter().any(|(k, v)| k.contains('\0') || holds_nul(v)),
        _ => false,
    }
}

/// Whether a SQL/JSON path may use `like_regex`. PostgreSQL reads the keyword in any case and
/// with escapes in it (`like\u005fregex`), so the path is read the same way first; a string
/// that only mentions the word counts too.
fn uses_like_regex(path: &str) -> bool {
    let mut plain = String::with_capacity(path.len());
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            plain.push(c.to_ascii_lowercase());
            continue;
        }
        let decoded = match chars.next() {
            Some('u') if chars.next_if_eq(&'{').is_some() => {
                let c = hex_char(&mut chars, 6);
                chars.next_if_eq(&'}');
                c
            }
            Some('u') => hex_char(&mut chars, 4),
            Some('x') => hex_char(&mut chars, 2),
            Some('b' | 'f' | 'n' | 'r' | 't' | 'v') => Some(' '),
            other => other,
        };
        if let Some(c) = decoded {
            plain.push(c.to_ascii_lowercase());
        }
    }
    plain.contains("like_regex")
}

/// The character written with up to `len` hex digits, as in an escape.
fn hex_char(chars: &mut Peekable<Chars>, len: usize) -> Option<char> {
    let mut digits = String::new();
    while digits.len() < len
        && let Some(d) = chars.next_if(char::is_ascii_hexdigit)
    {
        digits.push(d);
    }
    u32::from_str_radix(&digits, 16)
        .ok()
        .and_then(char::from_u32)
}

fn text_or_null(value: Option<&String>) -> Val {
    match value {
        Some(s) => Val::Lit(Lit::Text(s.clone())),
        None => Val::Null,
    }
}

fn json_val(value: Option<&Value>) -> Val {
    match value {
        None | Some(Value::Null) => Val::Null,
        Some(Value::Bool(b)) => Val::Lit(Lit::Bool(*b)),
        Some(Value::Number(n)) => Val::Lit(Lit::Num(n.as_f64().unwrap_or(0.0))),
        Some(Value::String(s)) => Val::Lit(Lit::Text(s.clone())),
        Some(Value::Array(items)) => {
            let texts: Vec<Value> = items
                .iter()
                .map(|v| match v {
                    Value::String(s) => Value::String(s.clone()),
                    other => Value::String(other.to_string()),
                })
                .collect();
            Val::List(Value::Array(texts).to_string())
        }
        Some(obj @ Value::Object(_)) => Val::Lit(Lit::Text(obj.to_string())),
    }
}

/// A `strftime()` that compiles to `to_char()`: its modifiers, then its format.
struct StrftimePlan {
    shifts: Vec<StrftimeShift>,
    pieces: Vec<StrftimePiece>,
}

enum StrftimeShift {
    /// `+N days|hours|minutes|seconds`
    By(i64, &'static str),
    /// `+N months|years`
    Months(i64),
    /// `start of month|year|day`
    StartOf(&'static str),
    /// `weekday N`
    Weekday(i64),
}

enum StrftimePiece {
    /// A `to_char()` pattern.
    Pattern(&'static str),
    Literal(String),
    /// SQL of a time.
    Expr(fn(&str) -> String),
}

/// The `to_char()` form of a `strftime()`, `None` when it needs the full implementation (other
/// modifiers and formats, or shifts that could leave PostgreSQL's range).
fn strftime_plan(format: &str, modifiers: &[&str]) -> Option<StrftimePlan> {
    if modifiers.len() > 3 {
        return None;
    }
    let mut shifts = Vec::new();
    for m in modifiers {
        let m = m.to_ascii_lowercase();
        let shift = match m.as_str() {
            // the server's zone is UTC, and the value isn't a number
            "localtime" | "utc" | "ceiling" => continue,
            "start of month" => StrftimeShift::StartOf("month"),
            "start of year" => StrftimeShift::StartOf("year"),
            "start of day" => StrftimeShift::StartOf("day"),
            _ => {
                if let Some(n) = m.strip_prefix("weekday ") {
                    if !matches!(n.as_bytes(), [b'0'..=b'6']) {
                        return None;
                    }
                    StrftimeShift::Weekday(n.parse().ok()?)
                } else {
                    let (number, unit) = m.split_once(' ')?;
                    let digits = number.strip_prefix(['+', '-']).unwrap_or(number);
                    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    let n: i64 = number.trim_start_matches('+').parse().ok()?;
                    let unit = unit.trim_start_matches(' ');
                    let unit = unit.strip_suffix('s').unwrap_or(unit);
                    // at most ~4,500 years, so no step leaves PostgreSQL's range
                    let (shift, limit) = match unit {
                        "second" => (StrftimeShift::By(n, "seconds"), 140_000_000_000),
                        "minute" => (StrftimeShift::By(n, "minutes"), 2_400_000_000),
                        "hour" => (StrftimeShift::By(n, "hours"), 40_000_000),
                        "day" => (StrftimeShift::By(n, "days"), 1_700_000),
                        "month" => (StrftimeShift::Months(n), 55_000),
                        "year" => (StrftimeShift::Months(n * 12), 4_600),
                        _ => return None,
                    };
                    if n.abs() >= limit {
                        return None;
                    }
                    shift
                }
            }
        };
        shifts.push(shift);
    }

    let mut pieces = Vec::new();
    let mut literal = String::new();
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            literal.push(c);
            continue;
        }
        let piece = match chars.next()? {
            '%' => {
                literal.push('%');
                continue;
            }
            'd' => StrftimePiece::Pattern("DD"),
            'f' => StrftimePiece::Pattern("SS.MS"),
            'F' => StrftimePiece::Pattern("YYYY-MM-DD"),
            'G' => StrftimePiece::Pattern("IYYY"),
            'H' => StrftimePiece::Pattern("HH24"),
            'I' => StrftimePiece::Pattern("HH12"),
            'j' => StrftimePiece::Pattern("DDD"),
            'm' => StrftimePiece::Pattern("MM"),
            'M' => StrftimePiece::Pattern("MI"),
            'p' => StrftimePiece::Pattern("AM"),
            'R' => StrftimePiece::Pattern("HH24:MI"),
            'S' => StrftimePiece::Pattern("SS"),
            'T' => StrftimePiece::Pattern("HH24:MI:SS"),
            'u' => StrftimePiece::Pattern("ID"),
            'V' => StrftimePiece::Pattern("IW"),
            'Y' => StrftimePiece::Pattern("YYYY"),
            'e' => StrftimePiece::Expr(|x| format!("lpad(to_char({x}, 'FMDD'), 2, ' ')")),
            'k' => StrftimePiece::Expr(|x| format!("lpad(to_char({x}, 'FMHH24'), 2, ' ')")),
            'l' => StrftimePiece::Expr(|x| format!("lpad(to_char({x}, 'FMHH12'), 2, ' ')")),
            'P' => StrftimePiece::Expr(|x| format!("lower(to_char({x}, 'AM'))")),
            'g' => StrftimePiece::Expr(|x| format!("right(to_char({x}, 'IYYY'), 2)")),
            's' => StrftimePiece::Expr(|x| format!("floor(extract(epoch FROM {x}))::bigint::text")),
            'w' => StrftimePiece::Expr(|x| format!("extract(dow FROM {x})::int::text")),
            'U' => StrftimePiece::Expr(|x| {
                format!(
                    "lpad(((extract(doy FROM {x})::int + 6 - extract(dow FROM {x})::int) / 7)::text, 2, '0')"
                )
            }),
            'W' => StrftimePiece::Expr(|x| {
                format!(
                    "lpad(((extract(doy FROM {x})::int + 6 - (extract(dow FROM {x})::int + 6) % 7) / 7)::text, 2, '0')"
                )
            }),
            _ => return None,
        };
        if !literal.is_empty() {
            pieces.push(StrftimePiece::Literal(std::mem::take(&mut literal)));
        }
        pieces.push(piece);
    }
    if !literal.is_empty() {
        pieces.push(StrftimePiece::Literal(literal));
    }
    Some(StrftimePlan { shifts, pieces })
}

fn lit_text(lit: &Lit) -> String {
    match lit {
        Lit::Text(s) => s.clone(),
        Lit::Num(n) => n.to_string(),
        Lit::Bool(b) => b.to_string(),
        Lit::Date(d) => datetime::format(d),
    }
}

/// A date column as the API returns it, empty when it has no date.
fn date_text(column: &str) -> String {
    format!("COALESCE({}, '')", datetime::sql_format(column))
}

/// What an empty list of a related record is read as, on a relation path: a single empty text.
const EMPTY_AS_AN_ITEM: &str = "'[\"\"]'::jsonb";

/// A path through relations whose related records' empty lists give a NULL item instead.
fn without_empty_items(list: Val) -> Val {
    match list {
        Val::Set {
            rows,
            ty,
            within,
            bare,
            request,
        } => Val::Set {
            rows: rows.replace(EMPTY_AS_AN_ITEM, "'[null]'::jsonb"),
            ty,
            within,
            bare,
            request,
        },
        other => other,
    }
}

/// Whether what the operand reads is the request's.
fn of_request(operand: &Operand) -> bool {
    match operand {
        Operand::Ident(ident) => ident.starts_with("@request."),
        Operand::Call { args, .. } => args.iter().any(of_request),
        _ => false,
    }
}

/// Ordering between a number (or bool) column and a text that isn't a number: the number is
/// the lower, as in PocketBase. `None` for any other pair: two values of the request compare
/// as text, so that an empty one doesn't pass a minimum. (Exact numbers are never ordered against a
/// text: see [`NO_NUMBER`].)
fn number_and_text(left: &Val, op: Op, right: &Val) -> Option<String> {
    let text = |v: &Val| match v {
        Val::Lit(Lit::Text(s)) => Some(s.trim().to_ascii_lowercase()),
        _ => None,
    };
    let (number, text, number_first) = match (text(left), text(right)) {
        (None, Some(text)) => (left, text, true),
        (Some(text), None) => (right, text, false),
        _ => return None,
    };
    let (column, boolean) = match number {
        Val::Scalar {
            sql, ty: Ty::Bool, ..
        } => (sql, true),
        Val::Scalar {
            sql,
            ty: Ty::Number,
            ..
        } => (sql, false),
        _ => return None,
    };
    if text.parse::<f64>().is_ok_and(f64::is_finite)
        || (boolean && matches!(text.as_str(), "true" | "false"))
    {
        return None;
    }
    let holds = number_first == matches!(op, Op::Lt | Op::Lte);
    Some(if holds {
        format!("({column} IS NOT NULL)")
    } else {
        "FALSE".into()
    })
}

/// `compared`, holding only where the records of `required` are there.
fn with_rows(required: Vec<String>, compared: String) -> String {
    match required.is_empty() {
        true => compared,
        false => format!("({} AND {compared})", required.join(" AND ")),
    }
}

fn scalar_text(sql: &str, ty: Ty) -> String {
    match ty {
        Ty::Text | Ty::Dyn => sql.to_string(),
        Ty::Number | Ty::Exact | Ty::Bool => format!("({sql})::text"),
        Ty::Date => datetime::sql_format(sql),
    }
}

fn to_num(sql: &str) -> String {
    format!("_slonbase.to_num({sql})")
}

/// A double as an exact number, through its text: that keeps every digit the double holds,
/// where a cast to `numeric` keeps 15.
fn float_numeric(sql: &str) -> String {
    format!("({sql})::text::numeric")
}

/// A text as an exact number, NULL when it isn't a number (`to_num` without the double, which
/// would round it). As in [`numeric_text`], the digits and the exponent are kept far below
/// numeric's limits, so that the cast can't fail.
fn text_numeric(sql: &str) -> String {
    // (the spaces a cast takes: `\s` also matches ones it refuses)
    let pattern =
        r"^[ \t\n\r\f\v]*[-+]?([0-9]+(\.[0-9]*)?|\.[0-9]+)([eE][-+]?[0-9]{1,3})?[ \t\n\r\f\v]*$";
    format!(
        "(CASE WHEN length({sql}) <= 1000 AND ({sql}) COLLATE \"C\" ~ '{pattern}' THEN ({sql})::numeric END)"
    )
}

/// A `LIKE` pattern that doesn't end in the middle of an escape, which PostgreSQL refuses: a
/// backslash left over at its end is taken as one.
fn ending_in_a_whole_escape(mut pattern: String) -> String {
    if pattern.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1 {
        pattern.push('\\');
    }
    pattern
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::model::*;
    use crate::filter::parse;

    #[test]
    fn numeric_text_is_what_numeric_holds() {
        for text in [
            "0", "-1.5", "+.5", "5.", "2e-3", "1E+3", "1e1000", "1e-1000",
        ] {
            assert!(numeric_text(text), "{text}");
        }
        let long = "9".repeat(1001);
        for text in [
            "", ".", "-", "e5", "1e", "1e-20000", "1e1001", "1.2.3", "0x10", "NaN",
        ] {
            assert!(!numeric_text(text), "{text}");
        }
        assert!(!numeric_text(&long));
    }

    fn collection() -> Collection {
        serde_json::from_value(serde_json::json!({
            "id": "pbc_test",
            "name": "posts",
            "fields": [
                default_id_field(),
                { "id": "f1", "name": "title", "type": "text" },
                { "id": "f2", "name": "views", "type": "number" },
                { "id": "f3", "name": "active", "type": "bool" },
                { "id": "f4", "name": "published", "type": "date" },
                { "id": "f5", "name": "tags", "type": "select", "values": ["a", "b"], "maxSelect": 3 },
                { "id": "f6", "name": "meta", "type": "json" },
                { "id": "f7", "name": "secret", "type": "text", "hidden": true }
            ]
        }))
        .unwrap()
    }

    fn compile_str(
        filter: &str,
        allow_hidden: bool,
    ) -> Result<(String, Vec<Option<String>>), CompileError> {
        let c = collection();
        let mut req = RequestInfo::new("GET");
        req.body.insert("title".into(), "x".into());
        req.body.insert("ids".into(), serde_json::json!(["a", "b"]));
        req.headers.insert("x_token".into(), "abc".into());
        let scope = Scope {
            collection: &c,
            alias: "t",
            request: &req,
            allow_hidden,
        };
        let mut params = Params::default();
        let expr = parse(filter).map_err(|e| CompileError(e.0))?;
        let sql = compile(&expr, &scope, &mut params)?;
        Ok((sql, params.0))
    }

    fn sql(filter: &str) -> String {
        compile_str(filter, false).unwrap().0
    }

    /// A stored rule as SQL.
    fn stored_sql(rule: &str) -> String {
        let c = collection();
        let request = RequestInfo::new("GET");
        let scope = Scope {
            collection: &c,
            alias: "t",
            request: &request,
            allow_hidden: true,
        };
        compile_stored(&parse(rule).unwrap(), &scope, &mut Params::default()).unwrap()
    }

    #[test]
    fn typed_comparisons() {
        assert_eq!(sql("title = 'abc'"), r#"(t."title" = $1::text)"#);
        assert_eq!(
            sql("views > 10"),
            r#"(t."views" > ($1::text)::double precision)"#
        );
        // a numeric string compares as a number
        assert_eq!(
            sql("views = '10'"),
            r#"(t."views" = ($1::text)::double precision)"#
        );
        // a non-numeric string falls back to text
        assert_eq!(sql("views = 'abc'"), r#"((t."views")::text = $1::text)"#);
        assert_eq!(sql("active = true"), r#"(t."active" = TRUE)"#);
        assert_eq!(sql("active = 1"), r#"(t."active" = TRUE)"#);
        assert_eq!(
            sql("published >= '2024-01-01'"),
            r#"(t."published" >= ($1::text)::timestamptz)"#
        );
        assert_eq!(
            sql("title != 'x'"),
            r#"(t."title" IS DISTINCT FROM $1::text)"#
        );
        assert_eq!(sql("title < 'x'"), r#"(t."title" COLLATE "C" < $1::text)"#);
    }

    #[test]
    fn literals_on_the_left_and_both_sides() {
        assert_eq!(
            sql("10 < views"),
            r#"(($1::text)::double precision < t."views")"#
        );
        assert_eq!(
            sql("1 = 1"),
            "(($1::text)::double precision = ($2::text)::double precision)"
        );
        assert_eq!(sql("views = title"), r#"((t."views")::text = t."title")"#);
    }

    #[test]
    fn null_comparisons() {
        assert_eq!(sql("title = null"), r#"(t."title" = '')"#);
        assert_eq!(sql("title != null"), r#"NOT (t."title" = '')"#);
        assert_eq!(sql("published = null"), r#"(t."published" IS NULL)"#);
        assert_eq!(sql("views = null"), "FALSE");
        assert_eq!(sql("null = null"), "TRUE");
        // empty lists match null (like '')
        assert!(sql("tags = null").contains("(__e1.v = '')"));
    }

    #[test]
    fn a_missing_value_matches_only_equality() {
        for op in [
            "~", "!~", ">", ">=", "<", "<=", "?~", "?!~", "?>", "?>=", "?<", "?<=",
        ] {
            for missing in [
                "null",
                "@request.auth.id",
                "@request.query.q",
                "@request.headers.x_other",
                "@request.body.other",
            ] {
                for field in ["title", "views", "published", "tags", "meta.a"] {
                    assert_eq!(sql(&format!("{field} {op} {missing}")), "FALSE");
                    assert_eq!(sql(&format!("{missing} {op} {field}")), "FALSE");
                }
                assert_eq!(sql(&format!("{missing} {op} null")), "FALSE");
            }
        }
    }

    #[test]
    fn empty_text_and_stored_nulls() {
        assert_eq!(sql("published = ''"), r#"(t."published" IS NULL)"#);
        assert_eq!(sql("'' != published"), r#"NOT (t."published" IS NULL)"#);
        // a JSON key that holds "" differs from one that isn't there
        assert_eq!(
            sql("meta.a = ''"),
            r#"((t."meta" #>> '{"a"}'::text[]) = $1::text)"#
        );
        assert_eq!(sql("views > ''"), "FALSE");
        assert_eq!(sql("'' > views"), r#"(t."views" IS NOT NULL)"#);
        assert_eq!(sql("views <= 'abc'"), r#"(t."views" IS NOT NULL)"#);
        // two columns that can be empty
        assert_eq!(
            sql("published = published"),
            r#"(t."published" IS NOT DISTINCT FROM t."published")"#
        );
        // plain columns are compared as they are, so their indexes serve
        assert_eq!(sql("title = title"), r#"(t."title" = t."title")"#);
    }

    #[test]
    fn check_constraints_compare_columns_as_they_are() {
        let c = collection();
        let request = RequestInfo::new("GET");
        let scope = Scope {
            collection: &c,
            alias: "t",
            request: &request,
            allow_hidden: true,
        };
        let check = |filter: &str| {
            compile_check(&parse(filter).unwrap(), &scope, &mut Params::default()).unwrap()
        };
        assert_eq!(
            check("published = published"),
            r#"(t."published" = t."published")"#
        );
        assert!(!check("published !~ '2024'").contains("COALESCE"));
    }

    /// A rule stored by an earlier release, with a path that can't be followed, denies rather
    /// than fails: and holds where holding protects.
    #[test]
    fn an_unreadable_stored_path() {
        let registry = |c: &Collection| {
            let mut c = c.clone();
            c.fields.push(
                serde_json::from_value(serde_json::json!(
                    { "id": "f8", "name": "parent", "type": "relation", "collectionId": "pbc_test" }
                ))
                .unwrap(),
            );
            c
        };
        let c = registry(&collection());
        let request = RequestInfo::new("POST");
        let scope = Scope {
            collection: &c,
            alias: "t",
            request: &request,
            allow_hidden: true,
        };
        for filter in [
            "@request.body.parent.nofield = 'x'",
            "@request.body.parent.tags:length = 0",
            "@request.body.parent.title:isset = false",
        ] {
            let expr = parse(filter).unwrap();
            let sql = |reading| compile_as(&expr, &scope, &mut Params::default(), reading);
            assert_eq!(sql(Reading::Rule).unwrap(), "FALSE", "{filter}");
            assert_eq!(sql(Reading::Protection).unwrap(), "TRUE", "{filter}");
            assert!(sql(Reading::Saving).is_err(), "{filter}");
        }
    }

    #[test]
    fn like() {
        let (sql, params) = compile_str("title ~ 'a_b%'", false).unwrap();
        assert_eq!(sql, r#"(t."title" ILIKE $1::text ESCAPE '\')"#);
        assert_eq!(params, vec![Some("a_b%".into())]);

        let (_, params) = compile_str("title ~ 'a_b'", false).unwrap();
        assert_eq!(params, vec![Some(r"%a\_b%".into())]);

        assert_eq!(
            compile_str("title !~ 'x'", false).unwrap().0,
            r#"(t."title" NOT ILIKE $1::text ESCAPE '\')"#
        );
    }

    #[test]
    fn multi_valued_fields() {
        let all = sql("tags = 'a'");
        assert!(
            // (what a GIN index serves, before the comparison)
            all.starts_with(concat!(
                r#"(t."tags" @> jsonb_build_array($2::text) AND "#,
                "NOT EXISTS (SELECT 1 FROM jsonb_array_elements_text("
            )),
            "{all}"
        );
        assert!(
            all.ends_with(r#"WHERE ((__e1.v = $1::text)) IS NOT TRUE))"#),
            "{all}"
        );
        // an empty list matches the empty text, which `@>` wouldn't find
        assert!(!sql("tags ?= ''").contains("@>"));

        let any = sql("tags ?= 'a'");
        assert!(
            any.starts_with(
                r#"(t."tags" @> jsonb_build_array($2::text) AND EXISTS (SELECT 1 FROM"#
            ),
            "{any}"
        );
        assert!(any.ends_with("WHERE (__e1.v = $1::text)))"), "{any}");

        assert_eq!(
            sql("tags:length > 1"),
            r#"(jsonb_array_length(t."tags") > ($1::text)::double precision)"#
        );

        // literal lists from the request body
        let (list, params) = compile_str("@request.body.ids ?= id", false).unwrap();
        assert!(list.contains("($1::text)::jsonb"), "{list}");
        assert_eq!(params[0].as_deref(), Some(r#"["a","b"]"#));
    }

    #[test]
    fn json_paths() {
        let (sql, params) = compile_str("meta.a.b = 5", false).unwrap();
        assert_eq!(
            sql,
            r#"(_slonbase.to_num((t."meta" #>> '{"a","b"}'::text[])) = ($1::text)::double precision)"#
        );
        // the path is in the SQL, so only the value is bound
        assert_eq!(params, [Some("5".to_string())]);
        assert!(compile_str("meta.a-b = 1", false).is_err());
        // a key named `null` is a key, not a NULL element of the array
        let (sql, _) = compile_str("meta.null = 'x'", false).unwrap();
        assert!(sql.contains(r#"#>> '{"null"}'::text[]"#), "{sql}");
    }

    #[test]
    fn a_stored_rule_with_a_variable_lets_nothing_through() {
        for op in [
            "= true", "!= true", "= false", "!= false", "= title", "?= true",
        ] {
            let rule = format!("jsonPath(meta, '$.a ? (@ > $min)') {op}");
            // (refused as a filter, a superuser's too)
            assert!(compile_str(&rule, true).is_err(), "{rule}");
            let sql = stored_sql(&rule);
            assert_eq!(sql, "FALSE", "{rule}");
        }
    }

    #[test]
    fn json_path_variables() {
        // no filter can give one a value, so it is refused whatever is stored
        for path in [
            "$€",
            "$;",
            "$ ? (@ starts with$p)",
            r#"$.a\" ? (@ == $x)"#,
            "$1",
            "$a.b",
            "$.a ? (@ > $min)",
            r#"$"x""#,
            "$ /* . */ ? (@ == $x)",
        ] {
            assert!(names_variable(path), "{path}");
        }
        assert!(compile_str("jsonPath(meta, '$.a ? (@ > $min)') = true", false).is_err());
        for path in [
            "$",
            "$.a[*] ? (@ > 1)",
            r#"$.a ? (@ == "$1")"#,
            r#"$."$x""#,
            "$ /* $x */",
            r"$.a\$b",
        ] {
            let filter = format!("jsonPath(meta, '{path}') = true");
            assert!(!names_variable(path), "{path}");
            assert!(compile_str(&filter, false).is_ok(), "{path}");
        }
    }

    #[test]
    fn another_collections_stored_rule_is_read_as_stored() {
        let posts = collection();
        let mut notes = collection();
        notes.id = "notes_id".into();
        notes.name = "notes".into();
        notes.list_rule = Some("jsonPath(meta, '$ ? (@ == $v)') = true || id != ''".into());
        let mut request = RequestInfo::new("GET");
        request.registry = Some(std::sync::Arc::new(Registry::new(vec![
            posts.clone(),
            notes,
        ])));
        let scope = Scope {
            collection: &posts,
            alias: "t",
            request: &request,
            allow_hidden: false,
        };
        let filter = parse("@collection.notes.id != ''").unwrap();
        let sql = compile(&filter, &scope, &mut Params::default()).unwrap();
        // the rule's other half still lets records through
        assert!(sql.contains(r#""id" IS DISTINCT FROM"#), "{sql}");
    }

    #[test]
    fn request_values() {
        let (sql, params) = compile_str("@request.auth.id != ''", false).unwrap();
        assert_eq!(sql, "NOT TRUE");
        assert!(params.is_empty());

        let (_, params) = compile_str("title = @request.body.title", false).unwrap();
        assert_eq!(params, vec![Some("x".into())]);

        let (sql, _) = compile_str("@request.body.title:isset = true", false).unwrap();
        assert_eq!(sql, "(TRUE = TRUE)");
        let (sql, _) = compile_str("@request.body.missing:isset = true", false).unwrap();
        assert_eq!(sql, "(FALSE = TRUE)");

        let (_, params) = compile_str("@request.headers.x_token = 'abc'", false).unwrap();
        assert_eq!(params, vec![Some("abc".into()), Some("abc".into())]);

        let (_, params) = compile_str("@request.method = 'GET'", false).unwrap();
        assert_eq!(params[0].as_deref(), Some("GET"));
    }

    #[test]
    fn macros() {
        assert!(sql("published > @now").contains("::timestamptz"));
        assert!(sql("views = @year").contains("::double precision"));
        assert!(compile_str("published > @nope", false).is_err());
    }

    #[test]
    fn geo_points() {
        let mut c = collection();
        c.fields.push(
            serde_json::from_value(
                serde_json::json!({ "id": "f8", "name": "loc", "type": "geoPoint" }),
            )
            .unwrap(),
        );
        let request = RequestInfo::new("GET");
        let scope = Scope {
            collection: &c,
            alias: "t",
            request: &request,
            allow_hidden: false,
        };
        let mut params = Params::default();
        let sql = crate::filter::to_sql(
            "geoDistance(loc.lon, loc.lat, 23.32, 42.69) < 25 && loc.lat > 40",
            &scope,
            &mut params,
        )
        .unwrap();
        assert!(sql.contains("_slonbase.distance_km("), "{sql}");
        assert!(
            sql.contains("((t.\"loc\" ->> 'lon')::double precision)"),
            "{sql}"
        );
        // the two places, the distance and the number compared with, and the four sides of
        // the box an index of the point answers
        assert_eq!(params.0.len(), 8, "the literals are bound");
        assert!(sql.contains("<@ box(point("), "{sql}");
        for bad in [
            "geoDistance(1, 2, 3) < 1",
            "geoDistance(1, 2, 3, 'x') < 1",
            "nope(1) = 1",
            "loc.alt > 1",
        ] {
            assert!(
                crate::filter::to_sql(bad, &scope, &mut Params::default()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn strftime_sql_stays_small() {
        for modifiers in [
            "'+1 month', '+1 month', '+1 month'",
            "'weekday 1', 'weekday 1', 'weekday 1'",
            "'start of day'",
        ] {
            for code in ["%W", "%U", "%w", "%Y-%e"] {
                let call = format!(
                    "strftime('{}', published, {modifiers}) = ''",
                    code.repeat(64)
                );
                let filter = vec![call; crate::filter::parser::MAX_EXPRESSIONS].join(" || ");
                let (sql, params) = compile_str(&filter, false).unwrap();
                // the function's calls, and the budget for the faster form
                assert!(sql.len() < 2 * STRFTIME_FAST_SQL, "{code} {}", sql.len());
                // every parameter of a form that was given up on is gone with it
                for n in 1..=params.len() {
                    let used = sql.match_indices(&format!("${n}")).any(|(at, found)| {
                        !sql[at + found.len()..].starts_with(|c: char| c.is_ascii_digit())
                    });
                    assert!(used, "${n} of {}", params.len());
                }
            }
        }
        // and a short one is compiled to to_char()
        assert!(sql("strftime('%Y-%W', published, '+1 month') = ''").contains("date_trunc"));
    }

    #[test]
    fn strftime() {
        let request = RequestInfo::new("GET");
        let c = collection();
        let scope = Scope {
            collection: &c,
            alias: "t",
            request: &request,
            allow_hidden: false,
        };
        let mut params = Params::default();
        let sql = crate::filter::to_sql(
            "strftime('%Y-%m', published, 'start of month', '+1 month') = '2024-02'",
            &scope,
            &mut params,
        )
        .unwrap();
        assert!(
            sql.contains("coalesce(_slonbase.strftime($1::text, to_char("),
            "{sql}"
        );
        assert!(sql.contains("ARRAY[$2::text, $3::text]::text[]"), "{sql}");
        // a date field: to_char() first, the full implementation outside years 2-9999
        assert!(sql.contains("date_trunc('month', "), "{sql}");
        assert!(sql.contains("interval '1 months'"), "{sql}");
        assert!(sql.contains("to_char((date_trunc"), "{sql}");
        assert_eq!(params.0[4].as_deref(), Some("YYYY\"-\"MM"));
        assert_eq!(
            params.0.len(),
            6,
            "format, modifiers, now, pattern and the literal"
        );
        // other values and formats use the full implementation only
        let mut params = Params::default();
        let sql =
            crate::filter::to_sql("strftime('%J', published) = ''", &scope, &mut params).unwrap();
        assert!(!sql.contains("date_trunc"), "{sql}");
        let sql = crate::filter::to_sql("strftime('%Y', title) = ''", &scope, &mut params).unwrap();
        assert!(!sql.contains("date_trunc"), "{sql}");
        for ok in [
            "strftime('%Y') = '2024'",
            "strftime('%s', 0) > 1",
            "strftime('%Y', @now) = ''",
        ] {
            assert!(
                crate::filter::to_sql(ok, &scope, &mut Params::default()).is_ok(),
                "{ok}"
            );
        }
        for bad in [
            "strftime() = ''",
            "strftime(1) = ''",
            "strftime(title) = ''",
            "strftime('%Y', published, 1) = ''",
            "strftime('%Y', published, title) = ''",
            "strftime('%Y', strftime('%Y')) = ''",
        ] {
            assert!(
                crate::filter::to_sql(bad, &scope, &mut Params::default()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn hidden_and_unknown_fields() {
        assert!(compile_str("secret = 'x'", false).is_err());
        assert!(compile_str("secret = 'x'", true).is_ok());
        assert!(compile_str("nope = 'x'", true).is_err());
        assert!(compile_str("title.x = 'x'", true).is_err());
        assert!(compile_str("@collection.users.id = 'x'", true).is_err());
        assert!(compile_str("title:each = 'x'", true).is_err());
        assert!(compile_str("tags:lower = 'x'", true).is_err());
    }

    #[test]
    fn values_are_never_inlined() {
        let (sql, params) = compile_str(r#"title = "x'; DROP TABLE posts; --""#, false).unwrap();
        assert!(!sql.contains("DROP"));
        assert_eq!(params[0].as_deref(), Some("x'; DROP TABLE posts; --"));
    }

    // ---------------------------------------------------------------------------------------
    // generated inputs: the parser and compiler never panic, and a client's values only ever
    // reach PostgreSQL as parameters, whatever they contain

    /// A small deterministic generator (xorshift64*), so failures reproduce.
    struct Gen(u64);

    impl Gen {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len())]
        }
    }

    /// Characters that matter to SQL, the filter syntax or both.
    const NASTY: &[&str] = &[
        "'",
        "\"",
        "\\",
        ";",
        "--",
        "/*",
        "*/",
        "$1",
        "$$",
        ")",
        "(",
        "%",
        "_",
        "\0",
        "\n",
        "::",
        "OR 1=1",
        "DROP TABLE posts",
        "@request.auth.id",
        "{:x}",
        "?=",
        "&&",
        "||",
        "~",
        "é",
        "\u{202e}",
    ];

    /// A client value, quoted for the filter language, with a marker the SQL must never contain.
    fn value(g: &mut Gen, marker: &str) -> (String, String) {
        let mut raw = marker.to_string();
        for _ in 0..g.below(6) {
            raw.push_str(g.pick(NASTY));
        }
        let quote = if g.below(2) == 0 { '\'' } else { '"' };
        let escaped = raw
            .replace('\\', r"\\")
            .replace(quote, &format!("\\{quote}"));
        (format!("{quote}{escaped}{quote}"), raw)
    }

    fn condition(g: &mut Gen, n: &mut usize, markers: &mut Vec<String>) -> String {
        let fields = [
            "title",
            "views",
            "active",
            "published",
            "tags",
            "meta.a.b",
            "id",
            "tags:each",
            "title:lower",
        ];
        let ops = [
            "=", "!=", ">", ">=", "<", "<=", "~", "!~", "?=", "?!=", "?~", "?>",
        ];
        *n += 1;
        let marker = format!("ZQX{n}MARK");
        markers.push(marker.clone());
        let (literal, _) = value(g, &marker);
        let field = g.pick(&fields);
        let op = g.pick(&ops);
        if g.below(2) == 0 {
            format!("{field} {op} {literal}")
        } else {
            format!("{literal} {op} {field}")
        }
    }

    fn expression(g: &mut Gen, depth: usize, n: &mut usize, markers: &mut Vec<String>) -> String {
        if depth == 0 || g.below(3) == 0 {
            return condition(g, n, markers);
        }
        let joiner = if g.below(2) == 0 { "&&" } else { "||" };
        let left = expression(g, depth - 1, n, markers);
        let right = expression(g, depth - 1, n, markers);
        format!("({left} {joiner} {right})")
    }

    #[test]
    fn client_values_are_always_parameters() {
        let mut g = Gen(0x05ee_d510_ba5e);
        let mut compiled = 0;
        for _ in 0..3000 {
            let (mut n, mut markers) = (0, Vec::new());
            let filter = expression(&mut g, 3, &mut n, &mut markers);
            if let Ok((sql, params)) = compile_str(&filter, false) {
                compiled += 1;
                for marker in &markers {
                    assert!(
                        !sql.contains(marker.as_str()),
                        "a value reached the SQL text\nfilter: {filter}\nsql: {sql}"
                    );
                }
                // every placeholder has its parameter
                assert!(
                    !sql.contains(&format!("${}::", params.len() + 1)),
                    "a placeholder without a parameter\nfilter: {filter}\nsql: {sql}"
                );
            }
        }
        // most generated filters are valid, so the check isn't vacuous
        assert!(compiled > 1000, "only {compiled} of 3000 filters compiled");
    }

    #[test]
    fn arbitrary_input_never_panics() {
        let pieces = [
            "title",
            "views",
            "=",
            "!=",
            "~",
            "?=",
            "&&",
            "||",
            "(",
            ")",
            "'",
            "\"",
            "\\",
            "@request.auth.id",
            "@collection.posts.title",
            "@now",
            "1",
            "-1.5e9",
            "true",
            "null",
            ".",
            ":lower",
            ":each",
            ":length",
            "{:x}",
            " ",
            "  ",
            "meta.",
            "tags",
            "🐘",
            "\u{0}",
            "strftime(",
            ",",
            "'%Y'",
        ];
        let mut g = Gen(0xdead_beef_cafe);
        for _ in 0..20_000 {
            let len = g.below(12);
            let input: String = (0..len)
                .map(|_| g.pick(&pieces))
                .collect::<Vec<_>>()
                .join("");
            let _ = compile_str(&input, false);
            let _ = compile_str(&input, true);
        }
    }
}
