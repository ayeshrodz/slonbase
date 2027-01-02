//! The outbound HTTP client (OAuth2 providers, S3), with rustls ([`crate::tls`]) and the Mozilla
//! roots like the database and SMTP connections, so no OpenSSL or system roots are needed.

use std::path::Path;
use std::sync::{Arc, LazyLock, OnceLock, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

/// Extra CA certificates (`server.http_ca_file`), set once at startup.
static EXTRA_ROOTS: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();

/// The certificates of an HTTP CA file, refused when [`trust`] would refuse them.
pub(crate) fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let mut certs = Vec::new();
    for cert in CertificateDer::pem_file_iter(path)
        .with_context(|| format!("failed to read the HTTP CA file {}", path.display()))?
    {
        certs.push(cert.with_context(|| format!("invalid HTTP CA file {}", path.display()))?);
    }
    if certs.is_empty() {
        anyhow::bail!("the HTTP CA file {} has no certificates", path.display());
    }
    let mut check = rustls::RootCertStore::empty();
    for cert in &certs {
        check
            .add(cert.clone())
            .with_context(|| format!("invalid certificate in {}", path.display()))?;
    }
    Ok(certs)
}

/// Trusts the certificates of a PEM file for outbound HTTPS, besides the Mozilla roots. Call it
/// before the first request; it applies to the whole process, and only the first call counts.
pub fn trust(ca_file: Option<&Path>) -> Result<()> {
    let Some(path) = ca_file else {
        return Ok(());
    };
    let certs = certificates(path)?;
    if EXTRA_ROOTS.set(certs).is_err() {
        tracing::debug!("the HTTP CA file was already loaded");
    }
    Ok(())
}

/// A shared client. It has a connect timeout but none for the whole request: each caller sets
/// the one that fits its request.
pub fn client() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> =
        LazyLock::new(|| builder().build().expect("valid HTTP client configuration"));
    &CLIENT
}

/// A client that follows redirects only while they stay on `https://`, for requests whose
/// answer is trusted for who signs in (an OpenID Connect provider that requires a signature).
pub fn https_only_redirects() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        builder()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.url().scheme() != "https" {
                    attempt.error("a redirect to a URL that isn't https")
                } else if attempt.previous().len() >= 5 {
                    attempt.error("too many redirects")
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .expect("valid HTTP client configuration")
    });
    &CLIENT
}

/// Hosts (lowercase) an OAuth2 provider may be on although they are private, from
/// `server.oauth2_allow_hosts`.
static PROVIDER_HOSTS: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Adds hosts an OAuth2 provider may be on although they are private. The list only grows: the
/// configuration is read once per process (projects share it).
pub fn allow_provider_hosts(hosts: &[String]) {
    let mut allowed = PROVIDER_HOSTS.write().expect("allow list lock");
    for host in hosts {
        let host = host_key(host);
        if !host.is_empty() && !allowed.contains(&host) {
            allowed.push(host);
        }
    }
}

fn host_key(host: &str) -> String {
    host.trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

pub(crate) fn provider_host_listed(host: &str) -> bool {
    let host = host_key(host);
    PROVIDER_HOSTS
        .read()
        .expect("allow list lock")
        .contains(&host)
}

const PRIVATE_PROVIDER: &str = "the OAuth2 provider is on a private address: add its host to server.oauth2_allow_hosts in the configuration if that is intended";
const METADATA_PROVIDER: &str =
    "an OAuth2 provider can't be on a link-local or metadata-service address";

/// Refuses a URL that isn't http(s), and one whose host is written as an address a provider
/// can't have. (A name is checked when it is resolved, by [`ProviderResolver`].)
fn check_provider_url(url: &reqwest::Url) -> Result<(), &'static str> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("only http and https URLs are allowed");
    }
    let host = url.host_str().ok_or("the URL has no host")?;
    let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() else {
        return Ok(());
    };
    if crate::ip::is_metadata(ip) {
        Err(METADATA_PROVIDER)
    } else if !crate::ip::is_public(ip) && !provider_host_listed(host) {
        Err(PRIVATE_PROVIDER)
    } else {
        Ok(())
    }
}

/// Resolves a provider's name without the addresses of instance-metadata services, and, unless
/// the host is listed, without private ones: the connection goes to the addresses checked.
struct ProviderResolver {
    /// For listed hosts only (and the proxy their requests may go through).
    listed: bool,
}

impl reqwest::dns::Resolve for ProviderResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let listed = self.listed;
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let listed = listed || provider_host_listed(name.as_str());
            let addrs: Vec<std::net::SocketAddr> = found
                .filter(|a| {
                    !crate::ip::is_metadata(a.ip()) && (listed || crate::ip::is_public(a.ip()))
                })
                .collect();
            if addrs.is_empty() {
                return Err(PRIVATE_PROVIDER.into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn build_provider_client(listed: bool, https_only: bool) -> reqwest::Client {
    let limit = if https_only { 5 } else { 10 };
    let mut builder = builder()
        .dns_resolver(Arc::new(ProviderResolver { listed }))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            let url = attempt.url();
            if https_only && url.scheme() != "https" {
                attempt.error("a redirect to a URL that isn't https")
            } else if attempt.previous().len() >= limit {
                attempt.error("too many redirects")
            } else if let Err(refusal) = check_provider_url(url) {
                attempt.error(refusal)
            } else if listed && !url.host_str().is_some_and(provider_host_listed) {
                attempt.error("a redirect to a host that isn't in server.oauth2_allow_hosts")
            } else {
                attempt.follow()
            }
        }));
    // a proxy from the environment resolves names itself, past the check: only the hosts the
    // operator has listed go through it
    if !listed {
        builder = builder.no_proxy();
    }
    builder.build().expect("valid HTTP client configuration")
}

/// The client for a request to an OAuth2 provider's `url`, which a superuser typed in: every
/// address the host resolves to must be public unless the host is listed in
/// `server.oauth2_allow_hosts` (metadata services never are), and redirects are checked the
/// same way. With `https_only`, a redirect off `https://` is refused too.
pub fn provider_client(
    url: &str,
    https_only: bool,
) -> Result<&'static reqwest::Client, &'static str> {
    static CLIENTS: [LazyLock<reqwest::Client>; 4] = [
        LazyLock::new(|| build_provider_client(false, false)),
        LazyLock::new(|| build_provider_client(false, true)),
        LazyLock::new(|| build_provider_client(true, false)),
        LazyLock::new(|| build_provider_client(true, true)),
    ];
    let url = reqwest::Url::parse(url).map_err(|_| "not a valid URL")?;
    check_provider_url(&url)?;
    let listed = url.host_str().is_some_and(provider_host_listed);
    Ok(&CLIENTS[2 * usize::from(listed) + usize::from(https_only)])
}

/// A client of its own, without redirects set, for a download from a provider's listed `url`:
/// `None` for a metadata-service address.
pub(crate) fn listed_provider_builder(url: &reqwest::Url) -> Option<reqwest::ClientBuilder> {
    check_provider_url(url).ok()?;
    Some(builder().dns_resolver(Arc::new(ProviderResolver { listed: true })))
}

/// The shared client's configuration, for a client of its own (e.g. pinned addresses).
/// A client that connects only to `addrs` for `host`: the addresses an SSRF check has just
/// approved. A proxy from the environment (`HTTP_PROXY`, `HTTPS_PROXY`) is not used, since it
/// would resolve the name itself and could reach an address that was never checked.
pub fn pinned(host: &str, addrs: &[std::net::SocketAddr]) -> reqwest::ClientBuilder {
    builder().no_proxy().resolve_to_addrs(host, addrs)
}

pub fn builder() -> reqwest::ClientBuilder {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for cert in EXTRA_ROOTS.get().into_iter().flatten() {
        // checked in `trust`
        let _ = roots.add(cert.clone());
    }
    let tls = crate::tls::client_config(crate::tls::Peer::Http, roots);
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .connect_timeout(Duration::from_secs(10))
        .user_agent(concat!("slonbase/", env!("CARGO_PKG_VERSION")))
}

/// What a guarded request got back.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    /// The start of the body, as text (at most [`EXCERPT`] bytes).
    pub excerpt: String,
    /// The body that was read, as text (at most the read limit, 64 KB).
    pub body: String,
    /// How many bytes of the body were read (at most the read limit).
    pub bytes: usize,
    /// Where the request ended up, after redirects.
    pub url: String,
}

/// How much of a response body is kept.
pub const EXCERPT: usize = 2048;
const MAX_REDIRECTS: usize = 3;
const READ_LIMIT: usize = 64 * 1024;

/// A request to a URL a user typed in (a dashboard cron job), so it is *guarded*: only http and
/// https, every address the name resolves to must be public (no loopback, private, link-local or
/// metadata address), the connection goes to the addresses just checked, redirects are followed
/// by hand and checked the same way (a redirect to another host drops the headers), and the
/// whole thing is bounded in time and in the size read.
pub async fn guarded(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
    timeout: Duration,
) -> Result<Reply, String> {
    request(method, url, headers, body, timeout, false, true).await
}

/// [`guarded`] without following redirects: a redirect is the answer (its 3xx status). For a
/// request whose body must not go anywhere but the address it was made for.
pub async fn guarded_direct(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
    timeout: Duration,
) -> Result<Reply, String> {
    request(method, url, headers, body, timeout, false, false).await
}

/// Resolves a URL's host the way [`guarded`] would and refuses it when it isn't public; nothing
/// is sent. For checking a job as it is being made.
pub async fn check_target(url: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(url).map_err(|_| "Not a valid URL.".to_string())?;
    target(&url, false).await.map(|_| ())
}

/// The reasons a request is refused before anything is sent; retrying can't change them.
const REFUSALS: &[&str] = &[
    "Only http and https",
    "Leave the user name",
    "The URL has no host",
    "The URL has no port",
    "is not a public address",
    "Not a valid URL",
    "Unknown method",
];

/// Whether an error from [`guarded`] is a refusal (a bad or forbidden address) rather than a
/// failure of the call itself (a timeout, a refused connection, a DNS hiccup).
pub fn refused(message: &str) -> bool {
    REFUSALS.iter().any(|r| message.contains(r))
}

async fn target(
    url: &reqwest::Url,
    allow_private: bool,
) -> Result<Vec<std::net::SocketAddr>, String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Only http and https URLs are allowed.".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Leave the user name and password out of the URL; use a header.".into());
    }
    let host = url.host_str().ok_or("The URL has no host.")?.to_string();
    let port = url.port_or_known_default().ok_or("The URL has no port.")?;
    let addrs: Vec<std::net::SocketAddr> =
        tokio::net::lookup_host((host.trim_matches(['[', ']']), port))
            .await
            .map_err(|_| format!("Can't find the host {host}."))?
            .collect();
    if addrs.is_empty() {
        return Err(format!("Can't find the host {host}."));
    }
    if !allow_private && !addrs.iter().all(|a| crate::ip::is_public(a.ip())) {
        return Err(format!(
            "{host} is not a public address; calls to this server or to private networks are not allowed."
        ));
    }
    Ok(addrs)
}

async fn request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
    timeout: Duration,
    allow_private: bool,
    follow: bool,
) -> Result<Reply, String> {
    let mut method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| format!("Unknown method {method}."))?;
    let mut url = reqwest::Url::parse(url).map_err(|_| "Not a valid URL.".to_string())?;
    let mut body = body.map(str::to_string);
    let headers = headers.to_vec();
    let first = url.clone();
    let deadline = tokio::time::Instant::now() + timeout;
    for hop in 0..=MAX_REDIRECTS {
        // (only the first hop may be private, and only for the tests)
        let addrs = target(&url, allow_private && hop == 0).await?;
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let client = pinned(&host, &addrs)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        let mut req = client
            .request(method.clone(), url.clone())
            .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()));
        // the caller's headers (an `Authorization` token) only go where the request was meant to
        // go: the same scheme, host and port, never another host, another port or a downgrade
        // from https to http
        if same_origin(&url, &first) {
            for (k, v) in &headers {
                req = req.header(k, v);
            }
        }
        if let Some(b) = &body {
            req = req.body(b.clone());
        }
        let response = req
            .send()
            .await
            .map_err(|e| format!("The request failed: {}.", short(e)))?;
        if follow && response.status().is_redirection() {
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|l| l.to_str().ok())
            else {
                return Err("A redirect without a place to go.".into());
            };
            url = url
                .join(location)
                .map_err(|_| "A redirect to an invalid URL.".to_string())?;
            let status = response.status().as_u16();
            if status == 303 || ((status == 301 || status == 302) && method != reqwest::Method::GET)
            {
                method = reqwest::Method::GET;
                body = None;
            }
            continue;
        }
        let status = response.status().as_u16();
        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(short)? {
            if bytes.len() < READ_LIMIT {
                bytes.extend_from_slice(&chunk);
            } else {
                break;
            }
        }
        let read = bytes.len();
        bytes.truncate(READ_LIMIT);
        let body = String::from_utf8_lossy(&bytes).into_owned();
        bytes.truncate(EXCERPT);
        return Ok(Reply {
            status,
            body,
            bytes: read,
            excerpt: String::from_utf8_lossy(&bytes).into_owned(),
            url: url.to_string(),
        });
    }
    Err("Too many redirects.".into())
}

/// A request made by a hook (`$http.send`, `$filesystem.fileFromURL`) with `hooks.guard_http`:
/// like [`guarded`], every address the name resolves to must be public and the connection goes to
/// the addresses just checked, and redirects are followed by hand and checked the same way, but
/// the answer is returned whole (the hook reads it). A host in `allow_hosts` (lowercase) may be
/// private. The caller's headers only go to the host the request was made for.
pub async fn send_for_hook(
    method: reqwest::Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<String>,
    timeout: Duration,
    allow_hosts: &[String],
) -> Result<reqwest::Response, String> {
    let mut method = method;
    let mut url = reqwest::Url::parse(url).map_err(|_| "Not a valid URL.".to_string())?;
    let mut body = body;
    let first = url.clone();
    let deadline = tokio::time::Instant::now() + timeout;
    for _ in 0..=MAX_REDIRECTS {
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let allowed = allow_hosts
            .iter()
            .any(|a| a == &host || a == host.trim_matches(['[', ']']));
        let addrs = target(&url, allowed).await?;
        let client = pinned(&host, &addrs)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        let mut req = client
            .request(method.clone(), url.clone())
            .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()));
        if same_origin(&url, &first) {
            for (k, v) in headers {
                req = req.header(k, v);
            }
        }
        if let Some(b) = &body {
            req = req.body(b.clone());
        }
        let response = req
            .send()
            .await
            .map_err(|e| format!("The request failed: {}.", short(e)))?;
        if response.status().is_redirection() {
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|l| l.to_str().ok())
            else {
                return Ok(response);
            };
            url = url
                .join(location)
                .map_err(|_| "A redirect to an invalid URL.".to_string())?;
            let status = response.status().as_u16();
            if status == 303 || ((status == 301 || status == 302) && method != reqwest::Method::GET)
            {
                method = reqwest::Method::GET;
                body = None;
            }
            continue;
        }
        return Ok(response);
    }
    Err("Too many redirects.".into())
}

/// Whether two URLs have the same origin: scheme, host and port.
fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

/// The cause of a reqwest error without the URL (which can hold a secret in its query).
fn short(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        text = s.to_string();
        source = s.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A one-shot server answering with `reply`; returns its port and what it was sent.
    async fn serve(reply: &'static str) -> (u16, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            sock.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        (port, task)
    }

    #[test]
    fn headers_only_go_to_the_origin_they_were_meant_for() {
        let url = |u: &str| reqwest::Url::parse(u).unwrap();
        let start = url("https://api.example.com/hook");
        assert!(same_origin(
            &start,
            &url("https://API.example.com/other?x=1")
        ));
        assert!(same_origin(&start, &url("https://api.example.com:443/")));
        for elsewhere in [
            "http://api.example.com/hook",       // a downgrade to plain http
            "https://api.example.com:8443/hook", // another port
            "https://example.com/hook",          // another host
            "https://api.example.com.evil.net/", // a look-alike host
        ] {
            assert!(!same_origin(&start, &url(elsewhere)), "{elsewhere}");
        }
    }

    #[tokio::test]
    async fn refusals_are_told_from_failures_of_the_call() {
        for url in [
            "http://127.0.0.1/",
            "ftp://example.com/",
            "http://u:p@example.com/",
            "nope",
        ] {
            let err = guarded("GET", url, &[], None, Duration::from_secs(5))
                .await
                .unwrap_err();
            assert!(refused(&err), "{url}: {err}");
        }
        assert!(!refused("The request failed: connection refused."));
        assert!(!refused("Looking up example.com took too long."));
    }

    #[tokio::test]
    async fn the_guard_refuses_private_and_odd_addresses() {
        for url in [
            "http://127.0.0.1/",
            "http://localhost:8090/",
            "http://10.0.0.5/x",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://0.0.0.0/",
            "ftp://example.com/",
            "file:///etc/passwd",
            "http://user:pass@example.com/",
        ] {
            let got = guarded("GET", url, &[], None, Duration::from_secs(5)).await;
            assert!(got.is_err(), "{url} must be refused, got {got:?}");
        }
        assert!(check_target("http://127.0.0.1/").await.is_err());
    }

    #[tokio::test]
    async fn a_request_sends_the_method_headers_and_body_and_reads_the_answer() {
        let (port, seen) = serve("HTTP/1.1 202 Accepted\r\ncontent-length: 5\r\n\r\nhello").await;
        let got = request(
            "POST",
            &format!("http://127.0.0.1:{port}/hook?a=1"),
            &[("x-token".into(), "s3cret".into())],
            Some("{\"n\":1}"),
            Duration::from_secs(5),
            true,
            true,
        )
        .await
        .unwrap();
        assert_eq!((got.status, got.excerpt.as_str()), (202, "hello"));
        let sent = seen.await.unwrap().to_ascii_lowercase();
        assert!(sent.starts_with("post /hook?a=1 "), "{sent}");
        assert!(sent.contains("x-token: s3cret"));
        assert!(sent.ends_with("{\"n\":1}"));
    }

    #[tokio::test]
    async fn a_direct_request_does_not_follow_a_redirect() {
        let (port, _seen) = serve(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://93.184.216.34/\r\ncontent-length: 0\r\n\r\n",
        )
        .await;
        let got = request(
            "POST",
            &format!("http://127.0.0.1:{port}/"),
            &[],
            Some("{}"),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
        // the redirect is the answer: the body went nowhere else
        assert_eq!(got.status, 307);
    }

    #[tokio::test]
    async fn a_redirect_to_a_private_address_is_refused() {
        // the first hop is allowed here only so the test can reach it; the second is guarded
        let (port, _seen) = serve(
            "HTTP/1.1 302 Found\r\nlocation: http://169.254.169.254/\r\ncontent-length: 0\r\n\r\n",
        )
        .await;
        let got = request(
            "GET",
            &format!("http://127.0.0.1:{port}/"),
            &[],
            None,
            Duration::from_secs(5),
            true,
            true,
        )
        .await;
        assert!(got.unwrap_err().contains("not a public address"));
    }
}

#[cfg(test)]
mod redirect_tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers `/start` with a redirect to `/end` over plain HTTP, and `/end` with 200.
    async fn server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let reply = if head.starts_with("GET /start") {
                        format!(
                            "HTTP/1.1 302 Found\r\nlocation: http://{addr}/end\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        )
                    } else {
                        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok".into()
                    };
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn a_client_for_signed_sign_in_refuses_a_redirect_off_https() {
        let base = server().await;
        // the shared client follows it, as before
        let shared = super::client().get(format!("{base}/start")).send().await;
        assert_eq!(shared.unwrap().status(), 200);
        // the strict one doesn't follow a redirect to a URL that isn't https
        let strict = super::https_only_redirects()
            .get(format!("{base}/start"))
            .send()
            .await;
        assert!(strict.is_err(), "a redirect to plain HTTP is refused");
    }
}

#[cfg(test)]
mod client_tests {
    use super::*;

    /// A request with a total timeout of its own waits that long for its answer (`$http.send`).
    #[tokio::test]
    async fn a_request_waits_as_long_as_its_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = axum::Router::new().fallback(|| async {
            tokio::time::pause();
            tokio::time::sleep(Duration::from_secs(90)).await;
            tokio::time::resume();
            ""
        });
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let response = client()
            .get(format!("http://{addr}/"))
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
    }
}

#[cfg(test)]
mod provider_tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers every request with a redirect to `location`.
    async fn redirect_to(location: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        format!("http://{address}/token")
    }

    async fn refusal(url: &str) -> String {
        let client = match super::provider_client(url, false) {
            Ok(client) => client,
            Err(refusal) => return refusal.to_string(),
        };
        let err = client
            .post(url)
            .body("client_secret=s")
            .send()
            .await
            .expect_err("refused");
        format!("{:#}", anyhow::Error::new(err))
    }

    #[tokio::test]
    async fn a_provider_address_is_public_unless_listed() {
        super::allow_provider_hosts(&["127.0.0.1".into()]);
        for url in [
            "http://10.0.0.1/token",
            "http://192.168.1.1/token",
            "http://[::1]/token",
            "http://localhost:9/token",
        ] {
            let message = refusal(url).await;
            assert!(message.contains("oauth2_allow_hosts"), "{url}: {message}");
        }
        for url in [
            "http://169.254.169.254/latest",
            "http://[fd00:ec2::254]/latest",
        ] {
            let message = refusal(url).await;
            assert!(message.contains("metadata-service"), "{url}: {message}");
        }
        // a redirect is checked like the URL it came from
        for target in ["http://localhost:9/token", "http://169.254.169.254/latest"] {
            let url = redirect_to(target.to_string()).await;
            let message = refusal(&url).await;
            assert!(
                message.contains("oauth2_allow_hosts") || message.contains("metadata-service"),
                "{target}: {message}"
            );
        }
        assert!(super::provider_client("https://id.example.com/token", true).is_ok());
    }
}
