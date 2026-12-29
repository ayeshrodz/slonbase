//! The statements of [`schema`] that make, change and drop the tables of collections, as
//! stored in `tests/fixtures/schema_sql/`.
//!
//! A case has a `create:` or `drop:` collection, or an `old:` and a `new:` one, as JSON. The
//! id field and the system fields of an auth collection are added where they are left out, and
//! a collection is `posts`, with the id `pbc_1`, unless it says otherwise.

use serde_json::Value;

use super::model::{Collection, completed_for_tests};
use super::schema;
use crate::fixed_text::{self, Case};

/// What time series are made at.
const NOW: &str = "2024-11-15T12:00:00Z";

fn collection(json: &str) -> Collection {
    let mut value: Value = serde_json::from_str(json).unwrap_or_else(|e| panic!("{json}: {e}"));
    for (key, default) in [("id", "pbc_1"), ("name", "posts")] {
        if value[key].is_null() {
            value[key] = default.into();
        }
    }
    let collection = completed_for_tests(value);
    // (the API refuses these before they get here, and no statement is made of them)
    if !collection.is_view() || collection.materialized {
        let indexes = schema::parsed_indexes(&collection).len();
        assert_eq!(indexes, collection.indexes.len(), "an index: {json}");
    }
    let constraints = schema::constraint_definitions(&collection).len();
    assert_eq!(
        constraints,
        collection.constraints.len(),
        "a constraint: {json}"
    );
    collection
}

fn render(case: &Case) -> Vec<String> {
    let names: Vec<&str> = case.inputs().map(|(name, _)| name).collect();
    let get = |name| collection(case.get(name).expect("checked"));
    let statements = match names.as_slice() {
        ["create"] => {
            let now = crate::datetime::parse(NOW).expect("a date");
            schema::create_at(&get("create"), now)
        }
        ["drop"] => schema::drop(&get("drop")),
        ["old", "new"] => {
            let (old, new) = (get("old"), get("new"));
            let mut statements = schema::update(&old, &new);
            // (run after them when the change is applied)
            statements.extend(schema::history_fields(&old, &new));
            statements
        }
        other => panic!("a case has create:, drop: or old: and new:, not {other:?}"),
    };
    if statements.is_empty() {
        return vec!["(no statements)".into()];
    }
    statements
}

#[test]
fn schema_changes_give_the_stored_statements() {
    fixed_text::check(
        &fixed_text::fixtures("schema_sql"),
        || (),
        |(), case| Some(render(case)),
    );
}

#[test]
#[should_panic(expected = "an index")]
fn an_index_that_doesnt_parse_is_refused() {
    collection(r#"{"indexes": ["CREATE INDX a ON posts (id)"]}"#);
}

#[test]
#[should_panic(expected = "a constraint")]
fn a_constraint_that_doesnt_parse_is_refused() {
    collection(r#"{"constraints": [{"name": "c", "type": "check", "expression": "nope >"}]}"#);
}
