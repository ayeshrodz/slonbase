//! A program embedding slonbase that installed its own rustls provider first: SMTP uses that
//! provider, so the key exchange slonbase reports (and requires) for SMTP must be its.
//! (Its own test binary: the process's default provider can be set only once.)

use rustls::crypto::CryptoProvider;
use slonbase::tls::{KeyExchange, configure, smtp_mode};

#[test]
fn smtp_follows_a_provider_installed_before_slonbase() {
    let mut classical = rustls::crypto::aws_lc_rs::default_provider();
    classical
        .kx_groups
        .retain(|g| !slonbase::tls::is_post_quantum(g.name()));
    CryptoProvider::install_default(classical).expect("first provider of this process");

    configure(KeyExchange::PqRequired);
    assert_eq!(smtp_mode(), KeyExchange::Classical);
    assert_eq!(slonbase::tls::mode(), KeyExchange::PqRequired);

    // a later load doesn't change what SMTP offers either
    configure(KeyExchange::Hybrid);
    assert_eq!(smtp_mode(), KeyExchange::Classical);
}
