//! Who may make a request of the API: each request is one [`Operation`], and `rule` is the one
//! table of the dashboard roles and API key roles allowed to do each. The request guard asks
//! [`decide`] for every request by a superuser, routes added by extensions included (a request no
//! operation names is [`Operation::Read`] or [`Operation::Administer`]).
//!
//! An operation is found from the method and the path as the handlers read it (see
//! [`crate::roles::canonical_path`]), by [`Operation::of`].

use axum::http::Method;

use crate::roles::Role;

use KeyRefusal::{ManagesKeys, OutsideItsLimits};
use KeyRule::{AtLeast, Never};
use Role::{Admin, Developer, Owner, Viewer};

/// What a request does, as far as roles and API keys are concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    /// Looking at anything (`GET`, `HEAD`, `OPTIONS`) not named below.
    Read,
    /// Looking at the code the instance has loaded (`/api/extensions`, its settings).
    ReadExtensions,
    /// Downloading a backup: the whole installation in one file (`GET /api/backups/{key}`).
    DownloadBackup,
    /// What every superuser does for their own session: realtime subscriptions, file tokens,
    /// `/api/team/me`.
    Session,
    /// What every superuser does for their own account in the superusers collection: signing in,
    /// OTPs, password resets, ending their sessions (the routes of `ACCOUNT_ROUTES` and
    /// `records/{id}/revoke-tokens`).
    SuperuserAccount,
    /// Changing a superuser's record: theirs to do, or an owner's.
    UpdateSuperuser { id: String },
    /// Unlinking a superuser's account from an OAuth2 provider: theirs to do, or an owner's.
    UnlinkSuperuser { id: String },
    /// Any other write to the superusers: their records, their impersonation, their collection.
    WriteSuperusers,
    /// Writes to the accounts' links to OAuth2 providers: a link to a superuser signs in as them.
    WriteOAuth2Links,
    /// Collections, their records and the other data requests (`/api/collections/...`).
    WriteData,
    /// A batch of record requests (each is checked as it would be on its own, see `batch.rs`).
    Batch,
    /// Running a job or an automation now (`POST /api/crons/{id}`, `/api/automations/{id}`).
    RunJob,
    /// Previewing an email (`/api/settings/mail/preview`).
    PreviewMail,
    /// Previewing a template (`/api/templates/preview`).
    PreviewTemplate,
    /// Sending a template (`POST /api/templates/{id}/send`).
    SendTemplate,
    /// Making or deleting API keys.
    ManageKeys,
    /// Adding a backup file to restore.
    UploadBackup,
    /// Restoring a backup: the whole installation, its accounts and keys included.
    RestoreBackup,
    /// Changing a member's role (`PATCH /api/team/members/{id}`).
    ChangeRole,
    /// Any other write to the members.
    ManageMembers,
    /// Deleting a project.
    DeleteProject,
    /// The SQL console: it reads every table, the signing secret and password hashes included.
    RunSql,
    /// Any other write: settings, backups, branding, jobs, templates, projects, logs...
    Administer,
}

/// Why an API key, of any role, may not do something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRefusal {
    /// A key may expire and be limited to some addresses: if it could make or delete keys
    /// (whatever its role, an owner's too), it would make itself a key that doesn't.
    ManagesKeys,
    /// An account, a token or a way in that the key made or opened would have neither of the
    /// key's limits: writes to the superusers, their impersonation and their OAuth2 links, to the
    /// definition of either collection, restoring a backup or adding one to restore, changing a
    /// member's role, and the SQL console.
    OutsideItsLimits,
}

impl KeyRefusal {
    pub fn message(self) -> &'static str {
        match self {
            Self::ManagesKeys => "An API key can't create or delete API keys.",
            Self::OutsideItsLimits => {
                "An API key can't do that: change superusers or their links, impersonate them, restore backups, change members' roles or use the SQL console."
            }
        }
    }
}

/// What an API key needs to do an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRule {
    /// A key of this role or above.
    AtLeast(Role),
    /// No key, of any role.
    Never(KeyRefusal),
}

/// Who may do an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    /// The lowest role of a superuser signed in.
    pub person: Role,
    /// What an API key needs (a key acts for its superuser with at most its own role).
    pub key: KeyRule,
}

const fn rule(person: Role, key: KeyRule) -> Rule {
    Rule { person, key }
}

/// The policy: who may do each operation. (Besides, a superuser may change their own record and
/// unlink their own OAuth2 accounts whatever their role, but never with a key: see [`decide`].)
pub fn rule_of(op: &Operation) -> Rule {
    match op {
        Operation::Read => rule(Viewer, AtLeast(Viewer)),
        Operation::ReadExtensions => rule(Developer, AtLeast(Developer)),
        Operation::DownloadBackup => rule(Owner, AtLeast(Owner)),
        Operation::Session => rule(Viewer, AtLeast(Viewer)),
        // a key acts for its superuser, and a read-only key must not take over the account
        Operation::SuperuserAccount => rule(Viewer, AtLeast(Owner)),
        Operation::UpdateSuperuser { .. }
        | Operation::UnlinkSuperuser { .. }
        | Operation::WriteSuperusers => rule(Owner, Never(OutsideItsLimits)),
        Operation::WriteOAuth2Links => rule(Owner, Never(OutsideItsLimits)),
        Operation::WriteData
        | Operation::Batch
        | Operation::RunJob
        | Operation::PreviewMail
        | Operation::PreviewTemplate
        | Operation::SendTemplate => rule(Developer, AtLeast(Developer)),
        Operation::ManageKeys => rule(Admin, Never(ManagesKeys)),
        Operation::UploadBackup => rule(Admin, Never(OutsideItsLimits)),
        Operation::RestoreBackup | Operation::ChangeRole | Operation::RunSql => {
            rule(Owner, Never(OutsideItsLimits))
        }
        Operation::ManageMembers | Operation::DeleteProject => rule(Owner, AtLeast(Owner)),
        Operation::Administer => rule(Admin, AtLeast(Admin)),
    }
}

/// What follows `/api/collections/{name}` in `path`, when it starts so (`name` may be only the
/// start of the collection's name).
fn after_collection<'a>(path: &'a str, name: &str) -> Option<&'a str> {
    path.strip_prefix("/api/collections/")?.strip_prefix(name)
}

/// Whether `path` is the endpoint that makes file tokens.
pub fn is_file_token(path: &str) -> bool {
    path == "/api/files/token"
}

/// Whether `path` is a collection's, or under it (`/api/collections/{name}/...`).
fn under_collection(path: &str, name: &str) -> bool {
    after_collection(path, name).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

const SUPERUSERS: &str = crate::collections::model::SUPERUSERS_COLLECTION_NAME;

/// The routes of an account under the superusers collection (what follows
/// `/api/collections/_superusers/`) that every superuser uses for their own account, whatever
/// their role, besides `records/{id}/revoke-tokens`.
const ACCOUNT_ROUTES: &[&str] = &[
    "auth-methods",
    "auth-refresh",
    "auth-with-oauth2",
    "auth-with-otp",
    "auth-with-password",
    "confirm-email-change",
    "confirm-password-reset",
    "confirm-verification",
    "request-email-change",
    "request-otp",
    "request-password-reset",
    "request-verification",
];

/// Whether `rest`, what follows `/api/collections/_superusers/`, is one of the account's routes:
/// one of [`ACCOUNT_ROUTES`], or ending a superuser's sessions (the handler allows it for the
/// superuser themselves, or an owner; it only closes doors, so a key with the owner's role may).
fn account_route(rest: &str) -> bool {
    ACCOUNT_ROUTES.contains(&rest)
        || rest
            .strip_prefix("records/")
            .and_then(|r| r.strip_suffix("/revoke-tokens"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// The routes that ask for a list in a body (`POST .../query`, `POST .../aggregate`).
pub(crate) const POSTED_LISTS: [&str; 2] = [
    "/api/collections/{collection}/query",
    "/api/collections/{collection}/aggregate",
];

/// A list asked for in a body is a read: the path of the `GET` it stands for, which roles, API
/// keys and rate limits go by. `route` is the route the request matched: an extension's route
/// of its own with such a path (`/api/collections/reports/query`) is the `POST` it says.
pub(crate) fn posted_list(method: &Method, route: &str, path: &str) -> Option<String> {
    if *method != Method::POST || !POSTED_LISTS.contains(&route) {
        return None;
    }
    Some(match path.trim_end_matches('/').strip_suffix("/query") {
        Some(collection) => format!("{collection}/records"),
        None => path.to_string(),
    })
}

impl Operation {
    /// The operation of a request: `path` is the path as the handlers read it (see
    /// [`crate::roles::canonical_path`]).
    ///
    /// The first check below that matches decides, so their order is significant: it keeps each
    /// superuser account action from being taken for a write to the superusers, and key
    /// management from being taken for a data write.
    pub fn of(method: &Method, path: &str) -> Self {
        if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
            let backup_file = path.starts_with("/api/backups/")
                && !path.ends_with("/restore")
                && path.matches('/').count() == 3;
            return if backup_file {
                Self::DownloadBackup
            } else if path == "/api/extensions" || path == "/api/extensions/settings" {
                Self::ReadExtensions
            } else {
                Self::Read
            };
        }
        if after_collection(path, SUPERUSERS)
            .and_then(|r| r.strip_prefix('/'))
            .is_some_and(account_route)
        {
            return Self::SuperuserAccount;
        }
        if path == "/api/realtime" || is_file_token(path) || path == "/api/team/me" {
            return Self::Session;
        }
        if under_collection(
            path,
            crate::collections::system::EXTERNAL_AUTHS_COLLECTION_NAME,
        ) {
            return Self::WriteOAuth2Links;
        }
        if path == "/api/team/keys" || path.starts_with("/api/team/keys/") {
            return Self::ManageKeys;
        }
        if (path == "/api/collections" || path.starts_with("/api/collections/"))
            && !under_collection(path, SUPERUSERS)
            && !path.contains("/impersonate/")
        {
            return Self::WriteData;
        }
        let post = *method == Method::POST;
        match path {
            "/api/batch" => return Self::Batch,
            "/api/settings/mail/preview" => return Self::PreviewMail,
            "/api/templates/preview" => return Self::PreviewTemplate,
            "/api/sql" => return Self::RunSql,
            "/api/backups/upload" => return Self::UploadBackup,
            _ => {}
        }
        if post && (path.starts_with("/api/crons/") || path.starts_with("/api/automations/")) {
            return Self::RunJob;
        }
        if post && path.starts_with("/api/templates/") && path.ends_with("/send") {
            return Self::SendTemplate;
        }
        if path.starts_with("/api/backups/") && path.ends_with("/restore") {
            return Self::RestoreBackup;
        }
        if path.starts_with("/api/team/members") {
            return if *method == Method::PATCH && path.starts_with("/api/team/members/") {
                Self::ChangeRole
            } else {
                Self::ManageMembers
            };
        }
        if *method == Method::DELETE && path.starts_with("/api/projects/") {
            return Self::DeleteProject;
        }
        if under_collection(path, SUPERUSERS) {
            let record =
                after_collection(path, SUPERUSERS).and_then(|r| r.strip_prefix("/records/"));
            if let Some(id) = record.filter(|_| *method == Method::PATCH) {
                return Self::UpdateSuperuser { id: id.into() };
            }
            let link = record
                .filter(|_| *method == Method::DELETE)
                .and_then(|rest| {
                    let (id, rest) = rest.split_once('/')?;
                    let provider = rest.strip_prefix("external-auths/")?;
                    (!provider.is_empty() && !provider.contains('/')).then_some(id)
                });
            if let Some(id) = link {
                return Self::UnlinkSuperuser { id: id.into() };
            }
            return Self::WriteSuperusers;
        }
        Self::Administer
    }

    /// The superuser who may do this themselves, whatever their role (never with a key).
    fn superuser_itself(&self) -> Option<&str> {
        match self {
            Self::UpdateSuperuser { id } | Self::UnlinkSuperuser { id } => Some(id),
            _ => None,
        }
    }
}

/// Who makes a request: a superuser (`superuser`, their id) with `role`, signed in or through an
/// API key (`via_key`, the key's role).
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    pub superuser: &'a str,
    pub role: Role,
    pub via_key: bool,
}

/// Why a request is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// No API key may do this.
    Key(KeyRefusal),
    /// The caller's role doesn't allow it.
    Role(Role),
}

/// Whether `caller` may do `op`.
pub fn decide(op: &Operation, caller: Caller) -> Result<(), Refusal> {
    let rule = rule_of(op);
    let lowest = match rule.key {
        Never(why) if caller.via_key => return Err(Refusal::Key(why)),
        AtLeast(role) if caller.via_key => role,
        _ => rule.person,
    };
    let themselves = !caller.via_key && op.superuser_itself() == Some(caller.superuser);
    if caller.role == Owner || themselves || caller.role >= lowest {
        Ok(())
    } else {
        Err(Refusal::Role(caller.role))
    }
}

/// Whether a superuser signed in with `role` may make a request (`method` and the path as the
/// handlers read it), not counting what they may do to their own account.
pub fn person_may(role: Role, method: &Method, path: &str) -> bool {
    role == Owner || role >= rule_of(&Operation::of(method, path)).person
}

/// Whether no API key, of any role (an owner's too), may make a request: see
/// [`KeyRefusal::OutsideItsLimits`].
pub fn no_key_may(method: &Method, path: &str) -> bool {
    rule_of(&Operation::of(method, path)).key == Never(OutsideItsLimits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(superuser: &str, role: Role) -> Caller<'_> {
        Caller {
            superuser,
            role,
            via_key: false,
        }
    }

    fn key(role: Role) -> Caller<'static> {
        Caller {
            superuser: "me",
            role,
            via_key: true,
        }
    }

    fn op(method: Method, path: &str) -> Operation {
        Operation::of(&method, path)
    }

    #[test]
    fn requests_name_their_operation() {
        for (method, path, want) in [
            (Method::GET, "/api/sql", Operation::Read),
            (
                Method::HEAD,
                "/api/backups/b.zip",
                Operation::DownloadBackup,
            ),
            (Method::GET, "/api/backups/b.zip/restore", Operation::Read),
            (Method::GET, "/api/extensions", Operation::ReadExtensions),
            (Method::POST, "/api/realtime", Operation::Session),
            (
                Method::POST,
                "/api/collections/_superusers/auth-with-password",
                Operation::SuperuserAccount,
            ),
            (
                Method::POST,
                "/api/collections/_superusers/records/me/revoke-tokens",
                Operation::SuperuserAccount,
            ),
            (
                Method::DELETE,
                "/api/collections/_superusers/truncate",
                Operation::WriteSuperusers,
            ),
            (
                Method::PATCH,
                "/api/collections/_superusers/records/me",
                Operation::UpdateSuperuser { id: "me".into() },
            ),
            (
                Method::DELETE,
                "/api/collections/_superusers/records/me/external-auths/google",
                Operation::UnlinkSuperuser { id: "me".into() },
            ),
            (
                Method::DELETE,
                "/api/collections/_superusers/records/me",
                Operation::WriteSuperusers,
            ),
            (
                Method::POST,
                "/api/collections/_superusers/impersonate/me",
                Operation::WriteSuperusers,
            ),
            (
                Method::POST,
                "/api/collections/_superusersx/records",
                Operation::WriteData,
            ),
            (
                Method::POST,
                "/api/collections/_externalAuths/records",
                Operation::WriteOAuth2Links,
            ),
            (
                Method::POST,
                "/api/collections/posts/records",
                Operation::WriteData,
            ),
            (
                Method::POST,
                "/api/collections/posts/impersonate/x",
                Operation::Administer,
            ),
            (Method::POST, "/api/batch", Operation::Batch),
            (Method::POST, "/api/crons/report", Operation::RunJob),
            (Method::PATCH, "/api/crons/report", Operation::Administer),
            (
                Method::POST,
                "/api/templates/x/send",
                Operation::SendTemplate,
            ),
            (Method::DELETE, "/api/team/keys/x", Operation::ManageKeys),
            (Method::POST, "/api/backups/upload", Operation::UploadBackup),
            (
                Method::POST,
                "/api/backups/b.zip/restore",
                Operation::RestoreBackup,
            ),
            (Method::PATCH, "/api/team/members/x", Operation::ChangeRole),
            (
                Method::DELETE,
                "/api/team/members/x",
                Operation::ManageMembers,
            ),
            (Method::DELETE, "/api/projects/x", Operation::DeleteProject),
            (Method::PATCH, "/api/projects/x", Operation::Administer),
            (Method::POST, "/api/sql", Operation::RunSql),
            (Method::POST, "/api/custom", Operation::Administer),
        ] {
            assert_eq!(op(method.clone(), path), want, "{method} {path}");
        }
    }

    #[test]
    fn only_the_account_routes_are_open_to_every_superuser() {
        for path in [
            "auth-with-password",
            "auth-refresh",
            "request-otp",
            "confirm-email-change",
            "records/me/revoke-tokens",
        ] {
            let path = format!("/api/collections/_superusers/{path}");
            assert_eq!(
                op(Method::POST, &path),
                Operation::SuperuserAccount,
                "{path}"
            );
        }
        for path in [
            "",
            "truncate",
            "import",
            "refresh",
            "anything",
            "x/revoke-tokens",
            "auth-with-password/",
            "auth-with-password/x",
            "records/revoke-tokens",
            "/records/me/revoke-tokens",
            "records/me/x/revoke-tokens",
        ] {
            let path = format!("/api/collections/_superusers/{path}");
            let op = op(Method::POST, &path);
            assert_eq!(
                decide(&op, person("me", Role::Admin)),
                Err(Refusal::Role(Role::Admin)),
                "{path}"
            );
            assert_eq!(
                decide(&op, key(Role::Owner)),
                Err(Refusal::Key(KeyRefusal::OutsideItsLimits)),
                "{path}"
            );
        }
        // unlinking a provider whose name ends the path like the account route does
        assert_eq!(
            op(
                Method::DELETE,
                "/api/collections/_superusers/records/me/external-auths/revoke-tokens"
            ),
            Operation::UnlinkSuperuser { id: "me".into() }
        );
    }

    #[test]
    fn a_collection_named_like_the_superusers_is_data() {
        for path in [
            "/api/collections/_superusersx",
            "/api/collections/_superusersx/records",
        ] {
            assert_eq!(op(Method::POST, path), Operation::WriteData, "{path}");
        }
    }

    #[test]
    fn data_writes_are_under_the_collections_path() {
        assert_eq!(op(Method::POST, "/api/collections"), Operation::WriteData);
        for path in ["/api/collectionsx", "/api/collections-export/records"] {
            assert_eq!(op(Method::POST, path), Operation::Administer, "{path}");
        }
    }

    #[test]
    fn a_superuser_changes_their_own_record_but_not_with_a_key() {
        let own = op(Method::PATCH, "/api/collections/_superusers/records/me");
        assert_eq!(decide(&own, person("me", Role::Viewer)), Ok(()));
        assert_eq!(
            decide(&own, person("other", Role::Admin)),
            Err(Refusal::Role(Role::Admin))
        );
        assert_eq!(decide(&own, person("other", Role::Owner)), Ok(()));
        for role in [Role::Viewer, Role::Owner] {
            assert_eq!(
                decide(&own, key(role)),
                Err(Refusal::Key(KeyRefusal::OutsideItsLimits))
            );
        }
        let unlink = op(
            Method::DELETE,
            "/api/collections/_superusers/records/me/external-auths/google",
        );
        assert_eq!(decide(&unlink, person("me", Role::Viewer)), Ok(()));
        assert_eq!(
            decide(&unlink, person("other", Role::Viewer)),
            Err(Refusal::Role(Role::Viewer))
        );
    }

    #[test]
    fn what_no_key_may_do() {
        for (method, path, why) in [
            (Method::POST, "/api/team/keys", KeyRefusal::ManagesKeys),
            (Method::POST, "/api/sql", KeyRefusal::OutsideItsLimits),
            (
                Method::POST,
                "/api/backups/b.zip/restore",
                KeyRefusal::OutsideItsLimits,
            ),
            (
                Method::PATCH,
                "/api/team/members/x",
                KeyRefusal::OutsideItsLimits,
            ),
            (
                Method::POST,
                "/api/collections/_externalAuths/records",
                KeyRefusal::OutsideItsLimits,
            ),
        ] {
            let op = op(method.clone(), path);
            assert_eq!(
                decide(&op, key(Role::Owner)),
                Err(Refusal::Key(why)),
                "{path}"
            );
            assert_eq!(decide(&op, person("me", Role::Owner)), Ok(()), "{path}");
        }
        // what every superuser does for their account, a key does only with the owner's role
        let sign_in = op(
            Method::POST,
            "/api/collections/_superusers/auth-with-password",
        );
        assert_eq!(decide(&sign_in, person("me", Role::Viewer)), Ok(()));
        assert_eq!(
            decide(&sign_in, key(Role::Admin)),
            Err(Refusal::Role(Role::Admin))
        );
        assert_eq!(decide(&sign_in, key(Role::Owner)), Ok(()));
    }

    #[test]
    fn a_key_has_its_own_role() {
        let write = op(Method::POST, "/api/collections/posts/records");
        assert_eq!(
            decide(&write, key(Role::Viewer)),
            Err(Refusal::Role(Role::Viewer))
        );
        assert_eq!(decide(&write, key(Role::Developer)), Ok(()));
        let settings = op(Method::PATCH, "/api/settings");
        assert_eq!(
            decide(&settings, key(Role::Developer)),
            Err(Refusal::Role(Role::Developer))
        );
        assert_eq!(decide(&settings, key(Role::Admin)), Ok(()));
    }
}
