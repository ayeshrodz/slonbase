//! The `sort` query parameter: `-created,title,@random`.

use super::compile::{CompileError, Params, Scope, quote_ident, search_rank, sort_value};
use super::parser::Expr;
use crate::collections::model::{FIELD_EMAIL, FIELD_EMAIL_VISIBILITY, Storage};

const MAX_SORT_FIELDS: usize = 8;

/// One `ORDER BY` item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortKey {
    /// The expression ordered by.
    pub sql: String,
    pub desc: bool,
    /// Where `NULL`s come.
    pub nulls_first: bool,
    /// Whether the expression can be `NULL`.
    pub nullable: bool,
    /// `random()`: no record has a lasting place in this order.
    pub random: bool,
    /// The order of `NULL`s is written out, PostgreSQL's default otherwise.
    explicit_nulls: bool,
}

impl SortKey {
    pub(crate) fn new(sql: String, desc: bool, nullable: bool) -> Self {
        Self {
            sql,
            desc,
            // PostgreSQL's default: the largest value
            nulls_first: desc,
            nullable,
            random: false,
            explicit_nulls: false,
        }
    }

    /// With `NULL`s as the smallest value, as PocketBase sorts empty values.
    fn nulls_smallest(mut self) -> Self {
        self.nulls_first = !self.desc;
        self.explicit_nulls = true;
        self
    }

    /// The item as `ORDER BY` takes it.
    pub fn order_by(&self) -> String {
        if self.random {
            return self.sql.clone();
        }
        let direction = if self.desc { "DESC" } else { "ASC" };
        let nulls = match (self.explicit_nulls, self.nulls_first) {
            (false, _) => "",
            (true, true) => " NULLS FIRST",
            (true, false) => " NULLS LAST",
        };
        format!("{} {direction}{nulls}", self.sql)
    }
}

/// Returns the `ORDER BY` items. Always ends with the insertion order, so that
/// pagination is stable even when the sorted values repeat.
///
/// A dotted name (`meta.price`, `author.name`) sorts by a path, and may add parameters for the
/// rules of the collections it goes through. So the sort comes with the parameters of a query
/// that uses it: `params` (the WHERE clause's) and its own. `params` is left as it is, for a
/// count of the same rows, which must not get parameters it doesn't use. `@rank` orders by how
/// well a record matches the `fts()` calls of `filter`.
pub fn compile_sort(
    raw: &str,
    scope: &Scope,
    params: &Params,
    filter: Option<&Expr>,
) -> Result<(Vec<String>, Params), CompileError> {
    let (keys, params) = sort_keys(raw, scope, params, filter)?;
    Ok((keys.iter().map(SortKey::order_by).collect(), params))
}

/// [`compile_sort`], with what each item orders by.
pub fn sort_keys(
    raw: &str,
    scope: &Scope,
    params: &Params,
    filter: Option<&Expr>,
) -> Result<(Vec<SortKey>, Params), CompileError> {
    let mut params = params.clone();
    let (collection, alias, allow_hidden) = (scope.collection, scope.alias, scope.allow_hidden);
    let mut items = Vec::new();
    let mut by_row = false;
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        if items.len() >= MAX_SORT_FIELDS {
            return Err(CompileError(format!(
                "too many sort fields (the limit is {MAX_SORT_FIELDS})"
            )));
        }
        let (desc, name) = match part.as_bytes()[0] {
            b'-' => (true, &part[1..]),
            b'+' => (false, &part[1..]),
            _ => (false, part),
        };
        let item = match name {
            "@random" => SortKey {
                random: true,
                ..SortKey::new("random()".to_string(), false, false)
            },
            "@rank" => SortKey::new(search_rank(scope, &mut params, filter)?, desc, false),
            "@rowid" => {
                by_row = true;
                SortKey::new(
                    crate::records::store::row_order(collection, alias),
                    desc,
                    false,
                )
            }
            // (empty values first ascending, as PocketBase sorts them)
            _ if name.contains('.') => {
                SortKey::new(sort_value(scope, &mut params, name)?, desc, true).nulls_smallest()
            }
            _ => {
                let field = collection
                    .field(name)
                    .filter(|f| !f.is_secret() && (!f.hidden || allow_hidden))
                    .ok_or_else(|| CompileError(format!("unknown sort field {name:?}")))?;
                let column = format!("{alias}.{}", quote_ident(&field.name));
                // (a view's columns may be anything)
                let nullable = collection.is_view() || field.nullable();
                // a client sorting by email would learn the hidden ones' order
                if !allow_hidden && collection.is_auth() && field.name == FIELD_EMAIL {
                    let visible = quote_ident(FIELD_EMAIL_VISIBILITY);
                    let sql = format!("(CASE WHEN {alias}.{visible} THEN {column} END)");
                    SortKey::new(sql, desc, true)
                } else if field.storage() == Storage::Json {
                    // `null` first ascending, as at a path
                    SortKey::new(column, desc, nullable).nulls_smallest()
                } else {
                    SortKey::new(column, desc, nullable)
                }
            }
        };
        items.push(item);
    }
    // (the order of the rows breaks ties, unless it is sorted by already: then a plain scan of
    // its index serves the whole sort)
    if !by_row {
        items.push(SortKey::new(
            crate::records::store::row_order(collection, alias),
            false,
            false,
        ));
    }
    Ok((items, params))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::model::{Collection, default_id_field};
    use crate::filter::compile::RequestInfo;

    fn sorted(raw: &str, c: &Collection, allow_hidden: bool) -> Result<Vec<String>, CompileError> {
        let request = RequestInfo::new("GET");
        let scope = Scope {
            collection: c,
            alias: "t",
            request: &request,
            allow_hidden,
        };
        compile_sort(raw, &scope, &Params::default(), None).map(|(order, _)| order)
    }

    #[test]
    fn sort() {
        let c: Collection = serde_json::from_value(serde_json::json!({
            "name": "posts",
            "fields": [
                default_id_field(),
                { "id": "f1", "name": "title", "type": "text" },
                { "id": "f2", "name": "secret", "type": "text", "hidden": true },
                { "id": "f3", "name": "meta", "type": "json" }
            ]
        }))
        .unwrap();

        assert_eq!(
            sorted("-title, +id,@random", &c, false).unwrap(),
            vec![
                r#"t."title" DESC"#,
                r#"t."id" ASC"#,
                "random()",
                "t._seq ASC"
            ]
        );
        assert_eq!(sorted("", &c, false).unwrap(), vec!["t._seq ASC"]);
        assert_eq!(sorted("-@rowid", &c, false).unwrap()[0], "t._seq DESC");
        assert!(sorted("secret", &c, false).is_err());
        assert!(sorted("secret", &c, true).is_ok());
        assert!(sorted("nope", &c, true).is_err());
        assert_eq!(
            sorted("meta", &c, true).unwrap()[0],
            r#"t."meta" ASC NULLS FIRST"#
        );
        assert_eq!(
            sorted("-meta.price", &c, true).unwrap()[0],
            r#"(t."meta" #> '{"price"}'::text[]) DESC NULLS LAST"#
        );
        // a key named `null` is a key, not a NULL element of the path
        assert_eq!(
            sorted("meta.null", &c, true).unwrap()[0],
            r#"(t."meta" #> '{"null"}'::text[]) ASC NULLS FIRST"#
        );
        assert!(sorted("secret.x", &c, false).is_err());
        assert!(sorted("title.x", &c, true).is_err());
        assert!(sorted("title;drop", &c, true).is_err());
    }
}
