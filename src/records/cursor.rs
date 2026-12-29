//! Keyset pagination: `?cursor=` pages a list by where the last page ended rather than by
//! `OFFSET`, so a deep page costs what the first does and rows added or removed before it
//! don't shift it. The records lists and the logs use it; "record" below is a log entry there.
//!
//! A cursor holds the last record's values of what the list is sorted by, among them its place
//! in the order of insertion, so it is encrypted under a key derived from the installation's
//! secret: it says nothing to who holds it, and can't be made up or altered. It opens only for
//! the collection and sort it was made for, and only for the caller who made it: what a sort
//! orders by, and which records the last page held, depend on who asks (hidden fields, list
//! rules on `@request.auth`, emails shown to their owner).

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use tokio_postgres::Row;

use crate::auth::RequestAuth;
use crate::collections::model::Collection;
use crate::error::ApiError;
use crate::filter::{Params, SortKey};

/// A sort key's value in a record: its SQL type and its text, `None` for `NULL`.
type Position = Vec<(String, Option<String>)>;

/// The conditions for what comes after a position.
pub struct After {
    /// The records after it.
    pub condition: String,
    /// When the first sort key has its `NULL`s after all values: those records, which come
    /// after the ones of `condition`. Asked for apart, so that an index on the key can start
    /// `condition`'s scan at the position (an `OR ... IS NULL` in it would read from the
    /// start).
    pub nulls: Option<String>,
}

/// The keyset side of one list request.
pub struct Keyset {
    key: LessSafeKey,
    /// What a cursor is for: the collection, the caller and the sort.
    context: Vec<u8>,
    keys: Vec<SortKey>,
    /// Where the page starts after; `None` for the first page.
    position: Option<Position>,
}

fn invalid() -> ApiError {
    ApiError::bad_request("Invalid cursor.")
}

impl Keyset {
    /// `raw` is the request's cursor: empty for the first page.
    pub fn new(
        secret: &[u8],
        c: &Collection,
        auth: &RequestAuth,
        sort: &str,
        keys: &[SortKey],
        raw: &str,
    ) -> Result<Self, ApiError> {
        if keys.iter().any(|k| k.random) {
            return Err(ApiError::bad_request("A cursor can't page a random order."));
        }
        // records at the same distance have no order to go on from, and a vector index scan is
        // approximate: pages would skip or repeat records
        if crate::filter::sort::sorts_by_nearest(sort) {
            return Err(ApiError::bad_request(
                "A cursor can't page a @nearest() order: use page.",
            ));
        }
        let derived = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA256, secret),
            b"slonbase list cursor v1",
        );
        let key = UnboundKey::new(&AES_256_GCM, derived.as_ref())
            .map_err(|_| ApiError::internal(anyhow::anyhow!("no cursor key")))?;
        // (empty for a guest)
        let caller = auth.any_record();
        let mut keyset = Self {
            key: LessSafeKey::new(key),
            context: format!(
                "{}\0{}\0{}\0{}\0{sort}",
                c.id,
                auth.is_superuser(),
                caller.map_or("", |r| r.collection.id.as_str()),
                caller.map_or("", |r| r.id()),
            )
            .into_bytes(),
            keys: keys.to_vec(),
            position: None,
        };
        if !raw.is_empty() {
            keyset.position = Some(keyset.open(raw).ok_or_else(invalid)?);
        }
        Ok(keyset)
    }

    fn open(&self, raw: &str) -> Option<Position> {
        let mut sealed = B64.decode(raw).ok()?;
        if sealed.len() <= NONCE_LEN {
            return None;
        }
        let mut body = sealed.split_off(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(&sealed).ok()?;
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(&self.context), &mut body)
            .ok()?;
        let position: Position = serde_json::from_slice(plain).ok()?;
        let readable =
            position.len() == self.keys.len() && position.iter().all(|(ty, _)| is_type_name(ty));
        readable.then_some(position)
    }

    fn seal(&self, position: &Position) -> Result<String> {
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("no random bytes"))?;
        let mut body = serde_json::to_vec(position)?;
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&self.context),
                &mut body,
            )
            .map_err(|_| anyhow::anyhow!("a cursor couldn't be sealed"))?;
        let mut sealed = nonce.to_vec();
        sealed.append(&mut body);
        Ok(B64.encode(sealed))
    }

    /// The columns to select besides the record's, from which [`Keyset::next`] reads.
    pub fn select(&self) -> String {
        let columns: Vec<String> = self
            .keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                format!(
                    "({sql})::text AS _cursor{i}, pg_typeof({sql})::text AS _cursor_type{i}",
                    sql = k.sql
                )
            })
            .collect();
        columns.join(", ")
    }

    /// The cursor that asks for what comes after `row`.
    pub fn next(&self, row: &Row) -> Result<String> {
        let position = (0..self.keys.len())
            .map(|i| {
                let ty: String = row.try_get(format!("_cursor_type{i}").as_str())?;
                let value: Option<String> = row.try_get(format!("_cursor{i}").as_str())?;
                Ok((ty, value))
            })
            .collect::<Result<Position>>()
            .context("reading the position of a record")?;
        self.seal(&position)
    }

    /// The queries of a page of the rows `matching`: the condition of the first and, for the
    /// rows a second takes when those run out (see [`After::nulls`]), its condition and
    /// parameters. `params` is the first query's.
    pub fn page(&self, matching: &str, params: &mut Params) -> (String, Option<(String, Params)>) {
        let tail_params = params.clone();
        let Some(after) = self.after(params) else {
            return (matching.to_string(), None);
        };
        let tail = after
            .nulls
            .map(|nulls| (format!("{matching} AND {nulls}"), tail_params));
        (format!("{matching} AND {}", after.condition), tail)
    }

    /// Cuts rows read one beyond a page to the page, and returns the cursor of what comes after
    /// it: empty after the last page.
    pub fn cut(&self, rows: &mut Vec<Row>, per_page: i64) -> Result<String> {
        let more = rows.len() as i64 > per_page;
        rows.truncate(per_page as usize);
        match rows.last() {
            Some(last) if more => self.next(last),
            _ => Ok(String::new()),
        }
    }

    /// The conditions for the records after the cursor's position, `None` on the first page.
    pub fn after(&self, params: &mut Params) -> Option<After> {
        // (the types come from `pg_typeof`, and `open` took nothing but type names)
        let values: Vec<Option<String>> = self
            .position
            .as_ref()?
            .iter()
            .map(|(ty, value)| {
                value
                    .as_ref()
                    .map(|v| format!("({})::{ty}", params.push(v.clone())))
            })
            .collect();
        Some(after(&self.keys, &values))
    }
}

/// The names PostgreSQL gives types of its own that are more than one word.
const WORDED_TYPES: [&str; 7] = [
    "bit varying",
    "character varying",
    "double precision",
    "time with time zone",
    "time without time zone",
    "timestamp with time zone",
    "timestamp without time zone",
];

/// Whether `text` is one type's name, as `pg_typeof` writes it, and nothing more: it goes into
/// SQL as it is, and whoever learns the installation's secret can write a cursor.
fn is_type_name(mut text: &str) -> bool {
    while let Some(element) = text.strip_suffix("[]") {
        text = element;
    }
    if WORDED_TYPES.contains(&text) {
        return true;
    }
    // a name, or a schema's and a name
    match after_identifier(text) {
        Some("") => true,
        Some(rest) => rest.strip_prefix('.').and_then(after_identifier) == Some(""),
        None => false,
    }
}

/// What follows the identifier `text` starts with, quoted or not.
fn after_identifier(text: &str) -> Option<&str> {
    let Some(mut quoted) = text.strip_prefix('"') else {
        let end = text
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(text.len());
        let starts = text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
        return starts.then(|| &text[end..]);
    };
    loop {
        let rest = &quoted[quoted.find('"')? + 1..];
        // two quotes are a quote of the name
        match rest.strip_prefix('"') {
            Some(more) => quoted = more,
            None => return Some(rest),
        }
    }
}

/// The records that sort after the values (SQL for each key, `None` for `NULL`): the first key
/// is after its value, or equal and the second is, and so on.
fn after(keys: &[SortKey], values: &[Option<String>]) -> After {
    let mut terms = Vec::new();
    let mut same: Vec<String> = Vec::new();
    // the first key's `NULL`s come later, apart from the rest (see `After::nulls`)
    let mut nulls = None;
    for (i, (key, value)) in keys.iter().zip(values).enumerate() {
        let sql = &key.sql;
        let beyond = match value {
            Some(value) => {
                let op = if key.desc { "<" } else { ">" };
                let null_after = key.nullable && !key.nulls_first;
                if null_after && i == 0 {
                    nulls = Some(format!("{sql} IS NULL"));
                }
                Some(if null_after && i > 0 {
                    format!("({sql} {op} {value} OR {sql} IS NULL)")
                } else {
                    format!("{sql} {op} {value}")
                })
            }
            // after NULL come the values, or nothing
            None => key.nulls_first.then(|| format!("{sql} IS NOT NULL")),
        };
        if let Some(beyond) = beyond {
            let mut term = same.clone();
            term.push(beyond);
            terms.push(format!("({})", term.join(" AND ")));
        }
        same.push(match value {
            Some(value) => format!("{sql} = {value}"),
            None => format!("{sql} IS NULL"),
        });
    }
    let mut condition = if terms.is_empty() {
        "FALSE".to_string()
    } else {
        format!("({})", terms.join(" OR "))
    };
    // the first key's bound, said on its own, is where an index on it starts the scan
    if let (Some(key), Some(Some(value))) = (keys.first(), values.first()) {
        let op = if key.desc { "<=" } else { ">=" };
        condition = format!("{} {op} {value} AND {condition}", key.sql);
    }
    After { condition, nulls }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(sql: &str, desc: bool, nullable: bool) -> SortKey {
        SortKey::new(sql.into(), desc, nullable)
    }

    /// A type name goes into the SQL of the next page as it is.
    #[test]
    fn only_a_type_name_is_read_as_one() {
        for name in [
            "text",
            "text[]",
            "int8",
            "double precision",
            "timestamp with time zone",
            "character varying[]",
            "\"char\"",
            "public.mood",
            "\"My Schema\".\"a \"\"b\"\"\"",
        ] {
            assert!(is_type_name(name), "{name}");
        }
        for name in [
            "",
            "text OR true",
            "text) OR (true",
            "text;SELECT 1",
            "text--",
            "\"a\" OR \"b\"",
            "a.b.c",
            "1text",
            "text []",
        ] {
            assert!(!is_type_name(name), "{name}");
        }
    }

    /// Even a cursor sealed with the right key is refused for such a name.
    #[test]
    fn a_sealed_cursor_with_more_than_a_type_is_refused() {
        let key = UnboundKey::new(&AES_256_GCM, &[7; 32]).unwrap();
        let keyset = Keyset {
            key: LessSafeKey::new(key),
            context: b"list".to_vec(),
            keys: vec![self::key("t._seq", false, false)],
            position: None,
        };
        let cursor = |ty: &str| keyset.seal(&vec![(ty.into(), Some("1".into()))]).unwrap();
        assert!(keyset.open(&cursor("bigint")).is_some());
        assert!(keyset.open(&cursor("bigint) OR (true")).is_none());
    }

    #[test]
    fn conditions() {
        // the first key's bound starts an index scan
        let keys = [key("a", true, false), key("t._seq", false, false)];
        let found = after(&keys, &[Some("$1".into()), Some("$2".into())]);
        assert_eq!(
            found.condition,
            "a <= $1 AND ((a < $1) OR (a = $1 AND t._seq > $2))"
        );
        assert!(found.nulls.is_none());

        // ascending, NULLs come last: they are asked for apart
        let keys = [key("a", false, true), key("t._seq", false, false)];
        let found = after(&keys, &[Some("$1".into()), Some("$2".into())]);
        assert_eq!(
            found.condition,
            "a >= $1 AND ((a > $1) OR (a = $1 AND t._seq > $2))"
        );
        assert_eq!(found.nulls.as_deref(), Some("a IS NULL"));

        // among the NULLs only the later keys move on
        let found = after(&keys, &[None, Some("$1".into())]);
        assert_eq!(found.condition, "((a IS NULL AND t._seq > $1))");
        assert!(found.nulls.is_none());
    }
}
