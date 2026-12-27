//! JavaScript hooks: `*.pb.js` files in the hooks directory, with PocketBase's JSVM API
//! (`routerAdd`, `onRecordCreateRequest`, `cronAdd`, `$app`, `$http`, ...; see
//! `prelude.js`), run by QuickJS.
//!
//! A pool of threads each owns a runtime that loaded every hook file, so any of them can
//! run any handler. A handler runs on one thread from start to end; when it calls
//! `e.next()`, the thread sends the event back to the async side, which runs the rest of
//! the hook chain (and the action) and resumes the thread with the result. Native calls
//! (`$app.findRecordById`, `$http.send`, ...) block their thread on the async runtime.

pub mod migrate;
mod native;
pub(crate) use migrate::{LentState, lend};
pub mod types;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak, mpsc};

use axum::extract::{FromRequestParts, RawPathParams, Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use rquickjs::{CatchResultExt, Context, Function, Runtime};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::Extensions;
use crate::app::App;
use crate::auth::RequestAuth;
use crate::collections::api::to_json as collection_json;
use crate::collections::model::Collection;
use crate::config::{HooksConfig, Loaded};
use crate::core::Core;
use crate::error::{ApiError, ErrorInfo};
use crate::filter::RequestInfo;
use crate::hooks::{
    AuthRequestEvent, BoxFuture, CollectionErrorEvent, CollectionEvent, DataEvent, HookResult,
    MailerEvent, Next, RecordEnrichEvent, RecordErrorEvent, RecordEvent, RecordRequestEvent,
    RecordsListEvent, RequestEvent,
};
use crate::records::files::Upload;
use crate::records::marks::{self, Marks};

const PRELUDE: &str = concat!(include_str!("template.js"), include_str!("prelude.js"));
/// Largest body a JavaScript route reads.
const MAX_ROUTE_BODY: usize = 32 << 20;

/// What the runtimes need outside JavaScript.
pub(crate) struct Shared {
    handle: tokio::runtime::Handle,
    core: RwLock<Weak<Core>>,
    dir: PathBuf,
    /// `hooks.guard_http` and `hooks.allow_hosts`: what network calls from hooks may reach.
    http_guard: native::HttpGuard,
    /// `hooks.db_wait_seconds`: the longest a database call from a hook may take.
    db_wait: Option<std::time::Duration>,
    /// How long `$app.runInTransaction` waits for one of the few transaction slots: the hook
    /// timeout, or 30 seconds where hooks have none.
    tx_wait: std::time::Duration,
    /// `hooks.files_dir`, as a real path: where hooks may read files.
    files_dir: Option<PathBuf>,
    /// The modules `require()` has loaded, kept while the files are watched: a change restarts
    /// the hooks, and one that doesn't load leaves them running as they were, so a runtime
    /// started later must not read it from the disk.
    modules: Option<Mutex<HashMap<PathBuf, String>>>,
    /// `$app.store()`: what hooks keep in memory, for as long as they are loaded.
    store: Mutex<Map<String, Value>>,
}

impl Shared {
    fn core(&self) -> Result<Arc<Core>, ApiError> {
        self.core
            .read()
            .expect("core lock")
            .upgrade()
            .ok_or_else(|| ApiError::unavailable("slonbase isn't ready yet."))
    }
}

enum FromJs {
    Next(String),
    Done(String),
}

struct Job {
    index: usize,
    event: String,
    /// Files the handler can use (`e.findUploadedFiles()`), by token.
    uploads: Vec<(String, Upload)>,
    /// How long the handler may run (see [`Limits`]).
    limit: Option<std::time::Duration>,
    /// The chain of automations the handler runs for (see [`crate::origin`]).
    chain: Option<String>,
    /// Who the request the handler serves signed in as.
    actor: Option<String>,
    /// The collection change the handler runs inside (see [`crate::collections::lock`]).
    schema: Option<u64>,
    /// The transaction the handler's database calls run in (a model hook of a record saved in a
    /// transaction).
    tx: Option<migrate::TxContext>,
    /// How many handlers are waiting on this one's chain (see [`crate::nest`]).
    depth: usize,
    out: tokio::sync::mpsc::UnboundedSender<FromJs>,
    resume: mpsc::Receiver<String>,
    /// The request's marks and values (see [`marks`]).
    seen: Option<marks::Shared>,
}

/// What stops a handler that runs too long. QuickJS asks its interrupt handler every so many
/// operations; ours answers "stop" once the running job's deadline has passed. The limit is on
/// the time JavaScript itself runs: what a handler waits for in `e.next()` (the rest of the
/// request) and in native calls (a query, an HTTP request, `sleep`) is not its own, and has
/// limits of its own, so the deadline moves by it.
struct Limits {
    started: std::time::Instant,
    /// The deadline in milliseconds since `started`; 0 when the job has none.
    deadline: std::sync::atomic::AtomicU64,
    /// The running job was stopped at its deadline.
    stopped: std::sync::atomic::AtomicBool,
}

impl Limits {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            deadline: Default::default(),
            stopped: Default::default(),
        }
    }

    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn start(&self, limit: Option<std::time::Duration>) {
        use std::sync::atomic::Ordering;
        self.stopped.store(false, Ordering::SeqCst);
        let deadline = limit.map_or(0, |l| (self.now() + l.as_millis() as u64).max(1));
        self.deadline.store(deadline, Ordering::SeqCst);
    }

    /// Whether the running job is past its deadline (asked by the runtime while it runs).
    fn over(&self) -> bool {
        use std::sync::atomic::Ordering;
        let deadline = self.deadline.load(Ordering::Relaxed);
        if deadline == 0 || self.now() < deadline {
            return false;
        }
        self.stopped.store(true, Ordering::SeqCst);
        true
    }

    /// Moves the deadline by the `waited` milliseconds that were not the handler's.
    fn pause(&self, waited: u64) {
        use std::sync::atomic::Ordering;
        let deadline = self.deadline.load(Ordering::SeqCst);
        if deadline != 0 {
            self.deadline.store(deadline + waited, Ordering::SeqCst);
        }
    }
}

type NextFn = Box<dyn FnOnce(Value) -> BoxFuture<Result<Value, ApiError>> + Send>;

#[derive(Clone)]
struct Pool {
    jobs: Arc<Sender>,
    workers: Arc<Workers>,
}

/// The jobs waiting for a runtime. Runtimes wait on a condition variable, which lets go of the
/// lock while they sleep: a runtime waiting with no time limit doesn't keep the others, which
/// stop after a while without work, from ever getting to wait.
struct Queue<T> {
    state: Mutex<QueueState<T>>,
    ready: std::sync::Condvar,
}

struct QueueState<T> {
    jobs: std::collections::VecDeque<T>,
    /// The pool is gone (then nothing more comes).
    closed: bool,
    /// Jobs taken and not yet finished (counted here, under the lock that decides who may take
    /// one, so that two runtimes can't both take the last slot).
    busy: usize,
}

impl<T> Queue<T> {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                jobs: std::collections::VecDeque::new(),
                closed: false,
                busy: 0,
            }),
            ready: std::sync::Condvar::new(),
        }
    }

    /// Adds a job; gives it back when the pool is gone.
    fn push(&self, job: T) -> Result<(), T> {
        let mut state = self.state.lock().expect("jobs lock");
        if state.closed {
            return Err(job);
        }
        state.jobs.push_back(job);
        drop(state);
        self.ready.notify_one();
        Ok(())
    }

    /// The next job, waiting for one for at most `timeout` (`None`: as long as it takes).
    /// `None` when the time is up, or the pool is gone and no job is left.
    #[cfg(test)]
    fn pop(&self, timeout: Option<std::time::Duration>) -> Option<T> {
        self.pop_if(timeout, |_, _| true)
    }

    /// The first job `admit` accepts (it is given the job and how many are busy), waiting for
    /// one for at most `timeout`. The job counts as busy until [`Queue::finished`].
    fn pop_if(
        &self,
        timeout: Option<std::time::Duration>,
        admit: impl Fn(&T, usize) -> bool,
    ) -> Option<T> {
        let deadline = timeout.map(|t| std::time::Instant::now() + t);
        let mut state = self.state.lock().expect("jobs lock");
        loop {
            let busy = state.busy;
            if let Some(i) = state.jobs.iter().position(|job| admit(job, busy)) {
                state.busy += 1;
                return state.jobs.remove(i);
            }
            if state.closed && state.jobs.is_empty() {
                return None;
            }
            state = match deadline {
                None => self.ready.wait(state).expect("jobs lock"),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return None;
                    }
                    self.ready.wait_timeout(state, left).expect("jobs lock").0
                }
            };
        }
    }

    /// A job taken with [`Queue::pop_if`] is done: its slot is free, which may let a waiting
    /// job start.
    fn finished(&self) {
        let mut state = self.state.lock().expect("jobs lock");
        state.busy = state.busy.saturating_sub(1);
        drop(state);
        self.ready.notify_all();
    }

    fn busy(&self) -> usize {
        self.state.lock().expect("jobs lock").busy
    }

    fn close(&self) {
        self.state.lock().expect("jobs lock").closed = true;
        self.ready.notify_all();
    }
}

/// What sends jobs: when the last copy of the pool goes, the runtimes are told to stop.
struct Sender(Arc<Queue<Job>>);

impl Drop for Sender {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// A taken job's slot in the pool's busy count, given back when this is dropped (on a panic too).
struct BusySlot(Option<Arc<Queue<Job>>>);

impl Drop for BusySlot {
    fn drop(&mut self) {
        if let Some(jobs) = self.0.take() {
            jobs.finished();
            crate::nest::set_thread(0);
        }
    }
}

/// How long a function run as an automation's step may take.
const STEP_LIMIT: std::time::Duration = std::time::Duration::from_secs(300);

/// Most runtimes, the extra ones included.
const MAX_RUNTIMES: usize = 256;
/// How long an extra runtime waits for work before it stops.
const EXTRA_IDLE: std::time::Duration = std::time::Duration::from_secs(30);

/// How deep the engine lets JavaScript go (recursion, parsing deeply nested data) before it
/// throws a `RangeError`.
const STACK_LIMIT: usize = 4 << 20;
/// The stack of a thread that runs JavaScript: well above [`STACK_LIMIT`], as the engine
/// measures only its own frames and native code runs on top of them.
const THREAD_STACK: usize = 2 * STACK_LIMIT;

/// What `record.original()` gives in the hooks of a write: the record as stored before it,
/// `false` for one being created, or nothing where that isn't known.
fn original_json(collection: &Collection, record: &Map<String, Value>) -> Value {
    if crate::records::hook_state::is_create() {
        return Value::Bool(false);
    }
    crate::records::hook_state::original(collection, record)
        .map_or(Value::Null, |stored| record_json(collection, stored))
}

/// The runtime threads. Handlers nest (a `routerUse` handler waits in `e.next()` while the
/// route's handler runs, which may save a record that runs a model hook...), so when every
/// runtime is busy or spoken for, an extra one starts for the job instead of it waiting on
/// a runtime that waits on it.
struct Workers {
    shared: Arc<Shared>,
    files: Arc<Vec<(String, String)>>,
    jobs: Arc<Queue<Job>>,
    /// Runtimes waiting for a job.
    idle: std::sync::atomic::AtomicUsize,
    /// Jobs sent and not yet picked up.
    queued: std::sync::atomic::AtomicUsize,
    /// Running runtimes.
    total: std::sync::atomic::AtomicUsize,
    /// How long a handler may run, unless its job says otherwise.
    timeout: Option<std::time::Duration>,
    /// The most memory a runtime may use, in bytes (0: no limit).
    memory_limit: usize,
}

impl Workers {
    fn spawn(
        self: &Arc<Self>,
        name: String,
        report: Option<tokio::sync::oneshot::Sender<Result<String, String>>>,
        idle_timeout: Option<std::time::Duration>,
    ) -> std::io::Result<()> {
        self.total.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.spawn_counted(name, report, idle_timeout)
    }

    /// [`Workers::spawn`] for a runtime already counted in `total`.
    fn spawn_counted(
        self: &Arc<Self>,
        name: String,
        report: Option<tokio::sync::oneshot::Sender<Result<String, String>>>,
        idle_timeout: Option<std::time::Duration>,
    ) -> std::io::Result<()> {
        use std::sync::atomic::Ordering;
        let workers = self.clone();
        let spawned = std::thread::Builder::new()
            .name(name)
            .stack_size(THREAD_STACK)
            .spawn(move || worker(workers, report, idle_timeout));
        if spawned.is_err() {
            self.total.fetch_sub(1, Ordering::SeqCst);
        }
        spawned.map(|_| ())
    }

    /// Starts an extra runtime when no idle one is left for the queued jobs.
    fn grow_if_needed(self: &Arc<Self>, depth: usize) {
        use std::sync::atomic::Ordering;
        if self.idle.load(Ordering::SeqCst) >= self.queued.load(Ordering::SeqCst)
            // (a job that may not start yet gets no runtime of its own: see [`crate::nest`])
            || self.jobs.busy() >= crate::nest::limit(depth, MAX_RUNTIMES)
        {
            return;
        }
        // (the cap is claimed in one step: callers that race may not all pass it)
        // (a compare-and-swap loop, which every Rust version has: `fetch_update` is renamed in
        // the newest)
        let mut n = self.total.load(Ordering::SeqCst);
        loop {
            if n >= MAX_RUNTIMES {
                return;
            }
            match self
                .total
                .compare_exchange_weak(n, n + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => break,
                Err(current) => n = current,
            }
        }
        if let Err(err) =
            self.spawn_counted(format!("slonbase-js-extra-{n}"), None, Some(EXTRA_IDLE))
        {
            tracing::warn!(error = %err, "failed to start an extra JavaScript runtime");
        }
    }
}

/// `{"ok": value}` or `{"err": {status, message, data}}`, as the prelude expects.
fn envelope(result: Result<Value, ApiError>) -> String {
    match result {
        Ok(value) => json!({ "ok": value }).to_string(),
        Err(err) => json!({ "err": {
            "status": err.status.as_u16(),
            "message": err.message,
            "data": err.data,
        } })
        .to_string(),
    }
}

/// The deepest a field's value may be nested: what the database's values are read with.
const VALUE_DEPTH: usize = 127;

/// JSON a handler gave. It may be nested deeper than serde_json reads by default: a record
/// as deep as a request body may send, within the objects that carry it here.
fn from_hook(raw: &str) -> Result<Value, ApiError> {
    let too_deep = || ApiError::bad_request("A value is nested too deeply.");
    // (the answer, an event and its list of records)
    if nesting(raw) > VALUE_DEPTH + 4 {
        return Err(too_deep());
    }
    let mut json = serde_json::Deserializer::from_str(raw);
    json.disable_recursion_limit();
    let value = Value::deserialize(&mut json)
        .and_then(|value| json.end().map(|()| value))
        .map_err(|e| ApiError::internal(anyhow::anyhow!("invalid hook result: {e}")))?;
    for event in [&value, &value["ok"]] {
        let records = event["records"].as_array().into_iter().flatten();
        let records = records.chain([&event["record"]]);
        for field in records.filter_map(Value::as_object).flat_map(Map::values) {
            if nesting(&field.to_string()) > VALUE_DEPTH {
                return Err(too_deep());
            }
        }
    }
    Ok(value)
}

/// How deeply the arrays and objects of a JSON text are nested.
fn nesting(json: &str) -> usize {
    let (mut depth, mut deepest, mut string, mut escaped) = (0usize, 0, false, false);
    for byte in json.bytes() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' => escaped = string,
            b'"' => string = !string,
            _ if string => {}
            b'[' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

fn from_envelope(raw: &str) -> Result<Value, ApiError> {
    let mut value = from_hook(raw)?;
    if let Some(ok) = value.get_mut("ok") {
        return Ok(ok.take());
    }
    let err = value.get("err").cloned().unwrap_or_default();
    let status = err["status"]
        .as_u64()
        .and_then(|s| StatusCode::from_u16(s as u16).ok())
        .filter(|s| s.is_client_error() || s.is_server_error())
        .unwrap_or(StatusCode::BAD_REQUEST);
    let message = err["message"].as_str().unwrap_or_default();
    let mut error = ApiError::new(status, message);
    // (a busy server's refusal, passed through a handler, still says when to try again)
    let busy = ApiError::from(crate::passwords::Busy);
    if status == busy.status && message == busy.message {
        error = busy;
    }
    if let Value::Object(data) = &err["data"] {
        error.data = data.clone();
    }
    if let Some(details) = err["details"].as_str() {
        tracing::error!(error = %details, "a JavaScript hook failed");
        error.details = Some(Box::new(details.to_string()));
    }
    Err(error)
}

impl Pool {
    /// Runs handler `index` with the event; `next` runs when the handler calls `e.next()`.
    async fn run(
        &self,
        index: usize,
        event: Value,
        next: Option<NextFn>,
    ) -> Result<Value, ApiError> {
        self.run_with(index, event, next, Vec::new()).await
    }

    /// [`Pool::run`] with a time limit of its own (a cron job, a step) instead of the
    /// handlers'.
    async fn run_limited(
        &self,
        index: usize,
        event: Value,
        limit: std::time::Duration,
    ) -> Result<Value, ApiError> {
        self.send(index, event, None, Vec::new(), Some(limit)).await
    }

    /// [`Pool::run`] with uploaded files for the handler.
    async fn run_with(
        &self,
        index: usize,
        event: Value,
        next: Option<NextFn>,
        uploads: Vec<(String, Upload)>,
    ) -> Result<Value, ApiError> {
        let limit = self.workers.timeout;
        self.send(index, event, next, uploads, limit).await
    }

    async fn send(
        &self,
        index: usize,
        event: Value,
        next: Option<NextFn>,
        uploads: Vec<(String, Upload)>,
        limit: Option<std::time::Duration>,
    ) -> Result<Value, ApiError> {
        let depth = crate::nest::current();
        if depth >= crate::nest::MAX_DEPTH {
            return Err(ApiError::bad_request(format!(
                "JavaScript handlers are nested too deeply (more than {} levels of handlers waiting on handlers).",
                crate::nest::MAX_DEPTH
            )));
        }
        let (out, mut from_js) = tokio::sync::mpsc::unbounded_channel();
        let (resume_tx, resume) = mpsc::channel();
        self.workers
            .queued
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.jobs
            .0
            .push(Job {
                index,
                event: event.to_string(),
                uploads,
                limit,
                chain: crate::origin::current(),
                actor: crate::origin::actor(),
                schema: crate::collections::lock::current(),
                tx: migrate::in_call(),
                seen: marks::current(),
                depth,
                out,
                resume,
            })
            .map_err(|_| ApiError::internal(anyhow::anyhow!("the JavaScript runtimes stopped")))?;
        self.workers.grow_if_needed(depth);
        let mut next = next;
        loop {
            match from_js.recv().await {
                Some(FromJs::Next(state)) => {
                    let result = match (from_hook(&state), next.take()) {
                        (Err(err), _) => Err(err),
                        (Ok(state), Some(next)) => crate::nest::scope(depth + 1, next(state)).await,
                        (Ok(_), None) => Err(ApiError::internal(anyhow::anyhow!(
                            "e.next() was called more than once"
                        ))),
                    };
                    let _ = resume_tx.send(envelope(result));
                }
                Some(FromJs::Done(result)) => return from_envelope(&result),
                None => {
                    return Err(ApiError::internal(anyhow::anyhow!(
                        "a JavaScript runtime stopped"
                    )));
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct Registration {
    kind: String,
    #[serde(default)]
    index: usize,
    #[serde(default)]
    collections: Vec<String>,
    #[serde(default)]
    method: String,
    #[serde(default)]
    path: String,
    /// Routes: the hook file that added it.
    #[serde(default)]
    file: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    expression: String,
    /// Mail hooks: the kind of email (`verification`, ...), or empty for all.
    #[serde(default)]
    mail: String,
    /// A settings page (`settingsAdd`).
    #[serde(default)]
    form: Option<crate::hooks::SettingsForm>,
}

/// The running job's channels, used by `e.next()`.
type JobSlot = Rc<
    RefCell<
        Option<(
            tokio::sync::mpsc::UnboundedSender<FromJs>,
            mpsc::Receiver<String>,
        )>,
    >,
>;

/// Creates a runtime with the prelude and the hook files, returning the registrations.
fn start_runtime(
    shared: &Arc<Shared>,
    files: &[(String, String)],
    slot: &JobSlot,
    limits: &Arc<Limits>,
    memory_limit: usize,
) -> Result<(Runtime, Context, String), String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_max_stack_size(STACK_LIMIT);
    if memory_limit > 0 {
        rt.set_memory_limit(memory_limit);
    }
    let asked = limits.clone();
    rt.set_interrupt_handler(Some(Box::new(move || asked.over())));
    let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
    let registrations = ctx.with(|ctx| -> Result<String, String> {
        let globals = ctx.globals();
        let js = |e: rquickjs::Error| e.to_string();
        let call_shared = shared.clone();
        let call_limits = limits.clone();
        globals
            .set(
                "__native_call",
                Function::new(ctx.clone(), move |name: String, args: String| {
                    // (what a handler waits for outside JavaScript, a query, a request, a
                    // sleep, is bounded by that thing's own limits, not by the handler's)
                    let waiting = call_limits.now();
                    let result = native::call(&call_shared, &name, &args);
                    call_limits.pause(call_limits.now() - waiting);
                    result
                })
                .map_err(js)?,
            )
            .map_err(js)?;
        let next_slot = slot.clone();
        let next_limits = limits.clone();
        globals
            .set(
                "__native_next",
                Function::new(ctx.clone(), move |state: String| -> String {
                    let slot = next_slot.borrow();
                    let Some((out, resume)) = slot.as_ref() else {
                        return envelope(Err(ApiError::bad_request(
                            "e.next() isn't available here.",
                        )));
                    };
                    if out.send(FromJs::Next(state)).is_err() {
                        return envelope(Err(ApiError::bad_request("The request was cancelled.")));
                    }
                    let waiting = next_limits.now();
                    let result = resume.recv().unwrap_or_else(|_| {
                        envelope(Err(ApiError::bad_request("The request was cancelled.")))
                    });
                    next_limits.pause(next_limits.now() - waiting);
                    result
                })
                .map_err(js)?,
            )
            .map_err(js)?;
        globals
            .set(
                "__native_log",
                Function::new(ctx.clone(), |level: String, message: String| {
                    match level.as_str() {
                        "error" => tracing::error!(target: "slonbase::js", "{message}"),
                        "warn" => tracing::warn!(target: "slonbase::js", "{message}"),
                        "debug" => tracing::debug!(target: "slonbase::js", "{message}"),
                        _ => tracing::info!(target: "slonbase::js", "{message}"),
                    }
                })
                .map_err(js)?,
            )
            .map_err(js)?;
        globals
            .set("__hooks", shared.dir.to_string_lossy().to_string())
            .map_err(js)?;
        ctx.eval::<(), _>(PRELUDE)
            .catch(&ctx)
            .map_err(|e| format!("prelude: {e}"))?;
        for (name, source) in files {
            let mut options = rquickjs::context::EvalOptions::default();
            options.global = true;
            options.strict = false;
            options.filename = Some(name.clone());
            ctx.globals()
                .set("__file", name.as_str())
                .map_err(|e| e.to_string())?;
            ctx.eval_with_options::<(), _>(source.as_str(), options)
                .catch(&ctx)
                .map_err(|e| format!("{name}: {e}"))?;
        }
        ctx.eval::<String, _>("__registrations()")
            .catch(&ctx)
            .map_err(|e| e.to_string())
    })?;
    Ok((rt, ctx, registrations))
}

fn worker(
    workers: Arc<Workers>,
    report: Option<tokio::sync::oneshot::Sender<Result<String, String>>>,
    idle_timeout: Option<std::time::Duration>,
) {
    use std::sync::atomic::Ordering;
    struct Running<'a>(&'a Workers);
    impl Drop for Running<'_> {
        fn drop(&mut self) {
            self.0.total.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let _running = Running(&workers);
    let (shared, files) = (&workers.shared, &workers.files);
    let slot: JobSlot = Rc::new(RefCell::new(None));
    let limits = Arc::new(Limits::new());
    let (rt, ctx) = match start_runtime(shared, files, &slot, &limits, workers.memory_limit) {
        Ok((rt, ctx, registrations)) => {
            if let Some(report) = report {
                let _ = report.send(Ok(registrations));
            }
            (rt, ctx)
        }
        Err(err) => {
            match report {
                Some(report) => {
                    let _ = report.send(Err(err));
                }
                None => tracing::error!(error = %err, "failed to start a JavaScript runtime"),
            }
            return;
        }
    };
    loop {
        workers.idle.fetch_add(1, Ordering::SeqCst);
        let received = workers.jobs.pop_if(idle_timeout, |job, busy| {
            busy < crate::nest::limit(job.depth, MAX_RUNTIMES)
        });
        workers.idle.fetch_sub(1, Ordering::SeqCst);
        let Some(job) = received else {
            return; // the pool is gone, or an extra runtime had nothing to do
        };
        workers.queued.fetch_sub(1, Ordering::SeqCst);
        // (the slot is given back even if the run panics: a count that stayed raised would
        // shut handlers of every depth out of the pool for good)
        let busy = BusySlot(Some(workers.jobs.clone()));
        *slot.borrow_mut() = Some((job.out.clone(), job.resume));
        native::set_uploads(job.uploads);
        limits.start(job.limit);
        crate::origin::set_thread(job.chain);
        crate::origin::set_thread_actor(job.actor);
        crate::collections::lock::set_thread(job.schema);
        migrate::set_current(job.tx);
        marks::set_thread(job.seen);
        crate::nest::set_thread(job.depth + 1);
        let failure = |e: rquickjs::CaughtError| {
            envelope(Err(ApiError::internal(anyhow::anyhow!(
                "JavaScript hook: {e}"
            ))))
        };
        // (nothing yet from a handler that returned a promise)
        let result = ctx.with(|ctx| {
            let run = || -> rquickjs::Result<Option<String>> {
                let dispatch: Function = ctx.globals().get("__dispatch")?;
                dispatch.call((job.index as u32, job.event))
            };
            run().catch(&ctx).unwrap_or_else(|e| Some(failure(e)))
        });
        // promises created by the handler
        // (one that fails leaves the others unrun and the runtime in a state nobody chose,
        // out of memory among the causes: the runtime is replaced)
        // (draining stops at the first job that throws)
        let drained = ctx.with(|ctx| ctx.drain_jobs().is_ok());
        // what an async handler's promise came to
        let result = result.unwrap_or_else(|| {
            ctx.with(|ctx| {
                let run = || -> rquickjs::Result<String> {
                    let settle: Function = ctx.globals().get("__settle")?;
                    settle.call(())
                };
                run().catch(&ctx).unwrap_or_else(failure)
            })
        });
        // (a transaction of `$app.runInTransaction` that the handler didn't end)
        migrate::abandon_hook_tx(shared);
        migrate::set_current(None);
        marks::set_thread(None);
        slot.borrow_mut().take();
        native::set_uploads(Vec::new());
        crate::origin::set_thread(None);
        crate::origin::set_thread_actor(None);
        crate::collections::lock::set_thread(None);
        crate::nest::set_thread(0);
        // a handler stopped midway, or one that ran out of memory, leaves the runtime in a
        // state nobody chose (half-changed globals, a heap at its limit): the runtime is
        // not used again, a fresh one takes its place
        let stopped = limits.stopped.load(Ordering::SeqCst);
        // (an error's text, not an answer's: a handler may well write those words)
        let failed = result.starts_with("{\"err\"") && result.contains("out of memory");
        let exhausted = !stopped && (!drained || failed);
        limits.start(None);
        let result = match (stopped, job.limit) {
            (true, Some(limit)) => {
                tracing::error!(
                    seconds = limit.as_secs(),
                    "a JavaScript handler ran too long and was stopped"
                );
                envelope(Err(ApiError::internal(anyhow::anyhow!(
                    "A JavaScript handler was stopped after {} seconds.",
                    limit.as_secs()
                ))))
            }
            _ => result,
        };
        let _ = job.out.send(FromJs::Done(result));
        drop(busy);
        if stopped || exhausted {
            if exhausted {
                tracing::error!(
                    "a JavaScript runtime ran out of memory, or a promise of a handler failed: it is replaced"
                );
            }
            let name = std::thread::current()
                .name()
                .unwrap_or("slonbase-js")
                .to_string();
            drop((ctx, rt));
            if let Err(err) = workers.spawn(name, None, idle_timeout) {
                tracing::error!(error = %err, "failed to replace a JavaScript runtime");
            }
            return;
        }
    }
}

/// Whether `dir` has hook files (`*.pb.js`).
pub fn has_hook_files(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".pb.js") && e.path().is_file())
    })
}

/// Loads the hook files of `config.dir` (if any) and registers their handlers.
pub async fn load(config: &HooksConfig, extensions: &mut Extensions) -> anyhow::Result<()> {
    let dir = &config.dir;
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".pb.js") && entry.path().is_file() {
                let source = std::fs::read_to_string(entry.path()).map_err(|e| {
                    anyhow::anyhow!("failed to read {}: {e}", entry.path().display())
                })?;
                files.push((name, source));
            }
        }
    }
    if files.is_empty() {
        return Ok(());
    }
    files.sort();
    let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    tracing::info!(dir = %dir.display(), files = ?names, "loading JavaScript hooks");
    // no limit is the default, so hooks that ran before keep running as they did; it is worth
    // saying when a handler that loops or allocates without end would not be stopped
    if config.timeout_seconds == 0 && config.memory_limit_mb == 0 {
        tracing::warn!(
            "JavaScript hooks have no limits: a handler that loops or allocates without end \
             isn't stopped. Set hooks.timeout_seconds (60 is a sensible value) and \
             hooks.memory_limit_mb (128)."
        );
    }

    let shared = Arc::new(Shared {
        handle: tokio::runtime::Handle::current(),
        core: RwLock::new(Weak::new()),
        dir: crate::fsutil::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()),
        files_dir: config
            .files_dir
            .as_ref()
            .and_then(|dir| crate::fsutil::canonicalize(dir).ok()),
        modules: config.watch.then(Default::default),
        store: Default::default(),
        tx_wait: Some(config.timeout_seconds).filter(|s| *s > 0).map_or(
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs,
        ),
        db_wait: Some(config.db_wait_seconds)
            .filter(|s| *s > 0)
            .map(std::time::Duration::from_secs),
        http_guard: native::HttpGuard {
            enabled: config.guard_http,
            allow_hosts: config
                .allow_hosts
                .iter()
                .map(|h| h.trim().to_ascii_lowercase())
                .collect(),
        },
    });
    let queue = Arc::new(Queue::new());
    // (made before the runtimes start: if one fails to start, it goes, and tells those that
    // started to stop)
    let jobs = Arc::new(Sender(queue.clone()));
    let workers = Arc::new(Workers {
        shared: shared.clone(),
        files: Arc::new(files),
        jobs: queue.clone(),
        idle: Default::default(),
        queued: Default::default(),
        total: Default::default(),
        timeout: Some(config.timeout_seconds)
            .filter(|s| *s > 0)
            .map(std::time::Duration::from_secs),
        memory_limit: config.memory_limit_mb.saturating_mul(1 << 20),
    });
    let (report_tx, report_rx) = tokio::sync::oneshot::channel();
    let mut report = Some(report_tx);
    for i in 0..config.pool_size.clamp(1, MAX_RUNTIMES) {
        workers.spawn(format!("slonbase-js-{i}"), report.take(), None)?;
    }
    let registrations = report_rx
        .await
        .map_err(|_| anyhow::anyhow!("the JavaScript runtime stopped"))?
        .map_err(|e| anyhow::anyhow!("failed to load the JavaScript hooks: {e}"))?;
    let registrations: Vec<Registration> = serde_json::from_str(&registrations)?;
    register(Pool { jobs, workers }, shared, registrations, extensions)
}

fn register(
    pool: Pool,
    shared: Arc<Shared>,
    registrations: Vec<Registration>,
    extensions: &mut Extensions,
) -> anyhow::Result<()> {
    let hooks = &mut extensions.hooks;
    // the natives need the core: the model hooks run for what the migrations write
    hooks.on_load.push(Arc::new(move |core| {
        *shared.core.write().expect("core lock") = Arc::downgrade(core);
    }));

    hooks.loaded.files = pool.workers.files.iter().map(|(n, _)| n.clone()).collect();
    let mut routes: BTreeMap<String, Vec<(String, usize, String)>> = BTreeMap::new();
    for reg in registrations {
        match reg.kind.as_str() {
            "route" => hooks
                .loaded
                .routes
                .push((reg.method.clone(), reg.path.clone())),
            "cron" | "cronRemove" | "automationStep" | "settings" => {}
            kind => hooks
                .loaded
                .handlers
                .push((crate::extensions::event_name(kind), reg.collections.clone())),
        }
        let (index, pool) = (reg.index, pool.clone());
        let request_hook = match reg.kind.as_str() {
            "recordCreateRequest" => Some((&mut hooks.on_record_create_request, false)),
            "recordUpdateRequest" => Some((&mut hooks.on_record_update_request, true)),
            "recordDeleteRequest" => Some((&mut hooks.on_record_delete_request, true)),
            "recordViewRequest" => Some((&mut hooks.on_record_view_request, true)),
            _ => None,
        };
        if let Some((hook, stored)) = request_hook {
            let partial = reg.kind == "recordViewRequest";
            hook.add_boxed(
                reg.collections,
                Arc::new(move |e, next| {
                    Box::pin(record_request(
                        pool.clone(),
                        index,
                        e,
                        next,
                        stored,
                        partial,
                    ))
                }),
            );
            continue;
        }
        let model_hook = match reg.kind.as_str() {
            "recordCreate" => Some((&mut hooks.on_record_create, false)),
            "recordUpdate" => Some((&mut hooks.on_record_update, true)),
            "recordDelete" => Some((&mut hooks.on_record_delete, true)),
            "recordValidate" => Some((&mut hooks.on_record_validate, true)),
            "recordCreateExecute" => Some((&mut hooks.on_record_create_execute, false)),
            "recordUpdateExecute" => Some((&mut hooks.on_record_update_execute, true)),
            "recordDeleteExecute" => Some((&mut hooks.on_record_delete_execute, true)),
            _ => None,
        };
        if let Some((hook, stored)) = model_hook {
            let validate = reg.kind == "recordValidate";
            hook.add_boxed(
                reg.collections,
                Arc::new(move |e, next| {
                    Box::pin(model_event(pool.clone(), index, e, next, stored, validate))
                }),
            );
            continue;
        }
        let collection_hook = match reg.kind.as_str() {
            "collectionCreate" => Some(&mut hooks.on_collection_create),
            "collectionUpdate" => Some(&mut hooks.on_collection_update),
            "collectionDelete" => Some(&mut hooks.on_collection_delete),
            "collectionAfterCreateSuccess" => Some(&mut hooks.on_collection_after_create_success),
            "collectionAfterUpdateSuccess" => Some(&mut hooks.on_collection_after_update_success),
            "collectionAfterDeleteSuccess" => Some(&mut hooks.on_collection_after_delete_success),
            "collectionValidate" => Some(&mut hooks.on_collection_validate),
            "collectionCreateExecute" => Some(&mut hooks.on_collection_create_execute),
            "collectionUpdateExecute" => Some(&mut hooks.on_collection_update_execute),
            "collectionDeleteExecute" => Some(&mut hooks.on_collection_delete_execute),
            _ => None,
        };
        if let Some(hook) = collection_hook {
            hook.add_boxed(
                reg.collections,
                Arc::new(move |e, next| Box::pin(collection_event(pool.clone(), index, e, next))),
            );
            continue;
        }
        let collection_error_hook = match reg.kind.as_str() {
            "collectionAfterCreateError" => Some(&mut hooks.on_collection_after_create_error),
            "collectionAfterUpdateError" => Some(&mut hooks.on_collection_after_update_error),
            "collectionAfterDeleteError" => Some(&mut hooks.on_collection_after_delete_error),
            _ => None,
        };
        if let Some(hook) = collection_error_hook {
            hook.add_boxed(
                reg.collections,
                Arc::new(move |e, next| {
                    Box::pin(collection_error_event(pool.clone(), index, e, next))
                }),
            );
            continue;
        }
        let auth_hook = match reg.kind.as_str() {
            "recordAuthRequest" => Some(&mut hooks.on_record_auth_request),
            "recordAuthWithPasswordRequest" => {
                Some(&mut hooks.on_record_auth_with_password_request)
            }
            "recordAuthWithOAuth2Request" => Some(&mut hooks.on_record_auth_with_oauth2_request),
            "recordAuthRefreshRequest" => Some(&mut hooks.on_record_auth_refresh_request),
            "recordRequestOTPRequest" => Some(&mut hooks.on_record_request_otp_request),
            "recordAuthWithOTPRequest" => Some(&mut hooks.on_record_auth_with_otp_request),
            "recordRequestVerificationRequest" => {
                Some(&mut hooks.on_record_request_verification_request)
            }
            "recordConfirmVerificationRequest" => {
                Some(&mut hooks.on_record_confirm_verification_request)
            }
            "recordRequestPasswordResetRequest" => {
                Some(&mut hooks.on_record_request_password_reset_request)
            }
            "recordConfirmPasswordResetRequest" => {
                Some(&mut hooks.on_record_confirm_password_reset_request)
            }
            "recordRequestEmailChangeRequest" => {
                Some(&mut hooks.on_record_request_email_change_request)
            }
            "recordConfirmEmailChangeRequest" => {
                Some(&mut hooks.on_record_confirm_email_change_request)
            }
            _ => None,
        };
        if let Some(hook) = auth_hook {
            hook.add_boxed(
                reg.collections,
                Arc::new(move |e, next| Box::pin(auth_request(pool.clone(), index, e, next))),
            );
            continue;
        }
        let data_hook = match reg.kind.as_str() {
            "realtimeConnectRequest" => Some(&mut hooks.on_realtime_connect_request),
            "realtimeSubscribeRequest" => Some(&mut hooks.on_realtime_subscribe_request),
            "realtimeMessageSend" => Some(&mut hooks.on_realtime_message_send),
            "fileDownloadRequest" => Some(&mut hooks.on_file_download_request),
            "fileTokenRequest" => Some(&mut hooks.on_file_token_request),
            "settingsListRequest" => Some(&mut hooks.on_settings_list_request),
            "settingsUpdateRequest" => Some(&mut hooks.on_settings_update_request),
            "settingsReload" => Some(&mut hooks.on_settings_reload),
            "backupCreate" => Some(&mut hooks.on_backup_create),
            "backupRestore" => Some(&mut hooks.on_backup_restore),
            "terminate" => Some(&mut hooks.on_terminate),
            "collectionsListRequest" => Some(&mut hooks.on_collections_list_request),
            "collectionViewRequest" => Some(&mut hooks.on_collection_view_request),
            "collectionCreateRequest" => Some(&mut hooks.on_collection_create_request),
            "collectionUpdateRequest" => Some(&mut hooks.on_collection_update_request),
            "collectionDeleteRequest" => Some(&mut hooks.on_collection_delete_request),
            "collectionsImportRequest" => Some(&mut hooks.on_collections_import_request),
            "batchRequest" => Some(&mut hooks.on_batch_request),
            _ => None,
        };
        if let Some(hook) = data_hook {
            let kind = reg.kind.clone();
            hook.add_boxed(
                reg.collections,
                Arc::new(move |e, next| {
                    Box::pin(data_event(pool.clone(), index, kind.clone(), e, next))
                }),
            );
            continue;
        }
        if reg.kind == "recordEnrich" {
            hooks.on_record_enrich.add_boxed(
                reg.collections,
                Arc::new(move |e, next| Box::pin(enrich_event(pool.clone(), index, e, next))),
            );
            continue;
        }
        if reg.kind == "mailerSend" {
            let mail = reg.mail.clone();
            hooks.on_mailer_send.add_boxed(
                reg.collections,
                Arc::new(move |e, next| {
                    Box::pin(mailer_event(pool.clone(), index, mail.clone(), e, next))
                }),
            );
            continue;
        }
        let after_hook = match reg.kind.as_str() {
            "recordAfterCreateSuccess" => Some(&mut hooks.on_record_after_create_success),
            "recordAfterUpdateSuccess" => Some(&mut hooks.on_record_after_update_success),
            "recordAfterDeleteSuccess" => Some(&mut hooks.on_record_after_delete_success),
            _ => None,
        };
        if let Some(hook) = after_hook {
            hook.add_boxed(
                reg.collections,
                Arc::new(move |e, next| Box::pin(record_event(pool.clone(), index, e, next))),
            );
            continue;
        }
        let error_hook = match reg.kind.as_str() {
            "recordAfterCreateError" => Some(&mut hooks.on_record_after_create_error),
            "recordAfterUpdateError" => Some(&mut hooks.on_record_after_update_error),
            "recordAfterDeleteError" => Some(&mut hooks.on_record_after_delete_error),
            _ => None,
        };
        if let Some(hook) = error_hook {
            hook.add_boxed(
                reg.collections,
                Arc::new(move |e, next| Box::pin(error_event(pool.clone(), index, e, next))),
            );
            continue;
        }
        match reg.kind.as_str() {
            "recordsListRequest" => hooks.on_records_list_request.add_boxed(
                reg.collections,
                Arc::new(move |e, next| Box::pin(list_request(pool.clone(), index, e, next))),
            ),
            "routerUse" => hooks.on_request.add_boxed(
                Vec::new(),
                Arc::new(move |e, next| Box::pin(middleware(pool.clone(), index, e, next))),
            ),
            "route" => {
                let path = axum_path(&reg.path)?;
                let added = routes.entry(path).or_default();
                let any = |m: &str| m == "*" || m == "ANY";
                if let Some((_, _, first)) = added
                    .iter()
                    .find(|(m, _, _)| *m == reg.method || (any(m) && any(&reg.method)))
                {
                    anyhow::bail!(
                        "routerAdd: {} {} is added by {first} and again by {}",
                        reg.method,
                        reg.path,
                        reg.file
                    );
                }
                added.push((reg.method.clone(), index, reg.file.clone()));
            }
            "cron" => hooks.add_cron(
                &reg.id,
                &reg.expression,
                Arc::new(move |_| {
                    let pool = pool.clone();
                    Box::pin(async move {
                        pool.run_limited(index, json!({}), crate::hooks::CRON_RUN_LIMIT)
                            .await
                            .map(|_| ())
                    })
                }),
            )?,
            "cronRemove" => hooks.remove_cron(&reg.id),
            "settings" => hooks.settings(crate::hooks::SettingsForm {
                name: reg.id.clone(),
                ..reg.form.clone().unwrap_or_default()
            })?,
            "automationStep" => hooks.add_step(
                &reg.id,
                Arc::new(move |_, input, context| {
                    let pool = pool.clone();
                    Box::pin(async move {
                        let event = json!({ "input": input, "context": context });
                        let mut state = pool.run_limited(index, event, STEP_LIMIT).await?;
                        Ok(state["result"].take())
                    })
                }),
            )?,
            "ready" => hooks.on_ready(move |_| {
                let pool = pool.clone();
                async move {
                    if let Err(err) = pool.run(index, json!({}), None).await {
                        tracing::error!(error = %err.message, "a JavaScript onBootstrap handler failed");
                    }
                }
            }),
            other => anyhow::bail!("unknown hook registration {other:?}"),
        }
    }

    for (path, handlers) in routes {
        let mut router: Option<axum::routing::MethodRouter<Arc<App>>> = None;
        let files: Vec<String> = handlers.iter().map(|(_, _, file)| file.clone()).collect();
        for (method, index, _) in handlers {
            let pool = pool.clone();
            let handler = move |State(app): State<Arc<App>>, req: Request| {
                let pool = pool.clone();
                async move { route(pool, index, app, req).await }
            };
            let next = if method == "*" || method == "ANY" {
                axum::routing::any(handler)
            } else {
                let parsed = axum::http::Method::from_bytes(method.as_bytes())
                    .map_err(|_| anyhow::anyhow!("routerAdd: invalid method {method:?}"))?;
                let filter = axum::routing::MethodFilter::try_from(parsed)
                    .map_err(|_| anyhow::anyhow!("routerAdd: unsupported method {method:?}"))?;
                axum::routing::on(filter, handler)
            };
            router = Some(match router {
                None => next,
                Some(r) => crate::server::unless_it_panics(|| r.merge(next))
                    .map_err(|clash| anyhow::anyhow!("routerAdd: {path}: {clash}"))?,
            });
        }
        if let Some(router) = router {
            // (a path that clashes with another, as `/a/{id}` with `/a/{name}`, panics)
            crate::server::unless_it_panics(|| extensions.route(&path, router))
                .map_err(|clash| anyhow::anyhow!("routerAdd in {}: {clash}", files.join(", ")))?;
        }
    }
    Ok(())
}

/// PocketBase's route syntax (`/a/{id}`, `/files/{path...}`) in axum's (`/files/{*path}`).
fn axum_path(path: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        path.starts_with('/'),
        "routerAdd: the path must start with / ({path:?})"
    );
    let path = path.split_whitespace().next().unwrap_or(path);
    Ok(path
        .split('/')
        .map(|segment| {
            match segment
                .strip_prefix('{')
                .and_then(|s| s.strip_suffix("...}"))
            {
                Some(name) => format!("{{*{name}}}"),
                None => segment.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("/"))
}

// ---------------------------------------------------------------------------
// events

/// The caller as a record (secrets left out), or null.
fn auth_json(auth: &RequestAuth) -> Value {
    match auth.superuser.as_ref().or(auth.record.as_ref()) {
        Some(record) => record_json(&record.collection, record.values.clone()),
        None => Value::Null,
    }
}

fn record_json(c: &Collection, mut values: Map<String, Value>) -> Value {
    for field in c.fields.iter().filter(|f| f.is_secret()) {
        values.remove(&field.name);
    }
    crate::records::store::record_json(c, values)
}

fn request_info_json(request: &RequestInfo) -> Value {
    json!({
        "method": request.method,
        "context": request.context.as_str(),
        "query": request.query,
        "headers": request.headers,
        "body": request.body,
        "realIP": crate::origin::client_ip().map(|ip| ip.to_string()).unwrap_or_default(),
    })
}

fn response_from(value: &Value) -> Option<Response> {
    if value.is_null() {
        return None;
    }
    let status = value["status"]
        .as_u64()
        .and_then(|s| StatusCode::from_u16(s as u16).ok())
        .unwrap_or(StatusCode::OK);
    let mut response = if value["hasJson"].as_bool() == Some(true) {
        (status, axum::Json(value["json"].clone())).into_response()
    } else {
        // (a body is text, or, for a file, base64 of its bytes)
        let mut response = match value["bodyBase64"].as_str() {
            Some(encoded) => {
                use base64::Engine;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .unwrap_or_default();
                (status, bytes).into_response()
            }
            None => {
                let body = value["body"].as_str().unwrap_or_default().to_string();
                (status, body).into_response()
            }
        };
        if let Some(Ok(content_type)) = value["contentType"].as_str().map(HeaderValue::from_str) {
            response
                .headers_mut()
                .insert(axum::http::header::CONTENT_TYPE, content_type);
        }
        response
    };
    if let Value::Object(headers) = &value["headers"] {
        for (name, v) in headers {
            if let (Ok(name), Some(Ok(v))) = (
                HeaderName::from_bytes(name.as_bytes()),
                v.as_str().map(HeaderValue::from_str),
            ) {
                response.headers_mut().insert(name, v);
            }
        }
    }
    Some(response)
}

/// Keys of record states that aren't fields.
const NON_FIELDS: [&str; 3] = ["collectionId", "collectionName", "expand"];

async fn record_request(
    pool: Pool,
    index: usize,
    e: RecordRequestEvent,
    next: Next<RecordRequestEvent>,
    stored: bool,
    // whether the record is what the caller sees of it, not the whole one
    partial: bool,
) -> HookResult<RecordRequestEvent> {
    let original = crate::records::hook_state::original(&e.collection, &e.record)
        .map(|stored| record_json(&e.collection, stored));
    let event = json!({
        "collection": collection_json(&e.collection),
        "record": e.record,
        "original": original,
        "stored": stored,
        "partial": partial,
        "auth": auth_json(&e.auth),
        "requestInfo": request_info_json(&e.request),
    });
    let rebuild = (
        e.core.clone(),
        e.collection.clone(),
        e.auth.clone(),
        e.request.clone(),
    );
    let slot = Arc::new(Mutex::new(Some(e)));
    // (kept until the record's id is known: a create's isn't before it's written)
    let marked = Arc::new(Mutex::new(Marks::default()));
    let committed = Arc::new(AtomicBool::new(false));
    let next_fn: NextFn = {
        let slot = slot.clone();
        let marked = marked.clone();
        let committed = committed.clone();
        Box::new(move |state: Value| {
            Box::pin(async move {
                let mut e = slot.lock().expect("event lock").take().expect("event");
                if let Some((_, marks)) = marks_of(&state["marks"]) {
                    let hide = marks.hide.into_iter().collect();
                    let unhide = marks.unhide.into_iter().collect();
                    marked.lock().expect("marks lock").add(hide, unhide);
                }
                if let Some(Value::Object(mut record)) = state.get("record").cloned() {
                    for key in NON_FIELDS {
                        record.remove(key);
                    }
                    // (a view's record is sent as it is: it keeps saying what it is one of)
                    for key in ["collectionId", "collectionName"] {
                        if let Some(value) = e.record.get(key) {
                            record.insert(key.into(), value.clone());
                        }
                    }
                    e.record = record;
                }
                let (result, written) = crate::records::hook_state::watching(next.run(e)).await;
                let e = result?;
                committed.fetch_or(written, Ordering::SeqCst);
                let out = json!({ "record": e.record });
                *slot.lock().expect("event lock") = Some(e);
                Ok(out)
            })
        })
    };
    let mut withhold = false;
    let state = match pool.run(index, event, Some(next_fn)).await {
        Ok(state) => state,
        // the write is committed: answering an error would say that it wasn't
        Err(err) if committed.load(Ordering::SeqCst) => {
            tracing::error!(
                status = err.status.as_u16(),
                error = %err.message,
                "a record request hook failed after the record was written: the write stands"
            );
            // the handler may not have got to what it hides or changes: none of the record
            // is sent but what names it
            withhold = true;
            json!({})
        }
        Err(err) => return Err(err),
    };
    let mut e = slot.lock().expect("event lock").take().unwrap_or_else(|| {
        let (core, collection, auth, request) = rebuild;
        RecordRequestEvent {
            core,
            collection,
            record: Map::new(),
            auth,
            request,
            response: None,
        }
    });
    if withhold {
        e.record
            .retain(|key, _| matches!(key.as_str(), "id" | "collectionId" | "collectionName"));
        // answered as it is: an enrich hook may need the fields that are gone, and its error
        // would be the answer to a write that was made (a delete answers no record)
        if e.response.is_none() && e.request.method != "DELETE" {
            e.response = Some(axum::Json(Value::Object(e.record.clone())).into_response());
        }
    }
    if let Value::Object(record) = &state["record"] {
        // changes made after `next` reach the response
        for (key, value) in record {
            if !NON_FIELDS.contains(&key.as_str()) || key == "expand" {
                e.record.insert(key.clone(), value.clone());
            }
        }
    }
    let mut marks = std::mem::take(&mut *marked.lock().expect("marks lock"));
    if let Some((_, after)) = marks_of(&state["marks"]) {
        let hide = after.hide.into_iter().collect();
        let unhide = after.unhide.into_iter().collect();
        marks.add(hide, unhide);
    }
    let id = e
        .record
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    marks::add(&e.collection.id, id, marks);
    if let Some(response) = response_from(&state["response"]) {
        e.response = Some(response);
    }
    Ok(e)
}

/// `onRecordEnrich`: the record as the client will see it; `unhide` adds hidden fields.
async fn enrich_event(
    pool: Pool,
    index: usize,
    e: RecordEnrichEvent,
    next: Next<RecordEnrichEvent>,
) -> HookResult<RecordEnrichEvent> {
    let auth = match &e.request.auth {
        Some(info) => e
            .core
            .registry()
            .get(&info.collection_id)
            .map(|c| record_json(c, info.values.clone()))
            .unwrap_or(Value::Null),
        None => Value::Null,
    };
    let event = json!({
        "collection": collection_json(&e.collection),
        "record": e.record,
        "auth": auth,
        "requestInfo": request_info_json(&e.request),
    });
    let rebuild = (e.core.clone(), e.collection.clone(), e.request.clone());
    let slot = Arc::new(Mutex::new(Some(e)));
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |state: Value| {
            Box::pin(async move {
                let mut e = slot.lock().expect("event lock").take().expect("event");
                apply_enrich_state(&mut e, &state).await?;
                let e = next.run(e).await?;
                let out = json!({ "record": e.record });
                *slot.lock().expect("event lock") = Some(e);
                Ok(out)
            })
        })
    };
    let state = pool.run(index, event, Some(next_fn)).await?;
    let mut e = slot.lock().expect("event lock").take().unwrap_or_else(|| {
        let (core, collection, request) = rebuild;
        RecordEnrichEvent {
            core,
            collection,
            record: Map::new(),
            request,
        }
    });
    apply_enrich_state(&mut e, &state).await?;
    Ok(e)
}

/// The names in a JSON list.
fn names(value: &Value) -> Vec<String> {
    let names = value.as_array().into_iter().flatten();
    names
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// What a handler hid and unhid of a record, with the record's id.
fn marks_of(value: &Value) -> Option<(String, Marks)> {
    let mut marks = Marks::default();
    marks.add(names(&value["hide"]), names(&value["unhide"]));
    let id = value["id"].as_str().unwrap_or_default();
    (!marks.is_empty()).then(|| (id.to_string(), marks))
}

/// The record a handler left, plus the hidden fields it unhid (loaded from the record).
async fn apply_enrich_state(e: &mut RecordEnrichEvent, state: &Value) -> Result<(), ApiError> {
    let Value::Object(record) = &state["record"] else {
        return Ok(());
    };
    e.record = record.clone();
    if let Some((id, marks)) = marks_of(&state["marks"]) {
        marks::add(&e.collection.id, &id, marks);
    }
    crate::records::api::add_values(
        &e.core,
        &e.collection,
        &mut e.record,
        &names(&state["unhide"]),
    )
    .await
}

/// A hook of a [`DataEvent`] (realtime, files, settings, backups, terminate): the handler
/// sees `data` as properties of the event (`e.client`, `e.settings`, ...), and changes to
/// them are used by the action.
async fn data_event(
    pool: Pool,
    index: usize,
    kind: String,
    e: DataEvent,
    next: Next<DataEvent>,
) -> HookResult<DataEvent> {
    let event = json!({
        "kind": kind,
        "collection": e.collection.as_deref().map(collection_json),
        "data": e.data,
        "auth": auth_json(&e.auth),
        "requestInfo": e.request.as_deref().map(request_info_json),
    });
    let rebuild = (
        e.core.clone(),
        e.collection.clone(),
        e.auth.clone(),
        e.request.clone(),
    );
    let slot = Arc::new(Mutex::new(Some(e)));
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |state: Value| {
            Box::pin(async move {
                let mut e = slot.lock().expect("event lock").take().expect("event");
                apply_data_state(&mut e, &state);
                let e = next.run(e).await?;
                let out = json!({ "data": e.data });
                *slot.lock().expect("event lock") = Some(e);
                Ok(out)
            })
        })
    };
    let state = pool.run(index, event, Some(next_fn)).await?;
    let mut e = slot.lock().expect("event lock").take().unwrap_or_else(|| {
        let (core, collection, auth, request) = rebuild;
        DataEvent {
            core,
            collection,
            auth,
            request,
            data: Map::new(),
            response: None,
        }
    });
    apply_data_state(&mut e, &state);
    if let Some(response) = response_from(&state["response"]) {
        e.response = Some(response);
    }
    Ok(e)
}

/// A handler's changes to a [`DataEvent`]'s values.
fn apply_data_state(e: &mut DataEvent, state: &Value) {
    if let Value::Object(data) = &state["data"] {
        for (key, value) in data {
            e.data.insert(key.clone(), value.clone());
        }
    }
}

/// An auth request hook (`onRecordAuthRequest`, `onRecordAuthWithPasswordRequest`, ...):
/// changes to the record and the hook's data are used by the action.
async fn auth_request(
    pool: Pool,
    index: usize,
    e: AuthRequestEvent,
    next: Next<AuthRequestEvent>,
) -> HookResult<AuthRequestEvent> {
    let record_of = |e: &AuthRequestEvent| match &e.record {
        Some(r) => record_json(&r.collection, r.values.clone()),
        None => Value::Null,
    };
    let event = json!({
        "collection": collection_json(&e.collection),
        "record": record_of(&e),
        "data": e.data,
        "auth": auth_json(&e.auth),
        "requestInfo": request_info_json(&e.request),
    });
    let rebuild = (
        e.core.clone(),
        e.collection.clone(),
        e.auth.clone(),
        e.request.clone(),
    );
    let slot = Arc::new(Mutex::new(Some(e)));
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |state: Value| {
            Box::pin(async move {
                let mut e = slot.lock().expect("event lock").take().expect("event");
                apply_auth_state(&mut e, &state).await?;
                let e = next.run(e).await?;
                let out = json!({ "record": record_of(&e), "data": e.data });
                *slot.lock().expect("event lock") = Some(e);
                Ok(out)
            })
        })
    };
    let state = pool.run(index, event, Some(next_fn)).await?;
    let mut e = slot.lock().expect("event lock").take().unwrap_or_else(|| {
        let (core, collection, auth, request) = rebuild;
        AuthRequestEvent {
            core,
            collection,
            record: None,
            data: Map::new(),
            auth,
            request,
            response: None,
        }
    });
    apply_auth_state(&mut e, &state).await?;
    if let Some(response) = response_from(&state["response"]) {
        e.response = Some(response);
    }
    Ok(e)
}

/// Applies a handler's changes to an auth request event. The record comes back without
/// its secrets: changes to the same record are applied to its values, and another record
/// (found by the handler) is loaded with them.
async fn apply_auth_state(e: &mut AuthRequestEvent, state: &Value) -> Result<(), ApiError> {
    if let Some((id, marks)) = marks_of(&state["marks"]) {
        marks::add(&e.collection.id, &id, marks);
    }
    if let Value::Object(data) = &state["data"] {
        for (key, value) in data {
            e.data.insert(key.clone(), value.clone());
        }
    }
    let record = match state.get("record") {
        None => return Ok(()),
        Some(Value::Object(record)) => record,
        Some(_) => {
            e.record = None;
            return Ok(());
        }
    };
    let id = record.get("id").and_then(Value::as_str).unwrap_or_default();
    if let Some(current) = e.record.as_mut().filter(|r| r.id() == id) {
        for field in e.collection.fields.iter().filter(|f| !f.is_secret()) {
            if let Some(value) = record.get(&field.name) {
                current.values.insert(field.name.clone(), value.clone());
            }
        }
        return Ok(());
    }
    let client = e.core.db().get().await?;
    let values = crate::records::store::find_by_id(&client, &e.collection, id)
        .await
        .map_err(|err| ApiError::internal(err.into()))?
        .ok_or_else(|| {
            ApiError::bad_request(format!(
                "The record {id:?} isn't in the {} collection.",
                e.collection.name
            ))
        })?;
    e.record = Some(crate::auth::AuthRecord {
        collection: e.collection.clone(),
        values,
        refreshable: true,
    });
    Ok(())
}

/// A model hook (`onRecordCreate`, ...): the handler's record changes are kept.
async fn model_event(
    pool: Pool,
    index: usize,
    e: RecordEvent,
    next: Next<RecordEvent>,
    stored: bool,
    validate: bool,
) -> HookResult<RecordEvent> {
    let original = original_json(&e.collection, &e.record);
    // (a record is validated on create too, and is new then)
    let stored = stored && !(validate && crate::records::hook_state::is_create());
    let event = json!({
        "collection": collection_json(&e.collection),
        "record": e.record,
        "original": original,
        "stored": stored,
    });
    let (core, collection) = (e.core.clone(), e.collection.clone());
    let slot = Arc::new(Mutex::new(Some(e)));
    let take_record = |state: &Value| match state.get("record") {
        Some(Value::Object(record)) => {
            let mut record = record.clone();
            for key in NON_FIELDS {
                record.remove(key);
            }
            Some(record)
        }
        _ => None,
    };
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |state: Value| {
            Box::pin(async move {
                let mut e = slot.lock().expect("event lock").take().expect("event");
                if let Some(record) = take_record(&state) {
                    e.record = record;
                }
                let e = next.run(e).await?;
                let out = json!({ "record": e.record });
                *slot.lock().expect("event lock") = Some(e);
                Ok(out)
            })
        })
    };
    let state = pool.run(index, event, Some(next_fn)).await?;
    if let Some((id, mut marks)) = marks_of(&state["marks"]) {
        marks.unhide.clear();
        marks::add(&collection.id, &id, marks);
    }
    let mut e = slot
        .lock()
        .expect("event lock")
        .take()
        .unwrap_or(RecordEvent {
            core,
            collection,
            record: Map::new(),
        });
    if let Some(record) = take_record(&state) {
        e.record = record;
    }
    Ok(e)
}

/// A collection hook: changes to the collection are kept (create, update).
async fn collection_event(
    pool: Pool,
    index: usize,
    e: CollectionEvent,
    next: Next<CollectionEvent>,
) -> HookResult<CollectionEvent> {
    let event = json!({ "collection": e.collection });
    let core = e.core.clone();
    let slot = Arc::new(Mutex::new(Some(e)));
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |state: Value| {
            Box::pin(async move {
                let mut e = slot.lock().expect("event lock").take().expect("event");
                if let Some(Value::Object(c)) = state.get("collection") {
                    e.collection = c.clone();
                }
                let e = next.run(e).await?;
                let out = json!({ "collection": e.collection });
                *slot.lock().expect("event lock") = Some(e);
                Ok(out)
            })
        })
    };
    let state = pool.run(index, event, Some(next_fn)).await?;
    let mut e = slot
        .lock()
        .expect("event lock")
        .take()
        .unwrap_or(CollectionEvent {
            core,
            collection: Map::new(),
        });
    if let Some(Value::Object(c)) = state.get("collection") {
        e.collection = c.clone();
    }
    Ok(e)
}

/// A mail hook (`onMailerSend`, `onMailerRecordVerificationSend`, ...); `mail` limits it
/// to one kind of email. Not calling `e.next()` skips the email.
async fn mailer_event(
    pool: Pool,
    index: usize,
    mail: String,
    e: MailerEvent,
    next: Next<MailerEvent>,
) -> HookResult<MailerEvent> {
    if !mail.is_empty() && mail != e.kind {
        return next.run(e).await;
    }
    let message_json = |m: &crate::mail::Message| json!({ "to": [{ "address": m.to }], "subject": m.subject, "html": m.html });
    let event = json!({
        "message": message_json(&e.message),
        "kind": e.kind,
        "collection": e.collection.as_deref().map(collection_json),
        "record": e.record,
    });
    let apply = |e: &mut MailerEvent, state: &Value| {
        let m = &state["message"];
        if let Some(to) = m["to"][0]["address"].as_str().or(m["to"].as_str()) {
            e.message.to = to.to_string();
        }
        if let Some(subject) = m["subject"].as_str() {
            e.message.subject = subject.to_string();
        }
        if let Some(html) = m["html"].as_str() {
            e.message.html = html.to_string();
        }
    };
    let rebuilt = MailerEvent {
        message: e.message.clone(),
        kind: e.kind.clone(),
        collection: e.collection.clone(),
        record: e.record.clone(),
    };
    let slot = Arc::new(Mutex::new(Some(e)));
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |state: Value| {
            Box::pin(async move {
                let mut e = slot.lock().expect("event lock").take().expect("event");
                apply(&mut e, &state);
                let e = next.run(e).await?;
                let out = json!({ "message": message_json(&e.message) });
                *slot.lock().expect("event lock") = Some(e);
                Ok(out)
            })
        })
    };
    pool.run(index, event, Some(next_fn)).await?;
    // (a handler that recovered from a failing `next` leaves the email as it was given)
    Ok(slot.lock().expect("event lock").take().unwrap_or(rebuilt))
}

async fn list_request(
    pool: Pool,
    index: usize,
    e: RecordsListEvent,
    next: Next<RecordsListEvent>,
) -> HookResult<RecordsListEvent> {
    let event = json!({
        "collection": collection_json(&e.collection),
        "records": e.records,
        "page": e.page,
        "perPage": e.per_page,
        "totalItems": e.total_items,
        "totalPages": e.total_pages,
        "auth": auth_json(&e.auth),
        "requestInfo": request_info_json(&e.request),
    });
    let apply = |e: &mut RecordsListEvent, state: &Value| {
        for (id, marks) in state["marks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(marks_of)
        {
            marks::add(&e.collection.id, &id, marks);
        }
        if let Value::Array(records) = &state["records"] {
            e.records = records.clone();
        }
        for (key, target) in [
            ("page", &mut e.page),
            ("perPage", &mut e.per_page),
            ("totalItems", &mut e.total_items),
            ("totalPages", &mut e.total_pages),
        ] {
            if let Some(v) = state[key].as_i64() {
                *target = v;
            }
        }
    };
    let rebuild = (
        e.core.clone(),
        e.collection.clone(),
        e.auth.clone(),
        e.request.clone(),
    );
    let slot = Arc::new(Mutex::new(Some(e)));
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |state: Value| {
            Box::pin(async move {
                let mut e = slot.lock().expect("event lock").take().expect("event");
                apply(&mut e, &state);
                let e = next.run(e).await?;
                let out = json!({
                    "records": e.records,
                    "page": e.page,
                    "perPage": e.per_page,
                    "totalItems": e.total_items,
                    "totalPages": e.total_pages,
                });
                *slot.lock().expect("event lock") = Some(e);
                Ok(out)
            })
        })
    };
    let state = pool.run(index, event, Some(next_fn)).await?;
    let mut e = slot.lock().expect("event lock").take().unwrap_or_else(|| {
        let (core, collection, auth, request) = rebuild;
        RecordsListEvent {
            core,
            collection,
            records: Vec::new(),
            page: 1,
            per_page: 0,
            total_items: 0,
            total_pages: 0,
            auth,
            request,
            response: None,
        }
    });
    apply(&mut e, &state);
    if let Some(response) = response_from(&state["response"]) {
        e.response = Some(response);
    }
    Ok(e)
}

async fn record_event(
    pool: Pool,
    index: usize,
    e: RecordEvent,
    next: Next<RecordEvent>,
) -> HookResult<RecordEvent> {
    let event = json!({
        "collection": collection_json(&e.collection),
        "original": original_json(&e.collection, &e.record),
        "record": record_json(&e.collection, e.record.clone()),
    });
    let rebuild = (e.core.clone(), e.collection.clone(), e.record.clone());
    let slot = Arc::new(Mutex::new(Some(e)));
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |_| {
            Box::pin(async move {
                let e = slot.lock().expect("event lock").take().expect("event");
                let e = next.run(e).await?;
                *slot.lock().expect("event lock") = Some(e);
                Ok(json!({}))
            })
        })
    };
    pool.run(index, event, Some(next_fn)).await?;
    let e = slot.lock().expect("event lock").take();
    Ok(e.unwrap_or_else(|| {
        let (core, collection, record) = rebuild;
        RecordEvent {
            core,
            collection,
            record,
        }
    }))
}

/// An after-error hook: the record and the error (`status`, `message`, `data`).
async fn error_event(
    pool: Pool,
    index: usize,
    e: RecordErrorEvent,
    next: Next<RecordErrorEvent>,
) -> HookResult<RecordErrorEvent> {
    let event = json!({
        "collection": collection_json(&e.collection),
        "original": original_json(&e.collection, &e.record),
        "record": record_json(&e.collection, e.record.clone()),
        "error": { "status": e.error.status.as_u16(), "message": e.error.message, "data": e.error.data },
    });
    let rebuilt = RecordErrorEvent {
        core: e.core.clone(),
        collection: e.collection.clone(),
        record: e.record.clone(),
        error: e.error.clone(),
    };
    let slot = Arc::new(Mutex::new(Some(e)));
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |_| {
            Box::pin(async move {
                let e = slot.lock().expect("event lock").take().expect("event");
                let e = next.run(e).await?;
                *slot.lock().expect("event lock") = Some(e);
                Ok(json!({}))
            })
        })
    };
    pool.run(index, event, Some(next_fn)).await?;
    // a handler that doesn't call `next` stops the chain; the event itself is done
    Ok(slot.lock().expect("event lock").take().unwrap_or(rebuilt))
}

/// A collection after-error hook: the collection and the error.
async fn collection_error_event(
    pool: Pool,
    index: usize,
    e: CollectionErrorEvent,
    next: Next<CollectionErrorEvent>,
) -> HookResult<CollectionErrorEvent> {
    let event = json!({
        "collection": e.collection,
        "error": { "status": e.error.status.as_u16(), "message": e.error.message, "data": e.error.data },
    });
    let rebuilt = CollectionErrorEvent {
        core: e.core.clone(),
        collection: e.collection.clone(),
        error: e.error.clone(),
    };
    let slot = Arc::new(Mutex::new(Some(e)));
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |_| {
            Box::pin(async move {
                let e = slot.lock().expect("event lock").take().expect("event");
                let e = next.run(e).await?;
                *slot.lock().expect("event lock") = Some(e);
                Ok(json!({}))
            })
        })
    };
    pool.run(index, event, Some(next_fn)).await?;
    Ok(slot.lock().expect("event lock").take().unwrap_or(rebuilt))
}

async fn route(pool: Pool, index: usize, app: Arc<App>, req: Request) -> Response {
    if let Err(err) = app.core() {
        return err.into_response();
    }
    let (mut parts, body) = req.into_parts();
    let auth = match RequestAuth::from_request_parts(&mut parts, &app).await {
        Ok(auth) => auth,
        Err(err) => return err.into_response(),
    };
    let mut path_params = Map::new();
    if let Ok(params) = RawPathParams::from_request_parts(&mut parts, &app).await {
        for (key, value) in &params {
            path_params.insert(key.to_string(), Value::String(value.to_string()));
        }
    }
    // a multipart body takes its share of the memory for uploads as it arrives, and its turn
    // to write once it has (see `http_policy::heavy_turn`)
    let gate = parts
        .extensions
        .get::<crate::http_policy::WriteGate>()
        .cloned();
    let budget = gate
        .as_ref()
        .and(
            parts
                .extensions
                .get::<crate::records::files::UploadLimitMb>(),
        )
        .map(|limit| crate::records::files::UploadBudget::share(limit.0));
    let body = match &budget {
        Some(share) => share.follow(body),
        None => body,
    };
    let bytes = match axum::body::to_bytes(body, MAX_ROUTE_BODY).await {
        Ok(bytes) => bytes,
        Err(err) => return route_body_error(&err).into_response(),
    };
    if let Some(gate) = &gate
        && let Err(err) = gate.take_turn().await
    {
        return err.into_response();
    }
    let (body, uploads) = match read_body(&parts, bytes).await {
        Ok(read) => read,
        Err(err) => return err.into_response(),
    };
    let mut files: Map<String, Value> = Map::new();
    let mut tokens = Vec::with_capacity(uploads.len());
    for upload in uploads {
        let token = crate::ids::random_id(24);
        let list = files
            .entry(upload.key.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(list) = list {
            list.push(json!({
                "_upload": token,
                "name": upload.original_name,
                "originalName": upload.original_name,
                "size": upload.data.len(),
            }));
        }
        tokens.push((token, upload));
    }
    let mut event = request_event_json(&parts, &auth, body, path_params);
    event["requestInfo"]["files"] = Value::Object(files);
    match pool.run_with(index, event, None, tokens).await {
        Ok(state) => {
            response_from(&state["response"]).unwrap_or_else(|| StatusCode::OK.into_response())
        }
        Err(err) => err.into_response(),
    }
}

/// The answer for a body a route or a `routerUse` handler couldn't read.
fn route_body_error(error: &axum::Error) -> ApiError {
    // too slow, or no room for it: anything else is its size
    let answer = crate::records::files::body_error(error, "");
    if answer.status == StatusCode::BAD_REQUEST {
        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "Request entity too large.")
    } else {
        answer
    }
}

/// A request's body for a handler: JSON, a form, or multipart (values and uploads).
async fn read_body(
    parts: &axum::http::request::Parts,
    bytes: axum::body::Bytes,
) -> Result<(Value, Vec<Upload>), ApiError> {
    let content_type = parts
        .headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if bytes.is_empty() {
        return Ok((Value::Object(Map::new()), Vec::new()));
    }
    if content_type.starts_with("application/json") {
        return serde_json::from_slice(&bytes)
            .map(|body| (body, Vec::new()))
            .map_err(|_| ApiError::bad_request("Invalid JSON body."));
    }
    if content_type.starts_with("application/x-www-form-urlencoded") {
        let body = form_urlencoded::parse(&bytes)
            .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
            .collect();
        return Ok((Value::Object(body), Vec::new()));
    }
    if content_type.starts_with("multipart/form-data") {
        let mut req = Request::new(axum::body::Body::from(bytes));
        *req.headers_mut() = parts.headers.clone();
        let body =
            <crate::records::files::RecordBody as axum::extract::FromRequest<()>>::from_request(
                req,
                &(),
            )
            .await?;
        return Ok((Value::Object(body.data), body.uploads));
    }
    Ok((Value::Object(Map::new()), Vec::new()))
}

/// The event of a request handler (`routerAdd`, `routerUse`).
fn request_event_json(
    parts: &axum::http::request::Parts,
    auth: &RequestAuth,
    body: Value,
    path_params: Map<String, Value>,
) -> Value {
    let real_ip = parts
        .extensions
        .get::<crate::guard::ClientIp>()
        .and_then(|ip| ip.0)
        .map(|ip| ip.to_string())
        .unwrap_or_default();
    let raw_query = parts.uri.query().unwrap_or_default().to_string();
    // (a repeated parameter has its first value, as in PocketBase)
    let query: Map<String, Value> = crate::extract::first_values(&raw_query)
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    let headers: Map<String, Value> = parts
        .headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str().ok().map(|v| {
                (
                    k.as_str().to_ascii_lowercase().replace('-', "_"),
                    Value::String(v.to_string()),
                )
            })
        })
        .collect();
    json!({
        "auth": auth_json(auth),
        "requestInfo": {
            "method": parts.method.as_str(),
            "context": crate::filter::RequestContext::Default.as_str(),
            "path": parts.uri.path(),
            "rawQuery": raw_query,
            "query": query,
            "headers": headers,
            "body": body,
            "pathParams": path_params,
            "realIP": real_ip,
            "files": {},
        },
    })
}

/// Whether a request's body may hold a secret that hooks must not see: the offline identity
/// of a backup restore (`/api/backups/{key}/restore`). It streams through unread, and
/// `e.requestInfo().body` is empty.
fn holds_secret(path: &str) -> bool {
    let mut back = path.trim_end_matches('/').rsplit('/');
    matches!(
        (back.next(), back.next(), back.next(), back.next()),
        (Some("restore"), Some(_), Some("backups"), Some("api"))
    )
}

/// A `routerUse` handler around the rest of the request. JSON and form bodies (up to the
/// routes' limit) are read for `e.requestInfo()` and passed on; other bodies (uploads)
/// stream through unread.
async fn middleware(
    pool: Pool,
    index: usize,
    mut e: RequestEvent,
    next: Next<RequestEvent>,
) -> HookResult<RequestEvent> {
    let Some(req) = e.request.take() else {
        return next.run(e).await;
    };
    let (parts, body) = req.into_parts();
    let content_type = parts
        .headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let readable = (content_type.starts_with("application/json")
        || content_type.starts_with("application/x-www-form-urlencoded"))
        && !holds_secret(parts.uri.path());
    let (body_json, body) = if readable {
        let bytes = axum::body::to_bytes(body, MAX_ROUTE_BODY)
            .await
            .map_err(|e| route_body_error(&e))?;
        let json = match read_body(&parts, bytes.clone()).await {
            Ok((json, _)) => json,
            Err(_) => Value::Object(Map::new()), // the route reports invalid bodies
        };
        (json, axum::body::Body::from(bytes))
    } else {
        (Value::Object(Map::new()), body)
    };
    let event = request_event_json(&parts, &e.auth, body_json, Map::new());
    e.request = Some(Request::from_parts(parts, body));
    // what is left of the event when `next` fails and the handler recovers from it
    let rebuilt = RequestEvent {
        core: e.core.clone(),
        auth: e.auth.clone(),
        request: None,
        response: None,
    };

    let slot = Arc::new(Mutex::new(Some(e)));
    let next_fn: NextFn = {
        let slot = slot.clone();
        Box::new(move |_| {
            Box::pin(async move {
                let e = slot.lock().expect("event lock").take().expect("event");
                let e = next.run(e).await?;
                // an error the rest of the request answered with is one of `next`
                let error = e.response.as_ref().and_then(|response| {
                    let info = response.extensions().get::<ErrorInfo>()?;
                    Some(json!({
                        "status": response.status().as_u16(),
                        "message": info.message,
                        "data": info.data,
                    }))
                });
                *slot.lock().expect("event lock") = Some(e);
                Ok(json!({ "error": error }))
            })
        })
    };
    let state = pool.run(index, event, Some(next_fn)).await?;
    let mut e = slot.lock().expect("event lock").take().unwrap_or(rebuilt);
    // the handler's own response wins; else the rest of the chain's, with its headers
    if let Some(response) = response_from(&state["response"]) {
        e.response = Some(response);
    } else if let (Some(response), Value::Object(headers)) = (&mut e.response, &state["headers"]) {
        for (name, v) in headers {
            if let (Ok(name), Some(Ok(v))) = (
                HeaderName::from_bytes(name.as_bytes()),
                v.as_str().map(HeaderValue::from_str),
            ) {
                response.headers_mut().insert(name, v);
            }
        }
    }
    e.request = None;
    Ok(e)
}

/// How often the hooks directory is checked for changes.
const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// Most entries looked at in the hooks directory (a guard against huge trees).
const WATCH_MAX_ENTRIES: usize = 10_000;

/// A fingerprint of the hooks directory: every file's path, size and modification time
/// (`node_modules` and hidden entries left out). Empty when the directory doesn't exist.
fn fingerprint(dir: &Path) -> Vec<(PathBuf, u64, Option<std::time::SystemTime>)> {
    let mut out = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= WATCH_MAX_ENTRIES {
                return out;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                pending.push(entry.path());
            } else {
                out.push((entry.path(), meta.len(), meta.modified().ok()));
            }
        }
    }
    out.sort();
    out
}

type Fingerprint = Vec<(PathBuf, u64, Option<std::time::SystemTime>)>;

async fn read_fingerprint(dir: PathBuf) -> Fingerprint {
    tokio::task::spawn_blocking(move || fingerprint(&dir))
        .await
        .unwrap_or_default()
}

/// The files in `dir` once they differ from `seen` (and have stopped changing for a moment).
async fn changed_from(dir: &Path, seen: &Fingerprint) -> Fingerprint {
    loop {
        tokio::time::sleep(WATCH_INTERVAL).await;
        let mut current = read_fingerprint(dir.to_path_buf()).await;
        if current == *seen {
            continue;
        }
        // editors write in several steps: wait until it settles
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let next = read_fingerprint(dir.to_path_buf()).await;
            if next == current {
                return current;
            }
            current = next;
        }
    }
}

/// Resolves once the files in `dir` change (and have stopped changing for a moment).
pub async fn changed(dir: PathBuf) {
    let seen = read_fingerprint(dir.clone()).await;
    changed_from(&dir, &seen).await;
}

/// Resolves once the files in `dir` have changed into ones `check` accepts. A change it
/// refuses is logged and the files are watched on, so that what runs stays.
pub(crate) async fn changed_and_loads<F, Fut>(dir: PathBuf, check: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let mut seen = read_fingerprint(dir.clone()).await;
    loop {
        seen = changed_from(&dir, &seen).await;
        match check().await {
            // (files written while they were checked are checked too)
            Ok(()) if read_fingerprint(dir.clone()).await == seen => return,
            Ok(()) => {}
            Err(err) => tracing::error!(
                error = %format!("{err:#}"),
                "the changed hook files don't load: the hooks loaded before keep running"
            ),
        }
    }
}

/// Whether the hook files as they are now would start: they are loaded into runtimes and a
/// router of their own, next to the program's `routes`, which are then dropped.
pub(crate) async fn check(
    loaded: &Loaded,
    routes: axum::Router<Arc<App>>,
    project: Option<&str>,
) -> anyhow::Result<()> {
    let mut extensions = Extensions {
        routes,
        ..Default::default()
    };
    let hooks = HooksConfig {
        pool_size: 1,
        ..loaded.effective.hooks.clone()
    };
    load(&hooks, &mut extensions).await?;
    let app = match project {
        Some(name) => App::for_project(name, loaded.clone(), extensions, None)?,
        None => App::with_extensions(loaded.clone(), None, extensions)?,
    };
    crate::server::try_router(app)
        .map(drop)
        .map_err(|clash| anyhow::anyhow!("routerAdd: {clash}"))
}

/// Whether `path` is inside the hooks directory.
fn inside(dir: &Path, path: &Path) -> bool {
    crate::fsutil::is_within(path, dir)
}

#[cfg(test)]
mod tests {
    /// A runtime waiting with no time limit doesn't stop one with a limit from waiting, and
    /// stopping when its time is up (with a lock held while waiting, an extra runtime never
    /// got to wait, so never stopped).
    #[test]
    fn extra_runtimes_stop_while_others_wait() {
        let queue = Arc::new(Queue::<u32>::new());
        let base = {
            let queue = queue.clone();
            std::thread::spawn(move || queue.pop(None))
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        let started = std::time::Instant::now();
        let extra = {
            let queue = queue.clone();
            std::thread::spawn(move || queue.pop(Some(std::time::Duration::from_millis(100))))
        };
        assert_eq!(extra.join().unwrap(), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        // the waiting one still gets the next job, and jobs left when the pool goes are run
        queue.push(7).unwrap();
        assert_eq!(base.join().unwrap(), Some(7));
        queue.push(8).unwrap();
        queue.close();
        assert_eq!(queue.pop(None), Some(8));
        assert_eq!(queue.pop(None), None);
        assert_eq!(queue.push(9), Err(9));
    }
    use super::*;

    #[test]
    fn restore_bodies_are_kept_from_hooks() {
        for secret in [
            "/api/backups/a.zip/restore",
            "/api/backups/a.zip/restore/",
            "/p/shop/api/backups/a.zip/restore",
        ] {
            assert!(holds_secret(secret), "{secret}");
        }
        for open in [
            "/api/backups",
            "/api/backups/upload",
            "/api/collections/backups/records/restore",
            "/api/restore",
        ] {
            assert!(!holds_secret(open), "{open}");
        }
    }

    /// A job that may not start yet waits, and a deeper one goes ahead of it; a finished job
    /// makes room.
    #[test]
    fn jobs_start_only_with_room_for_their_depth() {
        let queue = Queue::<usize>::new(); // the jobs are their depths
        let admit = |depth: &usize, busy: usize| busy < 2 + *depth; // room: 2 for depth 0, 3 for 1
        for depth in [0, 0, 0, 1] {
            queue.push(depth).unwrap();
        }
        assert_eq!(queue.pop_if(None, admit), Some(0));
        assert_eq!(queue.pop_if(None, admit), Some(0));
        // two are busy: the third depth-0 job waits, the depth-1 one starts
        assert_eq!(queue.pop_if(None, admit), Some(1));
        assert_eq!(queue.busy(), 3);
        assert_eq!(
            queue.pop_if(Some(std::time::Duration::from_millis(50)), admit),
            None
        );
        queue.finished();
        assert_eq!(queue.busy(), 2);
        // still no room for depth 0 (2 busy), until another one finishes
        assert_eq!(
            queue.pop_if(Some(std::time::Duration::from_millis(50)), admit),
            None
        );
        queue.finished();
        assert_eq!(queue.pop_if(None, admit), Some(0));
    }

    #[test]
    fn paths() {
        assert_eq!(axum_path("/hello/{name}").unwrap(), "/hello/{name}");
        assert_eq!(axum_path("/files/{path...}").unwrap(), "/files/{*path}");
        assert!(axum_path("hello").is_err());
    }

    #[test]
    fn envelopes() {
        assert_eq!(from_envelope(&envelope(Ok(json!(1)))).unwrap(), json!(1));
        let err =
            from_envelope(r#"{"err":{"status":404,"message":"no","data":{"a":1}}}"#).unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
        assert_eq!(err.data["a"], 1);
        // a status that isn't an error becomes a 400
        let err = from_envelope(r#"{"err":{"status":200,"message":"x"}}"#).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }
}
