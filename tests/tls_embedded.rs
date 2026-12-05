//! A program embedding slonbase that installed its own rustls provider first: SMTP uses that
//! provider, so the key exchange slonbase reports for SMTP must be its, and under `pq_required`
//! mail must be refused when that provider can't meet it.
//! (Its own test binary, with one test: the process's default provider can be set only once.)

use rustls::crypto::CryptoProvider;
use slonbase::mail::{Mailer, Message, SmtpMailer};
use slonbase::tls::{KeyExchange, configure, smtp_mode};

#[tokio::test]
async fn smtp_follows_a_provider_installed_before_slonbase() {
    let mut classical = rustls::crypto::aws_lc_rs::default_provider();
    classical
        .kx_groups
        .retain(|g| !slonbase::tls::is_post_quantum(g.name()));
    CryptoProvider::install_default(classical).expect("first provider of this process");
    // what SMTP offers is read from the provider, so it is known before and while slonbase
    // configures, not only after
    assert_eq!(smtp_mode(), KeyExchange::Classical);
    let watchers: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..2000 {
                    assert_eq!(smtp_mode(), KeyExchange::Classical);
                }
            })
        })
        .collect();
    let configurers: Vec<_> = (0..4)
        .map(|_| std::thread::spawn(|| configure(KeyExchange::PqRequired)))
        .collect();
    for t in watchers.into_iter().chain(configurers) {
        t.join().expect("SMTP's mode stayed that of its provider");
    }

    configure(KeyExchange::PqRequired);
    assert_eq!(smtp_mode(), KeyExchange::Classical);
    assert_eq!(slonbase::tls::mode(), KeyExchange::PqRequired);

    // fails closed: nothing is sent, in the clear or with a classical key exchange
    let mut settings = slonbase::settings::Settings::default();
    settings.smtp.enabled = true;
    settings.smtp.host = "smtp.example.com".into();
    settings.meta.sender_address = "app@example.com".into();
    let message = Message {
        to: "user@example.com".into(),
        subject: "hi".into(),
        html: "hi".into(),
    };
    let err = SmtpMailer
        .send(&settings, message)
        .await
        .expect_err("nothing is sent");
    assert!(err.to_string().contains("pq_required"), "{err:#}");

    // a later load doesn't change what SMTP offers either
    configure(KeyExchange::Hybrid);
    assert_eq!(smtp_mode(), KeyExchange::Classical);
}
