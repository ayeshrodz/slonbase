//! The `sort` query parameter: `-created,title,@random`.

use super::compile::{CompileError, quote_ident};
use crate::collections::model::{
    Collection, FIELD_EMAIL, FIELD_EMAIL_VISIBILITY, FieldKind, Storage,
};
use crate::geo;

const MAX_SORT_FIELDS: usize = 8;

/// Returns the `ORDER BY` items. They end with the insertion order, so that pagination is
/// stable even when the sorted values repeat, except after `@rowid` (which is that order) and
/// `@nearest()`: records at the same distance are in no particular order.
pub fn compile_sort(
    raw: &str,
    collection: &Collection,
    alias: &str,
    allow_hidden: bool,
) -> Result<Vec<String>, CompileError> {
    let mut items = Vec::new();
    let mut by_row = false;
    for part in parts(raw) {
        if items.len() >= MAX_SORT_FIELDS {
            return Err(CompileError(format!(
                "too many sort fields (the limit is {MAX_SORT_FIELDS})"
            )));
        }
        let (direction, name) = match part.as_bytes()[0] {
            b'-' => ("DESC", &part[1..]),
            b'+' => ("ASC", &part[1..]),
            _ => ("ASC", part),
        };
        if let Some(args) = name
            .strip_prefix("@nearest(")
            .and_then(|rest| rest.strip_suffix(')'))
        {
            items.push(nearest(args, direction, collection, alias, allow_hidden)?);
            // (not broken by the insertion order: an index on the distance serves no such ties)
            by_row = true;
            continue;
        }
        let item = match name {
            "@random" => "random()".to_string(),
            "@rowid" => {
                by_row = true;
                format!(
                    "{} {direction}",
                    crate::records::store::row_order(collection, alias)
                )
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
                if field.storage() == Storage::Json {
                    return Err(CompileError(format!(
                        "can't sort by the JSON field {name:?}"
                    )));
                }
                let column = format!("{alias}.{}", quote_ident(&field.name));
                // a client sorting by email would learn the hidden ones' order
                if !allow_hidden && collection.is_auth() && field.name == FIELD_EMAIL {
                    let visible = quote_ident(FIELD_EMAIL_VISIBILITY);
                    format!("(CASE WHEN {alias}.{visible} THEN {column} END) {direction}")
                } else {
                    format!("{column} {direction}")
                }
            }
        };
        items.push(item);
    }
    // (the order of the rows breaks ties, unless it is sorted by already: then a plain scan of
    // its index serves the whole sort)
    if !by_row {
        items.push(format!(
            "{} ASC",
            crate::records::store::row_order(collection, alias)
        ));
    }
    Ok(items)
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
    direction: &str,
    collection: &Collection,
    alias: &str,
    allow_hidden: bool,
) -> Result<String, CompileError> {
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
    // (all inline, as sort items take no parameters: only numbers, rewritten here)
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
            format!("{empty}, {distance}")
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
    // (ascending has them last already, and an index serves it written so)
    let nulls = if direction == "DESC" {
        " NULLS LAST"
    } else {
        ""
    };
    Ok(format!("{distance} {direction}{nulls}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::model::default_id_field;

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
            compile_sort("-title, +id,@random", &c, "t", false).unwrap(),
            vec![
                r#"t."title" DESC"#,
                r#"t."id" ASC"#,
                "random()",
                "t._seq ASC"
            ]
        );
        assert_eq!(
            compile_sort("", &c, "t", false).unwrap(),
            vec!["t._seq ASC"]
        );
        assert_eq!(
            compile_sort("-@rowid", &c, "t", false).unwrap()[0],
            "t._seq DESC"
        );
        assert!(compile_sort("secret", &c, "t", false).is_err());
        assert!(compile_sort("secret", &c, "t", true).is_ok());
        assert!(compile_sort("nope", &c, "t", true).is_err());
        assert!(compile_sort("meta", &c, "t", true).is_err());
        assert!(compile_sort("title;drop", &c, "t", true).is_err());

        // the commas inside @nearest()'s brackets don't split it; no insertion order follows
        assert_eq!(
            compile_sort("-@nearest(e,[1,2]), title", &c, "t", false).unwrap(),
            vec![
                r#"t."e" <-> '[1,2]'::vector DESC NULLS LAST"#,
                r#"t."title" ASC"#
            ]
        );
        assert_eq!(
            compile_sort("@nearest(e, [0.5, -1e3])", &c, "t", false).unwrap(),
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
            assert!(compile_sort(bad, &c, "t", true).is_err(), "{bad}");
        }
        assert_eq!(
            parts("a,@nearest(e,[1,2]),b)").collect::<Vec<_>>(),
            ["a", "@nearest(e,[1,2])", "b)"]
        );
    }
}
