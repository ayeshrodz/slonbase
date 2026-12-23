//! A time limit for reading request bodies, so that a client that sends its body slowly, or
//! stops sending, doesn't hold what the request holds (memory for uploads, a turn to write).
//!
//! Only the time spent waiting for the client counts: a handler that reads slowly, because it
//! loads rows or writes a file as it goes, doesn't use up the client's time.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use http_body::{Frame, SizeHint};
use tokio::time::{Instant, Sleep};

/// The error of a body that stopped arriving, or arrived too slowly.
#[derive(Debug, thiserror::Error)]
#[error("the request body arrived too slowly")]
pub struct TooSlow;

/// Whether an error from reading a body comes from [`TooSlow`].
pub fn is_too_slow(error: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(error), |e| e.source()).any(|e| e.is::<TooSlow>())
}

/// `body` with the limit: no wait for data longer than `timeout`, and at least `min_rate`
/// bytes a second over every `timeout` of waiting (0: no minimum). A `timeout` of zero: no
/// limit at all.
pub fn limited(body: Body, timeout: Duration, min_rate: u64) -> Body {
    if timeout.is_zero() || body.is_end_stream() {
        return body;
    }
    Body::new(Timed {
        body,
        timeout,
        min_bytes: min_rate.saturating_mul(timeout.as_secs()),
        waited: Duration::ZERO,
        received: 0,
        waiting: None,
        timer: None,
    })
}

struct Timed {
    body: Body,
    timeout: Duration,
    /// What must arrive in each `timeout` of waiting.
    min_bytes: u64,
    /// The time waited, and the bytes received, since the minimum was last met.
    waited: Duration,
    received: u64,
    /// Since when data has been awaited: in all, and in the current window.
    waiting: Option<(Instant, Instant)>,
    timer: Option<Pin<Box<Sleep>>>,
}

impl HttpBody for Timed {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = &mut *self;
        if let Poll::Ready(frame) = Pin::new(&mut this.body).poll_frame(cx) {
            if let Some((_, counted_from)) = this.waiting.take() {
                this.waited += counted_from.elapsed();
            }
            if let Some(Ok(frame)) = &frame {
                this.received += frame.data_ref().map_or(0, |d| d.len() as u64);
            }
            return Poll::Ready(frame);
        }
        let too_slow = || Poll::Ready(Some(Err(axum::Error::new(TooSlow))));
        loop {
            let now = Instant::now();
            let (since, counted_from) = *this.waiting.get_or_insert((now, now));
            if now - since >= this.timeout {
                return too_slow();
            }
            let mut deadline = since + this.timeout;
            if this.min_bytes > 0 {
                let waited = this.waited + (now - counted_from);
                // a whole window of waiting: enough must have arrived in it
                if waited >= this.timeout {
                    if this.received < this.min_bytes {
                        return too_slow();
                    }
                    this.waited = Duration::ZERO;
                    this.received = 0;
                    this.waiting = Some((since, now));
                    continue;
                }
                deadline = deadline.min(now + (this.timeout - waited));
            }
            let timer = this
                .timer
                .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(deadline)));
            if timer.deadline() != deadline {
                timer.as_mut().reset(deadline);
            }
            if timer.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use futures_util::stream;

    const TIMEOUT: Duration = Duration::from_secs(30);

    /// A body of `count` chunks of `size` bytes, each after `every`.
    fn paced(count: usize, size: usize, every: Duration) -> Body {
        let chunks = stream::iter(0..count).then(move |_| async move {
            tokio::time::sleep(every).await;
            Ok::<_, std::io::Error>(Bytes::from(vec![0; size]))
        });
        Body::from_stream(chunks)
    }

    async fn read(body: Body) -> Result<usize, axum::Error> {
        axum::body::to_bytes(limited(body, TIMEOUT, 1024), usize::MAX)
            .await
            .map(|b| b.len())
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_stops_is_cut_off() {
        let start = Instant::now();
        let stopped = Body::from_stream(stream::pending::<Result<Bytes, std::io::Error>>());
        let error = read(stopped).await.unwrap_err();
        assert!(is_too_slow(&error), "{error}");
        assert_eq!(start.elapsed().as_secs(), 30);
    }

    #[tokio::test(start_paused = true)]
    async fn a_trickle_is_cut_off() {
        // never idle for the timeout, and far below the minimum
        let error = read(paced(1_000, 1, Duration::from_secs(29))).await;
        assert!(is_too_slow(&error.unwrap_err()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_fast_start_earns_no_time() {
        let fast = paced(1, 10 << 20, Duration::ZERO);
        let slow = paced(1_000, 1, Duration::from_secs(29));
        let body = fast.into_data_stream().chain(slow.into_data_stream());
        let start = Instant::now();
        assert!(is_too_slow(
            &read(Body::from_stream(body)).await.unwrap_err()
        ));
        assert!(start.elapsed() <= 2 * TIMEOUT, "{:?}", start.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_steady_upload_takes_as_long_as_it_takes() {
        // an hour at twice the minimum
        let body = paced(360, 20 * 1024, Duration::from_secs(10));
        assert_eq!(read(body).await.unwrap(), 360 * 20 * 1024);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_reader_is_not_the_client_being_slow() {
        let body = Body::from_stream(stream::iter(
            (0..3).map(|_| Ok::<_, std::io::Error>(Bytes::from_static(b"x"))),
        ));
        let mut chunks = limited(body, TIMEOUT, 1024).into_data_stream();
        while let Some(chunk) = chunks.next().await {
            chunk.unwrap();
            tokio::time::sleep(10 * TIMEOUT).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_timeout_means_no_limit() {
        let body = paced(2, 1, Duration::from_secs(3_600));
        let body = limited(body, Duration::ZERO, 1024);
        assert_eq!(axum::body::to_bytes(body, 10).await.unwrap().len(), 2);
    }
}
