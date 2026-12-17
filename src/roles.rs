//! Dashboard roles and API keys (Settings → Team): what each superuser may do, and keys that
//! act for a superuser with a role of their own. Each installation (the main one and every
//! project) has its own superusers, so its own roles and keys.
//!
//! - **Owner**: everything. A superuser without a role is an owner (as every superuser was
//!   before 2.0, and as in PocketBase).
//! - **Admin**: everything but managing superusers and their roles, restoring backups and
//!   deleting projects.
//! - **Developer**: collections, records, files and running cron jobs; settings, backups and
//!   branding only to look at. (The SQL console is for owners only.)
//! - **Viewer**: looks at everything (no backups to download), changes nothing.
//!
//! The check is one place, [`allowed`], run by the request guard for every request by a
//! superuser who isn't an owner, so routes added by extensions are covered too.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app::App;
use crate::auth::{AuthRecord, RequestAuth};
use crate::core::Core;
use crate::error::ApiError;
use crate::extract::JsonObject;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Developer,
    Admin,
    Owner,
}

impl Role {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "owner" => Some(Self::Owner),
            "admin" => Some(Self::Admin),
            "developer" => Some(Self::Developer),
            "viewer" => Some(Self::Viewer),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
            Self::Developer => "developer",
            Self::Viewer => "viewer",
        }
    }
}

/// An API key: a credential that acts for a superuser (`superuser`), with `role` at most.
/// Only the SHA-256 of the secret is kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKey {
    pub id: String,
    pub name: String,
    /// The key's first characters (`sb_xxxxxxxx`), shown to tell keys apart.
    pub prefix: String,
    pub hash: String,
    pub role: Role,
    pub superuser: String,
    pub created: String,
    /// Empty: never expires.
    #[serde(default)]
    pub expires: String,
    /// IPs or ranges the key works from (empty: any).
    #[serde(default)]
    pub allowed_ips: Vec<String>,
}

const KEY_PREFIX: &str = "sb_";
const MAX_KEYS: usize = 50;

/// A superuser's role (owner when none is set).
pub fn role_of(core: &Core, superuser_id: &str) -> Role {
    core.settings()
        .superuser_roles
        .get(superuser_id)
        .and_then(|r| Role::parse(r))
        .unwrap_or(Role::Owner)
}

/// Whether `path` is a collection's, or under it (`/api/collections/{name}/...`).
fn under_collection(path: &str, name: &str) -> bool {
    path.strip_prefix("/api/collections/")
        .and_then(|rest| rest.strip_prefix(name))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn superuser_action(rest: &str) -> bool {
    // signing in and the like: everyone may, for themselves
    // (revoking tokens: the handler allows it for the superuser themselves, or an owner)
    (!rest.starts_with("records") || rest.ends_with("/revoke-tokens"))
        && !rest.starts_with("impersonate")
}

/// The path with its collection segment as the handlers see it: percent-decoded, as the router
/// decodes a path parameter, and with a collection's id replaced by its name
/// (`/api/collections/pbc_…/records` and `/api/collections/%5Fsuperusers/records` both become
/// `/api/collections/_superusers/records`), so that a role's rules, the superusers' IP allowlist,
/// rate limits and upload caps, which are written for names, apply however the collection is
/// addressed. The segment after `/api/collections/` and `/api/files/` is the one rewritten.
///
/// `None` when that segment can't be what a handler reads as a collection: not UTF-8 once
/// decoded, or holding an encoded `/`. The guard refuses such a request.
pub fn canonical_path(
    path: &str,
    registry: &crate::collections::store::Registry,
) -> Option<String> {
    for prefix in ["/api/collections/", "/api/files/"] {
        let Some(rest) = path.strip_prefix(prefix) else {
            continue;
        };
        let (segment, tail) = match rest.split_once('/') {
            Some((segment, tail)) => (segment, Some(tail)),
            None => (rest, None),
        };
        let decoded = percent_encoding::percent_decode_str(segment)
            .decode_utf8()
            .ok()?;
        if decoded.contains('/') {
            return None;
        }
        let name = match registry.get(&decoded) {
            Some(collection) => collection.name.clone(),
            None => decoded.into_owned(),
        };
        if name == segment {
            return Some(path.to_string());
        }
        return Some(match tail {
            Some(tail) => format!("{prefix}{name}/{tail}"),
            None => format!("{prefix}{name}"),
        });
    }
    Some(path.to_string())
}

/// Whether `auth`, a superuser with a role less than owner's, may write a record of `c` in a
/// handler: the superusers and their OAuth2 links are an owner's to write, but for a superuser
/// updating their own record. The guard decides this first from the request's path; this check
/// is where the write happens, so a path the guard read differently can't get past it.
pub fn may_write_record(
    c: &crate::collections::model::Collection,
    auth: &RequestAuth,
    own_update: Option<&str>,
) -> bool {
    let Some(role) = auth.role else {
        return true;
    };
    // an API key, an owner's too, may expire and be limited to some addresses: a superuser or
    // an OAuth2 link it made would sign in with neither limit
    if auth.credential.api_key.is_some()
        && (c.is_superusers()
            || c.name == crate::collections::system::EXTERNAL_AUTHS_COLLECTION_NAME)
    {
        return false;
    }
    if role == Role::Owner {
        return true;
    }
    if c.name == crate::collections::system::EXTERNAL_AUTHS_COLLECTION_NAME {
        return false;
    }
    if !c.is_superusers() {
        return true;
    }
    own_update.is_some_and(|id| auth.superuser.as_ref().is_some_and(|su| su.id() == id))
}

/// Whether `path` is a write to the superusers, their impersonation, or their OAuth2 links, or
/// to the definition of either collection (its rules, its OTP and OAuth2 settings), or one of
/// the few things that give access outside a key's limits another way: restoring a backup (the
/// whole installation, its accounts and keys included), adding a backup file to restore,
/// changing a member's role, and the SQL console (it reads the signing secret and the password
/// hashes): not for an API key of any role (an owner's too). The key may expire and be limited to
/// some addresses, and an account or a token it made, or a way in it opened, would have neither
/// limit. (A settings patch is held to the same by `settings::key_may_not_change`.)
pub fn key_may_not(method: &Method, path: &str) -> bool {
    let read = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    let externals = crate::collections::system::EXTERNAL_AUTHS_COLLECTION_NAME;
    let outside_the_limits = path == "/api/sql"
        || path == "/api/backups/upload"
        || (path.starts_with("/api/backups/") && path.ends_with("/restore"))
        || (*method == Method::PATCH && path.starts_with("/api/team/members/"));
    !read
        && (outside_the_limits
            || under_collection(path, "_superusers")
                && path
                    .strip_prefix("/api/collections/_superusers")
                    .is_some_and(|rest| {
                        let rest = rest.trim_start_matches('/');
                        rest.is_empty()
                        // ending a superuser's sessions only closes doors, so a key may do it
                        || (rest.starts_with("records") && !rest.ends_with("/revoke-tokens"))
                        || rest.starts_with("impersonate")
                        || rest.starts_with("truncate")
                        || rest.starts_with("import")
                    })
            || under_collection(path, externals))
}

/// Whether `role` may make a request (`method` and the installation's `path`).
pub fn allowed(role: Role, method: &Method, path: &str) -> bool {
    allowed_for(role, method, path, false)
}

/// [`allowed`], for a credential that may be an API key (`via_key`). A key acts for its superuser
/// with at most its own role, so the things every superuser may do for themselves (changing their
/// password, ending their sessions) are not its to do: a read-only key must not be able to take
/// over the account it belongs to.
pub fn allowed_for(role: Role, method: &Method, path: &str, via_key: bool) -> bool {
    if role == Role::Owner {
        return true;
    }
    let read = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    // the whole installation in one file: owners and admins
    let backup_file = path.starts_with("/api/backups/")
        && !path.ends_with("/restore")
        && path.matches('/').count() == 3;
    // what code the instance has loaded: those who work with it
    let extensions = path == "/api/extensions" || path == "/api/extensions/settings";
    if read {
        return !(backup_file && role < Role::Admin) && !(extensions && role < Role::Developer);
    }
    // what every superuser does for themselves
    if !via_key {
        if let Some(rest) = path.strip_prefix("/api/collections/_superusers/") {
            if superuser_action(rest) {
                return true;
            }
        }
    }
    if path == "/api/realtime" || path == "/api/files/token" || path == "/api/team/me" {
        return true;
    }
    // the accounts' links to OAuth2 providers: a link to a superuser signs in as that superuser,
    // so writing them is an owner's, as is writing superusers
    if under_collection(
        path,
        crate::collections::system::EXTERNAL_AUTHS_COLLECTION_NAME,
    ) {
        return false;
    }
    // (a key reaches every other path only through its role below)
    match role {
        Role::Owner => true,
        Role::Viewer => false,
        Role::Developer => {
            let data = path.starts_with("/api/collections")
                && !path.starts_with("/api/collections/_superusers")
                && !path.contains("/impersonate/");
            data || path == "/api/batch"
                || (*method == Method::POST && path.starts_with("/api/crons/"))
                || (*method == Method::POST && path.starts_with("/api/automations/"))
                || path == "/api/settings/mail/preview"
                || path == "/api/templates/preview"
                || (*method == Method::POST
                    && path.starts_with("/api/templates/")
                    && path.ends_with("/send"))
        }
        Role::Admin => {
            let superusers = path.starts_with("/api/collections/_superusers");
            let roles = path.starts_with("/api/team/members");
            let owner_keys = false; // checked when the key is made
            let restore = path.starts_with("/api/backups/") && path.ends_with("/restore");
            let delete_project = *method == Method::DELETE && path.starts_with("/api/projects/");
            // the console reads every table, the signing secret and password hashes included
            let console = path == "/api/sql";
            !(superusers || roles || owner_keys || restore || delete_project || console)
        }
    }
}

/// What the dashboard's table of roles shows: each capability, with a request that stands for
/// it, and the roles whose requests the guard lets through. It is computed with [`allowed`],
/// the function that enforces roles, so the table can't say something the guard doesn't do.
/// (The wording is the dashboard's, `ui/app/pages/settings/team.js`, keyed by these ids.)
pub fn capabilities() -> Vec<Value> {
    let table: [(&str, Method, &str); 13] = [
        ("view", Method::GET, "/api/collections"),
        ("data", Method::POST, "/api/collections/posts/records"),
        ("crons", Method::POST, "/api/crons/report"),
        ("cronJobs", Method::POST, "/api/crons"),
        ("settings", Method::PATCH, "/api/settings"),
        ("backups", Method::POST, "/api/backups"),
        ("projects", Method::POST, "/api/projects"),
        ("keys", Method::POST, "/api/team/keys"),
        ("restore", Method::POST, "/api/backups/x.zip/restore"),
        ("deleteProject", Method::DELETE, "/api/projects/x"),
        ("team", Method::PATCH, "/api/team/members/x"),
        ("sql", Method::POST, "/api/sql"),
        ("backupFiles", Method::GET, "/api/backups/x.zip"),
    ];
    table
        .iter()
        .map(|(id, method, path)| {
            let roles: Vec<&str> = [Role::Viewer, Role::Developer, Role::Admin, Role::Owner]
                .into_iter()
                .filter(|role| allowed(*role, method, path))
                .map(Role::as_str)
                .collect();
            json!({ "id": id, "roles": roles })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// API keys

fn hash(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

fn last_used() -> &'static Mutex<HashMap<String, String>> {
    static LAST: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    LAST.get_or_init(Default::default)
}

pub fn is_api_key(token: &str) -> bool {
    token.starts_with(KEY_PREFIX)
}

/// The superuser an API key acts for, and its role, if the key is valid here and now.
pub async fn authenticate_key(
    core: &Core,
    token: &str,
    ip: Option<std::net::IpAddr>,
) -> Option<(AuthRecord, Role, String)> {
    let settings = core.settings();
    let digest = hash(token);
    let key = settings
        .api_keys
        .iter()
        .find(|k| crate::ids::constant_time_eq(&k.hash, &digest))?;
    if !key.expires.is_empty() {
        let expires = chrono::DateTime::parse_from_rfc3339(&key.expires).ok()?;
        if expires < chrono::Utc::now() {
            return None;
        }
    }
    if !key.allowed_ips.is_empty() && !ip.is_some_and(|ip| crate::ip::in_any(&key.allowed_ips, ip))
    {
        return None;
    }
    let registry = core.registry();
    let collection = registry.get(crate::collections::model::SUPERUSERS_COLLECTION_NAME)?;
    let client = core.db().get().await.ok()?;
    let condition = format!("{}.id = $1", crate::records::store::ALIAS);
    let values = crate::records::store::find_by(&client, collection, &condition, &key.superuser)
        .await
        .ok()??;
    let record = AuthRecord {
        collection: collection.clone(),
        values,
        refreshable: false,
    };
    // never more than the superuser it acts for
    let role = key.role.min(role_of(core, &key.superuser));
    last_used()
        .lock()
        .expect("keys lock")
        .insert(key.id.clone(), crate::datetime::format(&chrono::Utc::now()));
    Some((record, role, key.id.clone()))
}

/// Whether the API key `id` still works: it exists and hasn't expired.
pub fn key_is_live(settings: &crate::settings::Settings, id: &str) -> bool {
    settings.api_keys.iter().any(|k| {
        k.id == id
            && (k.expires.is_empty()
                || chrono::DateTime::parse_from_rfc3339(&k.expires)
                    .is_ok_and(|expires| expires >= chrono::Utc::now()))
    })
}

// ---------------------------------------------------------------------------
// what a role may do, beyond the paths it may request

/// The role that may run SQL with the database role's reach, by any route: the SQL console,
/// view queries (and trying them), SQL jobs and the SQL steps of automations.
pub const RUNS_SQL: Role = Role::Owner;

/// Whether `role` may run SQL (see [`RUNS_SQL`]).
pub fn may_run_sql(role: Role) -> bool {
    role >= RUNS_SQL
}

/// Requires the signed-in superuser to be one who may run SQL (see [`RUNS_SQL`]); `message`
/// is what anyone else is told.
pub fn require_sql(core: &Core, auth: &RequestAuth, message: &str) -> Result<(), ApiError> {
    // an API key, an owner's too, may expire and be limited to some addresses, and what runs SQL
    // reads the signing secret and the password hashes (or writes them): a person's, like the
    // console itself (see `key_may_not`)
    if auth.credential.api_key.is_some() {
        return Err(ApiError::forbidden(
            "An API key can't run SQL: sign in as the owner instead.".to_string(),
        ));
    }
    crate::services::access::require(core, auth, RUNS_SQL, message).map(|_| ())
}

/// Whether the request is a viewer's: a viewer sees what runs and how, not the servers,
/// databases, roles and credentials behind it. The guard resolves the role of a superuser who
/// isn't an owner; without it (a request that didn't pass the guard) the stored role decides.
pub fn is_viewer(core: &Core, auth: &RequestAuth) -> bool {
    let Some(su) = &auth.superuser else {
        return false;
    };
    auth.role.unwrap_or_else(|| role_of(core, su.id())) == Role::Viewer
}

// ---------------------------------------------------------------------------
// the API

pub(crate) fn require_role(
    core: &Core,
    auth: &RequestAuth,
    min: Role,
) -> Result<(AuthRecord, Role), ApiError> {
    let me = auth.require_superuser()?.clone();
    let role = auth.role.unwrap_or_else(|| role_of(core, me.id()));
    if role < min {
        return Err(ApiError::forbidden(format!(
            "Only {}s and owners can do this.",
            min.as_str()
        )));
    }
    Ok((me, role))
}

fn key_json(k: &ApiKey) -> Value {
    json!({
        "id": k.id,
        "name": k.name,
        "prefix": k.prefix,
        "role": k.role,
        "superuser": k.superuser,
        "created": k.created,
        "expires": k.expires,
        "allowedIPs": k.allowed_ips,
        "lastUsed": last_used().lock().expect("keys lock").get(&k.id),
    })
}

/// `GET /api/team/me`: the signed-in superuser's role.
pub async fn me(State(app): State<Arc<App>>, auth: RequestAuth) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    let (me, role) = require_role(&core, &auth, Role::Viewer)?;
    Ok(Json(
        json!({ "id": me.id(), "email": me.email(), "role": role }),
    ))
}

/// `GET /api/team`: the superusers with their roles, and the API keys.
pub async fn list(State(app): State<Arc<App>>, auth: RequestAuth) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    require_role(&core, &auth, Role::Viewer)?;
    let client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(crate::db::describe_pool_error(e)))?;
    let rows = client
        .query(
            "SELECT id, email, verified, created FROM slonbase._superusers ORDER BY created",
            &[],
        )
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    let settings = core.settings();
    let members: Vec<Value> = rows
        .iter()
        .map(|r| {
            let id: String = r.get("id");
            let created: chrono::DateTime<chrono::Utc> = r.get("created");
            json!({
                "id": id,
                "email": r.get::<_, String>("email"),
                "verified": r.get::<_, bool>("verified"),
                "created": crate::datetime::format(&created),
                "role": role_of(&core, &id),
            })
        })
        .collect();
    Ok(Json(json!({
        "members": members,
        "apiKeys": settings.api_keys.iter().map(key_json).collect::<Vec<_>>(),
        "capabilities": capabilities(),
    })))
}

/// `PATCH /api/team/members/{id}` (`{"role"}`): owners change roles; there's always an owner.
pub async fn set_role(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    Path(id): Path<String>,
    JsonObject(body): JsonObject,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    require_role(&core, &auth, Role::Owner)?;
    let role = body
        .get("role")
        .and_then(Value::as_str)
        .and_then(Role::parse)
        .ok_or_else(|| ApiError::bad_request("role must be owner, admin, developer or viewer."))?;
    // the change runs to its end even when the client goes away while the commit is on its way
    tokio::spawn(async move { change_role(core, id, role).await })
        .await
        .map_err(|_| ApiError::internal(anyhow::anyhow!("the role change stopped unexpectedly")))?
}

/// The role change of [`set_role`]. The owners are counted on the transaction that writes the
/// change, with the owners lock (see [`lock_owners_in`]): the ones counted are the ones left.
async fn change_role(core: Arc<Core>, id: String, role: Role) -> Result<Json<Value>, ApiError> {
    crate::settings::modify_owners(&core, |current, ids| {
        if !ids.contains(&id) {
            return Err(ApiError::not_found());
        }
        let mut settings = current.clone();
        if role == Role::Owner {
            settings.superuser_roles.remove(&id);
        } else {
            settings
                .superuser_roles
                .insert(id.clone(), role.as_str().to_string());
        }
        // roles of superusers that are gone go too
        settings.superuser_roles.retain(|k, _| ids.contains(k));
        let owners = ids
            .iter()
            .filter(|i| !settings.superuser_roles.contains_key(*i))
            .count();
        if owners == 0 {
            return Err(ApiError::bad_request("There must be at least one owner."));
        }
        Ok(settings)
    })
    .await?;
    tracing::info!(superuser = %id, role = role.as_str(), "changed a superuser's role");
    Ok(Json(json!({ "id": id, "role": role })))
}

/// The database-wide lock for changes that could leave no owner (`pg_advisory_xact_lock`).
pub const OWNERS_LOCK_KEY: i64 = crate::migrations::SCHEMA_LOCK_KEY + 4;

/// How long a change to the owners waits for another one's.
const OWNERS_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

fn owners_busy() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::CONFLICT,
        "The owners are being changed by another request: try again.",
    )
}

/// Takes the right to delete or demote an owner, on `tx` (which must be a transaction): the
/// lock is the transaction's, so it is released with it, on commit or rollback, and cannot
/// outlive or be lost before the change it guards, which is on the same connection. It also
/// holds across instances sharing the database, and through a pooler in transaction mode. It
/// waits for another change to the owners at most [`OWNERS_LOCK_WAIT`], then the change is
/// refused with a conflict.
pub async fn lock_owners_in(tx: &impl deadpool_postgres::GenericClient) -> Result<(), ApiError> {
    let db_error = |e: tokio_postgres::Error| ApiError::internal(e.into());
    let wait = async {
        loop {
            let locked: bool = tx
                .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&OWNERS_LOCK_KEY])
                .await
                .map_err(db_error)?
                .get(0);
            if locked {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    };
    match tokio::time::timeout(OWNERS_LOCK_WAIT, wait).await {
        Ok(result) => result,
        Err(_) => Err(owners_busy()),
    }
}

/// Refuses deleting the last owner, and takes the owners lock first (see [`lock_owners_in`]):
/// `tx` is the transaction that deletes the superuser, so the check and the delete are one
/// step, and it sees every delete or role change that committed before the lock was had.
pub async fn check_delete_in(
    core: &Core,
    tx: &impl deadpool_postgres::GenericClient,
    id: &str,
) -> Result<(), ApiError> {
    lock_owners_in(tx).await?;
    let client = tx;
    // the roles as stored, not as this instance last saw them: another instance may have
    // changed one a moment ago, and its change reaches this one's copy a little later
    let roles = crate::settings::Settings::load(client, core.secrets_key())
        .await
        .map_err(ApiError::internal)?
        .superuser_roles;
    if roles.contains_key(id) {
        return Ok(());
    }
    let ids: Vec<String> = client
        .query("SELECT id FROM slonbase._superusers", &[])
        .await
        .map_err(|e| ApiError::internal(e.into()))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    let other_owners = ids
        .iter()
        .filter(|i| *i != id && !roles.contains_key(*i))
        .count();
    if other_owners == 0 {
        return Err(ApiError::bad_request(
            "This is the last owner: make another superuser an owner first.",
        ));
    }
    Ok(())
}

/// `POST /api/team/keys` (`{name, role, expiresDays?, allowedIPs?}`): a new API key for the
/// signed-in superuser, with at most their role. The key is in the answer, once.
pub async fn create_key(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    let (me, my_role) = require_role(&core, &auth, Role::Admin)?;
    let mut errors = crate::validation::Errors::new();
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if name.is_empty() || name.chars().count() > 60 {
        errors.invalid("name", "Must be 1 to 60 characters.");
    }
    let role = body
        .get("role")
        .and_then(Value::as_str)
        .and_then(Role::parse)
        .unwrap_or(Role::Viewer);
    if role > my_role {
        errors.invalid("role", "Can't be more than your own role.");
    }
    let days = body.get("expiresDays").and_then(Value::as_i64).unwrap_or(0);
    if !(0..=3650).contains(&days) {
        errors.invalid("expiresDays", "Must be between 0 (never) and 3650.");
    }
    let allowed_ips: Vec<String> = body
        .get("allowedIPs")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    for (i, ip) in allowed_ips.iter().enumerate() {
        if crate::ip::Range::parse(ip).is_none() {
            errors.invalid(
                format!("allowedIPs.{i}"),
                "Must be an IP address or a CIDR range.",
            );
        }
    }
    if core.settings().api_keys.len() >= MAX_KEYS {
        errors.invalid(
            "name",
            "An installation has at most 50 keys; revoke some first.",
        );
    }
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(
            "An error occurred while validating the submitted data.",
            &errors,
        ));
    }
    let secret = format!("{KEY_PREFIX}{}", crate::ids::random_id(40));
    let now = chrono::Utc::now();
    let key = ApiKey {
        id: crate::ids::random_id(15),
        name,
        prefix: secret[..KEY_PREFIX.len() + 8].to_string(),
        hash: hash(&secret),
        role,
        superuser: me.id().to_string(),
        created: crate::datetime::format(&now),
        expires: if days > 0 {
            (now + chrono::Duration::days(days)).to_rfc3339()
        } else {
            String::new()
        },
        allowed_ips,
    };
    let mut answer = key_json(&key);
    answer["key"] = secret.into();
    crate::settings::modify(&core, |current| {
        let mut settings = current.clone();
        if settings.api_keys.len() >= MAX_KEYS {
            return Err(ApiError::bad_request(
                "An installation has at most 50 keys; revoke some first.",
            ));
        }
        settings.api_keys.push(key.clone());
        Ok(settings)
    })
    .await?;
    Ok(Json(answer))
}

/// `DELETE /api/team/keys/{id}`: revokes a key (its own superuser's, or any for owners).
pub async fn delete_key(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let core = app.core()?;
    let (me, role) = require_role(&core, &auth, Role::Admin)?;
    crate::settings::modify(&core, |current| {
        let mut settings = current.clone();
        let Some(pos) = settings.api_keys.iter().position(|k| k.id == id) else {
            return Err(ApiError::not_found());
        };
        if role != Role::Owner && settings.api_keys[pos].superuser != me.id() {
            return Err(ApiError::forbidden("Only owners can revoke others' keys."));
        }
        settings.api_keys.remove(pos);
        Ok(settings)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table the dashboard shows (Settings → Team): who may do what, as the guard enforces it.
    #[test]
    fn the_roles_table_matches_the_guard() {
        let by_id = |id: &str| -> Vec<String> {
            capabilities()
                .into_iter()
                .find(|c| c["id"] == id)
                .unwrap_or_else(|| panic!("no capability {id}"))["roles"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r.as_str().unwrap().to_string())
                .collect()
        };
        let all = ["viewer", "developer", "admin", "owner"];
        let from_developer = ["developer", "admin", "owner"];
        let from_admin = ["admin", "owner"];
        let owner_only = ["owner"];
        assert_eq!(by_id("view"), all);
        for id in ["data", "crons"] {
            assert_eq!(by_id(id), from_developer, "{id}");
        }
        // what only looks at the settings is not the developer's to change; admins run the
        // installation, owners hold the keys to it
        for id in [
            "settings",
            "backups",
            "backupFiles",
            "projects",
            "keys",
            "cronJobs",
        ] {
            assert_eq!(by_id(id), from_admin, "{id}");
        }
        for id in ["restore", "deleteProject", "team", "sql"] {
            assert_eq!(by_id(id), owner_only, "{id}");
        }
        // 13 capabilities, each only once
        let mut ids: Vec<_> = capabilities().iter().map(|c| c["id"].clone()).collect();
        ids.sort_by_key(|v| v.to_string());
        ids.dedup();
        assert_eq!(ids.len(), 13);
    }

    #[test]
    fn permissions() {
        let can = |role, method: Method, path: &str| allowed(role, &method, path);
        for role in [Role::Viewer, Role::Developer, Role::Admin, Role::Owner] {
            assert!(can(role, Method::GET, "/api/collections"));
            assert!(can(role, Method::GET, "/api/settings"));
            assert!(can(
                role,
                Method::POST,
                "/api/collections/_superusers/auth-refresh"
            ));
            assert!(can(role, Method::POST, "/api/realtime"));
        }
        // viewers change nothing, and don't download backups
        assert!(!can(
            Role::Viewer,
            Method::POST,
            "/api/collections/posts/records"
        ));
        assert!(!can(Role::Viewer, Method::POST, "/api/sql"));
        assert!(!can(Role::Viewer, Method::GET, "/api/backups/x.zip"));
        assert!(can(Role::Viewer, Method::GET, "/api/backups"));
        // developers work on the data
        assert!(can(
            Role::Developer,
            Method::POST,
            "/api/collections/posts/records"
        ));
        assert!(can(
            Role::Developer,
            Method::PATCH,
            "/api/collections/posts"
        ));
        // the SQL console reads everything, the signing secret included: owners only
        assert!(!can(Role::Developer, Method::POST, "/api/sql"));
        assert!(!can(Role::Admin, Method::POST, "/api/sql"));
        assert!(can(Role::Owner, Method::POST, "/api/sql"));
        assert!(can(Role::Developer, Method::POST, "/api/crons/report"));
        assert!(!can(Role::Developer, Method::PATCH, "/api/settings"));
        assert!(!can(Role::Developer, Method::POST, "/api/backups"));
        assert!(!can(
            Role::Developer,
            Method::POST,
            "/api/collections/_superusers/records"
        ));
        assert!(!can(
            Role::Developer,
            Method::POST,
            "/api/collections/users/impersonate/x"
        ));
        assert!(!can(Role::Developer, Method::POST, "/api/branding/assets"));
        // admins all but superusers, roles, restores and deleting projects
        assert!(can(Role::Admin, Method::PATCH, "/api/settings"));
        assert!(can(Role::Admin, Method::POST, "/api/backups"));
        assert!(can(Role::Admin, Method::GET, "/api/backups/x.zip"));
        assert!(can(Role::Admin, Method::POST, "/api/team/keys"));
        // the links to OAuth2 providers are read by all, written by owners
        for role in [Role::Developer, Role::Admin] {
            assert!(can(
                role,
                Method::GET,
                "/api/collections/_externalAuths/records"
            ));
            for (method, path) in [
                (Method::POST, "/api/collections/_externalAuths/records"),
                (Method::PATCH, "/api/collections/_externalAuths/records/x"),
                (Method::DELETE, "/api/collections/_externalAuths/records/x"),
                (Method::DELETE, "/api/collections/_externalAuths/truncate"),
            ] {
                assert!(!can(role, method.clone(), path), "{role:?} {method} {path}");
            }
            assert!(can(
                role,
                Method::POST,
                "/api/collections/_externalAuthsX/records"
            ));
        }
        assert!(can(
            Role::Owner,
            Method::POST,
            "/api/collections/_externalAuths/records"
        ));
        assert!(!can(
            Role::Admin,
            Method::POST,
            "/api/backups/x.zip/restore"
        ));
        assert!(!can(
            Role::Admin,
            Method::DELETE,
            "/api/collections/_superusers/records/x"
        ));
        assert!(!can(Role::Admin, Method::PATCH, "/api/team/members/x"));
        assert!(!can(Role::Admin, Method::DELETE, "/api/projects/blog"));
        assert!(can(Role::Owner, Method::POST, "/api/backups/x.zip/restore"));
    }

    /// Every API route, by method, with the lowest role that may use it (`None`: no role may,
    /// the request needs another credential). A route added to `server.rs` without a line here
    /// fails `every_route_has_a_role_decision`, so each new route gets a deliberate answer
    /// (and a changed answer shows up in review as a changed line).
    const POLICY: &[(&str, &str, Option<Role>)] = &[
        ("DELETE", "/api/backups/{key}", Some(Role::Admin)),
        ("DELETE", "/api/branding/assets/{id}", Some(Role::Admin)),
        (
            "DELETE",
            "/api/collections/{collection}",
            Some(Role::Developer),
        ),
        (
            "DELETE",
            "/api/collections/{collection}/records/{id}",
            Some(Role::Developer),
        ),
        (
            "DELETE",
            "/api/collections/{collection}/records/{id}/external-auths/{provider}",
            Some(Role::Developer),
        ),
        (
            "DELETE",
            "/api/collections/{collection}/truncate",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/import",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/refresh",
            Some(Role::Developer),
        ),
        ("DELETE", "/api/logs", Some(Role::Admin)),
        ("DELETE", "/api/projects/{name}", Some(Role::Owner)),
        ("DELETE", "/api/team/keys/{id}", Some(Role::Admin)),
        ("GET", "/api/backups", Some(Role::Viewer)),
        ("GET", "/api/backups/{key}", Some(Role::Admin)),
        ("GET", "/api/branding/assets", Some(Role::Viewer)),
        ("GET", "/api/branding/assets/{id}", Some(Role::Viewer)),
        ("GET", "/api/collections", Some(Role::Viewer)),
        (
            "GET",
            "/api/collections/meta/oauth2-providers",
            Some(Role::Viewer),
        ),
        ("GET", "/api/collections/meta/counts", Some(Role::Viewer)),
        ("GET", "/api/collections/meta/scaffolds", Some(Role::Viewer)),
        (
            "GET",
            "/api/collections/meta/time-series",
            Some(Role::Viewer),
        ),
        ("GET", "/api/collections/{collection}", Some(Role::Viewer)),
        (
            "GET",
            "/api/collections/{collection}/auth-methods",
            Some(Role::Viewer),
        ),
        (
            "GET",
            "/api/collections/{collection}/records",
            Some(Role::Viewer),
        ),
        (
            "GET",
            "/api/collections/{collection}/aggregate",
            Some(Role::Viewer),
        ),
        (
            "GET",
            "/api/collections/{collection}/records/{id}/history",
            Some(Role::Viewer),
        ),
        (
            "GET",
            "/api/collections/{collection}/records/{id}",
            Some(Role::Viewer),
        ),
        (
            "GET",
            "/api/collections/{collection}/records/{id}/external-auths",
            Some(Role::Viewer),
        ),
        ("GET", "/api/crons", Some(Role::Viewer)),
        (
            "GET",
            "/api/files/{collection}/{record}/{filename}",
            Some(Role::Viewer),
        ),
        ("GET", "/api/health", Some(Role::Viewer)),
        ("GET", "/api/extensions", Some(Role::Developer)),
        ("GET", "/api/extensions/settings", Some(Role::Developer)),
        (
            "PATCH",
            "/api/extensions/settings/{name}",
            Some(Role::Admin),
        ),
        ("GET", "/api/jobs/runs", Some(Role::Viewer)),
        ("GET", "/api/logs", Some(Role::Viewer)),
        ("GET", "/api/logs/stats", Some(Role::Viewer)),
        ("GET", "/api/logs/{id}", Some(Role::Viewer)),
        ("GET", "/api/oauth2-redirect", Some(Role::Viewer)),
        ("GET", "/api/projects", Some(Role::Viewer)),
        ("GET", "/api/projects/overview", Some(Role::Viewer)),
        ("GET", "/api/projects/{name}", Some(Role::Viewer)),
        ("GET", "/api/projects/{name}/settings", Some(Role::Viewer)),
        ("GET", "/api/realtime", Some(Role::Viewer)),
        ("GET", "/api/settings", Some(Role::Viewer)),
        ("GET", "/api/settings/storage", Some(Role::Viewer)),
        ("GET", "/api/setup", Some(Role::Viewer)),
        ("GET", "/api/sql", Some(Role::Viewer)),
        ("GET", "/api/system/status", Some(Role::Viewer)),
        ("GET", "/api/team", Some(Role::Viewer)),
        ("GET", "/api/team/me", Some(Role::Viewer)),
        ("PATCH", "/api/branding/assets/{id}", Some(Role::Admin)),
        (
            "PATCH",
            "/api/collections/{collection}",
            Some(Role::Developer),
        ),
        (
            "PATCH",
            "/api/collections/{collection}/records/{id}",
            Some(Role::Developer),
        ),
        ("PATCH", "/api/projects/{name}", Some(Role::Admin)),
        ("PATCH", "/api/projects/{name}/settings", Some(Role::Admin)),
        ("PATCH", "/api/settings", Some(Role::Admin)),
        ("PATCH", "/api/team/members/{id}", Some(Role::Owner)),
        ("POST", "/api/backups", Some(Role::Admin)),
        ("POST", "/api/backups/upload", Some(Role::Admin)),
        ("POST", "/api/backups/{key}/restore", Some(Role::Owner)),
        ("POST", "/api/batch", Some(Role::Developer)),
        ("POST", "/api/branding/assets", Some(Role::Admin)),
        ("POST", "/api/collections", Some(Role::Developer)),
        (
            "POST",
            "/api/collections/meta/dry-run-view",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-refresh",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-with-oauth2",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-with-otp",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-with-password",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/confirm-email-change",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/confirm-password-reset",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/confirm-verification",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/impersonate/{id}",
            Some(Role::Admin),
        ),
        (
            "POST",
            "/api/collections/{collection}/records",
            Some(Role::Developer),
        ),
        (
            "PUT",
            "/api/collections/{collection}/records",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/records/{id}/revoke-tokens",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/request-email-change",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/request-otp",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/request-password-reset",
            Some(Role::Developer),
        ),
        (
            "POST",
            "/api/collections/{collection}/request-verification",
            Some(Role::Developer),
        ),
        ("POST", "/api/crons/{id}", Some(Role::Developer)),
        ("PATCH", "/api/crons/{id}", Some(Role::Admin)),
        ("DELETE", "/api/crons/{id}", Some(Role::Admin)),
        ("POST", "/api/crons", Some(Role::Admin)),
        ("GET", "/api/automations", Some(Role::Viewer)),
        ("POST", "/api/automations", Some(Role::Admin)),
        ("POST", "/api/automations/{id}", Some(Role::Developer)),
        ("PATCH", "/api/automations/{id}", Some(Role::Admin)),
        ("DELETE", "/api/automations/{id}", Some(Role::Admin)),
        ("GET", "/api/templates", Some(Role::Viewer)),
        ("POST", "/api/templates", Some(Role::Admin)),
        ("POST", "/api/templates/preview", Some(Role::Developer)),
        ("PATCH", "/api/templates/{id}", Some(Role::Admin)),
        ("DELETE", "/api/templates/{id}", Some(Role::Admin)),
        ("POST", "/api/templates/{id}/test", Some(Role::Admin)),
        ("POST", "/api/templates/{id}/send", Some(Role::Developer)),
        ("POST", "/api/cron-preview", Some(Role::Admin)),
        ("POST", "/api/files/token", Some(Role::Viewer)),
        ("POST", "/api/oauth2-redirect", Some(Role::Admin)),
        ("POST", "/api/projects", Some(Role::Admin)),
        ("POST", "/api/projects/{name}/restart", Some(Role::Admin)),
        ("POST", "/api/realtime", Some(Role::Viewer)),
        (
            "POST",
            "/api/settings/apple/generate-client-secret",
            Some(Role::Admin),
        ),
        ("POST", "/api/settings/mail/preview", Some(Role::Developer)),
        (
            "POST",
            "/api/settings/rate-limits/explain",
            Some(Role::Admin),
        ),
        (
            "POST",
            "/api/settings/storage/clear-thumbs",
            Some(Role::Admin),
        ),
        ("POST", "/api/settings/test/email", Some(Role::Admin)),
        ("POST", "/api/settings/test/s3", Some(Role::Admin)),
        ("GET", "/api/settings/warnings", Some(Role::Viewer)),
        ("POST", "/api/setup/complete", Some(Role::Admin)),
        ("POST", "/api/setup/database/test", Some(Role::Admin)),
        ("POST", "/api/sql", Some(Role::Owner)),
        ("POST", "/api/team/keys", Some(Role::Admin)),
        ("PUT", "/api/collections/import", Some(Role::Developer)),
    ];

    /// The `(method, path)` of every `/api/` route registered in `server.rs`.
    fn routes() -> Vec<(String, String)> {
        let source = include_str!("server.rs");
        let path = regex::Regex::new(r#"\.route\(\s*"(/api/[^"]+)""#).unwrap();
        let method = regex::Regex::new(r"\b(get|post|put|patch|delete)\(").unwrap();
        let starts: Vec<_> = path.captures_iter(source).collect();
        let mut out = Vec::new();
        for (n, caps) in starts.iter().enumerate() {
            let whole = caps.get(0).unwrap();
            let end = starts
                .get(n + 1)
                .map(|c| c.get(0).unwrap().start())
                .unwrap_or(source.len());
            // up to the next route, or the end of this router chain
            let chunk = &source[whole.end()..end];
            let chunk = chunk.split(".merge(").next().unwrap();
            for m in method.captures_iter(chunk) {
                out.push((m[1].to_uppercase(), caps[1].to_string()));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn sample(path: &str) -> String {
        path.replace("{collection}", "posts")
            .replace("{name}", "x")
            .replace("{id}", "x")
            .replace("{key}", "x")
            .replace("{provider}", "x")
            .replace("{record}", "x")
            .replace("{filename}", "x")
    }

    fn lowest(method: &Method, path: &str) -> Option<Role> {
        [Role::Viewer, Role::Developer, Role::Admin, Role::Owner]
            .into_iter()
            .find(|role| allowed(*role, method, &sample(path)))
    }

    #[test]
    fn every_route_has_a_role_decision() {
        let routes = routes();
        assert!(routes.len() > 60, "found only {} routes", routes.len());
        if std::env::var("PRINT_POLICY").is_ok() {
            for (m, p) in &routes {
                let min = lowest(&m.parse().unwrap(), p);
                println!("POLICY: (\"{m}\", \"{p}\", {min:?}),");
            }
        }
        let mut missing = Vec::new();
        for (m, p) in &routes {
            match POLICY.iter().find(|(pm, pp, _)| pm == m && pp == p) {
                None => missing.push(format!("{m} {p}")),
                Some((_, _, min)) => assert_eq!(
                    lowest(&m.parse().unwrap(), p),
                    *min,
                    "{m} {p}: the role rules changed; update POLICY on purpose"
                ),
            }
        }
        assert!(
            missing.is_empty(),
            "routes without a role decision: {missing:?}"
        );
        for (m, p, _) in POLICY {
            assert!(
                routes.iter().any(|(rm, rp)| rm == m && rp == p),
                "POLICY lists {m} {p}, which isn't a route any more"
            );
        }
    }

    const KEY_POLICY: &[(&str, &str, Key)] = &[
        (
            "DELETE",
            "/api/automations/{id}",
            Key::Checked("require_sql"),
        ),
        ("DELETE", "/api/backups/{key}", Key::Allowed),
        ("DELETE", "/api/branding/assets/{id}", Key::Allowed),
        (
            "DELETE",
            "/api/collections/{collection}",
            Key::Checked("key_may_not"),
        ),
        (
            "DELETE",
            "/api/collections/{collection}/records/{id}",
            Key::Checked("may_write_record"),
        ),
        (
            "DELETE",
            "/api/collections/{collection}/records/{id}/external-auths/{provider}",
            Key::Allowed,
        ),
        (
            "DELETE",
            "/api/collections/{collection}/truncate",
            Key::Checked("key_may_not"),
        ),
        (
            "POST",
            "/api/collections/{collection}/import",
            Key::Checked("key_may_not"),
        ),
        (
            "POST",
            "/api/collections/{collection}/refresh",
            Key::Allowed,
        ),
        ("DELETE", "/api/crons/{id}", Key::Checked("require_sql")),
        ("DELETE", "/api/logs", Key::Allowed),
        ("DELETE", "/api/projects/{name}", Key::Allowed),
        ("DELETE", "/api/team/keys/{id}", Key::Checked("via_key")),
        ("DELETE", "/api/templates/{id}", Key::Allowed),
        ("GET", "/api/automations", Key::Allowed),
        ("GET", "/api/backups", Key::Allowed),
        ("GET", "/api/backups/{key}", Key::Allowed),
        ("GET", "/api/branding/assets", Key::Allowed),
        ("GET", "/api/branding/assets/{id}", Key::Allowed),
        ("GET", "/api/collections", Key::Allowed),
        ("GET", "/api/collections/meta/counts", Key::Allowed),
        (
            "GET",
            "/api/collections/meta/oauth2-providers",
            Key::Allowed,
        ),
        ("GET", "/api/collections/meta/scaffolds", Key::Allowed),
        ("GET", "/api/collections/meta/time-series", Key::Allowed),
        ("GET", "/api/collections/{collection}", Key::Allowed),
        (
            "GET",
            "/api/collections/{collection}/auth-methods",
            Key::Allowed,
        ),
        ("GET", "/api/collections/{collection}/records", Key::Allowed),
        (
            "GET",
            "/api/collections/{collection}/aggregate",
            Key::Allowed,
        ),
        (
            "GET",
            "/api/collections/{collection}/records/{id}/history",
            Key::Allowed,
        ),
        (
            "GET",
            "/api/collections/{collection}/records/{id}",
            Key::Allowed,
        ),
        (
            "GET",
            "/api/collections/{collection}/records/{id}/external-auths",
            Key::Allowed,
        ),
        ("GET", "/api/crons", Key::Allowed),
        ("GET", "/api/extensions", Key::Allowed),
        ("GET", "/api/extensions/settings", Key::Allowed),
        (
            "GET",
            "/api/files/{collection}/{record}/{filename}",
            Key::Allowed,
        ),
        ("GET", "/api/health", Key::Allowed),
        ("GET", "/api/jobs/runs", Key::Allowed),
        ("GET", "/api/logs", Key::Allowed),
        ("GET", "/api/logs/stats", Key::Allowed),
        ("GET", "/api/logs/{id}", Key::Allowed),
        ("GET", "/api/oauth2-redirect", Key::Allowed),
        ("GET", "/api/projects", Key::Allowed),
        ("GET", "/api/projects/overview", Key::Allowed),
        ("GET", "/api/projects/{name}", Key::Allowed),
        ("GET", "/api/projects/{name}/settings", Key::Allowed),
        ("GET", "/api/realtime", Key::Allowed),
        ("GET", "/api/settings", Key::Allowed),
        ("GET", "/api/settings/storage", Key::Allowed),
        ("GET", "/api/settings/warnings", Key::Allowed),
        ("GET", "/api/setup", Key::Allowed),
        ("GET", "/api/sql", Key::Allowed),
        ("GET", "/api/system/status", Key::Allowed),
        ("GET", "/api/team", Key::Allowed),
        ("GET", "/api/team/me", Key::Allowed),
        ("GET", "/api/templates", Key::Allowed),
        (
            "PATCH",
            "/api/automations/{id}",
            Key::Checked("require_sql"),
        ),
        ("PATCH", "/api/branding/assets/{id}", Key::Allowed),
        (
            "PATCH",
            "/api/collections/{collection}",
            Key::Checked("key_may_not"),
        ),
        (
            "PATCH",
            "/api/collections/{collection}/records/{id}",
            Key::Checked("may_write_record"),
        ),
        ("PATCH", "/api/crons/{id}", Key::Checked("require_sql")),
        ("PATCH", "/api/extensions/settings/{name}", Key::Allowed),
        ("PATCH", "/api/projects/{name}", Key::Allowed),
        (
            "PATCH",
            "/api/projects/{name}/settings",
            Key::Checked("refuse_key_settings_change"),
        ),
        ("PATCH", "/api/settings", Key::Checked("key_may_not_change")),
        ("PATCH", "/api/team/members/{id}", Key::Denied),
        ("PATCH", "/api/templates/{id}", Key::Allowed),
        ("POST", "/api/automations", Key::Checked("require_sql")),
        ("POST", "/api/automations/{id}", Key::Checked("require_sql")),
        ("POST", "/api/backups", Key::Allowed),
        ("POST", "/api/backups/upload", Key::Denied),
        ("POST", "/api/backups/{key}/restore", Key::Denied),
        ("POST", "/api/batch", Key::Checked("may_write_record")),
        ("POST", "/api/branding/assets", Key::Allowed),
        ("POST", "/api/collections", Key::Checked("require_sql")),
        (
            "POST",
            "/api/collections/meta/dry-run-view",
            Key::Checked("require_sql"),
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-refresh",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-with-oauth2",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-with-otp",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-with-password",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/confirm-email-change",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/confirm-password-reset",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/confirm-verification",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/impersonate/{id}",
            Key::Checked("api_key"),
        ),
        (
            "POST",
            "/api/collections/{collection}/records",
            Key::Checked("may_write_record"),
        ),
        (
            "PUT",
            "/api/collections/{collection}/records",
            Key::Checked("may_write_record"),
        ),
        (
            "POST",
            "/api/collections/{collection}/records/{id}/revoke-tokens",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/request-email-change",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/request-otp",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/request-password-reset",
            Key::Allowed,
        ),
        (
            "POST",
            "/api/collections/{collection}/request-verification",
            Key::Allowed,
        ),
        ("POST", "/api/cron-preview", Key::Checked("require_sql")),
        ("POST", "/api/crons", Key::Checked("require_sql")),
        ("POST", "/api/crons/{id}", Key::Checked("require_sql")),
        ("POST", "/api/files/token", Key::Checked("via_key")),
        ("POST", "/api/oauth2-redirect", Key::Allowed),
        ("POST", "/api/projects", Key::Allowed),
        ("POST", "/api/projects/{name}/restart", Key::Allowed),
        ("POST", "/api/realtime", Key::Allowed),
        (
            "POST",
            "/api/settings/apple/generate-client-secret",
            Key::Allowed,
        ),
        ("POST", "/api/settings/mail/preview", Key::Allowed),
        ("POST", "/api/settings/rate-limits/explain", Key::Allowed),
        ("POST", "/api/settings/storage/clear-thumbs", Key::Allowed),
        ("POST", "/api/settings/test/email", Key::Allowed),
        ("POST", "/api/settings/test/s3", Key::Allowed),
        ("POST", "/api/setup/complete", Key::Allowed),
        ("POST", "/api/setup/database/test", Key::Allowed),
        ("POST", "/api/sql", Key::Denied),
        ("POST", "/api/team/keys", Key::Checked("via_key")),
        ("POST", "/api/templates", Key::Allowed),
        ("POST", "/api/templates/preview", Key::Allowed),
        ("POST", "/api/templates/{id}/send", Key::Allowed),
        ("POST", "/api/templates/{id}/test", Key::Allowed),
        (
            "PUT",
            "/api/collections/import",
            Key::Checked("key_may_not"),
        ),
    ];

    /// What an API key may do on a route, whatever its role, for a collection of one kind (the
    /// rows of `KEY_POLICY` are for an ordinary collection, those of `KEY_SYSTEM_POLICY` for the
    /// superusers and the OAuth2 links).
    ///
    /// * `Allowed`: nothing stops an owner's key (a lower role's key only by its role).
    /// * `Denied`: `key_may_not` refuses it in the guard.
    /// * `Checked`: decided by a check outside the guard's path rules, named in `checked`: a
    ///   handler (it sees the request's body) or a rule of the guard that `key_may_not` can't
    ///   model from the path. The test verifies that the call named in `checked` is still in
    ///   the source it lists; it does not run it, so `tests/roles_bypass.rs` has to.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Key {
        Allowed,
        Denied,
        Checked(&'static str),
    }

    impl Key {
        /// The kind, without what it names.
        fn kind(&self) -> &'static str {
            match self {
                Key::Allowed => "Allowed",
                Key::Denied => "Denied",
                Key::Checked(_) => "Checked",
            }
        }
    }

    /// The routes a key's request can't be decided for by the path alone: the name of the check,
    /// the source file that calls it, and the text of the call in that file.
    fn checked(method: &str, path: &str) -> Option<(&'static str, &'static str, &'static str)> {
        match (method, path) {
            ("PUT", "/api/collections/import") => Some((
                "key_may_not",
                include_str!("collections/api/import.rs"),
                "crate::roles::key_may_not(&Method::PATCH",
            )),
            ("PATCH", "/api/settings") => Some((
                "key_may_not_change",
                include_str!("settings/api.rs"),
                "key_may_not_change(&old, &new)",
            )),
            ("PATCH", "/api/projects/{name}/settings") => Some((
                "refuse_key_settings_change",
                include_str!("fleet.rs"),
                "crate::settings::refuse_key_settings_change(",
            )),
            ("POST", "/api/collections/{collection}/impersonate/{id}") => Some((
                "api_key",
                include_str!("records/auth_api.rs"),
                "c.is_superusers() && ctx.auth.credential.api_key.is_some()",
            )),
            ("POST" | "PATCH" | "DELETE", "/api/batch")
            | ("POST" | "PUT", "/api/collections/{collection}/records")
            | ("PATCH" | "DELETE", "/api/collections/{collection}/records/{id}") => Some((
                "may_write_record",
                include_str!("records/api/write.rs"),
                "crate::roles::may_write_record(",
            )),
            ("POST", "/api/team/keys") | ("DELETE", "/api/team/keys/{id}") => Some((
                "via_key",
                include_str!("guard.rs"),
                r#"role_path == "/api/team/keys" || role_path.starts_with("/api/team/keys/")"#,
            )),
            ("POST", "/api/files/token") => Some((
                "via_key",
                include_str!("guard.rs"),
                r#"request.uri().path() == "/api/files/token""#,
            )),
            ("PATCH" | "DELETE", "/api/collections/{collection}")
            | ("DELETE", "/api/collections/{collection}/truncate")
            | ("POST", "/api/collections/{collection}/import") => Some((
                "key_may_not",
                include_str!("guard.rs"),
                "via_key && crate::roles::key_may_not(",
            )),
            ("POST", "/api/collections") => Some((
                "require_sql",
                include_str!("collections/api/write.rs"),
                "require_view_owner(&core, &auth)?",
            )),
            ("POST", "/api/collections/meta/dry-run-view") => Some((
                "require_sql",
                include_str!("collections/api/meta.rs"),
                "require_view_owner(&core, &auth)?",
            )),
            ("POST", "/api/crons" | "/api/automations" | "/api/cron-preview")
            | ("PATCH", "/api/crons/{id}" | "/api/automations/{id}") => Some((
                "require_sql",
                include_str!("cron_jobs/api.rs"),
                "owner_only(&core, &auth)?",
            )),
            ("DELETE", "/api/crons/{id}" | "/api/automations/{id}") => Some((
                "require_sql",
                include_str!("cron_jobs/api.rs"),
                "owner_only(&core, &auth).is_ok()",
            )),
            ("POST", "/api/crons/{id}" | "/api/automations/{id}") => Some((
                "require_sql",
                include_str!("sql_console.rs"),
                r#"crate::roles::require_sql(&core, &auth, "Only owners can run SQL jobs.")?"#,
            )),
            _ => None,
        }
    }

    /// `path` for a collection of this name.
    fn sample_for(path: &str, collection: &str) -> String {
        sample(&path.replace("{collection}", collection))
    }

    /// What a key may do on `method` and `path`, for a collection of this name (an ordinary one:
    /// `posts`; the others the rules know by name: `_superusers`, `_externalAuths`).
    fn key_decision(method: &str, path: &str, collection: &str) -> Key {
        if key_may_not(&method.parse().unwrap(), &sample_for(path, collection)) {
            return Key::Denied;
        }
        match checked(method, path) {
            Some((check, ..)) => Key::Checked(check),
            None => Key::Allowed,
        }
    }

    /// The source without its `//` comments, so a call that was commented out is not there.
    fn code_of(source: &str) -> String {
        source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn key_routes() -> Vec<(String, String)> {
        let routes = routes();
        assert!(routes.len() > 60, "found only {} routes", routes.len());
        routes
    }

    #[test]
    fn every_route_has_a_key_decision() {
        let routes = key_routes();
        if std::env::var("PRINT_KEY_POLICY").is_ok() {
            // a route without a row prints as `Denied`: the row fails the test until someone
            // decides what a key may do there, instead of passing as "allowed"
            for (m, p) in &routes {
                let known = KEY_POLICY.iter().any(|(km, kp, _)| km == m && kp == p);
                let key = key_decision(m, p, "posts");
                let key = if known || key.kind() != "Allowed" {
                    format!("Key::{key:?}")
                } else {
                    "Key::Denied /* decide */".to_string()
                };
                println!("KEY: (\"{m}\", \"{p}\", {key}),");
            }
        }
        let mut missing = Vec::new();
        for (m, p) in &routes {
            let decided = key_decision(m, p, "posts");
            match KEY_POLICY.iter().find(|(km, kp, _)| km == m && kp == p) {
                None => missing.push(format!("{m} {p}")),
                Some((_, _, want)) => {
                    assert_eq!(
                        decided.kind(),
                        want.kind(),
                        "{m} {p}: the key rules changed; update KEY_POLICY on purpose"
                    );
                    if let Key::Checked(check) = want {
                        let (named, source, call) = checked(m, p)
                            .unwrap_or_else(|| panic!("{m} {p} has no check registered"));
                        assert_eq!(*check, named, "{m} {p}");
                        assert!(
                            code_of(source).contains(call),
                            "{m} {p}: {call} is not in the code that should call {check}"
                        );
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "routes without a key decision: {missing:?}"
        );
        for (m, p, _) in KEY_POLICY {
            assert!(
                routes.iter().any(|(rm, rp)| rm == m && rp == p),
                "KEY_POLICY lists {m} {p}, which isn't a route any more"
            );
        }
    }

    /// What a key may do on the routes of a collection, for the superusers and for the OAuth2
    /// links: the rows that differ from an ordinary collection's, and the rule that decides.
    /// (`auth-refresh` on `_superusers` is `Allowed` here, and a key is stopped there by what it
    /// is: `authenticate_key` makes it `refreshable: false`, refused in `auth_api.rs`.)
    #[test]
    fn a_key_is_refused_the_superusers_and_their_links() {
        let routes = key_routes();
        let mut denied = 0;
        for (m, p) in routes.iter().filter(|(_, p)| p.contains("{collection}")) {
            for collection in ["_superusers", "_externalAuths"] {
                let decided = key_decision(m, p, collection);
                let known = KEY_SYSTEM_POLICY
                    .iter()
                    .find(|(km, kp, kc, _)| km == m && kp == p && *kc == collection);
                match known {
                    Some((_, _, _, want)) => assert_eq!(
                        decided.kind(),
                        want.kind(),
                        "{m} {p} on {collection}: the key rules changed; update KEY_SYSTEM_POLICY"
                    ),
                    None => assert!(
                        decided.kind() == "Allowed" || decided.kind() == "Checked",
                        "{m} {p} on {collection} is {decided:?} and has no row in KEY_SYSTEM_POLICY"
                    ),
                }
                denied += usize::from(decided == Key::Denied);
            }
        }
        // a row for a route that is gone, or for a collection the rules don't know by name
        for (m, p, c, _) in KEY_SYSTEM_POLICY {
            assert!(
                p.contains("{collection}") && routes.iter().any(|(rm, rp)| rm == m && rp == p),
                "KEY_SYSTEM_POLICY lists {m} {p}, which isn't a route with a collection any more"
            );
            assert!(
                ["_superusers", "_externalAuths"].contains(c),
                "KEY_SYSTEM_POLICY lists {m} {p} for {c}, which no key rule names"
            );
        }
        // the rows that matter most, by name
        for (m, p, c) in [
            (
                "POST",
                "/api/collections/{collection}/records",
                "_superusers",
            ),
            (
                "PUT",
                "/api/collections/{collection}/records",
                "_superusers",
            ),
            (
                "PATCH",
                "/api/collections/{collection}/records/{id}",
                "_superusers",
            ),
            (
                "DELETE",
                "/api/collections/{collection}/records/{id}",
                "_superusers",
            ),
            (
                "POST",
                "/api/collections/{collection}/impersonate/{id}",
                "_superusers",
            ),
            (
                "DELETE",
                "/api/collections/{collection}/truncate",
                "_superusers",
            ),
            (
                "POST",
                "/api/collections/{collection}/import",
                "_superusers",
            ),
            ("PATCH", "/api/collections/{collection}", "_superusers"),
            (
                "POST",
                "/api/collections/{collection}/records",
                "_externalAuths",
            ),
            (
                "PUT",
                "/api/collections/{collection}/records",
                "_externalAuths",
            ),
            ("PATCH", "/api/collections/{collection}", "_externalAuths"),
        ] {
            assert_eq!(key_decision(m, p, c), Key::Denied, "{m} {p} on {c}");
        }
        assert!(denied >= 8, "only {denied} routes are refused to a key");
    }

    const KEY_SYSTEM_POLICY: &[(&str, &str, &str, Key)] = &[
        (
            "DELETE",
            "/api/collections/{collection}",
            "_superusers",
            Key::Denied,
        ),
        (
            "DELETE",
            "/api/collections/{collection}",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "DELETE",
            "/api/collections/{collection}/records/{id}",
            "_superusers",
            Key::Denied,
        ),
        (
            "DELETE",
            "/api/collections/{collection}/records/{id}",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "DELETE",
            "/api/collections/{collection}/records/{id}/external-auths/{provider}",
            "_superusers",
            Key::Denied,
        ),
        (
            "DELETE",
            "/api/collections/{collection}/records/{id}/external-auths/{provider}",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "DELETE",
            "/api/collections/{collection}/truncate",
            "_superusers",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/import",
            "_superusers",
            Key::Denied,
        ),
        (
            "DELETE",
            "/api/collections/{collection}/truncate",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/import",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/refresh",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "PATCH",
            "/api/collections/{collection}",
            "_superusers",
            Key::Denied,
        ),
        (
            "PATCH",
            "/api/collections/{collection}",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "PATCH",
            "/api/collections/{collection}/records/{id}",
            "_superusers",
            Key::Denied,
        ),
        (
            "PATCH",
            "/api/collections/{collection}/records/{id}",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-refresh",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-with-oauth2",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-with-otp",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/auth-with-password",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/confirm-email-change",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/confirm-password-reset",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/confirm-verification",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/impersonate/{id}",
            "_superusers",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/impersonate/{id}",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/records",
            "_superusers",
            Key::Denied,
        ),
        (
            "PUT",
            "/api/collections/{collection}/records",
            "_superusers",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/records",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "PUT",
            "/api/collections/{collection}/records",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/records/{id}/revoke-tokens",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/request-email-change",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/request-otp",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/request-password-reset",
            "_externalAuths",
            Key::Denied,
        ),
        (
            "POST",
            "/api/collections/{collection}/request-verification",
            "_externalAuths",
            Key::Denied,
        ),
    ];
}
