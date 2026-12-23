//! What made a change: the automations a chain of changes went through, and who asked for it
//! (kept in a collection's history, as `slonbase.actor`).
//!
//! An automation that runs when a record changes can change records itself, and so start
//! automations, itself included. So that this ends, what an automation's run writes is marked
//! with its chain (`slonbase.origin`, set for the transaction; the trigger that records the
//! change copies it into the event), and the dispatcher starts no automation a second time in
//! a chain, nor any chain longer than [`MAX_DEPTH`] (see [`crate::events`]).
//!
//! The chain travels with the work, not with the connection: it is a value of the task that
//! runs the automation ([`scope`]), handed to the JavaScript thread that runs a handler for it
//! ([`set_thread`]), and written into each transaction that writes records ([`mark`]). What a
//! run does through another server (a URL it calls that writes back through the API) is not
//! marked; the limit on waiting runs bounds that.

use std::cell::RefCell;
use std::future::Future;
use std::net::IpAddr;

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use serde_json::json;

use crate::auth::RequestAuth;
use crate::guard::ClientIp;

/// The most automations a chain of changes goes through.
pub const MAX_DEPTH: usize = 3;

tokio::task_local! {
    static CLIENT_IP: Option<IpAddr>;
    static CHAIN: String;
    static ACTOR: RefCell<Option<String>>;
}

thread_local! {
    static THREAD_CHAIN: RefCell<Option<String>> = const { RefCell::new(None) };
    static THREAD_ACTOR: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The chain of what is running here, if an automation started it: automation ids, comma
/// separated, the first being the one whose trigger was a change nobody's automation made.
pub fn current() -> Option<String> {
    CHAIN
        .try_with(|chain| chain.clone())
        .ok()
        .or_else(|| THREAD_CHAIN.with(|chain| chain.borrow().clone()))
}

/// Runs `work` as part of `chain`.
pub async fn scope<F: Future>(chain: String, work: F) -> F::Output {
    CHAIN.scope(chain, work).await
}

/// Sets the chain of what this thread runs (a JavaScript runtime's thread, for the handler it
/// was given), or clears it.
pub fn set_thread(chain: Option<String>) {
    THREAD_CHAIN.with(|slot| *slot.borrow_mut() = chain);
}

/// Who the request this is part of signed in as (JSON), if it did.
pub fn actor() -> Option<String> {
    ACTOR
        .try_with(|actor| actor.borrow().clone())
        .ok()
        .flatten()
        .or_else(|| THREAD_ACTOR.with(|actor| actor.borrow().clone()))
}

/// Runs `work` for `actor` (who may also be told later, by [`signed_in`]).
pub async fn scope_actor<F: Future>(actor: Option<String>, work: F) -> F::Output {
    ACTOR.scope(RefCell::new(actor), work).await
}

/// [`set_thread`], for the actor.
pub fn set_thread_actor(actor: Option<String>) {
    THREAD_ACTOR.with(|slot| *slot.borrow_mut() = actor);
}

/// Notes who the running request signed in as.
pub fn signed_in(auth: &RequestAuth) {
    let actor = if let Some(key) = &auth.credential.api_key {
        json!({ "type": "apiKey", "id": key })
    } else if let Some(superuser) = &auth.superuser {
        json!({ "type": "superuser", "id": superuser.str("id") })
    } else if let Some(record) = &auth.record {
        json!({ "type": "record", "collectionId": record.collection.id, "id": record.str("id") })
    } else {
        return;
    };
    let _ = ACTOR.try_with(|slot| *slot.borrow_mut() = Some(actor.to_string()));
}

/// The address of the client of the running request, as the guard worked it out.
pub(crate) fn client_ip() -> Option<IpAddr> {
    CLIENT_IP.try_with(|ip| *ip).ok().flatten()
}

/// `work` with the running request's client address and what its hooks hid and saw, for a
/// task of its own that does the request's work.
pub(crate) fn carry<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let (ip, seen) = (client_ip(), crate::records::marks::current());
    CLIENT_IP.scope(ip, crate::records::marks::within(seen, work))
}

/// Gives each request a place for who it signed in as and for what its hooks hide, and keeps
/// its client's address.
pub async fn layer(request: Request, next: Next) -> Response {
    let ip = request.extensions().get::<ClientIp>().and_then(|ip| ip.0);
    CLIENT_IP
        .scope(
            ip,
            crate::records::marks::scope(scope_actor(None, next.run(request))),
        )
        .await
}

/// `chain` with `automation` added.
pub fn extended(chain: Option<&str>, automation: &str) -> String {
    match chain.filter(|c| !c.is_empty()) {
        Some(chain) => format!("{chain},{automation}"),
        None => automation.to_string(),
    }
}

/// Whether a change made by `chain` may start `automation`: not one already in the chain, and
/// not past the depth.
pub fn may_start(chain: Option<&str>, automation: &str) -> bool {
    let Some(chain) = chain.filter(|c| !c.is_empty()) else {
        return true;
    };
    let ids: Vec<&str> = chain.split(',').collect();
    ids.len() < MAX_DEPTH && !ids.contains(&automation)
}

/// Marks the transaction with the chain of what is running and who asked for it, when there is
/// one. Called where a transaction that writes records begins.
pub async fn mark<C: deadpool_postgres::GenericClient>(
    tx: &C,
) -> Result<(), tokio_postgres::Error> {
    if let Some(chain) = current() {
        tx.execute("SELECT set_config('slonbase.origin', $1, true)", &[&chain])
            .await?;
    }
    if let Some(actor) = actor() {
        tx.execute("SELECT set_config('slonbase.actor', $1, true)", &[&actor])
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chain_ends() {
        assert!(may_start(None, "user:a"));
        assert!(may_start(Some(""), "user:a"));
        assert!(!may_start(Some("user:a"), "user:a"));
        assert!(may_start(Some("user:a"), "user:b"));
        assert!(!may_start(Some("user:a,user:b"), "user:a"));
        assert!(may_start(Some("user:a,user:b"), "user:c"));
        // three automations deep, nothing more starts
        assert!(!may_start(Some("user:a,user:b,user:c"), "user:d"));
        assert_eq!(extended(None, "user:a"), "user:a");
        assert_eq!(extended(Some("user:a"), "user:b"), "user:a,user:b");
    }

    #[tokio::test]
    async fn the_chain_goes_with_the_task() {
        assert_eq!(current(), None);
        let inside = scope("user:a".into(), async { current() }).await;
        assert_eq!(inside.as_deref(), Some("user:a"));
        assert_eq!(current(), None);
        set_thread(Some("user:b".into()));
        assert_eq!(current().as_deref(), Some("user:b"));
        set_thread(None);
        assert_eq!(current(), None);
    }
}
