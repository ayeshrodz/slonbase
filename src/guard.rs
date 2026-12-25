//! Request guards from the settings: rate limits (`rateLimits`) and the superuser IP
//! allowlist (`superuserIPs`), compatible with PocketBase.
//!
//! Rate limit rules match, in order, `{collection}:{action}` and `*:{action}` labels (for
//! collection endpoints, e.g. `users:auth`, `*:create`), then `METHOD /path` and `/path`
//! exactly, then labels ending in `/` as path prefixes (`/api/`). Each rule allows
//! `maxRequests` per `duration` seconds per client IP, in fixed windows. Superusers and
//! `excludedIPs` aren't limited. Limits are kept in memory, per instance.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::app::App;
use crate::auth::{RequestAuth, token_from_header, try_authenticate};
use crate::collections::store::Registry;
use crate::core::Core;
use crate::error::ApiError;
use crate::policy::{self, Caller, Operation, Refusal};
use crate::settings::{RateLimitRule, RateLimits};

/// The client's IP (from the connection or a trusted proxy header), for handlers.
#[derive(Debug, Clone, Copy)]
pub struct ClientIp(pub Option<IpAddr>);

/// The caller, resolved by the guard so the auth extractor doesn't verify the token again.
#[derive(Debug, Clone)]
pub struct ResolvedAuth(pub RequestAuth);

/// The caller, resolved before the guard (by the maintenance check in `http_policy`), so the
/// guard doesn't resolve the credentials a second time.
#[derive(Debug, Clone)]
pub(crate) struct EarlyAuth(pub RequestAuth);

/// The request's path as the handlers read it (see [`crate::roles::canonical_path`]), worked out
/// by `http_policy` for the guard, so that it is worked out once a request. `sent` is the path it
/// was worked out from.
#[derive(Debug, Clone)]
pub(crate) struct CanonicalPath {
    pub sent: String,
    pub path: Option<String>,
}

/// The path of `request` as the handlers read it: the one `http_policy` worked out, else worked
/// out here (`None`: a collection in the path no handler could read, see
/// [`crate::roles::canonical_path`]).
fn canonical_path_of(request: &mut Request, registry: &Registry) -> Option<String> {
    match request.extensions_mut().remove::<CanonicalPath>() {
        Some(found) if found.sent == request.uri().path() => found.path,
        _ => crate::roles::canonical_path(request.uri().path(), registry),
    }
}

/// What the credentials of the `Authorization` header resolve to: an API key acts for its
/// superuser with the key's role, a token for its record (nothing when neither is valid).
pub(crate) async fn resolve_credentials(
    core: &Core,
    token: &str,
    ip: Option<IpAddr>,
) -> Result<RequestAuth, ApiError> {
    if !crate::roles::is_api_key(token) {
        return try_authenticate(core, token).await;
    }
    Ok(
        match crate::roles::authenticate_key(core, token, ip).await? {
            Some((record, role, key)) => RequestAuth {
                superuser: Some(record),
                record: None,
                role: Some(role),
                credential: crate::auth::Credential {
                    token_expires: None,
                    api_key: Some(key),
                },
            },
            None => RequestAuth::default(),
        },
    )
}

/// Whether a superuser may act from `ip` (always, when the allowlist is empty).
pub fn superuser_ip_allowed(allowlist: &[String], ip: Option<IpAddr>) -> bool {
    allowlist.is_empty() || ip.is_some_and(|ip| crate::ip::in_any(allowlist, ip))
}

/// Whether a request runs a `GET` handler: the router answers a `HEAD` with the `GET` handler of
/// the route, so it counts against the same limits.
fn is_get(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
}

/// The actions of collection endpoints, as rate limit tags (PocketBase's names).
fn collection_tags(method: &Method, rest: &[&str]) -> &'static [&'static str] {
    let method = if is_get(method) {
        "GET"
    } else {
        method.as_str()
    };
    match (method, rest) {
        ("GET", ["records"]) => &["list"],
        // (totals over what a list shows: the same budget)
        ("GET", ["aggregate"]) => &["list"],
        ("GET", ["records", _, "history"]) => &["view"],
        ("POST", ["records"]) => &["create"],
        ("GET", ["records", _]) => &["view"],
        ("PATCH", ["records", _]) => &["update"],
        ("DELETE", ["records", _]) => &["delete"],
        ("GET", ["auth-methods"]) => &["listAuthMethods"],
        ("POST", ["auth-refresh"]) => &["authRefresh"],
        ("POST", ["auth-with-password"]) => &["authWithPassword", "auth"],
        ("POST", ["auth-with-oauth2"]) => &["authWithOAuth2", "auth"],
        ("POST", ["auth-with-otp"]) => &["authWithOTP", "auth"],
        ("POST", ["request-otp"]) => &["requestOTP"],
        ("POST", ["request-password-reset"]) => &["requestPasswordReset"],
        ("POST", ["confirm-password-reset"]) => &["confirmPasswordReset"],
        ("POST", ["request-verification"]) => &["requestVerification"],
        ("POST", ["confirm-verification"]) => &["confirmVerification"],
        ("POST", ["request-email-change"]) => &["requestEmailChange"],
        ("POST", ["confirm-email-change"]) => &["confirmEmailChange"],
        _ => &[],
    }
}

/// The rule labels of a request in groups, most specific first, and the limiter key prefix.
/// `path` is the canonical path (see [`crate::roles::canonical_path`]); `sent` is the path as the
/// client wrote it. A group holds a label of each (`POST /api/collections/posts/records` and
/// `POST /api/collections/pbc_…/records`), so a rule written with a collection's id still
/// applies, and with the precedence it had: see [`find_rule`].
fn labels(
    method: &Method,
    path: &str,
    sent: &str,
    registry: &Registry,
) -> (Vec<Vec<String>>, Option<String>) {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let (collection, tags): (Option<&str>, &[&str]) = match segments.as_slice() {
        ["api", "collections", c, rest @ ..] => (Some(*c), collection_tags(method, rest)),
        ["api", "files", c, _, _] if is_get(method) => (Some(*c), &["file"]),
        _ => (None, &[]),
    };
    tagged_labels(method, path, sent, registry, collection, tags)
}

/// The rule labels and limiter key of each limit a request counts against (see [`labels`]):
/// one, but an upsert (`PUT` on a collection's records) is a create or an update, and counts
/// against the limits of both, with the counters of a create and of an update.
fn limit_labels(
    method: &Method,
    path: &str,
    sent: &str,
    registry: &Registry,
) -> Vec<(Vec<Vec<String>>, Option<String>)> {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    match segments.as_slice() {
        ["api", "collections", c, "records"] if method == Method::PUT => [["create"], ["update"]]
            .iter()
            .map(|tags| tagged_labels(method, path, sent, registry, Some(*c), tags))
            .collect(),
        _ => vec![labels(method, path, sent, registry)],
    }
}

/// The rules a request that matched `route` counts against, each with its limiter key prefix,
/// and the labels they were looked up by. A list asked for in a body counts against the list's
/// limits, and a rule written for the `POST` itself is a further limit: asking with a body is
/// never a way round a limit on the list.
fn met_rules<'a>(
    rules: &'a RateLimits,
    method: &Method,
    route: &str,
    path: &str,
    sent: &str,
    registry: &Registry,
    audiences: &[&str],
) -> (Vec<(&'a RateLimitRule, Option<String>)>, Vec<String>) {
    let read = crate::policy::posted_list(method, route, path);
    let limits = match &read {
        Some(read) => {
            let read_sent = crate::policy::posted_list(method, route, sent);
            let read_sent = read_sent.unwrap_or_else(|| sent.to_string());
            limit_labels(&Method::GET, read, &read_sent, registry)
        }
        None => limit_labels(method, path, sent, registry),
    };
    let mut met = Vec::new();
    let mut labels = Vec::new();
    for (groups, key) in &limits {
        labels.extend(groups.concat());
        met.extend(find_rule(rules, groups, audiences).map(|rule| (rule, key.clone())));
    }
    if read.is_some() {
        let mut own = vec![
            vec![format!("{method} {path}"), format!("{method} {sent}")],
            vec![path.to_string(), sent.to_string()],
        ];
        own.iter_mut().for_each(Vec::dedup);
        // (a rule the list's labels name too, such as `/api/`, was weighed with them)
        let of_the_list = |rule: &RateLimitRule| labels.iter().any(|label| names(rule, label));
        met.extend(
            find_rule_where(rules, &own, audiences, |rule| !of_the_list(rule))
                .map(|rule| (rule, None)),
        );
        labels.extend(own.concat());
    }
    (met, labels)
}

/// Whether `rule` is one for `label`: by name, or as a prefix of it (a label ending in `/`).
fn names(rule: &RateLimitRule, label: &str) -> bool {
    rule.label == label
        || (rule.label.ends_with('/') && format!("{label}/").starts_with(&rule.label))
}

fn tagged_labels(
    method: &Method,
    path: &str,
    sent: &str,
    registry: &Registry,
    collection: Option<&str>,
    tags: &[&str],
) -> (Vec<Vec<String>>, Option<String>) {
    let mut labels = Vec::new();
    let mut collection_key = None;
    if let (Some(c), false) = (collection.and_then(|c| registry.get(c)), tags.is_empty()) {
        for tag in tags {
            labels.push(vec![format!("{}:{tag}", c.name)]);
        }
        for tag in tags {
            labels.push(vec![format!("*:{tag}")]);
        }
        // like PocketBase, collection rules count per collection and endpoint: the endpoint is
        // its tags, not the path, which holds a record's id or a file's name that a client picks
        // (one counter, and so one more entry kept, for every one it tries)
        collection_key = Some(format!("{}:{}", c.id, tags.join(",")));
    }
    // a rule written for the `GET` of a path applies to its `HEAD` too
    let methods: &[&str] = if *method == Method::HEAD {
        &["HEAD", "GET"]
    } else {
        &[method.as_str()]
    };
    let mut with_method: Vec<String> = methods.iter().map(|m| format!("{m} {path}")).collect();
    let mut bare = vec![path.to_string()];
    if sent != path {
        with_method.extend(methods.iter().map(|m| format!("{m} {sent}")));
        bare.push(sent.to_string());
    }
    labels.push(with_method);
    labels.push(bare);
    (labels, collection_key)
}

/// PocketBase's rule lookup: for each group of labels in order, a rule naming one of them
/// exactly, then a prefix rule (a label ending in `/`) one of them starts with. The labels of a
/// group (a path as the handler reads it and as it was sent) are looked up together, so neither
/// form's rule loses to a broader rule matched through the other.
fn find_rule<'a>(
    rules: &'a RateLimits,
    labels: &[Vec<String>],
    audiences: &[&str],
) -> Option<&'a RateLimitRule> {
    find_rule_where(rules, labels, audiences, |_| true)
}

/// [`find_rule`] among the rules `wanted` takes.
fn find_rule_where<'a>(
    rules: &'a RateLimits,
    labels: &[Vec<String>],
    audiences: &[&str],
    wanted: impl Fn(&RateLimitRule) -> bool,
) -> Option<&'a RateLimitRule> {
    let allowed =
        |rule: &RateLimitRule| audiences.contains(&rule.audience.as_str()) && wanted(rule);
    for group in labels {
        if let Some(rule) = rules
            .rules
            .iter()
            .find(|r| group.contains(&r.label) && allowed(r))
        {
            return Some(rule);
        }
        if let Some(rule) = rules
            .rules
            .iter()
            .filter(|r| r.label.ends_with('/'))
            .find(|r| {
                group
                    .iter()
                    .any(|label| format!("{label}/").starts_with(&r.label))
                    && allowed(r)
            })
        {
            return Some(rule);
        }
    }
    None
}

struct Window {
    started: Instant,
    remaining: u32,
    duration: u64,
}

/// What a count came to: `Err` once over a limit, with the seconds until its window ends.
type Counted = Result<(), u32>;

/// Fixed-window counters, per limiter and client.
#[derive(Default)]
pub struct RateLimiter {
    windows: Mutex<HashMap<(String, IpAddr), Window>>,
    /// When the shared counters last failed (seconds since the Unix epoch, 0: never).
    degraded_at: std::sync::atomic::AtomicU64,
    /// When the full map was last swept (seconds since the Unix epoch), so a flood of distinct
    /// clients costs one sweep a second, not one per request.
    swept_at: std::sync::atomic::AtomicU64,
}

/// The most counters held in memory before the ended ones are dropped at once.
const MAX_WINDOWS: usize = 200_000;

/// For how long after a failure of the shared counters Health reports the rate limits as
/// degraded.
pub const DEGRADED_REPORT_SECONDS: u64 = 15 * 60;

impl RateLimiter {
    /// Counts one; `Err` once over, with the seconds until the window ends.
    fn allow(&self, limiter: String, client: IpAddr, rule: &RateLimitRule) -> Counted {
        let now = Instant::now();
        let mut windows = self.windows.lock().expect("rate limiter lock");
        // many distinct clients can't grow the map without bound between prunes: past the cap,
        // windows that ended are dropped first
        if windows.len() >= MAX_WINDOWS {
            let t = unix_now();
            if self.swept_at.swap(t, std::sync::atomic::Ordering::Relaxed) != t {
                windows.retain(|_, w| now.duration_since(w.started).as_secs() < w.duration);
                // still full of running windows: the oldest tenth is dropped to make room (at
                // most once a second, so a flood of new clients costs bounded memory and CPU)
                if windows.len() >= MAX_WINDOWS {
                    let mut started: Vec<Instant> = windows.values().map(|w| w.started).collect();
                    let cut = started.len() / 10;
                    let (_, cutoff, _) = started.select_nth_unstable(cut);
                    let cutoff = *cutoff;
                    windows.retain(|_, w| w.started > cutoff);
                }
            }
            // a flood within the same second: a new client isn't tracked until room frees up,
            // clients already counted stay limited
            if windows.len() >= MAX_WINDOWS && !windows.contains_key(&(limiter.clone(), client)) {
                return Ok(());
            }
        }
        let window = windows.entry((limiter, client)).or_insert(Window {
            started: now,
            remaining: rule.max_requests,
            duration: rule.duration,
        });
        if now.duration_since(window.started).as_secs() >= window.duration {
            window.started = now;
            window.remaining = rule.max_requests;
        }
        if window.remaining == 0 {
            // (whole seconds, rounded up: the elapsed ones are rounded down)
            let elapsed = now.duration_since(window.started).as_secs();
            return Err(retry_seconds(window.duration.saturating_sub(elapsed)));
        }
        window.remaining -= 1;
        Ok(())
    }

    /// Seconds since the shared counters last failed, if they did in the last
    /// [`DEGRADED_REPORT_SECONDS`].
    pub fn degraded_for(&self) -> Option<u64> {
        let at = self.degraded_at.load(std::sync::atomic::Ordering::Relaxed);
        let now = unix_now();
        (at > 0 && now.saturating_sub(at) < DEGRADED_REPORT_SECONDS).then(|| now.saturating_sub(at))
    }

    /// Records a failure of the shared counters; true when it's the first in a minute (so the
    /// caller logs it).
    fn mark_degraded(&self) -> bool {
        let now = unix_now();
        let before = self
            .degraded_at
            .swap(now, std::sync::atomic::Ordering::Relaxed);
        now.saturating_sub(before) >= 60
    }

    /// Forgets all counters (when the rules change).
    pub fn reset(&self) {
        self.windows.lock().expect("rate limiter lock").clear();
    }

    /// Forgets clients whose window ended a while ago.
    pub fn prune(&self) {
        let now = Instant::now();
        self.windows
            .lock()
            .expect("rate limiter lock")
            .retain(|_, w| now.duration_since(w.started).as_secs() < w.duration + 1800);
    }
}

/// How often each account may be sent each kind of auth email (verification, password reset,
/// email change, OTP) on request, by default (`security.authEmailInterval`).
pub const MAIL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// One auth email of each kind per account per [`MAIL_INTERVAL`], in memory: what
/// [`claim_mail`] falls back to when the database can't be reached.
#[derive(Default)]
pub struct MailThrottle {
    sent: Mutex<HashMap<MailKey, (Instant, String)>>,
}

/// An account (`collection/record`) and an email kind; mapped to when it was last sent and
/// what it sent (an OTP's id).
type MailKey = (String, &'static str);

impl MailThrottle {
    /// Forgets what was sent here.
    pub fn reset(&self) {
        self.sent.lock().expect("mail throttle lock").clear();
    }

    /// Claims `kind` for the account now, remembering `sent` (an OTP's id): `Err` with what
    /// was sent last when it's too soon.
    pub fn claim(
        &self,
        account: &str,
        kind: &'static str,
        sent: &str,
        interval: std::time::Duration,
    ) -> Result<(), String> {
        let now = Instant::now();
        let mut map = self.sent.lock().expect("mail throttle lock");
        map.retain(|_, (at, _)| now.duration_since(*at) < interval);
        match map.entry((account.to_string(), kind)) {
            std::collections::hash_map::Entry::Occupied(last) => Err(last.get().1.clone()),
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert((now, sent.to_string()));
                Ok(())
            }
        }
    }
}

/// One auth email of each kind per account per [`MAIL_INTERVAL`], however many requests ask
/// for it (from however many addresses, through however many instances), so the request
/// endpoints can't be used to flood someone's inbox. `Ok` claims the email, remembering
/// `sent` (an OTP's id); `Err` has what was sent last when it's too soon. Counted in the
/// database, so the instances share it (in memory if the database can't be reached).
pub async fn claim_mail(
    core: &Core,
    account: &str,
    kind: &'static str,
    sent: &str,
) -> Result<(), String> {
    match shared_claim_mail(core, account, kind, sent).await {
        Ok(claimed) => claimed,
        Err(err) => {
            tracing::debug!(error = %format!("{err:#}"), "shared mail throttle failed; counting here");
            core.mail_throttle
                .claim(account, kind, sent, mail_interval(core))
        }
    }
}

fn mail_interval(core: &Core) -> std::time::Duration {
    std::time::Duration::from_secs(u64::from(
        core.settings().security.auth_email_interval.max(1),
    ))
}

async fn shared_claim_mail(
    core: &Core,
    account: &str,
    kind: &str,
    sent: &str,
) -> anyhow::Result<Result<(), String>> {
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let interval = mail_interval(core).as_secs_f64();
    let row = client
        .query_one(
            "WITH claimed AS ( \
               INSERT INTO _slonbase.mail_sent AS m (account, kind, sent_at, sent) VALUES ($1, $2, now(), $3) \
               ON CONFLICT (account, kind) DO UPDATE SET sent_at = now(), sent = $3 \
               WHERE m.sent_at <= now() - make_interval(secs => $4::float8) \
               RETURNING 1) \
             SELECT EXISTS (SELECT 1 FROM claimed), \
                    (SELECT sent FROM _slonbase.mail_sent WHERE account = $1 AND kind = $2)",
            &[
                &account as &(dyn tokio_postgres::types::ToSql + Sync),
                &kind,
                &sent,
                &interval,
            ],
        )
        .await?;
    if row.get::<_, bool>(0) {
        return Ok(Ok(()));
    }
    // too soon; the row is missing from this statement's snapshot only when another request
    // claimed it at the same moment
    let last = match row.get::<_, Option<String>>(1) {
        Some(last) => last,
        None => client
            .query_opt(
                "SELECT sent FROM _slonbase.mail_sent WHERE account = $1 AND kind = $2",
                &[&account, &kind],
            )
            .await?
            .map(|row| row.get(0))
            .unwrap_or_default(),
    };
    Ok(Err(last))
}

/// Counts a request in its window: in memory while this instance is the only live one,
/// in the database when instances share it, so the limits apply across them. If the shared
/// counters fail, each instance counts in memory against its share of the limit (the limit
/// divided by the live instances, rounded up), so the instances together still allow about
/// the configured number, and the failure is logged and shown in Health.
async fn allow(core: &Core, limiter: String, ip: IpAddr, rule: &RateLimitRule) -> Counted {
    let ip = limit_key(ip);
    let others = core.realtime.other_instances();
    if others > 0 {
        match shared_allow(core, &limiter, ip, rule).await {
            Ok(allowed) => return allowed,
            Err(err) => {
                if core.rate_limiter.mark_degraded() {
                    tracing::warn!(
                        error = %format!("{err:#}"),
                        instances = others + 1,
                        "shared rate limits failed; each instance now counts its share of the limit"
                    );
                }
                let share = RateLimitRule {
                    max_requests: share_of(rule.max_requests, others + 1),
                    ..rule.clone()
                };
                return core.rate_limiter.allow(limiter, ip, &share);
            }
        }
    }
    core.rate_limiter.allow(limiter, ip, rule)
}

/// The address a client is counted under: an IPv6 client is counted per /64, the smallest network
/// a provider assigns to one subscriber, so one client can't take a fresh address for every
/// request to start over with a new counter. IPv4 is counted per address, also when it comes
/// as an IPv4-mapped IPv6 one (`::ffff:192.0.2.1`).
pub(crate) fn limit_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let net = u128::from(v6) & (u128::MAX << 64);
            IpAddr::V6(std::net::Ipv6Addr::from(net))
        }
        v4 => v4,
    }
}

/// One instance's share of a limit across `instances`: at least 1 (so requests can still pass),
/// unless the limit itself is 0.
fn share_of(max_requests: u32, instances: usize) -> u32 {
    if max_requests == 0 {
        return 0;
    }
    let n = u32::try_from(instances.max(1)).unwrap_or(u32::MAX);
    max_requests.div_ceil(n).max(1)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn shared_allow(
    core: &Core,
    limiter: &str,
    ip: IpAddr,
    rule: &RateLimitRule,
) -> anyhow::Result<Counted> {
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    shared_count(&client, &format!("{limiter}|{ip}"), rule).await
}

/// Counts one under `key` in its window (shared by the instances); `Err` once over, with the
/// seconds until the window ends.
async fn shared_count(
    client: &deadpool_postgres::Object,
    key: &str,
    rule: &RateLimitRule,
) -> anyhow::Result<Counted> {
    let max = i32::try_from(rule.max_requests).unwrap_or(i32::MAX);
    let duration = rule.duration as f64;
    let row = client
        .query_one(
            "INSERT INTO _slonbase.rate_limits AS r (key, started, remaining, expires) \
             VALUES ($1, now(), $2::int4 - 1, now() + make_interval(secs => $3::float8)) \
             ON CONFLICT (key) DO UPDATE SET \
               expires = CASE WHEN r.started <= now() - make_interval(secs => $3::float8) THEN now() ELSE r.started END \
                         + make_interval(secs => $3::float8), \
               started = CASE WHEN r.started <= now() - make_interval(secs => $3::float8) THEN now() ELSE r.started END, \
               remaining = CASE WHEN r.started <= now() - make_interval(secs => $3::float8) THEN $2::int4 - 1 \
                                ELSE r.remaining - 1 END \
             RETURNING remaining, LEAST(ceil(extract(epoch FROM expires - now())), $3::float8)::int8",
            &[
                &key as &(dyn tokio_postgres::types::ToSql + Sync),
                &max,
                &duration,
            ],
        )
        .await?;
    Ok(counted(&row))
}

/// A wait for `Retry-After`: at least a second.
fn retry_seconds(wait: u64) -> u32 {
    u32::try_from(wait.max(1)).unwrap_or(u32::MAX)
}

/// What a count in the database came to, from its `remaining` and the seconds left.
fn counted(row: &tokio_postgres::Row) -> Counted {
    if row.get::<_, i32>(0) >= 0 {
        return Ok(());
    }
    Err(retry_seconds(row.get::<_, i64>(1).max(0) as u64))
}

/// Counts `n` under `key` against `max` per `seconds` (shared by the instances): `Err` once
/// over, with the seconds until the window ends. For limits a feature sets on what it does
/// (emails sent through the API), next to the rate limits of the settings.
pub(crate) async fn within_limit(
    core: &Core,
    key: &str,
    n: u32,
    max: u32,
    seconds: u64,
) -> anyhow::Result<Counted> {
    let client = core.db().get().await.map_err(|e| match e {
        // kept as it is, so a wait for a free connection answers 503 where it is reported
        deadpool_postgres::PoolError::Timeout(t) => {
            anyhow::Error::new(deadpool_postgres::PoolError::Timeout(t))
        }
        other => crate::db::describe_pool_error(other),
    })?;
    let (n, max) = (
        i32::try_from(n).unwrap_or(i32::MAX),
        i32::try_from(max).unwrap_or(i32::MAX),
    );
    let row = client
        .query_one(
            "INSERT INTO _slonbase.rate_limits AS r (key, started, remaining, expires) \
             VALUES ($1, now(), $2::int4 - $4::int4, now() + make_interval(secs => $3::float8)) \
             ON CONFLICT (key) DO UPDATE SET \
               expires = CASE WHEN r.started <= now() - make_interval(secs => $3::float8) THEN now() ELSE r.started END \
                         + make_interval(secs => $3::float8), \
               started = CASE WHEN r.started <= now() - make_interval(secs => $3::float8) THEN now() ELSE r.started END, \
               remaining = CASE WHEN r.started <= now() - make_interval(secs => $3::float8) THEN $2::int4 - $4::int4 \
                                ELSE GREATEST(r.remaining, -1000000) - $4::int4 END \
             RETURNING remaining, LEAST(ceil(extract(epoch FROM expires - now())), $3::float8)::int8",
            &[
                &key as &(dyn tokio_postgres::types::ToSql + Sync),
                &max,
                &(seconds as f64),
                &n,
            ],
        )
        .await?;
    Ok(counted(&row))
}

// ---------------------------------------------------------------------------
// sign-in lockout (`security.loginLockout`): failed password sign-ins per identity and address,
// counted in the database so every instance sees them

/// What an existing account's failures are counted under: its id, whichever of its identity
/// fields was typed. Tagged, as [`typed_identity`] is, so that typing an account's tag as an
/// identity counts elsewhere and can't lock the account out.
pub fn account_identity(record_id: &str) -> String {
    format!("account:{record_id}")
}

/// What failures are counted under for an identity that matched no account: the identity as it
/// was typed, tagged apart from [`account_identity`].
pub fn typed_identity(identity: &str) -> String {
    format!("typed:{identity}")
}

fn lockout_key(collection: &str, identity: &str, ip: Option<IpAddr>) -> String {
    // counted per network like the rate limits, so a client can't start over from another
    // address of its own /64 after every failure
    let ip = ip.map(|i| limit_key(i).to_string()).unwrap_or_default();
    format!("lockout|{collection}|{}|{ip}", identity.to_lowercase())
}

/// The key of an account's failures from every address (`loginLockout.accountAttempts`).
fn account_lockout_key(collection: &str, identity: &str) -> String {
    format!("lockout-account|{collection}|{}", identity.to_lowercase())
}

/// Whether the failures of the account from every address count (superusers are not locked
/// out this way: an owner can always try again from the dashboard).
fn counts_by_account(lockout: &crate::settings::LoginLockout, collection: &str) -> bool {
    lockout.account_attempts > 0
        && collection != crate::collections::model::SUPERUSERS_COLLECTION_ID
}

/// `Err` with a 429 when the identity is locked out from this address, or (when it is turned
/// on) the account from every address.
pub async fn check_lockout(
    core: &Core,
    collection: &str,
    identity: &str,
    ip: Option<IpAddr>,
) -> Result<(), ApiError> {
    let lockout = core.settings().security.login_lockout.clone();
    let by_account = counts_by_account(&lockout, collection);
    if lockout.attempts == 0 && !by_account {
        return Ok(());
    }
    let client = core.db().get().await?;
    let keys = [
        (lockout.attempts > 0).then(|| lockout_key(collection, identity, ip)),
        by_account.then(|| account_lockout_key(collection, identity)),
    ];
    let keys: Vec<String> = keys.into_iter().flatten().collect();
    let locked = client
        .query_opt(
            "SELECT 1 FROM _slonbase.rate_limits WHERE key = ANY($1) AND remaining <= 0 \
             AND started > now() - make_interval(mins => $2::int4) LIMIT 1",
            &[&keys, &(lockout.minutes.max(1) as i32)],
        )
        .await
        .map_err(|e| ApiError::internal(e.into()))?
        .is_some();
    if locked {
        // the lockout's whole length, as the message says: what is left of it would tell when
        // the failures were, which may have been someone else's
        return Err(ApiError::too_many_requests(
            format!(
                "Too many failed sign-ins. Try again in {} minute(s).",
                lockout.minutes
            ),
            Some(lockout.minutes.max(1).saturating_mul(60)),
        ));
    }
    Ok(())
}

/// Counts a failed sign-in (`failed`), or forgets the failures after one that succeeded.
pub async fn record_sign_in(
    core: &Core,
    collection: &str,
    identity: &str,
    ip: Option<IpAddr>,
    failed: bool,
) {
    let lockout = core.settings().security.login_lockout.clone();
    let by_account = counts_by_account(&lockout, collection);
    if lockout.attempts == 0 && !by_account {
        return;
    }
    let done = async {
        let client = core
            .db()
            .get()
            .await
            .map_err(crate::db::describe_pool_error)?;
        // what is counted: from this address, and the account from every address
        let mut counted = Vec::new();
        if lockout.attempts > 0 {
            counted.push((lockout_key(collection, identity, ip), lockout.attempts));
        }
        if by_account {
            counted.push((
                account_lockout_key(collection, identity),
                lockout.account_attempts,
            ));
        }
        for (key, attempts) in counted {
            if failed {
                let rule = RateLimitRule {
                    label: String::new(),
                    audience: String::new(),
                    duration: u64::from(lockout.minutes.max(1)) * 60,
                    max_requests: attempts,
                };
                // (over or not: the next sign-in reads the count)
                let _ = shared_count(&client, &key, &rule).await?;
            } else {
                client
                    .execute("DELETE FROM _slonbase.rate_limits WHERE key = $1", &[&key])
                    .await?;
            }
        }
        anyhow::Ok(())
    };
    if let Err(err) = done.await {
        tracing::warn!(error = %format!("{err:#}"), "failed to count a sign-in");
    }
}

/// Whether an extension's route takes a request before the list's route would: one naming the
/// collection, as one with a parameter there is taken after it. The routes are asked, without
/// their handlers being run.
async fn extension_takes(app: &Arc<App>, method: &Method, path: &str) -> bool {
    use tower::ServiceExt as _;

    #[derive(Clone)]
    struct Taken(String);

    let probe = app
        .extra_routes()
        .layer(axum::middleware::from_fn(
            |request: Request, _: Next| async move {
                let route = request.extensions().get::<MatchedPath>().cloned();
                let mut response = ().into_response();
                if let Some(route) = route {
                    response
                        .extensions_mut()
                        .insert(Taken(route.as_str().to_string()));
                }
                response
            },
        ))
        .with_state(app.clone());
    let Ok(request) = Request::builder()
        .method(method)
        .uri(path)
        .body(axum::body::Body::empty())
    else {
        return false;
    };
    let Ok(response) = probe.oneshot(request).await;
    response.extensions().get::<Taken>().is_some_and(|taken| {
        taken
            .0
            .strip_prefix("/api/collections/")
            .is_some_and(|rest| !rest.starts_with('{'))
    })
}

/// What the rate limits do with a request: its labels, most specific first, and the rule that
/// applies (`POST /api/settings/rate-limits/explain`, superusers).
pub async fn explain(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    crate::extract::JsonObject(body): crate::extract::JsonObject,
) -> Result<axum::Json<serde_json::Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let text = |k: &str| {
        body.get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let method = Method::from_bytes(text("method").to_uppercase().as_bytes())
        .map_err(|_| ApiError::bad_request("Invalid method."))?;
    let path = text("path");
    if !path.starts_with('/') {
        return Err(ApiError::bad_request("The path must start with /."));
    }
    let path = path.split('?').next().unwrap_or_default().to_string();
    let audiences: &[&str] = match text("audience").as_str() {
        "@auth" => &["", "@auth"],
        _ => &["", "@guest"],
    };
    let settings = core.settings();
    let registry = core.registry();
    let Some(canonical) = crate::roles::canonical_path(&path, &registry) else {
        return Err(ApiError::bad_request("Invalid collection in the path."));
    };
    // (no request matched a route here: the path is taken for the list's, unless an extension
    // has a route of its own for it)
    let own_route = extension_takes(&app, &method, &path).await;
    let route = match canonical.rsplit_once('/') {
        Some((collection, last @ ("query" | "aggregate")))
            if !own_route
                && collection
                    .strip_prefix("/api/collections/")
                    .is_some_and(|name| !name.is_empty() && !name.contains('/')) =>
        {
            format!("/api/collections/{{collection}}/{last}")
        }
        _ => String::new(),
    };
    // (an upsert meets a rule as a create and one as an update: `rules` has both)
    let (met, looked_up) = met_rules(
        &settings.rate_limits,
        &method,
        &route,
        &canonical,
        &path,
        &registry,
        audiences,
    );
    let mut labels: Vec<String> = Vec::new();
    for label in looked_up {
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    let mut rules: Vec<&RateLimitRule> = Vec::new();
    for (rule, _) in met {
        if !rules.iter().any(|r| std::ptr::eq(*r, rule)) {
            rules.push(rule);
        }
    }
    let rule = rules.first().copied();
    Ok(axum::Json(serde_json::json!({
        "enabled": settings.rate_limits.enabled,
        "labels": labels,
        "rule": rule,
        "rules": rules,
        "index": rule.and_then(|r| settings.rate_limits.rules.iter().position(|x| std::ptr::eq(x, r))),
    })))
}

fn too_many_requests(retry_after: u32) -> Response {
    ApiError::too_many_requests("Too Many Requests.", Some(retry_after)).into_response()
}

fn not_allowed() -> Response {
    ApiError::forbidden("Insufficient permissions to access the resource.").into_response()
}

/// A file of a record request is held in memory only up to the largest limit of the
/// collection's file fields (a larger one is read and dropped: it fails its field's check).
/// A collection without file fields holds no file at all.
fn set_upload_cap(request: &mut Request, path: &str, registry: &Registry, default_max_size: i64) {
    if !matches!(
        *request.method(),
        Method::POST | Method::PATCH | Method::PUT
    ) {
        return;
    }
    let mut segments = path.trim_matches('/').split('/');
    if let (Some("api"), Some("collections"), Some(collection), Some("records")) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) {
        let cap = registry
            .get(collection)
            .and_then(|c| crate::records::files::upload_cap(c, default_max_size))
            .unwrap_or(0);
        request
            .extensions_mut()
            .insert(crate::records::files::UploadCap(cap));
    }
}

/// Whether the request is for the `_superusers` collection (sign-in, OTP, records...).
fn targets_superusers(path: &str, registry: &Registry) -> bool {
    match path
        .trim_matches('/')
        .split('/')
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["api", "collections", c, ..] => registry.get(c).is_some_and(|c| c.is_superusers()),
        _ => false,
    }
}

/// The middleware applying both guards.
pub async fn middleware(State(app): State<Arc<App>>, mut request: Request, next: Next) -> Response {
    let Ok(core) = app.core() else {
        return next.run(request).await;
    };
    let settings = core.settings();
    let remote = crate::ip::remote_ip(request.extensions());
    let ip = crate::ip::user_ip(request.headers(), remote, &settings.trusted_proxy);
    request.extensions_mut().insert(ClientIp(ip));

    let limits = &settings.rate_limits;
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(token_from_header)
        .map(str::to_string);
    // nothing to check without limits, IP allowlists or a token (a token's resolved once
    // here, for the handler too)
    if !limits.enabled && settings.superuser_ips.is_empty() && token.is_none() {
        // (a file of a record request is still held only up to its collection's limit)
        let sent = request.uri().path().to_string();
        let registry = core.registry();
        let path = canonical_path_of(&mut request, &registry).unwrap_or(sent);
        set_upload_cap(
            &mut request,
            &path,
            &registry,
            settings.files.default_max_size,
        );
        return next.run(request).await;
    }
    let via_key = token.as_deref().is_some_and(crate::roles::is_api_key);
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|r| r.as_str().to_string())
        .unwrap_or_default();
    // the path as the handlers read it: roles, the superusers' IP allowlist, rate limits and
    // upload caps are written for collection names, and a collection's id or a percent-encoded
    // name means the same thing to the handler
    let sent = request.uri().path().to_string();
    let Some(path) = canonical_path_of(&mut request, &core.registry()) else {
        return ApiError::bad_request("Invalid collection in the request path.").into_response();
    };
    // file tokens would act for the key's superuser with their role, not the key's
    let makes_file_token = |p: &str| policy::is_file_token(p.strip_suffix('/').unwrap_or(p));
    if via_key && (makes_file_token(&sent) || makes_file_token(&path)) {
        return ApiError::forbidden("API keys can't make file tokens.").into_response();
    }
    let early = request.extensions_mut().remove::<EarlyAuth>();
    let mut auth = match (early, token) {
        (Some(EarlyAuth(auth)), _) => auth,
        (None, Some(token)) => match resolve_credentials(&core, &token, ip).await {
            Ok(auth) => auth,
            Err(err) => return err.into_response(),
        },
        (None, None) => RequestAuth::default(),
    };
    // held until the response is ready when a superuser is deleted (see below)
    // a delete of a superuser that has committed is settled (its files, its hooks) even when the
    // client goes away while that happens
    let mut run_to_the_end = false;
    // what the superuser's role, or the key's, allows (owners: everything but what no key may do)
    if let Some(su) = &auth.superuser {
        let role = auth
            .role
            .unwrap_or_else(|| crate::roles::role_of(&core, su.id()));
        if role != crate::roles::Role::Owner {
            auth.role = Some(role);
        }
        let caller = Caller {
            superuser: su.id(),
            role,
            via_key,
        };
        let operation = match policy::posted_list(request.method(), &route, &path) {
            Some(read) => Operation::of(&Method::GET, &read),
            None => Operation::of(request.method(), &path),
        };
        match policy::decide(&operation, caller) {
            Ok(()) => {}
            Err(Refusal::Key(why)) => {
                return ApiError::forbidden(why.message()).into_response();
            }
            Err(Refusal::Role(role)) => {
                return ApiError::forbidden(format!(
                    "Your role ({}) doesn't allow this.",
                    role.as_str()
                ))
                .into_response();
            }
        }
        // (that an owner remains is checked by the delete itself, on its own transaction: see
        // `roles::check_delete_in`)
        if request.method() == Method::DELETE
            && path.starts_with("/api/collections/_superusers/records/")
        {
            // not from an address that may not use superusers
            if !superuser_ip_allowed(&settings.superuser_ips, ip) {
                return not_allowed();
            }
            run_to_the_end = true;
        }
    }
    request.extensions_mut().insert(ResolvedAuth(auth.clone()));
    let registry = core.registry();

    set_upload_cap(
        &mut request,
        &path,
        &registry,
        settings.files.default_max_size,
    );

    if !superuser_ip_allowed(&settings.superuser_ips, ip)
        && (auth.is_superuser() || targets_superusers(&path, &registry))
    {
        return not_allowed();
    }

    let excluded = ip.is_some_and(|ip| crate::ip::in_any(&limits.excluded_ips, ip));
    if limits.enabled && !auth.is_superuser() && !excluded {
        if let Some(ip) = ip {
            let audiences: &[&str] = if auth.any_record().is_some() {
                &["", "@auth"]
            } else {
                &["", "@guest"]
            };
            let mut counted = Vec::new();
            let (met, _) = met_rules(
                limits,
                request.method(),
                &route,
                &path,
                &sent,
                &registry,
                audiences,
            );
            for (rule, collection_key) in met {
                let limiter = match collection_key {
                    Some(key) if rule.label.contains(':') => format!("{key}{}", rule.audience),
                    _ => format!("{}{}", rule.label, rule.audience),
                };
                // (an upsert's create and update may meet one rule, `/api/`: it counts once)
                if counted.contains(&limiter) {
                    continue;
                }
                counted.push(limiter.clone());
                if let Err(wait) = allow(&core, limiter, ip, rule).await {
                    return too_many_requests(wait);
                }
            }
        }
    }
    if run_to_the_end {
        return match tokio::spawn(next.run(request)).await {
            Ok(response) => response,
            Err(_) => ApiError::internal(anyhow::anyhow!("the delete stopped unexpectedly"))
                .into_response(),
        };
    }
    next.run(request).await
}

#[cfg(test)]
mod share_tests {
    use super::share_of;

    #[test]
    fn shares_keep_the_total_and_never_reach_zero() {
        assert_eq!(share_of(30, 3), 10);
        assert_eq!(share_of(10, 3), 4);
        assert_eq!(share_of(2, 5), 1);
        assert_eq!(share_of(0, 3), 0);
        assert_eq!(share_of(100, 0), 100);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::model::Collection;
    use serde_json::json;

    fn registry() -> Registry {
        let c: Collection = serde_json::from_value(json!({
            "id": "pbc_posts", "name": "posts", "type": "base",
        }))
        .unwrap();
        Registry::new(vec![c])
    }

    /// The path as the handlers read it is worked out once: the guard takes the one
    /// `http_policy` handed over for this path, and works it out itself otherwise.
    #[test]
    fn the_canonical_path_is_worked_out_once() {
        let registry = registry();
        let sent = "/api/collections/pbc_posts/records";
        let mut request = Request::builder()
            .uri(sent)
            .body(axum::body::Body::empty())
            .unwrap();
        request.extensions_mut().insert(CanonicalPath {
            sent: sent.into(),
            path: Some("/handed/over".into()),
        });
        assert_eq!(
            canonical_path_of(&mut request, &registry).as_deref(),
            Some("/handed/over")
        );
        assert_eq!(
            canonical_path_of(&mut request, &registry).as_deref(),
            Some("/api/collections/posts/records")
        );
        request.extensions_mut().insert(CanonicalPath {
            sent: "/api/collections/other/records".into(),
            path: None,
        });
        assert_eq!(
            canonical_path_of(&mut request, &registry).as_deref(),
            Some("/api/collections/posts/records")
        );
    }

    fn rule(label: &str, audience: &str) -> RateLimitRule {
        RateLimitRule {
            label: label.into(),
            audience: audience.into(),
            duration: 10,
            max_requests: 2,
        }
    }

    #[test]
    fn collection_rules_count_an_endpoint_not_a_record_or_file() {
        let key = |method: &Method, path: &str| labels(method, path, path, &registry()).1;
        let view = key(&Method::GET, "/api/collections/posts/records/aaa");
        assert!(view.is_some());
        assert_eq!(
            view,
            key(&Method::GET, "/api/collections/posts/records/bbb")
        );
        assert_ne!(view, key(&Method::GET, "/api/collections/posts/records"));
        assert_ne!(
            view,
            key(&Method::DELETE, "/api/collections/posts/records/aaa")
        );
        let file = key(&Method::GET, "/api/files/posts/r1/a.png");
        assert_eq!(file, key(&Method::GET, "/api/files/posts/r2/b.png"));
        assert_ne!(file, view);
    }

    #[test]
    fn aggregates_count_as_lists() {
        let labels = |method: &Method, path: &str| labels(method, path, path, &registry());
        let (aggregate, key) = labels(&Method::GET, "/api/collections/posts/aggregate");
        assert_eq!(&aggregate.concat()[..2], &["posts:list", "*:list"]);
        assert!(key.is_some());
        assert_eq!(
            key,
            labels(&Method::GET, "/api/collections/posts/records").1
        );
        // a HEAD runs the same query
        let head = labels(&Method::HEAD, "/api/collections/posts/aggregate");
        assert_eq!(&head.0.concat()[..2], &["posts:list", "*:list"]);
        assert_eq!(head.1, key);
    }

    #[test]
    fn a_history_counts_as_a_view() {
        let labels = |method: &Method, path: &str| labels(method, path, path, &registry());
        let path = "/api/collections/posts/records/aaa/history";
        for method in [Method::GET, Method::HEAD] {
            let (history, key) = labels(&method, path);
            assert_eq!(
                &history.concat()[..2],
                &["posts:view", "*:view"],
                "{method}"
            );
            assert!(key.is_some(), "{method}");
        }
    }

    #[test]
    fn a_head_counts_as_its_get() {
        for path in [
            "/api/collections/posts/records",
            "/api/collections/posts/records/aaa",
            "/api/collections/posts/auth-methods",
            "/api/files/posts/r1/a.png",
        ] {
            let (get, get_key) = labels(&Method::GET, path, path, &registry());
            let (head, head_key) = labels(&Method::HEAD, path, path, &registry());
            assert!(get_key.is_some(), "{path}");
            assert_eq!(head_key, get_key, "{path}");
            assert_eq!(head[..2], get[..2], "{path}");
        }
        // a rule written for the GET of a path, and one for its HEAD
        let path = "/api/health";
        let (head, _) = labels(&Method::HEAD, path, path, &registry());
        for label in ["GET /api/health", "HEAD /api/health"] {
            let rules = RateLimits {
                rules: vec![rule("/api/", ""), rule(label, "")],
                excluded_ips: vec![],
                enabled: true,
            };
            assert_eq!(find_rule(&rules, &head, &[""]).unwrap().label, label);
        }
        // but not one for another method
        let rules = RateLimits {
            rules: vec![rule("POST /api/health", "")],
            excluded_ips: vec![],
            enabled: true,
        };
        assert!(find_rule(&rules, &head, &[""]).is_none());
    }

    #[test]
    fn an_upsert_counts_as_a_create_and_an_update() {
        let records = "/api/collections/posts/records";
        let limits = limit_labels(&Method::PUT, records, records, &registry());
        let (create, create_key) = labels(&Method::POST, records, records, &registry());
        let (update, update_key) = labels(
            &Method::PATCH,
            "/api/collections/posts/records/aaa",
            "/api/collections/posts/records/aaa",
            &registry(),
        );
        // the counters of a create and of an update, and a rule of each
        let keys: Vec<_> = limits.iter().map(|(_, key)| key.clone()).collect();
        assert_eq!(keys, [create_key, update_key]);
        assert_eq!(limits[0].0[..2], create[..2]);
        assert_eq!(limits[1].0[..2], update[..2]);
        assert_eq!(
            limits[1].0.concat()[2..],
            [
                "PUT /api/collections/posts/records",
                "/api/collections/posts/records"
            ]
        );
        let rules = RateLimits {
            rules: vec![rule("posts:create", ""), rule("*:update", "")],
            excluded_ips: vec![],
            enabled: true,
        };
        let found: Vec<_> = limits
            .iter()
            .filter_map(|(labels, _)| find_rule(&rules, labels, &[""]))
            .map(|r| r.label.as_str())
            .collect();
        assert_eq!(found, ["posts:create", "*:update"]);
    }

    #[test]
    fn labels_and_rules() {
        let (create_labels, key) = labels(
            &Method::POST,
            "/api/collections/posts/records",
            "/api/collections/posts/records",
            &registry(),
        );
        assert_eq!(
            create_labels.concat(),
            vec![
                "posts:create",
                "*:create",
                "POST /api/collections/posts/records",
                "/api/collections/posts/records"
            ]
        );
        assert!(key.is_some());
        let (auth_labels, _) = labels_for_auth();
        assert_eq!(
            &auth_labels.concat()[..4],
            &[
                "posts:authWithPassword",
                "posts:auth",
                "*:authWithPassword",
                "*:auth"
            ]
        );

        let limits = RateLimits {
            rules: vec![
                rule("/api/", ""),
                rule("*:create", ""),
                rule("posts:create", "@auth"),
            ],
            excluded_ips: vec![],
            enabled: true,
        };
        let (create, _) = labels(
            &Method::POST,
            "/api/collections/posts/records",
            "/api/collections/posts/records",
            &registry(),
        );
        assert_eq!(
            find_rule(&limits, &create, &["", "@guest"]).unwrap().label,
            "*:create"
        );
        assert_eq!(
            find_rule(&limits, &create, &["", "@auth"]).unwrap().label,
            "posts:create"
        );
        let (list, _) = labels(
            &Method::GET,
            "/api/collections/posts/records",
            "/api/collections/posts/records",
            &registry(),
        );
        assert_eq!(
            find_rule(&limits, &list, &["", "@guest"]).unwrap().label,
            "/api/"
        );
        let (health, _) = labels(&Method::GET, "/api/health", "/api/health", &registry());
        assert_eq!(find_rule(&limits, &health, &[""]).unwrap().label, "/api/");
        let (other, _) = labels(&Method::GET, "/_/", "/_/", &registry());
        assert!(find_rule(&limits, &other, &[""]).is_none());

        let method_rule = RateLimits {
            rules: vec![rule("POST /api/files/token", "")],
            ..limits
        };
        let (token, _) = labels(
            &Method::POST,
            "/api/files/token",
            "/api/files/token",
            &registry(),
        );
        assert!(find_rule(&method_rule, &token, &[""]).is_some());
        let (token_get, _) = labels(
            &Method::GET,
            "/api/files/token",
            "/api/files/token",
            &registry(),
        );
        assert!(find_rule(&method_rule, &token_get, &[""]).is_none());

        // a path rule written with a collection's id still applies to the path as sent: each
        // label of the canonical path is grouped with the same label of the path as sent
        let (by_id, _) = labels(
            &Method::POST,
            "/api/collections/posts/records",
            "/api/collections/pbc_posts/records",
            &registry(),
        );
        assert_eq!(
            &by_id.concat()[2..],
            &[
                "POST /api/collections/posts/records",
                "POST /api/collections/pbc_posts/records",
                "/api/collections/posts/records",
                "/api/collections/pbc_posts/records"
            ]
        );
        let id_rule = RateLimits {
            rules: vec![rule("/api/collections/pbc_posts/", "")],
            excluded_ips: vec![],
            enabled: true,
        };
        assert!(find_rule(&id_rule, &by_id, &[""]).is_some());
        // and keeps its precedence over a broader rule matched through the canonical path
        let both = RateLimits {
            rules: vec![
                rule("/api/", ""),
                rule("POST /api/collections/pbc_posts/records", ""),
                rule("/api/collections/pbc_posts/", ""),
            ],
            excluded_ips: vec![],
            enabled: true,
        };
        assert_eq!(
            find_rule(&both, &by_id, &[""]).unwrap().label,
            "POST /api/collections/pbc_posts/records"
        );
        let prefixes = RateLimits {
            rules: vec![rule("/api/collections/pbc_posts/", ""), rule("/api/", "")],
            ..both
        };
        assert_eq!(
            find_rule(&prefixes, &by_id, &[""]).unwrap().label,
            "/api/collections/pbc_posts/"
        );
    }

    fn labels_for_auth() -> (Vec<Vec<String>>, Option<String>) {
        labels(
            &Method::POST,
            "/api/collections/posts/auth-with-password",
            "/api/collections/posts/auth-with-password",
            &registry(),
        )
    }

    #[test]
    fn fixed_windows() {
        let limiter = RateLimiter::default();
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let other: IpAddr = "10.0.0.2".parse().unwrap();
        let r = rule("/api/", "");
        assert!(limiter.allow("a".into(), ip, &r).is_ok());
        assert!(limiter.allow("a".into(), ip, &r).is_ok());
        // what is left of the window, in whole seconds
        let wait = limiter.allow("a".into(), ip, &r).unwrap_err();
        assert!((1..=r.duration).contains(&u64::from(wait)), "{wait}");
        assert!(limiter.allow("a".into(), other, &r).is_ok(), "per client");
        assert!(limiter.allow("b".into(), ip, &r).is_ok(), "per limiter");
        limiter.reset();
        assert!(limiter.allow("a".into(), ip, &r).is_ok());
    }

    #[test]
    fn many_distinct_clients_cannot_grow_the_limiter_without_bound() {
        // windows that are all still running can't be pruned: the map must still stay capped
        let limiter = RateLimiter::default();
        let r = RateLimitRule {
            duration: 3600,
            ..rule("/api/", "")
        };
        for n in 0..(MAX_WINDOWS as u32 * 2) {
            let ip = IpAddr::from(std::net::Ipv4Addr::from(n));
            let _ = limiter.allow("a".into(), ip, &r);
        }
        let held = limiter.windows.lock().unwrap().len();
        assert!(held <= MAX_WINDOWS, "{held} counters held");
    }

    #[test]
    fn an_ipv6_client_is_counted_per_network() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::9".parse().unwrap();
        let elsewhere: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(limit_key(a), limit_key(b), "one /64");
        assert_ne!(limit_key(a), limit_key(elsewhere));
        let v4: IpAddr = "10.0.0.1".parse().unwrap();
        assert_eq!(limit_key(v4), v4, "IPv4 per address");
        let mapped: IpAddr = "::ffff:192.0.2.1".parse().unwrap();
        let other: IpAddr = "::ffff:198.51.100.2".parse().unwrap();
        assert_eq!(limit_key(mapped), "192.0.2.1".parse::<IpAddr>().unwrap());
        assert_ne!(
            limit_key(mapped),
            limit_key(other),
            "mapped IPv4 stay apart"
        );
    }

    #[test]
    fn lockout_counts_a_network_not_an_address() {
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        let elsewhere: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(
            lockout_key("users", "Me@x.io", Some(a)),
            lockout_key("users", "me@x.io", Some(b))
        );
        assert_ne!(
            lockout_key("users", "me@x.io", Some(a)),
            lockout_key("users", "me@x.io", Some(elsewhere))
        );
    }

    #[test]
    fn a_full_limiter_makes_room_for_new_clients() {
        let limiter = RateLimiter::default();
        let r = RateLimitRule {
            duration: 3600,
            max_requests: 1,
            ..rule("/api/", "")
        };
        for n in 0..MAX_WINDOWS as u32 {
            let _ = limiter.allow("a".into(), IpAddr::from(std::net::Ipv4Addr::from(n)), &r);
        }
        // the next new client finds the map full of running windows: the oldest are dropped,
        // and the client is counted from then on
        let newcomer: IpAddr = "203.0.113.7".parse().unwrap();
        assert!(limiter.allow("a".into(), newcomer, &r).is_ok());
        assert!(
            limiter.allow("a".into(), newcomer, &r).is_err(),
            "the newcomer is counted"
        );
    }

    #[test]
    fn superuser_ips() {
        assert!(superuser_ip_allowed(&[], None));
        let list = vec!["10.0.0.0/8".to_string()];
        assert!(superuser_ip_allowed(
            &list,
            Some("10.2.3.4".parse().unwrap())
        ));
        assert!(!superuser_ip_allowed(
            &list,
            Some("8.8.8.8".parse().unwrap())
        ));
        assert!(!superuser_ip_allowed(&list, None));
        assert!(targets_superusers(
            "/api/collections/_superusers/auth-with-password",
            &{
                let c: Collection = serde_json::from_value(json!({
                    "id": crate::collections::model::SUPERUSERS_COLLECTION_ID, "name": "_superusers", "type": "auth",
                }))
                .unwrap();
                Registry::new(vec![c])
            }
        ));
    }
}
