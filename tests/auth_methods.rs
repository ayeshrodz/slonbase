//! End-to-end tests of OTP, MFA and OAuth2 sign-in against PostgreSQL, with a mock
//! OAuth2 provider. See `setup_flow.rs` for how to point them at a database.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use common::*;
use slonbase::app::App;
use slonbase::mail::MemoryMailer;
use slonbase::server;

struct Env {
    tdb: TestDb,
    app: Arc<App>,
    admin: String,
    mailer: Arc<MemoryMailer>,
    _dir: tempfile::TempDir,
}

impl Env {
    async fn new() -> Option<Self> {
        Self::new_with(slonbase::Extensions::default()).await
    }

    async fn new_with(ext: slonbase::Extensions) -> Option<Self> {
        let tdb = TestDb::create().await?;
        // (the mock provider is on this machine, which a provider's address may not be unless
        // the configuration lists it)
        let config = "[server]\noauth2_allow_hosts = [\"127.0.0.1\"]\n";
        let (app, admin, dir) = ready_app_with_file_and(&tdb, config, ext).await;
        let mailer = Arc::new(MemoryMailer::default());
        app.core().unwrap().set_mailer(mailer.clone());
        Some(Self {
            tdb,
            app,
            admin,
            mailer,
            _dir: dir,
        })
    }

    async fn call(
        &self,
        token: Option<&str>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let header = token.map(|t| format!("Bearer {t}"));
        let headers: Vec<(&str, &str)> = header
            .iter()
            .map(|h| ("authorization", h.as_str()))
            .collect();
        request(&self.app, method, uri, &headers, body).await
    }

    async fn ok(&self, token: Option<&str>, method: &str, uri: &str, body: Option<Value>) -> Value {
        let (status, res) = self.call(token, method, uri, body).await;
        assert!(status.is_success(), "{method} {uri} -> {status}: {res}");
        res
    }

    async fn admin(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.call(Some(&self.admin.clone()), method, uri, body)
            .await
    }

    async fn signup(&self, email: &str, password: &str) -> Value {
        self.ok(
            None,
            "POST",
            "/api/collections/users/records",
            Some(json!({ "email": email, "password": password, "passwordConfirm": password })),
        )
        .await
    }

    async fn login(&self, body: Value) -> (StatusCode, Value) {
        self.call(
            None,
            "POST",
            "/api/collections/users/auth-with-password",
            Some(body),
        )
        .await
    }

    /// Waits for an email to `to` sent after the first `skip` emails. The mail is sent in the
    /// background, so on a busy machine it can take a while: it is waited for by the clock, long
    /// enough that only an email that is never sent fails.
    async fn mail_after(&self, skip: usize, to: &str) -> slonbase::mail::Message {
        let find = || {
            self.mailer
                .sent
                .lock()
                .unwrap()
                .iter()
                .skip(skip)
                .rev()
                .find(|m| m.to == to)
                .cloned()
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            if let Some(m) = find() {
                return m;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // (once more: the mail may have come in during the last sleep)
        find().unwrap_or_else(|| panic!("no email sent to {to}"))
    }

    fn mail_count(&self) -> usize {
        self.mailer.sent.lock().unwrap().len()
    }

    async fn count(&self, sql: &str) -> i64 {
        let client = self.tdb.pool().get().await.unwrap();
        client.query_one(sql, &[]).await.unwrap().get(0)
    }

    async fn finish(self) {
        drop(self.app);
        self.tdb.drop_db().await;
    }
}

async fn users_collection(env: &Env, extra: Value) -> Value {
    let mut body = json!({
        "name": "users",
        "type": "auth",
        "fields": [
            { "name": "name", "type": "text" },
            { "name": "role", "type": "text" },
            { "name": "avatar", "type": "file", "mimeTypes": ["image/png"] }
        ],
        "listRule": "id = @request.auth.id",
        "viewRule": "id = @request.auth.id",
        "createRule": "",
        "updateRule": "id = @request.auth.id",
        "deleteRule": "id = @request.auth.id"
    });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    let (status, res) = env.admin("POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

/// The digits of the OTP in an email.
fn otp_from_mail(html: &str) -> String {
    let start = html.find("<strong>").expect("OTP in the email") + "<strong>".len();
    html[start..start + html[start..].find('<').unwrap()].to_string()
}

async fn request_otp(env: &Env, email: &str) -> (String, String) {
    // one OTP email a minute per account: these requests come in quick succession
    let client = env.tdb.pool().get().await.unwrap();
    client
        .execute("DELETE FROM _slonbase.mail_sent", &[])
        .await
        .unwrap();
    drop(client);
    let skip = env.mail_count();
    let res = env
        .ok(
            None,
            "POST",
            "/api/collections/users/request-otp",
            Some(json!({ "email": email })),
        )
        .await;
    let otp_id = res["otpId"].as_str().unwrap().to_string();
    let mail = env.mail_after(skip, email).await;
    (otp_id, otp_from_mail(&mail.html))
}

#[tokio::test]
async fn otp_and_mfa() {
    let Some(env) = Env::new().await else {
        return;
    };
    users_collection(&env, json!({})).await;

    // disabled by default
    let (status, _) = env
        .call(
            None,
            "POST",
            "/api/collections/users/request-otp",
            Some(json!({ "email": "a@example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let methods = env
        .ok(None, "GET", "/api/collections/users/auth-methods", None)
        .await;
    assert_eq!(methods["otp"], json!({ "enabled": false, "duration": 0 }));

    // MFA needs two methods
    let (status, res) = env
        .admin(
            "PATCH",
            "/api/collections/users",
            Some(json!({ "mfa": { "enabled": true } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res.pointer("/data/mfa/enabled").is_some(), "{res}");
    let (status, res) = env
        .admin(
            "PATCH",
            "/api/collections/users",
            Some(json!({ "otp": { "enabled": true, "length": 2 } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res.pointer("/data/otp/length").is_some(), "{res}");
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "otp": { "enabled": true, "length": 6, "duration": 300 } })),
    )
    .await;
    let methods = env
        .ok(None, "GET", "/api/collections/users/auth-methods", None)
        .await;
    assert_eq!(methods["otp"], json!({ "enabled": true, "duration": 300 }));

    let user = env.signup("a@example.com", "password123").await;
    assert_eq!(user["verified"], false);

    // unknown emails get an id too, but no email
    let skip = env.mail_count();
    let res = env
        .ok(
            None,
            "POST",
            "/api/collections/users/request-otp",
            Some(json!({ "email": "nobody@example.com" })),
        )
        .await;
    assert_eq!(res["otpId"].as_str().unwrap().len(), 15);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(env.mail_count(), skip);
    // only the case of ASCII letters is folded, as for a registered email: else a lookalike
    // getting the same id would tell that an address is unknown
    let mut ids = Vec::new();
    for email in [
        "kim@example.com",
        "\u{212A}im@example.com",
        "KIM@example.com ",
    ] {
        let res = env
            .ok(
                None,
                "POST",
                "/api/collections/users/request-otp",
                Some(json!({ "email": email })),
            )
            .await;
        ids.push(res["otpId"].clone());
    }
    assert_ne!(ids[0], ids[1]);
    assert_eq!(ids[0], ids[2]);
    let (status, _) = env
        .call(
            None,
            "POST",
            "/api/collections/users/auth-with-otp",
            Some(json!({ "otpId": res["otpId"], "password": "123456" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // sign in with an OTP
    let (otp_id, code) = request_otp(&env, "a@example.com").await;
    assert_eq!(code.len(), 6);
    assert!(code.chars().all(|c| c.is_ascii_digit()));
    let wrong = if code == "000000" { "111111" } else { "000000" };
    let (status, res) = env
        .call(
            None,
            "POST",
            "/api/collections/users/auth-with-otp",
            Some(json!({ "otpId": otp_id, "password": wrong })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(res["message"], "Invalid or expired OTP.");
    let res = env
        .ok(
            None,
            "POST",
            "/api/collections/users/auth-with-otp",
            Some(json!({ "otpId": otp_id, "password": code })),
        )
        .await;
    assert_eq!(res["record"]["email"], "a@example.com");
    assert_eq!(res["record"]["verified"], true, "the OTP proves the email");
    assert!(res["token"].is_string());
    // verifying this way replaced the password: set it again for the MFA sign-ins below
    let uri = format!(
        "/api/collections/users/records/{}",
        res["record"]["id"].as_str().unwrap()
    );
    let body = json!({ "password": "password123", "passwordConfirm": "password123" });
    let (status, patched) = env.admin("PATCH", &uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    // single use
    let (status, _) = env
        .call(
            None,
            "POST",
            "/api/collections/users/auth-with-otp",
            Some(json!({ "otpId": otp_id, "password": code })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // too many wrong attempts invalidate an OTP
    let (otp_id, code) = request_otp(&env, "a@example.com").await;
    let wrong = if code == "000000" { "111111" } else { "000000" };
    for _ in 0..5 {
        env.call(
            None,
            "POST",
            "/api/collections/users/auth-with-otp",
            Some(json!({ "otpId": otp_id, "password": wrong })),
        )
        .await;
    }
    let (status, _) = env
        .call(
            None,
            "POST",
            "/api/collections/users/auth-with-otp",
            Some(json!({ "otpId": otp_id, "password": code })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // MFA: the first method answers 401 with an mfaId, the second one signs in
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "mfa": { "enabled": true, "duration": 120 } })),
    )
    .await;
    let methods = env
        .ok(None, "GET", "/api/collections/users/auth-methods", None)
        .await;
    assert_eq!(methods["mfa"], json!({ "enabled": true, "duration": 120 }));

    let (status, res) = env
        .login(json!({ "identity": "a@example.com", "password": "password123" }))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{res}");
    let mfa_id = res["mfaId"].as_str().unwrap().to_string();
    assert!(res.get("token").is_none());

    // the same method again isn't a second factor
    let (status, res) = env
        .login(json!({ "identity": "a@example.com", "password": "password123", "mfaId": mfa_id }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        res["message"],
        "A different authentication method is required."
    );

    // another record can't use it
    let other = env.signup("b@example.com", "password123").await;
    let (_, code_b) = request_otp(&env, "b@example.com").await;
    let otp_b = env
        .count(&format!(
            "SELECT count(*) FROM _slonbase.otps WHERE record_id = '{}'",
            other["id"].as_str().unwrap()
        ))
        .await;
    assert_eq!(otp_b, 1);
    let (otp_id_b, code_b2) = request_otp(&env, "b@example.com").await;
    let _ = code_b;
    let (status, res) = env
        .call(
            None,
            "POST",
            &format!("/api/collections/users/auth-with-otp?mfaId={mfa_id}"),
            Some(json!({ "otpId": otp_id_b, "password": code_b2 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(res["message"], "Invalid MFA session.");

    // the OTP completes the sign-in (mfaId in the query string works too)
    let (otp_id, code) = request_otp(&env, "a@example.com").await;
    let res = env
        .ok(
            None,
            "POST",
            &format!("/api/collections/users/auth-with-otp?mfaId={mfa_id}"),
            Some(json!({ "otpId": otp_id, "password": code })),
        )
        .await;
    let token = res["token"].as_str().unwrap().to_string();
    let me = env
        .ok(
            Some(&token),
            "GET",
            &format!(
                "/api/collections/users/records/{}",
                user["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(me["email"], "a@example.com");
    // the MFA session is single use
    let (status, res) = env
        .login(json!({ "identity": "a@example.com", "password": "password123", "mfaId": mfa_id }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(res["message"], "Invalid or expired MFA session.");

    // the MFA rule limits which records need it
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "mfa": { "enabled": true, "rule": "role = 'admin'" } })),
    )
    .await;
    let (status, res) = env
        .login(json!({ "identity": "a@example.com", "password": "password123" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let client = env.tdb.pool().get().await.unwrap();
    client
        .execute(
            "UPDATE slonbase.users SET role = 'admin' WHERE email = 'a@example.com'",
            &[],
        )
        .await
        .unwrap();
    let (status, _) = env
        .login(json!({ "identity": "a@example.com", "password": "password123" }))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, res) = env
        .admin(
            "PATCH",
            "/api/collections/users",
            Some(json!({ "mfa": { "enabled": true, "rule": "nope ~" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");

    // deleting a record removes its OTPs and MFA sessions
    let pending = |id: &str| {
        format!(
            "SELECT (SELECT count(*) FROM _slonbase.otps WHERE record_id = '{id}')
                  + (SELECT count(*) FROM _slonbase.mfas WHERE record_id = '{id}')"
        )
    };
    let id = user["id"].as_str().unwrap();
    assert!(env.count(&pending(id)).await > 0);
    env.ok(
        Some(&env.admin.clone()),
        "DELETE",
        &format!("/api/collections/users/records/{id}"),
        None,
    )
    .await;
    assert_eq!(env.count(&pending(id)).await, 0);

    drop(client);
    env.finish().await;
}

// ---------------------------------------------------------------------------
// OAuth2

/// A mock OpenID Connect provider. Codes are `code-{user}`; each user's info is set by
/// the test.
#[derive(Clone, Default)]
struct Provider {
    users: Arc<Mutex<HashMap<String, Value>>>,
    /// The token requests received.
    requests: Arc<Mutex<Vec<HashMap<String, String>>>>,
}

impl Provider {
    async fn start() -> (Self, String) {
        let provider = Self::default();
        let router = Router::new()
            .route("/token", post(token))
            // GraphQL providers (Linear, monday.com) POST their query
            .route("/userinfo", get(userinfo).post(userinfo))
            .route("/userinfo/emails", get(emails))
            .route("/jwks", get(jwks))
            .route(
                "/avatar.png",
                get(|| async {
                    let mut png = Vec::new();
                    image_png(&mut png);
                    ([("content-type", "image/png")], png)
                }),
            )
            .with_state(provider.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (provider, url)
    }

    fn set_user(&self, name: &str, info: Value) {
        self.users.lock().unwrap().insert(name.to_string(), info);
    }
}

/// A 1x1 PNG.
fn image_png(out: &mut Vec<u8>) {
    out.extend_from_slice(&[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]);
}

async fn token(
    State(provider): State<Provider>,
    headers: HeaderMap,
    Form(mut form): Form<HashMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    // the client's credentials may come with HTTP Basic authentication instead of the form
    let basic = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .map(|v| {
            use base64::Engine;
            let decoded = base64::engine::general_purpose::STANDARD.decode(v).unwrap();
            String::from_utf8(decoded).unwrap()
        });
    if let Some(basic) = &basic {
        form.insert("basic".into(), basic.clone());
    }
    provider.requests.lock().unwrap().push(form.clone());
    let user = form
        .get("code")
        .and_then(|c| c.strip_prefix("code-"))
        .unwrap_or_default();
    let secret_ok = form.get("client_secret").map(String::as_str) == Some("s3cret")
        || basic.as_deref() == Some("client-1:s3cret");
    let valid = secret_ok
        && form.get("grant_type").map(String::as_str) == Some("authorization_code")
        && provider.users.lock().unwrap().contains_key(user);
    if !valid {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_grant" })),
        );
    }
    // an OpenID Connect id_token with the user's info, signed with the key at /jwks
    let mut claims = provider.users.lock().unwrap()[user].clone();
    claims["aud"] = json!("client-1");
    if claims.get("iss").is_none() {
        claims["iss"] = json!("https://id.test");
    }
    claims["exp"] = json!(chrono::Utc::now().timestamp() + 60);
    let signed = format!(
        "{}.{}",
        b64(json!({ "alg": "EdDSA", "kid": "k1" })
            .to_string()
            .as_bytes()),
        b64(claims.to_string().as_bytes())
    );
    let id_token = format!(
        "{signed}.{}",
        b64(SIGNING_KEY.sign(signed.as_bytes()).as_ref())
    );
    // VK sends the address with the token
    let token_email = provider.users.lock().unwrap()[user]
        .get("_token_email")
        .cloned()
        .unwrap_or(Value::Null);
    (
        StatusCode::OK,
        Json(json!({
            "access_token": format!("token-{user}"),
            "refresh_token": "refresh",
            "token_type": "Bearer",
            "expires_in": 3600,
            "id_token": id_token,
            "email": token_email,
        })),
    )
}

fn b64(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

/// The mock provider's id_token signing key.
static SIGNING_KEY: std::sync::LazyLock<ring::signature::Ed25519KeyPair> =
    std::sync::LazyLock::new(|| {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
    });

async fn jwks() -> Json<Value> {
    use ring::signature::KeyPair;
    Json(json!({ "keys": [{
        "kty": "OKP", "crv": "Ed25519", "kid": "k1", "alg": "EdDSA",
        "x": b64(SIGNING_KEY.public_key().as_ref()),
    }] }))
}

async fn userinfo(
    State(provider): State<Provider>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let user = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer token-"))
        .unwrap_or_default()
        .to_string();
    match provider.users.lock().unwrap().get(&user) {
        Some(info) => (StatusCode::OK, Json(info.clone())),
        None => (StatusCode::UNAUTHORIZED, Json(json!({}))),
    }
}

/// The emails set as `{user}:emails`, else Bitbucket's. An object with a `status` is a failure
/// to answer with, and its `headers` and `body`.
async fn emails(State(provider): State<Provider>, headers: HeaderMap) -> Response {
    let user = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer token-"))
        .unwrap_or_default();
    match provider
        .users
        .lock()
        .unwrap()
        .get(&format!("{user}:emails"))
    {
        Some(failure) if failure["status"].is_u64() => {
            let status = failure["status"].as_u64().unwrap() as u16;
            let mut headers = HeaderMap::new();
            for (name, value) in failure["headers"].as_object().into_iter().flatten() {
                headers.insert(
                    axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    value.as_str().unwrap().parse().unwrap(),
                );
            }
            let status = StatusCode::from_u16(status).unwrap();
            (status, headers, Json(failure["body"].clone())).into_response()
        }
        Some(list) => Json(list.clone()).into_response(),
        None => Json(json!({ "values": [
            { "email": "old@bb.test", "is_primary": false, "is_confirmed": true },
            { "email": "bea@bb.test", "is_primary": true, "is_confirmed": true },
        ] }))
        .into_response(),
    }
}

async fn oauth2(env: &Env, token: Option<&str>, user: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({
        "provider": "oidc",
        "code": format!("code-{user}"),
        "codeVerifier": "verifier",
        "redirectURL": "http://localhost/callback",
    });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    env.call(
        token,
        "POST",
        "/api/collections/users/auth-with-oauth2",
        Some(body),
    )
    .await
}

#[tokio::test]
async fn oauth2_finds_an_account_by_a_verified_email_only() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    let providers: Vec<Value> = ["gitlab", "facebook", "box", "linear", "notion", "yandex"]
        .iter()
        .map(|name| {
            json!({
                "name": name,
                "clientId": "client-1",
                "clientSecret": "s3cret",
                "authURL": format!("{url}/authorize"),
                "tokenURL": format!("{url}/token"),
                "userInfoURL": format!("{url}/userinfo"),
            })
        })
        .collect();
    users_collection(
        &env,
        json!({ "oauth2": { "enabled": true, "providers": providers } }),
    )
    .await;
    let ann = env.signup("ann@example.com", "password-123").await;
    let email = "ann@example.com";

    for (name, info) in [
        ("gitlab", json!({ "id": 1, "email": email })),
        ("facebook", json!({ "id": "f1", "email": email })),
        (
            "box",
            json!({ "id": "b1", "login": email, "status": "active" }),
        ),
        (
            "linear",
            json!({ "data": { "viewer": { "id": "l1", "email": email, "active": true } } }),
        ),
        (
            "notion",
            json!({ "bot": { "owner": { "user": { "id": "n1",
                "person": { "email": email, "email_verified": false } } } } }),
        ),
        ("yandex", json!({ "id": "y1", "default_email": email })),
    ] {
        provider.set_user(name, info);
        // neither the record is found, nor can one be made with the address it has
        for data in [json!({}), json!({ "email": email })] {
            let extra = json!({ "provider": name, "createData": data });
            let (status, res) = oauth2(&env, None, name, extra).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {res}");
        }
    }
    let links = env
        .count("SELECT count(*) FROM slonbase.\"_externalAuths\"")
        .await;
    assert_eq!(links, 0);

    // an address the client gives makes a new record, which isn't verified
    let extra = json!({ "provider": "facebook", "createData": { "email": "new@example.com" } });
    let (status, res) = oauth2(&env, None, "facebook", extra).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["verified"], false);
    assert_ne!(res["record"]["id"], ann["id"]);

    // a confirmed address finds the record
    provider.set_user(
        "gitlab",
        json!({ "id": 2, "email": email, "confirmed_at": "2012-05-23T09:05:22Z" }),
    );
    let (status, res) = oauth2(&env, None, "gitlab", json!({ "provider": "gitlab" })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["id"], ann["id"]);
    env.finish().await;
}

/// With a provider whose address isn't used, an account is linked by signing in to it. The
/// link stays if the account was verified, and is removed by verifying it afterwards.
#[tokio::test]
async fn oauth2_links_an_account_without_a_provider_email_once_it_is_verified() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    users_collection(
        &env,
        json!({ "oauth2": { "enabled": true, "providers": [{
            "name": "facebook", "clientId": "client-1", "clientSecret": "s3cret",
            "authURL": format!("{url}/authorize"), "tokenURL": format!("{url}/token"),
            "userInfoURL": format!("{url}/userinfo"),
        }] } }),
    )
    .await;
    let facebook = json!({ "provider": "facebook" });
    let verify = async |email: &str| {
        let body = json!({ "email": email });
        let token = mailed_token(&env, None, "verification", body, email).await;
        confirm(&env, "verification", json!({ "token": token })).await;
    };
    let sign_in = async |email: &str, password: &str| {
        let (status, res) = env
            .login(json!({ "identity": email, "password": password }))
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res["token"].as_str().unwrap().to_string()
    };

    // an existing account: verified, signed in to, then linked
    let email = "ann@example.com";
    let id = env.signup(email, "password-123").await["id"]
        .as_str()
        .unwrap()
        .to_string();
    provider.set_user("ann", json!({ "id": "fb-ann", "email": email }));
    verify(email).await;
    let token = sign_in(email, "password-123").await;
    let (status, res) = oauth2(&env, Some(&token), "ann", facebook.clone()).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["id"], id.as_str());
    let (status, res) = oauth2(&env, None, "ann", facebook.clone()).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["id"], id.as_str());

    // a record made with the client's address is unverified: verifying it removes the link
    let email = "bea@example.com";
    provider.set_user("bea", json!({ "id": "fb-bea", "email": email }));
    let extra = json!({ "provider": "facebook", "createData": {
        "email": email, "password": "password-123", "passwordConfirm": "password-123" } });
    let (status, res) = oauth2(&env, None, "bea", extra).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let id = res["record"]["id"].as_str().unwrap().to_string();
    assert_eq!(links_of(&env, &id, "fb-bea").await, 1);
    verify(email).await;
    assert_eq!(links_of(&env, &id, "fb-bea").await, 0);
    let (status, res) = oauth2(&env, None, "bea", facebook.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    // linked again from a signed-in session, it stays
    let token = sign_in(email, "password-123").await;
    let (status, res) = oauth2(&env, Some(&token), "bea", facebook.clone()).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = oauth2(&env, None, "bea", facebook.clone()).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["id"], id.as_str());
    env.finish().await;
}

/// GitHub's public email is used when its emails list shows it verified, else the primary
/// verified one.
#[tokio::test]
async fn oauth2_takes_the_github_email_from_the_verified_list() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    users_collection(
        &env,
        json!({ "oauth2": { "enabled": true, "providers": [{
            "name": "github", "clientId": "client-1", "clientSecret": "s3cret",
            "authURL": format!("{url}/authorize"), "tokenURL": format!("{url}/token"),
            "userInfoURL": format!("{url}/userinfo"),
        }] } }),
    )
    .await;
    let entry = |email: &str, primary: bool, verified: bool| json!({ "email": email, "primary": primary, "verified": verified });
    let cases = [
        // (user, public email, emails list, the address used)
        (
            "public",
            json!("Pub@gh.test"),
            json!([
                entry("main1@gh.test", true, true),
                entry("pub@gh.test", false, true)
            ]),
            "Pub@gh.test",
        ),
        (
            "unverified",
            json!("other@gh.test"),
            json!([
                entry("other@gh.test", false, false),
                entry("main2@gh.test", true, true)
            ]),
            "main2@gh.test",
        ),
        (
            "unlisted",
            json!("elsewhere@gh.test"),
            json!([entry("main3@gh.test", true, true)]),
            "main3@gh.test",
        ),
        (
            "private",
            Value::Null,
            json!([entry("main4@gh.test", true, true)]),
            "main4@gh.test",
        ),
        (
            "none",
            json!("new@gh.test"),
            json!([entry("new@gh.test", true, false)]),
            "",
        ),
        // the token may not read the list: no scope or permission for it
        (
            "refused",
            json!("pub5@gh.test"),
            json!({ "status": 403 }),
            "",
        ),
        (
            "missing",
            json!("pub6@gh.test"),
            json!({ "status": 404 }),
            "",
        ),
    ];
    for (id, (user, public, list, used)) in cases.into_iter().enumerate() {
        provider.set_user(
            user,
            json!({ "id": id + 1, "login": user, "email": public }),
        );
        provider.set_user(&format!("{user}:emails"), list);
        let data = if used.is_empty() {
            json!({ "email": format!("{user}@example.com") })
        } else {
            json!({})
        };
        let extra = json!({ "provider": "github", "createData": data });
        let (status, res) = oauth2(&env, None, user, extra).await;
        assert_eq!(status, StatusCode::OK, "{user}: {res}");
        assert_eq!(res["meta"]["email"], used, "{user}");
        assert_eq!(res["record"]["verified"], !used.is_empty(), "{user}");
    }

    // any other failure fails the sign-in, so that no account is made without the address
    let records = async || {
        let (status, res) = env
            .admin("GET", "/api/collections/users/records", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res["totalItems"].as_i64().unwrap()
    };
    let before = records().await;
    for (id, failure) in [
        json!({ "status": 500 }),
        json!({ "status": 401 }),
        json!({ "status": 429 }),
        json!({ "status": 403, "headers": { "x-ratelimit-remaining": "0" } }),
        json!({ "status": 403, "headers": { "retry-after": "60" } }),
        json!({ "status": 403,
                "body": { "message": "You have exceeded a secondary rate limit." } }),
        json!({ "status": 200 }),
    ]
    .into_iter()
    .enumerate()
    {
        let user = format!("failing{id}");
        provider.set_user(&user, json!({ "id": 100 + id, "login": user }));
        provider.set_user(&format!("{user}:emails"), failure.clone());
        let data = json!({ "email": format!("{user}@example.com") });
        let extra = json!({ "provider": "github", "createData": data });
        let (status, res) = oauth2(&env, None, &user, extra).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{failure}: {res}");
        assert_eq!(res["message"], "Failed to fetch OAuth2 user.", "{failure}");
    }
    assert_eq!(records().await, before);
    env.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn otp_attempts_hold_under_concurrent_guesses() {
    let Some(env) = Env::new().await else {
        return;
    };
    users_collection(
        &env,
        json!({ "otp": { "enabled": true, "length": 6, "duration": 300 } }),
    )
    .await;
    env.signup("a@example.com", "password-123").await;
    let (otp_id, code) = request_otp(&env, "a@example.com").await;

    // many wrong guesses at once: each one waits on bcrypt, so they all start before
    // any of them fails
    let mut guesses = tokio::task::JoinSet::new();
    for i in 0..40 {
        let app = env.app.clone();
        let mut wrong = format!("{:06}", 100_000 + i);
        if wrong == code {
            wrong = "999999".into();
        }
        let body = json!({ "otpId": otp_id, "password": wrong });
        guesses.spawn(async move {
            request(
                &app,
                "POST",
                "/api/collections/users/auth-with-otp",
                &[],
                Some(body),
            )
            .await
            .0
        });
    }
    while let Some(status) = guesses.join_next().await {
        assert_eq!(status.unwrap(), StatusCode::BAD_REQUEST);
    }
    let checked = env
        .count(&format!(
            "SELECT COALESCE(max(attempts), 0)::bigint FROM _slonbase.otps WHERE id = '{otp_id}'"
        ))
        .await;
    assert!(
        checked <= 5,
        "{checked} guesses were checked against the OTP"
    );
    // and it's used up
    let (status, _) = env
        .call(
            None,
            "POST",
            "/api/collections/users/auth-with-otp",
            Some(json!({ "otpId": otp_id, "password": code })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    env.finish().await;
}

#[tokio::test]
async fn oauth2_sign_in() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    let oauth2_options = json!({
        "enabled": true,
        "providers": [{
            "name": "oidc",
            "displayName": "Test ID",
            "clientId": "client-1",
            "clientSecret": "s3cret",
            "authURL": format!("{url}/authorize"),
            "tokenURL": format!("{url}/token"),
            "userInfoURL": format!("{url}/userinfo"),
        }],
        "mappedFields": { "name": "name", "avatarURL": "avatar" },
    });

    // invalid options
    let (status, res) = env
        .admin(
            "POST",
            "/api/collections",
            Some(json!({
                "name": "bad", "type": "auth",
                "oauth2": { "enabled": true, "providers": [
                    { "name": "nope", "clientId": "x", "clientSecret": "y" },
                    { "name": "oidc2", "clientId": "x", "clientSecret": "y" },
                ], "mappedFields": { "name": "missing" } },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for key in [
        "/data/oauth2/providers/0/name",
        "/data/oauth2/providers/1/authURL",
        "/data/oauth2/mappedFields/name",
    ] {
        assert!(res.pointer(key).is_some(), "{key}: {res}");
    }

    let created = users_collection(&env, json!({ "oauth2": oauth2_options })).await;
    // client secrets are never returned, and kept when an update leaves them empty
    assert_eq!(created["oauth2"]["providers"][0]["clientSecret"], "");
    assert_eq!(created["oauth2"]["providers"][0]["clientId"], "client-1");
    let mut options = created["oauth2"].clone();
    options["providers"][0]["displayName"] = json!("Test Identity");
    let (status, updated) = env
        .admin(
            "PATCH",
            "/api/collections/users",
            Some(json!({ "oauth2": options })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["oauth2"]["providers"][0]["clientSecret"], "");
    let listed = env
        .ok(Some(&env.admin.clone()), "GET", "/api/collections", None)
        .await;
    assert!(!listed.to_string().contains("s3cret"));

    // auth methods
    let methods = env
        .ok(None, "GET", "/api/collections/users/auth-methods", None)
        .await;
    assert_eq!(methods["oauth2"]["enabled"], true);
    let entry = &methods["oauth2"]["providers"][0];
    assert_eq!(entry["name"], "oidc");
    assert_eq!(entry["displayName"], "Test Identity");
    let auth_url = entry["authURL"].as_str().unwrap();
    assert!(auth_url.starts_with(&format!("{url}/authorize?client_id=client-1&")));
    assert!(auth_url.ends_with("&redirect_uri="));
    assert!(auth_url.contains("scope=openid+email+profile"));
    assert_eq!(entry["codeChallengeMethod"], "S256");
    assert_eq!(entry["state"].as_str().unwrap().len(), 30);
    assert!(!methods.to_string().contains("s3cret"));

    // a new account signs up, with mapped fields and a downloaded avatar
    provider.set_user(
        "ann",
        json!({ "sub": "p-ann", "email": "ann@example.com", "email_verified": true,
                "name": "Ann", "picture": format!("{url}/avatar.png") }),
    );
    let (status, res) = oauth2(
        &env,
        None,
        "ann",
        json!({ "createData": { "role": "member" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["isNew"], true);
    assert_eq!(res["meta"]["id"], "p-ann");
    assert_eq!(res["meta"]["accessToken"], "token-ann");
    assert_eq!(res["meta"]["refreshToken"], "refresh");
    assert!(res["meta"]["expiry"].as_str().unwrap().ends_with('Z'));
    assert_eq!(res["meta"]["rawUser"]["name"], "Ann");
    let ann = res["record"].clone();
    assert_eq!(ann["email"], "ann@example.com");
    assert_eq!(ann["verified"], true);
    assert_eq!(ann["name"], "Ann");
    assert_eq!(ann["role"], "member");
    assert!(ann["avatar"].as_str().unwrap().ends_with(".png"), "{ann}");
    let token = res["token"].as_str().unwrap().to_string();
    env.ok(
        Some(&token),
        "GET",
        &format!(
            "/api/collections/users/records/{}",
            ann["id"].as_str().unwrap()
        ),
        None,
    )
    .await;
    let request = provider.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(request["client_id"], "client-1");
    assert_eq!(request["code_verifier"], "verifier");
    assert_eq!(request["redirect_uri"], "http://localhost/callback");

    // signing in again finds the linked record
    provider.set_user(
        "ann",
        json!({ "sub": "p-ann", "email": "ann.new@example.com", "email_verified": true }),
    );
    let (status, res) = oauth2(&env, None, "ann", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["isNew"], false);
    assert_eq!(res["record"]["id"], ann["id"]);
    assert_eq!(res["record"]["email"], "ann@example.com");

    // a bad code or a provider error
    let (status, res) = oauth2(&env, None, "nobody", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(res["message"], "Failed to fetch OAuth2 token.");
    let (status, res) = oauth2(&env, None, "ann", json!({ "provider": "github" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(res["data"]["provider"].is_object(), "{res}");
    let (status, _) = oauth2(&env, None, "ann", json!({ "redirectURL": "" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // an unverified record with the provider's email: someone may have signed up with an
    // address they don't own, so its password stops working
    let squatter = env.signup("bob@example.com", "password123").await;
    provider.set_user(
        "bob",
        json!({ "sub": "p-bob", "email": "bob@example.com", "email_verified": true }),
    );
    let (status, res) = oauth2(&env, None, "bob", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["isNew"], false);
    assert_eq!(res["record"]["id"], squatter["id"]);
    assert_eq!(res["record"]["verified"], true);
    let (status, _) = env
        .login(json!({ "identity": "bob@example.com", "password": "password123" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // a verified record with the provider's email keeps its password
    let carol = env.signup("carol@example.com", "password123").await;
    let client = env.tdb.pool().get().await.unwrap();
    client
        .execute(
            "UPDATE slonbase.users SET verified = TRUE WHERE email = 'carol@example.com'",
            &[],
        )
        .await
        .unwrap();
    provider.set_user(
        "carol",
        json!({ "sub": "p-carol", "email": "carol@example.com", "email_verified": true }),
    );
    let (_, res) = oauth2(&env, None, "carol", json!({})).await;
    assert_eq!(res["record"]["id"], carol["id"]);
    let (status, _) = env
        .login(json!({ "identity": "carol@example.com", "password": "password123" }))
        .await;
    assert_eq!(status, StatusCode::OK);

    // unverified provider emails are ignored: no link by email, and the sign-up needs one
    provider.set_user(
        "eve",
        json!({ "sub": "p-eve", "email": "carol@example.com", "email_verified": false }),
    );
    let (status, res) = oauth2(&env, None, "eve", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res["data"]["email"].is_object(), "{res}");
    let (status, res) = oauth2(
        &env,
        None,
        "eve",
        json!({ "createData": { "email": "eve@example.com" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_ne!(res["record"]["id"], carol["id"]);
    assert_eq!(res["record"]["email"], "eve@example.com");
    assert_eq!(res["record"]["verified"], false);

    // a signed-in record links another provider account to itself
    let dave = env.signup("dave@example.com", "password123").await;
    let (_, login) = env
        .login(json!({ "identity": "dave@example.com", "password": "password123" }))
        .await;
    let dave_token = login["token"].as_str().unwrap().to_string();
    provider.set_user(
        "dave",
        json!({ "sub": "p-dave", "email": "dave.other@example.com", "email_verified": true }),
    );
    let (status, res) = oauth2(&env, Some(&dave_token), "dave", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["id"], dave["id"]);
    assert_eq!(res["record"]["email"], "dave@example.com");

    // linked accounts: the record itself and superusers see and remove them
    let dave_id = dave["id"].as_str().unwrap();
    let links_uri = format!("/api/collections/users/records/{dave_id}/external-auths");
    let links = env.ok(Some(&dave_token), "GET", &links_uri, None).await;
    assert_eq!(links.as_array().unwrap().len(), 1);
    assert_eq!(links[0]["provider"], "oidc");
    assert_eq!(links[0]["providerId"], "p-dave");
    assert_eq!(links[0]["recordId"], dave_id);
    let (status, _) = env.call(Some(&token), "GET", &links_uri, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = env.call(None, "GET", &links_uri, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = env
        .call(
            Some(&dave_token),
            "DELETE",
            &format!("{links_uri}/oidc"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = env
        .call(
            Some(&dave_token),
            "DELETE",
            &format!("{links_uri}/oidc"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let links = env
        .ok(Some(&env.admin.clone()), "GET", &links_uri, None)
        .await;
    assert_eq!(links, json!([]));

    // deleting a record removes its links
    let ann_id = ann["id"].as_str().unwrap();
    env.ok(
        Some(&env.admin.clone()),
        "DELETE",
        &format!("/api/collections/users/records/{ann_id}"),
        None,
    )
    .await;
    assert_eq!(
        env.count(&format!(
            r#"SELECT count(*) FROM slonbase."_externalAuths" WHERE "recordRef" = '{ann_id}'"#
        ))
        .await,
        0
    );

    // sign-up follows the create rule
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "createRule": null })),
    )
    .await;
    provider.set_user(
        "frank",
        json!({ "sub": "p-frank", "email": "frank@example.com", "email_verified": true }),
    );
    let (status, _) = oauth2(&env, None, "frank", json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // MFA applies to OAuth2 too
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "mfa": { "enabled": true } })),
    )
    .await;
    let (status, res) = oauth2(&env, None, "bob", json!({})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{res}");
    let mfa_id = res["mfaId"].as_str().unwrap();
    let (status, res) = env
        .login(
            json!({ "identity": "carol@example.com", "password": "password123", "mfaId": mfa_id }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "another record: {res}");

    // disabled
    let mut options = updated["oauth2"].clone();
    options["enabled"] = json!(false);
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "oauth2": options, "mfa": { "enabled": false } })),
    )
    .await;
    let (status, _) = oauth2(&env, None, "bob", json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    drop(client);
    env.finish().await;
}

/// Reads SSE events from `/api/realtime`.
struct Stream {
    body: Body,
    buffer: String,
}

impl Stream {
    async fn open(app: &Arc<App>) -> (Self, String) {
        let res = server::router(app.clone())
            .oneshot(Request::get("/api/realtime").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let mut stream = Self {
            body: res.into_body(),
            buffer: String::new(),
        };
        let (_, data) = stream.next(Duration::from_secs(5)).await.unwrap();
        (stream, data["clientId"].as_str().unwrap().to_string())
    }

    async fn next(&mut self, timeout: Duration) -> Option<(String, Value)> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..end + 2).collect();
                let (mut event, mut data) = (String::new(), String::new());
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        event = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data.push_str(v.trim());
                    }
                }
                if event.is_empty() {
                    continue;
                }
                return Some((event, serde_json::from_str(&data).unwrap_or(Value::Null)));
            }
            let frame = tokio::time::timeout_at(deadline, self.body.frame())
                .await
                .ok()??
                .ok()?;
            if let Ok(bytes) = frame.into_data() {
                self.buffer.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
    }
}

#[tokio::test]
async fn oauth2_redirect_reaches_the_realtime_client() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (mut stream, client_id) = Stream::open(&env.app).await;
    env.ok(
        None,
        "POST",
        "/api/realtime",
        Some(json!({ "clientId": client_id, "subscriptions": ["@oauth2"] })),
    )
    .await;

    let (status, _, body) = raw_request(
        &env.app,
        "GET",
        &format!("/api/oauth2-redirect?state={client_id}&code=the-code"),
        &[],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("close this window"));
    let (event, data) = stream.next(Duration::from_secs(5)).await.expect("@oauth2");
    assert_eq!(event, "@oauth2");
    assert_eq!(
        data,
        json!({ "state": client_id, "code": "the-code", "error": "" })
    );

    // form_post
    let (status, _, _) = raw_request(
        &env.app,
        "POST",
        "/api/oauth2-redirect",
        &[("content-type", "application/x-www-form-urlencoded")],
        format!("state={client_id}&error=access_denied").into_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, data) = stream.next(Duration::from_secs(5)).await.expect("@oauth2");
    assert_eq!(data["error"], "access_denied");

    // a missing state
    let (status, _, _) =
        raw_request(&env.app, "GET", "/api/oauth2-redirect?code=x", &[], vec![]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // clients that aren't subscribed get nothing
    env.ok(
        None,
        "POST",
        "/api/realtime",
        Some(json!({ "clientId": client_id, "subscriptions": [] })),
    )
    .await;
    raw_request(
        &env.app,
        "GET",
        &format!("/api/oauth2-redirect?state={client_id}&code=x"),
        &[],
        vec![],
    )
    .await;
    assert!(stream.next(Duration::from_millis(700)).await.is_none());

    drop(stream);
    env.finish().await;
}

/// Auth request hooks from Rust: the OAuth2 hook changes the provider's user and the
/// create data, and the confirm hooks run around their changes.
#[tokio::test]
async fn rust_auth_request_hooks() {
    let confirmed = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_record_auth_with_oauth2_request
        .add(&["users"], |mut e, next| async move {
            assert_eq!(e.str("providerName"), "oidc");
            e.data["oauth2User"]["name"] = json!("Renamed By Hook");
            e.data["createData"]["role"] = json!("from-hook");
            next.run(e).await
        });
    for (hook, name) in [
        (
            &mut ext.hooks.on_record_confirm_verification_request,
            "verification",
        ),
        (
            &mut ext.hooks.on_record_confirm_password_reset_request,
            "password reset",
        ),
    ] {
        let confirmed = confirmed.clone();
        hook.add(&[], move |e, next| {
            let confirmed = confirmed.clone();
            async move {
                let email = e.record.as_ref().unwrap().email().to_string();
                let e = next.run(e).await?;
                confirmed.lock().unwrap().push(format!("{name}: {email}"));
                Ok(e)
            }
        });
    }
    let Some(env) = Env::new_with(ext).await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    users_collection(
        &env,
        json!({ "oauth2": {
            "enabled": true,
            "providers": [{
                "name": "oidc", "clientId": "client-1", "clientSecret": "s3cret",
                "authURL": format!("{url}/authorize"),
                "tokenURL": format!("{url}/token"),
                "userInfoURL": format!("{url}/userinfo"),
            }],
            "mappedFields": { "name": "name" },
        } }),
    )
    .await;

    provider.set_user(
        "cy",
        json!({ "sub": "p-cy", "email": "cy@example.com", "email_verified": true, "name": "Cy" }),
    );
    let (status, res) = oauth2(&env, None, "cy", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["name"], "Renamed By Hook", "{res}");
    assert_eq!(res["record"]["role"], "from-hook", "{res}");
    assert_eq!(res["meta"]["name"], "Renamed By Hook", "{res}");
    assert_eq!(res["meta"]["isNew"], true, "{res}");

    env.signup("dee@example.com", "password-123").await;
    let skip = env.mail_count();
    env.ok(
        None,
        "POST",
        "/api/collections/users/request-verification",
        Some(json!({ "email": "dee@example.com" })),
    )
    .await;
    let mail = env.mail_after(skip, "dee@example.com").await;
    let token = link_token(&mail.html);
    env.ok(
        None,
        "POST",
        "/api/collections/users/confirm-verification",
        Some(json!({ "token": token })),
    )
    .await;
    let skip = env.mail_count();
    env.ok(
        None,
        "POST",
        "/api/collections/users/request-password-reset",
        Some(json!({ "email": "dee@example.com" })),
    )
    .await;
    let mail = env.mail_after(skip, "dee@example.com").await;
    let token = link_token(&mail.html);
    env.ok(
        None,
        "POST",
        "/api/collections/users/confirm-password-reset",
        Some(json!({ "token": token, "password": "password-456", "passwordConfirm": "password-456" })),
    )
    .await;
    let (status, _) = env
        .login(json!({ "identity": "dee@example.com", "password": "password-456" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        *confirmed.lock().unwrap(),
        [
            "verification: dee@example.com",
            "password reset: dee@example.com"
        ]
    );
    env.finish().await;
}

/// The token at the end of an email's confirm link.
fn link_token(html: &str) -> String {
    let start = html.find("/confirm-").expect("a confirm link");
    let link = &html[start..];
    let link = &link[..link.find('"').unwrap()];
    link.rsplit('/').next().unwrap().to_string()
}

#[tokio::test]
async fn oauth2_with_the_id_token() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    let options = |issuers: Value| {
        json!({
            "enabled": true,
            "providers": [{
                "name": "oidc", "clientId": "client-1", "clientSecret": "s3cret",
                "authURL": format!("{url}/authorize"), "tokenURL": format!("{url}/token"),
                "extra": { "issuers": issuers },
            }],
        })
    };
    // no user info URL: the user comes from the id_token
    users_collection(
        &env,
        json!({ "oauth2": options(json!(["https://id.test"])) }),
    )
    .await;
    provider.set_user(
        "ann",
        json!({ "sub": "ann-1", "email": "ann@id.test", "email_verified": true, "name": "Ann" }),
    );
    let (status, res) = oauth2(&env, None, "ann", json!({ "createData": {} })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["email"], "ann@id.test");
    assert_eq!(res["meta"]["id"], "ann-1");
    assert_eq!(res["meta"]["rawUser"]["iss"], "https://id.test");

    // a token from another issuer is refused
    let (status, res) = env
        .admin(
            "PATCH",
            "/api/collections/users",
            Some(json!({ "oauth2": options(json!("https://other.test")) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = oauth2(&env, None, "ann", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");

    // and the JWKS URL must be a URL
    let mut bad = options(json!([]));
    bad["providers"][0]["extra"]["jwksURL"] = json!("not a url");
    let (status, res) = env
        .admin(
            "PATCH",
            "/api/collections/users",
            Some(json!({ "oauth2": bad })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        res.pointer("/data/oauth2/providers/0/extra/jwksURL")
            .is_some(),
        "{res}"
    );
    env.finish().await;
}

#[tokio::test]
async fn providers_that_want_basic_client_auth() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    users_collection(
        &env,
        json!({ "oauth2": {
            "enabled": true,
            "providers": [{
                "name": "bitbucket", "clientId": "client-1", "clientSecret": "s3cret",
                "authURL": format!("{url}/authorize"), "tokenURL": format!("{url}/token"),
                "userInfoURL": format!("{url}/userinfo"),
            }],
        } }),
    )
    .await;
    provider.set_user(
        "bea",
        json!({ "uuid": "{bea-1}", "username": "bea", "display_name": "Bea",
                "account_status": "active" }),
    );
    let (status, res) = oauth2(&env, None, "bea", json!({ "provider": "bitbucket" })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["id"], "{bea-1}");
    assert_eq!(res["meta"]["username"], "bea");
    // the confirmed primary email
    assert_eq!(res["record"]["email"], "bea@bb.test");
    // the credentials went with HTTP Basic, not in the form
    let request = provider.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        request.get("basic").map(String::as_str),
        Some("client-1:s3cret")
    );
    assert!(!request.contains_key("client_secret"), "{request:?}");

    // an inactive account can't sign in
    provider.set_user(
        "gone",
        json!({ "uuid": "{gone-1}", "username": "gone", "account_status": "inactive" }),
    );
    let (status, res) = oauth2(&env, None, "gone", json!({ "provider": "bitbucket" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    env.finish().await;
}

#[tokio::test]
async fn graphql_providers() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    users_collection(
        &env,
        json!({ "oauth2": {
            "enabled": true,
            "providers": [{
                "name": "linear", "clientId": "client-1", "clientSecret": "s3cret",
                "authURL": format!("{url}/authorize"), "tokenURL": format!("{url}/token"),
                "userInfoURL": format!("{url}/userinfo"),
            }],
        } }),
    )
    .await;
    provider.set_user(
        "lin",
        json!({ "data": { "viewer": { "id": "lin-1", "displayName": "lin", "name": "Lin Ear",
                                      "email": "lin@linear.test", "active": true } } }),
    );
    let extra = json!({ "provider": "linear", "createData": { "email": "lin@example.com" } });
    let (status, res) = oauth2(&env, None, "lin", extra).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["id"], "lin-1");
    assert_eq!(res["meta"]["name"], "Lin Ear");
    // the address it reports isn't known to be verified
    assert_eq!(res["meta"]["email"], "");
    assert_eq!(res["record"]["email"], "lin@example.com");
    // Linear doesn't do PKCE: no verifier goes with the code
    let request = provider.requests.lock().unwrap().last().unwrap().clone();
    assert!(!request.contains_key("code_verifier"), "{request:?}");

    // a deactivated account can't sign in
    provider.set_user(
        "off",
        json!({ "data": { "viewer": { "id": "off-1", "email": "off@linear.test", "active": false } } }),
    );
    let (status, res) = oauth2(&env, None, "off", json!({ "provider": "linear" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    env.finish().await;
}

/// VK: the user from `users.get`, the address from the token answer, and no PKCE.
#[tokio::test]
async fn sign_in_with_vk() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    users_collection(
        &env,
        json!({ "oauth2": {
            "enabled": true,
            "providers": [{
                "name": "vk", "clientId": "client-1", "clientSecret": "s3cret",
                "authURL": format!("{url}/authorize"), "tokenURL": format!("{url}/token"),
                "userInfoURL": format!("{url}/userinfo"),
            }],
            "mappedFields": { "name": "name" },
        } }),
    )
    .await;
    provider.set_user(
        "vik",
        json!({ "response": [{ "id": 4242, "first_name": "Vik", "last_name": "Tor",
                               "screen_name": "viktor" }],
                "_token_email": "vik@vk.test" }),
    );
    let extra = json!({ "provider": "vk", "createData": { "email": "vik@example.com" } });
    let (status, res) = oauth2(&env, None, "vik", extra).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["id"], "4242");
    assert_eq!(res["meta"]["username"], "viktor");
    // the address it sends isn't known to be verified
    assert_eq!(res["meta"]["email"], "");
    assert_eq!(res["record"]["email"], "vik@example.com", "{res}");
    assert_eq!(res["record"]["name"], "Vik Tor");
    let request = provider.requests.lock().unwrap().last().unwrap().clone();
    assert!(!request.contains_key("code_verifier"), "{request:?}");
    env.finish().await;
}

#[tokio::test]
async fn sign_in_with_apple() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    // Apple's URLs, pointed at the mock
    users_collection(
        &env,
        json!({ "oauth2": {
            "enabled": true,
            "providers": [{
                "name": "apple", "clientId": "client-1", "clientSecret": "s3cret",
                "tokenURL": format!("{url}/token"),
                "extra": { "jwksURL": format!("{url}/jwks") },
            }],
            "mappedFields": { "name": "name" },
        } }),
    )
    .await;
    let methods = env
        .ok(None, "GET", "/api/collections/users/auth-methods", None)
        .await;
    let entry = &methods["oauth2"]["providers"][0];
    assert_eq!(entry["displayName"], "Apple");
    let auth_url = entry["authURL"].as_str().unwrap();
    assert!(auth_url.starts_with("https://appleid.apple.com/auth/authorize?"));
    assert!(auth_url.contains("response_mode=form_post"), "{auth_url}");
    assert!(auth_url.contains("scope=name+email"), "{auth_url}");

    // Apple POSTs the first redirect with the user's name, which the sign-in then uses
    let (mut stream, client_id) = Stream::open(&env.app).await;
    env.ok(
        None,
        "POST",
        "/api/realtime",
        Some(json!({ "clientId": client_id, "subscriptions": ["@oauth2"] })),
    )
    .await;
    let user = form_urlencoded::byte_serialize(
        json!({ "name": { "firstName": "Ann", "lastName": "Lee" }, "email": "ann@apple.test" })
            .to_string()
            .as_bytes(),
    )
    .collect::<String>();
    let (status, _, _) = raw_request(
        &env.app,
        "POST",
        "/api/oauth2-redirect",
        &[("content-type", "application/x-www-form-urlencoded")],
        format!("state={client_id}&code=code-ann&user={user}").into_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    stream.next(Duration::from_secs(5)).await.expect("@oauth2");

    provider.set_user(
        "ann",
        json!({ "sub": "apple-ann", "email": "ann@apple.test", "email_verified": "true",
                "iss": "https://appleid.apple.com" }),
    );
    let (status, res) = oauth2(&env, None, "ann", json!({ "provider": "apple" })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["email"], "ann@apple.test");
    assert_eq!(res["record"]["name"], "Ann Lee");
    assert_eq!(res["meta"]["id"], "apple-ann");

    // the name is used once; a token from another issuer is refused
    provider.set_user(
        "bob",
        json!({ "sub": "apple-bob", "email": "bob@apple.test", "email_verified": true,
                "iss": "https://id.test" }),
    );
    let (status, res) = oauth2(&env, None, "bob", json!({ "provider": "apple" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    drop(stream);
    env.finish().await;
}

#[tokio::test]
async fn apple_client_secret() {
    let Some(env) = Env::new().await else {
        return;
    };
    let uri = "/api/settings/apple/generate-client-secret";
    let (status, _) = env.call(None, "POST", uri, Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, res) = env
        .admin(
            "POST",
            uri,
            Some(json!({ "teamId": "short", "privateKey": "nope", "duration": 99999999 })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for (key, code) in [
        ("clientId", "validation_required"),
        ("teamId", "validation_length_invalid"),
        ("keyId", "validation_required"),
        ("privateKey", "validation_match_invalid"),
        ("duration", "validation_max_less_equal_than_required"),
    ] {
        assert_eq!(res["data"][key]["code"], code, "{key}: {res}");
    }

    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &rng,
    )
    .unwrap();
    let pem = {
        use base64::Engine;
        let body = base64::engine::general_purpose::STANDARD.encode(pkcs8.as_ref());
        let lines: Vec<&str> = body
            .as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            lines.join("\n")
        )
    };
    let body = json!({
        "clientId": "com.example.app", "teamId": "TEAM123456", "keyId": "KEY1234567",
        "privateKey": pem, "duration": 3600,
    });
    let (status, res) = env.admin("POST", uri, Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let secret = res["secret"].as_str().unwrap();
    let parts: Vec<&str> = secret.split('.').collect();
    let decode = |p: &str| -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(p)
            .unwrap()
    };
    let header: Value = serde_json::from_slice(&decode(parts[0])).unwrap();
    let claims: Value = serde_json::from_slice(&decode(parts[1])).unwrap();
    assert_eq!(
        header,
        json!({ "alg": "ES256", "kid": "KEY1234567", "typ": "JWT" })
    );
    assert_eq!(claims["iss"], "TEAM123456");
    assert_eq!(claims["sub"], "com.example.app");
    assert_eq!(claims["aud"], json!(["https://appleid.apple.com"]));
    assert_eq!(
        claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
        3600
    );
    // signed with the key
    let key = ring::signature::EcdsaKeyPair::from_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        pkcs8.as_ref(),
        &rng,
    )
    .unwrap();
    use ring::signature::KeyPair;
    ring::signature::UnparsedPublicKey::new(
        &ring::signature::ECDSA_P256_SHA256_FIXED,
        key.public_key().as_ref(),
    )
    .verify(
        format!("{}.{}", parts[0], parts[1]).as_bytes(),
        &decode(parts[2]),
    )
    .expect("a valid signature");

    // a key that isn't one
    let mut bad = body;
    bad["privateKey"] = json!("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----");
    let (status, res) = env.admin("POST", uri, Some(bad)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        res["message"]
            .as_str()
            .unwrap()
            .starts_with("Failed to generate client secret.")
    );
    env.finish().await;
}

/// The request endpoints send each account at most one email of a kind a minute, so they
/// can't flood someone's inbox; the requests get their usual answer.
#[tokio::test]
async fn auth_emails_are_throttled_per_account() {
    let Some(env) = Env::new().await else {
        return;
    };
    users_collection(&env, json!({})).await;
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "otp": { "enabled": true, "length": 6, "duration": 300 } })),
    )
    .await;
    env.signup("flood@example.com", "password123").await;
    let to = "flood@example.com";
    let sent_to = |env: &Env| {
        env.mailer
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.to == to)
            .count()
    };
    let before = sent_to(&env);

    for _ in 0..5 {
        let (status, _) = env
            .call(
                None,
                "POST",
                "/api/collections/users/request-password-reset",
                Some(json!({ "email": to })),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let mut ids = Vec::new();
    for _ in 0..5 {
        let res = env
            .ok(
                None,
                "POST",
                "/api/collections/users/request-otp",
                Some(json!({ "email": to })),
            )
            .await;
        ids.push(res["otpId"].as_str().unwrap().to_string());
    }
    // the count is in the database, shared by the instances: another one (with its own
    // memory) doesn't send again either
    env.app.core().unwrap().mail_throttle.reset();
    let (status, _) = env
        .call(
            None,
            "POST",
            "/api/collections/users/request-password-reset",
            Some(json!({ "email": to })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // one reset email and one OTP email (mails are sent in the background: wait for them, then
    // a little longer for one that should not come)
    for _ in 0..200 {
        if sent_to(&env) >= before + 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sent_to(&env), before + 2);
    // the later OTP requests answer with the code already sent, which still works
    assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
    let mail = env.mail_after(0, to).await;
    let (status, res) = env
        .call(
            None,
            "POST",
            "/api/collections/users/auth-with-otp",
            Some(json!({ "otpId": ids[0], "password": otp_from_mail(&mail.html) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    env.finish().await;
}

/// Asked twice within the interval, a known email gets its first id back: an unknown one must
/// too, or the two requests tell them apart.
#[tokio::test]
async fn asking_for_a_code_twice_does_not_tell_known_emails_from_unknown() {
    let Some(env) = Env::new().await else {
        return;
    };
    users_collection(&env, json!({})).await;
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "otp": { "enabled": true, "length": 6, "duration": 300 } })),
    )
    .await;
    env.signup("a@example.com", "password123").await;
    let mut same = Vec::new();
    for email in ["a@example.com", "nobody@example.com"] {
        let mut ids = Vec::new();
        for _ in 0..2 {
            let res = env
                .ok(
                    None,
                    "POST",
                    "/api/collections/users/request-otp",
                    Some(json!({ "email": email })),
                )
                .await;
            ids.push(res["otpId"].as_str().unwrap().to_string());
        }
        same.push(ids[0] == ids[1]);
    }
    assert_eq!(same, [true, true], "known and unknown answer alike");
    env.tdb.drop_db().await;
}

/// A record that already has the most codes active is asked the same as an unknown email: a new id
/// for each interval, none of them one of its codes, and nothing sent.
#[tokio::test]
async fn a_record_with_the_most_codes_active_answers_like_an_unknown_email() {
    let Some(env) = Env::new().await else {
        return;
    };
    let users = users_collection(&env, json!({})).await;
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "otp": { "enabled": true, "length": 6, "duration": 300 } })),
    )
    .await;
    let user = env.signup("a@example.com", "password123").await;
    let client = env.tdb.pool().get().await.unwrap();
    let mut existing = Vec::new();
    for i in 0..9 {
        let id = format!("existingotp{i:04}");
        client
            .execute(
                "INSERT INTO _slonbase.otps (id, collection_id, record_id, password_hash, sent_to)
                 VALUES ($1, $2, $3, 'x', 'a@example.com')",
                &[
                    &id,
                    &users["id"].as_str().unwrap(),
                    &user["id"].as_str().unwrap(),
                ],
            )
            .await
            .unwrap();
        existing.push(id);
    }
    let skip = env.mail_count();
    let mut ids = Vec::new();
    for _ in 0..3 {
        // (each request is in a new interval)
        client
            .execute("DELETE FROM _slonbase.mail_sent", &[])
            .await
            .unwrap();
        let res = env
            .ok(
                None,
                "POST",
                "/api/collections/users/request-otp",
                Some(json!({ "email": "a@example.com" })),
            )
            .await;
        ids.push(res["otpId"].as_str().unwrap().to_string());
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 3, "a new id for each interval");
    assert!(ids.iter().all(|id| !existing.contains(id)), "{ids:?}");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(env.mail_count(), skip, "nothing is sent");
    env.tdb.drop_db().await;
}

/// An optional email can be set to nothing only with the right to manage the record: a null
/// is an email change like any other, and rotates the token key when it is allowed.
#[tokio::test]
async fn a_null_email_is_an_email_change() {
    let Some(env) = Env::new().await else {
        return;
    };
    let users = users_collection(&env, json!({})).await;
    let mut fields = users["fields"].as_array().unwrap().clone();
    for f in fields.iter_mut().filter(|f| f["name"] == "email") {
        f["required"] = json!(false);
    }
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "fields": fields, "updateRule": "id = @request.auth.id" })),
    )
    .await;
    let user = env.signup("a@example.com", "password123").await;
    let id = user["id"].as_str().unwrap().to_string();
    let signed = env
        .ok(
            None,
            "POST",
            "/api/collections/users/auth-with-password",
            Some(json!({ "identity": "a@example.com", "password": "password123" })),
        )
        .await;
    let token = signed["token"].as_str().unwrap().to_string();
    let (status, res) = env
        .call(
            Some(&token),
            "PATCH",
            &format!("/api/collections/users/records/{id}"),
            Some(json!({ "email": null })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let record = env
        .ok(
            Some(&env.admin.clone()),
            "GET",
            &format!("/api/collections/users/records/{id}"),
            None,
        )
        .await;
    assert_eq!(record["email"], "a@example.com");
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn oauth2_create_data_cannot_set_hidden_fields() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    users_collection(
        &env,
        json!({
            "fields": [
                { "name": "nickname", "type": "text", "hidden": true },
                { "name": "plan", "type": "text", "hidden": true }
            ],
            "oauth2": {
                "enabled": true,
                "providers": [{
                    "name": "oidc", "clientId": "client-1", "clientSecret": "s3cret",
                    "authURL": format!("{url}/authorize"),
                    "tokenURL": format!("{url}/token"),
                    "userInfoURL": format!("{url}/userinfo"),
                }],
                "mappedFields": { "name": "nickname" },
            },
        }),
    )
    .await;
    provider.set_user(
        "cy",
        json!({ "sub": "p-cy", "email": "cy@example.com", "email_verified": true, "name": "Cy" }),
    );
    let forged = json!({ "createData": { "plan": "pro", "nickname": "Forged" } });
    let (status, res) = oauth2(&env, None, "cy", forged).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let id = res["record"]["id"].as_str().unwrap();
    let uri = format!("/api/collections/users/records/{id}");
    let stored = env.ok(Some(&env.admin.clone()), "GET", &uri, None).await;
    assert_eq!(stored["plan"], "");
    // what the provider maps to a hidden field is the server's to set
    assert_eq!(stored["nickname"], "Cy");
    env.finish().await;
}

#[tokio::test]
async fn oauth2_and_otp_sign_ins_are_their_own_contexts() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    users_collection(
        &env,
        json!({
            "createRule": "@request.context = \"oauth2\"",
            "authRule": "@request.context = \"oauth2\"",
            "otp": { "enabled": true, "length": 6, "duration": 300 },
            "oauth2": {
                "enabled": true,
                "providers": [{
                    "name": "oidc", "clientId": "client-1", "clientSecret": "s3cret",
                    "authURL": format!("{url}/authorize"),
                    "tokenURL": format!("{url}/token"),
                    "userInfoURL": format!("{url}/userinfo"),
                }],
            },
        }),
    )
    .await;
    provider.set_user(
        "cy",
        json!({ "sub": "p-cy", "email": "cy@example.com", "email_verified": true }),
    );
    // the create rule and the auth rule both see the OAuth2 sign-in
    let (status, res) = oauth2(&env, None, "cy", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // an OTP sign-in of the same account is another context
    let (otp_id, code) = request_otp(&env, "cy@example.com").await;
    let (status, res) = env
        .call(
            None,
            "POST",
            "/api/collections/users/auth-with-otp",
            Some(json!({ "otpId": otp_id, "password": code })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    let users = env.admin.clone();
    env.ok(
        Some(&users),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "authRule": "@request.context = \"otp\"" })),
    )
    .await;
    let (otp_id, code) = request_otp(&env, "cy@example.com").await;
    env.ok(
        None,
        "POST",
        "/api/collections/users/auth-with-otp",
        Some(json!({ "otpId": otp_id, "password": code })),
    )
    .await;
    env.finish().await;
}

/// A `users` collection with every way of proving an email, and the mock provider.
async fn recoverable_users(env: &Env) -> Provider {
    let (provider, url) = Provider::start().await;
    users_collection(
        env,
        json!({
            "otp": { "enabled": true, "length": 6, "duration": 300 },
            "oauth2": {
                "enabled": true,
                "providers": [{
                    "name": "oidc", "clientId": "client-1", "clientSecret": "s3cret",
                    "authURL": format!("{url}/authorize"),
                    "tokenURL": format!("{url}/token"),
                    "userInfoURL": format!("{url}/userinfo"),
                }],
            },
        }),
    )
    .await;
    provider
}

/// Asks for a `kind` email to `to` and returns the token of its link.
async fn mailed_token(env: &Env, auth: Option<&str>, kind: &str, body: Value, to: &str) -> String {
    let skip = env.mail_count();
    let uri = format!("/api/collections/users/request-{kind}");
    env.ok(auth, "POST", &uri, Some(body)).await;
    link_token(&env.mail_after(skip, to).await.html)
}

async fn confirm(env: &Env, kind: &str, body: Value) {
    let uri = format!("/api/collections/users/confirm-{kind}");
    env.ok(None, "POST", &uri, Some(body)).await;
}

async fn links_of(env: &Env, record_id: &str, provider_id: &str) -> i64 {
    env.count(&format!(
        r#"SELECT count(*) FROM slonbase."_externalAuths"
           WHERE "recordRef" = '{record_id}' AND "providerId" = '{provider_id}'"#
    ))
    .await
}

/// Someone signs up with another's email and links their own provider account to it. However
/// the record then gets verified, that account must not stay a way in.
#[tokio::test]
async fn links_made_on_an_unverified_account_end_with_its_verification() {
    let Some(env) = Env::new().await else {
        return;
    };
    let provider = recoverable_users(&env).await;
    let password = "password-123";

    for way in [
        "password reset",
        "verification",
        "otp",
        "oauth2",
        "email change",
        "superuser",
    ] {
        let tag = way.replace(' ', "-");
        let email = format!("{tag}@example.com");
        let id = env.signup(&email, password).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, res) = env
            .login(json!({ "identity": email, "password": password }))
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let attacker = res["token"].as_str().unwrap().to_string();
        let mallory = format!("mallory-{tag}");
        provider.set_user(
            &mallory,
            json!({ "sub": mallory, "email": format!("{mallory}@example.com"),
                    "email_verified": true }),
        );
        let (status, res) = oauth2(&env, Some(&attacker), &mallory, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["record"]["id"], id.as_str(), "{res}");
        assert_eq!(links_of(&env, &id, &mallory).await, 1, "{way}");

        // the owner of the address comes along (or someone vouches for the account)
        let mut owner_token = None;
        match way {
            "password reset" => {
                let body = json!({ "email": email });
                let token = mailed_token(&env, None, "password-reset", body, &email).await;
                let body = json!({
                    "token": token, "password": "password-456",
                    "passwordConfirm": "password-456"
                });
                confirm(&env, "password-reset", body).await;
            }
            "verification" => {
                let body = json!({ "email": email });
                let token = mailed_token(&env, None, "verification", body, &email).await;
                confirm(&env, "verification", json!({ "token": token })).await;
            }
            "otp" => {
                let (otp_id, code) = request_otp(&env, &email).await;
                let body = json!({ "otpId": otp_id, "password": code });
                let uri = "/api/collections/users/auth-with-otp";
                let res = env.ok(None, "POST", uri, Some(body)).await;
                owner_token = res["token"].as_str().map(String::from);
            }
            "oauth2" => {
                let owner = format!("owner-{tag}");
                provider.set_user(
                    &owner,
                    json!({ "sub": owner, "email": email, "email_verified": true }),
                );
                let (status, res) = oauth2(&env, None, &owner, json!({})).await;
                assert_eq!(status, StatusCode::OK, "{res}");
                assert_eq!(res["record"]["id"], id.as_str(), "{res}");
                assert_eq!(links_of(&env, &id, &owner).await, 1, "{way}");
                owner_token = res["token"].as_str().map(String::from);
            }
            "email change" => {
                let new = format!("new-{email}");
                let body = json!({ "newEmail": new });
                let token = mailed_token(&env, Some(&attacker), "email-change", body, &new).await;
                let body = json!({ "token": token, "password": password });
                confirm(&env, "email-change", body).await;
            }
            _ => {
                let uri = format!("/api/collections/users/records/{id}");
                let (status, res) = env
                    .admin("PATCH", &uri, Some(json!({ "verified": true })))
                    .await;
                assert_eq!(status, StatusCode::OK, "{res}");
            }
        }
        assert_eq!(links_of(&env, &id, &mallory).await, 0, "{way}");

        let uri = format!("/api/collections/users/records/{id}");
        let (status, _) = env.call(Some(&attacker), "GET", &uri, None).await;
        assert_ne!(status, StatusCode::OK, "{way}: the old session lives on");
        // the provider account now stands for itself
        let (status, res) = oauth2(&env, None, &mallory, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{way}: {res}");
        assert_ne!(res["record"]["id"], id.as_str(), "{way}: {res}");
        // and the sign-in that proved the address gave a session that works
        if let Some(token) = owner_token {
            env.ok(Some(&token), "GET", &uri, None).await;
        }
    }
    env.finish().await;
}

#[tokio::test]
async fn a_verified_account_keeps_its_links() {
    let Some(env) = Env::new().await else {
        return;
    };
    let provider = recoverable_users(&env).await;
    let email = "eve@example.com";
    let id = env.signup(email, "password-123").await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let token = mailed_token(&env, None, "verification", json!({ "email": email }), email).await;
    confirm(&env, "verification", json!({ "token": token })).await;
    let (_, res) = env
        .login(json!({ "identity": email, "password": "password-123" }))
        .await;
    let session = res["token"].as_str().unwrap().to_string();
    provider.set_user(
        "eve",
        json!({ "sub": "p-eve", "email": "other@example.com", "email_verified": true }),
    );
    let (status, res) = oauth2(&env, Some(&session), "eve", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // a superuser's save of a record that is verified already
    let uri = format!("/api/collections/users/records/{id}");
    let (status, res) = env
        .admin("PATCH", &uri, Some(json!({ "verified": true })))
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    env.ok(Some(&session), "GET", &uri, None).await;

    let token = mailed_token(
        &env,
        None,
        "password-reset",
        json!({ "email": email }),
        email,
    )
    .await;
    let body = json!({
        "token": token, "password": "password-456", "passwordConfirm": "password-456"
    });
    confirm(&env, "password-reset", body).await;
    assert_eq!(links_of(&env, &id, "p-eve").await, 1);
    env.finish().await;
}

/// Signs up `email` with a password somebody else chose, then signs in with a one-time
/// password, as the owner of the address would. Returns the status of a sign-in with the old
/// password afterwards.
async fn password_after_otp(env: &Env, email: &str) -> StatusCode {
    env.signup(email, "chosen-by-another").await;
    let (otp_id, code) = request_otp(env, email).await;
    let body = json!({ "otpId": otp_id, "password": code });
    let uri = "/api/collections/users/auth-with-otp";
    env.call(None, "POST", uri, Some(body)).await;
    env.login(json!({ "identity": email, "password": "chosen-by-another" }))
        .await
        .0
}

/// Someone signs up with another's email and a password of their own. A one-time password
/// sign-in proves who owns the address, so that password must not stay a way in.
#[tokio::test]
async fn a_password_set_before_verification_does_not_survive_an_otp_sign_in() {
    let Some(env) = Env::new().await else {
        return;
    };
    recoverable_users(&env).await;
    let email = "victim@example.com";
    env.signup(email, "chosen-by-another").await;
    let (_, res) = env
        .login(json!({ "identity": email, "password": "chosen-by-another" }))
        .await;
    let attacker = res["token"].as_str().unwrap().to_string();
    let id = res["record"]["id"].as_str().unwrap().to_string();

    let (otp_id, code) = request_otp(&env, email).await;
    let body = json!({ "otpId": otp_id, "password": code });
    let res = env
        .ok(
            None,
            "POST",
            "/api/collections/users/auth-with-otp",
            Some(body),
        )
        .await;
    let owner = res["token"].as_str().unwrap().to_string();

    let (status, res) = env
        .login(json!({ "identity": email, "password": "chosen-by-another" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let uri = format!("/api/collections/users/records/{id}");
    let (status, _) = env.call(Some(&attacker), "GET", &uri, None).await;
    assert_ne!(status, StatusCode::OK, "the old session lives on");
    env.ok(Some(&owner), "GET", &uri, None).await;

    env.finish().await;
}

#[tokio::test]
async fn a_verified_account_and_an_mfa_one_keep_their_password_after_an_otp_sign_in() {
    let Some(env) = Env::new().await else {
        return;
    };
    recoverable_users(&env).await;
    let email = "owner@example.com";
    env.signup(email, "chosen-by-another").await;
    let token = mailed_token(&env, None, "verification", json!({ "email": email }), email).await;
    confirm(&env, "verification", json!({ "token": token })).await;
    let (otp_id, code) = request_otp(&env, email).await;
    let body = json!({ "otpId": otp_id, "password": code });
    env.ok(
        None,
        "POST",
        "/api/collections/users/auth-with-otp",
        Some(body),
    )
    .await;
    let (status, res) = env
        .login(json!({ "identity": email, "password": "chosen-by-another" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // with MFA, the password alone signs nobody in (as PocketBase)
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "mfa": { "enabled": true, "duration": 600 } })),
    )
    .await;
    assert_eq!(
        password_after_otp(&env, "mfa@example.com").await,
        StatusCode::UNAUTHORIZED
    );
    env.finish().await;
}

#[tokio::test]
async fn verifying_replaces_a_password_that_is_switched_off() {
    let Some(env) = Env::new().await else {
        return;
    };
    recoverable_users(&env).await;
    let admin = env.admin.clone();
    let set_password_auth = async |enabled: bool| {
        let body = json!({ "passwordAuth": { "enabled": enabled, "identityFields": ["email"] } });
        env.ok(Some(&admin), "PATCH", "/api/collections/users", Some(body))
            .await;
    };
    set_password_auth(false).await;
    let email = "victim@example.com";
    env.signup(email, "chosen-by-another").await;
    let token = mailed_token(&env, None, "verification", json!({ "email": email }), email).await;
    confirm(&env, "verification", json!({ "token": token })).await;

    set_password_auth(true).await;
    let (status, res) = env
        .login(json!({ "identity": email, "password": "chosen-by-another" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    env.finish().await;
}

#[tokio::test]
async fn a_superuser_keeps_their_password_after_an_otp_sign_in() {
    let Some(env) = Env::new().await else {
        return;
    };
    let admin = env.admin.clone();
    env.ok(
        Some(&admin),
        "PATCH",
        "/api/collections/_superusers",
        Some(json!({ "otp": { "enabled": true, "length": 6, "duration": 300 } })),
    )
    .await;
    let email = "second@example.com";
    env.ok(
        Some(&admin),
        "POST",
        "/api/collections/_superusers/records",
        Some(json!({
            "email": email, "password": "password-123", "passwordConfirm": "password-123"
        })),
    )
    .await;
    let skip = env.mail_count();
    let res = env
        .ok(
            None,
            "POST",
            "/api/collections/_superusers/request-otp",
            Some(json!({ "email": email })),
        )
        .await;
    let code = otp_from_mail(&env.mail_after(skip, email).await.html);
    let body = json!({ "otpId": res["otpId"], "password": code });
    let uri = "/api/collections/_superusers/auth-with-otp";
    env.ok(None, "POST", uri, Some(body)).await;
    env.ok(
        None,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        Some(json!({ "identity": email, "password": "password-123" })),
    )
    .await;
    env.finish().await;
}

/// Starts an OAuth2 sign-in with `token` but holds its body back until the sender fires, as a
/// slow client can: the session is checked when the request arrives.
fn held_oauth2(
    env: &Env,
    token: &str,
    user: &str,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<StatusCode>,
) {
    let body = json!({
        "provider": "oidc", "code": format!("code-{user}"),
        "codeVerifier": "verifier", "redirectURL": "http://localhost/callback"
    })
    .to_string();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let stream = futures_util::stream::once(async move {
        released.await.ok();
        Ok::<_, std::io::Error>(bytes::Bytes::from(body))
    });
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/collections/users/auth-with-oauth2")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from_stream(stream))
        .unwrap();
    let peer: std::net::SocketAddr = "127.0.0.1:5000".parse().unwrap();
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(peer));
    let router = server::router(env.app.clone());
    let answer = tokio::spawn(async move { router.oneshot(request).await.unwrap().status() });
    (release, answer)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sign_in_opened_before_recovery_links_nothing_afterwards() {
    let Some(env) = Env::new().await else {
        return;
    };
    let provider = recoverable_users(&env).await;
    let email = "victim@example.com";
    env.signup(email, "chosen-by-another").await;
    let (_, res) = env
        .login(json!({ "identity": email, "password": "chosen-by-another" }))
        .await;
    let session = res["token"].as_str().unwrap().to_string();
    let id = res["record"]["id"].as_str().unwrap().to_string();
    provider.set_user(
        "eve",
        json!({ "sub": "p-eve", "email": "eve@example.com", "email_verified": true }),
    );
    let (release, answer) = held_oauth2(&env, &session, "eve");
    tokio::time::sleep(Duration::from_millis(500)).await;

    let token = mailed_token(
        &env,
        None,
        "password-reset",
        json!({ "email": email }),
        email,
    )
    .await;
    let body =
        json!({ "token": token, "password": "owner-pass-1", "passwordConfirm": "owner-pass-1" });
    confirm(&env, "password-reset", body).await;
    release.send(()).unwrap();
    assert_eq!(answer.await.unwrap(), StatusCode::UNAUTHORIZED);
    assert_eq!(links_of(&env, &id, "p-eve").await, 0);
    env.finish().await;
}

/// With MFA the password stays, but no session from before the address was proven does, even
/// when the provider link that made it is already gone.
#[tokio::test]
async fn a_one_time_password_sign_in_that_verifies_ends_older_sessions() {
    let Some(env) = Env::new().await else {
        return;
    };
    recoverable_users(&env).await;
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "mfa": { "enabled": true, "duration": 600 } })),
    )
    .await;
    let email = "victim@example.com";
    env.signup(email, "chosen-by-another").await;
    let (otp_id, code) = request_otp(&env, "victim@example.com").await;
    // whoever signed up got a session before MFA applied to them
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "mfa": { "enabled": false, "duration": 600 } })),
    )
    .await;
    let (_, res) = env
        .login(json!({ "identity": email, "password": "chosen-by-another" }))
        .await;
    let session = res["token"].as_str().unwrap().to_string();
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "mfa": { "enabled": true, "duration": 600 } })),
    )
    .await;

    let body = json!({ "otpId": otp_id, "password": code });
    env.call(
        None,
        "POST",
        "/api/collections/users/auth-with-otp",
        Some(body),
    )
    .await;
    let uri = "/api/collections/users/auth-refresh";
    let (status, res) = env.call(Some(&session), "POST", uri, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{res}");
    env.finish().await;
}

#[tokio::test]
async fn a_password_mfa_does_not_cover_is_replaced_by_an_otp_sign_in() {
    let Some(env) = Env::new().await else {
        return;
    };
    recoverable_users(&env).await;
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "mfa": { "enabled": true, "duration": 600, "rule": "role = 'admin'" } })),
    )
    .await;
    assert_eq!(
        password_after_otp(&env, "plain@example.com").await,
        StatusCode::BAD_REQUEST
    );
    env.finish().await;
}

/// Someone who has just signed in with the password as the first factor knows it: under an MFA
/// rule too, their one-time password as the second factor leaves it as it is.
#[tokio::test]
async fn a_password_used_as_the_first_factor_survives_the_otp_second_factor() {
    let Some(env) = Env::new().await else {
        return;
    };
    recoverable_users(&env).await;
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "mfa": { "enabled": true, "duration": 600, "rule": "email != ''" } })),
    )
    .await;
    let email = "owner@example.com";
    env.signup(email, "chosen-by-me").await;
    let password = json!({ "identity": email, "password": "chosen-by-me" });
    let (status, res) = env.login(password.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{res}");
    let (otp_id, code) = request_otp(&env, email).await;
    let body = json!({ "otpId": otp_id, "password": code, "mfaId": res["mfaId"] });
    env.ok(
        None,
        "POST",
        "/api/collections/users/auth-with-otp",
        Some(body),
    )
    .await;
    let (status, res) = env.login(password).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{res}");
    assert!(res["mfaId"].is_string(), "{res}");
    env.finish().await;
}

/// The mapped fields of the settings are matched to the collection's in any case.
#[tokio::test]
async fn oauth2_fills_a_mapped_field_configured_in_another_case() {
    let Some(env) = Env::new().await else {
        return;
    };
    let provider = recoverable_users(&env).await;
    let uri = "/api/collections/users";
    let users = env.ok(Some(&env.admin.clone()), "GET", uri, None).await;
    let mut config = users["oauth2"].clone();
    config["mappedFields"] = json!({ "name": "Name" });
    for p in config["providers"].as_array_mut().unwrap() {
        p["clientSecret"] = json!("s3cret");
    }
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        uri,
        Some(json!({ "oauth2": config })),
    )
    .await;
    provider.set_user(
        "bob",
        json!({ "sub": "p-bob", "name": "Bob", "email": "bob@example.com", "email_verified": true }),
    );
    let (status, res) = oauth2(&env, None, "bob", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["name"], "Bob", "{res}");
    env.finish().await;
}

/// The origin the last change of a record (an update, or its creation) was marked with.
async fn origin_of_last_change(env: &Env, id: &str) -> Option<String> {
    let client = env.tdb.pool().get().await.unwrap();
    let row = client
        .query_one(
            "SELECT origin FROM _slonbase.events WHERE record->>'id' = $1 ORDER BY id DESC LIMIT 1",
            &[&id],
        )
        .await
        .unwrap();
    row.get(0)
}

/// Runs `request` as part of the chain of an automation.
async fn within<T>(chain: &str, request: impl std::future::Future<Output = T>) -> T {
    slonbase::origin::scope(chain.to_string(), request).await
}

/// A store with accounts that can sign in, recover a password and change an email, and the
/// provider that signs them in.
async fn marked_users() -> Option<(Env, Provider)> {
    let env = Env::new().await?;
    let provider = recoverable_users(&env).await;
    Some((env, provider))
}

async fn signed_up(env: &Env, email: &str) -> String {
    env.signup(email, "password-123").await["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn assert_marked(env: &Env, id: &str, chain: &str) {
    assert_eq!(origin_of_last_change(env, id).await.as_deref(), Some(chain));
}

#[tokio::test]
async fn a_verification_marks_the_chain_it_runs_in() {
    let Some((env, _)) = marked_users().await else {
        return;
    };
    let id = signed_up(&env, "verify@example.com").await;
    let email = json!({ "email": "verify@example.com" });
    let token = mailed_token(&env, None, "verification", email, "verify@example.com").await;
    let confirmed = confirm(&env, "verification", json!({ "token": token }));
    within("user:verification", confirmed).await;
    assert_marked(&env, &id, "user:verification").await;
    env.finish().await;
}

#[tokio::test]
async fn a_password_reset_marks_the_chain_it_runs_in() {
    let Some((env, _)) = marked_users().await else {
        return;
    };
    let id = signed_up(&env, "reset@example.com").await;
    let email = json!({ "email": "reset@example.com" });
    let token = mailed_token(&env, None, "password-reset", email, "reset@example.com").await;
    let body =
        json!({ "token": token, "password": "another-123", "passwordConfirm": "another-123" });
    within("user:reset", confirm(&env, "password-reset", body)).await;
    assert_marked(&env, &id, "user:reset").await;
    env.finish().await;
}

#[tokio::test]
async fn an_email_change_marks_the_chain_it_runs_in() {
    let Some((env, _)) = marked_users().await else {
        return;
    };
    let id = signed_up(&env, "change@example.com").await;
    let login = json!({ "identity": "change@example.com", "password": "password-123" });
    let (_, res) = env.login(login).await;
    let session = res["token"].as_str().unwrap().to_string();
    let new_email = json!({ "newEmail": "changed@example.com" });
    let token = mailed_token(
        &env,
        Some(&session),
        "email-change",
        new_email,
        "changed@example.com",
    )
    .await;
    let body = json!({ "token": token, "password": "password-123" });
    within("user:email", confirm(&env, "email-change", body)).await;
    assert_marked(&env, &id, "user:email").await;
    env.finish().await;
}

#[tokio::test]
async fn a_one_time_password_sign_in_marks_the_chain_it_runs_in() {
    let Some((env, _)) = marked_users().await else {
        return;
    };
    let id = signed_up(&env, "otp@example.com").await;
    let (otp_id, code) = request_otp(&env, "otp@example.com").await;
    let body = json!({ "otpId": otp_id, "password": code });
    let uri = "/api/collections/users/auth-with-otp";
    let (status, res) = within("user:otp", env.call(None, "POST", uri, Some(body))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_marked(&env, &id, "user:otp").await;
    env.finish().await;
}

#[tokio::test]
async fn a_provider_sign_in_marks_the_chain_it_runs_in() {
    let Some((env, provider)) = marked_users().await else {
        return;
    };
    // (it verifies a record that was made unverified...)
    let id = signed_up(&env, "oauth@example.com").await;
    provider.set_user(
        "oauth",
        json!({ "sub": "p-oauth", "email": "oauth@example.com", "email_verified": true }),
    );
    let (status, res) = within("user:oauth", oauth2(&env, None, "oauth", json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["id"], id.as_str(), "{res}");
    assert_marked(&env, &id, "user:oauth").await;

    // ...and one that makes the record, whose verification follows its creation
    provider.set_user(
        "fresh",
        json!({ "sub": "p-fresh", "email": "fresh@example.com", "email_verified": true }),
    );
    let (status, res) = within("user:fresh", oauth2(&env, None, "fresh", json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let id = res["record"]["id"].as_str().unwrap().to_string();
    assert_marked(&env, &id, "user:fresh").await;
    env.finish().await;
}

/// Outside a chain these flows leave their changes unmarked, as they were.
#[tokio::test]
async fn account_flows_outside_a_chain_leave_no_mark() {
    let Some(env) = Env::new().await else {
        return;
    };
    recoverable_users(&env).await;
    let id = env.signup("plain@example.com", "password-123").await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let token = mailed_token(
        &env,
        None,
        "verification",
        json!({ "email": "plain@example.com" }),
        "plain@example.com",
    )
    .await;
    confirm(&env, "verification", json!({ "token": token })).await;
    assert_eq!(origin_of_last_change(&env, &id).await, None);
    env.finish().await;
}

/// The history of the collection keeps who asked for what a provider sign-in changed.
#[tokio::test]
async fn a_provider_sign_in_keeps_who_asked_in_the_history() {
    let Some((env, provider)) = marked_users().await else {
        return;
    };
    let admin = env.admin.clone();
    env.ok(
        Some(&admin),
        "PATCH",
        "/api/collections/users",
        Some(json!({ "history": {} })),
    )
    .await;
    let id = signed_up(&env, "actor@example.com").await;
    let login = json!({ "identity": "actor@example.com", "password": "password-123" });
    let (_, res) = env.login(login).await;
    let session = res["token"].as_str().unwrap().to_string();
    provider.set_user(
        "actor",
        json!({ "sub": "p-actor", "email": "actor@example.com", "email_verified": true }),
    );
    let (status, res) = oauth2(&env, Some(&session), "actor", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let client = env.tdb.pool().get().await.unwrap();
    let row = client
        .query_one(
            "SELECT actor::text FROM _slonbase.history WHERE record_id = $1 AND action = 'update' \
             ORDER BY id DESC LIMIT 1",
            &[&id],
        )
        .await
        .unwrap();
    let actor: Value = serde_json::from_str(&row.get::<_, String>(0)).unwrap();
    assert_eq!(actor["type"], "record", "{actor}");
    assert_eq!(actor["id"], id.as_str(), "{actor}");
    drop(client);
    env.finish().await;
}

/// Addresses that differ in more than the case of their ASCII letters are different
/// accounts, also where the database's own `lower()` would fold them into one.
#[tokio::test]
async fn a_lookalike_address_is_another_account() {
    let Some(env) = Env::new().await else {
        return;
    };
    // (the test means nothing on a database that doesn't fold these letters itself)
    let folds = env
        .count(r"SELECT (lower(U&'\212A') = 'k')::int::bigint")
        .await;
    assert_eq!(folds, 1, "the test database must not use the C locale");
    let provider = recoverable_users(&env).await;
    let password = "password-123";

    for (user, lookalike, plain) in [
        ("dotted", "s\u{130}mon@x.com", "simon@x.com"),
        ("kelvin", "\u{212A}elly@x.com", "kelly@x.com"),
    ] {
        let first = env.signup(lookalike, password).await;
        provider.set_user(
            user,
            json!({ "sub": user, "email": plain, "email_verified": true }),
        );
        let (status, res) = oauth2(&env, None, user, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_ne!(res["record"]["id"], first["id"], "{lookalike}");
        assert_eq!(res["record"]["email"], plain);
        let id = first["id"].as_str().unwrap();
        let links = env
            .count(&format!(
                r#"SELECT count(*) FROM slonbase."_externalAuths" WHERE "recordRef" = '{id}'"#
            ))
            .await;
        assert_eq!(links, 0);
        let (status, _) = env
            .login(json!({ "identity": plain, "password": password }))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{plain}");
    }

    // the case of ASCII letters still doesn't matter
    let first = env.signup("Paul@x.com", password).await;
    let (status, _) = env
        .login(json!({ "identity": "paul@X.com", "password": password }))
        .await;
    assert_eq!(status, StatusCode::OK);
    provider.set_user(
        "paul",
        json!({ "sub": "paul", "email": "paul@x.com", "email_verified": true }),
    );
    let (status, res) = oauth2(&env, None, "paul", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["record"]["id"], first["id"]);
    let (status, _) = env
        .login(json!({ "identity": "Paul@x.com", "password": password }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    env.finish().await;
}

/// The indexes of an existing installation are made again, and addresses that would then
/// be the same are reported instead.
#[tokio::test]
async fn email_indexes_are_made_again_for_ascii_folding() {
    let Some(env) = Env::new().await else {
        return;
    };
    let users = users_collection(&env, json!({})).await;
    let index = format!("_email_{}", users["id"].as_str().unwrap());
    let migration = slonbase::migrations::MIGRATIONS
        .iter()
        .find(|m| m.name == "email_folding")
        .expect("the migration")
        .sql;
    let client = env.tdb.pool().get().await.unwrap();
    let definition = || async {
        let row = client
            .query_one(
                "SELECT indexdef FROM pg_indexes WHERE schemaname = 'slonbase' AND indexname = $1",
                &[&index],
            )
            .await
            .unwrap();
        row.get::<_, String>(0)
    };
    assert!(definition().await.contains(r#"COLLATE "C""#));

    // as before the upgrade
    client
        .batch_execute(&format!(
            r#"DROP INDEX slonbase."{index}";
               CREATE UNIQUE INDEX "{index}" ON slonbase.users (lower(email)) WHERE email <> ''"#
        ))
        .await
        .unwrap();
    client.batch_execute(migration).await.unwrap();
    assert!(definition().await.contains(r#"COLLATE "C""#));

    // a database whose old folding was narrower can hold addresses that are now the same
    // (an index that lets them both in stands in for that folding)
    client
        .batch_execute(&format!(
            r#"DROP INDEX slonbase."{index}";
               CREATE INDEX "{index}" ON slonbase.users (email)"#
        ))
        .await
        .unwrap();
    env.signup("a@x.com", "password-123").await;
    env.signup("b@x.com", "password-123").await;
    client
        .batch_execute("UPDATE slonbase.users SET email = 'A@x.com' WHERE email = 'b@x.com'")
        .await
        .unwrap();
    let err = client.batch_execute(migration).await.unwrap_err();
    let message = err.as_db_error().unwrap().message();
    assert!(message.contains("users"), "{message}");

    // a long collection id, whose index name PostgreSQL cuts
    client
        .batch_execute("UPDATE slonbase.users SET email = 'b@x.com' WHERE email = 'A@x.com'")
        .await
        .unwrap();
    let long = format!("pbc_{}", "a".repeat(90));
    env.ok(
        Some(&env.admin.clone()),
        "POST",
        "/api/collections",
        Some(json!({ "id": long, "name": "members", "type": "auth" })),
    )
    .await;
    let index: String = format!("_email_{long}").chars().take(63).collect();
    client
        .batch_execute(&format!(
            r#"DROP INDEX slonbase."{index}";
               CREATE UNIQUE INDEX "{index}" ON slonbase.members (lower(email)) WHERE email <> ''"#
        ))
        .await
        .unwrap();
    client.batch_execute(migration).await.unwrap();
    let row = client
        .query_one(
            "SELECT indexdef FROM pg_indexes WHERE schemaname = 'slonbase' AND indexname = $1",
            &[&index],
        )
        .await
        .unwrap();
    assert!(row.get::<_, String>(0).contains(r#"COLLATE "C""#));
    drop(client);
    env.finish().await;
}

/// A provider on a private address is only called when the configuration lists its host, and a
/// metadata-service address never is.
#[tokio::test]
async fn a_provider_on_a_private_address_must_be_listed() {
    let Some(env) = Env::new().await else {
        return;
    };
    let (provider, url) = Provider::start().await;
    provider.set_user(
        "ada",
        json!({ "sub": "ada", "email": "ada@x.com", "email_verified": true }),
    );
    // a name for this machine that isn't the listed one
    let unlisted = url.replace("127.0.0.1", "localhost");
    let metadata = "http://169.254.169.254/latest".to_string();
    let options = |token: &str, user: &str| {
        json!({ "oauth2": { "enabled": true, "providers": [{
            "name": "oidc", "clientId": "client-1", "clientSecret": "s3cret",
            "authURL": format!("{url}/authorize"),
            "tokenURL": format!("{token}/token"),
            "userInfoURL": format!("{user}/userinfo"),
        }] } })
    };
    users_collection(&env, options(&unlisted, &url)).await;
    for (token, user, message) in [
        (&unlisted, &url, "Failed to fetch OAuth2 token."),
        (&metadata, &url, "Failed to fetch OAuth2 token."),
        (&url, &unlisted, "Failed to fetch OAuth2 user."),
        (&url, &metadata, "Failed to fetch OAuth2 user."),
    ] {
        let (status, res) = env
            .admin(
                "PATCH",
                "/api/collections/users",
                Some(options(token, user)),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let (status, res) = oauth2(&env, None, "ada", json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{token} {user}: {res}");
        assert_eq!(res["message"], message, "{token} {user}");
    }
    let (status, res) = env
        .admin("PATCH", "/api/collections/users", Some(options(&url, &url)))
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = oauth2(&env, None, "ada", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    env.finish().await;
}

/// The emails anyone may ask for are sent after the answer: it takes as long for a known
/// address as for an unknown one.
#[tokio::test]
async fn an_email_request_does_not_wait_for_the_account() {
    let Some(env) = Env::new().await else {
        return;
    };
    users_collection(&env, json!({})).await;
    env.signup("ada@x.com", "password-123").await;
    let client = env.tdb.pool().get().await.unwrap();
    // whatever is done for the account would wait for this
    client
        .batch_execute("BEGIN; LOCK TABLE _slonbase.mail_sent")
        .await
        .unwrap();
    for kind in ["verification", "password-reset"] {
        let uri = format!("/api/collections/users/request-{kind}");
        let body = json!({ "email": "ada@x.com" });
        let (status, _) = tokio::time::timeout(
            Duration::from_secs(5),
            env.call(None, "POST", &uri, Some(body)),
        )
        .await
        .expect("answered without waiting");
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    client.batch_execute("COMMIT").await.unwrap();
    env.mail_after(0, "ada@x.com").await;
    drop(client);
    env.finish().await;
}

/// Someone who asks for another's code, or learns its id, can't use up the attempts of the
/// one who asked for it.
#[tokio::test]
async fn one_time_password_attempts_are_counted_by_caller() {
    let Some(env) = Env::new().await else {
        return;
    };
    users_collection(
        &env,
        json!({ "otp": { "enabled": true, "length": 6, "duration": 300 } }),
    )
    .await;
    env.ok(
        Some(&env.admin.clone()),
        "PATCH",
        "/api/settings",
        Some(json!({
            "trustedProxy": { "headers": ["X-Real-IP"] },
            "rateLimits": { "enabled": false },
        })),
    )
    .await;
    env.signup("ada@x.com", "password-123").await;
    let from = async |ip: &str, path: &str, body: Value| {
        let uri = format!("/api/collections/users/{path}");
        request(&env.app, "POST", &uri, &[("x-real-ip", ip)], Some(body)).await
    };
    let (status, res) = from("192.0.2.1", "request-otp", json!({ "email": "ada@x.com" })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let id = res["otpId"].as_str().unwrap().to_string();
    let code = otp_from_mail(&env.mail_after(0, "ada@x.com").await.html);

    let wrong = json!({ "otpId": id, "password": "wrong" });
    let guesses = format!("SELECT attempts::bigint FROM _slonbase.otps WHERE id = '{id}'");
    // another address has three: three addresses don't use the code up
    for i in 10..13 {
        for _ in 0..5 {
            let (status, _) = from(&format!("192.0.2.{i}"), "auth-with-otp", wrong.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
    }
    assert_eq!(env.count(&guesses).await, 9, "three from each");
    // a code of six digits takes 50 from the others, 17 addresses of them
    for i in 13..28 {
        for _ in 0..3 {
            let (status, _) = from(&format!("192.0.2.{i}"), "auth-with-otp", wrong.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
    }
    assert_eq!(
        env.count(&guesses).await,
        50,
        "the others' guesses are bounded together"
    );
    let right = json!({ "otpId": id, "password": code });
    let (status, _) = from("192.0.2.99", "auth-with-otp", right.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "their share is used up");
    let (status, res) = from("192.0.2.1", "auth-with-otp", right).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    env.finish().await;
}

/// A code sent before the account's tokens were ended, or its password or address changed,
/// no longer signs in.
#[tokio::test]
async fn a_pending_one_time_password_ends_with_the_token_key() {
    let Some(env) = Env::new().await else {
        return;
    };
    users_collection(
        &env,
        json!({ "otp": { "enabled": true, "length": 6, "duration": 300 } }),
    )
    .await;
    let id = env.signup("ada@x.com", "password-123").await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let admin = env.admin.clone();
    let record = format!("/api/collections/users/records/{id}");
    let mut email = "ada@x.com";
    for change in [
        None,
        Some(json!({ "password": "password-456", "passwordConfirm": "password-456" })),
        Some(json!({ "email": "lovelace@x.com" })),
    ] {
        let (otp_id, code) = request_otp(&env, email).await;
        match change {
            None => {
                let uri = format!("{record}/revoke-tokens");
                env.ok(Some(&admin), "POST", &uri, None).await;
            }
            Some(body) => {
                if body.get("email").is_some() {
                    email = "lovelace@x.com";
                }
                env.ok(Some(&admin), "PATCH", &record, Some(body)).await;
            }
        }
        let (status, res) = env
            .call(
                None,
                "POST",
                "/api/collections/users/auth-with-otp",
                Some(json!({ "otpId": otp_id, "password": code })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{email}: {res}");
    }
    env.finish().await;
}
