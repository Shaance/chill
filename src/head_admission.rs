//! Filesystem checks and the FIFO head's shared admission retry deadline.
use std::{
    collections::HashSet,
    ffi::CString,
    fs::OpenOptions,
    io::{self, Read},
    mem::MaybeUninit,
    num::NonZeroU64,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{Duration, Instant},
};

use serde::Deserialize;

use crate::{
    execution::now_ms,
    overlap,
    protocol::{AdmissionWait, AdmissionWaitReason},
};

const RETRY: Duration = Duration::from_secs(30);
const MAX_POLICY_BYTES: usize = 64 * 1024;
const MAX_VOLUMES: usize = 16;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    #[serde(default)]
    volume_floor: Vec<VolumeFloor>,
    overlap: Option<overlap::Policy>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VolumeFloor {
    path: String,
    min_free_bytes: NonZeroU64,
}

struct Blocked {
    id: String,
    retry_at: Instant,
    reason: BlockedBy,
}

enum BlockedBy {
    Disk {
        scratch_bytes: u64,
        wait: AdmissionWait,
    },
    CriticalPressure(u64),
}

pub struct HeadAdmission {
    floors: Vec<VolumeFloor>,
    blocked: Option<Blocked>,
}

impl HeadAdmission {
    pub fn load(root: &Path) -> io::Result<(Self, Option<overlap::Overlap>)> {
        let policy: Policy = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join("admission-policy"))
        {
            Ok(file) if file.metadata()?.is_file() => {
                let mut bytes = Vec::new();
                file.take((MAX_POLICY_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > MAX_POLICY_BYTES {
                    return Err(crate::invalid("admission-policy exceeds 64 KiB"));
                }
                serde_json::from_slice(&bytes)?
            }
            Ok(_) => return Err(crate::invalid("admission-policy must be a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Policy::default(),
            Err(error) => return Err(error),
        };
        if policy.volume_floor.len() > MAX_VOLUMES {
            return Err(crate::invalid(
                "admission-policy supports at most 16 volume floors",
            ));
        }
        let mut paths = HashSet::new();
        for floor in &policy.volume_floor {
            let path = Path::new(&floor.path);
            if floor.path.len() >= libc::PATH_MAX as usize {
                return Err(crate::invalid(
                    "admission-policy path exceeds the platform path limit",
                ));
            }
            if !path.is_absolute() || floor.path.contains('\0') || !paths.insert(path) {
                return Err(crate::invalid(
                    "admission-policy volume_floor paths must be unique absolute paths without NUL",
                ));
            }
        }
        if let Some(overlap) = &policy.overlap {
            overlap.validate()?;
            if policy.volume_floor.is_empty() {
                return Err(crate::invalid(
                    "overlap requires at least one local volume floor",
                ));
            }
        }
        Ok((
            Self {
                floors: policy.volume_floor,
                blocked: None,
            },
            policy.overlap.map(overlap::Overlap::new),
        ))
    }

    pub fn allows_first(&mut self, id: &str, clock: &impl Fn() -> Instant) -> bool {
        if self.blocked.as_ref().is_some_and(|blocked| {
            blocked.id == id
                && matches!(blocked.reason, BlockedBy::CriticalPressure(_))
                && clock() < blocked.retry_at
        }) {
            return false;
        }
        self.allows_disk(id, 0, clock)
    }

    pub fn allows_disk(
        &mut self,
        id: &str,
        scratch_bytes: u64,
        clock: &impl Fn() -> Instant,
    ) -> bool {
        let now = clock();
        if self.blocked.as_ref().is_some_and(|blocked| {
            blocked.id == id
                && now < blocked.retry_at
                && matches!(blocked.reason, BlockedBy::Disk { scratch_bytes: bytes, .. } if bytes == scratch_bytes)
        }) {
            return false;
        }
        self.blocked = self.floors.iter().find_map(|floor| {
            let required = floor.min_free_bytes.checked_add(scratch_bytes);
            let reason = match required.zip(available_bytes(&floor.path)) {
                Some((required, free_bytes)) if free_bytes >= required.get() => return None,
                Some((_, free_bytes)) => AdmissionWaitReason::BelowFloor { free_bytes },
                None => AdmissionWaitReason::Unknown,
            };
            Some(Blocked {
                id: id.to_owned(),
                retry_at: clock() + RETRY,
                reason: BlockedBy::Disk {
                    scratch_bytes,
                    wait: AdmissionWait {
                        path: floor.path.clone(),
                        floor_bytes: required.unwrap_or(NonZeroU64::MAX),
                        checked_at_ms: now_ms(),
                        reason,
                    },
                },
            })
        });
        self.blocked.is_none()
    }

    pub fn wait_for(&self, id: &str) -> Option<&AdmissionWait> {
        self.blocked
            .as_ref()
            .filter(|blocked| blocked.id == id)
            .and_then(|blocked| match &blocked.reason {
                BlockedBy::Disk { wait, .. } => Some(wait),
                BlockedBy::CriticalPressure(_) => None,
            })
    }

    pub fn critical_pressure_at(&self, id: &str) -> Option<u64> {
        let blocked = self.blocked.as_ref().filter(|blocked| blocked.id == id)?;
        match blocked.reason {
            BlockedBy::CriticalPressure(checked_at_ms) => Some(checked_at_ms),
            BlockedBy::Disk { .. } => None,
        }
    }

    pub fn hold_for_critical_pressure(&mut self, id: &str, now: Instant) {
        self.blocked = Some(Blocked {
            id: id.to_owned(),
            retry_at: now + RETRY,
            reason: BlockedBy::CriticalPressure(now_ms()),
        });
    }

    pub fn retry_in_at(&self, now: Instant) -> Option<Duration> {
        self.blocked
            .as_ref()
            .map(|blocked| blocked.retry_at.saturating_duration_since(now))
    }

    pub fn clear(&mut self) {
        self.blocked = None;
    }
}

fn available_bytes(path: &str) -> Option<u64> {
    let path = CString::new(path).ok()?;
    // Darwin's statvfs narrows the block counts to 32 bits.
    #[cfg(target_os = "macos")]
    let measure = libc::statfs;
    #[cfg(not(target_os = "macos"))]
    let measure = libc::statvfs;
    let mut stats = MaybeUninit::uninit();
    // SAFETY: the path is NUL terminated and stats has the selected syscall's layout.
    if unsafe { measure(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: the successful filesystem read initialized the result.
    let stats = unsafe { stats.assume_init() };
    #[cfg(target_os = "macos")]
    let unit = stats.f_bsize;
    #[cfg(not(target_os = "macos"))]
    let unit = stats.f_frsize;
    bytes_from_blocks(
        u128::from(stats.f_bavail),
        u128::from(stats.f_blocks),
        u128::from(unit),
    )
}

fn bytes_from_blocks(available: u128, total: u128, unit: u128) -> Option<u64> {
    if unit == 0 || available > total {
        return None;
    }
    u64::try_from(available.checked_mul(unit)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn disk_floor_preserves_block_counts_above_u32() {
        assert_eq!(bytes_from_blocks(2 << 28, 17 << 28, 4096), Some(2 << 40));
        assert_eq!(bytes_from_blocks(17 << 28, 18 << 28, 4096), Some(17 << 40));
        assert_eq!(bytes_from_blocks(2, 1, 4096), None);
        assert_eq!(bytes_from_blocks(1, 2, 0), None);
        assert_eq!(
            bytes_from_blocks(u128::from(u64::MAX), u128::from(u64::MAX), 2),
            None
        );
    }

    #[test]
    fn overlap_scratch_is_added_to_the_floor_without_delaying_serial_recovery() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("admission-policy"),
            serde_json::json!({
                "volume_floor": [{"path": root.path(), "min_free_bytes": 2}]
            })
            .to_string(),
        )
        .unwrap();
        let (mut admission, _) = HeadAdmission::load(root.path()).unwrap();
        assert!(admission.allows_first("fifo-head", &Instant::now));
        let started = Instant::now();
        let finished = started + Duration::from_secs(1);
        let check_clock = std::cell::Cell::new(started);
        assert!(
            !admission.allows_disk("fifo-head", u64::MAX - 2, &|| check_clock.replace(finished))
        );
        assert_eq!(admission.retry_in_at(finished), Some(RETRY));
        let wait = admission.wait_for("fifo-head").unwrap();
        assert_eq!(wait.floor_bytes, NonZeroU64::MAX);
        assert!(matches!(
            wait.reason,
            AdmissionWaitReason::BelowFloor { .. }
        ));
        assert!(admission.allows_first("fifo-head", &Instant::now));
        assert!(admission.wait_for("fifo-head").is_none());

        // Any wrapping addition yields a floor of one here, despite the
        // passing floor-alone control. Require the actual overflow outcome.
        assert!(!admission.allows_disk("fifo-head", u64::MAX, &Instant::now));
        let wait = admission.wait_for("fifo-head").unwrap();
        assert_eq!(wait.floor_bytes, NonZeroU64::MAX);
        assert!(matches!(wait.reason, AdmissionWaitReason::Unknown));
    }

    #[test]
    fn disk_policy_bounds_path_bytes_file_bytes_and_probe_count() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("admission-policy");
        let write_floors = |floors: Vec<serde_json::Value>| {
            fs::write(
                &file,
                serde_json::to_vec(&serde_json::json!({"volume_floor": floors})).unwrap(),
            )
            .unwrap();
        };
        let floor = |path: &str| serde_json::json!({"path": path, "min_free_bytes": 1});
        let mut path = format!("/{}", "é".repeat((libc::PATH_MAX as usize - 2) / 2));
        path.extend(std::iter::repeat_n(
            'x',
            libc::PATH_MAX as usize - 1 - path.len(),
        ));
        assert_eq!(path.len(), libc::PATH_MAX as usize - 1);
        write_floors(vec![floor(&path)]);
        assert!(HeadAdmission::load(root.path()).is_ok());
        path.push('x');
        assert!(path.chars().count() < libc::PATH_MAX as usize);
        write_floors(vec![floor(&path)]);
        assert!(HeadAdmission::load(root.path()).is_err());

        let floors = (0..=MAX_VOLUMES)
            .map(|n| floor(&format!("/volume-{n}")))
            .collect::<Vec<_>>();
        write_floors(floors[..MAX_VOLUMES].to_vec());
        assert!(HeadAdmission::load(root.path()).is_ok());
        write_floors(floors);
        assert!(HeadAdmission::load(root.path()).is_err());

        let mut policy = b"{}".to_vec();
        policy.resize(MAX_POLICY_BYTES, b' ');
        fs::write(&file, &policy).unwrap();
        assert!(HeadAdmission::load(root.path()).is_ok());
        policy.push(b' ');
        fs::write(file, policy).unwrap();
        assert!(HeadAdmission::load(root.path()).is_err());
    }

    #[test]
    fn disk_policy_rejects_invalid_floors_at_load() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("admission-policy");
        for policy in [
            r#"{"volume_floor":[{"path":"/managed","min_free_bytes":0}]}"#,
            r#"{"volume_floor":[{"path":"relative","min_free_bytes":1}]}"#,
            r#"{"volume_floor":[{"path":"/v","min_free_bytes":1},{"path":"/v/","min_free_bytes":2}]}"#,
            r#"{"volume_floor":[{"path":"/bad\u0000path","min_free_bytes":9}]}"#,
            r#"{"volume_floor":[{"path":"/v","min_free_bytes":1,"future":true}]}"#,
            r#"{"volume_floor":null}"#,
        ] {
            fs::write(&file, policy).unwrap();
            assert!(HeadAdmission::load(root.path()).is_err(), "{policy}");
        }
        fs::write(
            file,
            r#"{"volume_floor":[{"path":"/valid-but-may-be-absent","min_free_bytes":1}]}"#,
        )
        .unwrap();
        assert!(HeadAdmission::load(root.path()).is_ok());
    }
}
