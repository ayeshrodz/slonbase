//! What the hooks of a write can't tell from the event they are given: the stored record an
//! update or a delete changes, whether a record being validated is new, and whether the write of a request
//! hook's `next` has been committed.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use crate::collections::model::Collection;
use crate::realtime::Action;

/// A collection's id and one of its records as stored.
type Stored = (String, Map<String, Value>);

/// The write whose hooks run.
#[derive(Clone, Default)]
pub(crate) struct Writing {
    #[cfg_attr(not(feature = "js"), allow(dead_code))]
    create: bool,
    /// The collection's id and the record as stored before an update or a delete.
    original: Arc<Mutex<Option<Stored>>>,
}

tokio::task_local! {
    static WRITING: Writing;
    static COMMITTED: Arc<AtomicBool>;
}

/// Runs a create and its hooks.
pub(crate) fn creating<F: Future>(write: F) -> impl Future<Output = F::Output> {
    WRITING.scope(
        Writing {
            create: true,
            ..Writing::default()
        },
        write,
    )
}

/// Runs an update and its hooks; [`set_original`] says what is stored.
pub(crate) fn updating<F: Future>(write: F) -> impl Future<Output = F::Output> {
    WRITING.scope(Writing::default(), write)
}

/// Keeps the stored record of the running update (the last one told is the one read under
/// the row's lock).
pub(crate) fn set_original(c: &Collection, record: &Map<String, Value>) {
    let _ = WRITING.try_with(|w| {
        *w.original.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((c.id.clone(), record.clone()));
    });
}

/// Runs the hooks that follow a write, committed or failed, with what was stored before it
/// (`None` where that isn't known, or the write is a create).
pub(crate) async fn after<F: Future>(
    c: &Collection,
    action: Action,
    original: Option<Map<String, Value>>,
    hooks: F,
) -> F::Output {
    if action == Action::Create {
        return creating(hooks).await;
    }
    updating(async {
        if let Some(original) = &original {
            set_original(c, original);
        }
        hooks.await
    })
    .await
}

/// Whether the record being written is a new one.
#[cfg(feature = "js")]
pub(crate) fn is_create() -> bool {
    WRITING.try_with(|w| w.create).unwrap_or(false)
}

/// The stored values of the record `id` of `c`, when it is the one the running update or
/// delete changes.
pub(crate) fn stored(c: &Collection, id: &str) -> Option<Map<String, Value>> {
    WRITING
        .try_with(|w| {
            let original = w.original.lock().unwrap_or_else(|e| e.into_inner());
            let (collection, stored) = original.as_ref()?;
            let same = stored.get("id").and_then(Value::as_str) == Some(id);
            (*collection == c.id && same).then(|| stored.clone())
        })
        .ok()
        .flatten()
}

/// [`stored`], for `record`.
#[cfg(feature = "js")]
pub(crate) fn original(c: &Collection, record: &Map<String, Value>) -> Option<Map<String, Value>> {
    stored(c, record.get("id")?.as_str()?)
}

/// Runs `next` of a request hook and tells whether a write was committed in it.
#[cfg(feature = "js")]
pub(crate) async fn watching<F: Future>(next: F) -> (F::Output, bool) {
    let flag = Arc::new(AtomicBool::new(false));
    let output = COMMITTED.scope(flag.clone(), next).await;
    let written = flag.load(Ordering::SeqCst);
    if written {
        committed();
    }
    (output, written)
}

/// A record request's write is committed (not one of a batch, whose transaction is still open).
pub(crate) fn committed() {
    let _ = COMMITTED.try_with(|flag| flag.store(true, Ordering::SeqCst));
}
