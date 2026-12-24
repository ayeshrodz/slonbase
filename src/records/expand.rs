//! The `expand` query parameter (`expand=author,comments_via_post.author`), compatible with
//! PocketBase: related records are added under each record's `expand` key.
//!
//! - `field` expands a relation field: an object for single relations, a list for multiple
//!   ones (in the stored order, missing or forbidden records left out).
//! - `{collection}_via_{field}` expands back-relations: the records of `collection` whose
//!   relation `field` points to the record: a list, or the one record when a unique index on a
//!   single relation `field` allows only one.
//!
//! Related records are checked against their collection's `viewRule` (`listRule` for
//! back-relations) for the caller, and returned with the same field visibility as a
//! direct request. Unknown or forbidden paths are skipped, as in PocketBase.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Map, Value};

use super::access::{email_visible_sql, output_record, output_select, rule_sql};
use super::store::{ALIAS, visible_fields};
use super::values;
use crate::auth::RequestAuth;
use crate::collections::indexes::Index;
use crate::collections::model::{Collection, Field, FieldKind, RuleAction};
use crate::collections::schema::table_ref;
use crate::core::Core;
use crate::db::TextQuery;
use crate::error::ApiError;
use crate::filter::{Params, RequestContext, RequestInfo, quote_ident};

/// Maximum nesting of expanded relations (same as PocketBase).
pub const MAX_DEPTH: usize = 6;
/// Maximum records loaded per expanded path.
const MAX_RELATED: usize = 5000;
/// Maximum relations named in one `expand` (the nodes of its tree).
const MAX_NODES: usize = 24;
/// Maximum records put in the answer by one `expand`, counting each copy: a record that many
/// others refer to is copied into each of them, and a path that goes back and forth between two
/// collections multiplies the copies at every step.
const MAX_EXPANDED: usize = 50_000;

/// What a request is told when it asks for more than `MAX_EXPANDED`.
pub const BUDGET_MESSAGE: &str = "The expand parameter would return too many records. Expand fewer relations, or fewer records at once.";

/// The key of `data` that marks the refusal for asking for too many expanded records.
const BUDGET_KEY: &str = "expand";
const BUDGET_CODE: &str = "expand_too_large";
/// The same refusal when what this `expand` asks for is fine by itself, but the budget it
/// shares with others (the topics of one client) is spent.
const SHARED_BUDGET_CODE: &str = "expand_budget_spent";

/// How much one `expand` may ask for.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// Relations named (the nodes of the tree).
    pub nodes: usize,
    /// Records put in the answer, counting each copy.
    pub copies: usize,
    /// Whether naming more relations than `nodes` is refused. A request leaves the rest out, as
    /// PocketBase does; an event is refused, so that its subscription is sent no `expand` and
    /// not a part of it.
    pub refuse_overflow: bool,
}

impl Budget {
    /// One request.
    pub const REQUEST: Budget = Budget {
        nodes: MAX_NODES,
        copies: MAX_EXPANDED,
        refuse_overflow: false,
    };
    /// What a realtime subscription may have rendered for each event: an event is one record,
    /// and it is rendered for every subscriber, so the bound is far below a request's.
    pub const EVENT: Budget = Budget {
        nodes: 8,
        copies: 2_000,
        refuse_overflow: true,
    };
}

fn budget_code(err: &ApiError) -> Option<&str> {
    err.data
        .get(BUDGET_KEY)
        .and_then(|v| v.get("code"))
        .and_then(Value::as_str)
}

/// Whether `err` is a refusal for asking for too many expanded records (by itself, or for
/// what a shared budget has left).
pub fn is_budget_error(err: &ApiError) -> bool {
    matches!(
        budget_code(err),
        Some(BUDGET_CODE) | Some(SHARED_BUDGET_CODE)
    )
}

/// Whether `err` is the refusal for an `expand` that asks for too much by itself, whatever
/// else was spent.
pub fn is_own_budget_error(err: &ApiError) -> bool {
    budget_code(err) == Some(BUDGET_CODE)
}

fn refusal(code: &str) -> ApiError {
    let mut err = ApiError::bad_request(BUDGET_MESSAGE);
    err.data.insert(
        BUDGET_KEY.to_string(),
        serde_json::json!({ "code": code, "message": BUDGET_MESSAGE }),
    );
    err
}

pub fn budget_error() -> ApiError {
    refusal(BUDGET_CODE)
}

/// A parsed `expand` parameter.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Tree(BTreeMap<String, Tree>);

impl Tree {
    pub fn parse(raw: &str) -> Self {
        Self::parse_with(raw, MAX_NODES).0
    }

    /// [`Tree::parse`] with at most `max_nodes` relations, and whether some were left out.
    pub fn parse_with(raw: &str, max_nodes: usize) -> (Self, bool) {
        let mut tree = Tree::default();
        let mut cut = false;
        let mut nodes = 0;
        for path in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let mut node = &mut tree;
            for part in path.split('.').take(MAX_DEPTH) {
                if part.is_empty() {
                    break;
                }
                if !node.0.contains_key(part) {
                    // (what is past the limit is left out, as a relation that isn't there is)
                    if nodes >= max_nodes {
                        cut = true;
                        break;
                    }
                    nodes += 1;
                }
                node = node.0.entry(part.to_string()).or_default();
            }
        }
        (tree, cut)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub struct Context<'a> {
    pub core: &'a std::sync::Arc<Core>,
    pub auth: &'a RequestAuth,
    pub request: &'a RequestInfo,
    /// Records put in the answer so far (see `MAX_EXPANDED`).
    pub expanded: Arc<std::sync::atomic::AtomicUsize>,
    /// Records this `expand` alone has put in the answer; `expanded` may be shared.
    pub own: std::sync::atomic::AtomicUsize,
    /// How many records the answer may hold (see [`Budget`]).
    pub limit: usize,
}

/// What `record` and the records expanded in it count for when copied.
fn weight(record: &Value) -> usize {
    1 + match record.get("expand") {
        Some(Value::Object(map)) => map
            .values()
            .map(|v| match v {
                Value::Array(list) => list.iter().map(weight).sum(),
                other => weight(other),
            })
            .sum::<usize>(),
        _ => 0,
    }
}

impl Context<'_> {
    /// Counts the copies a level is about to make, before any is made, so that a request
    /// that asks for too many costs its queries and not the copies.
    fn reserve(&self, cost: usize) -> Result<(), ApiError> {
        // (a cost past the limit is the same refusal: capped, the sum can't wrap)
        let cost = cost.min(self.limit.saturating_add(1));
        use std::sync::atomic::Ordering::Relaxed;
        // too much by itself: refused without charging what is shared
        let own = self.own.fetch_add(cost, Relaxed).saturating_add(cost);
        if own > self.limit {
            return Err(budget_error());
        }
        let shared = self.expanded.fetch_add(cost, Relaxed).saturating_add(cost);
        if shared > self.limit {
            return Err(refusal(SHARED_BUDGET_CODE));
        }
        Ok(())
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Adds the expanded relations to `records` (API representations of records of `c`).
pub fn apply<'a>(
    ctx: &'a Context<'a>,
    c: Arc<Collection>,
    records: &'a mut [Value],
    tree: &'a Tree,
) -> BoxFuture<'a, Result<(), ApiError>> {
    Box::pin(async move {
        if records.is_empty() || tree.is_empty() {
            return Ok(());
        }
        let registry = ctx.core.registry();

        for (key, children) in &tree.0 {
            // forward relation
            if let Some(field) = visible_relation(&c, key, ctx.auth) {
                let FieldKind::Relation(options) = &field.kind else {
                    continue;
                };
                let target = if options.collection_id == c.id {
                    c.clone()
                } else {
                    match registry.by_id(&options.collection_id) {
                        Some(t) => t.clone(),
                        None => continue,
                    }
                };
                // as in PocketBase, every record gets an `expand` object once the path
                // resolves, even when there's nothing in it
                for record in records.iter_mut() {
                    expand_map(record);
                }
                let mut ids: Vec<String> = Vec::new();
                let mut seen = std::collections::HashSet::new();
                for record in records.iter() {
                    for id in values::as_strings(record.get(&field.name).unwrap_or(&Value::Null)) {
                        if seen.insert(id.clone()) {
                            ids.push(id);
                        }
                    }
                }
                if ids.is_empty() {
                    continue;
                }

                let mut related = fetch(ctx, &target, RuleAction::View, |params| {
                    format!(
                        "{ALIAS}.\"id\" IN (SELECT jsonb_array_elements_text(({})::jsonb))",
                        params.push(json_list(&ids))
                    )
                })
                .await?;
                apply(ctx, target.clone(), &mut related, children).await?;
                let by_id: HashMap<String, Value> = related
                    .into_iter()
                    .filter_map(|r| Some((r.get("id")?.as_str()?.to_string(), r)))
                    .collect();

                // what the copies below come to, weighed (once for each record) before any is made
                let weights: HashMap<&str, usize> = by_id
                    .iter()
                    .map(|(id, r)| (id.as_str(), weight(r)))
                    .collect();
                let mut cost = 0usize;
                for record in records.iter() {
                    let refs = values::as_strings(record.get(&field.name).unwrap_or(&Value::Null));
                    let taken = if field.is_multi() {
                        refs.len()
                    } else {
                        refs.len().min(1)
                    };
                    for id in &refs[..taken] {
                        cost = cost.saturating_add(weights.get(id.as_str()).copied().unwrap_or(0));
                    }
                }
                ctx.reserve(cost)?;

                for record in records.iter_mut() {
                    let refs = values::as_strings(record.get(&field.name).unwrap_or(&Value::Null));
                    let value = if field.is_multi() {
                        let mut list: Vec<Value> = Vec::new();
                        for id in &refs {
                            if let Some(r) = by_id.get(id) {
                                list.push(r.clone());
                            }
                        }
                        // none found (missing or forbidden): no key, as in PocketBase
                        if list.is_empty() {
                            continue;
                        }
                        Value::Array(list)
                    } else {
                        match refs.first().and_then(|id| by_id.get(id)) {
                            Some(r) => r.clone(),
                            None => continue,
                        }
                    };
                    expand_map(record).insert(key.clone(), value);
                }
                continue;
            }

            // back-relation: {collection}_via_{field}
            let Some((collection_name, field_name)) = key.rsplit_once("_via_") else {
                continue;
            };
            let Some(source) = registry.get(collection_name).cloned() else {
                continue;
            };
            let Some(field) = visible_relation(&source, field_name, ctx.auth) else {
                continue;
            };
            let points_here =
                matches!(&field.kind, FieldKind::Relation(o) if o.collection_id == c.id);
            if !points_here {
                continue;
            }
            for record in records.iter_mut() {
                expand_map(record);
            }
            let ids: Vec<String> = records
                .iter()
                .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
                .collect();
            let column = format!("{ALIAS}.{}", quote_ident(&field.name));
            let multi = field.is_multi();
            let single = !multi && holds_one_per_target(&source, &field.name);
            let mut related = fetch(ctx, &source, RuleAction::List, |params| {
                back_relation_condition(&column, multi, &ids, params)
            })
            .await?;
            apply(ctx, source.clone(), &mut related, children).await?;

            let requested: HashSet<&str> = ids.iter().map(String::as_str).collect();
            // a record is copied into each requested record it refers to: weighed once, and
            // counted before the first copy
            let mut cost = 0usize;
            for r in &related {
                let hits = values::as_strings(r.get(&field.name).unwrap_or(&Value::Null))
                    .iter()
                    .filter(|id| requested.contains(id.as_str()))
                    .count();
                if hits > 0 {
                    cost = cost.saturating_add(hits.saturating_mul(weight(r)));
                }
            }
            ctx.reserve(cost)?;
            let mut grouped: HashMap<String, Vec<Value>> = HashMap::new();
            for r in related {
                for id in values::as_strings(r.get(&field.name).unwrap_or(&Value::Null)) {
                    if requested.contains(id.as_str()) {
                        grouped.entry(id).or_default().push(r.clone());
                    }
                }
            }
            for record in records.iter_mut() {
                let id = record
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Some(mut list) = grouped.remove(&id) {
                    // (a list still, should the index have been dropped since the registry was
                    // read and more records came: none is left out)
                    let value = if single && list.len() == 1 {
                        list.swap_remove(0)
                    } else {
                        Value::Array(list)
                    };
                    expand_map(record).insert(key.clone(), value);
                }
            }
        }
        Ok(())
    })
}

/// Whether a unique index lets only one record of `c` refer to a given record with `field`.
/// An index that leaves some of the references out doesn't.
fn holds_one_per_target(c: &Collection, field: &str) -> bool {
    c.indexes
        .iter()
        .filter_map(|raw| Index::parse(raw).ok())
        .any(|i| i.unique_on(field).is_some() && i.covers_non_empty(field))
}

/// A relation field the caller may see.
fn visible_relation<'c>(c: &'c Collection, name: &str, auth: &RequestAuth) -> Option<&'c Field> {
    c.field(name)
        .filter(|f| matches!(f.kind, FieldKind::Relation(_)))
        .filter(|f| !f.hidden || auth.is_superuser())
}

/// The condition on a relation `column` that selects the records referring to any of `ids`, as
/// a back-relation expand fetches them.
pub fn back_relation_condition(
    column: &str,
    multi: bool,
    ids: &[String],
    params: &mut Params,
) -> String {
    let list = format!(
        "(SELECT jsonb_array_elements_text(({})::jsonb))",
        params.push(json_list(ids))
    );
    if multi {
        // (lists any of the ids: a GIN index on the column serves it)
        format!("{column} ?| ARRAY{list}")
    } else {
        format!("{column} IN {list}")
    }
}

fn json_list(ids: &[String]) -> String {
    Value::Array(ids.iter().cloned().map(Value::String).collect()).to_string()
}

fn expand_map(record: &mut Value) -> &mut Map<String, Value> {
    let obj = record.as_object_mut().expect("records are objects");
    obj.entry("expand")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .expect("expand is an object")
}

/// Loads the records of `c` matching `condition` that the caller may access with `action`.
async fn fetch(
    ctx: &Context<'_>,
    c: &Collection,
    action: RuleAction,
    condition: impl FnOnce(&mut Params) -> String,
) -> Result<Vec<Value>, ApiError> {
    // rules, and the enrich hooks, see these records as expanded ones
    let request = RequestInfo {
        context: RequestContext::Expand,
        ..ctx.request.clone()
    };
    let mut params = Params::default();
    let mut where_sql = condition(&mut params);
    match rule_sql(c, action, ctx.auth, &request, &mut params) {
        Ok(Some(rule)) => where_sql = format!("{where_sql} AND {rule}"),
        Ok(None) => {}
        Err(_) => return Ok(vec![]), // superusers only
    }
    let email_visible = email_visible_sql(c, ctx.auth, &request, &mut params)?;
    let fields = visible_fields(c, ctx.auth.is_superuser());
    let sql = format!(
        "SELECT {} FROM {} {ALIAS} WHERE {where_sql} ORDER BY {} LIMIT {MAX_RELATED}",
        output_select(&fields, &email_visible),
        table_ref(&c.name),
        super::store::row_order(c, ALIAS)
    );
    let client = ctx.core.db().get().await?;
    let rows = client
        .query_text(&sql, &params)
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    // (given back before the enrich hooks, which may need one: with a small pool, renders that
    // held theirs would leave the hooks none)
    drop(client);
    let mut records: Vec<Value> = rows
        .iter()
        .map(|row| output_record(c, &fields, row, &email_visible))
        .collect::<Result<_, _>>()?;
    super::api::enrich(ctx.core, &request, c, &mut records).await?;
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_budget_refusal_is_taken_for_it() {
        assert!(is_budget_error(&budget_error()));
        // the same words from elsewhere (a hook's error) are not it
        assert!(!is_budget_error(&ApiError::bad_request(BUDGET_MESSAGE)));
        assert!(!is_budget_error(&ApiError::bad_request("something else")));
    }

    #[test]
    fn an_event_may_name_fewer_relations_than_a_request() {
        let many = (0..30)
            .map(|i| format!("r{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let (tree, cut) = Tree::parse_with(&many, Budget::EVENT.nodes);
        assert_eq!((tree.0.len(), cut), (8, true));
        let (tree, cut) = Tree::parse_with(&many, Budget::REQUEST.nodes);
        assert_eq!((tree.0.len(), cut), (24, true));
        // a path that is within the limit, however often it is named, is not an overflow
        let (_, cut) = Tree::parse_with("a.b,a.b,a.c", Budget::EVENT.nodes);
        assert!(!cut);
    }

    #[test]
    fn the_parser_stops_at_the_node_limit() {
        fn count(t: &Tree) -> usize {
            t.0.values().map(|c| 1 + count(c)).sum()
        }
        // 30 distinct names: only MAX_NODES are kept
        let many = (0..30)
            .map(|i| format!("r{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(count(&Tree::parse(&many)), MAX_NODES);
        // paths that share a prefix cost one node for the shared part
        let shared = Tree::parse("a.b,a.c,a.b.d");
        assert_eq!(count(&shared), 4);
        // a path that already exists is still read after the limit is reached
        let raw = format!("{many},r0.deeper");
        let tree = Tree::parse(&raw);
        assert_eq!(count(&tree), MAX_NODES);
        assert!(
            !tree.0["r0"].0.contains_key("deeper"),
            "a new node past the limit is dropped"
        );
        let raw = format!(
            "{},r0",
            (0..MAX_NODES)
                .map(|i| format!("r{i}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(count(&Tree::parse(&raw)), MAX_NODES);
    }

    #[test]
    fn parses_expand() {
        let tree = Tree::parse("author, comments_via_post.author,author.org , ,x..y");
        let keys: Vec<&String> = tree.0.keys().collect();
        assert_eq!(keys, ["author", "comments_via_post", "x"]);
        assert!(tree.0["author"].0.contains_key("org"));
        assert!(tree.0["comments_via_post"].0.contains_key("author"));
        assert!(tree.0["x"].is_empty(), "stops at an empty part");

        let deep = Tree::parse("a.b.c.d.e.f.g.h");
        let mut depth = 0;
        let mut node = &deep;
        while let Some((_, child)) = node.0.iter().next() {
            depth += 1;
            node = child;
        }
        assert_eq!(depth, MAX_DEPTH);
    }
}
