//! Refreshing materialized view collections: on their schedule (through the job queue, so that
//! one instance does each) and on demand.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::json;

use crate::app::App;
use crate::auth::RequestAuth;
use crate::collections::model::Collection;
use crate::collections::schema::table_ref;
use crate::core::Core;
use crate::error::ApiError;

/// The queue's kind for a scheduled refresh.
pub const QUEUE_KIND: &str = "view.refresh";

/// Runs the view's query again. Reads go on meanwhile, and see the old rows until it's done.
async fn refresh(core: &Core, c: &Collection) -> anyhow::Result<()> {
    let mut client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let tx = client.transaction().await?;
    tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT).await?;
    tx.batch_execute(&format!(
        "REFRESH MATERIALIZED VIEW CONCURRENTLY {}",
        table_ref(&c.name)
    ))
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Why the query failed, when it is the data's doing.
fn refusal(err: &anyhow::Error) -> Option<String> {
    let db = err.downcast_ref::<tokio_postgres::Error>()?.as_db_error()?;
    let class = &db.code().code()[..2];
    (class == "22" || class == "23").then(|| db.message().to_string())
}

/// `POST /api/collections/{collection}/refresh` (superusers).
pub async fn handler(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    auth: RequestAuth,
) -> Result<StatusCode, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let c = crate::records::api::find_collection(&core.registry(), &collection)?;
    if !c.materialized {
        return Err(ApiError::bad_request(
            "Only materialized view collections are refreshed.",
        ));
    }
    refresh(&core, &c)
        .await
        .map_err(|err| match refusal(&err) {
            Some(message) => ApiError::bad_request(format!("The refresh failed: {message}.")),
            None => ApiError::internal(err),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// Queues the refreshes whose schedule fires this minute, once each.
pub async fn run_scheduled(core: &Arc<Core>) {
    let settings = core.settings();
    if settings.schedule.pause_jobs {
        return;
    }
    let now = chrono::Utc::now();
    let minute = now.format("%Y-%m-%dT%H:%M").to_string();
    let due: Vec<String> = core
        .registry()
        .all()
        .iter()
        .filter(|c| c.materialized)
        .filter(|c| {
            crate::cron::Schedule::parse(&c.refresh_cron)
                .is_some_and(|s| s.matches(&now, settings.timezone()))
        })
        .map(|c| c.id.clone())
        .collect();
    for id in due {
        let queued = crate::queue::enqueue(
            core,
            crate::queue::NewJob {
                kind: QUEUE_KIND,
                reference: &id,
                payload: json!({}),
                dedupe: Some(&format!("view:{id}:{minute}")),
                max_attempts: 1,
            },
        )
        .await;
        if let Err(err) = queued {
            tracing::warn!(collection = %id, error = %format!("{err:#}"), "failed to schedule a view's refresh");
        }
    }
}

pub(crate) fn register_jobs(handlers: &mut crate::queue::Handlers) {
    handlers.register(QUEUE_KIND, |core, job| async move {
        // (gone or no longer materialized since it was queued: nothing to do)
        let Some(c) = core.registry().by_id(&job.reference).cloned() else {
            return Ok(());
        };
        if !c.materialized {
            return Ok(());
        }
        refresh(&core, &c).await.map_err(|err| {
            tracing::error!(collection = %c.name, error = %format!("{err:#}"), "a view's refresh failed");
            crate::services::Failure::transient(format!("{err:#}"))
        })
    });
}
