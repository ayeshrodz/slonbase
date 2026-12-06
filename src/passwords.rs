//! Password hashes: bcrypt (PocketBase's format, the default) and, when asked for with
//! `security.password_hash = "argon2id"` (or the hardened profile), Argon2id.
//!
//! Both are always verified, whichever creates new hashes, so a user imported from PocketBase
//! (bcrypt) signs in as before, and a successful sign-in with a hash older than the setting
//! stores it again under the setting (see [`needs_rehash`]), without touching anything else of
//! the record (its tokens stay valid).
//!
//! Argon2id hashes are PHC strings, `$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>`, with
//! OWASP's cost by default (19 MiB, 2 passes, 1 lane). A hash costs memory as well as time, so
//! at most as many are computed at once as the machine has CPUs: a burst of sign-ins waits for a
//! turn instead of exhausting memory. The cost a stored hash asks for is capped (a hash could
//! have been written by someone with access to the database), and a hash over the cap doesn't
//! verify.
//!
//! What stays on bcrypt: one-time passwords (short-lived and attempt-limited).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, RwLock};

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::Semaphore;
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

/// Argon2id hashes in progress, at most one per CPU.
static GATE: LazyLock<Semaphore> = LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    Semaphore::new(cpus.clamp(1, 32))
});

const ARGON2: &str = "$argon2";
const ARGON2ID: &str = "$argon2id$";

/// Hashes a password (off the async threads) as the configuration says; `bcrypt_cost` is the
/// cost when it is bcrypt.
pub async fn hash(plain: String, bcrypt_cost: u32) -> Result<String> {
    match policy().algorithm {
        PasswordHash::Bcrypt => {
            Ok(tokio::task::spawn_blocking(move || bcrypt::hash(plain, bcrypt_cost)).await??)
        }
        PasswordHash::Argon2id => {
            let cost = policy().cost;
            let turn = GATE.acquire().await?;
            // The permit goes with the computation, so a caller that gives up waiting doesn't
            // free a place for another one while this still runs.
            tokio::task::spawn_blocking(move || {
                let _turn = turn;
                argon2id_hash(plain.as_bytes(), cost)
            })
            .await?
        }
    }
}

/// Checks a password against a stored hash of either kind (off the async threads).
pub async fn verify(plain: String, hash: String) -> bool {
    if hash.starts_with(ARGON2ID) {
        let Ok(turn) = GATE.acquire().await else {
            return false;
        };
        return tokio::task::spawn_blocking(move || {
            let _turn = turn;
            argon2id_verify(plain.as_bytes(), &hash)
        })
        .await
        .unwrap_or(false);
    }
    if hash.is_empty() || hash.starts_with(ARGON2) {
        return false;
    }
    tokio::task::spawn_blocking(move || bcrypt::verify(plain, &hash).unwrap_or(false))
        .await
        .unwrap_or(false)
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
/// older than the setting takes as long as its own).
pub fn dummy_hash(bcrypt_cost: u32) -> String {
    static CACHE: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);
    let policy = policy();
    let key = format!("{:?}/{bcrypt_cost}", policy);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .entry(key)
        .or_insert_with(|| {
            let secret = crate::ids::random_secret(16);
            match policy.algorithm {
                PasswordHash::Bcrypt => bcrypt::hash(secret, bcrypt_cost).expect("bcrypt hash"),
                PasswordHash::Argon2id => {
                    argon2id_hash(secret.as_bytes(), policy.cost).expect("argon2id hash")
                }
            }
        })
        .clone()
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
    Ok(format!(
        "$argon2id$v=19$m={},t={},p={}${}${}",
        cost.memory_kib,
        cost.passes,
        cost.lanes,
        B64.encode(salt),
        B64.encode(out)
    ))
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
            assert!(verify("pw-of-ten-chars".into(), hash.clone()).await);
            assert!(!verify("pw-of-ten-charS".into(), hash.clone()).await);
        }
        assert!(!verify("pw".into(), String::new()).await);
        assert!(
            !verify(
                "pw".into(),
                "$argon2d$v=19$m=64,t=1,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA".into()
            )
            .await
        );
    }
}
