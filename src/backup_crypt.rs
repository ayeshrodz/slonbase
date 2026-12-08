//! Backup encryption at rest, streamed so large backups never sit in memory. A backup is sealed
//! either with a passphrase (`backups.encryption_key`) or for an offline key
//! (`backups.recipient`): then the server only holds the public half, and nobody who takes it
//! over, now or with a quantum computer later, can read the encrypted backups it made (as long
//! as they don't get the identity, which a restore on the server hands to it for that restore).
//! That protects the encrypted copies, not the server while it runs: a backup's archive is
//! plain on its disk while it is being made and encrypted, and so is a restore's while it is
//! decrypted and applied.
//!
//! Format 2 (written since 2.7.3): a header (`MAGIC`, the format byte, a mode byte, the mode's
//! fields, then a 7-byte nonce prefix), then the archive in 64 KiB chunks, each sealed with
//! AES-256-GCM. A chunk's nonce is the prefix, its number and a last-chunk flag, and the header
//! is authenticated with every chunk, so reordered, dropped, truncated or altered chunks (and a
//! changed header) fail to decrypt.
//! - Passphrase mode: the Argon2id cost (memory in KiB, passes, lanes) and a 16-byte salt; the
//!   key is Argon2id of the passphrase.
//! - Recipient mode: the recipient's fingerprint, an ephemeral X25519 public key and an
//!   ML-KEM-768 ciphertext; the key is HKDF-SHA256 of both shared secrets, bound to the
//!   recipient and the ephemeral key (a hybrid like X-Wing: it holds while either holds).
//!
//! Format 1 (before 2.7.3, still read): the PBKDF2-HMAC-SHA256 iterations and a 16-byte salt.

use std::io::{BufRead, BufReader, Read, Write};
use std::num::NonZeroU32;
use std::path::Path;

use anyhow::{Context, Result, bail};
use aws_lc_rs::agreement::{self, X25519};
use aws_lc_rs::encoding::AsBigEndian;
use aws_lc_rs::kem::{DecapsulationKey, EncapsulationKey, ML_KEM_768};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::Zeroizing;

pub const MAGIC: &[u8; 8] = b"SLONBENC";
const FORMAT_1: u8 = 1;
const FORMAT_2: u8 = 2;
const MODE_PASSPHRASE: u8 = 1;
const MODE_RECIPIENT: u8 = 2;
const SALT: usize = 16;
const NONCE_PREFIX: usize = 7;
const CHUNK: usize = 64 << 10;
const TAG: usize = 16;
/// The shortest passphrase accepted.
pub const MIN_KEY_LENGTH: usize = 12;

/// Argon2id's cost for new backups: 64 MiB and three passes (RFC 9106's second
/// recommendation), a fraction of a second once per backup or restore. Cheaper in unit tests.
const ARGON_MEMORY_KIB: u32 = if cfg!(test) { 256 } else { 64 << 10 };
const ARGON_PASSES: u32 = if cfg!(test) { 1 } else { 3 };
const ARGON_LANES: u8 = 1;
/// The most a header may ask for, so a damaged or hostile one can't exhaust memory or time:
/// 256 MiB, 8 passes, 4 lanes, and at most 1 GiB of memory times passes in all (four times
/// the default's work).
const ARGON_MAX_MEMORY_KIB: u32 = 256 << 10;
const ARGON_MAX_PASSES: u32 = 8;
const ARGON_MAX_LANES: u8 = 4;
const ARGON_MAX_WORK: u64 = (256 << 10) * 4;

/// Held while a passphrase key is derived, so concurrent backups, uploads and restores can't
/// add up their KDF memory: one derivation at a time in the whole process.
static KDF: std::sync::Mutex<()> = std::sync::Mutex::new(());

const X25519_LEN: usize = 32;
const MLKEM_PUBLIC: usize = 1184;
const MLKEM_CIPHERTEXT: usize = 1088;
/// The secret part at the start of an ML-KEM-768 decapsulation key.
const MLKEM_SECRET_PKE: usize = 1152;
const FINGERPRINT: usize = 8;
const CHECKSUM: usize = 4;
/// What a recipient (the public half) starts with.
pub const RECIPIENT_PREFIX: &str = "slonbase1";
/// What an identity (the secret half) starts with.
pub const IDENTITY_PREFIX: &str = "SLONBASE-IDENTITY-1-";
const KEY_ALGORITHM: u8 = 1; // X25519 + ML-KEM-768
const KDF_SALT: &[u8] = b"slonbase backup format 2";

/// Why a backup couldn't be decrypted.
#[derive(Debug)]
pub enum DecryptError {
    /// The passphrase or identity is wrong, or the file was changed or cut short.
    Rejected,
    /// The backup is sealed with a passphrase, and none was given.
    NeedsPassphrase,
    /// The backup is sealed for an offline key, and no identity was given.
    NeedsIdentity,
    /// The backup is sealed for another offline key than the identity given.
    OtherIdentity,
    /// The file isn't an encrypted backup, or one of a newer format or mode.
    Unsupported(&'static str),
    Other(anyhow::Error),
}

impl From<std::io::Error> for DecryptError {
    fn from(e: std::io::Error) -> Self {
        Self::Other(e.into())
    }
}

impl std::fmt::Display for DecryptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected => f.write_str(
                "the backup couldn't be decrypted: the key is wrong, or the file is damaged",
            ),
            Self::NeedsPassphrase => f.write_str(
                "the backup is encrypted with a passphrase: set the backups encryption key \
                 (SLONBASE_BACKUPS_ENCRYPTION_KEY) to restore it",
            ),
            Self::NeedsIdentity => f.write_str(
                "the backup is encrypted for an offline key: give its identity file to restore it",
            ),
            Self::OtherIdentity => f.write_str(
                "the backup is encrypted for another offline key than this identity file",
            ),
            Self::Unsupported(why) => f.write_str(why),
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

/// How a backup is encrypted, from its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Passphrase,
    Recipient,
}

/// The first bytes [`kind`] needs.
pub const KIND_PREFIX: usize = MAGIC.len() + 2;

/// How a file starting with `start` (at least [`KIND_PREFIX`] bytes, when there are) is
/// encrypted, or `None` when it isn't.
pub fn kind(start: &[u8]) -> Option<Kind> {
    let rest = start.strip_prefix(MAGIC.as_slice())?;
    match rest {
        [] => None,
        [FORMAT_2, MODE_RECIPIENT, ..] => Some(Kind::Recipient),
        _ => Some(Kind::Passphrase),
    }
}

/// Whether a file that starts like a backup encrypted for an offline key holds a whole header
/// and at least a chunk's tag, with an ephemeral key that isn't all zeros. Only the identity's
/// holder can check the rest, when it's restored.
pub fn recipient_envelope(path: &Path) -> Result<bool> {
    const LEAST: usize =
        MAGIC.len() + 2 + FINGERPRINT + X25519_LEN + MLKEM_CIPHERTEXT + NONCE_PREFIX + TAG;
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() < LEAST as u64 {
        return Ok(false);
    }
    let mut header = [0u8; LEAST - TAG];
    if read_full(&mut file, &mut header)? < header.len() || kind(&header) != Some(Kind::Recipient) {
        return Ok(false);
    }
    let at = MAGIC.len() + 2 + FINGERPRINT;
    Ok(header[at..at + X25519_LEN].iter().any(|&b| b != 0))
}

/// How a file is encrypted, or `None` when it isn't.
pub fn file_kind(path: &Path) -> Result<Option<Kind>> {
    let mut start = [0u8; KIND_PREFIX];
    let read = read_full(&mut std::fs::File::open(path)?, &mut start)?;
    Ok(kind(&start[..read]))
}

/// Whether a file starts like an encrypted backup.
pub fn is_encrypted(path: &Path) -> Result<bool> {
    Ok(file_kind(path)?.is_some())
}

/// The public half of an offline backup key: new backups are encrypted for it.
#[derive(Clone, PartialEq, Eq)]
pub struct Recipient {
    x25519: [u8; X25519_LEN],
    mlkem: Vec<u8>,
}

impl std::fmt::Debug for Recipient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Recipient({})", hex::encode(self.fingerprint()))
    }
}

fn checksum(prefix: &str, payload: &[u8]) -> [u8; CHECKSUM] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(prefix.as_bytes());
    ctx.update(payload);
    ctx.finish().as_ref()[..CHECKSUM]
        .try_into()
        .expect("4 bytes")
}

/// `prefix` + base64url(algorithm, payload, checksum).
fn encode(prefix: &str, payload: &[u8]) -> Zeroizing<String> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(1 + payload.len() + CHECKSUM));
    bytes.push(KEY_ALGORITHM);
    bytes.extend_from_slice(payload);
    let sum = checksum(prefix, &bytes);
    bytes.extend_from_slice(&sum);
    let mut text = Zeroizing::new(String::with_capacity(
        prefix.len() + base64::encoded_len(bytes.len(), false).unwrap_or_default(),
    ));
    text.push_str(prefix);
    B64.encode_string(bytes.as_slice(), &mut text);
    text
}

fn decode(prefix: &str, text: &str, what: &str) -> Result<Zeroizing<Vec<u8>>> {
    let body = text
        .trim()
        .strip_prefix(prefix)
        .with_context(|| format!("not a {what}: it should start with {prefix}"))?;
    // decoded straight into a buffer that is cleared on every path, a failed decode included
    // (which may have written part of the key before it stopped)
    let mut bytes = Zeroizing::new(Vec::new());
    B64.decode_vec(body, &mut bytes)
        .ok()
        .with_context(|| format!("the {what} is damaged"))?;
    if bytes.len() < 1 + CHECKSUM {
        bail!("the {what} is damaged");
    }
    let (data, sum) = bytes.split_at(bytes.len() - CHECKSUM);
    if checksum(prefix, data) != sum {
        bail!("the {what} is damaged (its checksum doesn't match)");
    }
    if data[0] != KEY_ALGORITHM {
        bail!("the {what} is for a newer slonbase");
    }
    Ok(Zeroizing::new(data[1..].to_vec()))
}

/// Whether `u` (little-endian) is a canonical X25519 coordinate: below 2^255 - 19.
fn is_canonical_x25519(u: &[u8]) -> bool {
    let [first, middle @ .., last] = u else {
        return false;
    };
    match *last {
        0x80.. => false,
        0x7f => !(middle.iter().all(|&b| b == 0xff) && *first >= 0xed),
        _ => true,
    }
}

impl Recipient {
    /// Reads a recipient (`slonbase1…`).
    pub fn parse(text: &str) -> Result<Self> {
        let bytes = decode(RECIPIENT_PREFIX, text, "backup recipient")?;
        if bytes.len() != X25519_LEN + MLKEM_PUBLIC {
            bail!("the backup recipient is damaged");
        }
        let (x25519, mlkem) = bytes.split_at(X25519_LEN);
        // only the canonical encoding (RFC 7748: below 2^255 - 19, top bit clear), the one an
        // identity gives: another spelling of the same point would agree, but the fingerprint
        // and key derivation use these bytes, and its identity could not open the backups
        if !is_canonical_x25519(x25519) {
            bail!("the backup recipient is damaged (its X25519 key isn't in canonical form)");
        }
        // a small-order point (all zeros among them) gives an all-zero shared secret with any
        // key, which the agreement refuses: one trial agreement finds every such point, so a
        // recipient no backup could be encrypted for is refused when it is read
        let trial =
            agreement::PrivateKey::generate(&X25519).map_err(|_| anyhow::anyhow!("no key"))?;
        agreement::agree(
            &trial,
            agreement::UnparsedPublicKey::new(&X25519, x25519),
            anyhow::anyhow!("the backup recipient is damaged (its X25519 key can't be used)"),
            |_| Ok(()),
        )?;
        EncapsulationKey::new(&ML_KEM_768, mlkem)
            .ok()
            .context("the backup recipient is damaged")?;
        Ok(Self {
            x25519: x25519.try_into().expect("32 bytes"),
            mlkem: mlkem.to_vec(),
        })
    }

    fn bytes(&self) -> Vec<u8> {
        [self.x25519.as_slice(), &self.mlkem].concat()
    }

    /// A short id of the key, written in each backup to tell which key it needs.
    pub fn fingerprint(&self) -> [u8; FINGERPRINT] {
        checksum8(&self.bytes())
    }
}

impl std::fmt::Display for Recipient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&encode(RECIPIENT_PREFIX, &self.bytes()))
    }
}

fn checksum8(bytes: &[u8]) -> [u8; FINGERPRINT] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"slonbase backup recipient");
    ctx.update(bytes);
    ctx.finish().as_ref()[..FINGERPRINT]
        .try_into()
        .expect("8 bytes")
}

/// The secret half of an offline backup key, kept away from the server: it's needed to
/// restore the backups encrypted for its [`Recipient`].
pub struct Identity {
    x25519: agreement::PrivateKey,
    mlkem: DecapsulationKey,
    recipient: Recipient,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Identity({:?})", self.recipient)
    }
}

impl Identity {
    /// A new key pair.
    pub fn generate() -> Result<Self> {
        let x25519 =
            agreement::PrivateKey::generate(&X25519).map_err(|_| anyhow::anyhow!("no key"))?;
        let mlkem =
            DecapsulationKey::generate(&ML_KEM_768).map_err(|_| anyhow::anyhow!("no key"))?;
        let encapsulation = mlkem
            .encapsulation_key()
            .and_then(|k| k.key_bytes())
            .map_err(|_| anyhow::anyhow!("invalid key"))?;
        Self::from_keys(x25519, mlkem, encapsulation.as_ref())
    }

    fn from_keys(
        x25519: agreement::PrivateKey,
        mlkem: DecapsulationKey,
        encapsulation: &[u8],
    ) -> Result<Self> {
        let public = x25519
            .compute_public_key()
            .map_err(|_| anyhow::anyhow!("invalid key"))?;
        let recipient = Recipient {
            x25519: public.as_ref().try_into().context("invalid key")?,
            mlkem: encapsulation.to_vec(),
        };
        Ok(Self {
            x25519,
            mlkem,
            recipient,
        })
    }

    /// Reads an identity: the `SLONBASE-IDENTITY-1-…` line of an identity file (other lines,
    /// such as comments, are skipped).
    pub fn parse(text: &str) -> Result<Self> {
        let line = text
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with(IDENTITY_PREFIX))
            .with_context(|| format!("not a backup identity file: no {IDENTITY_PREFIX} line"))?;
        let bytes = decode(IDENTITY_PREFIX, line, "backup identity")?;
        if bytes.len() <= X25519_LEN {
            bail!("the backup identity is damaged");
        }
        let (x25519, mlkem) = bytes.split_at(X25519_LEN);
        // an ML-KEM decapsulation key holds its encapsulation key (FIPS 203: dk_PKE, ek,
        // H(ek), z)
        let encapsulation = mlkem
            .get(MLKEM_SECRET_PKE..MLKEM_SECRET_PKE + MLKEM_PUBLIC)
            .context("the backup identity is damaged")?
            .to_vec();
        let x25519 = agreement::PrivateKey::from_private_key(&X25519, x25519)
            .ok()
            .context("the backup identity is damaged")?;
        let mlkem = DecapsulationKey::new(&ML_KEM_768, mlkem)
            .ok()
            .context("the backup identity is damaged")?;
        Self::from_keys(x25519, mlkem, &encapsulation)
    }

    /// The identity file's text (with the recipient in a comment).
    pub fn to_file(&self) -> Result<Zeroizing<String>> {
        let seed: aws_lc_rs::encoding::Curve25519SeedBin<'_> = self
            .x25519
            .as_be_bytes()
            .map_err(|_| anyhow::anyhow!("invalid key"))?;
        let mlkem = self
            .mlkem
            .key_bytes()
            .map_err(|_| anyhow::anyhow!("invalid key"))?;
        let payload = Zeroizing::new([seed.as_ref(), mlkem.as_ref()].concat());
        let comment = format!(
            "# slonbase backup identity: it decrypts every backup encrypted for the recipient\n\
             # below. Keep it offline and safe; without it those backups can't be restored.\n\
             # recipient: {}\n",
            self.recipient
        );
        let key = encode(IDENTITY_PREFIX, &payload);
        // built in place, so no copy of the secret is left behind unerased
        let mut text = Zeroizing::new(String::with_capacity(comment.len() + key.len() + 1));
        text.push_str(&comment);
        text.push_str(&key);
        text.push('\n');
        Ok(text)
    }

    pub fn recipient(&self) -> &Recipient {
        &self.recipient
    }
}

/// How new backups are encrypted.
#[derive(Clone)]
pub enum Sealer {
    Passphrase(Zeroizing<String>),
    Recipient(Recipient),
}

impl std::fmt::Debug for Sealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Passphrase(_) => f.write_str("Passphrase(…)"),
            Self::Recipient(r) => write!(f, "{r:?}"),
        }
    }
}

/// What may open a backup.
#[derive(Default)]
pub struct Keys<'a> {
    pub passphrase: Option<&'a str>,
    pub identity: Option<&'a Identity>,
}

fn aes_key(bytes: &[u8]) -> Result<LessSafeKey> {
    let key = UnboundKey::new(&AES_256_GCM, bytes).map_err(|_| anyhow::anyhow!("invalid key"))?;
    Ok(LessSafeKey::new(key))
}

fn pbkdf2_key(passphrase: &str, salt: &[u8], iterations: u32) -> Result<LessSafeKey> {
    let iterations = NonZeroU32::new(iterations).context("invalid iterations")?;
    let mut key = Zeroizing::new([0u8; 32]);
    let _one_at_a_time = KDF
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        iterations,
        salt,
        passphrase.as_bytes(),
        key.as_mut(),
    );
    aes_key(key.as_ref())
}

fn argon2_key(
    passphrase: &str,
    salt: &[u8],
    memory: u32,
    passes: u32,
    lanes: u8,
) -> Result<LessSafeKey> {
    let params = argon2::Params::new(memory, passes, u32::from(lanes), Some(32))
        .map_err(|e| anyhow::anyhow!("invalid Argon2 cost: {e}"))?;
    let argon = argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        params.clone(),
    );
    let mut key = Zeroizing::new([0u8; 32]);
    let _one_at_a_time = KDF
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // the working memory holds state the key is derived from: cleared when it's dropped
    let mut memory = Zeroizing::new(vec![argon2::Block::default(); params.block_count()]);
    argon
        .hash_password_into_with_memory(passphrase.as_bytes(), salt, key.as_mut(), &mut **memory)
        .map_err(|e| anyhow::anyhow!("key derivation failed: {e}"))?;
    aes_key(key.as_ref())
}

/// The content key of a recipient-mode backup, from both shared secrets.
fn hybrid_key(
    mlkem_secret: &[u8],
    x25519_secret: &[u8],
    ephemeral: &[u8],
    recipient: &Recipient,
) -> Result<LessSafeKey> {
    let ikm = Zeroizing::new([mlkem_secret, x25519_secret].concat());
    let info = [
        ephemeral,
        recipient.x25519.as_slice(),
        &recipient.fingerprint(),
    ]
    .concat();
    let prk = ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, KDF_SALT).extract(&ikm);
    let info = [info.as_slice()];
    let okm = prk
        .expand(&info, ring::hkdf::HKDF_SHA256)
        .map_err(|_| anyhow::anyhow!("key derivation failed"))?;
    let mut key = Zeroizing::new([0u8; 32]);
    okm.fill(key.as_mut())
        .map_err(|_| anyhow::anyhow!("key derivation failed"))?;
    aes_key(key.as_ref())
}

fn nonce(prefix: &[u8], counter: u32, last: bool) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[..NONCE_PREFIX].copy_from_slice(prefix);
    bytes[NONCE_PREFIX..NONCE_PREFIX + 4].copy_from_slice(&counter.to_be_bytes());
    bytes[11] = u8::from(last);
    Nonce::assume_unique_for_key(bytes)
}

/// Reads up to `buf.len()` bytes, fewer only at the end of the input.
fn read_full(input: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut read = 0;
    while read < buf.len() {
        match input.read(&mut buf[read..])? {
            0 => break,
            n => read += n,
        }
    }
    Ok(read)
}

fn random(rng: &SystemRandom, buf: &mut [u8]) -> Result<()> {
    rng.fill(buf).map_err(|_| anyhow::anyhow!("no randomness"))
}

/// Encrypts `src` into `dst` (blocking; a passphrase's key derivation takes a moment).
pub fn encrypt_file(src: &Path, dst: &Path, sealer: &Sealer) -> Result<()> {
    let rng = SystemRandom::new();
    let mut header = Vec::with_capacity(MAGIC.len() + 2 + 1200);
    header.extend_from_slice(MAGIC);
    header.push(FORMAT_2);
    let key = match sealer {
        Sealer::Passphrase(passphrase) => {
            header.push(MODE_PASSPHRASE);
            header.extend_from_slice(&ARGON_MEMORY_KIB.to_be_bytes());
            header.extend_from_slice(&ARGON_PASSES.to_be_bytes());
            header.push(ARGON_LANES);
            let mut salt = [0u8; SALT];
            random(&rng, &mut salt)?;
            header.extend_from_slice(&salt);
            argon2_key(
                passphrase,
                &salt,
                ARGON_MEMORY_KIB,
                ARGON_PASSES,
                ARGON_LANES,
            )?
        }
        Sealer::Recipient(recipient) => {
            header.push(MODE_RECIPIENT);
            header.extend_from_slice(&recipient.fingerprint());
            let ephemeral =
                agreement::PrivateKey::generate(&X25519).map_err(|_| anyhow::anyhow!("no key"))?;
            let public = ephemeral
                .compute_public_key()
                .map_err(|_| anyhow::anyhow!("no key"))?;
            let x25519_secret = agreement::agree(
                &ephemeral,
                agreement::UnparsedPublicKey::new(&X25519, recipient.x25519),
                anyhow::anyhow!("key agreement failed"),
                |s| Ok(Zeroizing::new(s.to_vec())),
            )?;
            let (ciphertext, mlkem_secret) = EncapsulationKey::new(&ML_KEM_768, &recipient.mlkem)
                .ok()
                .and_then(|k| k.encapsulate().ok())
                .context("encapsulation failed")?;
            header.extend_from_slice(public.as_ref());
            header.extend_from_slice(ciphertext.as_ref());
            hybrid_key(
                mlkem_secret.as_ref(),
                &x25519_secret,
                public.as_ref(),
                recipient,
            )?
        }
    };
    let mut prefix = [0u8; NONCE_PREFIX];
    random(&rng, &mut prefix)?;
    header.extend_from_slice(&prefix);

    let mut input = BufReader::with_capacity(CHUNK * 2, std::fs::File::open(src)?);
    let mut output = std::io::BufWriter::new(std::fs::File::create(dst)?);
    output.write_all(&header)?;
    let mut counter: u32 = 0;
    let mut chunk = vec![0u8; CHUNK];
    loop {
        let len = read_full(&mut input, &mut chunk)?;
        // the last chunk is the one with no more input after it (possibly empty)
        let last = len < CHUNK || input.fill_buf()?.is_empty();
        let mut sealed = chunk[..len].to_vec();
        key.seal_in_place_append_tag(
            nonce(&prefix, counter, last),
            Aad::from(&header),
            &mut sealed,
        )
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;
        output.write_all(&sealed)?;
        if last {
            break;
        }
        counter = counter
            .checked_add(1)
            .context("the backup is too large to encrypt")?;
    }
    output.flush()?;
    output.into_inner()?.sync_all()?;
    Ok(())
}

fn not_a_backup() -> DecryptError {
    DecryptError::Unsupported("the file isn't an encrypted backup")
}

fn newer() -> DecryptError {
    DecryptError::Unsupported("the backup was encrypted by a newer slonbase")
}

/// Reads exactly `len` more header bytes, or the file is cut short.
fn header_part(
    input: &mut impl Read,
    header: &mut Vec<u8>,
    len: usize,
) -> Result<(), DecryptError> {
    let at = header.len();
    header.resize(at + len, 0);
    if read_full(input, &mut header[at..])? < len {
        return Err(DecryptError::Rejected);
    }
    Ok(())
}

/// Reads the rest of the header (the mode's `len` bytes and the nonce prefix), then the first
/// `TAG` bytes after it into `ahead`: an input cut off before a chunk's tag (a file or a pipe)
/// is turned away before any costly key derivation. The caller replays `ahead` in front of the
/// rest of the input.
fn header_rest(
    input: &mut impl Read,
    header: &mut Vec<u8>,
    len: usize,
    ahead: &mut [u8; TAG],
) -> Result<(), DecryptError> {
    header_part(input, header, len + NONCE_PREFIX)?;
    if read_full(input, ahead)? < TAG {
        return Err(DecryptError::Rejected);
    }
    Ok(())
}

/// Reads the header and derives the content key; returns them with the nonce prefix and the
/// first `TAG` bytes read after the header, which belong to the first chunk.
#[allow(clippy::type_complexity)]
fn open_header(
    input: &mut impl Read,
    keys: &Keys<'_>,
) -> Result<(Vec<u8>, LessSafeKey, [u8; NONCE_PREFIX], [u8; TAG]), DecryptError> {
    let mut ahead = [0u8; TAG];
    let mut header = Vec::with_capacity(MAGIC.len() + 2 + 1200);
    header.resize(MAGIC.len() + 1, 0);
    if read_full(input, &mut header)? < header.len() || &header[..MAGIC.len()] != MAGIC {
        return Err(not_a_backup());
    }
    let key = match header[MAGIC.len()] {
        FORMAT_1 => {
            let passphrase = keys.passphrase.ok_or(DecryptError::NeedsPassphrase)?;
            header_rest(input, &mut header, 4 + SALT, &mut ahead)?;
            let at = MAGIC.len() + 1;
            let iterations = u32::from_be_bytes(header[at..at + 4].try_into().expect("4 bytes"));
            // a damaged header can't make the key derivation take forever
            if !(1..=10_000_000).contains(&iterations) {
                return Err(DecryptError::Rejected);
            }
            pbkdf2_key(passphrase, &header[at + 4..at + 4 + SALT], iterations)
                .map_err(DecryptError::Other)?
        }
        FORMAT_2 => {
            header_part(input, &mut header, 1)?;
            match header[MAGIC.len() + 1] {
                MODE_PASSPHRASE => {
                    let passphrase = keys.passphrase.ok_or(DecryptError::NeedsPassphrase)?;
                    header_rest(input, &mut header, 4 + 4 + 1 + SALT, &mut ahead)?;
                    let at = MAGIC.len() + 2;
                    let memory =
                        u32::from_be_bytes(header[at..at + 4].try_into().expect("4 bytes"));
                    let passes =
                        u32::from_be_bytes(header[at + 4..at + 8].try_into().expect("4 bytes"));
                    let lanes = header[at + 8];
                    if !(8..=ARGON_MAX_MEMORY_KIB).contains(&memory)
                        || !(1..=ARGON_MAX_PASSES).contains(&passes)
                        || !(1..=ARGON_MAX_LANES).contains(&lanes)
                        || u64::from(memory) * u64::from(passes) > ARGON_MAX_WORK
                    {
                        return Err(DecryptError::Rejected);
                    }
                    argon2_key(
                        passphrase,
                        &header[at + 9..at + 9 + SALT],
                        memory,
                        passes,
                        lanes,
                    )
                    .map_err(|_| DecryptError::Rejected)?
                }
                MODE_RECIPIENT => {
                    let identity = keys.identity.ok_or(DecryptError::NeedsIdentity)?;
                    header_rest(
                        input,
                        &mut header,
                        FINGERPRINT + X25519_LEN + MLKEM_CIPHERTEXT,
                        &mut ahead,
                    )?;
                    let at = MAGIC.len() + 2;
                    let recipient = &identity.recipient;
                    if header[at..at + FINGERPRINT] != recipient.fingerprint() {
                        return Err(DecryptError::OtherIdentity);
                    }
                    let ephemeral = &header[at + FINGERPRINT..at + FINGERPRINT + X25519_LEN];
                    let ciphertext = &header[at + FINGERPRINT + X25519_LEN
                        ..at + FINGERPRINT + X25519_LEN + MLKEM_CIPHERTEXT];
                    let x25519_secret = agreement::agree(
                        &identity.x25519,
                        agreement::UnparsedPublicKey::new(&X25519, ephemeral),
                        DecryptError::Rejected,
                        |s| Ok(Zeroizing::new(s.to_vec())),
                    )?;
                    let mlkem_secret = identity
                        .mlkem
                        .decapsulate(ciphertext.into())
                        .map_err(|_| DecryptError::Rejected)?;
                    hybrid_key(mlkem_secret.as_ref(), &x25519_secret, ephemeral, recipient)
                        .map_err(DecryptError::Other)?
                }
                _ => return Err(newer()),
            }
        }
        _ => return Err(newer()),
    };
    let prefix = header[header.len() - NONCE_PREFIX..]
        .try_into()
        .expect("7 bytes");
    Ok((header, key, prefix, ahead))
}

/// Decrypts `src` (an encrypted backup) into `dst` (blocking). The archive is written to a new
/// file only its owner may read, next to `dst`, and moved to `dst` once all of it decrypted, so
/// `dst` is either the whole archive, private (even when a file was there before), or left as
/// it was.
pub fn decrypt_file(src: &Path, dst: &Path, keys: &Keys<'_>) -> Result<(), DecryptError> {
    decrypt_file_checked(src, dst, keys, file_security)
}

/// [`decrypt_file`], with `check` run on the new output file before anything is written to it.
fn decrypt_file_checked(
    src: &Path,
    dst: &Path,
    keys: &Keys<'_>,
    check: fn(&std::fs::File) -> std::io::Result<()>,
) -> Result<(), DecryptError> {
    // read, not measured, so a pipe (`<(...)`) is checked the same way as a file
    let mut input = BufReader::with_capacity((CHUNK + TAG) * 2, std::fs::File::open(src)?);
    let (header, key, prefix, ahead) = open_header(&mut input, keys)?;

    let (output, partial) = private_file_next_to(dst, check)?;
    let mut input = (&ahead[..]).chain(input);
    let result = decrypt_chunks(&mut input, output, &header, &key, &prefix)
        .and_then(|()| std::fs::rename(&partial, dst).map_err(DecryptError::from));
    if result.is_err() {
        // nothing of a backup that failed to decrypt is left behind to be used
        let _ = std::fs::remove_file(&partial);
    }
    result
}

/// Whether `file` can be kept its owner's only where it is: on Windows, a volume without file
/// security (FAT, exFAT) ignores the owner-only descriptor [`create_private`] gives it.
#[cfg(windows)]
fn file_security(file: &std::fs::File) -> std::io::Result<()> {
    require_file_security(file)
}

#[cfg(not(windows))]
fn file_security(_: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

/// A new file in `dst`'s directory that only its owner may read, and its path. `check` runs on
/// it before it is returned: if it fails, the file is removed, so no plaintext is written there.
fn private_file_next_to(
    dst: &Path,
    check: fn(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<(std::fs::File, std::path::PathBuf)> {
    let dir = match dst.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    loop {
        let mut tag = [0u8; 6];
        aws_lc_rs::rand::fill(&mut tag).map_err(|_| std::io::Error::other("no randomness"))?;
        let suffix: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        // short, whatever the length of `dst`'s name
        let partial = dir.join(format!(".slonbase-{suffix}.partial"));
        match create_private(&partial) {
            Ok(file) => {
                if let Err(e) = check(&file) {
                    drop(file);
                    let _ = std::fs::remove_file(&partial);
                    return Err(std::io::Error::other(format!(
                        "{}: {e}; decrypt to an NTFS or ReFS volume",
                        dir.display()
                    )));
                }
                return Ok((file, partial));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Creates `path` (it must not exist) readable and writable by its owner only, from the moment
/// it exists.
#[cfg(not(windows))]
pub(crate) fn create_private(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Creates `path` (it must not exist) with a security descriptor that grants access to its
/// owner only (`OWNER RIGHTS`) and inherits nothing from its folder, so no other account can
/// open it at any moment, not even while it is being created.
#[cfg(windows)]
pub(crate) fn create_private(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL};

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }
    // a protected DACL (`P`: nothing inherited) with one entry: full access for the owner
    let sddl = wide(std::ffi::OsStr::new("D:P(A;;FA;;;OW)"));
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated and outlives the call; `descriptor` receives a buffer
    // the system allocated, freed below with LocalFree
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if converted == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let name = wide(path.as_os_str());
    // SAFETY: every pointer is valid for the call; the handle is checked before it is owned
    // no sharing: nothing else can open it while it is being written
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    let error = std::io::Error::last_os_error();
    // SAFETY: `descriptor` came from the conversion above and is not used after this
    unsafe { LocalFree(descriptor) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(error);
    }
    // SAFETY: a valid handle that nothing else owns
    Ok(unsafe { std::fs::File::from_raw_handle(handle) })
}

/// Fails if `file` is on a volume that doesn't keep access control lists (FAT, exFAT), where
/// the descriptor [`create_private`] gives a file is ignored.
#[cfg(windows)]
pub(crate) fn require_file_security(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    // FILE_PERSISTENT_ACLS
    const PERSISTENT_ACLS: u32 = 0x8;
    let mut flags = 0u32;
    // SAFETY: the handle is open for the call; only the flags are asked for
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if flags & PERSISTENT_ACLS == 0 {
        return Err(std::io::Error::other("the volume has no file permissions"));
    }
    Ok(())
}

fn decrypt_chunks(
    input: &mut impl BufRead,
    output: std::fs::File,
    header: &[u8],
    key: &LessSafeKey,
    prefix: &[u8; NONCE_PREFIX],
) -> Result<(), DecryptError> {
    let mut output = std::io::BufWriter::new(output);
    let mut counter: u32 = 0;
    let mut sealed = vec![0u8; CHUNK + TAG];
    loop {
        let len = read_full(input, &mut sealed)?;
        let last = len < CHUNK + TAG || input.fill_buf()?.is_empty();
        if len < TAG {
            return Err(DecryptError::Rejected);
        }
        let plain = key
            .open_in_place(
                nonce(prefix, counter, last),
                Aad::from(header),
                &mut sealed[..len],
            )
            .map_err(|_| DecryptError::Rejected)?;
        output.write_all(plain)?;
        if last {
            break;
        }
        counter = counter.checked_add(1).ok_or(DecryptError::Rejected)?;
    }
    output.flush()?;
    Ok(())
}

/// Checks a configured passphrase.
pub fn check_key(passphrase: &str) -> Result<()> {
    if passphrase.chars().count() < MIN_KEY_LENGTH {
        bail!("the backup encryption key must be at least {MIN_KEY_LENGTH} characters");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = "correct horse battery";

    fn pass() -> Sealer {
        Sealer::Passphrase(Zeroizing::new(PASS.into()))
    }

    fn with_pass() -> Keys<'static> {
        Keys {
            passphrase: Some(PASS),
            identity: None,
        }
    }

    fn header_len(sealer: &Sealer) -> usize {
        MAGIC.len()
            + 2
            + match sealer {
                Sealer::Passphrase(_) => 4 + 4 + 1 + SALT,
                Sealer::Recipient(_) => FINGERPRINT + X25519_LEN + MLKEM_CIPHERTEXT,
            }
            + NONCE_PREFIX
    }

    fn roundtrip(size: usize, sealer: &Sealer, keys: &Keys<'_>) {
        let dir = tempfile::tempdir().unwrap();
        let (plain, sealed, opened) = (
            dir.path().join("plain"),
            dir.path().join("sealed"),
            dir.path().join("opened"),
        );
        let data: Vec<u8> = (0..size).map(|i| (i * 7 % 256) as u8).collect();
        std::fs::write(&plain, &data).unwrap();
        encrypt_file(&plain, &sealed, sealer).unwrap();
        assert!(is_encrypted(&sealed).unwrap());
        assert!(!is_encrypted(&plain).unwrap() || size == 0);
        let raw = std::fs::read(&sealed).unwrap();
        // a full last chunk is still the last one
        let chunks = size.div_ceil(CHUNK).max(1);
        assert_eq!(
            raw.len(),
            header_len(sealer) + size + chunks * TAG,
            "size {size}"
        );
        decrypt_file(&sealed, &opened, keys).unwrap();
        assert_eq!(std::fs::read(&opened).unwrap(), data, "size {size}");
    }

    #[test]
    fn recipients_no_agreement_works_with_are_refused() {
        let good = Identity::generate().unwrap().recipient().clone();
        // all zeros and the other small-order points of curve25519 (in their usual encodings)
        let mut small_order: Vec<[u8; 32]> = vec![[0; 32], {
            let mut one = [0; 32];
            one[0] = 1;
            one
        }];
        small_order.push(hex32(
            "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
        ));
        small_order.push(hex32(
            "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
        ));
        for x25519 in small_order {
            let bad = Recipient {
                x25519,
                mlkem: good.mlkem.clone(),
            };
            let err = Recipient::parse(&bad.to_string()).unwrap_err();
            assert!(format!("{err:#}").contains("X25519"), "{err:#}");
        }
        assert!(Recipient::parse(&good.to_string()).is_ok());
    }

    #[test]
    fn only_canonical_recipient_keys_are_read() {
        let good = Identity::generate().unwrap().recipient().clone();
        // the same point with the top bit set, and p itself (2^255 - 19, which is 0)
        let mut high = good.x25519;
        high[31] |= 0x80;
        let mut p = [0xff; 32];
        p[0] = 0xed;
        p[31] = 0x7f;
        for x25519 in [high, p] {
            let bad = Recipient {
                x25519,
                mlkem: good.mlkem.clone(),
            };
            let err = Recipient::parse(&bad.to_string()).unwrap_err();
            assert!(format!("{err:#}").contains("canonical"), "{err:#}");
        }
        // just below p is canonical
        let mut below = p;
        below[0] = 0xec;
        assert!(is_canonical_x25519(&below));
        assert!(is_canonical_x25519(&good.x25519));
    }

    fn hex32(hex: &str) -> [u8; 32] {
        let bytes: Vec<u8> = (0..32)
            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
            .collect();
        bytes.try_into().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn decrypted_output_is_private_even_over_an_existing_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (plain, sealed, out) = (
            dir.path().join("plain"),
            dir.path().join("sealed"),
            dir.path().join("out"),
        );
        std::fs::write(&plain, b"secret records").unwrap();
        encrypt_file(&plain, &sealed, &pass()).unwrap();
        std::fs::write(&out, b"old").unwrap();
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o644)).unwrap();
        decrypt_file(&sealed, &out, &with_pass()).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"secret records");
        let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // a failure after some of it decrypted leaves an existing file as it was, and nothing
        // partial next to it
        let data: Vec<u8> = (0..CHUNK * 2 + 5).map(|i| (i % 251) as u8).collect();
        std::fs::write(&plain, &data).unwrap();
        encrypt_file(&plain, &sealed, &pass()).unwrap();
        let mut bytes = std::fs::read(&sealed).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&sealed, bytes).unwrap();
        assert!(matches!(
            decrypt_file(&sealed, &out, &with_pass()),
            Err(DecryptError::Rejected)
        ));
        assert_eq!(std::fs::read(&out).unwrap(), b"secret records");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    /// On Windows the decrypted archive is its owner's only too, inheriting nothing from its
    /// folder, even over an existing file.
    /// The check that turns away volumes without file security passes on one that has it.
    #[cfg(windows)]
    #[test]
    fn file_security_is_found_on_ntfs() {
        let dir = tempfile::tempdir().unwrap();
        let file = create_private(&dir.path().join("f")).unwrap();
        require_file_security(&file).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn decrypted_output_is_its_owners_only_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let (plain, sealed, out) = (
            dir.path().join("plain"),
            dir.path().join("sealed"),
            dir.path().join("out"),
        );
        std::fs::write(&plain, b"secret records").unwrap();
        encrypt_file(&plain, &sealed, &pass()).unwrap();
        std::fs::write(&out, b"old").unwrap();
        decrypt_file(&sealed, &out, &with_pass()).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"secret records");
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let listed = std::process::Command::new(
            std::path::Path::new(&system)
                .join("System32")
                .join("icacls.exe"),
        )
        .arg(&out)
        .output()
        .unwrap();
        let acl = String::from_utf8_lossy(&listed.stdout).replace(&out.display().to_string(), "");
        assert!(acl.contains("OWNER RIGHTS"), "{acl}");
        for other in ["Users", "Everyone", "Administrators", "SYSTEM", "(I)"] {
            assert!(!acl.contains(other), "{other} in {acl}");
        }
    }

    /// A volume that can't keep the output private (its check fails) gets nothing: an error,
    /// an existing file left as it was, and no partial file.
    #[test]
    fn nothing_is_decrypted_where_the_output_cant_be_private() {
        let dir = tempfile::tempdir().unwrap();
        let (plain, sealed, out) = (
            dir.path().join("plain"),
            dir.path().join("sealed"),
            dir.path().join("out"),
        );
        std::fs::write(&plain, b"secret records").unwrap();
        encrypt_file(&plain, &sealed, &pass()).unwrap();
        std::fs::write(&out, b"old").unwrap();
        fn no_security(_: &std::fs::File) -> std::io::Result<()> {
            Err(std::io::Error::other("the volume has no file permissions"))
        }
        let err = decrypt_file_checked(&sealed, &out, &with_pass(), no_security).unwrap_err();
        assert!(err.to_string().contains("no file permissions"), "{err}");
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["out", "plain", "sealed"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_backup_can_be_decrypted_from_a_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let (plain, sealed, fifo, out) = (
            dir.path().join("plain"),
            dir.path().join("sealed"),
            dir.path().join("fifo"),
            dir.path().join("out"),
        );
        let data: Vec<u8> = (0..CHUNK * 2 + 5).map(|i| (i % 251) as u8).collect();
        std::fs::write(&plain, &data).unwrap();
        encrypt_file(&plain, &sealed, &pass()).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let writer = {
            let (sealed, fifo) = (sealed.clone(), fifo.clone());
            std::thread::spawn(move || std::fs::write(&fifo, std::fs::read(&sealed).unwrap()))
        };
        decrypt_file(&fifo, &out, &with_pass()).unwrap();
        writer.join().unwrap().unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), data);
    }

    /// A pipe cut off before the first tag is turned away before any key work: even an identity
    /// the backup isn't for gets `Rejected`, which is checked before the fingerprint.
    #[cfg(unix)]
    #[test]
    fn a_cut_off_pipe_is_refused_before_the_key_is_derived() {
        let dir = tempfile::tempdir().unwrap();
        let (plain, sealed, out) = (
            dir.path().join("plain"),
            dir.path().join("sealed"),
            dir.path().join("out"),
        );
        let identity = Identity::generate().unwrap();
        let other = Identity::generate().unwrap();
        std::fs::write(&plain, b"some data").unwrap();
        encrypt_file(
            &plain,
            &sealed,
            &Sealer::Recipient(identity.recipient().clone()),
        )
        .unwrap();
        let bytes = std::fs::read(&sealed).unwrap();
        let header = header_len(&Sealer::Recipient(identity.recipient().clone()));
        for (n, cut) in [header, header + TAG - 1].into_iter().enumerate() {
            for who in [&identity, &other] {
                let fifo = dir
                    .path()
                    .join(format!("fifo{n}{}", std::ptr::eq(who, &other)));
                assert!(
                    std::process::Command::new("mkfifo")
                        .arg(&fifo)
                        .status()
                        .unwrap()
                        .success()
                );
                let writer = {
                    let (part, fifo) = (bytes[..cut].to_vec(), fifo.clone());
                    std::thread::spawn(move || std::fs::write(&fifo, part))
                };
                let keys = Keys {
                    passphrase: None,
                    identity: Some(who),
                };
                assert!(matches!(
                    decrypt_file(&fifo, &out, &keys),
                    Err(DecryptError::Rejected)
                ));
                writer.join().unwrap().unwrap();
                assert!(!out.exists());
            }
        }
    }

    #[test]
    fn roundtrips() {
        let identity = Identity::generate().unwrap();
        let to_key = Sealer::Recipient(identity.recipient().clone());
        let with_identity = Keys {
            passphrase: None,
            identity: Some(&identity),
        };
        for size in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK, 3 * CHUNK + 17] {
            roundtrip(size, &pass(), &with_pass());
            roundtrip(size, &to_key, &with_identity);
        }
    }

    #[test]
    fn keys_roundtrip_as_text() {
        let identity = Identity::generate().unwrap();
        let file = identity.to_file().unwrap();
        let again = Identity::parse(&file).unwrap();
        assert_eq!(again.recipient(), identity.recipient());
        let text = identity.recipient().to_string();
        assert!(text.starts_with(RECIPIENT_PREFIX));
        assert!(file.contains(&text), "the file names its recipient");
        assert_eq!(&Recipient::parse(&text).unwrap(), identity.recipient());
        // a typo is caught by the checksum
        let mut typo = text.clone().into_bytes();
        let at = typo.len() / 2;
        typo[at] = if typo[at] == b'A' { b'B' } else { b'A' };
        assert!(Recipient::parse(std::str::from_utf8(&typo).unwrap()).is_err());
        assert!(Recipient::parse("age1qyqszqgpqyqszqgpqyqszqgpqyqszqgp").is_err());
        assert!(Identity::parse(&text).is_err());
        assert!(Identity::parse("# nothing here\n").is_err());
    }

    /// Backups written before 2.7.3 (format 1, PBKDF2) still decrypt.
    #[test]
    fn reads_format_1() {
        let dir = tempfile::tempdir().unwrap();
        let (sealed, out) = (dir.path().join("sealed"), dir.path().join("out"));
        let data = b"an old backup".repeat(100);
        let iterations: u32 = 1_000;
        let salt = [7u8; SALT];
        let prefix = [9u8; NONCE_PREFIX];
        let mut header = MAGIC.to_vec();
        header.push(FORMAT_1);
        header.extend_from_slice(&iterations.to_be_bytes());
        header.extend_from_slice(&salt);
        header.extend_from_slice(&prefix);
        let key = pbkdf2_key(PASS, &salt, iterations).unwrap();
        let mut body = data.clone();
        key.seal_in_place_append_tag(nonce(&prefix, 0, true), Aad::from(&header), &mut body)
            .unwrap();
        std::fs::write(&sealed, [header, body].concat()).unwrap();
        assert_eq!(file_kind(&sealed).unwrap(), Some(Kind::Passphrase));
        decrypt_file(&sealed, &out, &with_pass()).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), data);
        assert!(matches!(
            decrypt_file(&sealed, &out, &Keys::default()),
            Err(DecryptError::NeedsPassphrase)
        ));
    }

    #[test]
    fn needs_the_right_key() {
        let dir = tempfile::tempdir().unwrap();
        let (plain, sealed, out) = (
            dir.path().join("plain"),
            dir.path().join("sealed"),
            dir.path().join("out"),
        );
        std::fs::write(&plain, b"records").unwrap();
        let identity = Identity::generate().unwrap();
        let other = Identity::generate().unwrap();
        encrypt_file(
            &plain,
            &sealed,
            &Sealer::Recipient(identity.recipient().clone()),
        )
        .unwrap();
        assert_eq!(file_kind(&sealed).unwrap(), Some(Kind::Recipient));
        assert!(matches!(
            decrypt_file(&sealed, &out, &with_pass()),
            Err(DecryptError::NeedsIdentity)
        ));
        let wrong = Keys {
            passphrase: None,
            identity: Some(&other),
        };
        assert!(matches!(
            decrypt_file(&sealed, &out, &wrong),
            Err(DecryptError::OtherIdentity)
        ));
        // the recipient's own fingerprint on another key's ciphertext still fails
        let mut raw = std::fs::read(&sealed).unwrap();
        raw[MAGIC.len() + 2..MAGIC.len() + 2 + FINGERPRINT]
            .copy_from_slice(&other.recipient().fingerprint());
        std::fs::write(&sealed, &raw).unwrap();
        assert!(matches!(
            decrypt_file(&sealed, &out, &wrong),
            Err(DecryptError::Rejected)
        ));
        encrypt_file(&plain, &sealed, &pass()).unwrap();
        assert_eq!(file_kind(&sealed).unwrap(), Some(Kind::Passphrase));
        assert!(matches!(
            decrypt_file(&sealed, &out, &Keys::default()),
            Err(DecryptError::NeedsPassphrase)
        ));
    }

    #[test]
    fn cut_off_headers_are_rejected_before_the_key_derivation() {
        let identity = Identity::generate().unwrap();
        for sealer in [pass(), Sealer::Recipient(identity.recipient().clone())] {
            let dir = tempfile::tempdir().unwrap();
            let (plain, sealed, out) = (
                dir.path().join("plain"),
                dir.path().join("sealed"),
                dir.path().join("out"),
            );
            std::fs::write(&plain, b"").unwrap();
            encrypt_file(&plain, &sealed, &sealer).unwrap();
            let raw = std::fs::read(&sealed).unwrap();
            let header = header_len(&sealer);
            // an empty archive is still a header and one chunk (its tag)
            assert_eq!(raw.len(), header + TAG);
            let keys = Keys {
                passphrase: Some(PASS),
                identity: Some(&identity),
            };
            decrypt_file(&sealed, &out, &keys).unwrap();
            if let Sealer::Recipient(_) = sealer {
                assert!(recipient_envelope(&sealed).unwrap());
                std::fs::write(&sealed, &raw[..raw.len() - 1]).unwrap();
                assert!(!recipient_envelope(&sealed).unwrap());
                let mut zero = raw.clone();
                let at = MAGIC.len() + 2 + FINGERPRINT;
                zero[at..at + X25519_LEN].fill(0);
                std::fs::write(&sealed, &zero).unwrap();
                assert!(!recipient_envelope(&sealed).unwrap());
                let mut stub = MAGIC.to_vec();
                stub.extend_from_slice(&[FORMAT_2, MODE_RECIPIENT]);
                std::fs::write(&sealed, &stub).unwrap();
                assert!(!recipient_envelope(&sealed).unwrap());
            }
            for cut in [header - NONCE_PREFIX, header, header + 1, header + TAG - 1] {
                std::fs::write(&sealed, &raw[..cut]).unwrap();
                assert!(matches!(
                    decrypt_file(&sealed, &out, &keys),
                    Err(DecryptError::Rejected)
                ));
            }
        }
    }

    #[test]
    fn rejects_wrong_keys_and_tampering() {
        let identity = Identity::generate().unwrap();
        for sealer in [pass(), Sealer::Recipient(identity.recipient().clone())] {
            let keys = Keys {
                passphrase: Some(PASS),
                identity: Some(&identity),
            };
            let dir = tempfile::tempdir().unwrap();
            let (plain, sealed, out) = (
                dir.path().join("plain"),
                dir.path().join("sealed"),
                dir.path().join("out"),
            );
            let data: Vec<u8> = (0..(2 * CHUNK + 100)).map(|i| (i % 256) as u8).collect();
            std::fs::write(&plain, &data).unwrap();
            encrypt_file(&plain, &sealed, &sealer).unwrap();
            if let Sealer::Passphrase(_) = sealer {
                assert!(matches!(
                    decrypt_file(
                        &sealed,
                        &out,
                        &Keys {
                            passphrase: Some("wrong horse battery"),
                            identity: None
                        }
                    ),
                    Err(DecryptError::Rejected)
                ));
            }
            let header = header_len(&sealer);
            let raw = std::fs::read(&sealed).unwrap();
            let chunk = CHUNK + TAG;
            let mut flipped = raw.clone();
            flipped[header + 10] ^= 1;
            let mut changed = raw.clone();
            changed[header - 1] ^= 1;
            let mut key_part = raw.clone();
            key_part[header - NONCE_PREFIX - 5] ^= 1; // the salt, or the ML-KEM ciphertext
            let truncated = raw[..header + 2 * chunk].to_vec(); // the last chunk dropped
            let mut swapped = raw[..header].to_vec();
            swapped.extend_from_slice(&raw[header + chunk..header + 2 * chunk]);
            swapped.extend_from_slice(&raw[header..header + chunk]);
            swapped.extend_from_slice(&raw[header + 2 * chunk..]);
            let cut_header = raw[..header - 3].to_vec();
            for (what, bytes) in [
                ("flipped", flipped),
                ("header", changed),
                ("key part", key_part),
                ("truncated", truncated),
                ("swapped", swapped),
                ("cut header", cut_header),
            ] {
                std::fs::write(&sealed, bytes).unwrap();
                assert!(
                    matches!(
                        decrypt_file(&sealed, &out, &keys),
                        Err(DecryptError::Rejected)
                    ),
                    "{what} ({sealer:?})"
                );
            }
            // a hostile Argon2 cost is refused before any work
            if let Sealer::Passphrase(_) = sealer {
                let mut costly = raw.clone();
                costly[MAGIC.len() + 2..MAGIC.len() + 6].copy_from_slice(&u32::MAX.to_be_bytes());
                std::fs::write(&sealed, costly).unwrap();
                assert!(matches!(
                    decrypt_file(&sealed, &out, &keys),
                    Err(DecryptError::Rejected)
                ));
                // each cost within its cap, but too much work in all
                let mut costly = raw.clone();
                let at = MAGIC.len() + 2;
                costly[at..at + 4].copy_from_slice(&ARGON_MAX_MEMORY_KIB.to_be_bytes());
                costly[at + 4..at + 8].copy_from_slice(&ARGON_MAX_PASSES.to_be_bytes());
                std::fs::write(&sealed, costly).unwrap();
                assert!(matches!(
                    decrypt_file(&sealed, &out, &keys),
                    Err(DecryptError::Rejected)
                ));
            }
            std::fs::write(&sealed, b"PK\x03\x04 a zip").unwrap();
            assert!(!is_encrypted(&sealed).unwrap());
            assert!(matches!(
                decrypt_file(&sealed, &out, &keys),
                Err(DecryptError::Unsupported(_))
            ));
            // the magic alone isn't an encrypted backup
            assert_eq!(kind(MAGIC), None);
            // newer formats and modes are refused as such, not as a failure
            for newer in [&[9u8, 1][..], &[FORMAT_2, 9]] {
                let mut file = MAGIC.to_vec();
                file.extend_from_slice(newer);
                file.resize(2000, 1);
                std::fs::write(&sealed, file).unwrap();
                assert!(matches!(
                    decrypt_file(&sealed, &out, &keys),
                    Err(DecryptError::Unsupported(_))
                ));
            }
        }
        assert!(check_key("short").is_err());
        assert!(check_key("long enough key").is_ok());
    }
}
