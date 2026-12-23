//! What the hooks of a request asked to hide or to show (`hide`, `unhide`,
//! `ignoreEmailVisibility`), applied where its records are made ready to send
//! ([`crate::records::api::enrich`]), and the values the server has of its records that a
//! caller's view of them leaves out, for hooks that read them.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};

use crate::collections::model::{Collection, FIELD_EMAIL};

/// The fields of a record that hooks hid and unhid; the later call wins.
#[derive(Debug, Default, Clone)]
pub(crate) struct Marks {
    pub hide: HashSet<String>,
    pub unhide: HashSet<String>,
}

impl Marks {
    pub(crate) fn add(&mut self, hide: Vec<String>, unhide: Vec<String>) {
        for name in hide {
            self.unhide.remove(&name);
            self.hide.insert(name);
        }
        for name in unhide {
            self.hide.remove(&name);
            self.unhide.insert(name);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.hide.is_empty() && self.unhide.is_empty()
    }
}

/// By collection id and record id (`""`: a record not yet written, so any of the
/// collection, for which only `hide` is kept).
type Key = (String, String);

#[derive(Default)]
pub(crate) struct Seen {
    marks: HashMap<Key, Marks>,
    stored: HashMap<Key, Map<String, Value>>,
}

/// What a request has seen, shared with the tasks and threads that do its work.
#[derive(Clone, Default)]
pub(crate) struct Shared {
    seen: Arc<Mutex<Seen>>,
    /// What hooks kept for the rest of the request (`e.set`): apart from the rest, as each
    /// request of a batch has its own.
    values: Arc<Mutex<Map<String, Value>>>,
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

tokio::task_local! {
    static SEEN: Shared;
}

thread_local! {
    /// The running handler's request, on a JavaScript thread.
    static THREAD: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

/// Runs a request's work with a place for its marks and values.
pub(crate) async fn scope<F: Future>(work: F) -> F::Output {
    within(None, work).await
}

/// Runs work of the request `seen` belongs to (`None`: a new one).
pub(crate) fn within<F: Future>(seen: Option<Shared>, work: F) -> impl Future<Output = F::Output> {
    SEEN.scope(seen.unwrap_or_default(), work)
}

/// The running request's, to take to another task or thread.
pub(crate) fn current() -> Option<Shared> {
    SEEN.try_with(Clone::clone).ok()
}

pub(crate) fn set_thread(seen: Option<Shared>) {
    THREAD.with(|thread| *thread.borrow_mut() = seen);
}

/// Keeps a value for the rest of the request of the running handler of a JavaScript thread
/// (nothing where it serves no request).
#[cfg(feature = "js")]
pub(crate) fn set_value_on_thread(key: String, value: Value) {
    THREAD.with(|thread| {
        if let Some(seen) = thread.borrow().as_ref() {
            lock(&seen.values).insert(key, value);
        }
    });
}

/// What [`set_value_on_thread`] kept.
#[cfg(feature = "js")]
pub(crate) fn value_on_thread(key: &str) -> Option<Value> {
    THREAD.with(|thread| lock(&thread.borrow().as_ref()?.values).get(key).cloned())
}

/// Runs one request of a batch with values of its own: it starts from those the request
/// has, and what it sets stays its own, also when it is given up midway (a batch that timed
/// out, with a handler still running).
pub(crate) async fn with_own_values<F: Future>(work: F) -> F::Output {
    match current() {
        Some(mut own) => {
            let values = lock(&own.values).clone();
            own.values = Arc::new(Mutex::new(values));
            SEEN.scope(own, work).await
        }
        None => work.await,
    }
}

/// Keeps what hooks hid and unhid of a record of the running request.
pub(crate) fn add(collection: &str, record: &str, mut marks: Marks) {
    if record.is_empty() {
        marks.unhide.clear();
    }
    if marks.is_empty() {
        return;
    }
    let _ = SEEN.try_with(|seen| {
        lock(&seen.seen)
            .marks
            .entry((collection.to_string(), record.to_string()))
            .or_default()
            .add(
                marks.hide.into_iter().collect(),
                marks.unhide.into_iter().collect(),
            );
    });
}

/// Whether there are marks on any record of a collection.
pub(crate) fn any(collection: &str) -> bool {
    SEEN.try_with(|seen| lock(&seen.seen).marks.keys().any(|(c, _)| c == collection))
        .unwrap_or(false)
}

/// The marks of a record.
pub(crate) fn of(collection: &str, record: &str) -> Marks {
    SEEN.try_with(|seen| {
        let seen = lock(&seen.seen);
        let key = |id: &str| (collection.to_string(), id.to_string());
        let mut marks = seen.marks.get(&key("")).cloned().unwrap_or_default();
        if let Some(own) = seen.marks.get(&key(record)).filter(|_| !record.is_empty()) {
            marks.add(
                own.hide.iter().cloned().collect(),
                own.unhide.iter().cloned().collect(),
            );
        }
        marks
    })
    .unwrap_or_default()
}

/// Keeps the values of a record that a caller's view of it may leave out (hidden fields and
/// an auth record's email, secrets never), as the server has them now.
pub(crate) fn remember(c: &Collection, values: &Map<String, Value>) {
    let _ = SEEN.try_with(|seen| {
        let Some(id) = values.get("id").and_then(Value::as_str) else {
            return;
        };
        let withheld: Map<String, Value> = c
            .fields
            .iter()
            .filter(|f| !f.is_secret() && (f.hidden || (c.is_auth() && f.name == FIELD_EMAIL)))
            .filter_map(|f| Some((f.name.clone(), values.get(&f.name)?.clone())))
            .collect();
        if !withheld.is_empty() {
            lock(&seen.seen)
                .stored
                .insert((c.id.clone(), id.to_string()), withheld);
        }
    });
}

/// What [`remember`] kept of a record.
pub(crate) fn stored(collection: &str, record: &str) -> Option<Map<String, Value>> {
    let key = (collection.to_string(), record.to_string());
    SEEN.try_with(|seen| lock(&seen.seen).stored.get(&key).cloned())
        .ok()
        .flatten()
}

/// [`stored`], for the running handler of a JavaScript thread.
#[cfg(feature = "js")]
pub(crate) fn stored_on_thread(collection: &str, record: &str) -> Option<Map<String, Value>> {
    let key = (collection.to_string(), record.to_string());
    THREAD.with(|thread| {
        lock(&thread.borrow().as_ref()?.seen)
            .stored
            .get(&key)
            .cloned()
    })
}
