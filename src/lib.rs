//! slonbase: a lightweight PocketBase-style backend powered by PostgreSQL.
//!
//! The `slonbase` binary is [`cli::run`] with no extensions. To add hooks, routes and cron
//! jobs, depend on this crate and run the command line from your own `main`:
//!
//! ```no_run
//! use axum::routing::get;
//!
//! #[tokio::main]
//! async fn main() -> std::process::ExitCode {
//!     let mut ext = slonbase::Extensions::default();
//!     ext.hooks.on_record_create_request.add(&["posts"], |mut e, next| async move {
//!         e.record.insert("status".into(), "draft".into());
//!         next.run(e).await
//!     });
//!     ext.route("/hello", get(|| async { "Hello!" }));
//!     slonbase::cli::run(ext).await
//! }
//! ```

use std::sync::Arc;

pub mod app;
pub mod assets;
pub mod auth;
pub mod automations;
pub mod backup_crypt;
pub mod backups;
pub mod cli;
pub mod cluster;
pub mod collections;
pub mod config;
pub mod connections;
pub mod core;
pub mod count_cache;
pub mod cron;
pub mod cron_jobs;
pub mod datetime;
pub mod db;
pub mod error;
pub mod events;
pub mod excerpt;
pub mod extensions;
pub mod extract;
pub mod filter;
pub mod fleet;
pub mod fsutil;
pub mod geo;
pub mod guard;
pub mod hooks;
pub mod http;
pub mod http_policy;
pub mod ids;
pub mod import_pb;
pub mod ip;
pub mod jobs;
#[cfg(feature = "js")]
pub mod js;
pub(crate) mod ledger;
pub mod logs;
pub mod mail;
pub mod matviews;
pub mod metrics;
pub mod migrations;
pub mod nest;
pub mod oauth2;
pub mod origin;
pub(crate) mod paging;
pub mod passwords;
pub mod picker;
pub mod policy;
pub mod projects;
pub mod queue;
pub mod realtime;
pub mod records;
pub mod roles;
pub mod s3;
pub mod scheduler;
pub mod secrets;
pub mod server;
pub mod service_status;
pub mod services;
pub mod settings;
pub mod setup;
pub mod sql_console;
pub mod status;
pub mod storage;
pub mod storage_info;
pub mod superusers;
pub mod templates;
pub mod templating;
pub mod tls;
pub mod topics;
pub mod ui;
pub mod validation;
pub mod warnings;

/// Hooks, routes and cron jobs added to slonbase (see the crate docs).
pub struct Extensions {
    pub hooks: hooks::Hooks,
    pub(crate) routes: axum::Router<Arc<app::App>>,
}

impl Default for Extensions {
    fn default() -> Self {
        Self {
            hooks: hooks::Hooks::default(),
            routes: axum::Router::new(),
        }
    }
}

impl Extensions {
    /// Adds a route. Handlers can take `State<Arc<App>>` (with [`app::App::core`] for the
    /// database, collections and settings) and [`auth::RequestAuth`] for the caller.
    pub fn route(&mut self, path: &str, route: axum::routing::MethodRouter<Arc<app::App>>) {
        self.routes = std::mem::take(&mut self.routes).route(path, route);
    }

    /// Merges a router.
    pub fn merge(&mut self, router: axum::Router<Arc<app::App>>) {
        self.routes = std::mem::take(&mut self.routes).merge(router);
    }
}
