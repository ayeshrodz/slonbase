//! SMTP in a process with no default TLS provider yet: slonbase installs its own before lettre
//! picks one, so the provider an SMTP connection uses and the one its policy is checked
//! against are the same, even when `configure` runs at the same time.
//! (Its own test binary: the process's default provider can be set only once.)

use rustls::crypto::CryptoProvider;
use slonbase::tls::{KeyExchange, configure, smtp_mode, smtp_provider};

#[test]
fn smtp_fixes_its_provider_before_using_it() {
    assert!(CryptoProvider::get_default().is_none());
    let configurer = std::thread::spawn(|| configure(KeyExchange::PqRequired));
    let offered = smtp_provider();
    // whichever installed it, the default is now fixed, and it is what was described
    let installed = CryptoProvider::get_default().expect("a default provider");
    configurer.join().unwrap();
    assert!(std::ptr::eq(
        installed.as_ref(),
        CryptoProvider::get_default().unwrap().as_ref()
    ));
    assert_eq!(offered, smtp_mode());
    assert!(matches!(
        offered,
        KeyExchange::PqRequired | KeyExchange::Hybrid
    ));
}
