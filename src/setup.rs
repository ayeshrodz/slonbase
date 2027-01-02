//! First-run setup: connect a database, initialize it and create the first superuser.
//!
//! The web endpoints only work while the app is in setup mode and require the one-time
//! setup token printed at startup (sent as the `X-Setup-Token` header).

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse};
use deadpool_postgres::Pool;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::app::{self, App, Mode, SetupMode};
use crate::config::{self, Loaded};
use crate::db::{self, ServerInfo};
use crate::error::ApiError;
use crate::ids::constant_time_eq;
use crate::superusers::{self, CreateFirst, FieldErrors};

pub const TOKEN_HEADER: &str = "x-setup-token";

const SETUP_PAGE: &str = include_str!("../assets/setup.html");

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupRequest {
    #[serde(default)]
    pub database_url: Option<String>,
    pub email: String,
    pub password: String,
}

#[derive(Debug)]
pub enum SetupError {
    Validation(FieldErrors),
    BadRequest(String),
    Internal(anyhow::Error),
}

impl From<SetupError> for ApiError {
    fn from(err: SetupError) -> Self {
        match err {
            SetupError::Validation(errors) => ApiError::validation(errors),
            SetupError::BadRequest(message) => ApiError::bad_request(message),
            SetupError::Internal(err) if err.chain().any(|e| e.is::<crate::passwords::Busy>()) => {
                ApiError::internal(err)
            }
            SetupError::Internal(err) => {
                tracing::error!(error = %format!("{err:#}"), "setup failed");
                // only the person holding the setup token sees this, and they need the details
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Setup failed: {err:#}"),
                )
            }
        }
    }
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetupError::Validation(errors) => {
                let parts: Vec<String> = errors.iter().map(|(k, v)| format!("{k}: {v}")).collect();
                write!(f, "{}", parts.join("; "))
            }
            SetupError::BadRequest(message) => write!(f, "{message}"),
            SetupError::Internal(err) => write!(f, "{err:#}"),
        }
    }
}

/// Runs the whole setup. `pool` is the already configured database, if any.
/// Returns the pool and the config to persist (when the URL came from the request).
pub async fn perform(
    pool: Option<Pool>,
    loaded: &Loaded,
    req: SetupRequest,
) -> Result<(Pool, Option<Loaded>), SetupError> {
    let mut errors = superusers::validate(&req.email, &req.password);
    let request_url = req
        .database_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty());

    let (pool, new_url) = match (pool, request_url) {
        (Some(pool), None) => (pool, None),
        (Some(_), Some(_)) => {
            return Err(SetupError::BadRequest(
                "The database is already configured; leave the database URL empty.".into(),
            ));
        }
        (None, Some(url)) => {
            if !errors.is_empty() {
                return Err(SetupError::Validation(errors));
            }
            let pool = db::connect_api(url, &loaded.effective.database)
                .map_err(|e| SetupError::BadRequest(format!("{e:#}")))?;
            (pool, Some(url.to_string()))
        }
        (None, None) => {
            errors.insert("databaseUrl", "A database URL is required.".into());
            return Err(SetupError::Validation(errors));
        }
    };
    if !errors.is_empty() {
        return Err(SetupError::Validation(errors));
    }

    let key = crate::secrets::from_config(&loaded.effective)
        .map_err(|e| SetupError::BadRequest(format!("{e:#}")))?;
    app::prepare(&pool, key.as_ref())
        .await
        .map_err(|e| SetupError::BadRequest(format!("{e:#}")))?;

    let created = match superusers::create_first(&pool, &req.email, &req.password)
        .await
        .map_err(SetupError::Internal)?
    {
        CreateFirst::Created => {
            tracing::info!("created the first superuser");
            true
        }
        CreateFirst::AlreadyExists => {
            // reconnecting to an existing installation: prove you own it
            if !superusers::verify(&pool, &req.email, &req.password)
                .await
                .map_err(SetupError::Internal)?
            {
                return Err(SetupError::BadRequest(
                    "This database already contains a slonbase installation. \
                     Sign in with one of its superusers to reconnect to it."
                        .into(),
                ));
            }
            tracing::info!("reconnected to an existing installation");
            false
        }
    };

    let new_config = match new_url {
        Some(url) => {
            let mut updated = loaded.clone();
            // a new installation (not a reconnection) starts with limits on hook code; a configuration file that
            // sets one already, or names a database, is left as its owner wrote it
            // (what a flag or an environment variable set for this run is kept as it is)
            if created && is_new_installation(&updated) {
                updated.file.hooks.timeout_seconds = 60;
                updated.file.hooks.memory_limit_mb = 128;
                if !updated.hook_timeout_overridden {
                    updated.effective.hooks.timeout_seconds = 60;
                }
                if !updated.hook_memory_overridden {
                    updated.effective.hooks.memory_limit_mb = 128;
                }
            }
            // the file keeps the folders this run uses (the packaged service passes them as
            // flags), so a command run by hand with `--config` finds the same ones; the ones an
            // existing file sets stay as they are
            config::keep_paths(&mut updated.file, &updated.effective, &updated.path);
            updated.file.database.url = Some(url.clone());
            updated.effective.database.url = Some(url);
            config::save(&updated.path, &updated.file).map_err(SetupError::Internal)?;
            tracing::info!(path = %updated.path.display(), "saved the database configuration");
            Some(updated)
        }
        None => None,
    };

    Ok((pool, new_config))
}

/// Whether the config file names no database and sets neither hook limit. `slonbase config set`
/// may have made the file before the installation is set up.
fn is_new_installation(loaded: &Loaded) -> bool {
    let text = std::fs::read_to_string(&loaded.path).unwrap_or_default();
    loaded.file.database.url.is_none()
        && ["hooks.timeout_seconds", "hooks.memory_limit_mb"]
            .iter()
            .all(|name| config::keys::find(name).is_ok_and(|key| !config::edit::sets(&text, key)))
}

/// A new installation (no database configured, see also [`is_new_installation`]) starts with
/// limits on hook code, unless a flag or an environment variable set them. Only the running
/// configuration changes here; the file is written when setup creates the installation.
pub fn apply_new_install_hook_limits(loaded: &mut Loaded) {
    if loaded.effective.database.url.is_some() || !is_new_installation(loaded) {
        return;
    }
    if !loaded.hook_timeout_overridden {
        loaded.effective.hooks.timeout_seconds = 60;
    }
    if !loaded.hook_memory_overridden {
        loaded.effective.hooks.memory_limit_mb = 128;
    }
}

/// Returns the current setup state if the request carries a valid token.
fn authorize(app: &App, headers: &HeaderMap) -> Result<SetupMode, ApiError> {
    let Mode::Setup(setup) = app.mode() else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Setup has already been completed.",
        ));
    };
    let provided = headers
        .get(TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !constant_time_eq(provided, &setup.token) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "Missing or invalid setup token. Use the setup link printed in the server logs.",
        ));
    }
    Ok(setup)
}

/// The setup page's policy: its own inline script (by hash) and nothing from elsewhere, since
/// its URL carries the setup token.
fn page_policy() -> &'static str {
    static POLICY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    POLICY.get_or_init(|| {
        use base64::Engine;
        use sha2::{Digest, Sha256};
        let script = SETUP_PAGE
            .split_once("<script>")
            .and_then(|(_, rest)| rest.split_once("</script>"))
            .map(|(script, _)| script)
            .unwrap_or_default();
        let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(script));
        format!(
            "default-src 'none'; script-src 'sha256-{hash}'; style-src 'unsafe-inline'; \
             font-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; \
             form-action 'none'; frame-ancestors 'none'"
        )
    })
}

pub async fn page() -> impl IntoResponse {
    (
        [
            ("cache-control", "no-store"),
            ("referrer-policy", "no-referrer"),
            ("x-frame-options", "DENY"),
            ("content-security-policy", page_policy()),
        ],
        Html(SETUP_PAGE),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusResponse {
    needs_database: bool,
}

pub async fn status(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let setup = authorize(&app, &headers)?;
    Ok(Json(StatusResponse {
        needs_database: setup.pool.is_none(),
    }))
}

#[derive(Deserialize)]
pub struct TestDatabaseRequest {
    url: String,
}

pub async fn test_database(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(req): Json<TestDatabaseRequest>,
) -> Result<Json<ServerInfo>, ApiError> {
    let setup = authorize(&app, &headers)?;
    if setup.pool.is_some() {
        return Err(ApiError::bad_request("The database is already configured."));
    }

    let pool = db::connect(req.url.trim(), &app.config().effective.database)
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let result = db::check_server(&pool).await;
    pool.close();

    result
        .map(Json)
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))
}

pub async fn complete(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(req): Json<SetupRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let _guard = app.setup_lock.lock().await;
    // checked after taking the lock: a concurrent request may have just finished
    let setup = authorize(&app, &headers)?;

    let (pool, new_config) = perform(setup.pool, &app.config(), req).await?;
    if let Some(loaded) = new_config {
        app.set_config(loaded);
    }
    let config = app.config();
    let url = config.effective.database.url.clone().unwrap_or_default();
    let core =
        crate::core::Core::start_with(pool, &url, &config.effective, app.hooks.clone(), true)
            .await
            .map_err(ApiError::internal)?;
    if let Err(err) = app.migrate(&core).await {
        // the setup itself is done: keep trying the migrations in the background
        let message = format!("Setup completed, but a migration failed: {err:#}");
        // out of the setup mode before the lock is let go: a second `complete` must not find
        // the setup still open and start another core
        app.set_mode(crate::app::Mode::Starting {
            status: format!("{err:#}"),
        });
        let app = app.clone();
        tokio::spawn(async move { app.migrate_and_ready(core).await });
        return Err(ApiError::bad_request(message));
    }
    core.hooks.ready(&core).await;
    app.ready(core);
    tracing::info!("setup completed");

    Ok(Json(json!({ "message": "Setup completed." })))
}

#[cfg(test)]
mod hook_limit_tests {
    use super::*;
    use crate::config::{Overrides, load};

    fn loaded(dir: &std::path::Path, overrides: Overrides) -> Loaded {
        load(&dir.join("slonbase.toml"), overrides).unwrap()
    }

    /// `config set` can create the file before the installation is set up.
    #[test]
    fn a_file_with_neither_limit_and_no_database_is_still_a_new_installation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slonbase.toml");
        for (text, seconds) in [
            ("[server]\nbind = \"127.0.0.1:1\"\n", 60),
            ("[hooks]\ntimeout_seconds = 0\n", 0),
            ("[database]\nurl = \"postgres://localhost/x\"\n", 0),
        ] {
            std::fs::write(&path, text).unwrap();
            let mut loaded = loaded(dir.path(), Overrides::default());
            apply_new_install_hook_limits(&mut loaded);
            assert_eq!(loaded.effective.hooks.timeout_seconds, seconds, "{text}");
        }
    }

    #[test]
    fn a_new_installation_gets_hook_limits_before_setup_unless_set() {
        let dir = tempfile::tempdir().unwrap();
        let mut fresh = loaded(dir.path(), Overrides::default());
        apply_new_install_hook_limits(&mut fresh);
        assert_eq!(fresh.effective.hooks.timeout_seconds, 60);
        assert_eq!(fresh.effective.hooks.memory_limit_mb, 128);
        // the file itself is written when setup creates the installation
        assert_eq!(fresh.file.hooks.timeout_seconds, 0);

        // an explicit value, zero included, is the operator's
        let mut set = loaded(
            dir.path(),
            Overrides {
                hooks_timeout: Some(0),
                hooks_memory: Some(256),
                ..Overrides::default()
            },
        );
        apply_new_install_hook_limits(&mut set);
        assert_eq!(set.effective.hooks.timeout_seconds, 0);
        assert_eq!(set.effective.hooks.memory_limit_mb, 256);

        // a database that is configured already is an existing installation
        let mut existing = loaded(
            dir.path(),
            Overrides {
                database_url: Some("postgres://localhost/x".into()),
                ..Overrides::default()
            },
        );
        apply_new_install_hook_limits(&mut existing);
        assert_eq!(existing.effective.hooks.timeout_seconds, 0);
    }
}
