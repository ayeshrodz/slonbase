//! Collection constraints, which PostgreSQL itself enforces, whatever writes the record:
//!
//! ```json
//! {"name": "ends_later", "type": "check", "expression": "end > start"}
//! {"name": "one_booking", "type": "exclude", "equal": ["room"], "overlap": ["start", "end"]}
//! ```
//!
//! A `check` expression is written like a filter, over the record's own fields and literals.
//! An `exclude` constraint refuses two records with the same `equal` fields whose ranges, from
//! the first `overlap` field up to the second, share a point.

use serde::{Deserialize, Serialize};
use tokio_postgres::error::{DbError, SqlState};

use super::model::{Collection, Field, Storage};
use crate::filter::compile::compile_check;
use crate::filter::{Expr, Operand, Params, RequestInfo, Scope, parse, quote_ident};
use crate::validation::Errors;

/// The most constraints a collection has.
pub const MAX_CONSTRAINTS: usize = 16;
/// The longest constraint name, within PostgreSQL's 63 bytes.
const MAX_NAME: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Constraint {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ConstraintKind,
    /// A `check` constraint's condition.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub expression: String,
    /// The fields two records must share to be compared by an `exclude` constraint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub equal: Vec<String>,
    /// The start and end fields of an `exclude` constraint's ranges: two dates or two numbers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlap: Vec<String>,
    /// What a record that breaks it is told.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConstraintKind {
    Check,
    Exclude,
}

impl Constraint {
    /// Checks the constraint against the collection and gives its fields their own names.
    pub fn prepare(&mut self, c: &Collection) -> Result<(), String> {
        let name = &self.name;
        if name.is_empty()
            || name.len() > MAX_NAME
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(format!(
                "A constraint's name is 1 to {MAX_NAME} letters, digits or _."
            ));
        }
        match self.kind {
            ConstraintKind::Check => {
                if !self.equal.is_empty() || !self.overlap.is_empty() {
                    return Err("A check constraint takes an expression only.".into());
                }
                self.sql(c).map(|_| ())
            }
            ConstraintKind::Exclude => {
                if !self.expression.is_empty() {
                    return Err("An exclude constraint takes no expression.".into());
                }
                let own = |name: &mut String| -> Result<Storage, String> {
                    let field = column(c, name)?;
                    *name = field.name.clone();
                    Ok(field.storage())
                };
                for name in &mut self.equal {
                    if !matches!(
                        own(name)?,
                        Storage::Text
                            | Storage::Number
                            | Storage::Integer
                            | Storage::Decimal
                            | Storage::Bool
                    ) {
                        return Err(format!(
                            "equal takes single text, number or bool fields ({name:?})."
                        ));
                    }
                }
                let [from, to] = self.overlap.as_mut_slice() else {
                    return Err("overlap takes the start and the end field.".into());
                };
                let number = |s: Storage| s == Storage::Number || s.is_exact();
                let kinds = (own(from)?, own(to)?);
                if !(kinds == (Storage::Date, Storage::Date) || number(kinds.0) && number(kinds.1))
                {
                    return Err("overlap takes two date or two number fields.".into());
                }
                Ok(())
            }
        }
    }

    /// The fields an error of the constraint is about.
    pub fn fields(&self) -> Vec<String> {
        match self.kind {
            ConstraintKind::Exclude => self.equal.iter().chain(&self.overlap).cloned().collect(),
            ConstraintKind::Check => {
                let mut found = Vec::new();
                if let Ok(expr) = parse(&self.expression) {
                    identifiers(&expr, &mut found);
                }
                found
            }
        }
    }

    /// The field errors of a record one of the collection's constraints refuses.
    pub fn errors(db: &DbError, c: &Collection) -> Option<Errors> {
        let code = db.code();
        // (a range that ends before it starts is refused without the constraint's name)
        // (the function that raised it: the message is translated, `lc_messages`)
        let inverted = *code == SqlState::DATA_EXCEPTION && db.routine() == Some("range_serialize");
        let broken: Vec<&Constraint> = if inverted {
            c.constraints
                .iter()
                .filter(|k| k.kind == ConstraintKind::Exclude)
                .collect()
        } else if *code == SqlState::CHECK_VIOLATION || *code == SqlState::EXCLUSION_VIOLATION {
            let name = db.constraint().unwrap_or_default();
            c.constraints.iter().filter(|k| k.name == name).collect()
        } else {
            Vec::new()
        };
        let mut errors = Errors::new();
        for constraint in broken {
            let (error, message, fields) = if inverted {
                (
                    "validation_invalid_range",
                    "The end must not be before the start.".to_string(),
                    constraint.overlap.clone(),
                )
            } else {
                let message = match constraint.message.as_str() {
                    "" => format!("The record breaks the constraint {:?}.", constraint.name),
                    own => own.to_string(),
                };
                ("validation_constraint", message, constraint.fields())
            };
            // (a check of literals alone names no field)
            if fields.is_empty() {
                errors.add("id", error, message.clone());
            }
            for field in fields {
                errors.add(field, error, message.clone());
            }
        }
        (!errors.is_empty()).then_some(errors)
    }

    /// The constraint as `ALTER TABLE ... ADD` takes it, after `CONSTRAINT name`.
    pub fn sql(&self, c: &Collection) -> Result<String, String> {
        match self.kind {
            ConstraintKind::Check => Ok(format!("CHECK ({})", check_sql(c, &self.expression)?)),
            ConstraintKind::Exclude => self.exclude_sql(c),
        }
    }

    fn exclude_sql(&self, c: &Collection) -> Result<String, String> {
        let mut items = Vec::new();
        // a record with an empty date or group isn't a booking of anything (a number is never
        // empty: an unset one is 0)
        let mut given = Vec::new();
        for name in &self.equal {
            let field = column(c, name)?;
            let column = quote_ident(&field.name);
            items.push(format!("{column} WITH ="));
            if field.storage() == Storage::Text {
                given.push(format!("{column} <> ''"));
            }
        }
        let [from, to] = self.overlap.as_slice() else {
            return Err("overlap takes the start and the end field.".into());
        };
        let (from, to) = (column(c, from)?, column(c, to)?);
        let dates = from.storage() == Storage::Date;
        let (from, to) = (quote_ident(&from.name), quote_ident(&to.name));
        items.push(if dates {
            given.push(format!("{from} IS NOT NULL"));
            given.push(format!("{to} IS NOT NULL"));
            format!("tstzrange({from}, {to}) WITH &&")
        } else {
            format!("numrange({from}::numeric, {to}::numeric) WITH &&")
        });
        let condition = if given.is_empty() {
            String::new()
        } else {
            format!(" WHERE ({})", given.join(" AND "))
        };
        Ok(format!(
            "EXCLUDE USING gist ({}){condition}",
            items.join(", ")
        ))
    }
}

/// A field a constraint may read.
fn column<'a>(c: &'a Collection, name: &str) -> Result<&'a Field, String> {
    c.field(name)
        .filter(|f| !f.is_secret())
        .ok_or_else(|| format!("Unknown field {name:?}."))
}

/// The fields an expression names (without paths and modifiers).
fn identifiers(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::And(a, b) | Expr::Or(a, b) => {
            identifiers(a, out);
            identifiers(b, out);
        }
        Expr::Cmp(cmp) => {
            for operand in [&cmp.left, &cmp.right] {
                if let Operand::Ident(ident) = operand {
                    if let Some((name, _, _)) = field_parts(ident) {
                        if !out.iter().any(|o| o == name) {
                            out.push(name.to_string());
                        }
                    }
                }
            }
        }
    }
}

/// An identifier's field, key and modifier (`geo.lon`, `tags:length`), or `None` for the
/// literals `true`, `false` and `null`.
fn field_parts(ident: &str) -> Option<(&str, Option<&str>, Option<&str>)> {
    if matches!(ident, "true" | "false" | "null") {
        return None;
    }
    let (path, modifier) = match ident.split_once(':') {
        Some((path, modifier)) => (path, Some(modifier)),
        None => (ident, None),
    };
    let (name, key) = match path.split_once('.') {
        Some((name, key)) => (name, Some(key)),
        None => (path, None),
    };
    Some((name, key, modifier))
}

/// What a check constraint may compare: the record's own columns and literals. Anything else
/// (other records, the request, the time) isn't something a row can be checked against.
fn row_only(c: &Collection, operand: &Operand) -> Result<(), String> {
    let ident = match operand {
        Operand::Text(_) | Operand::Number(_) => return Ok(()),
        Operand::Call { name, .. } => {
            return Err(format!("A check can't call {name}()."));
        }
        Operand::Ident(ident) => ident,
    };
    let Some((name, key, modifier)) = field_parts(ident) else {
        return Ok(());
    };
    let refused = || Err(format!("A check can't use {ident:?}."));
    if name.starts_with('@') {
        return refused();
    }
    let field = column(c, name)?;
    let geo = matches!(field.kind, super::model::FieldKind::GeoPoint(_));
    match (field.storage(), key, modifier) {
        (_, Some("lon" | "lat"), None) if geo => Ok(()),
        (Storage::Multi, None, Some("length")) => Ok(()),
        (Storage::Text, None, Some("lower")) => Ok(()),
        (
            Storage::Text
            | Storage::Number
            | Storage::Integer
            | Storage::Decimal
            | Storage::Bool
            | Storage::Date,
            None,
            None,
        ) => Ok(()),
        _ => refused(),
    }
}

/// A check's expression as SQL over the table's columns, with its literals written in.
fn check_sql(c: &Collection, expression: &str) -> Result<String, String> {
    fn walk(c: &Collection, expr: &Expr) -> Result<(), String> {
        match expr {
            Expr::And(a, b) | Expr::Or(a, b) => {
                walk(c, a)?;
                walk(c, b)
            }
            Expr::Cmp(cmp) if cmp.any => Err("A check can't use the ?-operators.".into()),
            Expr::Cmp(cmp) => {
                row_only(c, &cmp.left)?;
                row_only(c, &cmp.right)
            }
        }
    }
    let expr = parse(expression).map_err(|e| e.to_string())?;
    walk(c, &expr)?;
    let table = quote_ident(&c.name);
    let request = RequestInfo::new("GET");
    let scope = Scope {
        collection: c,
        alias: &table,
        request: &request,
        allow_hidden: true,
    };
    let mut params = Params::default();
    let sql = compile_check(&expr, &scope, &mut params).map_err(|e| e.to_string())?;
    // a check reads its own row, and unqualified the definition stays the same when the
    // collection is renamed (the literals are still parameters here, so only columns match)
    let sql = sql.replace(&format!("{table}."), "");
    Ok(inline(&sql, &params))
}

/// Writes the bound values into the SQL, which a table's definition can't take as parameters.
fn inline(sql: &str, params: &Params) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    // (the compiler writes `$n::text` for a parameter, and `$` nowhere else outside of one)
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let value = after[..digits]
            .parse::<usize>()
            .ok()
            .and_then(|n| params.0.get(n.checked_sub(1)?));
        match value {
            Some(Some(value)) => out.push_str(&format!("'{}'", value.replace('\'', "''"))),
            Some(None) => out.push_str("NULL"),
            None => {
                out.push('$');
                out.push_str(&after[..digits]);
            }
        }
        rest = &after[digits..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn collection() -> Collection {
        serde_json::from_value(json!({
            "name": "bookings",
            "fields": [
                { "id": "f1", "name": "room", "type": "text" },
                { "id": "f2", "name": "start", "type": "date" },
                { "id": "f3", "name": "end", "type": "date" },
                { "id": "f4", "name": "price", "type": "number" },
                { "id": "f5", "name": "meta", "type": "json" },
                { "id": "f6", "name": "tags", "type": "select", "values": ["a"], "maxSelect": 2 },
                { "id": "f7", "name": "seats", "type": "number", "storage": "bigint" },
                { "id": "f8", "name": "fee", "type": "number", "storage": "decimal",
                  "precision": 10, "scale": 2 },
            ]
        }))
        .unwrap()
    }

    fn check(expression: &str) -> Result<String, String> {
        check_sql(&collection(), expression)
    }

    #[test]
    fn check_expressions() {
        assert_eq!(check("end > start").unwrap(), r#"("end" > "start")"#);
        // literals are written in, quotes doubled
        let sql = check("room != \"it's $1\" && price >= 0").unwrap();
        assert!(sql.contains("'it''s $1'::text"), "{sql}");
        assert!(sql.contains("'0'::text)::double precision"), "{sql}");
        assert!(check("tags:length < 2").is_ok());
        for refused in [
            "start > @now",
            "room = @request.auth.id",
            "@collection.bookings.room = room",
            "strftime('%Y', start) = '2026'",
            "meta.a = 1",
            "meta = ''",
            "tags = 'a'",
            "room ?= 'a'",
            "missing = 1",
            "price >",
        ] {
            assert!(check(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn exact_numbers_are_numbers() {
        assert!(check("seats > 0 && fee <= price").is_ok());
        let mut constraint: Constraint = serde_json::from_value(json!({
            "name": "once", "type": "exclude", "equal": ["seats", "fee"], "overlap": ["seats", "fee"]
        }))
        .unwrap();
        constraint.prepare(&collection()).unwrap();
        assert_eq!(
            constraint.sql(&collection()).unwrap(),
            r#"EXCLUDE USING gist ("seats" WITH =, "fee" WITH =, numrange("seats"::numeric, "fee"::numeric) WITH &&)"#
        );
    }

    #[test]
    fn exclusion_of_overlaps() {
        let mut constraint: Constraint = serde_json::from_value(json!({
            "name": "once", "type": "exclude", "equal": ["ROOM"], "overlap": ["start", "end"]
        }))
        .unwrap();
        constraint.prepare(&collection()).unwrap();
        assert_eq!(constraint.equal, ["room"]);
        assert_eq!(
            constraint.sql(&collection()).unwrap(),
            r#"EXCLUDE USING gist ("room" WITH =, tstzrange("start", "end") WITH &&) WHERE ("room" <> '' AND "start" IS NOT NULL AND "end" IS NOT NULL)"#
        );
        for refused in [
            json!({ "name": "x", "type": "exclude", "overlap": ["start"] }),
            json!({ "name": "x", "type": "exclude", "overlap": ["start", "price"] }),
            json!({ "name": "x", "type": "exclude", "equal": ["tags"], "overlap": ["start", "end"] }),
            json!({ "name": "x y", "type": "check", "expression": "price > 0" }),
            json!({ "name": "x", "type": "check", "expression": "price > 0", "equal": ["room"] }),
        ] {
            let mut constraint: Constraint = serde_json::from_value(refused.clone()).unwrap();
            assert!(constraint.prepare(&collection()).is_err(), "{refused}");
        }
    }
}
