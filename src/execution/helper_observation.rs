use serde::{Deserialize, Serialize};

use crate::recovery::BootEvidence;

#[path = "helper_observation/sidecar.rs"]
pub mod sidecar;

#[cfg(target_os = "macos")]
#[path = "helper_observation/darwin.rs"]
mod darwin;
#[cfg(target_os = "macos")]
pub use darwin::{Liveness, Sampler, recheck};

pub const MAX_HELPERS: usize = 64;
// Fits a compact record of 64 maximum-width identities plus its boot evidence.
const MAX_OBSERVATION_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct BirthIdentity {
    pub pid: libc::pid_t,
    pub start_tvsec: u64,
    pub start_tvusec: u64,
}

impl BirthIdentity {
    fn is_valid(self) -> bool {
        self.pid > 1 && self.start_tvsec > 0 && self.start_tvusec < 1_000_000
    }
}

#[derive(Deserialize, Serialize)]
pub struct ObservedHelpers {
    pub boot: BootEvidence,
    pub truncated: bool,
    pub ids: Vec<BirthIdentity>,
}
