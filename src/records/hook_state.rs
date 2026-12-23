//! What the hooks of a write can't tell from the event they are given: the stored record an
//! update changes, whether a record being validated is new, and whether the write of a request
//! hook's `next` has been committed.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use serde_json::{Map, Value};

use crate::collections::model::Collection;

/// The write whose hooks run.
#[derive(Clone, Default)]
pub(crate) struct Writing {
    #[cfg_attr(not(feature = "js"), allow(dead_code))]
    create: bool,
    /// The collection's id and the record as stored before an update.
    original: Arc<OnceLock<(String, Map<String, Value>)>>,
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

/// Keeps the stored record of the running update (the first one told is kept).
pub(crate) fn set_original(c: &Collection, record: &Map<String, Value>) {
    let _ = WRITING.try_with(|w| w.original.set((c.id.clone(), record.clone())));
}

/// Whether the record being written is a new one.
#[cfg(feature = "js")]
pub(crate) fn is_create() -> bool {
    WRITING.try_with(|w| w.create).unwrap_or(false)
}

/// The stored values of `record`, when it is the one the running update changes.
#[cfg(feature = "js")]
pub(crate) fn original(c: &Collection, record: &Map<String, Value>) -> Option<Map<String, Value>> {
    WRITING
        .try_with(|w| {
            let (collection, stored) = w.original.get()?;
            (*collection == c.id && stored.get("id") == record.get("id")).then(|| stored.clone())
        })
        .ok()
        .flatten()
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
