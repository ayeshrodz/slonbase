//! Custom realtime topics: clients subscribe to `custom/<name>`, and SQL or hooks publish to
//! it with `_slonbase.publish(name, data)`. Who may receive is the `realtime.topics` setting.

use crate::collections::model::Collection;
use crate::collections::store::Registry;
use crate::filter::{CompileError, Params, RequestInfo, Scope, rule_to_sql, to_sql};
use crate::settings::TopicRule;

/// What the events of published messages have as their collection (no collection's id).
pub const EVENTS_COLLECTION: &str = "@topic";
/// What a subscription's topic starts with, before the `/` (`custom/<name>`). A collection of
/// this name keeps its record topics: nothing published is sent while there is one.
pub const COLLECTION: &str = "custom";

const MAX_NAME: usize = 100;

/// Whether `name` can be published to (as `_slonbase.publish` checks).
fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

/// Whether `pattern` is a name, or the start of names followed by `*`.
pub fn valid_pattern(pattern: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some("") => true,
        Some(start) => valid_name(start),
        None => valid_name(pattern),
    }
}

/// The rule for a topic, and what its `*` stood for: the topic's own entry first, else the
/// wildcard with the longest start.
pub fn rule_for<'a>(topics: &'a [TopicRule], name: &'a str) -> Option<(&'a TopicRule, &'a str)> {
    if let Some(exact) = topics.iter().find(|t| t.name == name) {
        return Some((exact, ""));
    }
    topics
        .iter()
        .filter_map(|t| {
            let rest = name.strip_prefix(t.name.strip_suffix('*')?)?;
            Some((t, rest))
        })
        .min_by_key(|(_, rest)| rest.len())
}

/// The condition of a topic's rule: a rule reads who asks and other collections, having no
/// record of its own.
pub fn condition(rule: &str, request: &RequestInfo, params: &mut Params) -> Result<String, String> {
    compiled(rule, request, params, rule_to_sql)
}

fn compiled(
    rule: &str,
    request: &RequestInfo,
    params: &mut Params,
    compile: fn(&str, &Scope, &mut Params) -> Result<String, CompileError>,
) -> Result<String, String> {
    let no_record: Collection =
        serde_json::from_value(serde_json::json!({ "name": "topic" })).expect("a collection");
    let scope = Scope {
        collection: &no_record,
        alias: "t",
        request,
        allow_hidden: true,
    };
    compile(rule, &scope, params).map_err(|e| e.to_string())
}

/// What is wrong with a rule, if anything, against the collections there are.
pub fn check_rule(rule: &str, registry: &Registry) -> Option<String> {
    if rule.trim().is_empty() {
        return None;
    }
    let mut request = RequestInfo::new("GET");
    request.registry = Some(std::sync::Arc::new(registry.clone()));
    // (as a rule being saved is read, not as one that is stored)
    compiled(rule, &request, &mut Params::default(), to_sql).err()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn topic(name: &str) -> TopicRule {
        TopicRule {
            name: name.into(),
            rule: None,
        }
    }

    #[test]
    fn names_and_patterns() {
        for good in ["a", "room:12", "a.b-c_d", "room-*", "*"] {
            assert!(valid_pattern(good), "{good}");
        }
        for bad in ["", "a/b", "a*b", "a b", "a?x", &"x".repeat(101)] {
            assert!(!valid_pattern(bad), "{bad}");
        }
    }

    #[test]
    fn a_rule_being_saved_takes_no_path_variable() {
        let rule = "jsonPath(x, '$v') = true";
        assert!(check_rule(rule, &Registry::new(Vec::new())).is_some());
    }

    #[test]
    fn the_closest_entry_wins() {
        let topics = [
            topic("*"),
            topic("room-*"),
            topic("room-1*"),
            topic("room-12"),
        ];
        let found =
            |name| rule_for(&topics, name).map(|(t, rest)| (t.name.clone(), rest.to_string()));
        assert_eq!(found("room-12"), Some(("room-12".into(), "".into())));
        assert_eq!(found("room-13"), Some(("room-1*".into(), "3".into())));
        assert_eq!(found("room-2"), Some(("room-*".into(), "2".into())));
        assert_eq!(found("other"), Some(("*".into(), "other".into())));
        assert_eq!(rule_for(&topics[1..], "other"), None);
    }
}
