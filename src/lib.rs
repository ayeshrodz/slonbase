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
//!
//! # The supported interface
//!
//! [`Extensions`] and the modules [`app`], [`auth`], [`cli`], [`core`], [`hooks`] and
//! [`realtime`] are the crate's supported interface: within a major version, a change that
//! breaks code using them waits for the next one. Every other module is internal, hidden from
//! this documentation, and can change in any release. See
//! [stability](https://github.com/ayeshrodz/slonbase/blob/main/docs/stability.md#the-rust-crate).

use std::sync::Arc;

// The supported interface of the crate is `Extensions` and the modules left visible below:
// the ones the Rust library guide uses (docs/rust.md). The other modules are internal: they
// are `pub` because the binary and the tests use them, and `#[doc(hidden)]` because nothing
// outside this crate may rely on them (docs/stability.md).
pub mod app;
#[doc(hidden)]
pub mod assets;
pub mod auth;
#[doc(hidden)]
pub mod automations;
#[doc(hidden)]
pub mod backup_crypt;
#[doc(hidden)]
pub mod backups;
pub mod cli;
#[doc(hidden)]
pub mod cluster;
#[doc(hidden)]
pub mod collections;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod connections;
pub mod core;
#[doc(hidden)]
pub mod count_cache;
#[doc(hidden)]
pub mod cron;
#[doc(hidden)]
pub mod cron_jobs;
#[doc(hidden)]
pub mod datetime;
#[doc(hidden)]
pub mod db;
mod detach;
#[doc(hidden)]
pub mod error;
#[doc(hidden)]
pub mod events;
#[doc(hidden)]
pub mod excerpt;
#[doc(hidden)]
pub mod extensions;
#[doc(hidden)]
pub mod extract;
#[doc(hidden)]
pub mod filter;
#[cfg(test)]
mod fixed_text;
#[doc(hidden)]
pub mod fleet;
#[doc(hidden)]
pub mod fsutil;
#[doc(hidden)]
pub mod geo;
#[doc(hidden)]
pub mod guard;
pub mod hooks;
#[doc(hidden)]
pub mod http;
#[doc(hidden)]
pub mod http_policy;
#[doc(hidden)]
pub mod ids;
#[doc(hidden)]
pub mod import_pb;
#[doc(hidden)]
pub mod ip;
#[doc(hidden)]
pub mod jobs;
#[cfg(feature = "js")]
#[doc(hidden)]
pub mod js;
pub(crate) mod ledger;
#[doc(hidden)]
pub mod logs;
#[doc(hidden)]
pub mod mail;
#[doc(hidden)]
pub mod matviews;
#[doc(hidden)]
pub mod metrics;
#[doc(hidden)]
pub mod migrations;
#[doc(hidden)]
pub mod nest;
#[doc(hidden)]
pub mod oauth2;
#[doc(hidden)]
pub mod origin;
pub(crate) mod paging;
#[doc(hidden)]
pub mod passwords;
#[doc(hidden)]
pub mod picker;
#[doc(hidden)]
pub mod policy;
#[doc(hidden)]
pub mod projects;
#[doc(hidden)]
pub mod queue;
pub mod realtime;
#[doc(hidden)]
pub mod records;
mod request_body;
#[doc(hidden)]
pub mod roles;
#[doc(hidden)]
pub mod s3;
#[doc(hidden)]
pub mod scheduler;
mod sealed;
#[doc(hidden)]
pub mod secrets;
#[doc(hidden)]
pub mod server;
#[doc(hidden)]
pub mod service_status;
#[doc(hidden)]
pub mod services;
#[doc(hidden)]
pub mod settings;
#[doc(hidden)]
pub mod setup;
#[doc(hidden)]
pub mod sql_console;
#[doc(hidden)]
pub mod status;
#[doc(hidden)]
pub mod storage;
#[doc(hidden)]
pub mod storage_info;
#[doc(hidden)]
pub mod superusers;
#[doc(hidden)]
pub mod templates;
#[doc(hidden)]
pub mod templating;
#[doc(hidden)]
pub mod tls;
#[doc(hidden)]
pub mod topics;
#[doc(hidden)]
pub mod ui;
#[doc(hidden)]
pub mod validation;
#[doc(hidden)]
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
