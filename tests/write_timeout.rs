//! `server.response_write_timeout_seconds`, on the server as it is run: a client that takes
//! nothing is closed, one that reads slowly (here 2 MiB a second) is not. See `setup_flow.rs` for how to point the
//! tests at a database.
#![cfg(target_os = "linux")]

mod common;

use std::ops::Not;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

use common::*;

/// More than the socket buffers of both ends hold.
const SIZE: usize = 24 << 20;

struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A download of `path`, its headers not yet read, on a connection with a small receive buffer.
async fn download(address: &str, path: &str) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(64 << 10).unwrap();
    let mut connection = socket.connect(address.parse().unwrap()).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    connection.write_all(request.as_bytes()).await.unwrap();
    connection
}

/// The bytes of the answer's body that arrive, reading a `chunk` every `pause`.
async fn read_body(mut connection: TcpStream, chunk: usize, pause: Duration) -> usize {
    let mut buffer = vec![0; chunk];
    let mut head = Vec::new();
    let mut body = 0;
    while let Ok(n @ 1..) = connection.read(&mut buffer).await {
        if head.windows(4).any(|w| w == b"\r\n\r\n") {
            body += n;
        } else {
            head.extend_from_slice(&buffer[..n]);
            if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                body = head.len() - end - 4;
            }
        }
        tokio::time::sleep(pause).await;
    }
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_takes_nothing_is_closed_and_a_slow_one_is_not() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("slonbase.toml");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let address = format!("127.0.0.1:{port}");
    let base = format!("http://{address}");
    let command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slonbase"));
        command
            .arg("--config")
            .arg(&config)
            .arg("--storage-path")
            .arg(dir.path().join("storage"))
            .current_dir(dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    };
    let (email, password) = ("admin@example.com", "admin-password-1");
    let setup = command()
        .args(["setup", "--database-url", &tdb.url])
        .args(["--email", email, "--password", password])
        .status()
        .unwrap();
    assert!(setup.success());
    let mut text = std::fs::read_to_string(&config).unwrap();
    let limit = "response_write_timeout_seconds = 2\n";
    match text.find("[server]\n") {
        Some(at) => text.insert_str(at + "[server]\n".len(), limit),
        None => text.push_str(&format!("\n[server]\n{limit}")),
    }
    std::fs::write(&config, text).unwrap();
    let _server = Server(
        command()
            .args(["serve", "--bind", &address])
            .spawn()
            .unwrap(),
    );

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let http = reqwest::Client::new();
    let started = Instant::now();
    while http
        .get(format!("{base}/api/health"))
        .send()
        .await
        .is_ok_and(|res| res.status().is_success())
        .not()
    {
        assert!(started.elapsed() < Duration::from_secs(60), "not serving");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let post = async |path: &str, token: &str, content: &str, body: Vec<u8>| -> Value {
        let res = http
            .post(format!("{base}{path}"))
            .header("authorization", token)
            .header("content-type", content)
            .body(body)
            .send()
            .await
            .unwrap();
        let status = res.status();
        let text = res.text().await.unwrap();
        assert!(status.is_success(), "{path}: {status} {text}");
        serde_json::from_str(&text).unwrap()
    };
    let login = json!({ "identity": email, "password": password });
    let login = post(
        "/api/collections/_superusers/auth-with-password",
        "",
        "application/json",
        login.to_string().into_bytes(),
    )
    .await;
    let token = login["token"].as_str().unwrap().to_string();
    let files = json!({ "name": "files", "listRule": "", "viewRule": "", "fields": [
        { "name": "file", "type": "file", "maxSelect": 1, "maxSize": SIZE },
    ] });
    post(
        "/api/collections",
        &token,
        "application/json",
        files.to_string().into_bytes(),
    )
    .await;
    let mut form = b"--edge\r\nContent-Disposition: form-data; name=\"file\"; \
                     filename=\"big.bin\"\r\n\r\n"
        .to_vec();
    form.resize(form.len() + SIZE, b'x');
    form.extend_from_slice(b"\r\n--edge--\r\n");
    let record = post(
        "/api/collections/files/records",
        &token,
        "multipart/form-data; boundary=edge",
        form,
    )
    .await;
    let path = format!(
        "/api/files/files/{}/{}",
        record["id"].as_str().unwrap(),
        record["file"].as_str().unwrap()
    );

    let stalled = download(&address, &path).await;
    tokio::time::sleep(Duration::from_secs(12)).await;
    let got = read_body(stalled, 1 << 20, Duration::ZERO).await;
    assert!(
        got < SIZE,
        "a client that took nothing for 12 seconds got all"
    );

    // about 2 MiB a second: several times the limit in all
    let slow = download(&address, &path).await;
    let got = read_body(slow, 64 << 10, Duration::from_millis(30)).await;
    assert_eq!(got, SIZE, "a client that reads slowly is cut off");
    tdb.drop_db().await;
}
