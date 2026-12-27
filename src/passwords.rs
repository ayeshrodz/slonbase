//! Password hashes: bcrypt (PocketBase's format, the default) and, when asked for with
//! `security.password_hash = "argon2id"` (or the hardened profile), Argon2id.
//!
//! Both are always verified, whichever creates new hashes, so a user imported from PocketBase
//! (bcrypt) signs in as before, and a successful sign-in with a hash older than the setting
//! stores it again under the setting (see [`needs_rehash`]), without touching anything else of
//! the record (its tokens stay valid).
//!
//! Argon2id hashes are PHC strings, `$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>`, with
//! OWASP's cost by default (19 MiB, 2 passes, 1 lane). The cost a stored hash asks for is capped
//! (a hash could have been written by someone with access to the database), and a hash over the
//! cap doesn't verify.
//!
//! What stays on bcrypt: one-time passwords (short-lived and attempt-limited).
//!
//! Computing a hash of either kind takes CPU time, and Argon2id memory too, so at most as many
//! are computed at once as the machine has CPUs, one-time passwords' included: a burst of
//! sign-ins waits for its turns, and leaves the rest of the server its share. A request that has
//! waited [`MAX_WAIT`] is answered that the server is busy ([`Busy`]). One turn more is for
//! superusers' sign-ins alone, so that other accounts' don't keep them out. Anyone can call that
//! sign-in too, so a flood aimed at it takes this turn as well: against that there are the rate
//! limits, the lock-out and `superuserIPs`.
//!
//! A turn is not held across a wait for a database connection or a row lock: what holds those
//! may be waiting for a turn.

use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::{GeneralPurpose, NO_PAD, STANDARD_NO_PAD as B64};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinError;
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::config::{PasswordHash, SecurityConfig};

const SALT_LEN: usize = 16;
const OUTPUT_LEN: usize = 32;
/// What a stored hash may ask for (see the module's documentation).
const MAX_MEMORY_KIB: u32 = 256 * 1024;
const MAX_PASSES: u32 = 10;
const MAX_LANES: u32 = 16;
/// Argon2 needs at least this much memory (8 blocks of 1 KiB) for each lane.
const MIN_KIB_PER_LANE: u32 = 8;
/// Memory times passes, in KiB: 1 GiB-passes.
pub(crate) const MAX_WORK_KIB: u64 = 1024 * 1024;

/// Argon2id's cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cost {
    pub memory_kib: u32,
    pub passes: u32,
    pub lanes: u32,
}

impl Default for Cost {
    fn default() -> Self {
        Self {
            memory_kib: 19 * 1024,
            passes: 2,
            lanes: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub algorithm: PasswordHash,
    pub cost: Cost,
}

static POLICY: RwLock<Policy> = RwLock::new(Policy {
    algorithm: PasswordHash::Bcrypt,
    cost: Cost {
        memory_kib: 19 * 1024,
        passes: 2,
        lanes: 1,
    },
});

/// Makes `security`'s choice the one of the hashes made from now on. A cost that `verify`
/// would refuse (the configuration file's checks keep it from getting here, but a program
/// embedding slonbase can pass anything) is brought down to the most that it accepts, so what
/// is written is always read back.
pub fn configure(security: &SecurityConfig) {
    let (memory_kib, passes, lanes) = security.argon2_params();
    let mut cost = Cost {
        memory_kib,
        passes,
        lanes,
    };
    if !cost.acceptable() {
        let asked = cost;
        cost.lanes = cost.lanes.clamp(1, MAX_LANES);
        cost.memory_kib = cost
            .memory_kib
            .clamp(MIN_KIB_PER_LANE * cost.lanes, MAX_MEMORY_KIB);
        let passes_for_memory =
            u32::try_from(MAX_WORK_KIB / u64::from(cost.memory_kib)).unwrap_or(MAX_PASSES);
        cost.passes = cost
            .passes
            .clamp(1, MAX_PASSES)
            .min(passes_for_memory.max(1));
        tracing::warn!(
            "the Argon2id cost {asked:?} is more than this version verifies; using {cost:?}"
        );
    }
    *POLICY.write().unwrap_or_else(|e| e.into_inner()) = Policy {
        algorithm: security.password_hash(),
        cost,
    };
}

/// Background rehashes (see `records::auth_api`) scheduled and finished so far, for tests that
/// have to wait for them, or show that none was scheduled.
pub static REHASHES_STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static REHASHES_FINISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn policy() -> Policy {
    *POLICY.read().unwrap_or_else(|e| e.into_inner())
}

/// How long a request waits for its turn to compute a hash.
pub const MAX_WAIT: Duration = Duration::from_secs(5);

/// The turns: one for each CPU.
static GATE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(turns())));

/// The turn that only superusers' sign-ins take.
static SUPERUSER_GATE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// The one-time passwords that are being made or wait to be: see [`code_slot`].
static CODES: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(code_slots())));

fn turns() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    cpus.clamp(1, 32)
}

fn code_slots() -> usize {
    turns() * 8
}

tokio::task_local! {
    /// What is left to wait for turns, where several share one wait.
    static WAIT_LEFT: SharedWait;
}

/// One wait for turns that several hashes share: what is left of it.
#[derive(Clone)]
pub(crate) struct SharedWait(Arc<Mutex<Duration>>);

/// Runs `work`, whose waits for turns come to `most` together: for a request that hashes
/// several passwords, one after another, while it holds a transaction.
pub(crate) async fn sharing_one_wait<F: Future>(most: Duration, work: F) -> F::Output {
    let wait = SharedWait(Arc::new(Mutex::new(most.min(MAX_WAIT))));
    WAIT_LEFT.scope(wait, work).await
}

/// The wait the caller shares, to hand to a part of its work that runs in another task.
pub(crate) fn shared_wait() -> Option<SharedWait> {
    WAIT_LEFT.try_with(Clone::clone).ok()
}

/// Runs `work` as a part of what shares `wait`.
pub(crate) async fn waiting_with<F: Future>(wait: Option<SharedWait>, work: F) -> F::Output {
    match wait {
        Some(wait) => WAIT_LEFT.scope(wait, work).await,
        None => work.await,
    }
}

/// No turn came free in time. Nothing was computed, so it says nothing about the password or
/// whether the account exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The server is busy. Try again shortly.")]
pub struct Busy;

/// Why a password wasn't checked, which must not count as a wrong one.
#[derive(Debug, thiserror::Error)]
pub enum Unchecked {
    #[error("{0}")]
    Busy(#[from] Busy),
    #[error("the password check failed: {0}")]
    Failed(#[from] JoinError),
}

/// A turn to compute one hash.
pub struct Turn {
    /// Held until the turn is dropped.
    _permit: OwnedSemaphorePermit,
}

impl Turn {
    /// Runs `compute` off the async threads. The turn goes with it, so a caller that gives up
    /// waiting doesn't free a place for another computation while this one still runs.
    async fn run<T: Send + 'static>(
        self,
        compute: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, JoinError> {
        tokio::task::spawn_blocking(move || {
            let _turn = self;
            compute()
        })
        .await
    }

    /// Checks a password against a stored hash of either kind.
    pub async fn verify(self, plain: String, hash: String) -> Result<bool, Unchecked> {
        let valid = self
            .run(move || {
                if hash.starts_with(ARGON2ID) {
                    argon2id_verify(plain.as_bytes(), &hash)
                } else {
                    !hash.starts_with(ARGON2) && bcrypt::verify(plain, &hash).unwrap_or(false)
                }
            })
            .await?;
        Ok(valid)
    }
}

/// Waits for what `acquire` gives, at most `wait`.
async fn within<T>(
    wait: Duration,
    acquire: impl Future<Output = Result<T, tokio::sync::AcquireError>>,
) -> Result<T, Busy> {
    match tokio::time::timeout(wait, acquire).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(Busy),
    }
}

/// Waits for a turn of `gate`, at most `wait`.
async fn turn_within(gate: &Arc<Semaphore>, wait: Duration) -> Result<Turn, Busy> {
    let _permit = within(wait, gate.clone().acquire_owned()).await?;
    Ok(Turn { _permit })
}

/// A turn of the shared gate or, for a superuser's sign-in, of theirs: whichever comes first.
async fn next_turn(superuser: bool) -> Result<Turn, Busy> {
    let shared = shared_wait();
    let left = |wait: &SharedWait| *wait.0.lock().unwrap_or_else(|e| e.into_inner());
    let wait = shared.as_ref().map_or(MAX_WAIT, left);
    let started = Instant::now();
    let turn = if superuser {
        let either = async {
            tokio::select! {
                biased;
                permit = SUPERUSER_GATE.clone().acquire_owned() => permit,
                permit = GATE.clone().acquire_owned() => permit,
            }
        };
        within(wait, either).await.map(|_permit| Turn { _permit })
    } else {
        turn_within(&GATE, wait).await
    };
    if let Some(shared) = shared {
        let mut left = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        *left = left.saturating_sub(started.elapsed());
    }
    turn
}

/// A turn to check a password or a code, `superuser` for a superuser's: [`Busy`] after
/// [`MAX_WAIT`], or as soon as the client leaves, when nothing has been done for it yet.
pub async fn turn(superuser: bool) -> Result<Turn, Busy> {
    crate::detach::while_client_waits(next_turn(superuser))
        .await
        .unwrap_or(Err(Busy))
}

/// A place among the one-time passwords to be made, held until this one is.
pub struct CodeSlot {
    _permit: OwnedSemaphorePermit,
}

/// A place for one more one-time password, which is made after its request is answered. There
/// are only so many, so that they don't pile up ahead of sign-ins, or hold up a stop: [`Busy`]
/// when none is free within [`MAX_WAIT`].
pub async fn code_slot() -> Result<CodeSlot, Busy> {
    let _permit =
        crate::detach::while_client_waits(within(MAX_WAIT, CODES.clone().acquire_owned()))
            .await
            .unwrap_or(Err(Busy))?;
    Ok(CodeSlot { _permit })
}

async fn all_of(gate: &Arc<Semaphore>, permits: usize) -> OwnedSemaphorePermit {
    let permits = u32::try_from(permits).expect("a few hundred at most");
    let all = gate.clone().acquire_many_owned(permits).await;
    all.expect("the gate stays open")
}

/// Takes every turn until the answer is dropped, for tests of what requests get when none is
/// free.
pub async fn occupy() -> Vec<OwnedSemaphorePermit> {
    vec![
        all_of(&SUPERUSER_GATE, 1).await,
        all_of(&GATE, turns()).await,
    ]
}

/// [`occupy`], leaving the superusers' turn free.
pub async fn occupy_shared() -> OwnedSemaphorePermit {
    all_of(&GATE, turns()).await
}

/// The places free for a one-time password, for tests.
pub fn free_code_slots() -> usize {
    CODES.available_permits()
}

/// Takes every place for a one-time password, for tests.
pub async fn occupy_code_slots() -> OwnedSemaphorePermit {
    all_of(&CODES, code_slots()).await
}

const ARGON2: &str = "$argon2";
const ARGON2ID: &str = "$argon2id$";

/// Hashes a password (off the async threads) as the configuration says; `bcrypt_cost` is the
/// cost when it is bcrypt. Fails with [`Busy`] when no turn comes free in time.
pub async fn hash(plain: String, bcrypt_cost: u32) -> Result<String> {
    // (a write that has begun is not given up because its client left, so this isn't `turn`)
    let turn = next_turn(false).await?;
    let policy = policy();
    turn.run(move || match policy.algorithm {
        PasswordHash::Bcrypt => Ok(bcrypt::hash(plain, bcrypt_cost)?),
        PasswordHash::Argon2id => argon2id_hash(plain.as_bytes(), policy.cost),
    })
    .await?
}

/// Hashes a one-time password, with bcrypt whatever the configuration says. It waits for its
/// turn as long as that takes: it is for work nobody is waiting on an answer for, where a code
/// that was promised must still be made (see [`code_slot`], which bounds how many wait).
pub async fn hash_otp(plain: String, cost: u32) -> Result<String> {
    let turn = Turn {
        _permit: GATE.clone().acquire_owned().await?,
    };
    Ok(turn.run(move || bcrypt::hash(plain, cost)).await??)
}

/// Checks a password against a stored hash of either kind (off the async threads).
pub async fn verify(plain: String, hash: String) -> Result<bool, Unchecked> {
    check(plain, hash, false).await
}

/// [`verify`] for a superuser's password, which has a turn of its own too.
pub async fn verify_superuser(plain: String, hash: String) -> Result<bool, Unchecked> {
    check(plain, hash, true).await
}

async fn check(plain: String, hash: String, superuser: bool) -> Result<bool, Unchecked> {
    // nothing to compute: no password, or a kind of Argon2 that isn't read
    if hash.is_empty() || (hash.starts_with(ARGON2) && !hash.starts_with(ARGON2ID)) {
        return Ok(false);
    }
    turn(superuser).await?.verify(plain, hash).await
}

/// Whether a hash that just verified should be stored again: the configuration asks for Argon2id
/// and the hash is bcrypt, or Argon2id with less memory or fewer passes. (Nothing is ever
/// turned back into bcrypt: turning the setting off leaves the hashes it made alone.)
pub fn needs_rehash(hash: &str) -> bool {
    let policy = policy();
    if policy.algorithm != PasswordHash::Argon2id {
        return false;
    }
    if !hash.starts_with(ARGON2ID) {
        // bcrypt (an argon2i or argon2d hash doesn't verify at all)
        return !hash.starts_with(ARGON2) && !hash.is_empty();
    }
    parse(hash).is_some_and(|p| {
        p.cost.memory_kib < policy.cost.memory_kib || p.cost.passes < policy.cost.passes
    })
}

/// A hash to compare against when nothing matched, so that an unknown identity takes as long to
/// reject as a wrong password does (for the algorithm in use now; an account whose hash is
/// older than the setting takes as long as its own). It is the hash of no password: random
/// bytes in the form of a hash of this cost, so making it computes nothing.
pub fn dummy_hash(bcrypt_cost: u32) -> String {
    let policy = policy();
    let mut random = [0u8; 16 + OUTPUT_LEN];
    SystemRandom::new()
        .fill(&mut random)
        .expect("the system's random number generator");
    let (salt, out) = random.split_at(16);
    match policy.algorithm {
        PasswordHash::Bcrypt => {
            let b64 = GeneralPurpose::new(&base64::alphabet::BCRYPT, NO_PAD);
            format!(
                "$2b${:02}${}{}",
                bcrypt_cost.clamp(4, 31),
                b64.encode(salt),
                // bcrypt's digest is 23 bytes
                b64.encode(&out[..23])
            )
        }
        PasswordHash::Argon2id => phc(policy.cost, salt, out),
    }
}

impl Cost {
    /// Whether a hash of this cost is one `verify` accepts (and `hash` writes).
    fn acceptable(self) -> bool {
        (1..=MAX_LANES).contains(&self.lanes)
            && (MIN_KIB_PER_LANE * self.lanes..=MAX_MEMORY_KIB).contains(&self.memory_kib)
            && (1..=MAX_PASSES).contains(&self.passes)
            && u64::from(self.memory_kib) * u64::from(self.passes) <= MAX_WORK_KIB
    }
}

fn argon2_raw(plain: &[u8], salt: &[u8], cost: Cost, len: usize) -> Result<Vec<u8>> {
    let params = argon2::Params::new(cost.memory_kib, cost.passes, cost.lanes, Some(len))
        .map_err(|e| anyhow!("argon2 parameters: {e}"))?;
    let argon = argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        params.clone(),
    );
    let mut memory = Zeroizing::new(vec![argon2::Block::default(); params.block_count()]);
    let mut out = vec![0u8; len];
    argon
        .hash_password_into_with_memory(plain, salt, &mut out, &mut **memory)
        .map_err(|e| anyhow!("argon2: {e}"))?;
    Ok(out)
}

fn argon2id_hash(plain: &[u8], cost: Cost) -> Result<String> {
    // Never write what `verify` would refuse, whoever configured the cost.
    if !cost.acceptable() {
        bail!("the Argon2id cost is more than this version verifies");
    }
    let mut salt = [0u8; SALT_LEN];
    SystemRandom::new()
        .fill(&mut salt)
        .map_err(|_| anyhow!("the system's random number generator failed"))?;
    let out = argon2_raw(plain, &salt, cost, OUTPUT_LEN)?;
    Ok(phc(cost, &salt, &out))
}

/// An Argon2id hash as it is stored.
fn phc(cost: Cost, salt: &[u8], out: &[u8]) -> String {
    format!(
        "$argon2id$v=19$m={},t={},p={}${}${}",
        cost.memory_kib,
        cost.passes,
        cost.lanes,
        B64.encode(salt),
        B64.encode(out)
    )
}

struct Parsed {
    cost: Cost,
    salt: Vec<u8>,
    hash: Vec<u8>,
}

/// Reads a PHC string of Argon2id (version 19), refusing a cost over the caps.
fn parse(hash: &str) -> Option<Parsed> {
    let mut parts = hash.split('$');
    if !parts.next()?.is_empty() || parts.next()? != "argon2id" || parts.next()? != "v=19" {
        return None;
    }
    let (mut memory_kib, mut passes, mut lanes) = (None, None, None);
    for pair in parts.next()?.split(',') {
        let (name, value) = pair.split_once('=')?;
        let value: u32 = value.parse().ok()?;
        match name {
            "m" => memory_kib = Some(value),
            "t" => passes = Some(value),
            "p" => lanes = Some(value),
            _ => return None,
        }
    }
    let cost = Cost {
        memory_kib: memory_kib?,
        passes: passes?,
        lanes: lanes?,
    };
    let salt = B64.decode(parts.next()?).ok()?;
    let out = B64.decode(parts.next()?).ok()?;
    if parts.next().is_some()
        || !cost.acceptable()
        || !(8..=64).contains(&salt.len())
        || !(16..=64).contains(&out.len())
    {
        return None;
    }
    Some(Parsed {
        cost,
        salt,
        hash: out,
    })
}

fn argon2id_verify(plain: &[u8], hash: &str) -> bool {
    let Some(parsed) = parse(hash) else {
        return false;
    };
    let Ok(out) = argon2_raw(plain, &parsed.salt, parsed.cost, parsed.hash.len()) else {
        return false;
    };
    out.len() == parsed.hash.len()
        && out
            .iter()
            .zip(&parsed.hash)
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHEAP: Cost = Cost {
        memory_kib: 64,
        passes: 1,
        lanes: 1,
    };

    #[test]
    fn the_cost_written_is_the_cost_verified() {
        let cost = |memory_mib: u32, passes| Cost {
            memory_kib: memory_mib * 1024,
            passes,
            lanes: 1,
        };
        // the boundary: 256 MiB for 4 passes, but not for 5 (or 512 MiB for 2)
        assert!(cost(256, 4).acceptable());
        assert!(!cost(256, 5).acceptable());
        assert!(!cost(257, 1).acceptable());
        assert!(cost(100, 10).acceptable());
        assert!(!cost(120, 10).acceptable());
        // a cost configured past it (by an embedder, say) writes nothing, rather than a hash
        // that wouldn't verify; the check comes before the memory is allocated
        assert!(argon2id_hash(b"x", cost(256, 5)).is_err());
        assert!(argon2id_hash(b"x", cost(0, 1)).is_err());
        // Argon2 itself needs 8 KiB for each lane
        let kib = |memory_kib, lanes| Cost {
            memory_kib,
            passes: 1,
            lanes,
        };
        assert!(kib(8, 1).acceptable());
        assert!(!kib(7, 1).acceptable());
        assert!(kib(128, 16).acceptable());
        assert!(!kib(127, 16).acceptable());
        assert!(argon2id_hash(b"x", kib(8, 1)).is_ok());
    }

    #[test]
    fn argon2id_hashes_verify_and_are_salted() {
        let a = argon2id_hash(b"correct horse", CHEAP).unwrap();
        let b = argon2id_hash(b"correct horse", CHEAP).unwrap();
        assert!(a.starts_with("$argon2id$v=19$m=64,t=1,p=1$"), "{a}");
        assert_ne!(a, b, "a salt each time");
        assert!(argon2id_verify(b"correct horse", &a));
        assert!(argon2id_verify(b"correct horse", &b));
        assert!(!argon2id_verify(b"correct horsf", &a));
        assert!(!argon2id_verify(b"", &a));
    }

    // a vector made by another implementation (the `argon2` command of the reference C code,
    // `echo -n password | argon2 somesalt -id -t 2 -m 16 -p 1 -l 32 -e`, m=2^16 KiB)
    #[test]
    fn reads_what_other_implementations_write() {
        let reference = "$argon2id$v=19$m=65536,t=2,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc";
        assert!(argon2id_verify(b"password", reference));
        assert!(!argon2id_verify(b"passworD", reference));
    }

    #[test]
    fn a_hash_asking_too_much_or_malformed_doesnt_verify() {
        let good = argon2id_hash(b"x", CHEAP).unwrap();
        let tail = good.split('$').skip(4).collect::<Vec<_>>().join("$");
        for params in [
            "m=1048576,t=2,p=1",
            "m=65536,t=11,p=1",
            "m=65536,t=2,p=17",
            "m=262144,t=5,p=1",
            "m=0,t=1,p=1",
            "m=64,t=1",
            "m=64,t=1,p=1,x=2",
            "m=a,t=1,p=1",
        ] {
            let bad = format!("$argon2id$v=19${params}${tail}");
            assert!(!argon2id_verify(b"x", &bad), "{params}");
        }
        for bad in [
            "",
            "$argon2id$",
            "$argon2id$v=18$m=64,t=1,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc",
            "$argon2i$v=19$m=64,t=1,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc",
            "$argon2id$v=19$m=64,t=1,p=1$!!$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc",
            &format!("{good}$extra"),
        ] {
            assert!(!argon2id_verify(b"x", bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn both_kinds_verify_whatever_the_setting() {
        // (the policy is process-wide: this test only reads it through `verify`, which
        // doesn't depend on it)
        let bcrypt = tokio::task::spawn_blocking(|| bcrypt::hash("pw-of-ten-chars", 4).unwrap())
            .await
            .unwrap();
        let argon = argon2id_hash(b"pw-of-ten-chars", CHEAP).unwrap();
        for hash in [&bcrypt, &argon] {
            assert!(matches!(
                verify("pw-of-ten-chars".into(), hash.clone()).await,
                Ok(true)
            ));
            assert!(matches!(
                verify("pw-of-ten-charS".into(), hash.clone()).await,
                Ok(false)
            ));
        }
        assert!(matches!(
            verify("pw".into(), String::new()).await,
            Ok(false)
        ));
        let argon2d = "$argon2d$v=19$m=64,t=1,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA";
        assert!(matches!(
            verify("pw".into(), argon2d.into()).await,
            Ok(false)
        ));
    }

    #[test]
    fn the_dummy_hash_is_one_a_password_is_checked_against_in_full() {
        // (an error would mean the check gave up early, and was quicker than a real one)
        let dummy = dummy_hash(4);
        assert!(dummy.starts_with("$2b$04$"), "{dummy}");
        assert!(!bcrypt::verify("x", &dummy).expect("a well-formed hash"));
        assert_ne!(dummy, dummy_hash(4));
    }

    fn gate(turns: usize) -> Arc<Semaphore> {
        Arc::new(Semaphore::new(turns))
    }

    #[tokio::test]
    async fn no_more_is_computed_at_once_than_there_are_turns() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let gate = gate(2);
        let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..12 {
            let (gate, running, most) = (gate.clone(), running.clone(), most.clone());
            tasks.spawn(async move {
                let turn = turn_within(&gate, MAX_WAIT).await.expect("a turn");
                turn.run(move || {
                    most.fetch_max(running.fetch_add(1, SeqCst) + 1, SeqCst);
                    std::thread::sleep(Duration::from_millis(10));
                    running.fetch_sub(1, SeqCst);
                })
                .await
                .unwrap();
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.unwrap();
        }
        assert_eq!(most.load(SeqCst), 2);
    }

    #[tokio::test]
    async fn a_computation_that_fails_is_not_a_wrong_password() {
        let turn = turn_within(&gate(1), MAX_WAIT).await.expect("a turn");
        let failed = turn
            .run(|| -> bool { panic!("the computation fails") })
            .await;
        let error = crate::error::ApiError::from(Unchecked::from(failed.unwrap_err()));
        assert_eq!(error.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test(start_paused = true)]
    async fn several_waits_can_share_one() {
        let taken = occupy().await;
        let started = Instant::now();
        sharing_one_wait(MAX_WAIT, async {
            for _ in 0..3 {
                assert_eq!(next_turn(false).await.err(), Some(Busy));
            }
        })
        .await;
        assert!(started.elapsed() < MAX_WAIT * 2);
        drop(taken);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_for_a_turn_ends() {
        let gate = gate(1);
        let taken = turn_within(&gate, MAX_WAIT).await.expect("a turn");
        let started = tokio::time::Instant::now();
        assert_eq!(turn_within(&gate, MAX_WAIT).await.err(), Some(Busy));
        assert!(started.elapsed() >= MAX_WAIT);
        drop(taken);
        assert!(turn_within(&gate, MAX_WAIT).await.is_ok());
    }

    #[tokio::test]
    async fn a_caller_that_gives_up_leaves_the_turn_with_the_computation() {
        let gate = gate(1);
        let turn = turn_within(&gate, MAX_WAIT).await.expect("a turn");
        let (started, starting) = tokio::sync::oneshot::channel();
        let (finish, finishing) = std::sync::mpsc::channel::<()>();
        let caller = tokio::spawn(turn.run(move || {
            started.send(()).unwrap();
            let _ = finishing.recv();
        }));
        starting.await.unwrap();
        caller.abort();
        assert!(caller.await.is_err_and(|e| e.is_cancelled()));
        assert_eq!(gate.available_permits(), 0, "still being computed");
        finish.send(()).unwrap();
        let freed = tokio::time::timeout(MAX_WAIT, gate.acquire()).await;
        assert!(freed.is_ok(), "freed once it is over");
    }
}
