//! A small S3 client: the object operations slonbase needs, signed with AWS Signature
//! Version 4. Works with AWS S3 and S3-compatible services (MinIO, Cloudflare R2,
//! Backblaze B2, Wasabi, DigitalOcean Spaces, ...).

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use bytes::{Buf, Bytes};
use futures_util::{Stream, StreamExt, TryStreamExt};
use hmac::{Hmac, KeyInit, Mac};
use md5::Md5;
use reqwest::{Method, StatusCode, Url};
use sha2::{Digest, Sha256};

use crate::storage::{ByteStream, Object};

type HmacSha256 = Hmac<Sha256>;

/// Total time allowed for requests other than downloads (uploads can be large).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a download may wait for its next bytes, and an upload of a file for the server to
/// take its next ones (or, once they are all sent, to answer).
const STALL_LIMIT: Duration = Duration::from_secs(60);
/// Files larger than this are uploaded in parts (`put_file`).
const MULTIPART_THRESHOLD: u64 = 64 << 20;
/// The size of each part (S3 wants at least 5 MiB, except for the last one).
const PART_SIZE: u64 = 16 << 20;
/// The pieces a part is handed over in, so that its progress is seen.
const PART_CHUNK: usize = 64 << 10;
/// Parts per upload (the S3 limit): larger files get larger parts.
const MAX_PARTS: u64 = 10_000;
/// Objects per `DeleteObjects` request (the S3 limit).
const DELETE_BATCH: usize = 1000;
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key: String,
    pub secret: String,
    /// `{endpoint}/{bucket}/{key}` instead of `{bucket}.{endpoint host}/{key}`.
    pub force_path_style: bool,
}

/// A request body.
enum Payload<'a> {
    Empty,
    Bytes(Bytes),
    /// A file streamed from disk (with its size).
    File(&'a std::path::Path, u64),
    /// A part of a multipart upload: sent as the file is, with no limit on the whole.
    Part(Bytes),
}

/// An object in a listing.
#[derive(Debug, Clone)]
pub struct ObjectInfo {
    pub key: String,
    pub size: u64,
    /// As returned by S3 (RFC 3339).
    pub modified: String,
}

pub struct Client {
    config: Config,
    /// The endpoint with the bucket applied (as a host or a path prefix).
    base: Url,
    /// The path before object keys (`/` or `/{bucket}/`), already encoded.
    prefix: String,
    /// Keys per list request.
    page_size: usize,
    /// See [`MULTIPART_THRESHOLD`] and [`PART_SIZE`] (smaller in tests).
    multipart_threshold: u64,
    part_size: u64,
    /// See [`STALL_LIMIT`] (shorter in tests).
    stall_limit: Duration,
}

/// Hosts (lowercase) that may be private, from `storage.s3_allow_hosts`.
static ALLOWED_PRIVATE: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// Adds hosts an S3 endpoint may have although they are private (see `storage.s3_allow_hosts`).
/// The list only grows: the configuration is read once per process (projects share it).
pub fn allow_private_hosts(hosts: &[String]) {
    let mut allowed = ALLOWED_PRIVATE.write().expect("allow list lock");
    for host in hosts {
        let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
        if !host.is_empty() && !allowed.contains(&host) {
            allowed.push(host);
        }
    }
}

fn private_host_allowed(host: &str) -> bool {
    // (the unit tests talk to servers on this machine)
    cfg!(test) || host_listed(host, &ALLOWED_PRIVATE.read().expect("allow list lock"))
}

/// Whether `host` is one of `list`, or a name under one of its names (with a bucket in the host
/// name, `bucket.minio.internal`, the listed host is the part after the bucket). An address is
/// matched whole, never as the tail of another name.
fn host_listed(host: &str, list: &[String]) -> bool {
    let host = host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    list.iter().any(|h| {
        let h = h.trim_matches(['[', ']']).trim_end_matches('.');
        host == h || (h.parse::<std::net::IpAddr>().is_err() && host.ends_with(&format!(".{h}")))
    })
}

const PRIVATE_ENDPOINT: &str = "the S3 endpoint is on a private address: add its host to storage.s3_allow_hosts in the configuration if that is intended";

/// Resolves the S3 endpoint's name without the addresses of instance-metadata services, and
/// without private ones unless the host is in `storage.s3_allow_hosts`: the endpoint is set by
/// whoever may change the settings (a project's admin too), and a name that points at
/// `169.254.169.254` would make the server fetch its own credentials for them, one that points
/// at a local address would let them reach what only this machine can.
struct GuardedResolver;

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let allowed = private_host_allowed(name.as_str());
            let addrs: Vec<std::net::SocketAddr> = found
                .filter(|a| {
                    !crate::ip::is_metadata(a.ip()) && (allowed || crate::ip::is_public(a.ip()))
                })
                .collect();
            if addrs.is_empty() {
                return Err(
                    "the S3 endpoint resolves only to private or metadata-service addresses (see storage.s3_allow_hosts)".into(),
                );
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The client for S3 requests. A redirect isn't followed: the requests are signed for their host,
/// so one to another host can't succeed, and an endpoint that redirects is a way to reach hosts
/// that were never approved. Metadata-service addresses aren't connected to, and private ones
/// only for the hosts `storage.s3_allow_hosts` lists (MinIO and the like).
fn http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::LazyLock<reqwest::Client> =
        std::sync::LazyLock::new(|| client_builder().build().expect(CLIENT_CONFIG));
    &CLIENT
}

/// [`http_client`] for requests without a body, downloads above all: it gives up when the answer
/// stalls for [`STALL_LIMIT`]. A client of its own, since reqwest counts that limit from the
/// start of the request, sending a body included, so it would end any long upload.
fn download_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        client_builder()
            .read_timeout(STALL_LIMIT)
            .build()
            .expect(CLIENT_CONFIG)
    });
    &CLIENT
}

const CLIENT_CONFIG: &str = "valid HTTP client configuration";

fn client_builder() -> reqwest::ClientBuilder {
    crate::http::builder()
        // (a proxy would resolve the host itself, past the resolver that checks it)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(GuardedResolver))
}

/// Sends a request whose body is `chunks` (`size` bytes in all). It may take as long as it
/// needs while the server goes on taking them: it ends when nothing is taken for `stall`, or,
/// once all of it is handed over (some may still be on its way), when no answer comes within
/// five times that.
async fn send_streamed(
    request: reqwest::RequestBuilder,
    chunks: impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    size: u64,
    stall: Duration,
) -> Result<reqwest::Response, SendError> {
    use std::sync::{Arc, Mutex};
    use tokio::time::Instant;
    // when the server last took a chunk, and how much it has taken
    let taken = Arc::new(Mutex::new((Instant::now(), 0u64)));
    let chunks = chunks.inspect({
        let taken = taken.clone();
        move |chunk| {
            let mut taken = taken.lock().expect("upload progress lock");
            taken.0 = Instant::now();
            taken.1 += chunk.as_ref().map_or(0, |c| c.len() as u64);
        }
    });
    let send = request
        .header("content-length", size.to_string())
        .body(reqwest::Body::wrap_stream(chunks))
        .send();
    tokio::pin!(send);
    loop {
        let (at, bytes) = *taken.lock().expect("upload progress lock");
        let deadline = at + if bytes < size { stall } else { stall * 5 };
        if Instant::now() >= deadline {
            return Err(SendError::Stalled);
        }
        tokio::select! {
            answer = &mut send => return answer.map_err(SendError::Http),
            _ = tokio::time::sleep_until(deadline) => {}
        }
    }
}

/// Why a request got no response.
#[derive(Debug, thiserror::Error)]
enum SendError {
    #[error(transparent)]
    Http(reqwest::Error),
    #[error("the upload stalled")]
    Stalled,
}

impl Client {
    pub fn new(config: Config) -> Result<Self> {
        let mut base = Url::parse(config.endpoint.trim_end_matches('/'))
            .with_context(|| format!("invalid S3 endpoint {:?}", config.endpoint))?;
        if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none() {
            bail!("the S3 endpoint must be an http(s) URL");
        }
        if let Some(ip) = base
            .host_str()
            .and_then(|h| h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok())
        {
            if crate::ip::is_metadata(ip) {
                bail!("the S3 endpoint can't be a link-local or metadata-service address");
            }
            if !crate::ip::is_public(ip) && !private_host_allowed(&ip.to_string()) {
                bail!("{PRIVATE_ENDPOINT}");
            }
        }
        if config.bucket.is_empty() || config.bucket.contains('/') {
            bail!("invalid S3 bucket {:?}", config.bucket);
        }
        let path = base.path().trim_end_matches('/').to_string();
        let prefix = if config.force_path_style {
            format!("{path}/{}/", uri_encode(&config.bucket, true))
        } else {
            let host = format!("{}.{}", config.bucket, base.host_str().expect("checked"));
            base.set_host(Some(&host))
                .with_context(|| format!("invalid S3 bucket {:?}", config.bucket))?;
            format!("{path}/")
        };
        base.set_path("");
        Ok(Self {
            config,
            base,
            prefix,
            page_size: 1000,
            multipart_threshold: MULTIPART_THRESHOLD,
            part_size: PART_SIZE,
            stall_limit: STALL_LIMIT,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn host(&self) -> String {
        let host = self.base.host_str().expect("checked in new");
        match self.base.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        }
    }

    /// Sends a signed request for `key` (empty for bucket-level requests).
    async fn send(
        &self,
        method: Method,
        key: &str,
        query: &[(&str, &str)],
        body: Payload<'_>,
        extra_headers: &[(&str, String)],
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response> {
        let path = format!("{}{}", self.prefix, uri_encode(key, false));
        let mut query: Vec<(String, String)> = query
            .iter()
            .map(|(k, v)| (uri_encode(k, true), uri_encode(v, true)))
            .collect();
        query.sort();
        let query_string = query
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        let url = if query_string.is_empty() {
            format!("{}{}", self.base.as_str().trim_end_matches('/'), path)
        } else {
            format!(
                "{}{}?{query_string}",
                self.base.as_str().trim_end_matches('/'),
                path
            )
        };

        let payload_hash = match &body {
            // hashing a large upload takes a while, so not on the async threads
            Payload::Bytes(data) | Payload::Part(data) if data.len() > 1 << 20 => {
                let data = data.clone();
                tokio::task::spawn_blocking(move || hex::encode(Sha256::digest(&data))).await?
            }
            Payload::Bytes(data) | Payload::Part(data) => hex::encode(Sha256::digest(data)),
            Payload::File(path, _) => {
                let path = path.to_path_buf();
                tokio::task::spawn_blocking(move || -> Result<String> {
                    use std::io::Read;
                    let mut file = std::fs::File::open(&path)?;
                    let mut hasher = Sha256::new();
                    let mut buf = vec![0u8; 256 * 1024];
                    loop {
                        let n = file.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        hasher.update(&buf[..n]);
                    }
                    Ok(hex::encode(hasher.finalize()))
                })
                .await??
            }
            Payload::Empty => EMPTY_SHA256.to_string(),
        };
        let now = chrono::Utc::now();
        let mut headers = vec![
            ("host".to_string(), self.host()),
            ("x-amz-content-sha256".to_string(), payload_hash.clone()),
            (
                "x-amz-date".to_string(),
                now.format("%Y%m%dT%H%M%SZ").to_string(),
            ),
        ];
        for (name, value) in extra_headers {
            headers.push((name.to_ascii_lowercase(), value.clone()));
        }
        let authorization = sign(
            &self.config,
            method.as_str(),
            &path,
            &query_string,
            &mut headers,
            &payload_hash,
            &now,
        );

        let mut attempt = 0;
        loop {
            attempt += 1;
            let client = match &body {
                Payload::Empty => download_client(),
                _ => http_client(),
            };
            let mut request = client
                .request(method.clone(), &url)
                .header("authorization", &authorization);
            for (name, value) in &headers {
                if name != "host" {
                    request = request.header(name.as_str(), value.as_str());
                }
            }
            if let Some(timeout) = timeout {
                request = request.timeout(timeout);
            }
            let sent = match &body {
                Payload::Empty => request.send().await.map_err(SendError::Http),
                Payload::Bytes(data) => request
                    .body(data.clone())
                    .send()
                    .await
                    .map_err(SendError::Http),
                Payload::File(path, size) => {
                    let file = tokio::fs::File::open(path).await?;
                    let chunks = crate::storage::file_chunks(file);
                    send_streamed(request, chunks, *size, self.stall_limit).await
                }
                Payload::Part(data) => {
                    let (data, size) = (data.clone(), data.len() as u64);
                    let chunks = (0..data.len().div_ceil(PART_CHUNK)).map(move |n| {
                        let start = n * PART_CHUNK;
                        Ok(data.slice(start..data.len().min(start + PART_CHUNK)))
                    });
                    let chunks = futures_util::stream::iter(chunks);
                    send_streamed(request, chunks, size, self.stall_limit).await
                }
            };
            match sent {
                // every request here can be repeated: a failed attempt is made again, whether
                // the connection failed or was dropped before the answer
                Ok(response) if response.status().is_server_error() && attempt < 2 => {}
                Ok(response) => return Ok(response),
                Err(SendError::Http(err)) if attempt >= 2 || err.is_builder() => {
                    return Err(anyhow!(err).context("S3 request failed"));
                }
                Err(err) if attempt >= 2 => return Err(anyhow!(err).context("S3 request failed")),
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// A presigned URL that GETs `key` (SigV4 query authentication), signed at `now` and
    /// valid for `expires` seconds (S3 allows up to 7 days). `params` are signed with it,
    /// such as `response-content-type` and `response-content-disposition`, which make S3
    /// answer with those headers.
    pub fn presign_get(
        &self,
        key: &str,
        now: &chrono::DateTime<chrono::Utc>,
        expires: u64,
        params: &[(&str, &str)],
    ) -> String {
        let path = format!("{}{}", self.prefix, uri_encode(key, false));
        let credential = format!("{}/{}", self.config.access_key, scope(&self.config, now));
        let date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let expires = expires.to_string();
        let mut query: Vec<(String, String)> = [
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
            ("X-Amz-Credential", credential.as_str()),
            ("X-Amz-Date", date.as_str()),
            ("X-Amz-Expires", expires.as_str()),
            ("X-Amz-SignedHeaders", "host"),
        ]
        .iter()
        .chain(params)
        .map(|(k, v)| (uri_encode(k, true), uri_encode(v, true)))
        .collect();
        query.sort();
        let query = query
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        let canonical_request = format!(
            "GET\n{path}\n{query}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD",
            self.host()
        );
        let signature = signature(&self.config, &canonical_request, now);
        format!(
            "{}{path}?{query}&X-Amz-Signature={signature}",
            self.base.as_str().trim_end_matches('/')
        )
    }

    pub async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        let response = self
            .send(
                Method::PUT,
                key,
                &[],
                Payload::Bytes(data),
                &[],
                Some(REQUEST_TIMEOUT),
            )
            .await?;
        ensure_success(response, "upload").await.map(|_| ())
    }

    /// Opens an object for streaming, or `None` when it doesn't exist.
    pub async fn open(&self, key: &str) -> Result<Option<Object>> {
        let response = self
            .send(Method::GET, key, &[], Payload::Empty, &[], None)
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            ensure_success(response, "download").await?;
            bail!("unreachable: the response was an error");
        }
        let size = response.content_length();
        let stream: ByteStream = Box::pin(
            response
                .bytes_stream()
                .map(|chunk| chunk.map_err(std::io::Error::other)),
        );
        Ok(Some(Object { size, stream }))
    }

    /// The size of an object, or `None` when it doesn't exist.
    pub async fn size(&self, key: &str) -> Result<Option<u64>> {
        let response = self
            .send(
                Method::HEAD,
                key,
                &[],
                Payload::Empty,
                &[],
                Some(REQUEST_TIMEOUT),
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        // a HEAD response has no body: its length is the object's
        let length = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        ensure_success(response, "check").await?;
        let size = match length {
            Some(size) => size,
            // some servers and proxies leave the length out of a HEAD response: the total in
            // the answer to a request for the first byte says it too
            None => self
                .size_from_range(key)
                .await?
                .with_context(|| format!("the storage didn't say how large {key} is"))?,
        };
        Ok(Some(size))
    }

    /// The size of an object from the `Content-Range` of a request for its first byte
    /// (`bytes 0-0/1234`); `None` when the server doesn't give one. An empty object has no
    /// first byte (the server answers 416 with the total, `bytes */0`).
    async fn size_from_range(&self, key: &str) -> Result<Option<u64>> {
        let response = self
            .send(
                Method::GET,
                key,
                &[],
                Payload::Empty,
                &[("range", "bytes=0-0".to_string())],
                Some(REQUEST_TIMEOUT),
            )
            .await?;
        let total = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.parse::<u64>().ok());
        if response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(total.or(Some(0)).filter(|_| total.is_some()));
        }
        // (a success is dropped unread: a server that ignored the range answers with the whole
        // object, which is not read into memory to find out its size)
        if !response.status().is_success() {
            ensure_success(response, "check").await?;
        }
        Ok(total)
    }

    /// Opens bytes `start..=end` of an object for streaming.
    pub async fn open_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Object>> {
        let response = self
            .send(
                Method::GET,
                key,
                &[],
                Payload::Empty,
                &[("range", format!("bytes={start}-{end}"))],
                None,
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            ensure_success(response, "download").await?;
            bail!("unreachable: the response was an error");
        }
        // (a server or proxy that ignores `Range` answers 200 with the whole object: the part
        // asked for is cut out of it, so it is never passed on as something it isn't)
        let whole = response.status() != StatusCode::PARTIAL_CONTENT;
        let size = response.content_length();
        let response_range = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let stream = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(std::io::Error::other));
        if !whole {
            // (the part it says it sends must be the one asked for)
            let answered = response_range.as_deref().map(parse_range);
            if answered.is_some_and(|got| got.is_none_or(|(from, to)| from != start || to > end)) {
                bail!("S3 download failed: the server answered another range than asked for");
            }
            return Ok(Some(Object {
                size,
                stream: Box::pin(stream),
            }));
        }
        let len = (end - start).saturating_add(1);
        Ok(Some(Object {
            size: size.map(|size| size.saturating_sub(start).min(len)),
            stream: slice(stream, start, len),
        }))
    }

    pub async fn exists(&self, key: &str) -> Result<bool> {
        let response = self
            .send(
                Method::HEAD,
                key,
                &[],
                Payload::Empty,
                &[],
                Some(REQUEST_TIMEOUT),
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        ensure_success(response, "check").await.map(|_| true)
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        let response = self
            .send(
                Method::DELETE,
                key,
                &[],
                Payload::Empty,
                &[],
                Some(REQUEST_TIMEOUT),
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        ensure_success(response, "delete").await.map(|_| ())
    }

    /// Lists the keys starting with `prefix`.
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self
            .list_objects(prefix)
            .await?
            .into_iter()
            .map(|o| o.key)
            .collect())
    }

    /// Lists the objects whose keys start with `prefix`.
    pub async fn list_objects(&self, prefix: &str) -> Result<Vec<ObjectInfo>> {
        let mut objects = Vec::new();
        let mut token = String::new();
        loop {
            let page_size = self.page_size.to_string();
            let mut query = vec![
                ("list-type", "2"),
                ("max-keys", page_size.as_str()),
                ("prefix", prefix),
            ];
            if !token.is_empty() {
                query.push(("continuation-token", &token));
            }
            let response = self
                .send(
                    Method::GET,
                    "",
                    &query,
                    Payload::Empty,
                    &[],
                    Some(REQUEST_TIMEOUT),
                )
                .await?;
            let body = ensure_success(response, "list").await?;
            for contents in xml_blocks(&body, "Contents") {
                let first = |tag| {
                    xml_values(contents, tag)
                        .into_iter()
                        .next()
                        .unwrap_or_default()
                };
                objects.push(ObjectInfo {
                    key: first("Key"),
                    size: first("Size").parse().unwrap_or_default(),
                    modified: first("LastModified"),
                });
            }
            let truncated =
                xml_values(&body, "IsTruncated").first().map(String::as_str) == Some("true");
            token = xml_values(&body, "NextContinuationToken")
                .into_iter()
                .next()
                .unwrap_or_default();
            if !truncated || token.is_empty() {
                return Ok(objects);
            }
        }
    }

    /// Uploads a file from disk without reading it into memory: in one request, or in parts
    /// when it's large (each part is retried on its own, and objects can pass the 5 GiB a
    /// single upload allows).
    pub async fn put_file(&self, key: &str, path: &std::path::Path) -> Result<()> {
        let size = tokio::fs::metadata(path).await?.len();
        if size > self.multipart_threshold {
            return self.put_file_in_parts(key, path, size).await;
        }
        let response = self
            .send(Method::PUT, key, &[], Payload::File(path, size), &[], None)
            .await?;
        self.upload_answer(response, "upload").await
    }

    /// Reads the answer to an upload sent without a request timeout (it takes as long as its
    /// bytes do): once the answer has started, it can't stall for ever.
    async fn upload_answer(&self, response: reqwest::Response, action: &str) -> Result<()> {
        tokio::time::timeout(self.stall_limit, ensure_success(response, action))
            .await
            .map_err(|_| anyhow!("S3 {action} failed: the answer stalled"))?
            .map(|_| ())
    }

    /// A multipart upload: `CreateMultipartUpload`, an `UploadPart` per part, then
    /// `CompleteMultipartUpload`; on failure the upload is aborted, so no parts are left
    /// behind (and billed).
    async fn put_file_in_parts(&self, key: &str, path: &std::path::Path, size: u64) -> Result<()> {
        // goes with the object, and tells it apart from one another upload made
        let mark = crate::ids::random_id(20);
        let response = self
            .send(
                Method::POST,
                key,
                &[("uploads", "")],
                Payload::Empty,
                &[(UPLOAD_MARK, mark.clone())],
                Some(REQUEST_TIMEOUT),
            )
            .await?;
        let body = ensure_success(response, "multipart upload creation").await?;
        let upload_id = xml_values(&body, "UploadId")
            .into_iter()
            .next()
            .filter(|id| !id.is_empty())
            .context("S3 returned no multipart upload id")?;
        let result = match self.upload_parts(key, path, size, &upload_id).await {
            Ok(parts) => match self.complete_upload(key, &upload_id, parts).await {
                // the answer to the completion may have been lost after S3 carried it out
                // (sent again, it is then answered `NoSuchUpload`): the object says whether
                // this upload made it
                Err(_) if self.has_mark(key, &mark).await => Ok(()),
                completed => completed,
            },
            Err(err) => Err(err),
        };
        if result.is_err() {
            let aborted = self
                .send(
                    Method::DELETE,
                    key,
                    &[("uploadId", upload_id.as_str())],
                    Payload::Empty,
                    &[],
                    Some(REQUEST_TIMEOUT),
                )
                .await;
            if let Err(err) = aborted {
                tracing::warn!(key, error = %format!("{err:#}"), "failed to abort a multipart upload");
            }
        }
        result
    }

    /// Whether the object `key` is there and carries `mark` (see [`UPLOAD_MARK`]).
    async fn has_mark(&self, key: &str, mark: &str) -> bool {
        let head = self
            .send(
                Method::HEAD,
                key,
                &[],
                Payload::Empty,
                &[],
                Some(REQUEST_TIMEOUT),
            )
            .await;
        head.is_ok_and(|response| {
            response.status().is_success()
                && response
                    .headers()
                    .get(UPLOAD_MARK)
                    .is_some_and(|value| value == mark)
        })
    }

    /// Uploads the file's parts, and returns their ETags.
    async fn upload_parts(
        &self,
        key: &str,
        path: &std::path::Path,
        size: u64,
        upload_id: &str,
    ) -> Result<Vec<String>> {
        use tokio::io::AsyncReadExt;
        let part_size = self.part_size.max(size.div_ceil(MAX_PARTS));
        let mut file = tokio::fs::File::open(path).await?;
        let mut etags = Vec::new();
        let mut sent = 0u64;
        while sent < size {
            let len = part_size.min(size - sent) as usize;
            let mut part = vec![0u8; len];
            file.read_exact(&mut part)
                .await
                .context("reading the file to upload")?;
            let number = (etags.len() + 1).to_string();
            let response = self
                .send(
                    Method::PUT,
                    key,
                    &[("partNumber", number.as_str()), ("uploadId", upload_id)],
                    Payload::Part(Bytes::from(part)),
                    &[],
                    None,
                )
                .await?;
            let etag = response
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            self.upload_answer(response, "part upload").await?;
            if etag.is_empty() {
                bail!("S3 returned no ETag for part {number}");
            }
            etags.push(etag);
            sent += len as u64;
        }
        Ok(etags)
    }

    async fn complete_upload(&self, key: &str, upload_id: &str, etags: Vec<String>) -> Result<()> {
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (i, etag) in etags.iter().enumerate() {
            xml.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                i + 1,
                xml_escape(etag)
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        let response = self
            .send(
                Method::POST,
                key,
                &[("uploadId", upload_id)],
                Payload::Bytes(Bytes::from(xml)),
                &[("content-type", "application/xml".to_string())],
                Some(REQUEST_TIMEOUT),
            )
            .await?;
        // S3 can answer 200 with an error in the body
        let body = ensure_success(response, "multipart upload completion").await?;
        if body.contains("<Error>") {
            let codes = xml_values(&body, "Code");
            bail!("S3 failed to complete the upload: {}", codes.join(", "));
        }
        Ok(())
    }

    /// Creates the bucket (used by tests; an existing bucket of the same owner is fine).
    pub async fn create_bucket(&self) -> Result<()> {
        let response = self
            .send(
                Method::PUT,
                "",
                &[],
                Payload::Empty,
                &[],
                Some(REQUEST_TIMEOUT),
            )
            .await?;
        if response.status() == StatusCode::CONFLICT {
            return Ok(());
        }
        ensure_success(response, "bucket creation")
            .await
            .map(|_| ())
    }

    /// Deletes several objects (missing ones are ignored).
    pub async fn delete_many(&self, keys: &[String]) -> Result<()> {
        for batch in keys.chunks(DELETE_BATCH) {
            let mut xml = String::from("<Delete><Quiet>true</Quiet>");
            for key in batch {
                xml.push_str("<Object><Key>");
                xml.push_str(&xml_escape(key));
                xml.push_str("</Key></Object>");
            }
            xml.push_str("</Delete>");
            let body = Bytes::from(xml);
            let md5 = B64.encode(Md5::digest(&body));
            let response = self
                .send(
                    Method::POST,
                    "",
                    &[("delete", "")],
                    Payload::Bytes(body),
                    &[
                        ("content-md5", md5),
                        ("content-type", "application/xml".to_string()),
                    ],
                    Some(REQUEST_TIMEOUT),
                )
                .await?;
            let body = ensure_success(response, "delete").await?;
            if body.contains("<Error>") {
                let codes = xml_values(&body, "Code");
                bail!("S3 failed to delete some objects: {}", codes.join(", "));
            }
        }
        Ok(())
    }
}

/// The most of an S3 answer (a listing, an error) read into memory.
const MAX_ANSWER: usize = 16 << 20;

/// The object metadata naming the multipart upload that made it.
const UPLOAD_MARK: &str = "x-amz-meta-slonbase-upload";

/// A response's body as text, as far as [`MAX_ANSWER`] (an endpoint that sends on without end
/// must not fill the memory). `whole`: the body is the answer (a listing), so one cut short, by
/// its size or a failed read, is an error and not a part passed on as the whole; without it
/// (an error's text) what was read is enough.
async fn limited_text(mut response: reqwest::Response, whole: bool) -> Result<String> {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_ANSWER {
                    if whole {
                        bail!("the S3 answer is larger than {} MB", MAX_ANSWER >> 20);
                    }
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                if whole {
                    bail!("reading the S3 answer failed: {e}");
                }
                break;
            }
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Returns the body of a successful response, or the S3 error.
async fn ensure_success(response: reqwest::Response, action: &str) -> Result<String> {
    let status = response.status();
    let body = limited_text(response, status.is_success()).await?;
    if status.is_success() {
        return Ok(body);
    }
    let code = xml_values(&body, "Code").into_iter().next();
    let message = xml_values(&body, "Message").into_iter().next();
    match (code, message) {
        (Some(code), Some(message)) => bail!("S3 {action} failed ({status}): {code}: {message}"),
        (Some(code), None) => bail!("S3 {action} failed ({status}): {code}"),
        _ => bail!("S3 {action} failed ({status})"),
    }
}

/// Signs a request (AWS Signature Version 4) and returns the `Authorization` header.
/// `headers` must include `host`, `x-amz-content-sha256` and `x-amz-date`; they're
/// sorted in place. `path` and `query` must already be URI-encoded.
fn sign(
    config: &Config,
    method: &str,
    path: &str,
    query: &str,
    headers: &mut [(String, String)],
    payload_hash: &str,
    now: &chrono::DateTime<chrono::Utc>,
) -> String {
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    let canonical_headers: String = headers
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.trim()))
        .collect();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request =
        format!("{method}\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let signature = signature(config, &canonical_request, now);
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={signed_headers}, Signature={signature}",
        config.access_key,
        scope(config, now)
    )
}

/// The credential scope of a signature made at `now`.
fn scope(config: &Config, now: &chrono::DateTime<chrono::Utc>) -> String {
    format!("{}/{}/s3/aws4_request", now.format("%Y%m%d"), config.region)
}

/// The SigV4 signature of a canonical request made at `now`.
fn signature(
    config: &Config,
    canonical_request: &str,
    now: &chrono::DateTime<chrono::Utc>,
) -> String {
    let date = now.format("%Y%m%d").to_string();
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        now.format("%Y%m%dT%H%M%SZ"),
        scope(config, now),
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );
    let mut key = hmac(format!("AWS4{}", config.secret).as_bytes(), date.as_bytes());
    for part in [config.region.as_str(), "s3", "aws4_request"] {
        key = hmac(&key, part.as_bytes());
    }
    hex::encode(hmac(&key, string_to_sign.as_bytes()))
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// URI-encodes like SigV4 expects: unreserved characters stay, `/` stays in paths.
fn uri_encode(s: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b'/' if !encode_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// The raw inner XML of every `<tag>...</tag>` element.
fn xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        rest = &rest[start + open.len()..];
        let Some(end) = rest.find(&close) else { break };
        out.push(&rest[..end]);
        rest = &rest[end + close.len()..];
    }
    out
}

/// The text of every `<tag>...</tag>` element (S3's responses are simple and flat
/// enough that this beats pulling in an XML parser).
fn xml_values(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        rest = &rest[start + open.len()..];
        let Some(end) = rest.find(&close) else { break };
        out.push(xml_unescape(&rest[..end]));
        rest = &rest[end + close.len()..];
    }
    out
}

/// The first and last byte a `Content-Range` names (`bytes 3-5/10`).
fn parse_range(value: &str) -> Option<(u64, u64)> {
    let span = value.strip_prefix("bytes ")?.split('/').next()?;
    let (from, to) = span.split_once('-')?;
    Some((from.parse().ok()?, to.parse().ok()?))
}

/// `len` bytes of a stream, after the first `skip`; the rest isn't read.
fn slice(
    stream: impl Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    skip: u64,
    len: u64,
) -> ByteStream {
    let state = (Box::pin(stream), skip, len);
    Box::pin(futures_util::stream::try_unfold(
        state,
        |(mut stream, mut skip, mut left)| async move {
            while left > 0 {
                let Some(mut chunk) = stream.try_next().await? else {
                    break;
                };
                let skipped = skip.min(chunk.len() as u64);
                skip -= skipped;
                chunk.advance(skipped as usize);
                chunk.truncate(usize::try_from(left).unwrap_or(usize::MAX));
                if !chunk.is_empty() {
                    left -= chunk.len() as u64;
                    return Ok(Some((chunk, (stream, skip, left))));
                }
            }
            Ok(None)
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn allowed_hosts_match_names_and_whole_addresses() {
        let list = ["minio.internal".to_string(), "10.0.0.5".to_string()];
        assert!(host_listed("minio.internal", &list));
        assert!(host_listed("Bucket.MinIO.internal.", &list));
        assert!(host_listed("10.0.0.5", &list));
        assert!(!host_listed("evil-minio.internal", &list));
        // an address entry is not a suffix: `x.10.0.0.5` is a name someone else controls
        assert!(!host_listed("x.10.0.0.5", &list));
        assert!(!host_listed("10.0.0.50", &list));
    }

    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_metadata_endpoint_is_refused() {
        for endpoint in [
            "http://169.254.169.254",
            "http://169.254.169.254:80/latest",
            "https://[fe80::1]",
            "http://[fd00:ec2::254]",
        ] {
            let config = Config {
                endpoint: endpoint.into(),
                force_path_style: true,
                ..example_config()
            };
            let err = Client::new(config).err().expect(endpoint).to_string();
            assert!(err.contains("metadata"), "{endpoint}: {err}");
        }
        // a private one is fine (MinIO)
        let config = Config {
            endpoint: "http://10.0.0.5:9000".into(),
            force_path_style: true,
            ..example_config()
        };
        assert!(Client::new(config).is_ok());
    }

    fn example_config() -> Config {
        Config {
            endpoint: "https://s3.amazonaws.com".into(),
            bucket: "examplebucket".into(),
            region: "us-east-1".into(),
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            force_path_style: false,
        }
    }

    fn example_time() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap()
    }

    // the example from AWS's "Authenticating Requests: Using Query Parameters" docs
    #[test]
    fn presigns_get_object() {
        let client = Client::new(example_config()).unwrap();
        let url = client.presign_get("test.txt", &example_time(), 86400, &[]);
        assert_eq!(
            url,
            "https://examplebucket.s3.amazonaws.com/test.txt\
             ?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
        // response headers are signed along, in order
        let url = client.presign_get(
            "a b.txt",
            &example_time(),
            60,
            &[(
                "response-content-disposition",
                "attachment; filename=\"a b.txt\"",
            )],
        );
        assert!(
            url.starts_with("https://examplebucket.s3.amazonaws.com/a%20b.txt?"),
            "{url}"
        );
        assert!(
            url.contains("&X-Amz-SignedHeaders=host&response-content-disposition=attachment%3B%20filename%3D%22a%20b.txt%22&X-Amz-Signature="),
            "{url}"
        );
    }

    // the examples from AWS's "Signature Calculations for the Authorization Header" docs
    #[test]
    fn signs_get_object() {
        let mut headers = vec![
            ("host".into(), "examplebucket.s3.amazonaws.com".into()),
            ("range".into(), "bytes=0-9".into()),
            ("x-amz-content-sha256".into(), EMPTY_SHA256.into()),
            ("x-amz-date".into(), "20130524T000000Z".into()),
        ];
        let auth = sign(
            &example_config(),
            "GET",
            "/test.txt",
            "",
            &mut headers,
            EMPTY_SHA256,
            &example_time(),
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn signs_put_object() {
        let payload = "Welcome to Amazon S3.";
        let hash = hex::encode(Sha256::digest(payload));
        let mut headers = vec![
            ("host".into(), "examplebucket.s3.amazonaws.com".into()),
            ("date".into(), "Fri, 24 May 2013 00:00:00 GMT".into()),
            ("x-amz-storage-class".into(), "REDUCED_REDUNDANCY".into()),
            ("x-amz-content-sha256".into(), hash.clone()),
            ("x-amz-date".into(), "20130524T000000Z".into()),
        ];
        let auth = sign(
            &example_config(),
            "PUT",
            &format!("/{}", uri_encode("test$file.text", false)),
            "",
            &mut headers,
            &hash,
            &example_time(),
        );
        assert!(
            auth.ends_with(
                "Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
            ),
            "{auth}"
        );
    }

    #[test]
    fn signs_list_objects() {
        let mut headers = vec![
            ("host".into(), "examplebucket.s3.amazonaws.com".into()),
            ("x-amz-content-sha256".into(), EMPTY_SHA256.into()),
            ("x-amz-date".into(), "20130524T000000Z".into()),
        ];
        let auth = sign(
            &example_config(),
            "GET",
            "/",
            "max-keys=2&prefix=J",
            &mut headers,
            EMPTY_SHA256,
            &example_time(),
        );
        assert!(
            auth.ends_with(
                "Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
            ),
            "{auth}"
        );
    }

    #[test]
    fn urls_by_style() {
        let virtual_hosted = Client::new(example_config()).unwrap();
        assert_eq!(virtual_hosted.host(), "examplebucket.s3.amazonaws.com");
        assert_eq!(virtual_hosted.prefix, "/");

        let path_style = Client::new(Config {
            endpoint: "http://localhost:9000/".into(),
            force_path_style: true,
            ..example_config()
        })
        .unwrap();
        assert_eq!(path_style.host(), "localhost:9000");
        assert_eq!(path_style.prefix, "/examplebucket/");

        assert!(
            Client::new(Config {
                endpoint: "ftp://x".into(),
                ..example_config()
            })
            .is_err()
        );
        assert!(
            Client::new(Config {
                bucket: "a/b".into(),
                ..example_config()
            })
            .is_err()
        );
    }

    /// Runs against an S3-compatible server when `SLONBASE_TEST_S3_ENDPOINT` is set
    /// (with `SLONBASE_TEST_S3_ACCESS_KEY` and `SLONBASE_TEST_S3_SECRET`).
    pub(crate) fn test_config(bucket: &str) -> Option<Config> {
        let endpoint = std::env::var("SLONBASE_TEST_S3_ENDPOINT").ok()?;
        Some(Config {
            endpoint,
            bucket: bucket.into(),
            region: std::env::var("SLONBASE_TEST_S3_REGION").unwrap_or_else(|_| "us-east-1".into()),
            access_key: std::env::var("SLONBASE_TEST_S3_ACCESS_KEY").unwrap_or_default(),
            secret: std::env::var("SLONBASE_TEST_S3_SECRET").unwrap_or_default(),
            force_path_style: true,
        })
    }

    #[tokio::test]
    async fn against_a_server() {
        let bucket = format!("slonbase-unit-{}", crate::ids::random_id(8));
        let Some(config) = test_config(&bucket) else {
            return;
        };
        let mut client = Client::new(config.clone()).unwrap();
        client.create_bucket().await.unwrap();

        client
            .put("a/b/one.txt", Bytes::from_static(b"hello"))
            .await
            .unwrap();
        let object = client.open("a/b/one.txt").await.unwrap().unwrap();
        assert_eq!(object.size, Some(5));
        let data: Vec<Bytes> = object.stream.map(|c| c.unwrap()).collect().await;
        assert_eq!(data.concat(), b"hello");
        assert!(client.exists("a/b/one.txt").await.unwrap());
        assert!(!client.exists("a/b/missing.txt").await.unwrap());
        assert!(client.open("a/b/missing.txt").await.unwrap().is_none());
        client.delete("a/b/missing.txt").await.unwrap();

        // listing pages through all keys; batch deletes
        client.page_size = 7;
        let keys: Vec<String> = (0..23).map(|i| format!("p/k{i:02}")).collect();
        for key in &keys {
            client.put(key, Bytes::from_static(b"x")).await.unwrap();
        }
        client
            .put("pq/other", Bytes::from_static(b"x"))
            .await
            .unwrap();
        let mut listed = client.list("p/").await.unwrap();
        listed.sort();
        assert_eq!(listed, keys);
        client.delete_many(&listed).await.unwrap();
        assert!(client.list("p/").await.unwrap().is_empty());
        assert_eq!(client.list("pq/").await.unwrap(), vec!["pq/other"]);

        // a file in parts (5 MiB is the smallest part S3 takes)
        client.multipart_threshold = 5 << 20;
        client.part_size = 5 << 20;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        let data: Vec<u8> = (0..(11 << 20) + 123).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        client.put_file("big/file.bin", &path).await.unwrap();
        let object = client.open("big/file.bin").await.unwrap().unwrap();
        assert_eq!(object.size, Some(data.len() as u64));
        let read: Vec<Bytes> = object.stream.map(|c| c.unwrap()).collect().await;
        assert!(read.concat() == data, "the parts are put together in order");
        client.delete("big/file.bin").await.unwrap();

        // a wrong secret is rejected by the server
        let wrong = Client::new(Config {
            secret: "wrong".into(),
            ..config
        })
        .unwrap();
        let err = wrong
            .put("a/x", Bytes::from_static(b"x"))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    /// A mock S3 server for multipart uploads: uploads' parts, completed objects, and aborted
    /// upload ids. `fail_part` answers that part number with an error.
    #[derive(Clone, Default)]
    struct MockS3 {
        parts: Arc<Mutex<std::collections::BTreeMap<u32, Vec<u8>>>>,
        objects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
        aborted: Arc<Mutex<Vec<String>>>,
        fail_part: Option<u32>,
        /// The connection is closed, without an answer, for this many of the next requests
        /// that upload a part.
        drop_parts: Arc<std::sync::atomic::AtomicUsize>,
        /// The completion is carried out, and its answer never sent.
        lose_completion: bool,
        /// The completion is refused.
        fail_completion: bool,
        /// The upload mark given to the last upload started, and to each completed object.
        mark: Arc<Mutex<Option<String>>>,
        marks: Arc<Mutex<HashMap<String, String>>>,
    }

    /// Whether one more request is to be dropped.
    fn take(count: &std::sync::atomic::AtomicUsize) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let left = count.load(SeqCst);
        left > 0
            && count
                .compare_exchange(left, left - 1, SeqCst, SeqCst)
                .is_ok()
    }

    async fn mock_s3(
        axum::extract::State(mock): axum::extract::State<MockS3>,
        method: axum::http::Method,
        uri: axum::http::Uri,
        headers: axum::http::HeaderMap,
        body: Bytes,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let query: HashMap<String, String> =
            form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
                .into_owned()
                .collect();
        let key = uri.path().to_string();
        match (
            method.as_str(),
            query.get("uploadId"),
            query.get("partNumber"),
        ) {
            ("POST", None, _) if query.contains_key("uploads") => {
                *mock.mark.lock().unwrap() = headers
                    .get(UPLOAD_MARK)
                    .map(|v| v.to_str().unwrap().to_string());
                "<InitiateMultipartUploadResult><UploadId>up-1</UploadId></InitiateMultipartUploadResult>"
                    .into_response()
            }
            ("PUT", Some(id), Some(n)) if id == "up-1" => {
                let n: u32 = n.parse().unwrap();
                if mock.fail_part == Some(n) {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        "<Error><Code>Nope</Code></Error>",
                    )
                        .into_response();
                }
                // (a handler that panics closes its connection)
                assert!(!take(&mock.drop_parts), "the connection is dropped");
                mock.parts.lock().unwrap().insert(n, body.to_vec());
                ([("etag", format!("\"etag-{n}\""))], "").into_response()
            }
            ("POST", Some(id), None) if id == "up-1" => {
                if mock.lose_completion && mock.objects.lock().unwrap().contains_key(&key) {
                    let gone = "<Error><Code>NoSuchUpload</Code></Error>";
                    return (axum::http::StatusCode::NOT_FOUND, gone).into_response();
                }
                if mock.fail_completion {
                    let refused = "<Error><Code>InvalidPart</Code></Error>";
                    return (axum::http::StatusCode::BAD_REQUEST, refused).into_response();
                }
                let xml = String::from_utf8(body.to_vec()).unwrap();
                let parts = mock.parts.lock().unwrap();
                let numbers = xml_values(&xml, "PartNumber");
                let etags = xml_values(&xml, "ETag");
                assert_eq!(numbers.len(), parts.len());
                let mut object = Vec::new();
                for (n, etag) in numbers.iter().zip(&etags) {
                    let n: u32 = n.parse().unwrap();
                    assert_eq!(etag, &format!("\"etag-{n}\""));
                    object.extend_from_slice(&parts[&n]);
                }
                if let Some(mark) = mock.mark.lock().unwrap().clone() {
                    mock.marks.lock().unwrap().insert(key.clone(), mark);
                }
                mock.objects.lock().unwrap().insert(key, object);
                drop(parts);
                assert!(!mock.lose_completion, "the answer is lost");
                "<CompleteMultipartUploadResult></CompleteMultipartUploadResult>".into_response()
            }
            ("DELETE", Some(id), None) => {
                mock.aborted.lock().unwrap().push(id.clone());
                axum::http::StatusCode::NO_CONTENT.into_response()
            }
            // (the whole object whatever `Range` asks, as a server that ignores it)
            ("GET", None, None) => match mock.objects.lock().unwrap().get(&key) {
                Some(object) => object.clone().into_response(),
                None => axum::http::StatusCode::NOT_FOUND.into_response(),
            },
            ("HEAD", None, None) => match mock.objects.lock().unwrap().get(&key) {
                Some(object) => match mock.marks.lock().unwrap().get(&key) {
                    Some(mark) => ([(UPLOAD_MARK, mark.clone())], object.clone()).into_response(),
                    None => object.clone().into_response(),
                },
                None => axum::http::StatusCode::NOT_FOUND.into_response(),
            },
            _ => axum::http::StatusCode::NOT_IMPLEMENTED.into_response(),
        }
    }

    async fn start_mock(mock: MockS3) -> Client {
        let router = axum::Router::new().fallback(mock_s3).with_state(mock);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut client = Client::new(Config {
            endpoint: format!("http://{addr}"),
            bucket: "b".into(),
            region: "us-east-1".into(),
            access_key: "k".into(),
            secret: "s".into(),
            force_path_style: true,
        })
        .unwrap();
        client.multipart_threshold = 1000;
        client.part_size = 400;
        client
    }

    /// A server that never sends a `Content-Length` (every body is streamed, a HEAD answer
    /// has none): `behaviour` picks what it does with a request for the first byte.
    #[derive(Clone, Copy)]
    enum Lengthless {
        /// Answers with a `Content-Range` (`bytes 0-0/10`).
        Range,
        /// Answers 416 with `bytes */0`, as for an empty object.
        Empty,
        /// Says nothing about the size at all.
        Silent,
        /// Ignores the range and answers 200, with a body that never ends.
        Ignored,
    }

    async fn lengthless(
        axum::extract::State(behaviour): axum::extract::State<Lengthless>,
        method: axum::http::Method,
        headers: axum::http::HeaderMap,
    ) -> axum::response::Response {
        use axum::body::Body;
        use axum::response::IntoResponse;
        const DATA: &[u8] = b"0123456789";
        let streamed = |bytes: &'static [u8]| {
            Body::from_stream(futures_util::stream::iter([Ok::<_, std::io::Error>(
                Bytes::from_static(bytes),
            )]))
        };
        let first_byte = headers.contains_key("range");
        match (method.as_str(), first_byte, behaviour) {
            ("HEAD", _, _) => {
                Body::from_stream(futures_util::stream::empty::<Result<Bytes, std::io::Error>>())
                    .into_response()
            }
            ("GET", true, Lengthless::Range) => (
                axum::http::StatusCode::PARTIAL_CONTENT,
                [("content-range", "bytes 0-0/10")],
                streamed(&DATA[..1]),
            )
                .into_response(),
            ("GET", true, Lengthless::Empty) => (
                axum::http::StatusCode::RANGE_NOT_SATISFIABLE,
                [("content-range", "bytes */0")],
                Body::empty(),
            )
                .into_response(),
            ("GET", true, Lengthless::Silent) => (
                axum::http::StatusCode::PARTIAL_CONTENT,
                streamed(&DATA[..1]),
            )
                .into_response(),
            // (the headers, and then a body that never comes)
            ("GET", true, Lengthless::Ignored) => {
                Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>())
                    .into_response()
            }
            ("GET", false, _) => streamed(DATA).into_response(),
            _ => axum::http::StatusCode::NOT_IMPLEMENTED.into_response(),
        }
    }

    async fn start_lengthless(behaviour: Lengthless) -> Client {
        let router = axum::Router::new()
            .fallback(lengthless)
            .with_state(behaviour);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Client::new(Config {
            endpoint: format!("http://{addr}"),
            bucket: "b".into(),
            region: "us-east-1".into(),
            access_key: "k".into(),
            secret: "s".into(),
            force_path_style: true,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn a_slice_crosses_chunks_and_ends_with_an_error_of_the_stream() {
        use futures_util::TryStreamExt;
        let chunks = |parts: &[&'static str]| {
            let parts: Vec<std::io::Result<Bytes>> = parts
                .iter()
                .map(|p| Ok(Bytes::from_static(p.as_bytes())))
                .collect();
            futures_util::stream::iter(parts)
        };
        let parts = ["01", "", "234", "5", "", "6789"];
        for (skip, len, want) in [
            (0, 10, "0123456789"),
            (3, 4, "3456"),
            (7, 9, "789"),
            (10, 1, ""),
        ] {
            let got: Vec<Bytes> = slice(chunks(&parts), skip, len)
                .try_collect()
                .await
                .unwrap();
            assert!(got.iter().all(|chunk| !chunk.is_empty()), "{skip} {len}");
            assert_eq!(got.concat(), want.as_bytes(), "{skip} {len}");
        }
        let broken = chunks(&["01"]).chain(futures_util::stream::iter([Err(
            std::io::Error::other("cut"),
        )]));
        let got: std::io::Result<Vec<Bytes>> = slice(broken, 1, 5).try_collect().await;
        assert!(got.is_err());
    }

    /// A `206` for another part than the one asked for is refused rather than passed on.
    #[tokio::test]
    async fn a_206_for_another_range_is_refused() {
        for (answered, accepted) in [
            ("bytes 3-5/10", true),
            ("bytes 3-4/5", true),
            ("bytes 0-2/10", false),
            ("bytes 3-9/10", false),
        ] {
            let router = axum::Router::new().fallback(move || async move {
                (
                    axum::http::StatusCode::PARTIAL_CONTENT,
                    [("content-range", answered)],
                    "345",
                )
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let client = Client::new(Config {
                endpoint: format!("http://{addr}"),
                bucket: "b".into(),
                region: "us-east-1".into(),
                access_key: "k".into(),
                secret: "s".into(),
                force_path_style: true,
            })
            .unwrap();
            let got = client.open_range("k", 3, 5).await;
            assert_eq!(got.is_ok(), accepted, "{answered}");
        }
    }

    /// Some S3-compatible servers and proxies ignore `Range` and answer `200` with the whole
    /// object: the part asked for is cut out of it.
    #[tokio::test]
    async fn a_range_the_server_ignores_is_cut_from_the_whole_object() {
        let mock = MockS3::default();
        mock.objects
            .lock()
            .unwrap()
            .insert("/b/k".into(), b"0123456789".to_vec());
        let client = start_mock(mock).await;
        for (start, end, want) in [
            (0, 0, "0"),
            (3, 5, "345"),
            (7, 9, "789"),
            (7, 100, "789"),
            (0, 9, "0123456789"),
            (20, 25, ""),
        ] {
            let object = client.open_range("k", start, end).await.unwrap().unwrap();
            assert_eq!(object.size, Some(want.len() as u64), "{start}-{end}");
            let body: Vec<u8> = object
                .stream
                .try_fold(Vec::new(), |mut all, chunk| async move {
                    all.extend_from_slice(&chunk);
                    Ok(all)
                })
                .await
                .unwrap();
            assert_eq!(body, want.as_bytes(), "{start}-{end}");
        }
    }

    #[tokio::test]
    async fn an_object_without_a_content_length_has_no_size_of_zero() {
        let client = start_lengthless(Lengthless::Range).await;
        // opened: the size is unknown, not 0, and all of the bytes come
        let object = client.open("k").await.unwrap().unwrap();
        assert_eq!(object.size, None);
        let body: Vec<u8> = object
            .stream
            .try_fold(Vec::new(), |mut all, chunk| async move {
                all.extend_from_slice(&chunk);
                Ok(all)
            })
            .await
            .unwrap();
        assert_eq!(body, b"0123456789");
        // a ranged open too
        let object = client.open_range("k", 0, 0).await.unwrap().unwrap();
        assert_eq!(object.size, None);
        // the size comes from the total in the answer to a request for the first byte
        assert_eq!(client.size("k").await.unwrap(), Some(10));
    }

    #[tokio::test]
    async fn an_empty_object_is_found_to_be_empty_without_a_content_length() {
        let client = start_lengthless(Lengthless::Empty).await;
        assert_eq!(client.size("k").await.unwrap(), Some(0));
    }

    #[tokio::test]
    async fn a_size_nobody_gave_is_an_error_and_not_zero() {
        let client = start_lengthless(Lengthless::Silent).await;
        let err = client.size("k").await.unwrap_err();
        assert!(
            format!("{err:#}").contains("didn't say how large"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_range_the_server_ignores_is_not_read_to_find_a_size() {
        let client = start_lengthless(Lengthless::Ignored).await;
        // (the answer's body never ends: reading it would wait for ever)
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), client.size("k"))
            .await
            .expect("the size check waited for the body")
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("didn't say how large"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn multipart_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let data: Vec<u8> = (0..1100u32).map(|i| (i % 256) as u8).collect();
        std::fs::write(&path, &data).unwrap();

        // 400 + 400 + 300 bytes, put together in order
        let mock = MockS3::default();
        let client = start_mock(mock.clone()).await;
        client.put_file("dir/f.bin", &path).await.unwrap();
        assert_eq!(mock.parts.lock().unwrap().len(), 3);
        assert_eq!(mock.objects.lock().unwrap()["/b/dir/f.bin"], data);
        assert!(mock.aborted.lock().unwrap().is_empty());

        // a failed part aborts the upload
        let mock = MockS3 {
            fail_part: Some(2),
            ..Default::default()
        };
        let client = start_mock(mock.clone()).await;
        let err = client.put_file("dir/f.bin", &path).await.unwrap_err();
        assert!(format!("{err:#}").contains("Nope"), "{err:#}");
        assert_eq!(*mock.aborted.lock().unwrap(), vec!["up-1".to_string()]);
        assert!(mock.objects.lock().unwrap().is_empty());

        // small files are a single upload
        std::fs::write(&path, b"small").unwrap();
        let mock = MockS3::default();
        let client = start_mock(mock.clone()).await;
        assert!(
            client.put_file("dir/f.bin", &path).await.is_err(),
            "the mock has no plain PUT"
        );
        assert!(mock.parts.lock().unwrap().is_empty());
    }

    /// An object of the same size that another upload made doesn't make a failed one succeed.
    #[tokio::test]
    async fn another_uploads_object_is_not_taken_for_this_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, vec![7u8; 1100]).unwrap();
        // a part fails, or the completion does
        for (fail_part, fail_completion) in [(Some(2), false), (None, true)] {
            let mock = MockS3 {
                fail_part,
                fail_completion,
                ..Default::default()
            };
            let there = ("/b/f.bin".to_string(), vec![1u8; 1100]);
            mock.objects.lock().unwrap().extend([there]);
            let client = start_mock(mock.clone()).await;
            assert!(client.put_file("f.bin", &path).await.is_err());
            assert_eq!(*mock.aborted.lock().unwrap(), vec!["up-1".to_string()]);
        }
    }

    /// A server that takes an upload, starts its answer and never finishes it.
    async fn half_answering_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                let mut socket = listener.accept().await.unwrap().0;
                let mut request = Vec::new();
                while !request.ends_with(b"backup") {
                    assert!(socket.read_buf(&mut request).await.unwrap() > 0);
                }
                let head = "HTTP/1.1 200 OK\r\netag: \"e\"\r\ncontent-length: 100\r\n\r\n";
                socket.write_all(head.as_bytes()).await.unwrap();
                held.push(socket);
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn an_answer_to_an_upload_that_stalls_ends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, b"backup").unwrap();
        let mut client = client_of(half_answering_server().await);
        client.stall_limit = Duration::from_millis(300);
        let limit = Duration::from_secs(20);
        // a single upload, and a part
        let single = tokio::time::timeout(limit, client.put_file("f.bin", &path))
            .await
            .expect("the upload ends")
            .unwrap_err();
        let part = tokio::time::timeout(limit, client.upload_parts("f.bin", &path, 6, "up-1"))
            .await
            .expect("the part ends")
            .unwrap_err();
        for err in [single, part] {
            assert!(format!("{err:#}").contains("answer stalled"), "{err:#}");
        }
    }

    fn client_of(endpoint: String) -> Client {
        Client::new(Config {
            endpoint,
            force_path_style: true,
            ..example_config()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn a_dropped_connection_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, vec![7u8; 1100]).unwrap();

        let mock = MockS3::default();
        mock.drop_parts
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let client = start_mock(mock.clone()).await;
        client.put_file("dir/f.bin", &path).await.unwrap();
        assert_eq!(mock.objects.lock().unwrap().len(), 1);

        // and no more often than before
        mock.drop_parts
            .store(2, std::sync::atomic::Ordering::SeqCst);
        assert!(client.put_file("dir/g.bin", &path).await.is_err());
        assert_eq!(*mock.aborted.lock().unwrap(), vec!["up-1".to_string()]);
    }

    #[tokio::test]
    async fn a_completion_whose_answer_was_lost_is_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, vec![7u8; 1100]).unwrap();
        let mock = MockS3 {
            lose_completion: true,
            ..Default::default()
        };
        let client = start_mock(mock.clone()).await;
        client.put_file("dir/f.bin", &path).await.unwrap();
        assert!(mock.aborted.lock().unwrap().is_empty());
    }

    /// A server that takes a request's head and body and answers after `after` of the clock
    /// the test controls (`None`: it never reads and never answers).
    async fn slow_server(after: Option<Duration>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Some(after) = after else {
                let mut held = Vec::new();
                loop {
                    held.push(listener.accept().await.unwrap().0);
                }
            };
            let router = axum::Router::new().fallback(move |_: Bytes| async move {
                tokio::time::pause();
                tokio::time::sleep(after).await;
                tokio::time::resume();
                ""
            });
            axum::serve(listener, router).await.unwrap()
        });
        format!("http://{addr}")
    }

    /// An upload may take longer than a download may stall: the single upload of a file and
    /// that of bytes both wait for a slow server.
    #[tokio::test]
    async fn a_slow_upload_is_not_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, b"backup").unwrap();
        let client = client_of(slow_server(Some(Duration::from_secs(90))).await);
        client.put_file("f.bin", &path).await.unwrap();
        client
            .put("f.bin", Bytes::from_static(b"file"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_upload_of_a_file_that_stalls_ends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, b"backup").unwrap();
        let mut client = client_of(slow_server(None).await);
        client.stall_limit = Duration::from_millis(300);
        let err = tokio::time::timeout(Duration::from_secs(20), client.put_file("f.bin", &path))
            .await
            .expect("the upload ends")
            .unwrap_err();
        assert!(format!("{err:#}").contains("stalled"), "{err:#}");
    }

    #[tokio::test]
    async fn a_part_that_stalls_ends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, b"backup").unwrap();
        let mut client = client_of(slow_server(None).await);
        client.stall_limit = Duration::from_millis(300);
        let upload = client.upload_parts("f.bin", &path, 6, "up-1");
        let err = tokio::time::timeout(Duration::from_secs(20), upload)
            .await
            .expect("the upload ends")
            .unwrap_err();
        assert!(format!("{err:#}").contains("stalled"), "{err:#}");
    }

    #[test]
    fn parses_xml() {
        let xml = "<ListBucketResult><IsTruncated>true</IsTruncated>\
                   <Contents><Key>a/b&amp;c.txt</Key></Contents><Contents><Key>a/d</Key></Contents>\
                   <NextContinuationToken>tok</NextContinuationToken></ListBucketResult>";
        assert_eq!(xml_values(xml, "Key"), vec!["a/b&c.txt", "a/d"]);
        assert_eq!(xml_values(xml, "NextContinuationToken"), vec!["tok"]);
        assert_eq!(uri_encode("a b/c~", false), "a%20b/c~");
        assert_eq!(uri_encode("a/b", true), "a%2Fb");
    }
}
