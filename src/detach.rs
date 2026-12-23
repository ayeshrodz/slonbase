//! Work that has to finish even when its client leaves. A request is dropped, wherever it is,
//! when the connection closes: a restore would be left with the database restored and the old
//! files, a backup unfinished, a write's stored files with nothing that refers to them, and a
//! committed write without its after-success hooks. So once a request of a route that does such
//! work has got as far as its handler ([`layer`]), what is left of it (the logging and metrics
//! around it included, [`outlive_client`]) goes on in a task of its own if the client leaves,
//! and a stop waits for it (see [`crate::queue::drain`]). Until then, while it waits for its
//! turn or is being authorized, it goes with its client.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use tokio::sync::watch;

use crate::app::App;

/// How much is running that a stop waits for: requests that go on without their client, and
/// the hooks and emails that run after an answer.
#[derive(Clone, Default)]
pub(crate) struct Running(Arc<AtomicUsize>);

impl Running {
    pub(crate) fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    pub(crate) fn enter(&self) -> Entered {
        self.0.fetch_add(1, Ordering::SeqCst);
        Entered(self.0.clone())
    }
}

pub(crate) struct Entered(Arc<AtomicUsize>);

impl Drop for Entered {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What a request's parts know about whether it outlives its client.
#[derive(Clone)]
struct Outlives {
    /// Set once it has to go on.
    goes_on: Arc<Mutex<Option<Entered>>>,
    /// Turns true when the client has left.
    left: watch::Receiver<bool>,
}

tokio::task_local! {
    static REQUEST: Outlives;
}

/// Runs a step of a request that nothing depends on yet, such as waiting for a turn: `None`
/// when the client leaves first.
pub(crate) async fn while_client_waits<F: Future>(step: F) -> Option<F::Output> {
    let Ok(mut left) = REQUEST.try_with(|r| r.left.clone()) else {
        return Some(step.await);
    };
    tokio::select! {
        biased;
        // (first: a turn that came free after the client left isn't taken up)
        Ok(_) = left.wait_for(|left| *left) => None,
        output = step => Some(output),
    }
}

/// What is left of a request, taken on in a task of its own if it is dropped unfinished.
struct Outliving {
    rest: Option<Pin<Box<dyn Future<Output = Response> + Send>>>,
    goes_on: Arc<Mutex<Option<Entered>>>,
    left: watch::Sender<bool>,
}

impl Future for Outliving {
    type Output = Response;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Response> {
        let rest = self.rest.as_mut().expect("polled after it was ready");
        let response = std::task::ready!(rest.as_mut().poll(cx));
        self.rest = None;
        Poll::Ready(response)
    }
}

impl Drop for Outliving {
    fn drop(&mut self) {
        let Some(rest) = self.rest.take() else { return };
        // (a panic went through it: it can't be run further)
        if std::thread::panicking() {
            return;
        }
        let goes_on = self.goes_on.lock().expect("request lock").take();
        if let (Some(running), Ok(runtime)) = (goes_on, tokio::runtime::Handle::try_current()) {
            let _ = self.left.send(true);
            runtime.spawn(async move {
                let _running = running;
                rest.await;
            });
        }
    }
}

/// The outermost layer: lets a request that [`layer`] marked outlive its client.
pub(crate) async fn outlive_client(mut request: Request, next: Next) -> Response {
    let (left, watching) = watch::channel(false);
    let shared = Outlives {
        goes_on: Default::default(),
        left: watching,
    };
    let goes_on = shared.goes_on.clone();
    request.extensions_mut().insert(shared.clone());
    Outliving {
        rest: Some(Box::pin(REQUEST.scope(shared, next.run(request)))),
        goes_on,
        left,
    }
    .await
}

/// Marks a request that writes: from here on it finishes. Reads are left as they are.
pub(crate) async fn layer(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let read = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if let (false, Ok(core), Some(shared)) =
        (read, app.core(), request.extensions().get::<Outlives>())
    {
        shared
            .goes_on
            .lock()
            .expect("request lock")
            .get_or_insert_with(|| core.detached.enter());
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_step_that_is_ready_is_not_run_for_a_client_that_has_left() {
        let (tell, left) = watch::channel(false);
        let request = Outlives {
            goes_on: Default::default(),
            left,
        };
        REQUEST
            .scope(request, async {
                assert_eq!(while_client_waits(async { 1 }).await, Some(1));
                tell.send(true).unwrap();
                assert_eq!(while_client_waits(async { 1 }).await, None);
            })
            .await;
    }
}
