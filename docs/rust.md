# Rust library

slonbase is also a Rust library. To add hooks, routes and cron jobs in Rust, make a binary
crate that depends on slonbase and runs its command line from your own `main`:

```toml
[dependencies]
slonbase = { git = "https://github.com/ayeshrodz/slonbase", tag = "v2.8.3" }
axum = "0.8"
serde_json = "1"
tokio = { version = "1", features = ["full"] }
tracing = "0.1"
```

```rust
use axum::routing::get;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let mut ext = slonbase::Extensions::default();
    // runs before the record is written; `next` writes it
    ext.hooks.on_record_create_request.add(&["posts"], |mut e, next| async move {
        e.record.insert("status".into(), "draft".into());
        next.run(e).await
    });
    // runs after the change is committed (API writes, batches and the record service)
    ext.hooks.on_record_after_create_success.add(&["posts"], |e, next| async move {
        tracing::info!(id = %e.record["id"], "new post");
        next.run(e).await
    });
    ext.hooks.cron("nightly", "0 3 * * *", |core| async move {
        let old = core.count_records("posts", "created < {:t}", &serde_json::Map::from_iter([
            ("t".into(), "2025-01-01".into()),
        ])).await?;
        tracing::info!(old, "old posts");
        Ok(())
    })
    .expect("a valid cron expression");
    ext.route("/api/hello", get(|| async { "Hello!" }));
    slonbase::cli::run(ext).await
}
```

Hooks: `on_record_{create,update,delete,view}_request`, `on_records_list_request` (around API
requests; a hook can change the record, return an error, or set `e.response` instead of calling
`next`) and `on_record_after_{create,update,delete}_success` (after commit, in the background).
`hooks.on_record_create`/`_update`/`_delete`, `on_record_validate`, `on_collection_*` and
`on_mailer_send` are the model, validation, collection and mail hooks described in [JavaScript hooks](extending.md#whats-available).
`hooks.on_request` is middleware around every request (`e.request`, `e.auth`; `next` routes it and
sets `e.response`). `hooks.on_ready` runs when the app is ready, after the pending
migrations. Cron jobs run on one instance per scheduled minute
and show up in the dashboard. Hooks, routes and cron jobs can read and write records with
`core.find_record_by_id`, `find_records_by_filter`, `find_first_record_by_filter`,
`count_records`, `save_record` and `delete_record` (no API rules; filters take `{:name}`
placeholders). Changes made with these reach realtime subscribers at once. SQL run on `core.pool`
directly reaches them too, through the tables' triggers, but within about 5 seconds unless you
call `slonbase::realtime::written(&core)` after committing (slonbase's connections don't send
a notification per write).

Only `Extensions` and the modules this page uses (`app`, `auth`, `cli`, `core`, `hooks` and
`realtime`) are the crate's supported interface; the other modules are internal and can change
in any release. See [stability](stability.md#the-rust-crate).
