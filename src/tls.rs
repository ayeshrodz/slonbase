//! TLS for slonbase's own connections out: to PostgreSQL, SMTP, S3, OAuth2 providers and
//! webhooks. slonbase serves plain HTTP; TLS for visitors is the reverse proxy's.
//!
//! The provider is aws-lc-rs, which offers the hybrid post-quantum key exchange
//! X25519MLKEM768 (X25519 with ML-KEM-768, FIPS 203) first. A recording of the traffic can't be
//! decrypted later by a quantum computer, as long as one of the two halves holds. Servers that
//! don't support it still get an X25519 share in the same first message, so those that take
//! X25519 connect with no extra round trip; one that only takes P-256 (PostgreSQL 17 and earlier
//! by default) asks for it in a second round trip, as it did before. `security.tls_key_exchange`
//! chooses:
//!
//! - `hybrid` (the default): X25519MLKEM768 first, then the classical groups;
//! - `pq_required`: X25519MLKEM768 only, so a server without it is refused;
//! - `classical`: the classical groups only (X25519, P-256, P-384), as before 2.7.3.
//!
//! For the Health page, a database connection reports its group once its handshake has
//! succeeded (see `db`), and HTTP and SMTP keep the group their last key exchange used.

use std::fmt;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use rustls::crypto::{ActiveKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup};
use rustls::{Error, NamedGroup, ProtocolVersion, SupportedProtocolVersion};
use serde::{Deserialize, Serialize};

/// Which key exchange groups the connections out offer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyExchange {
    #[default]
    Hybrid,
    PqRequired,
    Classical,
}

impl KeyExchange {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyExchange::Hybrid => "hybrid",
            KeyExchange::PqRequired => "pq_required",
            KeyExchange::Classical => "classical",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "hybrid" => Some(KeyExchange::Hybrid),
            "pq_required" => Some(KeyExchange::PqRequired),
            "classical" => Some(KeyExchange::Classical),
            _ => None,
        }
    }

    fn code(self) -> u8 {
        self as u8
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => KeyExchange::PqRequired,
            2 => KeyExchange::Classical,
            _ => KeyExchange::Hybrid,
        }
    }
}

static MODE: AtomicU8 = AtomicU8::new(0);
/// Makes [`configure`] calls one at a time, so their warnings describe the same provider.
static CONFIGURING: Mutex<()> = Mutex::new(());

/// Sets the key exchange of the connections made from now on, and makes the provider the
/// process's default (which SMTP uses). Called when the configuration is loaded; the default
/// provider is set once, so SMTP keeps the first setting for the process's life. When an
/// embedding program installed a default provider before slonbase, SMTP uses that one, and
/// [`smtp_mode`] describes the groups it offers.
pub fn configure(mode: KeyExchange) {
    let _one_at_a_time = CONFIGURING.lock().unwrap_or_else(|e| e.into_inner());
    MODE.store(mode.code(), Ordering::Relaxed);
    // fails only when it is already set
    if CryptoProvider::install_default(provider_with(mode, Some(slot(Peer::Smtp)))).is_ok() {
        return;
    }
    let offered = smtp_mode();
    if offered != mode {
        tracing::warn!(
            "security.tls_key_exchange is {}, but SMTP's TLS provider (set once per process: by \
             an earlier load, or by the program embedding slonbase) works as {}: restart \
             slonbase for SMTP to follow the setting",
            mode.as_str(),
            offered.as_str()
        );
    }
}

/// The setting a provider offering `groups` (in its order of preference) amounts to: only
/// post-quantum groups is `pq_required`, a post-quantum one among others `hybrid`, none
/// `classical`.
fn mode_of_groups(groups: &[NamedGroup]) -> KeyExchange {
    let pq = groups.iter().filter(|g| is_post_quantum(**g)).count();
    if pq == 0 {
        KeyExchange::Classical
    } else if pq == groups.len() {
        KeyExchange::PqRequired
    } else {
        KeyExchange::Hybrid
    }
}

/// The key exchange SMTP connections offer, read from the provider they use: the process's
/// default (the first [`configure`]'s, as it can't be replaced, or the embedding program's),
/// or, while none is installed, aws-lc-rs' own default, which lettre then falls back to. It
/// describes the provider itself, never a recorded setting, so it is right at any moment,
/// even while [`configure`] runs. What SMTP requires (STARTTLS under `pq_required`, or
/// nothing sent at all, see `mail`) follows this.
pub fn smtp_mode() -> KeyExchange {
    let groups: Vec<NamedGroup> = match CryptoProvider::get_default() {
        Some(provider) => provider.kx_groups.iter().map(|g| g.name()).collect(),
        None => rustls::crypto::aws_lc_rs::default_provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect(),
    };
    mode_of_groups(&groups)
}

/// Makes sure the process has a default provider, installing slonbase's for [`mode`] when it
/// has none, and returns the key exchange of that provider. SMTP calls it before lettre picks
/// its provider: the default can't change once set, so the provider lettre then uses and the
/// one this describes are the same one.
pub fn smtp_provider() -> KeyExchange {
    if CryptoProvider::get_default().is_none() {
        // fails only when someone else installed one in the meantime, which then is the one
        let _ = CryptoProvider::install_default(provider_with(mode(), Some(slot(Peer::Smtp))));
    }
    smtp_mode()
}

/// The key exchange set by [`configure`].
pub fn mode() -> KeyExchange {
    KeyExchange::from_code(MODE.load(Ordering::Relaxed))
}

/// What a connection is to, for the record of what it negotiated. (A database connection
/// reports its own, after its handshake: see `db`.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Peer {
    Http,
    Smtp,
}

/// Where a negotiated group is noted, as its TLS code (0: none yet).
type Slot = &'static AtomicU32;

static HTTP: AtomicU32 = AtomicU32::new(0);
static SMTP: AtomicU32 = AtomicU32::new(0);

fn slot(peer: Peer) -> Slot {
    match peer {
        Peer::Http => &HTTP,
        Peer::Smtp => &SMTP,
    }
}

/// The group the last key exchange with `peer` used, since this process started. It's noted
/// when the key exchange completes, before the server's certificate is checked, so a handshake
/// that then fails can still have set it: it describes what was offered and chosen, not a
/// connection that was used.
pub fn negotiated(peer: Peer) -> Option<NamedGroup> {
    match slot(peer).load(Ordering::Relaxed) {
        0 => None,
        code => Some(NamedGroup::from(code as u16)),
    }
}

/// Whether a group is a post-quantum one.
pub fn is_post_quantum(group: NamedGroup) -> bool {
    matches!(
        group,
        NamedGroup::X25519MLKEM768
            | NamedGroup::secp256r1MLKEM768
            | NamedGroup::MLKEM512
            | NamedGroup::MLKEM768
            | NamedGroup::MLKEM1024
    )
}

/// A group's name, as TLS calls it (`X25519MLKEM768`, `X25519`).
pub fn group_name(group: NamedGroup) -> String {
    format!("{group:?}")
}

/// The provider for connections to `peer`, with the groups [`mode`] allows.
pub fn provider(peer: Peer) -> CryptoProvider {
    provider_with(mode(), Some(slot(peer)))
}

/// The groups offered, the preferred first. Named here rather than taken from the library's
/// default list, so that an update of it doesn't change what connections negotiate.
static KX_GROUPS: &[&dyn SupportedKxGroup] = &[
    rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768,
    rustls::crypto::aws_lc_rs::kx_group::X25519,
    rustls::crypto::aws_lc_rs::kx_group::SECP256R1,
    rustls::crypto::aws_lc_rs::kx_group::SECP384R1,
];

/// `slot`: where the group a key exchange used is noted, if anywhere.
fn provider_with(mode: KeyExchange, slot: Option<Slot>) -> CryptoProvider {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    let groups: Vec<&'static dyn SupportedKxGroup> = match mode {
        KeyExchange::Hybrid => KX_GROUPS.to_vec(),
        KeyExchange::PqRequired => vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768],
        KeyExchange::Classical => KX_GROUPS
            .iter()
            .copied()
            .filter(|g| !is_post_quantum(g.name()))
            .collect(),
    };
    if let Some(slot) = slot {
        provider.kx_groups = groups
            .into_iter()
            .map(|inner| recorded(inner, slot))
            .collect();
    } else {
        provider.kx_groups = groups;
    }
    provider
}

/// A client config for connections to `peer`, trusting `roots`.
pub fn client_config(peer: Peer, roots: rustls::RootCertStore) -> rustls::ClientConfig {
    config_with(provider(peer), roots)
}

/// A client config for database connections, trusting `roots` (they report their group
/// themselves, after the handshake).
pub fn database_config(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    config_with(provider_with(mode(), None), roots)
}

fn config_with(provider: CryptoProvider, roots: rustls::RootCertStore) -> rustls::ClientConfig {
    // the post-quantum groups are TLS 1.3's only: with nothing else offered, TLS 1.2 can't work
    let versions: &[&SupportedProtocolVersion] = if mode() == KeyExchange::PqRequired {
        &[&rustls::version::TLS13]
    } else {
        rustls::DEFAULT_VERSIONS
    };
    rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(versions)
        .expect("aws-lc-rs supports TLS 1.2 and 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// The recording wrappers, one per group and slot, made once (a provider holds `&'static`).
fn recorded(inner: &'static dyn SupportedKxGroup, slot: Slot) -> &'static dyn SupportedKxGroup {
    use std::collections::HashMap;
    use std::sync::LazyLock;
    type Key = (u16, usize);
    static MADE: LazyLock<Mutex<HashMap<Key, &'static Recorded>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let key = (u16::from(inner.name()), std::ptr::from_ref(slot) as usize);
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    *made
        .entry(key)
        .or_insert_with(|| Box::leak(Box::new(Recorded { inner, slot })))
}

/// A group that notes, when a key exchange completes, which group it was.
struct Recorded {
    inner: &'static dyn SupportedKxGroup,
    slot: Slot,
}

impl fmt::Debug for Recorded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

impl SupportedKxGroup for Recorded {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        Ok(Box::new(Active {
            inner: self.inner.start()?,
            slot: self.slot,
        }))
    }

    fn name(&self) -> NamedGroup {
        self.inner.name()
    }

    fn fips(&self) -> bool {
        self.inner.fips()
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        self.inner.usable_for_version(version)
    }
}

struct Active {
    inner: Box<dyn ActiveKeyExchange>,
    slot: Slot,
}

fn note(slot: Slot, group: NamedGroup) {
    slot.store(u32::from(u16::from(group)), Ordering::Relaxed);
}

impl ActiveKeyExchange for Active {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        let group = self.inner.group();
        let secret = self.inner.complete(peer_pub_key)?;
        note(self.slot, group);
        Ok(secret)
    }

    fn complete_for_tls_version(
        self: Box<Self>,
        peer_pub_key: &[u8],
        tls_version: &SupportedProtocolVersion,
    ) -> Result<SharedSecret, Error> {
        let group = self.inner.group();
        let secret = self
            .inner
            .complete_for_tls_version(peer_pub_key, tls_version)?;
        note(self.slot, group);
        Ok(secret)
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        self.inner.hybrid_component()
    }

    // the server chose the classical half of a hybrid share (X25519)
    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, Error> {
        let group = self.inner.hybrid_component().map(|(g, _)| g);
        let secret = self.inner.complete_hybrid_component(peer_pub_key)?;
        if let Some(group) = group {
            note(self.slot, group);
        }
        Ok(secret)
    }

    fn pub_key(&self) -> &[u8] {
        self.inner.pub_key()
    }

    fn group(&self) -> NamedGroup {
        self.inner.group()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use rustls::{ClientConnection, ServerConnection};

    fn names(p: &CryptoProvider) -> Vec<String> {
        p.kx_groups.iter().map(|g| group_name(g.name())).collect()
    }

    #[test]
    fn groups_follow_the_setting() {
        let hybrid = names(&provider_with(KeyExchange::Hybrid, None));
        assert_eq!(
            hybrid,
            ["X25519MLKEM768", "X25519", "secp256r1", "secp384r1"]
        );
        assert_eq!(
            names(&provider_with(KeyExchange::PqRequired, None)),
            ["X25519MLKEM768"]
        );
        let classical = names(&provider_with(KeyExchange::Classical, None));
        assert!(classical.iter().all(|n| !n.contains("MLKEM")));
        assert_eq!(classical[0], "X25519");
        assert!(is_post_quantum(NamedGroup::X25519MLKEM768));
        assert!(!is_post_quantum(NamedGroup::X25519));
    }

    #[test]
    fn a_providers_groups_give_its_setting() {
        for mode in [
            KeyExchange::Hybrid,
            KeyExchange::PqRequired,
            KeyExchange::Classical,
        ] {
            let groups: Vec<NamedGroup> = provider_with(mode, None)
                .kx_groups
                .iter()
                .map(|g| g.name())
                .collect();
            assert_eq!(mode_of_groups(&groups), mode);
        }
        assert_eq!(mode_of_groups(&[]), KeyExchange::Classical);
        assert_eq!(
            mode_of_groups(&[NamedGroup::X25519, NamedGroup::X25519MLKEM768]),
            KeyExchange::Hybrid
        );
    }

    #[test]
    fn concurrent_configures_record_what_smtp_offers() {
        let threads: Vec<_> = (0..24)
            .map(|i| {
                std::thread::spawn(move || {
                    configure(KeyExchange::from_code(i % 3));
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let offered: Vec<NamedGroup> = CryptoProvider::get_default()
            .expect("configure installs a default provider")
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(smtp_mode(), mode_of_groups(&offered));
    }

    #[test]
    fn settings_parse() {
        for mode in [
            KeyExchange::Hybrid,
            KeyExchange::PqRequired,
            KeyExchange::Classical,
        ] {
            assert_eq!(KeyExchange::parse(mode.as_str()), Some(mode));
            assert_eq!(KeyExchange::from_code(mode.code()), mode);
        }
        assert_eq!(KeyExchange::parse("quantum"), None);
    }

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls");

    /// A handshake in memory between a client offering `client` and a server with `server`'s
    /// groups: the group the client recorded, or the error.
    fn handshake(
        client: KeyExchange,
        server: &[&'static dyn SupportedKxGroup],
        peer: Peer,
    ) -> Result<NamedGroup, Error> {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_file_iter(format!("{FIXTURES}/ca.pem")).unwrap() {
            roots.add(cert.unwrap()).unwrap();
        }
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider_with(
            client,
            Some(slot(peer)),
        )))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        config.resumption = rustls::client::Resumption::disabled();
        let mut server_provider = rustls::crypto::aws_lc_rs::default_provider();
        server_provider.kx_groups = server.to_vec();
        let certs: Vec<CertificateDer> =
            CertificateDer::pem_file_iter(format!("{FIXTURES}/server.pem"))
                .unwrap()
                .map(Result::unwrap)
                .collect();
        let key = PrivateKeyDer::from_pem_file(format!("{FIXTURES}/server.key")).unwrap();
        let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(server_provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        slot(peer).store(0, Ordering::Relaxed);
        let mut c =
            ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap())
                .unwrap();
        let mut s = ServerConnection::new(Arc::new(server_config)).unwrap();
        let mut buf = Vec::new();
        while c.is_handshaking() || s.is_handshaking() {
            let mut moved = false;
            while c.wants_write() {
                buf.clear();
                c.write_tls(&mut buf).unwrap();
                s.read_tls(&mut &buf[..]).unwrap();
                s.process_new_packets()?;
                moved = true;
            }
            while s.wants_write() {
                buf.clear();
                s.write_tls(&mut buf).unwrap();
                c.read_tls(&mut &buf[..]).unwrap();
                c.process_new_packets()?;
                moved = true;
            }
            if !moved {
                break;
            }
        }
        let recorded = negotiated(peer).expect("a group was recorded");
        assert_eq!(
            Some(recorded),
            c.negotiated_key_exchange_group().map(|g| g.name())
        );
        Ok(recorded)
    }

    #[test]
    fn handshakes_record_the_negotiated_group() {
        use rustls::crypto::aws_lc_rs::kx_group::{SECP256R1, X25519, X25519MLKEM768};
        let modern = [X25519MLKEM768, X25519, SECP256R1];
        let classical = [X25519, SECP256R1];
        // post-quantum where the server offers it
        assert_eq!(
            handshake(KeyExchange::Hybrid, &modern, Peer::Smtp).unwrap(),
            NamedGroup::X25519MLKEM768
        );
        // the classical half of the same first message, with a server that doesn't
        assert_eq!(
            handshake(KeyExchange::Hybrid, &classical, Peer::Smtp).unwrap(),
            NamedGroup::X25519
        );
        assert_eq!(
            handshake(KeyExchange::Hybrid, &[SECP256R1], Peer::Smtp).unwrap(),
            NamedGroup::secp256r1
        );
        // required: refused without it
        assert_eq!(
            handshake(KeyExchange::PqRequired, &modern, Peer::Smtp).unwrap(),
            NamedGroup::X25519MLKEM768
        );
        assert!(handshake(KeyExchange::PqRequired, &classical, Peer::Smtp).is_err());
        // classical: never post-quantum
        assert_eq!(
            handshake(KeyExchange::Classical, &modern, Peer::Smtp).unwrap(),
            NamedGroup::X25519
        );
    }
}
