//! The `sort` query parameter: `-created,title,@random`.

use super::compile::{CompileError, Params, Scope, quote_ident, search_rank, sort_value};
use super::parser::Expr;
use crate::collections::model::{
    Collection, FIELD_EMAIL, FIELD_EMAIL_VISIBILITY, FieldKind, Storage,
};
use crate::geo;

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

    /// For a column known never to hold `NULL`: nothing about `NULL`s is written, so that a
    /// plain index on the column serves the sort.
    pub(crate) fn never_null(&mut self) {
        self.nullable = false;
        self.nulls_first = self.desc;
        self.explicit_nulls = false;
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

/// Returns the `ORDER BY` items. They end with the insertion order, so that pagination is
/// stable even when the sorted values repeat, except after `@rowid` (which is that order) and
/// `@nearest()`: records at the same distance are in no particular order.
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
    for part in parts(raw) {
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
        if let Some(args) = name
            .strip_prefix("@nearest(")
            .and_then(|rest| rest.strip_suffix(')'))
        {
            items.extend(nearest(args, desc, collection, alias, allow_hidden)?);
            // (not broken by the insertion order: an index on the distance serves no such ties)
            by_row = true;
            continue;
        }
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
                if matches!(field.storage(), Storage::Vector | Storage::Geography) {
                    return Err(CompileError(format!(
                        "sort by @nearest({name},[...]), not by the field {name:?}"
                    )));
                }
                let column = format!("{alias}.{}", quote_ident(&field.name));
                // (a view's columns may be anything)
                let nullable = collection.is_view() || field.nullable();
                // a client sorting by email would learn the hidden ones' order
                if !allow_hidden && collection.is_auth() && field.name == FIELD_EMAIL {
                    let visible = quote_ident(FIELD_EMAIL_VISIBILITY);
                    let sql = format!("(CASE WHEN {alias}.{visible} THEN {column} END)");
                    SortKey::new(sql, desc, true)
                } else if field.storage() == Storage::Json || collection.sorts_empty_first(field) {
                    // `null` first ascending, as at a path; an empty date is the smallest, as
                    // in PocketBase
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

/// The items of a sort parameter: split at the commas that aren't inside brackets.
fn parts(raw: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0usize;
    raw.split(move |c| {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        c == ',' && depth == 0
    })
    .map(str::trim)
    .filter(|p| !p.is_empty())
}

/// Whether a sort parameter (a valid one) sorts by `@nearest()`.
pub fn sorts_by_nearest(raw: &str) -> bool {
    parts(raw).any(|p| p.trim_start_matches(['-', '+']).starts_with("@nearest("))
}

/// Lets an index scan for `@nearest()` go on past its first candidates (pgvector's iterative
/// index scans), so that later pages aren't cut short. Where the extension has no such
/// settings, nothing changes.
pub const NEAREST_SCAN: &str = "DO $$ BEGIN \
    BEGIN PERFORM set_config('hnsw.iterative_scan', 'strict_order', true); \
    EXCEPTION WHEN OTHERS THEN NULL; END; \
    BEGIN PERFORM set_config('ivfflat.iterative_scan', 'relaxed_order', true); \
    EXCEPTION WHEN OTHERS THEN NULL; END; \
    END $$";

/// The rows of `sql` read with [`NEAREST_SCAN`]'s settings, on the client of a transaction
/// under way (outside one, they would do nothing: begin one first). They are set in a
/// savepoint rolled back after the query, which only reads, so that they don't outlast it.
pub async fn query_nearest<C: crate::db::TextQuery>(
    tx: &C,
    sql: &str,
    params: &super::Params,
) -> Result<Vec<tokio_postgres::Row>, tokio_postgres::Error> {
    use tokio_postgres::GenericClient as _;
    tx.inner()
        .batch_execute(&format!("SAVEPOINT nearest_scan; {NEAREST_SCAN}"))
        .await?;
    let rows = tx.query_text(sql, params).await;
    tx.inner()
        .batch_execute("ROLLBACK TO SAVEPOINT nearest_scan; RELEASE SAVEPOINT nearest_scan")
        .await?;
    rows
}

/// `@nearest(field,[...])`: the closest first (with `-`, the farthest), and last what has no
/// value. The list is a vector for a vector field, and `[lon,lat]` for a place.
fn nearest(
    args: &str,
    desc: bool,
    collection: &Collection,
    alias: &str,
    allow_hidden: bool,
) -> Result<Vec<SortKey>, CompileError> {
    let (name, list) = args
        .split_once(',')
        .ok_or_else(|| CompileError("@nearest takes a field and a list".into()))?;
    let field = collection
        .field(name.trim())
        .filter(|f| !f.hidden || allow_hidden)
        .ok_or_else(|| CompileError(format!("{name:?} is not a field")))?;
    let column = format!("{alias}.{}", quote_ident(&field.name));
    let place = || {
        serde_json::from_str::<(f64, f64)>(list.trim())
            .ok()
            .filter(|(lon, lat)| geo::is_place(*lon, *lat))
            .ok_or_else(|| CompileError("expected a place such as [23.32,42.69]".into()))
    };
    let mut keys = Vec::new();
    // (all inline: only numbers, rewritten here)
    let distance = match &field.kind {
        FieldKind::Vector(o) => format!(
            "{column} {} '{}'::vector",
            o.operator().0,
            o.literal(list).map_err(CompileError)?
        ),
        FieldKind::GeoPoint(_) => {
            let (lon, lat) = place()?;
            let (column_lon, column_lat) = geo::lon_lat_sql(&column);
            let distance = geo::distance_sql(
                &column_lon,
                &column_lat,
                &format!("({lon})::double precision"),
                &format!("({lat})::double precision"),
            );
            // an empty point is (0, 0) (or NULL, in a view): after the others either way
            let empty = format!("({column_lon} = 0 AND {column_lat} = 0) IS NOT FALSE");
            keys.push(SortKey::new(empty, false, false));
            distance
        }
        FieldKind::Geography(_) => {
            let (lon, lat) = place()?;
            format!("{column} <-> ST_SetSRID(ST_MakePoint({lon}, {lat}), 4326)::geography")
        }
        _ => {
            return Err(CompileError(format!(
                "@nearest takes a vector, geoPoint or geography field, not {name:?}"
            )));
        }
    };
    // what has no value comes last (ascending has them last already, and an index serves it
    // written so)
    let mut key = SortKey::new(distance, desc, true);
    if desc {
        key.nulls_first = false;
        key.explicit_nulls = true;
    }
    keys.push(key);
    Ok(keys)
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
                { "id": "f3", "name": "meta", "type": "json" },
                { "id": "f4", "name": "e", "type": "vector", "dimensions": 2, "metric": "l2" }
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

        assert!(sorted("e", &c, true).is_err());

        // the commas inside @nearest()'s brackets don't split it; no insertion order follows
        assert_eq!(
            sorted("-@nearest(e,[1,2]), title", &c, false).unwrap(),
            vec![
                r#"t."e" <-> '[1,2]'::vector DESC NULLS LAST"#,
                r#"t."title" ASC"#
            ]
        );
        assert_eq!(
            sorted("@nearest(e, [0.5, -1e3])", &c, false).unwrap(),
            vec![r#"t."e" <-> '[0.5,-1000]'::vector ASC"#]
        );
        assert!(sorts_by_nearest("title,+@nearest(e,[1,2])"));
        assert!(!sorts_by_nearest("title,-created"));
        for bad in [
            "@nearest(e,[1,2]",
            "@nearest(e,[1,2)",
            "@nearest(e,1,2])",
            "title),id",
            "title],id",
            "@nearest(e,[1])",
            "@nearest(e,[1,2,3])",
            "@nearest(e,[1,1e39])",
            "@nearest(e,[1,\"x\"])",
            "@nearest(e,[1,2]);drop",
            "@nearest(title,[1,2])",
            "@nearest(e)",
            "e",
        ] {
            assert!(sorted(bad, &c, true).is_err(), "{bad}");
        }
        assert_eq!(
            parts("a,@nearest(e,[1,2]),b)").collect::<Vec<_>>(),
            ["a", "@nearest(e,[1,2])", "b)"]
        );
    }
}
