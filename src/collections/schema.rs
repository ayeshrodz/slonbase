//! DDL for collection tables, which live in the `slonbase` schema.

use chrono::{DateTime, Utc};

use super::indexes::{Expression, Index, Pred};
use super::model::{
    CASE_COLLATION, Collection, FIELD_EMAIL, FIELD_TOKEN_KEY, Field, FieldKind, Storage,
};
use super::time_series;
use crate::filter::quote_ident;

/// Schema holding the user collection tables.
pub const DATA_SCHEMA: &str = "slonbase";

pub fn table_ref(name: &str) -> String {
    format!("{DATA_SCHEMA}.{}", quote_ident(name))
}

/// Internal index on the insertion order column (stable default sort and pagination).
fn seq_index_name(collection_id: &str) -> String {
    format!("_seq_{collection_id}")
}

/// An email address as the unique email index holds it: the case of ASCII letters doesn't
/// matter, as in PocketBase. The database's own locale would also fold other letters into
/// ASCII ones (the Kelvin sign into `k`), making two addresses one account.
pub fn email_key(expression: &str) -> String {
    format!("lower({expression} COLLATE \"C\")")
}

/// System-managed unique index names of auth collections (not listed in `indexes`).
pub fn email_index_name(collection_id: &str) -> String {
    format!("_email_{collection_id}")
}

pub fn token_key_index_name(collection_id: &str) -> String {
    format!("_tokenkey_{collection_id}")
}

pub(super) fn column_def(c: &Collection, field: &Field) -> String {
    // (a partitioned table's key has to include what it is partitioned by: the table declares
    // it)
    if field.is_primary_key() && c.time_series.is_some() {
        return format!("{} TEXT", quote_ident(&field.name));
    }
    let column_type = field.column_type();
    if !field.is_generated() {
        return format!("{} {column_type}", quote_ident(&field.name));
    }
    // (checked when the collection was saved; were it not to compile, a subquery is something
    // PostgreSQL refuses in a generated column, rather than a column quietly left empty)
    let sql = super::generated::compile(c, field)
        .map_or_else(|_| "(SELECT NULL)".to_string(), |compiled| compiled.sql);
    let (base, _) = column_type
        .split_once(" DEFAULT ")
        .unwrap_or((column_type.as_ref(), ""));
    let (base, not_null) = match base.strip_suffix(" NOT NULL") {
        Some(base) => (base, " NOT NULL"),
        None => (base, ""),
    };
    format!(
        "{} {base} GENERATED ALWAYS AS ({sql}) STORED{not_null}",
        quote_ident(&field.name)
    )
}

/// Whether the field that `name` stands for in `old` isn't the one it stands for in `new`
/// (two fields exchanged their names, or one took the name of another). An index, constraint
/// or generated column that reads the name is on the other field then, though its definition
/// reads the same.
fn moved(old: &Collection, new: &Collection, name: &str) -> bool {
    old.field(name)
        .is_some_and(|o| new.field(name).is_none_or(|n| n.id != o.id))
}

/// The generated fields of `new` whose column must be made again: their expression changed,
/// or a column it reads changes its type or is another field's.
fn regenerated<'a>(old: &Collection, new: &'a Collection) -> Vec<&'a Field> {
    let changes_type = |name: &str| {
        new.fields.iter().find(|f| f.name == name).is_some_and(|f| {
            old.field_by_id(&f.id)
                .is_some_and(|o| o.column_type() != f.column_type())
        })
    };
    new.fields
        .iter()
        .filter(|f| {
            f.is_generated()
                && old.field_by_id(&f.id).is_some_and(|o| {
                    o.generated != f.generated
                        || o.column_type() != f.column_type()
                        || super::generated::compile(new, f).is_ok_and(|compiled| {
                            compiled
                                .reads
                                .iter()
                                .any(|n| changes_type(n) || moved(old, new, n))
                        })
                })
        })
        .collect()
}

/// Whether an index reads a column whose name `which` picks: one it is on, one it covers, or
/// one in its condition.
pub(super) fn index_reads(index: &Index, which: impl Fn(&str) -> bool) -> bool {
    index.columns.iter().any(|column| {
        which(&column.name)
            || matches!(&column.expression, Expression::Search { rest, .. }
                if rest.iter().any(|name| which(name)))
    }) || index.include.iter().any(|name| which(name))
        || index
            .predicate
            .iter()
            .flatten()
            .any(|token| matches!(token, Pred::Column(name) if which(name)))
}

/// The trigger that writes the realtime events of every change of the table (any writer's;
/// see `migrations/0010_realtime_triggers.sql`), with the collection's id, its secret columns
/// (left out of events), its date columns (formatted as the API sends them), and its decimal,
/// vector and geography columns, if any (sent as text, as lists and as GeoJSON).
pub fn realtime_trigger(c: &Collection) -> String {
    let arguments: Vec<String> = trigger_arguments(c)
        .iter()
        .map(|argument| format!("'{}'", argument.replace('\'', "''")))
        .collect();
    format!(
        "CREATE OR REPLACE TRIGGER {REALTIME_TRIGGER} AFTER INSERT OR UPDATE OR DELETE ON {} \
         FOR EACH ROW EXECUTE FUNCTION _slonbase.record_change({})",
        table_ref(&c.name),
        arguments.join(", ")
    )
}

/// The name of the trigger on every collection table that writes the realtime events.
pub const REALTIME_TRIGGER: &str = "_slonbase_realtime";

/// The arguments [`realtime_trigger`] gives `_slonbase.record_change`, in the order the function
/// reads them (`TG_ARGV[0]`, `TG_ARGV[1]`, ...): the collection's id, then its secret, date,
/// decimal, vector and geography columns as array literals, up to the last one with columns
/// (the function reads the later ones with `coalesce`, so a trigger with fewer still works).
pub fn trigger_arguments(c: &Collection) -> Vec<String> {
    let columns = trigger_columns(c);
    let more = [&columns.decimals, &columns.vectors, &columns.geographies];
    let given = more
        .iter()
        .rposition(|names| !names.is_empty())
        .map_or(0, |i| i + 1);
    let mut arguments = vec![
        c.id.clone(),
        array_value(&columns.secrets),
        array_value(&columns.dates),
    ];
    arguments.extend(more[..given].iter().map(|names| array_value(names)));
    arguments
}

/// Has the recorded history follow its fields: what a removed field held goes with it, and a
/// renamed one is renamed. (Run even while history is off: what was kept is still there.)
pub fn history_fields(old: &Collection, new: &Collection) -> Option<String> {
    let changes: serde_json::Map<String, serde_json::Value> = old
        .fields
        .iter()
        .filter_map(|f| match new.field_by_id(&f.id) {
            Some(now) if now.name == f.name => None,
            now => Some((f.name.clone(), now.map(|now| now.name.clone()).into())),
        })
        .collect();
    if changes.is_empty() {
        return None;
    }
    let changes = serde_json::Value::Object(changes)
        .to_string()
        .replace('\'', "''");
    Some(format!(
        "UPDATE _slonbase.history SET before = _slonbase.history_fields(before, '{changes}'), \
         after = _slonbase.history_fields(after, '{changes}') WHERE collection_id = '{}'",
        old.id.replace('\'', "''")
    ))
}

/// The statement keeping the collection's history, or ending it.
pub fn history_trigger(c: &Collection) -> String {
    let table = table_ref(&c.name);
    if c.history.is_none() {
        return format!("DROP TRIGGER IF EXISTS _slonbase_history ON {table}");
    }
    let columns = trigger_columns(c);
    format!(
        "CREATE OR REPLACE TRIGGER _slonbase_history AFTER INSERT OR UPDATE OR DELETE ON {table} \
         FOR EACH ROW EXECUTE FUNCTION _slonbase.record_history('{}', {}, {}, {})",
        c.id.replace('\'', "''"),
        array_literal(&columns.secrets),
        array_literal(&columns.dates),
        array_literal(&columns.decimals)
    )
}

fn array_literal(names: &[&str]) -> String {
    format!("'{}'", array_value(names).replace('\'', "''"))
}

/// The text of a PostgreSQL array of `names`.
fn array_value(names: &[&str]) -> String {
    let items: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
    format!("{{{}}}", items.join(","))
}

/// The columns the change trigger treats in their own way.
#[derive(PartialEq, Eq)]
struct TriggerColumns<'a> {
    /// Left out of events.
    secrets: Vec<&'a str>,
    /// Written in the API's date format.
    dates: Vec<&'a str>,
    /// Written as text, as a JSON number would be rounded.
    decimals: Vec<&'a str>,
    /// Written as lists of numbers, not as their text.
    vectors: Vec<&'a str>,
    /// Written as GeoJSON, not as their binary form.
    geographies: Vec<&'a str>,
}

fn trigger_columns(c: &Collection) -> TriggerColumns<'_> {
    let mut columns = TriggerColumns {
        secrets: Vec::new(),
        dates: Vec::new(),
        decimals: Vec::new(),
        vectors: Vec::new(),
        geographies: Vec::new(),
    };
    for f in &c.fields {
        if f.is_secret() {
            columns.secrets.push(&f.name);
        } else if f.storage() == Storage::Date {
            columns.dates.push(&f.name);
        } else if f.storage() == Storage::Decimal {
            columns.decimals.push(&f.name);
        } else if f.storage() == Storage::Vector {
            columns.vectors.push(&f.name);
        } else if f.storage() == Storage::Geography {
            columns.geographies.push(&f.name);
        }
    }
    columns.secrets.sort_unstable();
    columns.dates.sort_unstable();
    columns.decimals.sort_unstable();
    columns.vectors.sort_unstable();
    columns.geographies.sort_unstable();
    columns
}

pub(super) fn parsed_indexes(c: &Collection) -> Vec<Index> {
    // indexes are validated before reaching here
    c.indexes
        .iter()
        .filter_map(|raw| Index::of(c, raw))
        .collect()
}

/// Makes the collation the collection's columns use, if any does and it isn't there yet.
fn collations(c: &Collection) -> Vec<String> {
    if !c.fields.iter().any(Field::is_case_insensitive) {
        return Vec::new();
    }
    vec![format!(
        "CREATE COLLATION IF NOT EXISTS {CASE_COLLATION} \
         (provider = icu, locale = 'und-u-ks-level2', deterministic = false)"
    )]
}

/// Each constraint's name and definition.
pub(super) fn constraint_definitions(c: &Collection) -> Vec<(String, String)> {
    // constraints are validated before reaching here
    c.constraints
        .iter()
        .filter_map(|constraint| Some((constraint.name.clone(), constraint.sql(c).ok()?)))
        .collect()
}

pub(super) fn add_constraint(table: &str, name: &str, definition: &str) -> String {
    format!(
        "ALTER TABLE {table} ADD CONSTRAINT {} {definition}",
        quote_ident(name)
    )
}

pub fn create(c: &Collection) -> Vec<String> {
    create_at(c, Utc::now())
}

/// [`create`] as of `now`, which says the periods a time series gets partitions for.
pub(super) fn create_at(c: &Collection, now: DateTime<Utc>) -> Vec<String> {
    if c.is_view() {
        return super::view::create(c);
    }
    let table = table_ref(&c.name);
    let mut columns: Vec<String> = c.fields.iter().map(|f| column_def(c, f)).collect();
    let partitioned = match &c.time_series {
        Some(options) => {
            columns.push(time_series::sequence_column(c));
            let time = quote_ident(&options.field);
            columns.push(format!("PRIMARY KEY (\"id\", {time})"));
            time_series::partition_clause(options)
        }
        None => {
            columns.push("_seq BIGINT GENERATED ALWAYS AS IDENTITY".into());
            String::new()
        }
    };

    let mut statements = collations(c);
    if c.time_series.is_some() {
        statements.push(time_series::create_sequence(c));
    }
    statements.extend([
        format!("CREATE TABLE {table} ({}){partitioned}", columns.join(", ")),
        format!(
            "CREATE INDEX {} ON {table} (_seq)",
            quote_ident(&seq_index_name(&c.id))
        ),
    ]);
    if c.is_auth() {
        statements.push(format!(
            "CREATE UNIQUE INDEX {} ON {table} ({})",
            quote_ident(&token_key_index_name(&c.id)),
            quote_ident(FIELD_TOKEN_KEY)
        ));
        // case-insensitive, and empty emails don't conflict
        let email = quote_ident(FIELD_EMAIL);
        statements.push(format!(
            "CREATE UNIQUE INDEX {} ON {table} ({}) WHERE {email} <> ''",
            quote_ident(&email_index_name(&c.id)),
            email_key(&email)
        ));
    }
    if let Some(options) = &c.time_series {
        statements.extend(time_series::partitions(c, options, now));
    }
    statements.extend(parsed_indexes(c).iter().map(|i| i.to_postgres_sql(&table)));
    statements.extend(
        constraint_definitions(c)
            .iter()
            .map(|(name, sql)| add_constraint(&table, name, sql)),
    );
    statements.push(realtime_trigger(c));
    if c.history.is_some() {
        statements.push(history_trigger(c));
    }
    statements
}

pub fn drop(c: &Collection) -> Vec<String> {
    if c.is_view() {
        return super::view::drop(c);
    }
    vec![format!("DROP TABLE {}", table_ref(&c.name))]
}

/// Whether two view collections are the same in PostgreSQL.
fn same_view(old: &Collection, new: &Collection) -> bool {
    let columns = |c: &Collection| {
        c.fields
            .iter()
            .map(|f| (f.name.clone(), f.storage()))
            .collect::<Vec<_>>()
    };
    old.name == new.name
        && old.view_query == new.view_query
        && old.indexes == new.indexes
        && columns(old) == columns(new)
}

/// Statements turning the `old` table into the `new` one. Fields are matched by id.
pub fn update(old: &Collection, new: &Collection) -> Vec<String> {
    if new.is_view() {
        // a materialized view is filled again when it is made again: not for a change of
        // its rules alone
        if old.materialized && new.materialized && same_view(old, new) {
            return Vec::new();
        }
        // views are recreated (their columns may change)
        let mut statements = super::view::drop(old);
        statements.extend(super::view::create(new));
        return statements;
    }
    let mut statements = collations(new);
    let table = table_ref(&new.name);

    if old.name != new.name {
        statements.push(format!(
            "ALTER TABLE {} RENAME TO {}",
            table_ref(&old.name),
            quote_ident(&new.name)
        ));
    }
    let (decompress, compress) = time_series::compression_changes(old, new);
    statements.extend(decompress);

    // constraints go before the columns they read do, and come back after the changes; making
    // a generated column again drops the constraints that read it
    let regenerated = regenerated(old, new);
    let old_constraints = constraint_definitions(old);
    let new_constraints = constraint_definitions(new);
    let is_remade = |name: &str| {
        regenerated
            .iter()
            .any(|r| r.name.eq_ignore_ascii_case(name))
    };
    let has_moved = |name: &str| moved(old, new, name);
    // (a constraint over a column made again, or over a name that is another field's now)
    let reads_remade = |name: &str| {
        new.constraints
            .iter()
            .find(|c| c.name == name)
            .is_some_and(|c| c.fields().iter().any(|f| is_remade(f) || has_moved(f)))
    };
    for (name, _) in old_constraints
        .iter()
        .filter(|c| !new_constraints.contains(c) || reads_remade(&c.0))
    {
        statements.push(format!(
            "ALTER TABLE {table} DROP CONSTRAINT IF EXISTS {}",
            quote_ident(name)
        ));
    }

    // indexes are compared by definition; changed ones are recreated
    let old_indexes = parsed_indexes(old);
    let new_indexes = parsed_indexes(new);
    for index in old_indexes
        .iter()
        .filter(|i| !new_indexes.contains(i) || index_reads(i, has_moved))
    {
        // (one that was lost with a column it was on isn't there to drop)
        statements.push(format!(
            "DROP INDEX IF EXISTS {DATA_SCHEMA}.{}",
            quote_ident(&index.name)
        ));
    }

    let mut alter = Vec::new();

    // generated columns go before the columns they read change; those to be made again, and
    // those removed
    for field in &old.fields {
        let goes = match new.field_by_id(&field.id) {
            Some(kept) => regenerated.iter().any(|f| f.id == kept.id),
            None => true,
        };
        if goes && field.is_generated() {
            statements.push(format!(
                "ALTER TABLE {table} DROP COLUMN {}",
                quote_ident(&field.name)
            ));
        }
    }

    for field in &old.fields {
        if !field.is_generated() && new.field_by_id(&field.id).is_none() {
            alter.push(format!("DROP COLUMN {}", quote_ident(&field.name)));
        }
    }
    if !alter.is_empty() {
        statements.push(format!("ALTER TABLE {table} {}", alter.join(", ")));
        alter.clear();
    }

    // (a column made again already has its new type)
    let remade = |field: &Field| regenerated.iter().any(|r| r.id == field.id);

    // renames go through temporary names so that fields can swap names
    let renamed: Vec<(&Field, &Field)> = new
        .fields
        .iter()
        .filter_map(|f| old.field_by_id(&f.id).map(|o| (o, f)))
        .filter(|(o, f)| o.name != f.name && !remade(f))
        .collect();
    for (old_field, field) in &renamed {
        statements.push(format!(
            "ALTER TABLE {table} RENAME COLUMN {} TO {}",
            quote_ident(&old_field.name),
            quote_ident(&temp_name(field))
        ));
    }
    for (_, field) in &renamed {
        statements.push(format!(
            "ALTER TABLE {table} RENAME COLUMN {} TO {}",
            quote_ident(&temp_name(field)),
            quote_ident(&field.name)
        ));
    }

    // single <-> multiple value conversions (select and relation)
    for field in &new.fields {
        let Some(old_field) = old.field_by_id(&field.id) else {
            continue;
        };
        if remade(field) {
            continue;
        }
        let column = quote_ident(&field.name);
        match (old_field.storage(), field.storage()) {
            (Storage::Text, Storage::Multi) => alter.push(format!(
                "ALTER COLUMN {column} DROP DEFAULT, \
                 ALTER COLUMN {column} TYPE JSONB USING \
                 (CASE WHEN {column} = '' THEN '[]'::jsonb ELSE jsonb_build_array({column}) END), \
                 ALTER COLUMN {column} SET DEFAULT '[]'"
            )),
            (Storage::Multi, Storage::Text) => alter.push(format!(
                "ALTER COLUMN {column} DROP DEFAULT, \
                 ALTER COLUMN {column} TYPE TEXT USING COALESCE({column} ->> -1, ''), \
                 ALTER COLUMN {column} SET DEFAULT ''"
            )),
            _ => {}
        }
    }

    // a field that starts or stops ignoring case (which also checks its unique indexes)
    for field in &new.fields {
        let Some(old_field) = old.field_by_id(&field.id) else {
            continue;
        };
        if remade(field) {
            continue;
        }
        if old_field.is_case_insensitive() != field.is_case_insensitive() {
            let collation = if field.is_case_insensitive() {
                CASE_COLLATION
            } else {
                "\"default\""
            };
            alter.push(format!(
                "ALTER COLUMN {} TYPE TEXT COLLATE {collation}",
                quote_ident(&field.name)
            ));
        }
    }

    // a decimal with more digits (the only change its type allows)
    for field in &new.fields {
        let Some(old_field) = old.field_by_id(&field.id) else {
            continue;
        };
        if remade(field) {
            continue;
        }
        if let (FieldKind::Number(before), FieldKind::Number(after)) =
            (&old_field.kind, &field.kind)
            && before.precision != after.precision
        {
            alter.push(format!(
                "ALTER COLUMN {} TYPE NUMERIC({}, {})",
                quote_ident(&field.name),
                after.precision,
                after.scale
            ));
        }
    }

    // a field that is no longer generated keeps its values, and is written from now on
    for field in &new.fields {
        let Some(old_field) = old.field_by_id(&field.id) else {
            continue;
        };
        if old_field.is_generated() && !field.is_generated() {
            let column = quote_ident(&field.name);
            alter.push(format!("ALTER COLUMN {column} DROP EXPRESSION"));
            if let Some((_, default)) = field.column_type().split_once(" DEFAULT ") {
                alter.push(format!("ALTER COLUMN {column} SET DEFAULT {default}"));
            }
        }
    }

    for field in &new.fields {
        if !field.is_generated() && old.field_by_id(&field.id).is_none() {
            alter.push(format!("ADD COLUMN {}", column_def(new, field)));
        }
    }
    if !alter.is_empty() {
        statements.push(format!("ALTER TABLE {table} {}", alter.join(", ")));
    }

    // then the generated columns, over the columns as they are now
    for field in new.fields.iter().filter(|f| f.is_generated()) {
        if old.field_by_id(&field.id).is_none() || remade(field) {
            statements.push(format!(
                "ALTER TABLE {table} ADD COLUMN {}",
                column_def(new, field)
            ));
        }
    }

    // (dropping a column drops its indexes with it, so those are made again too)
    for index in new_indexes.iter().filter(|i| {
        !old_indexes.contains(i) || index_reads(i, is_remade) || index_reads(i, has_moved)
    }) {
        statements.push(index.to_postgres_sql(&table));
    }
    for (name, sql) in new_constraints
        .iter()
        .filter(|c| !old_constraints.contains(c) || reads_remade(&c.0))
    {
        statements.push(add_constraint(&table, name, sql));
    }
    // the trigger names the date and secret columns
    if old.id != new.id || trigger_columns(old) != trigger_columns(new) {
        statements.push(realtime_trigger(new));
    }
    let recorded = (old.history.is_some(), new.history.is_some());
    if recorded.0 != recorded.1
        || (recorded.1 && (old.id != new.id || trigger_columns(old) != trigger_columns(new)))
    {
        statements.push(history_trigger(new));
    }
    statements.extend(compress);

    statements
}

fn temp_name(field: &Field) -> String {
    format!("_tmp_{}", field.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::model::*;
    use serde_json::json;

    fn collection(value: serde_json::Value) -> Collection {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn create_table() {
        let c = collection(json!({
            "id": "pbc_1",
            "name": "posts",
            "fields": [
                default_id_field(),
                { "id": "f1", "name": "title", "type": "text" },
                { "id": "f2", "name": "tags", "type": "select", "values": ["a"], "maxSelect": 2 },
                { "id": "f3", "name": "created", "type": "autodate", "onCreate": true }
            ],
            "indexes": ["CREATE UNIQUE INDEX `idx_title` ON `posts` (`title`)"]
        }));
        assert_eq!(
            create(&c),
            vec![
                "CREATE TABLE slonbase.\"posts\" (\"id\" TEXT PRIMARY KEY, \"title\" TEXT NOT NULL DEFAULT '', \
                 \"tags\" JSONB NOT NULL DEFAULT '[]', \"created\" TIMESTAMPTZ, \
                 _seq BIGINT GENERATED ALWAYS AS IDENTITY)",
                "CREATE INDEX \"_seq_pbc_1\" ON slonbase.\"posts\" (_seq)",
                "CREATE UNIQUE INDEX \"idx_title\" ON slonbase.\"posts\" (\"title\")",
                "CREATE OR REPLACE TRIGGER _slonbase_realtime AFTER INSERT OR UPDATE OR DELETE ON \
                 slonbase.\"posts\" FOR EACH ROW EXECUTE FUNCTION \
                 _slonbase.record_change('pbc_1', '{}', '{\"created\"}')",
            ]
        );
    }

    #[test]
    fn what_reads_a_name_that_moves_is_made_again() {
        let old = collection(json!({
            "id": "pbc_1",
            "name": "pairs",
            "fields": [
                default_id_field(),
                { "id": "f1", "name": "a", "type": "number" },
                { "id": "f2", "name": "b", "type": "number" }
            ],
            "indexes": ["CREATE INDEX `idx_a` ON `pairs` (`a`)"],
            "constraints": [{ "name": "a_small", "type": "check", "expression": "a < 100" }]
        }));
        let mut new = old.clone();
        new.fields[1].name = "b".into();
        new.fields[2].name = "a".into();
        let sql = update(&old, &new).join("\n");
        for expected in [
            "DROP CONSTRAINT IF EXISTS \"a_small\"",
            "DROP INDEX IF EXISTS slonbase.\"idx_a\"",
            "CREATE INDEX \"idx_a\"",
            "ADD CONSTRAINT \"a_small\"",
        ] {
            assert!(sql.contains(expected), "{expected}: {sql}");
        }
        assert!(update(&old, &old).is_empty());
    }

    #[test]
    fn the_change_trigger_names_the_columns_it_converts() {
        let c = collection(json!({
            "id": "pbc_1",
            "name": "places",
            "fields": [
                default_id_field(),
                { "id": "f1", "name": "area", "type": "geography" }
            ]
        }));
        assert_eq!(
            realtime_trigger(&c),
            "CREATE OR REPLACE TRIGGER _slonbase_realtime AFTER INSERT OR UPDATE OR DELETE ON \
             slonbase.\"places\" FOR EACH ROW EXECUTE FUNCTION \
             _slonbase.record_change('pbc_1', '{}', '{}', '{}', '{}', '{\"area\"}')"
        );
    }

    /// How many arguments the newest definition of `_slonbase.record_change` reads, and the
    /// most [`realtime_trigger`] gives. Both must be the same: a function that reads an
    /// argument no trigger is given reads nothing, and one given that the function ignores is
    /// dead weight. (How to change the function: `docs/design.md`, "Changes outside the
    /// records API".)
    #[test]
    fn the_trigger_gives_the_arguments_the_function_reads() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
            .collect();
        files.sort();
        let newest = files
            .iter()
            .rev()
            .map(|path| (path, std::fs::read_to_string(path).unwrap()))
            .find(|(_, sql)| sql.contains("FUNCTION _slonbase.record_change"))
            .expect("a migration defines the function");
        let read = tg_argv_positions(&newest.1);
        assert!(read > 0, "{}: no TG_ARGV read", newest.0.display());

        let c = collection(json!({
            "id": "pbc_1",
            "name": "everything",
            "fields": [
                default_id_field(),
                { "id": "f1", "name": "secret", "type": "password" },
                { "id": "f2", "name": "at", "type": "date" },
                { "id": "f3", "name": "price", "type": "number", "storage": "decimal" },
                { "id": "f4", "name": "embedding", "type": "vector", "dimensions": 3,
                  "metric": "l2" },
                { "id": "f5", "name": "area", "type": "geography" }
            ]
        }));
        assert_eq!(
            trigger_arguments(&c).len(),
            read,
            "{} reads {read} arguments; teach `trigger_arguments` the same (and keep the new \
             ones read with coalesce, see docs/design.md)",
            newest.0.display()
        );
    }

    /// The number of argument positions the SQL reads (comments left out): one more than the
    /// highest `TG_ARGV[n]`.
    fn tg_argv_positions(sql: &str) -> usize {
        let code: String = sql
            .lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        code.match_indices("TG_ARGV[")
            .map(|(at, found)| {
                let digits: String = code[at + found.len()..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                digits.parse::<usize>().expect("a number in TG_ARGV[n]") + 1
            })
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn a_time_series_keys_by_id_and_time() {
        let c = collection(json!({
            "id": "pbc_1",
            "name": "readings",
            "timeSeries": { "field": "at", "interval": "day" },
            "fields": [
                default_id_field(),
                { "id": "f1", "name": "at", "type": "date", "required": true },
                { "id": "f2", "name": "label", "type": "text",
                  "generated": "'TEXT PRIMARY KEY'" }
            ]
        }));
        let table = &create(&c)[1];
        assert!(
            table.starts_with("CREATE TABLE slonbase.\"readings\" (\"id\" TEXT, "),
            "{table}"
        );
        assert!(table.contains("'TEXT PRIMARY KEY'"), "{table}");
        assert!(table.contains("PRIMARY KEY (\"id\", \"at\")"), "{table}");
    }

    #[test]
    fn a_hypertable_is_compressed_after_the_other_changes() {
        let mut c = collection(json!({
            "id": "pbc_1",
            "name": "readings",
            "timeSeries": { "field": "at", "interval": "week", "engine": "timescaledb" },
            "fields": [
                default_id_field(),
                { "id": "f1", "name": "at", "type": "date", "required": true }
            ]
        }));
        let made = create(&c);
        assert!(
            made[1].ends_with("PRIMARY KEY (\"id\", \"at\"))"),
            "{made:?}"
        );
        assert!(!made.iter().any(|s| s.contains("PARTITION")), "{made:?}");
        assert!(
            made.contains(
                &"SELECT create_hypertable('slonbase.\"readings\"', by_range('at', \
                  INTERVAL '7 days'), create_default_indexes => false)"
                    .to_string()
            ),
            "{made:?}"
        );
        assert!(!made.iter().any(|s| s.contains("compress")), "{made:?}");

        let old = c.clone();
        c.time_series.as_mut().unwrap().compress_after_days = 7;
        let on = update(&old, &c);
        assert_eq!(
            on.last().unwrap(),
            "ALTER TABLE slonbase.\"readings\" SET (timescaledb.compress, \
             timescaledb.compress_orderby = '\"at\" DESC', timescaledb.compress_segmentby = '')"
        );
        let off = update(&c, &old);
        assert_eq!(
            off,
            [
                "SELECT count(decompress_chunk(c, if_compressed => true)) \
                 FROM show_chunks('slonbase.\"readings\"') c",
                "ALTER TABLE slonbase.\"readings\" SET (timescaledb.compress = false)",
            ]
        );
        assert!(update(&c, &c).is_empty());
    }

    #[test]
    fn update_table() {
        let old = collection(json!({
            "id": "pbc_1",
            "name": "posts",
            "fields": [
                default_id_field(),
                { "id": "a", "name": "first", "type": "text" },
                { "id": "b", "name": "second", "type": "text" },
                { "id": "c", "name": "gone", "type": "number" },
                { "id": "d", "name": "tag", "type": "select", "values": ["x"], "maxSelect": 1 }
            ],
            "indexes": ["CREATE INDEX `idx_first` ON `posts` (`first`)"]
        }));
        let new = collection(json!({
            "id": "pbc_1",
            "name": "articles",
            "fields": [
                default_id_field(),
                { "id": "a", "name": "second", "type": "text" },
                { "id": "b", "name": "first", "type": "text" },
                { "id": "d", "name": "tag", "type": "select", "values": ["x", "y"], "maxSelect": 2 },
                { "id": "e", "name": "added", "type": "bool" }
            ],
            "indexes": ["CREATE INDEX `idx_added` ON `articles` (`added`)"]
        }));

        let sql = update(&old, &new);
        assert_eq!(
            sql[0],
            "ALTER TABLE slonbase.\"posts\" RENAME TO \"articles\""
        );
        assert_eq!(sql[1], "DROP INDEX IF EXISTS slonbase.\"idx_first\"");
        assert_eq!(
            sql[2],
            "ALTER TABLE slonbase.\"articles\" DROP COLUMN \"gone\""
        );
        // swap via temporary names
        assert_eq!(
            sql[3],
            "ALTER TABLE slonbase.\"articles\" RENAME COLUMN \"first\" TO \"_tmp_a\""
        );
        assert_eq!(
            sql[4],
            "ALTER TABLE slonbase.\"articles\" RENAME COLUMN \"second\" TO \"_tmp_b\""
        );
        assert_eq!(
            sql[5],
            "ALTER TABLE slonbase.\"articles\" RENAME COLUMN \"_tmp_a\" TO \"second\""
        );
        assert_eq!(
            sql[6],
            "ALTER TABLE slonbase.\"articles\" RENAME COLUMN \"_tmp_b\" TO \"first\""
        );
        assert!(sql[7].contains("TYPE JSONB USING"), "{}", sql[7]);
        assert!(
            sql[7].ends_with("ADD COLUMN \"added\" BOOLEAN NOT NULL DEFAULT FALSE"),
            "{}",
            sql[7]
        );
        assert_eq!(
            sql[8],
            "CREATE INDEX \"idx_added\" ON slonbase.\"articles\" (\"added\")"
        );
        assert_eq!(sql.len(), 9);

        assert!(update(&new, &new).is_empty());
    }

    #[test]
    fn update_materialized_view() {
        let view = collection(json!({
            "id": "pbc_2",
            "name": "totals",
            "type": "view",
            "materialized": true,
            "viewQuery": "SELECT id, total FROM sales",
            "fields": [
                default_id_field(),
                { "id": "t", "name": "total", "type": "number" }
            ],
            "indexes": ["CREATE INDEX `i_total` ON `totals` (`total`)"]
        }));
        let sql = create(&view);
        assert_eq!(
            sql[1..],
            [
                "CREATE MATERIALIZED VIEW slonbase.\"totals\" AS SELECT COALESCE((_q.\"id\")::text, '') \
                 AS \"id\", COALESCE((_q.\"total\")::double precision, 0) AS \"total\" \
                 FROM (SELECT id, total FROM sales) _q",
                "CREATE UNIQUE INDEX \"_matview_pbc_2\" ON slonbase.\"totals\" (\"id\")",
                "CREATE INDEX \"i_total\" ON slonbase.\"totals\" (\"total\")",
            ]
        );
        assert_eq!(
            drop(&view),
            ["DROP MATERIALIZED VIEW IF EXISTS slonbase.\"totals\""]
        );

        // a change of rules alone leaves it as it is
        let mut new = view.clone();
        new.list_rule = Some(String::new());
        new.refresh_cron = "* * * * *".into();
        assert!(update(&view, &new).is_empty());
        // anything else makes it again (and fills it)
        let remade = |new: &Collection| {
            let sql = update(&view, new);
            assert_eq!(sql[0], drop(&view)[0]);
            assert_eq!(sql[1..], create(new)[..]);
        };
        let mut new = view.clone();
        new.view_query = Some("SELECT id, total + 1 AS total FROM sales".into());
        remade(&new);
        let mut new = view.clone();
        new.indexes.clear();
        remade(&new);
        let mut new = view.clone();
        new.name = "sums".into();
        remade(&new);
        let mut new = view.clone();
        new.fields[1].kind = FieldKind::Text(Default::default());
        remade(&new);
        let mut new = view.clone();
        new.materialized = false;
        new.indexes.clear();
        remade(&new);
        assert_eq!(drop(&new), ["DROP VIEW IF EXISTS slonbase.\"totals\""]);
        let sql = update(&new, &view);
        assert_eq!(sql[0], "DROP VIEW IF EXISTS slonbase.\"totals\"");
        assert_eq!(sql[1..], create(&view)[..]);
    }

    #[test]
    fn constraint_statements() {
        let bookings = |name: &str, end: &str, expression: &str| {
            collection(json!({
                "id": "pbc_1",
                "name": name,
                "fields": [
                    default_id_field(),
                    { "id": "a", "name": "start", "type": "number" },
                    { "id": "b", "name": end, "type": "number" }
                ],
                "constraints": [
                    { "name": "ends_later", "type": "check", "expression": expression },
                    { "name": "once", "type": "exclude", "overlap": ["start", end] }
                ]
            }))
        };
        let old = bookings("bookings", "end", "end > start");
        let sql = create(&old);
        assert_eq!(
            sql[2..4],
            [
                "ALTER TABLE slonbase.\"bookings\" ADD CONSTRAINT \"ends_later\" CHECK ((\"end\" > \"start\"))",
                "ALTER TABLE slonbase.\"bookings\" ADD CONSTRAINT \"once\" EXCLUDE USING gist \
                 (numrange(\"start\"::numeric, \"end\"::numeric) WITH &&)",
            ]
        );

        // unchanged constraints are kept, also when the collection is renamed
        assert!(update(&old, &old).is_empty());
        let renamed = bookings("rooms", "end", "end > start");
        assert_eq!(
            update(&old, &renamed),
            ["ALTER TABLE slonbase.\"bookings\" RENAME TO \"rooms\""]
        );

        // changed ones are dropped before the columns they read change and added after
        let new = bookings("bookings", "until", "until > start");
        assert_eq!(
            update(&old, &new),
            [
                "ALTER TABLE slonbase.\"bookings\" DROP CONSTRAINT IF EXISTS \"ends_later\"",
                "ALTER TABLE slonbase.\"bookings\" DROP CONSTRAINT IF EXISTS \"once\"",
                "ALTER TABLE slonbase.\"bookings\" RENAME COLUMN \"end\" TO \"_tmp_b\"",
                "ALTER TABLE slonbase.\"bookings\" RENAME COLUMN \"_tmp_b\" TO \"until\"",
                "ALTER TABLE slonbase.\"bookings\" ADD CONSTRAINT \"ends_later\" CHECK ((\"until\" > \"start\"))",
                "ALTER TABLE slonbase.\"bookings\" ADD CONSTRAINT \"once\" EXCLUDE USING gist \
                 (numrange(\"start\"::numeric, \"until\"::numeric) WITH &&)",
            ]
        );
    }

    #[test]
    fn constraints_on_a_remade_generated_column_come_back() {
        let bookings = |nights: &str| {
            collection(json!({
                "id": "pbc_1",
                "name": "bookings",
                "fields": [
                    default_id_field(),
                    { "id": "a", "name": "start", "type": "number" },
                    { "id": "b", "name": "end", "type": "number", "generated": nights },
                    { "id": "c", "name": "note", "type": "text" }
                ],
                "constraints": [
                    { "name": "ends_later", "type": "check", "expression": "end > start" },
                    { "name": "noted", "type": "check", "expression": "note != ''" }
                ]
            }))
        };
        let sql = update(&bookings("start + 1"), &bookings("start + 2"));
        let drop = "ALTER TABLE slonbase.\"bookings\" DROP CONSTRAINT IF EXISTS \"ends_later\"";
        let add = "ALTER TABLE slonbase.\"bookings\" ADD CONSTRAINT \"ends_later\" \
                   CHECK ((\"end\" > \"start\"))";
        let position = |s: &str| sql.iter().position(|q| q == s);
        let remade = sql.iter().position(|q| q.contains("ADD COLUMN \"end\""));
        assert!(position(drop).is_some(), "{sql:?}");
        assert!(position(add) > remade && remade.is_some(), "{sql:?}");
        // a constraint that doesn't read the column is left alone
        assert!(!sql.iter().any(|q| q.contains("\"noted\"")), "{sql:?}");
    }
}
