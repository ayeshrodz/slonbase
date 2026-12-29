//! Access checks shared by the records API and realtime: API rules, the manage rule,
//! email visibility (the `fields` parameter is in [`crate::picker`]).

use serde_json::{Map, Value};

use tokio_postgres::Row;

use super::files::Upload;
use super::store::{ALIAS, field_value, record_json, row_values, select_list};
use crate::auth::RequestAuth;
use crate::collections::model::{Collection, FIELD_EMAIL_VISIBILITY, RuleAction};
use crate::collections::model::{FIELD_EMAIL, FIELD_PASSWORD, Field};
use crate::error::ApiError;
use crate::filter::{Params, RequestInfo, Scope, quote_ident, rule_to_sql};

/// The rule condition for an action, `None` when nothing needs checking.
pub fn rule_sql(
    c: &Collection,
    action: RuleAction,
    auth: &RequestAuth,
    request: &RequestInfo,
    params: &mut Params,
) -> Result<Option<String>, ApiError> {
    if auth.is_superuser() {
        return Ok(None);
    }
    match c.rule(action) {
        None => Err(ApiError::superusers_only()),
        Some(rule) if rule.trim().is_empty() => Ok(None),
        Some(rule) => {
            let scope = Scope {
                collection: c,
                alias: ALIAS,
                request,
                allow_hidden: true,
            };
            rule_to_sql(rule, &scope, params)
                .map(Some)
                .map_err(|e| ApiError::internal(anyhow::anyhow!("invalid stored rule: {e}")))
        }
    }
}

/// The `manageRule` condition of an auth collection: `None` when nobody manages it.
pub fn manage_rule_sql(
    c: &Collection,
    request: &RequestInfo,
    params: &mut Params,
) -> Result<Option<String>, ApiError> {
    let Some(rule) = c.auth_options().and_then(|a| a.manage_rule.as_deref()) else {
        return Ok(None);
    };
    if rule.trim().is_empty() {
        return Ok(Some("TRUE".into()));
    }
    let scope = Scope {
        collection: c,
        alias: ALIAS,
        request,
        allow_hidden: true,
    };
    match rule_to_sql(rule, &scope, params) {
        Ok(sql) => Ok(Some(sql)),
        // an earlier release saved it: nobody manages with it, and what doesn't need a
        // manager goes on working (a stored warning names the rule)
        Err(e) if e.is_back_relation() => Ok(Some("FALSE".into())),
        Err(e) => Err(ApiError::internal(anyhow::anyhow!(
            "invalid stored manage rule: {e}"
        ))),
    }
}

/// For auth collections, a boolean SQL expression telling whether the caller may see a
/// record's email: superusers, the record itself, managers, or `emailVisibility`.
pub fn email_visible_sql(
    c: &Collection,
    auth: &RequestAuth,
    request: &RequestInfo,
    params: &mut Params,
) -> Result<Option<String>, ApiError> {
    if !c.is_auth() {
        return Ok(None);
    }
    if auth.is_superuser() {
        return Ok(Some("TRUE".into()));
    }
    let mut parts = vec![format!("{ALIAS}.{}", quote_ident(FIELD_EMAIL_VISIBILITY))];
    if let Some(record) = auth.record.as_ref().filter(|r| r.collection.id == c.id) {
        parts.push(format!("{ALIAS}.\"id\" = {}", params.push(record.id())));
    }
    if let Some(manage) = manage_rule_sql(c, request, params)? {
        parts.push(manage);
    }
    // (NULL when a manage rule can't tell, as with an empty relation: not visible)
    Ok(Some(format!("COALESCE({}, FALSE)", parts.join(" OR "))))
}

/// Drops what a client that isn't a superuser sends for a hidden field, in any form (`plan`,
/// `plan+`, `+plan`, `plan-`, `plan:autogenerate` or an upload): to app users these fields don't
/// exist. An auth record's password stays theirs to set.
pub(crate) fn drop_hidden_input(
    c: &Collection,
    body: &mut Map<String, Value>,
    uploads: &mut Vec<Upload>,
) {
    let hidden: Vec<&str> = c
        .fields
        .iter()
        .filter(|f| f.hidden && !(c.is_auth() && f.name == FIELD_PASSWORD))
        .map(|f| f.name.as_str())
        .collect();
    let is_hidden = |key: &str| {
        let name = key
            .strip_prefix('+')
            .or_else(|| key.strip_suffix('+'))
            .or_else(|| key.strip_suffix('-'))
            .or_else(|| key.strip_suffix(":autogenerate"))
            .unwrap_or(key);
        hidden.contains(&name)
    };
    body.retain(|key, _| !is_hidden(key));
    uploads.retain(|upload| !is_hidden(&upload.key));
}

/// Select list for client responses: the visible fields, then the email visibility flag.
pub fn output_select(fields: &[&Field], email_visible: &Option<String>) -> String {
    match email_visible {
        Some(sql) => format!("{}, {sql} AS _email_visible", select_list(fields)),
        None => select_list(fields),
    }
}

/// Builds the response for a row selected with [`output_select`].
pub fn output_record(
    c: &Collection,
    fields: &[&Field],
    row: &Row,
    email_visible: &Option<String>,
) -> Result<Value, tokio_postgres::Error> {
    let mut values = row_values(fields, row)?;
    if email_hidden(fields, row, email_visible) {
        // keeping the other fields' order
        values.shift_remove(FIELD_EMAIL);
    }
    Ok(record_json(c, values))
}

fn email_hidden(fields: &[&Field], row: &Row, email_visible: &Option<String>) -> bool {
    email_visible.is_some() && !row.get::<_, bool>(fields.len())
}

/// A row selected with [`output_select`], serialized as [`output_record`] would build it (the
/// same keys, order and values) without building it first: for responses that nothing
/// changes on the way out, it saves a map per record.
pub struct RecordRow<'a> {
    c: &'a Collection,
    fields: &'a [&'a Field],
    row: &'a Row,
    hide_email: bool,
}

impl<'a> RecordRow<'a> {
    pub fn new(
        c: &'a Collection,
        fields: &'a [&'a Field],
        row: &'a Row,
        email_visible: &Option<String>,
    ) -> Self {
        Self {
            c,
            fields,
            row,
            hide_email: email_hidden(fields, row, email_visible),
        }
    }
}

impl RecordRow<'_> {
    /// Fails as [`field_value`] would while the row is serialized, which can't tell why: the
    /// columns of one row are those of all the rows of a query.
    pub fn check(&self) -> Result<(), tokio_postgres::Error> {
        row_values(self.fields, self.row).map(drop)
    }
}

impl serde::Serialize for RecordRow<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.fields.len() + 2))?;
        map.serialize_entry("collectionId", &self.c.id)?;
        map.serialize_entry("collectionName", &self.c.name)?;
        for (i, f) in self.fields.iter().enumerate() {
            if self.hide_email && f.name == FIELD_EMAIL {
                continue;
            }
            let value = field_value(f, self.row, i).map_err(serde::ser::Error::custom)?;
            map.serialize_entry(&f.name, &value)?;
        }
        map.end()
    }
}
