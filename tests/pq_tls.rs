//! Post-quantum TLS to a real PostgreSQL: `SLONBASE_TEST_PQ_DATABASE_URL` is a server built
//! with OpenSSL 3.5 or later that offers X25519MLKEM768, with the certificate of
//! `tests/fixtures/tls` (CI starts one for PostgreSQL 18). Skipped when it isn't set. Its own
//! test binary, since the key exchange setting is process-wide.

use std::path::PathBuf;
use std::time::Duration;

use rustls::NamedGroup;
use slonbase::config::DatabaseConfig;
use slonbase::tls::{KeyExchange, Peer, configure, negotiated};

/// Connects with the key exchange `mode` and returns the group the connection negotiated.
async fn negotiate(url: &str, mode: KeyExchange) -> anyhow::Result<NamedGroup> {
    configure(mode);
    let cfg = DatabaseConfig {
        ca_file: Some(PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/tls/ca.pem"
        ))),
        max_connections: 1,
        ..DatabaseConfig::default()
    };
    let pool = slonbase::db::connect(url, &cfg)?;
    // the server may still be starting
    let mut last = None;
    for _ in 0..30 {
        match pool.get().await {
            Ok(client) => {
                client.query_one("SELECT 1", &[]).await?;
                let server = slonbase::db::server(url).unwrap_or_default();
                return negotiated(Peer::Database(&server))
                    .ok_or_else(|| anyhow::anyhow!("not over TLS"));
            }
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Err(anyhow::anyhow!("no connection: {last:?}"))
}

#[tokio::test]
async fn the_database_connection_is_post_quantum() {
    let Ok(url) = std::env::var("SLONBASE_TEST_PQ_DATABASE_URL") else {
        eprintln!("skipped: SLONBASE_TEST_PQ_DATABASE_URL isn't set");
        return;
    };
    assert_eq!(
        negotiate(&url, KeyExchange::Hybrid).await.unwrap(),
        NamedGroup::X25519MLKEM768
    );
    assert_eq!(
        negotiate(&url, KeyExchange::PqRequired).await.unwrap(),
        NamedGroup::X25519MLKEM768
    );
    // as before 2.8
    assert_eq!(
        negotiate(&url, KeyExchange::Classical).await.unwrap(),
        NamedGroup::X25519
    );
    configure(KeyExchange::Hybrid);
}
