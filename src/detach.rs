//! Work that has to finish even when its client leaves. A request is dropped, wherever it is,
//! when the connection closes: a restore would be left with the database restored and the old
//! files, a backup unfinished, a write's stored files with nothing that refers to them, and a
//! committed write without its after-success hooks. The routes that do such work run in a task of
//! their own ([`layer`]), which the request only waits for; a stop waits for it too (see
//! [`crate::queue::drain`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use tracing::Instrument;

use crate::app::App;

/// The turn of a heavy write (see [`crate::http_policy::heavy_turn`]), which the request
/// carries so that it is kept as long as the work runs, whether or not the client stays.
#[derive(Clone)]
pub(crate) struct HeavyTurn {
    _permit: Arc<tokio::sync::OwnedSemaphorePermit>,
}

impl HeavyTurn {
    pub(crate) fn new(permit: tokio::sync::OwnedSemaphorePermit) -> Self {
        Self {
            _permit: Arc::new(permit),
        }
    }
}

/// How many requests' work is running in a task of its own.
#[derive(Clone, Default)]
pub(crate) struct Running(Arc<AtomicUsize>);

impl Running {
    pub(crate) fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    fn enter(&self) -> Entered {
        self.0.fetch_add(1, Ordering::SeqCst);
        Entered(self.0.clone())
    }
}

struct Entered(Arc<AtomicUsize>);

impl Drop for Entered {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs the rest of a request that writes in a task of its own. Reads are left as they are.
pub(crate) async fn layer(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let read = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    let core = match app.core() {
        Ok(core) if !read => core,
        _ => return next.run(request).await,
    };
    let running = core.detached.enter();
    let turn = request.extensions().get::<HeavyTurn>().cloned();
    let work = async move {
        let _running = running;
        let _turn = turn;
        next.run(request).await
    };
    // (what the request's own task knows about the work goes with it)
    let work = crate::nest::scope(crate::nest::current(), work);
    let work = crate::origin::scope_actor(crate::origin::actor(), work);
    let chain = crate::origin::current();
    let work = async move {
        match chain {
            Some(chain) => crate::origin::scope(chain, work).await,
            None => work.await,
        }
    };
    match tokio::spawn(work.in_current_span()).await {
        Ok(response) => response,
        // (a panic goes on in the request, as it would without the task)
        Err(err) => std::panic::resume_unwind(err.into_panic()),
    }
}
