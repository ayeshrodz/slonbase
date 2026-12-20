//! Prometheus metrics, served at `/metrics` on their own address (`--metrics-bind`, off by
//! default), so they're never exposed with the API. Requests are counted per route pattern
//! (`/api/collections/{collection}/records`), which keeps the label sets small.

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use axum::extract::{MatchedPath, Request, State};
use axum::http::header;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::app::App;

/// Upper bounds of the request duration buckets, in seconds.
const BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

#[derive(Default)]
struct Histogram {
    buckets: [u64; BUCKETS.len()],
    count: u64,
    sum: f64,
}

/// The labels of a request: its project (empty for the main installation), method and route.
type Route = (String, String, String);

#[derive(Default)]
pub struct Metrics {
    /// (route, status) -> requests
    requests: Mutex<HashMap<(Route, u16), u64>>,
    durations: Mutex<HashMap<Route, Histogram>>,
    /// Realtime events read from the outbox and delivered to this instance's clients.
    pub realtime_events: AtomicU64,
    /// (kind, outcome) -> queue runs that ended on this instance. The kinds are the ones with a
    /// handler and `other`, so the set is small.
    queue_runs: Mutex<HashMap<(String, &'static str), u64>>,
}

/// The process's metrics.
pub static METRICS: LazyLock<Metrics> = LazyLock::new(Metrics::default);
/// When the process started (set when the server starts).
pub static STARTED: LazyLock<std::time::SystemTime> = LazyLock::new(std::time::SystemTime::now);

/// The most series kept: the labels are bounded (methods, route patterns, projects, statuses),
/// and this keeps whatever slips past that from growing the maps without end.
const MAX_SERIES: usize = 20_000;

impl Metrics {
    /// Counts a queue run that ended (`ok`, `retried` or `failed`).
    pub(crate) fn queue_run(&self, kind: &str, outcome: &'static str) {
        *self
            .queue_runs
            .lock()
            .expect("metrics lock")
            .entry((kind.to_string(), outcome))
            .or_default() += 1;
    }

    fn record(&self, route: Route, status: u16, seconds: f64) {
        {
            let mut requests = self.requests.lock().expect("metrics lock");
            let key = (route.clone(), status);
            if requests.len() >= MAX_SERIES && !requests.contains_key(&key) {
                return;
            }
            *requests.entry(key).or_default() += 1;
        }
        let mut durations = self.durations.lock().expect("metrics lock");
        let h = durations.entry(route).or_default();
        for (i, bound) in BUCKETS.iter().enumerate() {
            if seconds <= *bound {
                h.buckets[i] += 1;
            }
        }
        h.count += 1;
        h.sum += seconds;
    }
}

/// Counts every request and its duration (realtime streams count when they end).
pub async fn middleware(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let project = app.project().unwrap_or_default().to_string();
    let method = method_label(request.method());
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "unmatched".into());
    let started = Instant::now();
    let response = next.run(request).await;
    METRICS.record(
        (project, method, route),
        response.status().as_u16(),
        started.elapsed().as_secs_f64(),
    );
    response
}

/// The method as a label: HTTP allows any token as a method, and every distinct label is kept
/// for the life of the process, so a client sending a new method each time would grow the maps
/// without end. Only the standard ones are told apart.
fn method_label(method: &axum::http::Method) -> String {
    use axum::http::Method;
    match *method {
        Method::GET
        | Method::HEAD
        | Method::POST
        | Method::PUT
        | Method::PATCH
        | Method::DELETE
        | Method::OPTIONS => method.as_str().to_string(),
        _ => "OTHER".to_string(),
    }
}

/// Escapes a label value.
fn label(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// How long a scrape waits for what it reads from the database.
const DATABASE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The queue's series: the jobs by kind and state, the age of the oldest due job by kind, and
/// the runs that ended on this instance. `jobs` is `None` when the database didn't answer.
fn render_queue(out: &mut String, kinds: &[&str], jobs: Option<Vec<(String, String, i64, f64)>>) {
    if let Some(jobs) = jobs {
        // every known kind has a series in each state, so a gauge falls back to 0 and the
        // series doesn't vanish
        let mut counts: std::collections::BTreeMap<(String, String), i64> = Default::default();
        let mut ages: std::collections::BTreeMap<String, f64> = Default::default();
        for kind in kinds.iter().copied().chain(["other"]) {
            ages.insert(kind.to_string(), 0.0);
            for state in ["queued", "running", "failed"] {
                counts.insert((kind.to_string(), state.to_string()), 0);
            }
        }
        for (kind, state, n, age) in jobs {
            if state == "queued" || state == "running" || state == "failed" {
                *counts.entry((kind.clone(), state)).or_default() += n;
            }
            let oldest = ages.entry(kind).or_default();
            *oldest = oldest.max(age);
        }
        let _ = writeln!(
            out,
            "# HELP slonbase_queue_jobs Jobs in the queue, by kind and state (failed ones are kept a week)."
        );
        let _ = writeln!(out, "# TYPE slonbase_queue_jobs gauge");
        for ((kind, state), n) in counts {
            let _ = writeln!(
                out,
                "slonbase_queue_jobs{{kind=\"{}\",state=\"{state}\"}} {n}",
                label(&kind)
            );
        }
        let _ = writeln!(
            out,
            "# HELP slonbase_queue_oldest_job_age_seconds How long the oldest queued job that is due has waited."
        );
        let _ = writeln!(out, "# TYPE slonbase_queue_oldest_job_age_seconds gauge");
        for (kind, age) in ages {
            let _ = writeln!(
                out,
                "slonbase_queue_oldest_job_age_seconds{{kind=\"{}\"}} {}",
                label(&kind),
                age.max(0.0)
            );
        }
    }
    let _ = writeln!(
        out,
        "# HELP slonbase_queue_runs_total Queue runs that ended on this instance, by kind and outcome (ok, retried, failed)."
    );
    let _ = writeln!(out, "# TYPE slonbase_queue_runs_total counter");
    let mut runs: Vec<_> = METRICS
        .queue_runs
        .lock()
        .expect("metrics lock")
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    runs.sort();
    for ((kind, outcome), n) in runs {
        let _ = writeln!(
            out,
            "slonbase_queue_runs_total{{kind=\"{}\",outcome=\"{outcome}\"}} {n}",
            label(&kind)
        );
    }
}

/// `GET /metrics`, in Prometheus's text format.
pub async fn render(State(app): State<Arc<App>>) -> Response {
    let m = &*METRICS;
    let mut out = String::new();
    let _ = writeln!(out, "# HELP slonbase_info The running version.");
    let _ = writeln!(out, "# TYPE slonbase_info gauge");
    let _ = writeln!(
        out,
        "slonbase_info{{version=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION")
    );
    let started = STARTED
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "# HELP process_start_time_seconds When the process started."
    );
    let _ = writeln!(out, "# TYPE process_start_time_seconds gauge");
    let _ = writeln!(out, "process_start_time_seconds {started}");

    let _ = writeln!(
        out,
        "# HELP slonbase_http_requests_total HTTP requests, by route pattern."
    );
    let _ = writeln!(out, "# TYPE slonbase_http_requests_total counter");
    let mut requests: Vec<_> = m
        .requests
        .lock()
        .expect("metrics lock")
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    requests.sort();
    for (((project, method, route), status), n) in requests {
        let _ = writeln!(
            out,
            "slonbase_http_requests_total{{project=\"{}\",method=\"{method}\",route=\"{}\",status=\"{status}\"}} {n}",
            label(&project),
            label(&route)
        );
    }

    let _ = writeln!(
        out,
        "# HELP slonbase_http_request_duration_seconds How long requests took, by route pattern."
    );
    let _ = writeln!(
        out,
        "# TYPE slonbase_http_request_duration_seconds histogram"
    );
    {
        let durations = m.durations.lock().expect("metrics lock");
        let mut keys: Vec<_> = durations.keys().cloned().collect();
        keys.sort();
        for key in keys {
            let h = &durations[&key];
            let labels = format!(
                "project=\"{}\",method=\"{}\",route=\"{}\"",
                label(&key.0),
                key.1,
                label(&key.2)
            );
            for (bound, n) in BUCKETS.iter().zip(h.buckets) {
                let _ = writeln!(
                    out,
                    "slonbase_http_request_duration_seconds_bucket{{{labels},le=\"{bound}\"}} {n}"
                );
            }
            let _ = writeln!(
                out,
                "slonbase_http_request_duration_seconds_bucket{{{labels},le=\"+Inf\"}} {}",
                h.count
            );
            let _ = writeln!(
                out,
                "slonbase_http_request_duration_seconds_sum{{{labels}}} {}",
                h.sum
            );
            let _ = writeln!(
                out,
                "slonbase_http_request_duration_seconds_count{{{labels}}} {}",
                h.count
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP slonbase_realtime_events_total Realtime events delivered to this instance's clients."
    );
    let _ = writeln!(out, "# TYPE slonbase_realtime_events_total counter");
    let _ = writeln!(
        out,
        "slonbase_realtime_events_total {}",
        m.realtime_events.load(Ordering::Relaxed)
    );

    // the rest needs the database (not in setup mode)
    if let Ok(core) = app.core() {
        let gauge = |out: &mut String, name: &str, help: &str, value: String| {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} gauge");
            let _ = writeln!(out, "{name} {value}");
        };
        gauge(
            &mut out,
            "slonbase_realtime_clients",
            "Realtime clients connected to this instance.",
            core.realtime.client_count().to_string(),
        );
        gauge(
            &mut out,
            "slonbase_instances",
            "Instances sharing the database (this one included).",
            (core.realtime.other_instances() + 1).to_string(),
        );
        let status = core.db().status();
        let _ = writeln!(
            out,
            "# HELP slonbase_db_connections Pooled database connections."
        );
        let _ = writeln!(out, "# TYPE slonbase_db_connections gauge");
        let idle = status.available;
        let _ = writeln!(out, "slonbase_db_connections{{state=\"idle\"}} {idle}");
        let _ = writeln!(
            out,
            "slonbase_db_connections{{state=\"in_use\"}} {}",
            status.size.saturating_sub(idle)
        );
        let _ = writeln!(
            out,
            "slonbase_db_connections{{state=\"max\"}} {}",
            status.max_size
        );
        gauge(
            &mut out,
            "slonbase_db_waiting",
            "Requests waiting for a pooled database connection.",
            status.waiting.to_string(),
        );

        // what is in the database is read with a bound: a slow database leaves these out of
        // this scrape and doesn't hold it up
        let waiting = tokio::time::timeout(DATABASE_WAIT, crate::queue::stats(&core)).await;
        render_queue(
            &mut out,
            &core.queue.kinds(),
            waiting.ok().and_then(Result::ok),
        );
        let backups = tokio::time::timeout(DATABASE_WAIT, crate::jobs::backup_stats(&core)).await;
        if let Ok(Ok((last_success, last_ok))) = backups {
            let _ = writeln!(
                out,
                "# HELP slonbase_backup_last_success_timestamp_seconds When the last backup succeeded (0 when none did)."
            );
            let _ = writeln!(
                out,
                "# TYPE slonbase_backup_last_success_timestamp_seconds gauge"
            );
            let _ = writeln!(
                out,
                "slonbase_backup_last_success_timestamp_seconds {}",
                last_success.unwrap_or(0.0)
            );
            gauge(
                &mut out,
                "slonbase_backup_last_run_success",
                "Whether the last backup that ended succeeded (1), or failed (0, also when there is none).",
                u8::from(last_ok == Some(true)).to_string(),
            );
        }
    }

    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        out,
    )
        .into_response()
}

/// The metrics server's router.
pub fn router(app: Arc<App>) -> axum::Router {
    axum::Router::new()
        .route("/metrics", axum::routing::get(render))
        .with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histograms_are_cumulative() {
        let m = Metrics::default();
        let route = || (String::new(), "GET".to_string(), "/api/health".to_string());
        m.record(route(), 200, 0.02);
        m.record(route(), 200, 3.0);
        let durations = m.durations.lock().unwrap();
        let h = &durations[&route()];
        assert_eq!(h.buckets[0], 0, "<= 5ms");
        assert_eq!(h.buckets[2], 1, "<= 25ms");
        assert_eq!(h.buckets[BUCKETS.len() - 1], 2, "<= 10s");
        assert_eq!(h.count, 2);
        assert_eq!(m.requests.lock().unwrap()[&(route(), 200)], 2);
    }

    #[test]
    fn unusual_methods_share_one_label() {
        use axum::http::Method;
        assert_eq!(method_label(&Method::GET), "GET");
        assert_eq!(method_label(&Method::PATCH), "PATCH");
        for token in ["PURGE", "M1", "M2", "x-123"] {
            let method = Method::from_bytes(token.as_bytes()).unwrap();
            assert_eq!(method_label(&method), "OTHER");
        }
    }

    #[test]
    fn the_series_are_capped() {
        let m = Metrics::default();
        for n in 0..MAX_SERIES + 100 {
            m.record(
                (String::new(), "GET".to_string(), format!("/r{n}")),
                200,
                0.01,
            );
        }
        assert_eq!(m.requests.lock().unwrap().len(), MAX_SERIES);
        assert!(m.durations.lock().unwrap().len() <= MAX_SERIES);
        // a series already kept is still counted
        m.record(
            (String::new(), "GET".to_string(), "/r0".to_string()),
            200,
            0.01,
        );
        assert_eq!(
            m.requests.lock().unwrap()
                [&((String::new(), "GET".to_string(), "/r0".to_string()), 200)],
            2
        );
    }
}
