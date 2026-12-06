//! What `passwords::configure` does with a cost the verifier would refuse. Its own file because
//! the setting is global to the process. No database is needed.

use slonbase::config::{PasswordHash, SecurityConfig};
use slonbase::passwords;

const MIB: u32 = 1024;

/// The cost in force after asking for this one (memory in MiB): (KiB, passes, lanes).
fn configured(memory_mib: u32, iterations: u32, parallelism: u32) -> (u32, u32, u32) {
    passwords::configure(&SecurityConfig {
        password_hash: Some(PasswordHash::Argon2id),
        argon2_memory_mib: Some(memory_mib),
        argon2_iterations: Some(iterations),
        argon2_parallelism: Some(parallelism),
        ..SecurityConfig::default()
    });
    let cost = passwords::policy().cost;
    (cost.memory_kib, cost.passes, cost.lanes)
}

#[test]
fn a_cost_the_verifier_would_refuse_is_brought_down() {
    // inside the limits (256 MiB for 4 passes is the most): unchanged
    assert_eq!(configured(19, 2, 1), (19 * MIB, 2, 1));
    assert_eq!(configured(256, 4, 1), (256 * MIB, 4, 1));
    assert_eq!(configured(100, 10, 16), (100 * MIB, 10, 16));
    // 256 MiB for 5 passes, as an embedder could ask for: the passes come down
    assert_eq!(configured(256, 5, 1), (256 * MIB, 4, 1));
    assert_eq!(configured(200, 10, 1), (200 * MIB, 5, 1));
    // far past everything
    assert_eq!(configured(4096, 99, 99), (256 * MIB, 4, 16));
    assert_eq!(configured(0, 0, 0), (1, 1, 1));
    passwords::configure(&SecurityConfig::default());
}
