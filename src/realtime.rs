//! Realtime: record change events delivered over Server-Sent Events, compatible with
//! PocketBase's `/api/realtime` protocol and SDKs.
//!
//! Record changes are written to an outbox (`_slonbase.events`) and announced with
//! `pg_notify` by a trigger on each collection table (`migrations/0010_realtime_triggers.sql`),
//! in the transaction of the change, so changes made outside the API (SQL, other programs)
//! are delivered too, and rolled-back changes never are. Every
//! instance listens on the [cluster bus](crate::cluster), so subscribers get changes made
//! through any instance. The same bus tells instances to reload collections and settings.
//!
//! Access is checked per subscriber with the collection's `listRule` (for `collection/*`
//! topics) or `viewRule` (for `collection/{id}` topics), evaluated in one SQL query per
//! event against the event's record values (which also works for deleted records).

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::extract::Query;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::{HeaderMap, Method};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use deadpool_postgres::GenericClient;
use futures_util::stream;
use serde_json::{Value, json};
use tokio::sync::mpsc;

mod resume;

use resume::{Database, Position, Taken};

use crate::app::App;
use crate::auth::RequestAuth;
use crate::cluster::{self, Message as ClusterMessage};
use crate::collections::model::{Collection, RuleAction, Storage};
use crate::collections::store;
use crate::config::DatabaseConfig;
use crate::core::{Accept, Core};
use crate::db::TextQuery;
use crate::error::ApiError;
use crate::extract::JsonObject;
use crate::filter::{Params, RequestContext, RequestInfo, Scope, quote_ident, to_sql};
use crate::hooks::{self, DataEvent};
use crate::records::access::{email_visible_sql, rule_sql};
use crate::records::store::{ALIAS, record_json, visible_fields};
use crate::records::values::{self, Values};
use crate::settings::Settings;
use crate::{db, ids, scheduler};

const CLIENT_BUFFER: usize = 512;
/// The most bytes of events that wait for one client (one event is taken whatever its size).
const CLIENT_BUFFER_BYTES: usize = 32 << 20;

const MAX_SUBSCRIPTIONS: usize = 1000;
const MAX_TOPIC_LENGTH: usize = 2500;
/// Conditions evaluated per access check query.
const CHECK_CHUNK: usize = 50;
/// How long a step of the delivery that fails for want of the database is tried again before
/// the subscribers concerned are disconnected. Well below the time events are kept, as the
/// events behind it wait meanwhile.
const DELIVERY_RETRY_FOR: Duration = Duration::from_secs(30);
/// How long the checks of one client alone may take for one event before its stream is ended.
/// Each is bounded by the statement timeout, but a client with many subscriptions has many, made
/// one after another: without this, its filters could hold delivery until events are pruned.
const CLIENT_CHECK_LIMIT: Duration = Duration::from_secs(30);
/// The topic of OAuth2 redirects (the SDKs' popup sign-in flow).
pub const OAUTH2_TOPIC: &str = "@oauth2";

/// The event that only tells a resumable stream where it is (see [`resume`]).
const POSITION_EVENT: &str = "PB_POSITION";
/// How often it is told, so that a quiet stream's position doesn't grow old.
const POSITION_EVERY: Duration = Duration::from_secs(30);
/// Replays of missed events made at once, each one event at a time, so that they leave most of
/// the delivery's database slots to live events.
const REPLAYS: usize = 2;
/// The longest the missed events may take to be made ready, the wait for a turn included (less
/// than a forwarded request is waited for).
const REPLAY_FOR: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------
// outbox

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Create,
    Update,
    Delete,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Action::Create => "create",
            Action::Update => "update",
            Action::Delete => "delete",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "create" => Some(Action::Create),
            "update" => Some(Action::Update),
            "delete" => Some(Action::Delete),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// clients and subscriptions

#[derive(Debug, Clone)]
struct Topic {
    /// The subscription as sent by the client (also the SSE event name).
    raw: String,
    collection: String,
    /// `None` for collection-wide topics.
    record_id: Option<String>,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    /// What had committed when the client subscribed: its events aren't sent to this topic.
    /// (The delivery of a write lags its commit, so a new topic would otherwise get it.)
    since: Snapshot,
}

/// A `pg_snapshot` (`xmin:xmax:xip,...`): which transactions had committed when it was taken.
/// The default one had seen none.
#[derive(Debug, Clone, Default)]
struct Snapshot {
    xmax: u64,
    /// The transactions below `xmax` that were still running.
    running: Arc<[u64]>,
}

impl Snapshot {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split(':').skip(1);
        let xmax = parts.next()?.parse().ok()?;
        let running = parts
            .next()?
            .split(',')
            .filter(|x| !x.is_empty())
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        Some(Self { xmax, running })
    }

    /// Whether the committed transaction `xid` had committed when the snapshot was taken.
    fn saw(&self, xid: u64) -> bool {
        xid < self.xmax && !self.running.contains(&xid)
    }
}

impl Topic {
    fn parse(raw: &str) -> Option<Self> {
        let (path, query_string) = raw.split_once('?').unwrap_or((raw, ""));
        let (collection, record_id) = match path.split_once('/') {
            Some((c, "*")) => (c, None),
            Some((c, id)) if !id.is_empty() && !id.contains('/') => (c, Some(id.to_string())),
            Some(_) => return None,
            None => (path, None),
        };
        if collection.is_empty() {
            return None;
        }

        let mut query = HashMap::new();
        let mut headers = HashMap::new();
        for (key, value) in form_urlencoded::parse(query_string.as_bytes()) {
            if key != "options" {
                continue;
            }
            let options: Value = serde_json::from_str(&value).ok()?;
            // (in the order the subscription gives them)
            let pairs = |v: Option<&Value>| -> Vec<(String, String)> {
                v.and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .map(|(k, v)| {
                        let v = match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        (k.clone(), v)
                    })
                    .collect()
            };
            query = pairs(options.get("query")).into_iter().collect();
            // two names that normalize alike (`X-Pass` and `x_pass`) always leave the last one,
            // so that equal subscriptions have equal headers
            headers = pairs(options.get("headers"))
                .into_iter()
                .map(|(k, v)| (k.to_ascii_lowercase().replace('-', "_"), v))
                .collect();
        }

        Some(Self {
            raw: raw.to_string(),
            collection: collection.to_string(),
            record_id,
            query,
            headers,
            since: Snapshot::default(),
        })
    }
}

#[derive(Clone)]
struct Message {
    event: String,
    data: String,
    id: Id,
    /// Only says where the stream is: no message hook sees it, and it doesn't put off the idle
    /// timeout.
    mark: bool,
}

impl Message {
    fn new(event: impl Into<String>, data: String) -> Self {
        Self {
            event: event.into(),
            data,
            id: Id::Client,
            mark: false,
        }
    }
}

/// The SSE `id` of a message.
#[derive(Clone)]
enum Id {
    /// The client's id, as PocketBase sends it.
    Client,
    /// Where a resumable stream can go on from.
    Position(String),
    /// None, so that the last position a resumable stream got stays its last one.
    Nothing,
}

/// What waits to be written to a client's stream: at most [`CLIENT_BUFFER`] events of
/// [`CLIENT_BUFFER_BYTES`] in all. The sender can let them go while the stream isn't read,
/// which a channel's can't.
mod outbox {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use tokio::sync::Notify;

    use super::{CLIENT_BUFFER, CLIENT_BUFFER_BYTES, Message};

    #[derive(Default)]
    struct Queue {
        state: Mutex<State>,
        ready: Notify,
    }

    #[derive(Default)]
    struct State {
        messages: VecDeque<Message>,
        bytes: usize,
        /// No more messages are taken: one of the two ends is gone.
        closed: bool,
    }

    pub(super) struct Sender(Arc<Queue>);

    pub(super) struct Receiver<T> {
        queue: Arc<Queue>,
        /// Held for as long as the stream is.
        _held: T,
    }

    pub(super) fn channel<T>(held: T) -> (Sender, Receiver<T>) {
        let queue = Arc::new(Queue::default());
        let receiver = Receiver {
            queue: queue.clone(),
            _held: held,
        };
        (Sender(queue), receiver)
    }

    pub(super) fn size(message: &Message) -> usize {
        message.event.len() + message.data.len()
    }

    impl Sender {
        /// Adds a message: false when there is no room, or nobody to read it.
        pub(super) fn push(&self, message: Message) -> bool {
            let mut state = self.0.state.lock().expect("outbox lock");
            let full = state.messages.len() >= CLIENT_BUFFER
                || (!state.messages.is_empty()
                    && state.bytes + size(&message) > CLIENT_BUFFER_BYTES);
            if state.closed || full {
                return false;
            }
            state.bytes += size(&message);
            state.messages.push_back(message);
            drop(state);
            self.0.ready.notify_one();
            true
        }

        /// Ends the stream without what waits for it.
        pub(super) fn discard(&self) {
            let mut state = self.0.state.lock().expect("outbox lock");
            state.closed = true;
            state.bytes = 0;
            state.messages = VecDeque::new();
            drop(state);
            self.0.ready.notify_one();
        }
    }

    impl Drop for Sender {
        /// The stream ends once it has read what waits.
        fn drop(&mut self) {
            self.0.state.lock().expect("outbox lock").closed = true;
            self.0.ready.notify_one();
        }
    }

    impl<T> Receiver<T> {
        /// The next message, or `None` when no more will come.
        pub(super) async fn recv(&mut self) -> Option<Message> {
            loop {
                {
                    let mut state = self.queue.state.lock().expect("outbox lock");
                    if let Some(message) = state.messages.pop_front() {
                        state.bytes -= size(&message);
                        return Some(message);
                    }
                    if state.closed {
                        return None;
                    }
                }
                // (a message added since the look above left a permit)
                self.queue.ready.notified().await;
            }
        }
    }

    impl<T> Drop for Receiver<T> {
        fn drop(&mut self) {
            let mut state = self.queue.state.lock().expect("outbox lock");
            state.closed = true;
            state.messages = VecDeque::new();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn message(bytes: usize) -> Message {
            Message::new("", "x".repeat(bytes))
        }

        #[tokio::test]
        async fn what_waits_is_bounded() {
            let (sender, mut receiver) = channel(());
            // one event of any size is taken, and nothing behind one over the limit
            assert!(sender.push(message(CLIENT_BUFFER_BYTES + 1)));
            assert!(!sender.push(message(1)));
            assert!(receiver.recv().await.is_some());
            for _ in 0..CLIENT_BUFFER {
                assert!(sender.push(message(1)));
            }
            assert!(!sender.push(message(1)));
            sender.discard();
            assert!(receiver.recv().await.is_none());
        }

        #[tokio::test]
        async fn a_dropped_sender_ends_the_stream_after_what_waits() {
            let (sender, mut receiver) = channel(());
            assert!(sender.push(message(1)));
            drop(sender);
            assert!(receiver.recv().await.is_some());
            assert!(receiver.recv().await.is_none());
        }
    }
}

#[derive(Default)]
struct Subscriptions {
    /// The auth state set by the last subscribe request (`None` = guest).
    auth: Option<RequestAuth>,
    topics: Vec<Topic>,
}

struct Client {
    sender: outbox::Sender,
    subscriptions: Mutex<Subscriptions>,
    /// The `expand` of this client (with the collection) that has been refused for asking for
    /// too much for an event: later events are sent without it instead of paying for the same
    /// refusal again. Kept on the client, not on its topics, which are replaced whenever it
    /// subscribes again.
    expand_refused: Mutex<HashSet<String>>,
    /// Held while the client's subscriptions change (one change at a time).
    subscribing: tokio::sync::Mutex<()>,
    /// Set while they change: an event looking at the client waits for the change to end (see
    /// [`Client::settled`]).
    pending: std::sync::atomic::AtomicBool,
    /// Held while a check of this client's own is made, so that there is one at a time: the
    /// first that costs too much ends the stream, and those after it aren't made.
    checking: tokio::sync::Mutex<()>,
    /// Set once it has subscribed with `lastEventId`: its events carry positions.
    resumable: AtomicBool,
    /// Set when it is no longer in the hub: what it may have missed isn't known from then on,
    /// so no further position is given.
    removed: AtomicBool,
    /// Counts the changes of its subscriptions that dropped a topic.
    dropped: std::sync::atomic::AtomicU64,
    /// The messages waiting for what the client missed to be sent first (see [`Hold`]).
    held: Mutex<Option<Vec<Message>>>,
    /// Set when too many were waiting: they were sent, and what was missed won't be if it
    /// hadn't been.
    outrun: AtomicBool,
    /// Set while a request resumes the stream, from its [`Hold`] until that is released.
    replaying: AtomicBool,
    /// Set once what was missed is queued.
    replayed: AtomicBool,
    /// Set from then until the request is answered when what was missed won't be sent: the
    /// client doesn't know yet, and would take a newer position to mean it has had it all.
    unplaced: AtomicBool,
}

impl Client {
    fn new(sender: outbox::Sender) -> Self {
        Self {
            sender,
            subscriptions: Default::default(),
            expand_refused: Default::default(),
            subscribing: Default::default(),
            pending: Default::default(),
            checking: Default::default(),
            resumable: Default::default(),
            removed: Default::default(),
            dropped: Default::default(),
            held: Default::default(),
            outrun: Default::default(),
            replaying: Default::default(),
            replayed: Default::default(),
            unplaced: Default::default(),
        }
    }

    /// The message with the `id` it may have.
    fn identified(&self, mut message: Message) -> Message {
        if self.resumable.load(SeqCst)
            && (matches!(message.id, Id::Client) || self.removed.load(SeqCst))
        {
            message.id = Id::Nothing;
        }
        message
    }

    /// Sends a message, after those the client missed when they're on their way: false when
    /// there is no room for it, or nobody to read it.
    fn deliver(&self, message: Message) -> bool {
        let mut message = self.identified(message);
        let mut hold = self.held.lock().expect("held lock");
        if self.unplaced.load(SeqCst) && !unplace(&mut message) {
            return true;
        }
        let Some(held) = hold.as_mut() else {
            return self.sender.push(message);
        };
        // (half of what may wait: the other half is for the missed messages ahead of these)
        let bytes: usize = held.iter().chain([&message]).map(outbox::size).sum();
        let full = held.len() >= CLIENT_BUFFER / 2
            || (!held.is_empty() && bytes > CLIENT_BUFFER_BYTES / 2);
        if !full {
            held.push(message);
            return true;
        }
        // (more than can wait: what is missed is given up, and the stream goes on live)
        self.outrun.store(true, SeqCst);
        let mut waiting = hold.take().unwrap_or_default();
        waiting.push(message);
        if !self.replayed.load(SeqCst) {
            self.unplaced.store(true, SeqCst);
            waiting.retain_mut(unplace);
        }
        waiting.into_iter().all(|m| self.sender.push(m))
    }

    /// Waits for a change of the client's subscriptions to end, if one is under way. The change
    /// took its snapshot (what its new topics leave out) before setting them, and an event
    /// committed after that snapshot must find them set.
    async fn settled(&self) {
        if self.pending.load(std::sync::atomic::Ordering::SeqCst) {
            drop(self.subscribing.lock().await);
        }
    }
}

/// Takes a message's position from it: false for one that was only its position.
fn unplace(message: &mut Message) -> bool {
    if matches!(message.id, Id::Position(_)) {
        message.id = Id::Nothing;
    }
    !message.mark
}

/// What `server.realtime_*` limits (all 0 = off: nothing is limited unless asked).
#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    pub max_connections: usize,
    pub max_per_ip: usize,
    pub idle_timeout: u64,
    pub max_timeout: u64,
}

impl From<&crate::config::ServerConfig> for Limits {
    fn from(server: &crate::config::ServerConfig) -> Self {
        Self {
            max_connections: server.realtime_max_connections,
            max_per_ip: server.realtime_max_connections_per_ip,
            idle_timeout: server.realtime_idle_timeout_seconds,
            max_timeout: server.realtime_max_timeout_seconds,
        }
    }
}

/// The clients of an instance, with the collections their topics name.
#[derive(Default)]
struct Clients {
    all: HashMap<String, Arc<Client>>,
    /// The ids of the clients with a topic of each collection, by the collection as their topics
    /// name it, in lowercase (a name matches in any case). Changed with the topics, under the
    /// same lock, so that an event looks only at the clients that may want it.
    by_collection: HashMap<String, HashSet<String>>,
}

impl Clients {
    fn index(&mut self, id: &str, topics: &[Topic]) {
        for topic in topics {
            self.by_collection
                .entry(topic.collection.to_ascii_lowercase())
                .or_default()
                .insert(id.to_string());
        }
    }

    fn unindex(&mut self, id: &str, topics: &[Topic]) {
        for topic in topics {
            let key = topic.collection.to_ascii_lowercase();
            if let Some(ids) = self.by_collection.get_mut(&key) {
                ids.remove(id);
                if ids.is_empty() {
                    self.by_collection.remove(&key);
                }
            }
        }
    }
}

/// The connections whose stream hasn't ended, with the client's address (kept only while a
/// per-address limit is set): what the limits count. A client the hub no longer sends to is
/// among them until its connection lets the stream go.
type Open = Arc<Mutex<HashMap<String, Option<std::net::IpAddr>>>>;

/// A connection's place under the limits, given back when dropped.
struct Slot {
    open: Open,
    id: String,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.open.lock().expect("open lock").remove(&self.id);
    }
}

pub struct Hub {
    clients: Mutex<Clients>,
    open: Open,
    limits: Limits,
    /// This instance's id in `_slonbase.instances`.
    instance: String,
    /// Subscribe requests forwarded to the other instances, waiting for their answers: `true`
    /// from the one holding the client, `false` from each one that doesn't.
    forwards: Mutex<HashMap<i64, mpsc::UnboundedSender<Answer>>>,
    /// The other live instances, as of the last heartbeat.
    others: std::sync::atomic::AtomicUsize,
    /// Whether this instance told the others it started (so they count it right away).
    announced: std::sync::atomic::AtomicBool,
    /// Held to keep events from being delivered (tests, see [`Hub::hold_delivery`]).
    delivery_gate: Arc<tokio::sync::Mutex<()>>,
    /// [`DELIVERY_RETRY_FOR`], in milliseconds (shortened by tests).
    retry_for_ms: std::sync::atomic::AtomicU64,
    /// [`CLIENT_CHECK_LIMIT`], in milliseconds (shortened by tests).
    check_limit_ms: std::sync::atomic::AtomicU64,
    /// Held to keep subscriptions from being set once their snapshot is taken (tests, see
    /// [`Hub::hold_subscribing`]).
    subscribe_gate: Arc<tokio::sync::Mutex<()>>,
    /// [`POSITION_EVERY`], in milliseconds (shortened by tests).
    position_ms: std::sync::atomic::AtomicU64,
    /// Turns at replaying missed events (see [`REPLAYS`]).
    replays: Arc<tokio::sync::Semaphore>,
    /// Held to keep the missed events from being sent once they are ready (tests, see
    /// [`Hub::hold_replaying`]).
    replay_gate: tokio::sync::Mutex<()>,
    /// The database the poller last read from.
    database: Mutex<Arc<Database>>,
    /// The queries delivery may run at once, whatever the events in flight (see
    /// [`Hub::delivery_slot`]).
    delivery_slots: Arc<tokio::sync::Semaphore>,
    /// Wakes the poller reading new events (a write here, or a notice from elsewhere).
    poll: Arc<tokio::sync::Notify>,
    /// Wakes what turns changes into runs of automations (see [`crate::events`]).
    pub(crate) dispatch: Arc<tokio::sync::Notify>,
    /// Wakes the task telling the other instances that this one wrote.
    announce: Arc<tokio::sync::Notify>,
    /// Ends the listener and closes its connection (the core is being stopped).
    stop_listening: Arc<tokio::sync::Notify>,
    /// The self-test of the notification path (see [`check_sync`]): the last ping sent and the
    /// last one received back, and the verdict.
    ping_sent: std::sync::atomic::AtomicU64,
    /// The task that reads the settings again until it can (see [`keep_reloading_settings`]).
    settings_retry: Retry,
    ping_seen: std::sync::atomic::AtomicU64,
    sync: std::sync::atomic::AtomicU8,
    /// Set while the listener has no connection.
    disconnected: std::sync::atomic::AtomicBool,
    /// Self-tests failed in a row, how often that replaced the listener's connection without
    /// helping, and what asks for that.
    failed_tests: std::sync::atomic::AtomicU32,
    patience: std::sync::atomic::AtomicU32,
    silent: Arc<tokio::sync::Notify>,
}

/// The verdict of the notification self-test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncState {
    /// Not tested yet.
    Unknown,
    /// This instance receives the notifications it sends through the database.
    Working,
    /// It doesn't: changes made through other instances don't reach it (and the other way round).
    Broken,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            clients: Mutex::default(),
            open: Default::default(),
            limits: Limits::default(),
            instance: ids::random_id(15),
            forwards: Mutex::default(),
            others: Default::default(),
            announced: Default::default(),
            delivery_gate: Default::default(),
            retry_for_ms: std::sync::atomic::AtomicU64::new(DELIVERY_RETRY_FOR.as_millis() as u64),
            check_limit_ms: std::sync::atomic::AtomicU64::new(CLIENT_CHECK_LIMIT.as_millis() as u64),
            subscribe_gate: Default::default(),
            position_ms: std::sync::atomic::AtomicU64::new(POSITION_EVERY.as_millis() as u64),
            replays: Arc::new(tokio::sync::Semaphore::new(REPLAYS)),
            replay_gate: Default::default(),
            database: Default::default(),
            delivery_slots: Arc::new(tokio::sync::Semaphore::new(DELIVERY_QUERIES)),
            poll: Default::default(),
            dispatch: Default::default(),
            announce: Default::default(),
            stop_listening: Default::default(),
            ping_sent: Default::default(),
            settings_retry: Default::default(),
            ping_seen: Default::default(),
            sync: Default::default(),
            disconnected: Default::default(),
            failed_tests: Default::default(),
            patience: Default::default(),
            silent: Default::default(),
        }
    }
}

/// Something was written through this instance's connections (which don't NOTIFY from the
/// triggers), where nothing says: every total is stale, new events are to be read here, and
/// the other instances are told, once for all the writes of the next few milliseconds.
pub fn written(core: &Core) {
    core.counts.changed();
    wake(core);
}

/// [`written`], of the collections with these ids only: the totals of the others stay.
pub fn written_to<'a>(core: &Core, collections: impl IntoIterator<Item = &'a str>) {
    for id in collections {
        core.counts.changed_in(id);
    }
    wake(core);
}

fn wake(core: &Core) {
    core.realtime.poll.notify_one();
    core.realtime.dispatch.notify_one();
    core.realtime.announce.notify_one();
}

impl Hub {
    pub fn with_limits(limits: Limits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// A transaction committed that may have written records without saying so (SQL run in
    /// it): the reader here looks now, and the other instances are told (both coalesce, and the
    /// totals go stale only if events turn up).
    pub(crate) fn maybe_written(&self) {
        self.poll.notify_one();
        self.dispatch.notify_one();
        self.announce.notify_one();
    }

    /// Adds a client, unless a limit (`server.realtime_max_connections` and
    /// `..._per_ip`) is reached; the check and the insert are one step, so concurrent
    /// connections can't pass it together.
    fn register(
        &self,
        id: &str,
        ip: Option<std::net::IpAddr>,
    ) -> Result<outbox::Receiver<Slot>, ApiError> {
        let mut clients = self.clients.lock().expect("hub lock");
        let mut open = self.open.lock().expect("open lock");
        let limits = &self.limits;
        let busy = (limits.max_connections > 0 && open.len() >= limits.max_connections)
            || (limits.max_per_ip > 0
                && ip.is_some_and(|ip| {
                    open.values().filter(|of| **of == Some(ip)).count() >= limits.max_per_ip
                }));
        if busy {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many realtime connections.",
            ));
        }
        open.insert(id.to_string(), ip.filter(|_| limits.max_per_ip > 0));
        let slot = Slot {
            open: self.open.clone(),
            id: id.to_string(),
        };
        let (sender, receiver) = outbox::channel(slot);
        clients
            .all
            .insert(id.to_string(), Arc::new(Client::new(sender)));
        Ok(receiver)
    }

    fn remove(&self, id: &str) {
        let mut clients = self.clients.lock().expect("hub lock");
        if let Some(client) = clients.all.remove(id) {
            client.removed.store(true, SeqCst);
            let subscriptions = client.subscriptions.lock().expect("subscriptions lock");
            clients.unindex(id, &subscriptions.topics);
        }
    }

    fn get(&self, id: &str) -> Option<Arc<Client>> {
        self.clients.lock().expect("hub lock").all.get(id).cloned()
    }

    /// Changes a client's subscriptions, and the index of what they name with them.
    fn update_subscriptions<T>(
        &self,
        id: &str,
        client: &Arc<Client>,
        change: impl FnOnce(&mut Subscriptions) -> T,
    ) -> T {
        let mut clients = self.clients.lock().expect("hub lock");
        let mut subscriptions = client.subscriptions.lock().expect("subscriptions lock");
        // (a client that is gone is not indexed again)
        let held = clients
            .all
            .get(id)
            .is_some_and(|held| Arc::ptr_eq(held, client));
        if held {
            clients.unindex(id, &subscriptions.topics);
        }
        let changed = change(&mut subscriptions);
        if held {
            clients.index(id, &subscriptions.topics);
        }
        changed
    }

    /// Indexes a client under the collections of topics it is about to have, so that an event
    /// committed from now on finds it (and waits for the topics, see [`Client::settled`]).
    fn index_ahead(&self, id: &str, client: &Arc<Client>, topics: &[Topic]) {
        let mut clients = self.clients.lock().expect("hub lock");
        if clients
            .all
            .get(id)
            .is_some_and(|held| Arc::ptr_eq(held, client))
        {
            clients.index(id, topics);
        }
    }

    /// Indexes a client under the collections of the topics it has again, forgetting those it
    /// was indexed under ahead of a change that didn't set them.
    fn settle(&self, id: &str, client: &Arc<Client>, ahead: &[Topic]) {
        let mut clients = self.clients.lock().expect("hub lock");
        let subscriptions = client.subscriptions.lock().expect("subscriptions lock");
        clients.unindex(id, ahead);
        if clients
            .all
            .get(id)
            .is_some_and(|held| Arc::ptr_eq(held, client))
        {
            clients.index(id, &subscriptions.topics);
        }
    }

    /// The clients with a topic naming one of `collections` (ids or names; they may have none
    /// of them any more by the time their topics are read).
    fn subscribed_to(&self, collections: &[&str]) -> Vec<(String, Arc<Client>)> {
        let clients = self.clients.lock().expect("hub lock");
        let mut ids: Vec<&String> = collections
            .iter()
            .filter_map(|c| clients.by_collection.get(&c.to_ascii_lowercase()))
            .flatten()
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids.into_iter()
            .filter_map(|id| Some((id.clone(), clients.all.get(id)?.clone())))
            .collect()
    }

    /// Waits for a turn to run a delivery query: delivery takes at most [`DELIVERY_QUERIES`]
    /// pooled connections at once, so that the API keeps the rest.
    async fn delivery_slot(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.delivery_slots
            .acquire()
            .await
            .expect("the delivery semaphore is never closed")
    }

    fn database(&self) -> Arc<Database> {
        self.database.lock().expect("database lock").clone()
    }

    /// [`DELIVERY_RETRY_FOR`], unless a test shortened it.
    fn retry_for(&self) -> Duration {
        Duration::from_millis(self.retry_for_ms.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Counts the time a check made for this target's client alone took, and ends the
    /// client's stream once its checks of this event have taken [`CLIENT_CHECK_LIMIT`].
    fn charge(&self, target: &Target, took: Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        let took = took.as_millis() as u64;
        let spent = target.spent.fetch_add(took, Relaxed) + took;
        if spent > self.check_limit_ms.load(Relaxed)
            && !target.given_up()
            && self.get(&target.client_id).is_some()
        {
            // (not the whole topic: its options may carry credentials)
            tracing::warn!(
                client_id = %target.client_id,
                collection = %target.topic.collection,
                "a client's realtime checks took too long: its stream is ended, or not resumed"
            );
            target.lose(self);
        }
    }

    /// Shortens [`CLIENT_CHECK_LIMIT`]. Public for the integration tests.
    #[doc(hidden)]
    pub fn set_client_check_limit(&self, limit: Duration) {
        self.check_limit_ms.store(
            limit.as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Shortens [`DELIVERY_RETRY_FOR`]. Public for the integration tests.
    #[doc(hidden)]
    pub fn set_delivery_retry(&self, retry_for: Duration) {
        self.retry_for_ms.store(
            retry_for.as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Shortens [`POSITION_EVERY`]. Public for the integration tests.
    #[doc(hidden)]
    pub fn set_position_interval(&self, every: Duration) {
        self.position_ms.store(every.as_millis() as u64, SeqCst);
        // (the poller may be asleep for longer than the new interval)
        self.poll.notify_one();
    }

    /// Keeps missed events from being sent until dropped, so a test can have things happen
    /// while a stream is resumed. Public for the integration tests.
    #[doc(hidden)]
    pub async fn hold_replaying(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.replay_gate.lock().await
    }

    /// Takes every turn there is to make a replay, until dropped. Public for the integration
    /// tests.
    #[doc(hidden)]
    pub async fn hold_replay_turns(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let all = self.replays.clone().acquire_many_owned(REPLAYS as u32);
        all.await.ok()
    }

    fn position_every(&self) -> Duration {
        Duration::from_millis(self.position_ms.load(SeqCst))
    }

    /// Disconnects every client because events they subscribed to may be lost: they reconnect
    /// and load their data again.
    fn disconnect_after_loss(&self, why: &str) {
        if self.client_count() > 0 {
            tracing::warn!("{why}: disconnecting the realtime clients, so that they reload");
            self.disconnect_all();
        }
    }

    /// Disconnects every client (their streams end).
    pub fn disconnect_all(&self) {
        let mut clients = self.clients.lock().expect("hub lock");
        for client in clients.all.values() {
            client.removed.store(true, SeqCst);
        }
        clients.all.clear();
        clients.by_collection.clear();
    }

    /// Ends the listener now, closing its connection, instead of when it next notices that
    /// the core is gone (a project being deleted: its database can't be dropped while a
    /// connection to it is open).
    pub(crate) fn stop_listening(&self) {
        self.stop_listening.notify_one();
    }

    /// How many other instances share the database (as of the last heartbeat, at most 20
    /// seconds old).
    /// This instance's id (as in `_slonbase.instances`).
    pub fn instance_id(&self) -> &str {
        &self.instance
    }

    pub fn other_instances(&self) -> usize {
        self.others.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn set_listening(&self, listening: bool) {
        self.disconnected
            .store(!listening, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the listener has no connection (never, before its first attempt has ended).
    pub(crate) fn disconnected(&self) -> bool {
        self.disconnected.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether this instance gets back the notifications it sends (see [`check_sync`]):
    /// broken too while it can't listen at all.
    pub fn sync_state(&self) -> SyncState {
        if self.disconnected() {
            return SyncState::Broken;
        }
        match self.sync.load(std::sync::atomic::Ordering::Relaxed) {
            1 => SyncState::Working,
            2 => SyncState::Broken,
            _ => SyncState::Unknown,
        }
    }

    /// Keeps events from being delivered until the guard is dropped, so a test can act between a
    /// write and its delivery.
    #[doc(hidden)]
    pub async fn hold_delivery(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.delivery_gate.clone().lock_owned().await
    }

    /// Keeps subscriptions from being set, once their snapshot is taken, until the guard is
    /// dropped, so a test can commit between the two.
    #[doc(hidden)]
    pub async fn hold_subscribing(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.subscribe_gate.clone().lock_owned().await
    }

    /// Takes every turn delivery has at the database until the guard is dropped, so a test can
    /// make delivery wait for one.
    #[doc(hidden)]
    pub async fn hold_delivery_queries(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.delivery_slots
            .clone()
            .acquire_many_owned(DELIVERY_QUERIES as u32)
            .await
            .expect("the delivery semaphore is never closed")
    }

    pub fn client_count(&self) -> usize {
        self.clients.lock().expect("hub lock").all.len()
    }
}

/// Removes the client from the hub when its SSE stream is dropped (disconnect).
struct ClientGuard {
    hub: Weak<Core>,
    id: String,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        if let Some(core) = self.hub.upgrade() {
            core.realtime.remove(&self.id);
            tracing::debug!(client = %self.id, "realtime client disconnected");
        }
    }
}

/// `GET /api/realtime`: opens the event stream. The first event is `PB_CONNECT`
/// with the client id used to set subscriptions.
pub async fn connect(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    Query(query): Query<HashMap<String, String>>,
    parts: axum::http::request::Parts,
) -> Result<Response, ApiError> {
    let headers = &parts.headers;
    let core = app.core()?;
    let id = ids::random_id(40);
    let ip = if core.realtime.limits.max_per_ip > 0 {
        crate::ip::user_ip(
            headers,
            crate::ip::remote_ip(&parts.extensions),
            &core.settings().trusted_proxy,
        )
    } else {
        None
    };
    let limits = core.realtime.limits;
    let nanos_of = |seconds: u64| serde_json::Value::from(seconds.saturating_mul(1_000_000_000));
    let request = Arc::new(crate::records::api::request_info(
        &Method::GET,
        &query,
        headers,
        None,
        &auth,
        &core.registry(),
    ));
    let opened: Arc<Mutex<Option<outbox::Receiver<Slot>>>> = Default::default();
    let e = DataEvent {
        core: core.clone(),
        collection: None,
        auth,
        request: Some(request.clone()),
        data: hooks::data([
            ("client", client_json(&id, &[], None)),
            ("idleTimeout", nanos_of(limits.idle_timeout)),
            ("maxTimeout", nanos_of(limits.max_timeout)),
        ]),
        response: None,
    };
    let result = {
        let (opened, core, id) = (opened.clone(), core.clone(), id.clone());
        core.hooks
            .clone()
            .on_realtime_connect_request
            .trigger(None, e, move |e| async move {
                *opened.lock().expect("connect lock") = Some(core.realtime.register(&id, ip)?);
                Ok(e)
            })
            .await
    };
    let receiver = opened.lock().expect("connect lock").take();
    let e = match result {
        Ok(e) => e,
        Err(err) => {
            core.realtime.remove(&id);
            return Err(err);
        }
    };
    let Some(receiver) = receiver else {
        // refused by a handler
        return Ok(e.response.unwrap_or_else(|| StatusCode::OK.into_response()));
    };

    let state = StreamState {
        first: Some(Message::new(
            "PB_CONNECT",
            json!({ "clientId": id }).to_string(),
        )),
        receiver,
        guard: ClientGuard {
            hub: Arc::downgrade(&core),
            id,
        },
        request,
        idle: nanos(&e.data["idleTimeout"]),
        idle_until: None,
        deadline: nanos(&e.data["maxTimeout"]).map(|d| tokio::time::Instant::now() + d),
    };
    let stream = stream::unfold(state, |mut state| async move {
        loop {
            let message = match state.first.take() {
                Some(first) => first,
                None => state.recv().await?,
            };
            let core = state.guard.hub.upgrade()?;
            let hooked = match message.mark {
                true => Ok(Some(message)),
                false => message_hook(&core, &state.guard.id, &state.request, message).await,
            };
            match hooked {
                Ok(Some(message)) => {
                    let event = Event::default().event(message.event).data(message.data);
                    let event = match message.id {
                        Id::Client => event.id(state.guard.id.clone()),
                        Id::Position(position) => event.id(position),
                        Id::Nothing => event,
                    };
                    return Some((Ok::<_, Infallible>(event), state));
                }
                Ok(None) => continue,
                Err(err) => {
                    tracing::debug!(client = %state.guard.id, error = %err.message, "a realtime message hook closed the connection");
                    return None;
                }
            }
        }
    });

    // proxies such as nginx buffer responses unless told not to
    Ok((
        [("x-accel-buffering", "no")],
        Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(30))),
    )
        .into_response())
}

/// The state of a client's event stream.
struct StreamState {
    /// `PB_CONNECT`, until it's sent.
    first: Option<Message>,
    receiver: outbox::Receiver<Slot>,
    guard: ClientGuard,
    /// The connect request (for the message hook).
    request: Arc<RequestInfo>,
    /// Closes the stream after this long without a message.
    idle: Option<Duration>,
    /// When `idle` runs out, once it is being waited for.
    idle_until: Option<tokio::time::Instant>,
    /// Closes the stream at this time.
    deadline: Option<tokio::time::Instant>,
}

impl StreamState {
    /// The next message, or `None` when the client is gone or a timeout passed.
    async fn recv(&mut self) -> Option<Message> {
        let idle_until = self.idle.map(|d| {
            *self
                .idle_until
                .get_or_insert_with(|| tokio::time::Instant::now() + d)
        });
        let until = match (idle_until, self.deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let message = match until {
            None => self.receiver.recv().await,
            Some(until) => tokio::time::timeout_at(until, self.receiver.recv())
                .await
                .ok()
                .flatten(),
        };
        if message.as_ref().is_some_and(|m| !m.mark) {
            self.idle_until = None;
        }
        message
    }
}

/// A duration given in nanoseconds (like Go's), None for zero or none.
fn nanos(value: &Value) -> Option<Duration> {
    value
        .as_f64()
        .filter(|n| *n >= 1.0)
        .map(|n| Duration::from_nanos(n as u64))
}

/// A client as hooks see it: its id, subscriptions and auth record (without secrets).
fn client_json(id: &str, subscriptions: &[String], auth: Option<&RequestAuth>) -> Value {
    let auth = auth
        .and_then(RequestAuth::any_record)
        .map(|record| {
            let mut values = record.values.clone();
            for field in record.collection.fields.iter().filter(|f| f.is_secret()) {
                values.remove(&field.name);
            }
            crate::records::store::record_json(&record.collection, values)
        })
        .unwrap_or(Value::Null);
    json!({ "id": id, "subscriptions": subscriptions, "auth": auth })
}

/// The client's subscriptions and auth, as [`client_json`].
fn client_state(core: &Core, id: &str) -> (Value, RequestAuth) {
    let Some(client) = core.realtime.get(id) else {
        return (client_json(id, &[], None), RequestAuth::default());
    };
    let subscriptions = client.subscriptions.lock().expect("subscriptions lock");
    let topics: Vec<String> = subscriptions.topics.iter().map(|t| t.raw.clone()).collect();
    let auth = subscriptions.auth.clone().unwrap_or_default();
    (client_json(id, &topics, Some(&auth)), auth)
}

/// Runs `on_realtime_message_send` for a message: the message to send (as the handlers
/// left it), `None` to skip it, or an error that closes the connection.
async fn message_hook(
    core: &Arc<Core>,
    client_id: &str,
    request: &Arc<RequestInfo>,
    message: Message,
) -> Result<Option<Message>, ApiError> {
    let hook = &core.hooks.on_realtime_message_send;
    if !hook.has_handlers(None) {
        return Ok(Some(message));
    }
    let (client, auth) = client_state(core, client_id);
    let e = DataEvent {
        core: core.clone(),
        collection: None,
        auth,
        request: Some(request.clone()),
        data: hooks::data([
            ("client", client),
            (
                "message",
                json!({ "name": message.event, "data": message.data }),
            ),
        ]),
        response: None,
    };
    let sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let e = {
        let sent = sent.clone();
        hook.trigger(None, e, move |e| async move {
            sent.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(e)
        })
        .await?
    };
    if !sent.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(None);
    }
    let out = &e.data["message"];
    let event = out["name"].as_str().unwrap_or(&message.event).to_string();
    let data = match &out["data"] {
        Value::String(s) => s.clone(),
        Value::Null => message.data,
        // bytes (PocketBase's []byte)
        Value::Array(items) if items.iter().all(Value::is_u64) => String::from_utf8_lossy(
            &items
                .iter()
                .filter_map(Value::as_u64)
                .map(|b| b as u8)
                .collect::<Vec<u8>>(),
        )
        .into_owned(),
        other => other.to_string(),
    };
    Ok(Some(Message {
        event,
        data,
        ..message
    }))
}

fn same_auth(a: &RequestAuth, b: &RequestAuth) -> bool {
    match (&a.superuser, &b.superuser, &a.record, &b.record) {
        (Some(x), Some(y), _, _) => x.id() == y.id(),
        (None, None, Some(x), Some(y)) => x.collection.id == y.collection.id && x.id() == y.id(),
        (None, None, None, None) => true,
        _ => false,
    }
}

/// `POST /api/realtime`: replaces a client's subscriptions. The request's auth becomes
/// the client's auth; a guest client may become authenticated, but a client's auth
/// can't change to another one. A client whose stream is on another instance is handled
/// there (see `forward`), so no client affinity is needed.
pub async fn subscribe(
    app: State<Arc<App>>,
    auth: RequestAuth,
    headers: HeaderMap,
    body: JsonObject,
) -> Result<Response, ApiError> {
    subscribe_from(app, auth, None, headers, body).await
}

/// [`subscribe`] as the server's route runs it: a forwarded request keeps the caller's address.
pub(crate) async fn subscribe_from(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    client_ip: Option<axum::Extension<crate::guard::ClientIp>>,
    headers: HeaderMap,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let client_id = body
        .get("clientId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // only a request that could be for a client of ours is passed on: an id of the shape
    // `connect` makes, and subscriptions that parse (what the other instance would check first)
    if core.realtime.get(client_id).is_none() && is_client_id(client_id) {
        parse_topics(body.get("subscriptions").unwrap_or(&Value::Null))?;
        let sent: serde_json::Map<String, Value> = ["clientId", "subscriptions", "lastEventId"]
            .iter()
            .filter_map(|k| Some((k.to_string(), body.get(*k)?.clone())))
            .collect();
        let ip = client_ip.and_then(|e| e.0.0);
        if let Some(response) = forward(&core, client_id, &headers, ip, &sent).await? {
            return Ok(response);
        }
    }
    subscribe_here(&core, auth, &headers, body).await
}

/// Whether `id` looks like the id of a client `connect` made (40 characters of `[a-z0-9]`).
fn is_client_id(id: &str) -> bool {
    id.len() == 40
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// How long a forwarded subscribe request waits for the instance holding the client.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the other instances are waited for after one has answered "not mine".
const FORWARD_OVERDUE: Duration = Duration::from_secs(2);

/// What an instance says about a forwarded request.
enum Answer {
    /// It holds the client, and is running the request.
    Holding,
    /// Whether it held the client (and has run the request).
    Done(bool),
}

/// Forwards a subscribe request for a client this instance doesn't hold to the other live
/// instances, through the database: the request goes to `_slonbase.realtime_forwards` and is
/// announced; the instance holding the client says so, runs it (authenticating its
/// `Authorization` itself, for the caller's address `ip`) and writes the response back. `None`
/// when no instance holds the client.
async fn forward(
    core: &Arc<Core>,
    client_id: &str,
    headers: &HeaderMap,
    ip: Option<std::net::IpAddr>,
    body: &serde_json::Map<String, Value>,
) -> Result<Option<Response>, ApiError> {
    if client_id.is_empty() {
        return Ok(None);
    }
    let hub = &core.realtime;
    // (without the cookies: nothing here reads them, and the row would hold a credential that
    // isn't the one the request is authenticated by. The rest stays, as topic rules can read any
    // header with `@request.headers`)
    let headers: serde_json::Map<String, Value> = headers
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "cookie" | "proxy-authorization"))
        .filter_map(|(k, v)| {
            Some((
                k.as_str().to_string(),
                Value::String(v.to_str().ok()?.to_string()),
            ))
        })
        .collect();
    let request = json!({ "headers": headers, "body": body, "ip": ip });
    let (id, others) = {
        let client = core.db().get().await?;
        let others: i64 = client
            .query_one(
                "SELECT count(*) FROM _slonbase.instances WHERE id <> $1 AND seen > now() - interval '60 seconds'",
                &[&hub.instance],
            )
            .await?
            .get(0);
        if others == 0 {
            return Ok(None);
        }
        let id: i64 = client
            .query_one(
                "INSERT INTO _slonbase.realtime_forwards (client_id, request) VALUES ($1, $2) RETURNING id",
                &[&client_id, &request],
            )
            .await?
            .get(0);
        (id, others)
    };
    let (sender, mut answers) = mpsc::unbounded_channel();
    hub.forwards
        .lock()
        .expect("forwards lock")
        .insert(id, sender);
    // taken out of the table when this returns or is dropped (the caller gave up and the
    // request ended)
    let _waiting = ForwardWaiting {
        core: core.clone(),
        id,
    };
    let announced = send_from_pool(
        core,
        &ClusterMessage::Forward {
            id,
            instance: hub.instance.clone(),
            client: client_id.to_string(),
        },
    )
    .await;
    // set once the instance that holds the client has said so
    let mut holder = false;
    let held = match announced {
        Ok(()) => tokio::time::timeout(FORWARD_TIMEOUT, async {
            let mut missing = 0;
            // once some instance has said the client isn't its own, the others are given
            // only a little longer: an instance that died still counts as live for a minute,
            // and must not make every request wait the full time. (The one that holds the
            // client has said so by then, and is waited for.)
            let overdue = tokio::time::sleep(FORWARD_OVERDUE);
            tokio::pin!(overdue);
            loop {
                tokio::select! {
                    answer = answers.recv() => match answer {
                        Some(Answer::Holding) => holder = true,
                        Some(Answer::Done(true)) => return true,
                        Some(Answer::Done(false)) => {
                            missing += 1;
                            if missing >= others {
                                return false;
                            }
                        }
                        None => return false,
                    },
                    _ = &mut overdue, if missing > 0 && !holder => return false,
                }
            }
        })
        .await
        .unwrap_or(false),
        Err(_) => false,
    };
    let held = held || holder;
    let client = core.db().get().await?;
    let response: Option<Value> = client
        .query_opt(
            "DELETE FROM _slonbase.realtime_forwards WHERE id = $1 RETURNING response",
            &[&id],
        )
        .await?
        .and_then(|row| row.get(0));
    Ok(match (held, response) {
        (true, Some(response)) => Some(stored_response(&response)),
        // the instance that holds the client couldn't run the request: not a client that
        // doesn't exist
        (true, None) => Some(
            ApiError::internal(anyhow::anyhow!("a forwarded realtime request failed"))
                .into_response(),
        ),
        _ => None,
    })
}

/// Takes a forwarded request's entry out of [`Hub::forwards`] when it is dropped.
struct ForwardWaiting {
    core: Arc<Core>,
    id: i64,
}

impl Drop for ForwardWaiting {
    fn drop(&mut self) {
        self.core
            .realtime
            .forwards
            .lock()
            .expect("forwards lock")
            .remove(&self.id);
    }
}

async fn send_from_pool(core: &Core, message: &ClusterMessage) -> anyhow::Result<()> {
    let client = core.db().get().await.map_err(db::describe_pool_error)?;
    cluster::send(&client, message).await?;
    Ok(())
}

fn stored_response(response: &Value) -> Response {
    let status = response["status"]
        .as_u64()
        .and_then(|s| StatusCode::from_u16(s as u16).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = Response::builder().status(status);
    if let Some(content_type) = response["contentType"].as_str() {
        builder = builder.header(axum::http::header::CONTENT_TYPE, content_type);
    }
    let body = response["body"].as_str().unwrap_or_default().to_string();
    builder
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Another instance's forwarded subscribe request ([`ClusterMessage::Forward`]): run it here if
/// this instance holds the client, else say so.
fn handle_forward(core: &Arc<Core>, id: i64, instance: &str, client_id: String) {
    if instance == core.realtime.instance {
        return;
    }
    let core = core.clone();
    tokio::spawn(async move {
        let held = core.realtime.get(&client_id).is_some();
        if held {
            if let Err(err) = send_from_pool(&core, &ClusterMessage::Holding { id }).await {
                tracing::error!(error = %format!("{err:#}"), "failed to answer a forwarded realtime request");
            }
            if let Err(err) = run_forwarded(&core, id).await {
                tracing::error!(error = %format!("{err:#}"), "failed to run a forwarded realtime request");
            }
        }
        if let Err(err) = send_from_pool(&core, &ClusterMessage::Forwarded { id, held }).await {
            tracing::error!(error = %format!("{err:#}"), "failed to answer a forwarded realtime request");
        }
    });
}

async fn run_forwarded(core: &Arc<Core>, id: i64) -> anyhow::Result<()> {
    let client = core.db().get().await.map_err(db::describe_pool_error)?;
    let Some(row) = client
        .query_opt(
            "SELECT request FROM _slonbase.realtime_forwards WHERE id = $1",
            &[&id],
        )
        .await?
    else {
        return Ok(());
    };
    drop(client);
    let request: Value = row.get(0);
    let mut headers = HeaderMap::new();
    for (name, value) in request["headers"].as_object().into_iter().flatten() {
        if let (Ok(name), Some(Ok(value))) = (
            axum::http::HeaderName::from_bytes(name.as_bytes()),
            value.as_str().map(axum::http::HeaderValue::from_str),
        ) {
            headers.insert(name, value);
        }
    }
    // the original request's auth, checked here as the request handlers check it
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::auth::token_from_header);
    let ip = request["ip"].as_str().and_then(|ip| ip.parse().ok());
    let auth = match token {
        Some(token) => crate::guard::resolve_credentials(core, token, ip).await,
        None => Ok(RequestAuth::default()),
    }
    .map(|mut auth| {
        if let Some(superuser) = &auth.superuser {
            let role = auth
                .role
                .unwrap_or_else(|| crate::roles::role_of(core, superuser.id()));
            if role != crate::roles::Role::Owner {
                auth.role = Some(role);
            }
        }
        auth
    });
    let body = request["body"].as_object().cloned().unwrap_or_default();
    let response = match match auth {
        Ok(auth) => subscribe_here(core, auth, &headers, body).await,
        Err(err) => Err(err),
    } {
        Ok(response) => response,
        Err(err) => err.into_response(),
    };
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await?;
    let stored = json!({
        "status": status,
        "contentType": content_type,
        "body": String::from_utf8_lossy(&bytes),
    });
    let client = core.db().get().await.map_err(db::describe_pool_error)?;
    client
        .execute(
            "UPDATE _slonbase.realtime_forwards SET response = $2 WHERE id = $1",
            &[&id, &stored],
        )
        .await?;
    Ok(())
}

/// [`subscribe`] for a client of this instance.
async fn subscribe_here(
    core: &Arc<Core>,
    auth: RequestAuth,
    headers: &HeaderMap,
    body: serde_json::Map<String, Value>,
) -> Result<Response, ApiError> {
    let core = core.clone();
    let client_id = body
        .get("clientId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let subscriptions = body.get("subscriptions").cloned().unwrap_or(Value::Null);
    // invalid subscriptions are refused before the hooks, like PocketBase
    parse_topics(&subscriptions)?;
    let last = match body.get("lastEventId") {
        None | Some(Value::Null) => None,
        Some(Value::String(last)) => Some(last.clone()),
        Some(_) => return Err(ApiError::bad_request("lastEventId must be a text.")),
    };
    let raw_topics = match subscriptions {
        Value::Null => Value::Array(vec![]),
        list => list,
    };

    let client = core
        .realtime
        .get(client_id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Missing or invalid client id."))?;
    {
        let subscriptions = client.subscriptions.lock().expect("subscriptions lock");
        if let Some(previous) = &subscriptions.auth {
            if !same_auth(previous, &auth) {
                return Err(ApiError::forbidden(
                    "The current and the previous request authorization don't match.",
                ));
            }
        }
    }

    let (client_value, _) = client_state(&core, client_id);
    let request = crate::records::api::request_info(
        &Method::POST,
        &HashMap::new(),
        headers,
        Some(&body),
        &auth,
        &core.registry(),
    );
    let e = DataEvent {
        core: core.clone(),
        collection: None,
        auth: auth.clone(),
        request: Some(Arc::new(request)),
        data: hooks::data([("client", client_value), ("subscriptions", raw_topics)]),
        response: None,
    };
    let applied = Arc::new(AtomicBool::new(false));
    let first: Arc<Mutex<Option<FirstSubscription>>> = Default::default();
    let resuming = last.is_some();
    let e = {
        let applied = applied.clone();
        let first = first.clone();
        let client_id = client_id.to_string();
        core.hooks
            .on_realtime_subscribe_request
            .trigger(None, e, move |e| async move {
                let mut topics = parse_topics(&e.data["subscriptions"])?;
                // An event committed after the snapshot below is sent to the new topics, so it
                // must find them: the client is indexed under them first, and an event that looks
                // at it meanwhile waits for them to be set (see `Client::settled`).
                let _turn = client.subscribing.lock().await;
                let _change = SubscriptionChange::start(&e.core, &client_id, &client, &topics);
                // (taken before the topics are set: what commits from here on is sent)
                let (now, at) = match topics.is_empty() {
                    true => Default::default(),
                    false => subscription_snapshot(&e.core, resuming).await?,
                };
                drop(e.core.realtime.subscribe_gate.lock().await);
                let authenticated = e.auth.superuser.is_some() || e.auth.record.is_some();
                let auth = authenticated.then(|| e.auth.clone());
                if resuming && !topics.is_empty() {
                    let raws: Arc<[String]> = topics.iter().map(|t| t.raw.clone()).collect();
                    client.resumable.store(true, SeqCst);
                    // (and no replay under way for a subscription it has since given up)
                    let had_none = client
                        .subscriptions
                        .lock()
                        .expect("subscriptions lock")
                        .topics
                        .is_empty()
                        && !client.replaying.load(SeqCst);
                    if had_none {
                        *first.lock().expect("resume lock") = Some(FirstSubscription {
                            hold: Hold::start(&e.core, &client_id, &client),
                            dropped: client.dropped.load(SeqCst),
                            now: at,
                            topics: raws,
                        });
                    }
                }
                e.core
                    .realtime
                    .update_subscriptions(&client_id, &client, |subscriptions| {
                        // a topic the client already had goes on from when it was first made
                        for topic in &mut topics {
                            let had = subscriptions.topics.iter().find(|t| t.raw == topic.raw);
                            topic.since = had.map_or_else(|| now.clone(), |t| t.since.clone());
                        }
                        let drops = subscriptions
                            .topics
                            .iter()
                            .any(|old| !topics.iter().any(|t| t.raw == old.raw));
                        if drops {
                            client.dropped.fetch_add(1, SeqCst);
                        }
                        subscriptions.auth = auth;
                        subscriptions.topics = topics;
                    });
                applied.store(true, SeqCst);
                Ok(e)
            })
            .await?
    };
    if let Some(response) = e.response {
        // (nothing is replayed under an answer that doesn't say so: the stream just goes on)
        if let Some(first) = first.lock().expect("resume lock").take() {
            first.hold.release(false);
        }
        return Ok(response);
    }
    if !applied.load(SeqCst) {
        return Ok(StatusCode::OK.into_response());
    }
    let Some(last) = last else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let first = first.lock().expect("resume lock").take();
    let Some(first) = first else {
        return Ok(axum::Json(json!({ "resumed": false })).into_response());
    };
    let sent = send_missed(&core, client_id, &e.auth, &last, &first).await?;
    // (a client removed meanwhile may have missed what it was removed for: its stream ends,
    // and it keeps the position it had)
    let Some(carried) = first.hold.release(sent.is_some()) else {
        return Ok(axum::Json(json!({ "resumed": false })).into_response());
    };
    let mut answer = json!({ "resumed": sent.is_some() });
    // (nothing is on its way that carries a position: this one does until something is)
    if sent.unwrap_or(0) == 0 && !carried {
        if let Some(position) = resume::seal(
            &core,
            &e.auth,
            &Position::at(&first.now.snapshot),
            &first.now.database.server,
        ) {
            answer["lastEventId"] = position.into();
        }
    }
    Ok(axum::Json(answer).into_response())
}

/// A client's first subscription, when it asks to resume.
struct FirstSubscription {
    hold: Hold,
    /// What it subscribed to.
    topics: Arc<[String]>,
    /// [`Client::dropped`] when it subscribed.
    dropped: u64,
    /// What had committed when it subscribed: what it missed ends there.
    now: Taken,
}

/// Keeps a client's live messages back while those it missed are sent. Dropped without
/// [`Hold::release`] (the request was given up), the stream ends: it can't go on with a gap.
struct Hold {
    core: Arc<Core>,
    id: String,
    client: Arc<Client>,
    released: bool,
}

impl Hold {
    fn start(core: &Arc<Core>, id: &str, client: &Arc<Client>) -> Self {
        *client.held.lock().expect("held lock") = Some(Vec::new());
        client.outrun.store(false, SeqCst);
        client.replaying.store(true, SeqCst);
        client.replayed.store(false, SeqCst);
        client.unplaced.store(false, SeqCst);
        Self {
            core: core.clone(),
            id: id.to_string(),
            client: client.clone(),
            released: false,
        }
    }

    /// Sends what was kept back, without positions when what was missed wasn't sent: whether
    /// any position is on its way, or `None` when the client can't go on.
    fn release(mut self, replayed: bool) -> Option<bool> {
        let mut held = self.client.held.lock().expect("held lock");
        let mut waiting = held.take().unwrap_or_default();
        if !replayed {
            waiting.retain_mut(unplace);
        }
        self.client.unplaced.store(false, SeqCst);
        self.client.replaying.store(false, SeqCst);
        // (those sent on before, after what was missed, had positions too)
        let carried = (replayed && self.client.outrun.load(SeqCst))
            || waiting.iter().any(|m| matches!(m.id, Id::Position(_)));
        self.released = !self.client.removed.load(SeqCst)
            && waiting.into_iter().all(|m| self.client.sender.push(m));
        self.released.then_some(carried)
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if !self.released {
            self.client.sender.discard();
            self.core.realtime.remove(&self.id);
        }
    }
}

/// Sends a client the events it missed since the position `last`, up to when it subscribed:
/// how many messages that was, or `None` when it can't be sure to send all of them.
async fn send_missed(
    core: &Arc<Core>,
    client_id: &str,
    auth: &RequestAuth,
    last: &str,
    first: &FirstSubscription,
) -> Result<Option<usize>, ApiError> {
    // (in a task of its own, which is waited for no longer than this: a statement that is
    // dropped runs on, holding the connection the pool hands out next and the replay's turn)
    let deadline = tokio::time::Instant::now() + REPLAY_FOR;
    let replay = Arc::new(Replay {
        deadline,
        failed: AtomicBool::new(false),
    });
    let ready = tokio::spawn(missed_messages(
        core.clone(),
        auth.clone(),
        last.to_string(),
        first.now.clone(),
        Resuming {
            client_id: client_id.to_string(),
            topics: first.topics.clone(),
            replay,
        },
    ));
    let Ok(ready) = tokio::time::timeout_at(deadline, ready).await else {
        return Ok(None);
    };
    let missed = match ready {
        Ok(Ok(Some(missed))) => missed,
        Ok(Ok(None)) => return Ok(None),
        // (the stream is live from its snapshot on: the client loads its data again, and goes on)
        Ok(Err(err)) => {
            tracing::warn!(error = %err.message, "what a realtime client missed can't be read");
            return Ok(None);
        }
        Err(err) => {
            tracing::error!(error = %err, "what a realtime client missed can't be read");
            return Ok(None);
        }
    };
    drop(core.realtime.replay_gate.lock().await);
    let client = &first.hold.client;
    // (nothing was made for a client that is gone, or a topic it has dropped meanwhile)
    if client.removed.load(SeqCst) || client.dropped.load(SeqCst) != first.dropped {
        return Ok(None);
    }
    // (as before live messages are sent: a token may have expired, or a key been deleted)
    let ended = credential_ended(core);
    if missed.iter().any(|(target, _)| ended(target)) {
        core.realtime.remove(client_id);
        return Ok(None);
    }
    let missed: Vec<_> = missed
        .into_iter()
        .map(|(target, message)| target.client.identified(message))
        .collect();
    let sent = missed.len();
    // (held while they are sent, so that the live messages can't get in between)
    let held = client.held.lock().expect("held lock");
    if held.is_none() {
        return Ok(None);
    }
    client.replayed.store(true, SeqCst);
    for message in missed {
        if !client.sender.push(message) {
            return Err(ApiError::internal(anyhow::anyhow!(
                "a resuming client can't take what it missed"
            )));
        }
    }
    Ok(Some(sent))
}

/// The messages of what a client missed, when they are all of it, not too much, and made in time
/// (see [`Replay`]).
async fn missed_messages(
    core: Arc<Core>,
    auth: RequestAuth,
    last: String,
    now: Taken,
    resuming: Resuming,
) -> Result<Option<Vec<(Target, Message)>>, ApiError> {
    let core = &core;
    // (without a database: what can't be used waits for nothing)
    let since = resume::unseal(core, &auth, &last).and_then(|p| p.of(&now.database.server));
    let Some(since) = since else {
        return Ok(None);
    };
    // (held by this task, so for as long as it asks the database anything)
    let turn = core.realtime.replays.clone().acquire_owned();
    let Ok(Ok(_turn)) = tokio::time::timeout_at(resuming.replay.deadline, turn).await else {
        return Ok(None);
    };
    let registry = core.registry();
    let asked: Vec<Topic> = resuming
        .topics
        .iter()
        .filter_map(|raw| Topic::parse(raw))
        .collect();
    let settings = core.settings();
    // (nothing published is sent while there is a collection of the name, see `prepare_published`)
    let published: Vec<String> = asked
        .iter()
        .filter(|t| {
            t.collection == crate::topics::COLLECTION && registry.get(&t.collection).is_none()
        })
        .filter_map(|t| t.record_id.clone())
        .filter(|name| {
            auth.is_superuser()
                || crate::topics::rule_for(&settings.realtime.topics, name)
                    .is_some_and(|(topic, _)| topic.rule.is_some())
        })
        .collect();
    let mut collections: Vec<String> = asked
        .iter()
        .filter_map(|topic| match registry.get(&topic.collection) {
            Some(c) => {
                let rule = match topic.record_id {
                    Some(_) => &c.view_rule,
                    None => &c.list_rule,
                };
                // (what nobody but a superuser reads isn't counted: the answer would tell how
                // much goes on there)
                (auth.is_superuser() || rule.is_some()).then(|| c.id.clone())
            }
            None => None,
        })
        .collect();
    if !published.is_empty() {
        collections.push(crate::topics::EVENTS_COLLECTION.to_string());
    }
    let Some(rows) = resume::missed(core, &since, &now, &collections, &published)
        .await
        .map_err(ApiError::internal)?
    else {
        return Ok(None);
    };
    let (mut missed, mut bytes) = (Vec::new(), 0);
    for row in rows {
        let outrun = core
            .realtime
            .get(&resuming.client_id)
            .is_none_or(|client| client.outrun.load(SeqCst));
        if outrun || resuming.replay.given_up() {
            return Ok(None);
        }
        let change = Change::from(&row);
        let position = Position {
            from: since.from.clone(),
            to: now.snapshot.clone(),
            event: change.id,
        };
        let mut messages = change.prepare(core, Some(&resuming)).await;
        if resuming.replay.given_up() {
            return Ok(None);
        }
        bytes += messages.iter().map(|(_, m)| outbox::size(m)).sum::<usize>();
        if missed.len() + messages.len() > resume::MAX_MESSAGES || bytes > resume::MAX_BYTES {
            return Ok(None);
        }
        place(core, &mut messages, &position, &now.database.server);
        missed.extend(messages);
    }
    Ok(Some(missed))
}

/// Gives each resumable client's last message of an event the event's position: the ones before
/// it keep none, so that a stream cut between them gets the event again.
fn place(core: &Core, messages: &mut [(Target, Message)], position: &Position, server: &str) {
    let mut placed = HashSet::new();
    // (subscribers signed in alike, guests above all, share one)
    let mut sealed: HashMap<Vec<u8>, Option<String>> = HashMap::new();
    for (target, message) in messages.iter_mut().rev() {
        if target.client.resumable.load(SeqCst) && placed.insert(target.client_id.clone()) {
            let id = sealed
                .entry(resume::context(&target.auth))
                .or_insert_with(|| resume::seal(core, &target.auth, position, server));
            if let Some(id) = id {
                message.id = Id::Position(id.clone());
            }
        }
    }
}

/// A change of a client's subscriptions under way: the client is marked as changing and indexed
/// ahead under its new topics until this is dropped, when it is indexed under what it has.
struct SubscriptionChange {
    core: Arc<Core>,
    id: String,
    client: Arc<Client>,
    ahead: Vec<Topic>,
}

impl SubscriptionChange {
    fn start(core: &Arc<Core>, id: &str, client: &Arc<Client>, topics: &[Topic]) -> Self {
        client
            .pending
            .store(true, std::sync::atomic::Ordering::SeqCst);
        core.realtime.index_ahead(id, client, topics);
        Self {
            core: core.clone(),
            id: id.to_string(),
            client: client.clone(),
            ahead: topics.to_vec(),
        }
    }
}

impl Drop for SubscriptionChange {
    fn drop(&mut self) {
        self.core
            .realtime
            .settle(&self.id, &self.client, &self.ahead);
        self.client
            .pending
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The snapshot, and as PostgreSQL writes it; with the database's server when it is for
/// positions.
async fn subscription_snapshot(
    core: &Core,
    positions: bool,
) -> Result<(Snapshot, Taken), ApiError> {
    let known = positions.then(|| core.realtime.database());
    let taken = current_snapshot(core, known.as_deref())
        .await
        .map_err(ApiError::internal)?;
    let snapshot = Snapshot::parse(&taken.snapshot).ok_or_else(|| {
        ApiError::internal(anyhow::anyhow!("unreadable snapshot {:?}", taken.snapshot))
    })?;
    Ok((snapshot, taken))
}

/// Subscriptions (a list of topic strings) as topics, within the limits.
fn parse_topics(value: &Value) -> Result<Vec<Topic>, ApiError> {
    let mut raw: Vec<String> = match value {
        Value::Null => vec![],
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or_else(|| ApiError::bad_request("Subscriptions must be strings."))?,
        _ => return Err(ApiError::bad_request("Subscriptions must be a list.")),
    };
    if raw.len() > MAX_SUBSCRIPTIONS || raw.iter().any(|t| t.len() > MAX_TOPIC_LENGTH) {
        return Err(ApiError::bad_request("Too many or too long subscriptions."));
    }
    // a topic names the events sent for it, and a line break would end the client's stream
    if raw.iter().any(|t| t.contains(['\r', '\n'])) {
        return Err(ApiError::bad_request(
            "Subscriptions can't contain line breaks.",
        ));
    }
    // a topic sent again is the same subscription (one event for it, not one per copy: a client
    // sending one a thousand times would cost a thousand checks of every write)
    let mut seen = std::collections::HashSet::new();
    raw.retain(|t| seen.insert(t.clone()));
    raw.iter()
        .map(|t| {
            Topic::parse(t)
                .ok_or_else(|| ApiError::bad_request(format!("Invalid subscription {t:?}.")))
        })
        .collect()
}

/// Sends a message to a client of this instance if it's subscribed to `topic`.
pub fn send_to_client(core: &Core, client_id: &str, topic: &str, data: String) -> bool {
    let Some(client) = core.realtime.get(client_id) else {
        return false;
    };
    let subscribed = client
        .subscriptions
        .lock()
        .expect("subscriptions lock")
        .topics
        .iter()
        .any(|t| t.raw == topic);
    subscribed && client.deliver(Message::new(topic, data))
}

// ---------------------------------------------------------------------------
// delivery

/// A client resuming its stream: its id, and the subscriptions it resumed with.
#[derive(Clone)]
struct Resuming {
    client_id: String,
    topics: Arc<[String]>,
    replay: Arc<Replay>,
}

/// The preparing of what a client missed. It goes on for a while after it was given up on, when
/// the client may have other subscriptions: nothing it finds then may end the client's stream.
struct Replay {
    deadline: tokio::time::Instant,
    /// Set when something of it can't be sent for certain.
    failed: AtomicBool,
}

impl Replay {
    /// Whether the client isn't sent what it missed, so that there is no use in going on.
    fn given_up(&self) -> bool {
        self.failed.load(SeqCst) || tokio::time::Instant::now() >= self.deadline
    }
}

#[derive(Clone)]
struct Target {
    client_id: String,
    client: Arc<Client>,
    auth: RequestAuth,
    topic: Topic,
    /// Whether its account was read for this event (so its values are those of every target
    /// signed in with the same account).
    account_read: bool,
    /// The milliseconds spent on checks of its client alone for this event, shared by the
    /// client's targets (see [`Hub::charge`]).
    spent: Arc<std::sync::atomic::AtomicU64>,
    /// The replay the event is of, when it isn't a new one.
    replay: Option<Arc<Replay>>,
}

impl Target {
    /// Its client may have missed the event: a replay fails, and the client is told so; any other
    /// stream ends, so that the client loads its data again.
    fn lose(&self, hub: &Hub) {
        match &self.replay {
            Some(replay) => replay.failed.store(true, SeqCst),
            None => hub.remove(&self.client_id),
        }
    }

    /// Whether the event is of a replay nobody waits for any more.
    fn given_up(&self) -> bool {
        self.replay.as_ref().is_some_and(|replay| replay.given_up())
    }
}

/// A connection for a step of the delivery.
async fn delivery_connection(core: &Core) -> anyhow::Result<deadpool_postgres::Object> {
    core.db().get().await.map_err(db::describe_pool_error)
}

/// Whether a step failed for want of the database or its resources (so that it may work later),
/// rather than for what it asked (a rule that can't be evaluated, which fails the same way every
/// time).
fn unavailable(err: &anyhow::Error) -> bool {
    unreachable_database(err)
        || err
            .downcast_ref::<tokio_postgres::Error>()
            .and_then(tokio_postgres::Error::code)
            // a conflict, out of resources, locked, stopped or canceled, internal
            .is_some_and(|code| {
                ["25", "40", "53", "55", "57", "58", "XX"]
                    .iter()
                    .any(|class| code.code().starts_with(class))
            })
}

/// Whether the database couldn't be reached, whatever was asked of it. A statement that timed
/// out, waited for a lock or was refused for its values says nothing of that: it may be one
/// subscriber's own doing.
fn unreachable_database(err: &anyhow::Error) -> bool {
    err.is::<db::NoConnection>()
        || err
            .downcast_ref::<tokio_postgres::Error>()
            .is_some_and(db::connection_failed)
}

/// Runs a step of the delivery, again while `again` says its failure may pass, for up to
/// `retry_for` from its first such failure.
async fn retried<T, F, Fut>(
    retry_for: Duration,
    what: &str,
    again: fn(&anyhow::Error) -> bool,
    mut step: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let mut until = None;
    let mut wait = Duration::from_millis(100);
    loop {
        match step().await {
            Err(err) if again(&err) => {
                let now = tokio::time::Instant::now();
                if now + wait >= *until.get_or_insert(now + retry_for) {
                    return Err(err);
                }
                tracing::debug!(error = %format!("{err:#}"), "{what} failed, trying again");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(2));
            }
            outcome => return outcome,
        }
    }
}

/// A published message for the subscribers of its topic who may receive it.
async fn prepare_published(
    core: &Arc<Core>,
    message: &Values,
    xid: u64,
    only: Option<&Resuming>,
) -> Vec<(Target, Message)> {
    use futures_util::FutureExt;
    let Some(name) = message.get("topic").and_then(Value::as_str) else {
        return Vec::new();
    };
    // a collection of that name keeps its record topics
    if core.registry().get(crate::topics::COLLECTION).is_some() {
        return Vec::new();
    }
    let mut targets = targets(core, &[crate::topics::COLLECTION], only, xid, |topic| {
        topic.collection == crate::topics::COLLECTION && topic.record_id.as_deref() == Some(name)
    })
    .await;
    drop_ended_sessions(core, &mut targets).await;
    let data = message.get("data").unwrap_or(&Value::Null).to_string();
    let settings = core.settings();
    let found = crate::topics::rule_for(&settings.realtime.topics, name);
    // (each subscriber's rule is a query of its own: several run at once)
    let mut checks = Vec::with_capacity(targets.len());
    for target in targets {
        checks.push(
            async move {
                let allowed = target.auth.is_superuser()
                    || match found {
                        Some((topic, matched)) => match &topic.rule {
                            None => false,
                            Some(rule) if rule.trim().is_empty() => true,
                            Some(rule) => {
                                let _own = target.client.checking.lock().await;
                                retried(core.realtime.retry_for(), "a topic rule check", unreachable_database, || {
                                    may_receive(core, rule, name, matched, &target)
                                })
                                .await
                                .unwrap_or_else(|err| {
                                    tracing::error!(topic = %name, error = %format!("{err:#}"), "a topic rule failed");
                                    // (not "no": the subscriber may have missed the message)
                                    if unavailable(&err) {
                                        target.lose(&core.realtime);
                                    }
                                    false
                                })
                            }
                        },
                        None => false,
                    };
                allowed.then_some(target)
            }
            .boxed(),
        );
    }
    let mut messages = Vec::new();
    for target in run_several(checks).await.into_iter().flatten() {
        let message = Message::new(target.topic.raw.clone(), data.clone());
        messages.push((target, message));
    }
    messages
}

/// Runs delivery work several at a time (each waits for its turn at the database, see
/// [`Hub::delivery_slot`]), and gives the results in order.
async fn run_several<'a, T: 'a>(jobs: Vec<futures_util::future::BoxFuture<'a, T>>) -> Vec<T> {
    use futures_util::StreamExt;
    stream::iter(jobs)
        .buffered(DELIVERY_QUERIES)
        .collect()
        .await
}

/// Whether a topic's rule holds for a subscriber. The rule reads the topic as
/// `@request.query.topic`, and what its `*` stood for as `@request.query.match` (whatever the
/// subscription's own options say).
async fn may_receive(
    core: &Core,
    rule: &str,
    name: &str,
    matched: &str,
    target: &Target,
) -> anyhow::Result<bool> {
    let mut request = target_request(core, target);
    request.query.insert("topic".into(), name.into());
    request.query.insert("match".into(), matched.into());
    let mut params = Params::default();
    let condition = crate::topics::condition(rule, &request, &mut params)
        .map_err(|e| anyhow::anyhow!("invalid stored topic rule: {e}"))?;
    let _slot = core.realtime.delivery_slot().await;
    // (its stream may have ended while this waited: nothing is asked for it then)
    if core.realtime.get(&target.client_id).is_none() {
        return Ok(false);
    }
    let client = delivery_connection(core).await?;
    let started = tokio::time::Instant::now();
    let row = client
        .query_text_opt(&format!("SELECT 1 WHERE {condition}"), &params)
        .await;
    core.realtime.charge(target, started.elapsed());
    Ok(row?.is_some())
}

/// The subscriptions an event is for, of those `wanted`: every subscriber's but those made
/// after it, or those the client `only` resumed its stream with, which missed it.
async fn targets(
    core: &Arc<Core>,
    collections: &[&str],
    only: Option<&Resuming>,
    xid: u64,
    wanted: impl Fn(&Topic) -> bool,
) -> Vec<Target> {
    let clients = match only {
        Some(resuming) => core
            .realtime
            .get(&resuming.client_id)
            .map(|client| (resuming.client_id.clone(), client))
            .into_iter()
            .collect(),
        None => core.realtime.subscribed_to(collections),
    };
    let mut targets = Vec::new();
    for (client_id, client) in clients {
        if only.is_none() {
            client.settled().await;
        }
        let subscriptions = client.subscriptions.lock().expect("subscriptions lock");
        let spent = Arc::new(std::sync::atomic::AtomicU64::new(0));
        for topic in &subscriptions.topics {
            // (one added since it asked to resume gets no old events)
            let due = match only {
                Some(resuming) => resuming.topics.contains(&topic.raw),
                None => !topic.since.saw(xid),
            };
            if wanted(topic) && due {
                targets.push(Target {
                    client_id: client_id.clone(),
                    client: client.clone(),
                    auth: subscriptions.auth.clone().unwrap_or_default(),
                    topic: topic.clone(),
                    account_read: false,
                    spent: spent.clone(),
                    replay: only.map(|resuming| resuming.replay.clone()),
                });
            }
        }
    }
    targets
}

/// The messages of a change for every subscriber allowed to see it (sent with [`send`]).
async fn prepare(
    core: &Arc<Core>,
    collection_id: &str,
    action: Action,
    mut record: Values,
    xid: u64,
    only: Option<&Resuming>,
) -> Vec<(Target, Message)> {
    use futures_util::FutureExt;
    let registry = core.registry();
    let Some(c) = registry.by_id(collection_id).cloned() else {
        return Vec::new();
    };
    // (the rules see the coordinates as stored; the API rounds them)
    let exact = c
        .fields
        .iter()
        .any(|f| f.storage() == Storage::Geography)
        .then(|| {
            let mut exact = record.clone();
            values::parse_recorded_exact(&c, &mut exact);
            exact
        });
    values::parse_recorded(&c, &mut record);
    let record_id = record
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let mut targets = targets(core, &[&c.id, &c.name], only, xid, |topic| {
        registry
            .get(&topic.collection)
            .is_some_and(|t| t.id == c.id)
            && topic.record_id.as_deref().is_none_or(|id| id == record_id)
    })
    .await;
    drop_ended_sessions(core, &mut targets).await;
    // (one query per chunk of subscribers: several run at once)
    let (checked, collection) = (exact.as_ref().unwrap_or(&record), &c);
    let mut checks = Vec::new();
    for chunk in targets.chunks(CHECK_CHUNK) {
        checks.push(
            async move {
                let results = check_chunk(core, collection, checked, chunk).await;
                (chunk, results)
            }
            .boxed(),
        );
    }
    let checks = run_several(checks).await;
    let mut allowed = Vec::new();
    for (chunk, results) in checks {
        for (target, access) in chunk.iter().zip(results) {
            if let Some(email_visible) = access {
                allowed.push((target.clone(), email_visible));
            }
        }
    }
    render_all(core, &c, action, &record, allowed).await
}

/// [`check_access`] for a chunk of an event's subscribers. A check that fails for anything but
/// an unreachable database is made for each subscriber alone, every one of them, so that one
/// whose filter can't be evaluated, or costs too much, doesn't take the event from the others.
/// Those who may have missed the event are disconnected: all of them when the database can't be
/// reached, else each whose own check failed for want of it.
async fn check_chunk(
    core: &Core,
    c: &Collection,
    record: &Values,
    targets: &[Target],
) -> Vec<Option<bool>> {
    let check = |targets| {
        retried(
            core.realtime.retry_for(),
            "a realtime access check",
            unreachable_database,
            move || check_access(core, c, record, targets),
        )
    };
    // one client's targets follow one another
    let clients: Vec<&[Target]> = targets
        .chunk_by(|a, b| a.client_id == b.client_id)
        .collect();
    // (a chunk that is all one client's is its own check: that client may have many such)
    let sole = match clients[..] {
        [own] if own.len() == CHECK_CHUNK => Some(own[0].client.checking.lock().await),
        _ => None,
    };
    let err = match check(targets).await {
        Ok(results) => return results,
        Err(err) => err,
    };
    tracing::error!(error = %format!("{err:#}"), "realtime access check failed");
    let lose = |target: &Target| target.lose(&core.realtime);
    if targets.iter().any(Target::given_up) {
        return vec![None; targets.len()];
    }
    if unreachable_database(&err) {
        targets.iter().for_each(lose);
        return vec![None; targets.len()];
    }
    // (the clients at once, taking their turns at the database, see `Hub::delivery_slot`; the
    // targets of each one after another)
    let held = sole.is_some();
    let alone = clients.into_iter().map(|own| async move {
        let _own = match held {
            true => None,
            false => Some(own[0].client.checking.lock().await),
        };
        let mut results = Vec::with_capacity(own.len());
        for target in own {
            if target.given_up() {
                results.push(None);
                continue;
            }
            results.push(match check(std::slice::from_ref(target)).await {
                Ok(found) => found.first().copied().flatten(),
                Err(err) => {
                    if unavailable(&err) {
                        lose(target);
                    }
                    None
                }
            });
        }
        results
    });
    futures_util::future::join_all(alone).await.concat()
}

/// The accounts of one collection that an event's subscribers are signed in with, and what was
/// read of them (`None`: not read).
struct Accounts {
    collection: Arc<Collection>,
    ids: HashSet<String>,
    found: Option<HashMap<String, Values>>,
}

/// Removes the targets whose session has ended, so that ending a session also ends what it
/// receives: its token has expired, its API key was deleted or has expired, or its account was
/// deleted or had its tokens revoked (its token key changed, as when its password changes). The
/// streams of those are closed. The others get their account as it is now, so that rules (and
/// what an event shows) follow a change of role or membership while the stream is open.
async fn drop_ended_sessions(core: &Arc<Core>, targets: &mut Vec<Target>) {
    let registry = core.registry();
    let mut ended = HashSet::new();
    // the accounts to read, by collection (the collection as it is now: one changed or removed
    // since the stream opened would make the read fail, and so vouch for the session, or read
    // columns that are gone)
    let mut wanted: HashMap<String, Accounts> = HashMap::new();
    let ended_before = credential_ended(core);
    for target in targets.iter() {
        if ended_before(target) {
            ended.insert(target.client_id.clone());
            continue;
        }
        let auth = &target.auth;
        let Some(account) = auth.superuser.as_ref().or(auth.record.as_ref()) else {
            continue;
        };
        let Some(current_collection) = registry.by_id(&account.collection.id) else {
            ended.insert(target.client_id.clone());
            continue;
        };
        wanted
            .entry(current_collection.id.clone())
            .or_insert_with(|| Accounts {
                collection: current_collection.clone(),
                ids: HashSet::new(),
                found: None,
            })
            .ids
            .insert(account.id().to_string());
    }
    // each account is read once per event, those of a collection in one query (an error, or no
    // connection: can't tell, don't cut anyone off; the expired ones still end)
    if !wanted.is_empty() {
        let _slot = core.realtime.delivery_slot().await;
        if let Ok(client) = core.db().get().await {
            for accounts in wanted.values_mut() {
                let ids: Vec<&str> = accounts.ids.iter().map(String::as_str).collect();
                accounts.found =
                    crate::records::store::find_by_ids(&client, &accounts.collection, &ids)
                        .await
                        .ok();
            }
        }
    }
    // each target's own token key is compared to its account's (two sessions of an account have
    // two, and the newer must not vouch for the older); and its credential is looked at again, as
    // it is now: the read may have waited for a connection, as long as the pool lets a request
    // wait, while a token expired or a key was deleted
    let ended_now = credential_ended(core);
    for target in targets.iter_mut() {
        if ended.contains(&target.client_id) {
            continue;
        }
        if ended_now(target) {
            ended.insert(target.client_id.clone());
            continue;
        }
        let account = target
            .auth
            .superuser
            .as_mut()
            .or(target.auth.record.as_mut());
        let Some(account) = account else {
            continue;
        };
        let Some(Accounts {
            collection,
            found: Some(found),
            ..
        }) = wanted.get(&account.collection.id)
        else {
            continue;
        };
        match found.get(account.id()) {
            None => {
                ended.insert(target.client_id.clone());
            }
            Some(values) => {
                let same_session = values
                    .get(crate::collections::model::FIELD_TOKEN_KEY)
                    .and_then(Value::as_str)
                    == Some(account.token_key());
                if same_session {
                    account.collection = collection.clone();
                    account.values = values.clone();
                    target.account_read = true;
                } else {
                    ended.insert(target.client_id.clone());
                }
            }
        }
    }
    for id in &ended {
        core.realtime.remove(id);
    }
    targets.retain(|t| !ended.contains(&t.client_id));
}

/// Whether a target's token has expired or its API key is no longer live, as of now.
fn credential_ended(core: &Core) -> impl Fn(&Target) -> bool {
    let settings = core.settings();
    let now = chrono::Utc::now().timestamp();
    move |target| {
        let credential = &target.auth.credential;
        credential.token_expires.is_some_and(|exp| exp <= now)
            || credential
                .api_key
                .as_deref()
                .is_some_and(|id| !crate::roles::key_is_live(&settings, id))
    }
}

/// Sends prepared messages to their clients, with `position` for those that resume.
fn send(core: &Core, mut messages: Vec<(Target, Message)>, position: &Position, server: &str) {
    // (looked at again here: the checks may have waited, or been made again, long enough for a
    // token to expire or a key to be deleted)
    let ended = credential_ended(core);
    place(core, &mut messages, position, server);
    for (target, message) in messages {
        if ended(&target) {
            core.realtime.remove(&target.client_id);
            continue;
        }
        if !target.client.deliver(message) {
            // a client that can't keep up (or is gone) is disconnected, and what waits for
            // it is let go
            tracing::warn!(client = %target.client_id, "realtime client too slow, disconnecting");
            target.client.sender.discard();
            core.realtime.remove(&target.client_id);
        }
    }
}

/// The request a subscription's events are checked and expanded as.
fn target_request(core: &Core, target: &Target) -> RequestInfo {
    let mut request = RequestInfo::new("GET");
    request.context = RequestContext::Realtime;
    request.registry = Some(core.registry());
    request.auth = target.auth.info();
    request.query = target.topic.query.clone();
    request.headers = target.topic.headers.clone();
    request
}

/// For each target: `None` if it may not see the record, else whether the email is visible.
async fn check_access(
    core: &Core,
    c: &Collection,
    record: &Values,
    targets: &[Target],
) -> anyhow::Result<Vec<Option<bool>>> {
    let mut params = Params::default();

    // the record as a one-row table aliased like a collection table
    let mut columns = Vec::new();
    for field in c.fields.iter().filter(|f| !f.is_secret()) {
        let value = record
            .get(&field.name)
            .cloned()
            .unwrap_or_else(|| values::default_value(field));
        let placeholder = match values::to_param(field, &value) {
            Some(p) => params.push(p),
            None => params.push_null(),
        };
        columns.push(format!(
            "({placeholder}){} AS {}",
            values::sql_cast(field),
            quote_ident(&field.name)
        ));
    }

    let _slot = core.realtime.delivery_slot().await;
    let mut selects = Vec::new();
    let mut allowed_at_all = Vec::new();
    for target in targets {
        // (its stream may have ended while this waited: nothing is asked for it then)
        if core.realtime.get(&target.client_id).is_none() {
            selects.extend(["FALSE".to_string(), "FALSE".to_string()]);
            allowed_at_all.push(false);
            continue;
        }
        let request = target_request(core, target);

        let action = if target.topic.record_id.is_some() {
            RuleAction::View
        } else {
            RuleAction::List
        };
        let mut conditions = Vec::new();
        let allowed = match rule_sql(c, action, &target.auth, &request, &mut params) {
            Ok(rule) => {
                conditions.extend(rule);
                true
            }
            Err(_) => false, // a null rule: superusers only
        };
        if let Some(filter) = target
            .topic
            .query
            .get("filter")
            .filter(|f| !f.trim().is_empty())
        {
            let scope = Scope {
                collection: c,
                alias: ALIAS,
                request: &request,
                allow_hidden: target.auth.is_superuser(),
            };
            match to_sql(filter, &scope, &mut params) {
                Ok(sql) => conditions.push(sql),
                Err(_) => conditions.push("FALSE".into()),
            }
        }
        let condition = if !allowed {
            "FALSE".to_string()
        } else if conditions.is_empty() {
            "TRUE".to_string()
        } else {
            conditions.join(" AND ")
        };
        let email = email_visible_sql(c, &target.auth, &request, &mut params)
            .map_err(|e| anyhow::anyhow!(e.message))?
            .unwrap_or_else(|| "TRUE".into());
        selects.push(format!("({condition})"));
        selects.push(format!("({email})"));
        allowed_at_all.push(allowed);
    }

    let sql = format!(
        "SELECT {} FROM (SELECT {}) AS {ALIAS}",
        selects.join(", "),
        columns.join(", ")
    );
    let client = delivery_connection(core).await?;
    let started = tokio::time::Instant::now();
    let row = client.query_text_one(&sql, &params).await;
    // (a statement for one client is that client's time; a shared one is nobody's)
    if let Some(first) = targets.first()
        && targets.iter().all(|t| t.client_id == first.client_id)
    {
        core.realtime.charge(first, started.elapsed());
    }
    let row = row?;

    Ok((0..targets.len())
        .map(|i| {
            let visible: Option<bool> = row.get(i * 2);
            let email: Option<bool> = row.get(i * 2 + 1);
            (allowed_at_all[i] && visible == Some(true)).then_some(email == Some(true))
        })
        .collect())
}

/// The record as one subscriber gets it: enriched and expanded within what an event may have.
async fn respond_event(
    core: &Arc<Core>,
    target: &Target,
    request: &RequestInfo,
    c: &Arc<Collection>,
    record: &Value,
    query: &HashMap<String, String>,
    spent: &Arc<std::sync::atomic::AtomicUsize>,
) -> Result<Value, ApiError> {
    crate::records::api::respond_within(
        core,
        &target.auth,
        request,
        c,
        record.clone(),
        query,
        false,
        crate::records::expand::Budget::EVENT,
        Some(spent.clone()),
    )
    .await
}

/// The messages of a change for the subscribers allowed to see it (with whether each may see
/// the email), in their order.
///
/// Subscribers who see the same share one rendering: the same topic (and so the same options and
/// headers), the same account as it is now (or none) and role, the same visibility of the email,
/// and the same `expand` budget left. Nothing is shared while record enrich handlers run, which
/// may give each subscriber something else.
///
/// The topics of a client share one `expand` budget for the event, so they're rendered one after
/// the other, in order: round `n` renders the `n`th topic of every client, several at once.
async fn render_all(
    core: &Arc<Core>,
    c: &Arc<Collection>,
    action: Action,
    record: &Values,
    allowed: Vec<(Target, bool)>,
) -> Vec<(Target, Message)> {
    use futures_util::FutureExt;
    use std::sync::atomic::Ordering::Relaxed;
    let share = !core.hooks.on_record_enrich.has_any_handlers();
    let mut rendered: Vec<Option<(Target, Message)>> = Vec::with_capacity(allowed.len());
    // each client's topics, in order, and what it has had expanded for this event
    type Queue = (
        Arc<std::sync::atomic::AtomicUsize>,
        Vec<(usize, Target, bool)>,
    );
    let mut clients: HashMap<String, Queue> = HashMap::new();
    for (at, (target, email_visible)) in allowed.into_iter().enumerate() {
        rendered.push(None);
        let queue = clients.entry(target.client_id.clone()).or_default();
        queue.1.push((at, target, email_visible));
    }
    for (_, topics) in clients.values_mut() {
        topics.reverse();
    }
    loop {
        // this round's renderings, each for the subscribers who share it
        let mut groups: Vec<Vec<Member>> = Vec::new();
        let mut keys: HashMap<RenderKey, usize> = HashMap::new();
        for (spent, topics) in clients.values_mut() {
            let Some((at, target, email_visible)) = topics.pop() else {
                continue;
            };
            let expand = expand_key(&target);
            let spent_before = spent.load(Relaxed);
            let expand_dropped = expand.as_ref().is_some_and(|key| {
                spent_before > crate::records::expand::Budget::EVENT.copies
                    || target
                        .client
                        .expand_refused
                        .lock()
                        .expect("expand refusals lock")
                        .contains(key)
            });
            let member = Member {
                at,
                target,
                email_visible,
                expand,
                expand_dropped,
                spent: spent.clone(),
                spent_before,
            };
            let key = share.then(|| RenderKey {
                viewer: viewer(&member.target),
                topic: member.target.topic.raw.clone(),
                email_visible,
                expand_dropped,
                spent_before,
            });
            match key {
                Some(key) => match keys.get(&key) {
                    Some(&group) => groups[group].push(member),
                    None => {
                        keys.insert(key, groups.len());
                        groups.push(vec![member]);
                    }
                },
                None => groups.push(vec![member]),
            }
        }
        if groups.is_empty() {
            break;
        }
        let mut renders = Vec::with_capacity(groups.len());
        for group in groups {
            renders.push(
                async move {
                    let outcome = render(core, c, action, record, &group[0]).await;
                    (group, outcome)
                }
                .boxed(),
            );
        }
        for (group, outcome) in run_several(renders).await {
            for member in group {
                member.spent.fetch_add(outcome.spent, Relaxed);
                if outcome.lost {
                    member.target.lose(&core.realtime);
                }
                if let (true, Some(key)) = (outcome.refused, &member.expand) {
                    remember_refusal(c, &member.target, key);
                }
                rendered[member.at] = outcome
                    .message
                    .clone()
                    .map(|message| (member.target, message));
            }
        }
    }
    rendered.into_iter().flatten().collect()
}

/// A subscriber to render an event for.
struct Member {
    /// Where its message goes among the event's.
    at: usize,
    target: Target,
    email_visible: bool,
    /// The topic, when it asks for an `expand` (see [`expand_key`]).
    expand: Option<String>,
    /// Whether its `expand` is left out (the client's budget is spent, or it was refused before).
    expand_dropped: bool,
    /// What its client has had expanded for the event, and how much before this topic.
    spent: Arc<std::sync::atomic::AtomicUsize>,
    spent_before: usize,
}

/// What makes two subscribers' messages the same (see [`render_all`]).
#[derive(PartialEq, Eq, Hash)]
struct RenderKey {
    viewer: String,
    topic: String,
    email_visible: bool,
    expand_dropped: bool,
    spent_before: usize,
}

/// Who a subscriber sees an event as: superuser or not, its role, and its account as it is now
/// (as rules and `expand` read it). An account read for this event is the same for every target
/// signed in with it, so its id stands for its values; one that couldn't be read keeps the values
/// its stream started with, which are written out.
fn viewer(target: &Target) -> String {
    let auth = &target.auth;
    let role = auth.role.map(|r| format!("{r:?}"));
    let account = auth.any_record().map(|r| match target.account_read {
        true => json!([r.collection.id, r.collection.name, r.id()]),
        false => json!([r.collection.id, r.collection.name, r.id(), r.values]),
    });
    json!([auth.is_superuser(), role, target.account_read, account]).to_string()
}

/// The key a refused `expand` is remembered by on its client: the topic as subscribed (its
/// record and options), as what an `expand` costs depends on the record it is for. `None` for a
/// topic without `expand`.
fn expand_key(target: &Target) -> Option<String> {
    target
        .topic
        .query
        .get("expand")
        .filter(|e| !e.trim().is_empty())
        .map(|_| target.topic.raw.clone())
}

/// Remembers on the client an `expand` that asked for more than an event may have by itself,
/// whatever else was spent (for as many as a client may subscribe to), so that it is paid for
/// once.
fn remember_refusal(c: &Collection, target: &Target, key: &str) {
    let mut refused = target
        .client
        .expand_refused
        .lock()
        .expect("expand refusals lock");
    if refused.len() < MAX_SUBSCRIPTIONS && refused.insert(key.to_string()) {
        tracing::warn!(
            collection = %c.name,
            "a realtime subscription asks for more `expand` than an event may have; its events are sent without it"
        );
    }
}

/// A rendered message, with what it spent of the `expand` budget and whether its `expand` asked
/// for more than an event may have by itself.
struct Rendered {
    /// `None` when there is nothing to send.
    message: Option<Message>,
    spent: usize,
    refused: bool,
    /// Whether the message couldn't be made, so the stream has to end for the client to reload.
    lost: bool,
}

/// A subscriber's message for a change it may see.
async fn render(
    core: &Arc<Core>,
    c: &Arc<Collection>,
    action: Action,
    record: &Values,
    member: &Member,
) -> Rendered {
    let target = &member.target;
    let fields = visible_fields(c, target.auth.is_superuser());
    let mut values = Values::new();
    for f in fields {
        if let Some(v) = record.get(&f.name) {
            values.insert(f.name.clone(), v.clone());
        }
    }
    if c.is_auth() && !member.email_visible {
        values.remove(crate::collections::model::FIELD_EMAIL);
    }
    let (stored, record) = (record, record_json(c, values));
    // enriched, and with the `expand` of the subscription's options (the subscriber's rules
    // apply to related records)
    let request = target_request(core, target);
    // What an event may have expanded is bounded for each client, however many topics it holds
    // or how often it subscribes again: the topics share one budget (`spent`), and an `expand`
    // that is too much by itself is remembered on the client, so that it is paid for once.
    use std::sync::atomic::Ordering::Relaxed;
    let budget = crate::records::expand::Budget::EVENT;
    let spent = Arc::new(std::sync::atomic::AtomicUsize::new(member.spent_before));
    let mut query = std::borrow::Cow::Borrowed(&target.topic.query);
    if member.expand_dropped {
        query.to_mut().remove("expand");
    }
    let _slot = core.realtime.delivery_slot().await;
    // (the enrich handlers read what the event's record holds: it may be gone, or have changed
    // since)
    let (result, refused) = crate::records::marks::scope(async {
        crate::records::marks::remember(c, stored);
        let mut result = respond_event(core, target, &request, c, &record, &query, &spent).await;
        let mut refused = false;
        if let (Err(err), Some(_)) = (&result, &member.expand) {
            if crate::records::expand::is_budget_error(err) {
                // Either refusal ends this client's expands for the event, so that it pays
                // for one refusal at most however many topics it has or subscribes to (a
                // refused topic that is not remembered yet, or can't be, is not paid for
                // again by the client's others).
                spent.fetch_add(budget.copies + 1, Relaxed);
                // One that asked for more than an event may have by itself, whatever else
                // was spent, is remembered. Only the budget the client's other topics left is
                // not: a smaller event can fit.
                refused = crate::records::expand::is_own_budget_error(err);
            }
            query.to_mut().remove("expand");
            result = respond_event(core, target, &request, c, &record, &query, &spent).await;
        }
        (result, refused)
    })
    .await;
    drop(_slot);
    // a record the enrich handlers refuse, or fail on, isn't sent: what they would have hidden
    // of it is not known. A refusal leaves the event out; after a failure of the server the
    // stream ends, so that the client reconnects and loads what it missed.
    let mut record = match result {
        Ok(record) => record,
        Err(err) => {
            tracing::warn!(
                collection = %c.name,
                error = %err.message,
                "realtime enrich failed; the event isn't sent"
            );
            return Rendered {
                message: None,
                spent: spent.load(Relaxed) - member.spent_before,
                refused,
                lost: err.status.is_server_error(),
            };
        }
    };
    // `fields` as in the API; one that can't be parsed sends the record as is, as PocketBase
    if let Some(raw) = target.topic.query.get("fields").filter(|f| !f.is_empty()) {
        match crate::picker::Fields::parse(raw) {
            Ok(fields) => fields.pick_record(&mut record),
            Err(err) => tracing::debug!(error = %err, "realtime fields can't be parsed"),
        }
    }
    Rendered {
        message: Some(Message::new(
            target.topic.raw.clone(),
            json!({ "action": action.as_str(), "record": record }).to_string(),
        )),
        spent: spent.load(Relaxed) - member.spent_before,
        refused,
        lost: false,
    }
}

// ---------------------------------------------------------------------------
// the listener

/// Events read per query by the delivery task.
const EVENT_BATCH: usize = 500;
/// Events whose subscribers are checked and rendered at once (each takes a pooled connection
/// for a moment); they're still sent in order.
const EVENTS_IN_FLIGHT: usize = 8;
/// Delivery queries run at once, for all the events in flight together: as many as the events
/// took before their subscribers were checked and rendered several at a time.
const DELIVERY_QUERIES: usize = EVENTS_IN_FLIGHT;

/// The events the poller found: those committed after the snapshot `from` and by `to`.
struct Batch {
    from: String,
    to: String,
    ids: Vec<i64>,
    /// Where they and the snapshots were read.
    database: Arc<Database>,
}

impl Batch {
    /// Whether the database they were read from is still the one.
    fn is_current(&self, core: &Core) -> bool {
        core.realtime.database().origin == self.database.origin
    }
}

/// Starts the task delivering events: it reads them in batches, and checks and renders several
/// at a time, so one instance keeps up with many writes; each client still gets its events in
/// order. Returns where the listener sends event ids.
fn spawn_delivery(core: Weak<Core>) -> mpsc::Sender<Batch> {
    let (sender, mut receiver) = mpsc::channel::<Batch>(256);
    tokio::spawn(async move {
        let mut marked = tokio::time::Instant::now();
        let mut next: Option<Batch> = None;
        while let Some(mut batch) = match next.take() {
            Some(batch) => Some(batch),
            None => receiver.recv().await,
        } {
            // (whole batches: a position says that all of its events up to one have been sent)
            while batch.ids.len() < EVENT_BATCH {
                match receiver.try_recv() {
                    Ok(more) if more.database == batch.database => {
                        batch.ids.extend(more.ids);
                        batch.to = more.to;
                    }
                    Ok(more) => {
                        next = Some(more);
                        break;
                    }
                    Err(_) => break,
                }
            }
            batch.ids.sort_unstable();
            let Some(core) = core.upgrade() else { return };
            // nobody to deliver to on this instance: skip reading the events
            if core.realtime.client_count() == 0 {
                continue;
            }
            let gate = core.realtime.delivery_gate.clone();
            let _open = gate.lock().await;
            // (read from a database that is no longer the one: those it was for are gone)
            if !batch.is_current(&core) {
                continue;
            }
            let mut delivered = Ok(());
            for ids in batch.ids.chunks(EVENT_BATCH) {
                delivered = deliver_events(&core, ids, &batch).await;
                if delivered.is_err() {
                    break;
                }
            }
            if let Err(err) = delivered {
                tracing::error!(error = %format!("{err:#}"), "failed to deliver events");
                core.realtime
                    .disconnect_after_loss("events couldn't be read");
            } else if !batch.is_current(&core) {
                continue;
            } else if batch.ids.is_empty() || marked.elapsed() >= core.realtime.position_every() {
                mark(&core, &batch.to, &batch.database.server);
                marked = tokio::time::Instant::now();
            }
        }
    });
    sender
}

/// Tells the resumable clients that they have had everything committed by `snapshot`, taken in the
/// database `server`.
fn mark(core: &Core, snapshot: &str, server: &str) {
    let clients: Vec<(String, Arc<Client>)> = {
        let clients = core.realtime.clients.lock().expect("hub lock");
        clients
            .all
            .iter()
            .filter(|(_, c)| c.resumable.load(SeqCst))
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect()
    };
    let position = Position::at(snapshot);
    for (id, client) in clients {
        let auth = {
            let subscriptions = client.subscriptions.lock().expect("subscriptions lock");
            if subscriptions.topics.is_empty() {
                continue;
            }
            subscriptions.auth.clone().unwrap_or_default()
        };
        let Some(position) = resume::seal(core, &auth, &position, server) else {
            continue;
        };
        let mark = Message {
            id: Id::Position(position),
            mark: true,
            ..Message::new(POSITION_EVENT, "{}".into())
        };
        // (a client with no room for it is found too slow by its next event)
        if !client.deliver(mark) {
            tracing::debug!(client = %id, "no room to tell a realtime client its position");
        }
    }
}

/// An event as read from the outbox.
struct Change {
    id: i64,
    collection_id: String,
    action: String,
    record: Value,
    xid: u64,
}

impl Change {
    fn from(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get(0),
            collection_id: row.get(1),
            action: row.get(2),
            record: row.get(3),
            // (unreadable never happens; the event would then be sent)
            xid: row.get::<_, String>(4).parse().unwrap_or(u64::MAX),
        }
    }

    /// Its messages: for its subscribers, or for the client `only` that missed it.
    async fn prepare(self, core: &Arc<Core>, only: Option<&Resuming>) -> Vec<(Target, Message)> {
        if self.collection_id == crate::topics::EVENTS_COLLECTION {
            return match self.record {
                Value::Object(message) => prepare_published(core, &message, self.xid, only).await,
                _ => Vec::new(),
            };
        }
        match (Action::parse(&self.action), self.record) {
            (Some(action), Value::Object(record)) => {
                prepare(core, &self.collection_id, action, record, self.xid, only).await
            }
            _ => Vec::new(),
        }
    }
}

/// Delivers the events `ids` of a batch.
async fn deliver_events(core: &Arc<Core>, ids: &[i64], batch: &Batch) -> anyhow::Result<()> {
    use futures_util::StreamExt;
    if ids.is_empty() {
        return Ok(());
    }
    let rows = retried(
        core.realtime.retry_for(),
        "reading events",
        unavailable,
        || async {
            let client = delivery_connection(core).await?;
            Ok(client
                .query(
                    "SELECT id, collection_id, action, record, xid::text FROM _slonbase.events
                 WHERE id = ANY($1) ORDER BY id",
                    &[&ids],
                )
                .await?)
        },
    )
    .await?;
    // (the read may have been tried again until the database was another)
    if !batch.is_current(core) {
        return Ok(());
    }
    // (pruned while they waited: what they said is gone)
    if rows.len() < ids.len() {
        core.realtime
            .disconnect_after_loss("events were removed before they could be delivered");
        return Ok(());
    }
    crate::metrics::METRICS
        .realtime_events
        .fetch_add(rows.len() as u64, std::sync::atomic::Ordering::Relaxed);
    let mut prepared = stream::iter(rows)
        .map(|row| async move {
            let change = Change::from(&row);
            (change.id, change.prepare(core, None).await)
        })
        .buffered(EVENTS_IN_FLIGHT);
    while let Some((event, messages)) = prepared.next().await {
        // (the checks may have waited for a database that is now another: whoever subscribed to
        // that one gets nothing of this one)
        if !batch.is_current(core) {
            return Ok(());
        }
        let position = Position {
            from: batch.from.clone(),
            to: batch.to.clone(),
            event,
        };
        send(core, messages, &position, &batch.database.server);
    }
    Ok(())
}

/// How often new events are looked for without being told, after events or a wake (writes are
/// announced: by this instance's own commits, the other instances' notices and the triggers of
/// other programs' connections; the timer covers a notice that was lost).
const POLL_EVERY: Duration = Duration::from_millis(500);
/// The longest the poller may go without reading before events may have been removed unread
/// (a little short of how long they are kept).
const READ_GAP_MAX: Duration =
    Duration::from_secs(crate::scheduler::EVENT_RETENTION_SECS as u64 - 30);
/// And how often at most while nothing comes: the interval doubles up to this.
const POLL_IDLE: Duration = Duration::from_secs(5);
/// Writes announced to the other instances at most this often (one notice for all of them).
const ANNOUNCE_EVERY: Duration = Duration::from_millis(5);

/// The events committed since `since` (a snapshot), and the snapshot after them.
///
/// An event wasn't visible in `since` when its transaction was in progress then
/// (`pg_snapshot_xip`) or started after (`xid >= pg_snapshot_xmax`): two index lookups, so a
/// transaction left open for minutes (which holds back the snapshot's `xmin`) doesn't make each
/// read scan every event committed since. (Event ids don't follow transaction ids: a
/// transaction can take its event's id before its own id, so ids can't stand in for them.) The
/// next snapshot is taken by the same statement, so nothing committed in between is missed or
/// read twice.
///
/// With them, the ids of the collections they're of. The snapshot comes with the database it was
/// taken in, which was `known` the last time: when it is another one, the events say nothing.
async fn events_since(
    core: &Core,
    since: &str,
    known: &Database,
    again: bool,
) -> anyhow::Result<(Taken, Vec<i64>, Vec<String>)> {
    let client = core.db().get().await.map_err(db::describe_pool_error)?;
    let row = client
        .query_one(
            &format!(
                "WITH n AS (
                 SELECT e.id, e.collection_id FROM _slonbase.events e
                 WHERE e.xid >= pg_snapshot_xmax($1::text::pg_snapshot)
                 UNION
                 SELECT e.id, e.collection_id FROM _slonbase.events e
                 WHERE e.xid = ANY(ARRAY(SELECT pg_snapshot_xip($1::text::pg_snapshot)))
             )
             SELECT pg_current_snapshot()::text,
                    {},
                    coalesce((SELECT array_agg(id ORDER BY id) FROM n), '{{}}'),
                    coalesce((SELECT array_agg(DISTINCT collection_id) FROM n), '{{}}')",
                resume::ORIGIN
            ),
            &[&since],
        )
        .await?;
    let taken = Taken {
        snapshot: row.get(0),
        database: database(&client, row.get(1), known, again).await,
    };
    Ok((taken, row.get(2), row.get(3)))
}

/// The database of `origin`, as `known` or asked of the connection that said so. One that didn't
/// say its server is asked `again` only now and then: it may never, and logs an error each time.
async fn database(
    client: &tokio_postgres::Client,
    origin: String,
    known: &Database,
    again: bool,
) -> Database {
    if origin == known.origin && (!known.server.is_empty() || !again) {
        return known.clone();
    }
    let mut server = resume::server(client).await;
    // (a pooler can go on to another server between two statements)
    if !server.ends_with(&origin) {
        server.clear();
    }
    Database { origin, server }
}

/// Reads new events whenever woken, and otherwise every [`POLL_EVERY`], backing off to
/// [`POLL_IDLE`] while nothing comes (this instance's writes and the other instances' notices
/// wake it at once; the timer only covers a lost notification). Hands them to `delivery`.
fn spawn_poller(core: Weak<Core>, delivery: mpsc::Sender<Batch>) {
    tokio::spawn(async move {
        let mut since: Option<String> = None;
        let mut known: Arc<Database> = Default::default();
        let mut asked_at = tokio::time::Instant::now();
        let mut read_at = tokio::time::Instant::now();
        let mut every = POLL_EVERY;
        let mut sent_at = tokio::time::Instant::now();
        loop {
            let Some(core) = core.upgrade() else { return };
            let wake = core.realtime.poll.clone();
            let again = asked_at.elapsed() >= POSITION_EVERY;
            if again {
                asked_at = tokio::time::Instant::now();
            }
            let result = match &since {
                // from now on: what happened before is older than any subscription
                None => current_snapshot(&core, Some(&known))
                    .await
                    .map(|taken| (taken, Vec::new(), Vec::new())),
                Some(since) => events_since(&core, since, &known, again).await,
            };
            match result {
                Ok((taken, ids, collections)) => {
                    let Taken { snapshot, database } = taken;
                    let next = snapshot;
                    let another = database.origin != known.origin;
                    if *known != database {
                        known = Arc::new(database);
                        *core.realtime.database.lock().expect("database lock") = known.clone();
                    }
                    if another && since.is_some() {
                        // (`since` says nothing of this one, so neither do the events. Whoever
                        // subscribes after its streams have ended is sent what commits after
                        // `next`, which is what the next read asks for)
                        core.realtime
                            .disconnect_after_loss("the database has started again, or is another");
                        core.counts.changed();
                        read_at = tokio::time::Instant::now();
                        since = Some(next);
                        continue;
                    }
                    // (after longer than events are kept, some are gone unread: nothing says
                    // which, so every stream ends)
                    if since.is_some() && read_at.elapsed() >= READ_GAP_MAX {
                        core.realtime
                            .disconnect_after_loss("new events couldn't be read in time");
                    }
                    read_at = tokio::time::Instant::now();
                    let from = since.replace(next.clone());
                    let found = !ids.is_empty();
                    if !found {
                        every = (every * 2).min(POLL_IDLE);
                    } else {
                        every = POLL_EVERY;
                        // (written elsewhere, perhaps without a notice: those totals are stale)
                        for id in &collections {
                            core.counts.changed_in(id);
                        }
                    }
                    // (with nothing found, now and then: it tells the streams where they are)
                    if let Some(from) = from {
                        if found || sent_at.elapsed() >= core.realtime.position_every() {
                            sent_at = tokio::time::Instant::now();
                            let _ = delivery
                                .send(Batch {
                                    from,
                                    to: next,
                                    ids,
                                    database: known.clone(),
                                })
                                .await;
                        }
                    }
                }
                Err(err) => {
                    every = POLL_EVERY;
                    // (what was written isn't known, nor where: every total goes)
                    core.counts.changed();
                    tracing::debug!(error = %format!("{err:#}"), "failed to read new events")
                }
            }
            let wait = every.min(core.realtime.position_every());
            drop(core);
            if tokio::time::timeout(wait, wake.notified()).await.is_ok() {
                every = POLL_EVERY;
            }
        }
    });
}

/// The current snapshot, and where it was taken: in the database that was `known` the last time,
/// if that matters.
async fn current_snapshot(core: &Core, known: Option<&Database>) -> anyhow::Result<Taken> {
    let client = core.db().get().await.map_err(db::describe_pool_error)?;
    let sql = format!("SELECT pg_current_snapshot()::text, {}", resume::ORIGIN);
    let row = client.query_one(&sql, &[]).await?;
    let database = match known {
        Some(known) => database(&client, row.get(1), known, false).await,
        None => Database::default(),
    };
    Ok(Taken {
        snapshot: row.get(0),
        database,
    })
}

/// Tells the other instances (if there are any) that this one wrote, at most once per
/// [`ANNOUNCE_EVERY`]: they read the new events then.
fn spawn_announcer(core: Weak<Core>) {
    tokio::spawn(async move {
        loop {
            let Some(wake) = core.upgrade().map(|c| c.realtime.announce.clone()) else {
                return;
            };
            wake.notified().await;
            let Some(core) = core.upgrade() else { return };
            if core.realtime.other_instances() > 0 {
                if let Ok(client) = core.db().get().await {
                    if let Err(err) = cluster::send(&client, &ClusterMessage::Changed).await {
                        tracing::debug!(error = %err, "failed to announce a write");
                    }
                }
            }
            drop(core);
            tokio::time::sleep(ANNOUNCE_EVERY).await;
        }
    });
}

/// How often the settings are read again, whatever notifications arrived.
const SETTINGS_REFRESH_EVERY: Duration = Duration::from_secs(60);

/// Reads the settings again once a minute, apart from the listener (which may have no
/// connection): a change whose notification was lost, or a database restored from a backup
/// directly (not through this instance), is picked up, and the cache never stays behind it.
fn spawn_settings_refresh(core: Weak<Core>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SETTINGS_REFRESH_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await; // (the first tick is immediate: the settings were just loaded)
        loop {
            tick.tick().await;
            let Some(core) = core.upgrade() else { return };
            if !reload_settings(&core).await {
                keep_reloading_settings(&core);
            }
        }
    });
}

pub(crate) async fn reload_collections(core: &Core) {
    // A change made here while loading replaces the registry with one it read after its
    // own commit; this load may predate that, so it's discarded and read again (it may
    // also have been the only one to see another instance's change).
    for _ in 0..5 {
        let generation = core.registry_generation();
        match store::load_from_pool_with(&core.pool, core.secrets_key()).await {
            Ok(registry) => {
                if core.set_registry_if(generation, registry) {
                    return;
                }
            }
            Err(err) => {
                tracing::error!(error = %format!("{err:#}"), "failed to reload collections");
                return;
            }
        }
    }
}

/// How often the collections and the signing secret are compared with the database's.
const STATE_CHECK_EVERY: Duration = Duration::from_secs(5);

/// Compares them apart from the listener (which may have no connection, or a silent one): an
/// instance that misses a change, or fails to read it, keeps the old rules no longer than this.
fn spawn_state_check(core: Weak<Core>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(STATE_CHECK_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await; // (the first tick is immediate: they were just loaded)
        loop {
            tick.tick().await;
            let Some(core) = core.upgrade() else { return };
            if let Err(err) = core.follow_database().await {
                tracing::warn!(error = %format!("{err:#}"), "failed to compare the collections and signing secret with the database");
            }
        }
    });
}

/// Reads the settings again from the database. Returns whether they could be read (and so the
/// cache holds them or something newer), and not an error.
pub(crate) async fn reload_settings(core: &Arc<Core>) -> bool {
    let load = || async {
        let client = core.db().get().await.map_err(db::describe_pool_error)?;
        Settings::load(&client, core.secrets_key()).await
    };
    let failed = |err: anyhow::Error| {
        tracing::error!(error = %format!("{err:#}"), "failed to reload settings");
        false
    };
    match load().await {
        Ok(settings) => {
            if core.publish(settings, Accept::NotOlder).taken() {
                return true;
            }
            // older than what the cache holds: nearly always a read that a newer change
            // overtook, and then there is nothing to do. But it is also what the database
            // looks like after it went back to an earlier state (restored from a backup while
            // this ran): a read that starts now cannot be older than a revision that was
            // already published, unless it has. The cache is replaced only if nothing
            // replaced it since the read started (otherwise the answer may be a change that
            // was published meanwhile, and the read is tried again).
            let generation = core.settings_generation();
            match load().await {
                Ok(fresh) if fresh.revision < core.settings().revision => {
                    let (stored, held) = (fresh.revision, core.settings().revision);
                    if core.publish(fresh, Accept::Unreplaced(generation)).taken() {
                        tracing::warn!(
                            stored,
                            held,
                            "the stored settings are older than the ones held: the database went back to an earlier state, so they are taken from it"
                        );
                        true
                    } else {
                        false
                    }
                }
                Ok(fresh) => {
                    core.publish(fresh, Accept::NotOlder);
                    true
                }
                Err(err) => failed(err),
            }
        }
        Err(err) => failed(err),
    }
}

/// One task at a time reads something again until a read is published, and a request that
/// arrives while it is reading makes it read once more afterwards: what it was reading may
/// have been read before the change the request is about.
#[derive(Default)]
pub(crate) struct Retry {
    running: std::sync::atomic::AtomicBool,
    pending: std::sync::atomic::AtomicBool,
}

impl Retry {
    /// Notes that a read is owed. Returns whether the caller must start the task (none is
    /// running; a running one will see the request).
    fn request(&self) -> bool {
        self.pending.store(true, SeqCst);
        !self.running.swap(true, SeqCst)
    }

    /// The task: reads after `first_wait` (doubling to half a minute while reads fail) until
    /// one is published and no request came in meanwhile.
    async fn run<F, Fut>(&self, mut read: F, first_wait: Duration)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let mut wait = first_wait;
        loop {
            tokio::time::sleep(wait).await;
            // (what is asked for before this read is covered by it)
            self.pending.store(false, SeqCst);
            if read().await {
                wait = first_wait;
                self.running.store(false, SeqCst);
                // a request that came in during the read, or between the check and the store
                if self.pending.load(SeqCst) && !self.running.swap(true, SeqCst) {
                    continue;
                }
                return;
            }
            wait = (wait * 2).min(Duration::from_secs(30));
        }
    }
}

/// Reads the settings again, and goes on trying (a second later, doubling to half a minute)
/// until one read is published: for the cases where a change or a notification could not be
/// applied, and the cache must not stay without it once the database can be reached. One task
/// does this at a time, and a request that arrives while it reads makes it read again.
pub(crate) fn keep_reloading_settings(core: &Arc<Core>) {
    if core.realtime.settings_retry.request() {
        let core = core.clone();
        tokio::spawn(async move {
            core.realtime
                .settings_retry
                .run(|| reload_settings(&core), Duration::from_secs(1))
                .await;
        });
    }
}

#[cfg(test)]
mod retry_tests {
    use super::Retry;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn a_request_during_a_read_makes_it_read_again() {
        let retry = Arc::new(Retry::default());
        let reads = Arc::new(AtomicUsize::new(0));
        assert!(retry.request(), "the first request starts the task");
        let read = {
            let (retry, reads) = (retry.clone(), reads.clone());
            move || {
                let (retry, reads) = (retry.clone(), reads.clone());
                async move {
                    // the request arrives while the first read is going on
                    if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                        assert!(!retry.request(), "a task is running: it will see this");
                    }
                    true
                }
            }
        };
        retry.run(read, Duration::from_millis(1)).await;
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "read again after the request"
        );
        // and the task is done: a new request starts one
        assert!(retry.request());
    }

    #[tokio::test]
    async fn failed_reads_are_tried_again_until_one_works() {
        let retry = Retry::default();
        assert!(retry.request());
        let reads = Arc::new(AtomicUsize::new(0));
        let read = {
            let reads = reads.clone();
            move || {
                let reads = reads.clone();
                async move { reads.fetch_add(1, Ordering::SeqCst) >= 2 }
            }
        };
        retry.run(read, Duration::from_millis(1)).await;
        assert_eq!(reads.load(Ordering::SeqCst), 3);
    }
}

/// Tests the path every instance relies on to stay in step (schema, settings, realtime, rate
/// limits): sends this instance a notification through the database and waits for it to come
/// back on the listener. It doesn't when something between slonbase and PostgreSQL can't carry
/// `LISTEN`, a pooler in transaction mode above all, and nothing else would notice: requests
/// keep working, and the instances quietly stop seeing each other's changes.
pub async fn check_sync(core: &Core) {
    use std::sync::atomic::Ordering::Relaxed;
    let hub = &core.realtime;
    let n = hub.ping_sent.fetch_add(1, Relaxed) + 1;
    let sent = async {
        let client = core.db().get().await.map_err(db::describe_pool_error)?;
        let ping = ClusterMessage::Ping {
            instance: hub.instance.clone(),
            n,
        };
        cluster::send(&client, &ping).await?;
        anyhow::Ok(())
    };
    if sent.await.is_err() {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let received = loop {
        if hub.ping_seen.load(Relaxed) >= n {
            break true;
        }
        if tokio::time::Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    let before = hub.sync.swap(if received { 1 } else { 2 }, Relaxed);
    // the listener's connection may be dead without saying so: it is replaced after two tests
    // in a row failed (one can fail while the listener is busy), less often while that doesn't
    // help (a pooler that can't carry `LISTEN`)
    if received {
        hub.failed_tests.store(0, Relaxed);
        hub.patience.store(0, Relaxed);
    } else {
        let failed = hub.failed_tests.fetch_add(1, Relaxed) + 1;
        let patience = hub.patience.load(Relaxed);
        if failed >= 2 << patience {
            hub.failed_tests.store(0, Relaxed);
            hub.patience.store((patience + 1).min(3), Relaxed);
            hub.silent.notify_one();
        }
    }
    if !received && before != 2 {
        tracing::warn!(
            "this instance didn't get back a notification it sent through PostgreSQL: changes made through other instances won't reach it. \
             A connection pooler in transaction mode (PgBouncer) can't carry LISTEN: set database.listen_url \
             (--database-listen-url) to a direct connection, see the scaling guide"
        );
    } else if received && before == 2 {
        tracing::info!("notifications through PostgreSQL arrive again");
    }
}

/// What this instance tells the others about itself with each heartbeat, for Health: small and
/// cheap to read (a file in `/proc`, counters), and only what helps tell the instances apart.
fn instance_info(core: &Core) -> serde_json::Value {
    let pool = core.db().status();
    // (seconds, not a date: Health compares clocks no further than the database's)
    let uptime = (*crate::metrics::STARTED)
        .elapsed()
        .unwrap_or_default()
        .as_secs();
    serde_json::json!({
        "host": crate::status::host_name(),
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSeconds": uptime,
        "memoryBytes": crate::status::memory(),
        "pool": { "inUse": pool.size.saturating_sub(pool.available), "max": pool.max_size },
        "realtimeClients": core.realtime.client_count(),
        "sync": match core.realtime.sync_state() {
            SyncState::Working => "ok",
            SyncState::Broken => "broken",
            SyncState::Unknown => "unknown",
        },
    })
}

/// Marks this instance as live (every 20 seconds, from the listener), so other instances
/// forward subscribe requests to it, shows it on their Health pages, and counts the others (for
/// shared rate limits).
async fn heartbeat(core: &Core) {
    let beat = async {
        let client = core.db().get().await.map_err(db::describe_pool_error)?;
        let others: i64 = client
            .query_one(
                "WITH beat AS (INSERT INTO _slonbase.instances (id, info) VALUES ($1, $2) \
                     ON CONFLICT (id) DO UPDATE SET seen = now(), info = $2) \
                 SELECT count(*) FROM _slonbase.instances WHERE id <> $1 AND seen > now() - interval '60 seconds'",
                &[&core.realtime.instance, &instance_info(core)],
            )
            .await?
            .get(0);
        core.realtime
            .others
            .store(others as usize, std::sync::atomic::Ordering::Relaxed);
        if !core
            .realtime
            .announced
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            cluster::send(&client, &ClusterMessage::Instance).await?;
        }
        anyhow::Ok(())
    };
    if let Err(err) = beat.await {
        tracing::debug!(error = %format!("{err:#}"), "failed to record the instance heartbeat");
    }
}

/// What this instance does with a message from the cluster bus (from another instance, or from
/// itself: every listener hears every message).
async fn handle(core: &Arc<Core>, message: ClusterMessage) {
    match message {
        // something was written: read it (the events say which totals are stale)
        ClusterMessage::Changed => {
            core.realtime.poll.notify_one();
            core.realtime.dispatch.notify_one();
        }
        ClusterMessage::Queued => core.queue.wake(),
        // data changed where no event says (a TRUNCATE): every total
        ClusterMessage::CountsStale => core.counts.changed(),
        ClusterMessage::CountsStaleIn(collection) => core.counts.changed_in(&collection),
        ClusterMessage::Collections => reload_collections(core).await,
        ClusterMessage::Settings => {
            if !reload_settings(core).await {
                keep_reloading_settings(core);
            }
        }
        // another instance restored a backup
        ClusterMessage::Restored => {
            if let Err(err) = core.reload_and_notify_hooks().await {
                tracing::error!(error = %format!("{err:#}"), "failed to reload after a restore");
            }
        }
        ClusterMessage::OAuth2(data) => {
            let state = serde_json::from_str::<Value>(&data)
                .ok()
                .and_then(|v| v["state"].as_str().map(str::to_string));
            if let Some(state) = state {
                send_to_client(core, &state, OAUTH2_TOPIC, data);
            }
        }
        // the self-test: this instance's own ping coming back
        ClusterMessage::Ping { instance, n } => {
            if instance == core.realtime.instance {
                core.realtime
                    .ping_seen
                    .fetch_max(n, std::sync::atomic::Ordering::Relaxed);
            }
        }
        // an instance started: count it
        ClusterMessage::Instance => heartbeat(core).await,
        ClusterMessage::Forward {
            id,
            instance,
            client,
        } => handle_forward(core, id, &instance, client),
        ClusterMessage::Holding { id } => {
            if let Some(waiting) = core
                .realtime
                .forwards
                .lock()
                .expect("forwards lock")
                .get(&id)
            {
                let _ = waiting.send(Answer::Holding);
            }
        }
        ClusterMessage::Forwarded { id, held } => {
            let waiting = core
                .realtime
                .forwards
                .lock()
                .expect("forwards lock")
                .get(&id)
                .cloned();
            if let Some(waiting) = waiting {
                let _ = waiting.send(Answer::Done(held));
            }
        }
    }
}

/// Runs the listener until the core is dropped: delivers events, reloads collections and
/// settings changed by other instances, runs the [scheduler]'s clocks, and
/// reconnects with backoff (catching up on events and changes it may have missed).
pub fn spawn_listener(core: &Arc<Core>, url: String, cfg: DatabaseConfig) {
    let weak = Arc::downgrade(core);
    let cleaner = scheduler::Cleaner::default();
    let stop = core.realtime.stop_listening.clone();
    let delivery = spawn_delivery(weak.clone());
    spawn_poller(weak.clone(), delivery);
    spawn_announcer(weak.clone());
    spawn_settings_refresh(weak.clone());
    spawn_state_check(weak.clone());
    let silent = core.realtime.silent.clone();
    crate::events::spawn(weak.clone());
    tokio::spawn(async move {
        let mut delay = Duration::from_secs(1);
        // (the first connection counts as one that was missing: a change committed after this
        // instance read the collections and before its connection listened would otherwise
        // never reach it)
        let mut disconnected_at: Option<chrono::DateTime<chrono::Utc>> = Some(chrono::Utc::now());
        let mut first_connection = true;
        // one attempt to connect, after a wait
        let connect = |wait: Duration| {
            let (url, cfg) = (url.clone(), cfg.clone());
            Box::pin(async move {
                tokio::time::sleep(wait).await;
                // (the driver's own limit covers opening the socket only: a server or pooler
                // that then says nothing would keep the attempt, and the clocks, waiting)
                tokio::time::timeout(LISTEN_TIMEOUT, cluster::subscribe(&url, &cfg))
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer to the attempt to listen")))
            })
        };
        let mut connecting = Some(connect(Duration::ZERO));
        let mut messages: Option<cluster::Subscription> = None;
        // the clocks run whether or not this instance can listen: the schedule and the
        // cleanups only need the pool. They start once the first attempt has ended, so what
        // is due is run with what was read after listening
        let mut clocks: Option<scheduler::Clocks> = None;

        loop {
            if weak.strong_count() == 0 {
                return;
            }
            tokio::select! {
                _ = stop.notified() => return,
                subscribed = async { connecting.as_mut().expect("connecting").await },
                    if connecting.is_some() =>
                {
                    clocks.get_or_insert_with(scheduler::Clocks::start);
                    let subscription = match subscribed {
                        Ok(subscription) => subscription,
                        Err(err) => {
                            tracing::warn!(error = %format!("{err:#}"), retry_in = ?delay, "realtime listener failed to connect");
                            if let Some(core) = weak.upgrade() {
                                core.realtime.set_listening(false);
                            }
                            connecting = Some(connect(delay));
                            delay = (delay * 2).min(Duration::from_secs(30));
                            continue;
                        }
                    };
                    connecting = None;
                    messages = Some(subscription);
                    delay = Duration::from_secs(1);

                    // catch up on what happened while not listening (read after LISTEN is
                    // active, so nothing falls between the reading and the first notification)
                    if let (Some(_), Some(core)) = (disconnected_at.take(), weak.upgrade()) {
                        core.realtime.set_listening(true);
                        if std::mem::take(&mut first_connection) {
                            tracing::debug!(
                                "realtime listener connected, reading what changed before it listened"
                            );
                        } else {
                            tracing::info!("realtime listener reconnected, catching up");
                        }
                        reload_collections(&core).await;
                        if !reload_settings(&core).await {
                            keep_reloading_settings(&core);
                        }
                        // (missed events: the poller reads them by snapshot, whatever happened)
                        core.realtime.poll.notify_one();
                        core.realtime.dispatch.notify_one();
                        spawn_check(weak.clone());
                    }
                }
                // nothing arrives on this connection (see [`check_sync`])
                _ = silent.notified(), if messages.is_some() => {
                    messages = None;
                }
                message = async { messages.as_mut().expect("listening").recv().await },
                    if messages.is_some() =>
                {
                    match message {
                        Some(message) => {
                            let Some(core) = weak.upgrade() else { return };
                            handle(&core, message).await;
                        }
                        None => messages = None,
                    }
                }
                tick = async { clocks.as_mut().expect("started").tick().await },
                    if clocks.is_some() =>
                {
                    let Some(core) = weak.upgrade() else { return };
                    match tick {
                        scheduler::Tick::Schedule => {
                            heartbeat(&core).await;
                            if messages.is_some() {
                                spawn_check(weak.clone());
                            }
                            // without the listener, a job switched off or paused elsewhere is
                            // only seen by reading: what is due is decided from the stored
                            // settings, and nothing runs while they can't be read
                            if messages.is_some() || reload_settings(&core).await {
                                scheduler::run_due(&core).await;
                            }
                        }
                        scheduler::Tick::CleanUp => cleaner.run(&core),
                    }
                }
            }
            if messages.is_none() && connecting.is_none() {
                disconnected_at = Some(chrono::Utc::now());
                if let Some(core) = weak.upgrade() {
                    core.realtime.set_listening(false);
                }
                tracing::warn!("realtime listener disconnected, reconnecting");
                connecting = Some(connect(Duration::ZERO));
            }
        }
    });
}

/// How long one attempt to listen may take.
const LISTEN_TIMEOUT: Duration = Duration::from_secs(15);

/// Runs [`check_sync`] in a task of its own: the answer comes back through the listener.
fn spawn_check(core: std::sync::Weak<Core>) {
    tokio::spawn(async move {
        if let Some(core) = core.upgrade() {
            check_sync(&core).await;
        }
    });
}

#[cfg(test)]
mod tests {
    /// Each step of a delivery has its own time to wait for the database: one that used it up
    /// leaves the next all of its own.
    #[tokio::test]
    async fn a_later_failure_is_retried_after_an_earlier_one_gave_up() {
        use super::{retried, unreachable_database};
        let retry_for = std::time::Duration::from_millis(300);
        let refused = || crate::db::describe_pool_error(deadpool_postgres::PoolError::Closed);
        retried(retry_for, "a step", unreachable_database, || async {
            Err::<(), _>(refused())
        })
        .await
        .unwrap_err();
        tokio::time::sleep(retry_for).await;
        let mut attempts = 0;
        retried(retry_for, "another", unreachable_database, || {
            attempts += 1;
            let failed = (attempts == 1).then(refused);
            async { failed.map_or(Ok(()), Err) }
        })
        .await
        .unwrap();
        assert_eq!(attempts, 2);
    }

    #[test]
    fn a_snapshot_saw_what_had_committed() {
        let snapshot = super::Snapshot::parse("100:105:101,103").unwrap();
        for seen in [3, 100, 102, 104] {
            assert!(snapshot.saw(seen), "{seen}");
        }
        for unseen in [101, 103, 105, 200] {
            assert!(!snapshot.saw(unseen), "{unseen}");
        }
        assert!(super::Snapshot::parse("7:7:").unwrap().saw(6));
        assert!(!super::Snapshot::default().saw(1));
    }

    use super::*;

    #[test]
    fn parses_topics() {
        let t = Topic::parse("posts/*").unwrap();
        assert_eq!(
            (t.collection.as_str(), t.record_id.as_deref()),
            ("posts", None)
        );
        let t = Topic::parse("posts").unwrap();
        assert_eq!(t.record_id, None);
        let t = Topic::parse("posts/abc123").unwrap();
        assert_eq!(t.record_id.as_deref(), Some("abc123"));

        let raw = format!(
            "posts/*?options={}",
            form_urlencoded::byte_serialize(
                br#"{"query":{"filter":"a = 1","n":5},"headers":{"X-Test":"y"}}"#
            )
            .collect::<String>()
        );
        let t = Topic::parse(&raw).unwrap();
        assert_eq!(t.raw, raw);
        assert_eq!(t.query.get("filter").map(String::as_str), Some("a = 1"));
        assert_eq!(t.query.get("n").map(String::as_str), Some("5"));
        assert_eq!(t.headers.get("x_test").map(String::as_str), Some("y"));

        // names that normalize alike leave the last one, whatever the parse
        let raw = format!(
            "posts/*?options={}",
            form_urlencoded::byte_serialize(br#"{"headers":{"X-Pass":"a","x_pass":"b"}}"#)
                .collect::<String>()
        );
        for _ in 0..50 {
            let t = Topic::parse(&raw).unwrap();
            assert_eq!(t.headers.get("x_pass").map(String::as_str), Some("b"));
        }

        for bad in ["", "/x", "posts/", "posts/a/b", "posts?options=notjson"] {
            assert!(Topic::parse(bad).is_none(), "{bad}");
        }
    }
}

#[cfg(test)]
mod topic_tests {
    use super::*;

    #[test]
    fn a_topic_sent_again_is_one_subscription() {
        let sent: Vec<String> = ["posts/*", "posts/*", "users/abc", "posts/*", "users/abc"]
            .iter()
            .cycle()
            .take(MAX_SUBSCRIPTIONS)
            .map(|t| t.to_string())
            .collect();
        let topics = parse_topics(&json!(sent)).unwrap();
        let raw: Vec<&str> = topics.iter().map(|t| t.raw.as_str()).collect();
        assert_eq!(raw, ["posts/*", "users/abc"]);
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;

    fn subscribe(hub: &Hub, id: &str, topics: &[&str]) {
        let client = hub.get(id).unwrap();
        let topics = parse_topics(&json!(topics)).unwrap();
        hub.update_subscriptions(id, &client, |s| s.topics = topics);
    }

    fn ids(hub: &Hub, collections: &[&str]) -> Vec<String> {
        let mut ids: Vec<String> = hub
            .subscribed_to(collections)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn events_look_only_at_the_clients_of_their_collection() {
        let hub = Hub::default();
        let _a = hub.register("a", None).unwrap();
        let _b = hub.register("b", None).unwrap();
        let _c = hub.register("c", None).unwrap();
        subscribe(&hub, "a", &["Posts/*", "users/x"]);
        subscribe(&hub, "b", &["posts/1", "pbc_123/*"]);
        subscribe(&hub, "c", &["custom/news"]);
        // (a name matches in any case, an id as it is: the topics are checked again)
        assert_eq!(ids(&hub, &["pbc_123", "posts"]), ["a", "b"]);
        assert_eq!(ids(&hub, &["users"]), ["a"]);
        assert_eq!(ids(&hub, &["custom"]), ["c"]);
        assert!(ids(&hub, &["other"]).is_empty());

        // new subscriptions replace the old ones, and a client that goes is forgotten
        subscribe(&hub, "a", &["users/*"]);
        assert_eq!(ids(&hub, &["posts"]), ["b"]);
        hub.remove("b");
        assert!(ids(&hub, &["posts", "pbc_123"]).is_empty());
        assert_eq!(ids(&hub, &["users"]), ["a"]);

        // a client removed while it subscribes isn't indexed again
        let client = hub.get("a").unwrap();
        hub.remove("a");
        let topics = parse_topics(&json!(["posts/*"])).unwrap();
        hub.update_subscriptions("a", &client, |s| s.topics = topics);
        assert!(ids(&hub, &["posts", "users"]).is_empty());
        hub.disconnect_all();
        assert!(hub.clients.lock().unwrap().by_collection.is_empty());
    }
}

#[cfg(test)]
mod client_id_tests {
    use super::is_client_id;

    #[test]
    fn only_the_ids_connect_makes_are_forwarded() {
        assert!(is_client_id(&crate::ids::random_id(40)));
        for bad in [
            "",
            "abc",
            &"A".repeat(40),
            &"a".repeat(41),
            &"a-".repeat(20),
        ] {
            assert!(!is_client_id(bad), "{bad}");
        }
    }
}
