use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootEvidence {
    host: [u8; 32],
    boot: [u8; 32],
}

impl BootEvidence {
    pub fn read(salt: &[u8; 32]) -> Option<Self> {
        let (host, boot) = unix_ids()?;
        Some(Self::new(salt, &host, &boot))
    }

    pub fn new(salt: &[u8; 32], host: &[u8], boot: &[u8]) -> Self {
        let host_key = blake3::keyed_hash(salt, b"recovery host");
        let boot_key = blake3::keyed_hash(salt, b"recovery boot");
        Self {
            host: *blake3::keyed_hash(host_key.as_bytes(), host).as_bytes(),
            boot: *blake3::keyed_hash(boot_key.as_bytes(), boot).as_bytes(),
        }
    }

    pub fn verifies_reboot(&self, original: &Self) -> bool {
        self.host == original.host && self.boot != original.boot
    }
}

#[cfg(target_os = "macos")]
fn unix_ids() -> Option<([u8; 16], [u8; 16])> {
    let mut host = [0; 16];
    let timeout = libc::timespec {
        tv_sec: 0,
        tv_nsec: 50_000_000,
    };
    let mut boot = [0u8; 37];
    let mut size = boot.len();
    // SAFETY: gethostuuid writes a uuid_t. sysctlbyname can write at most size bytes.
    if unsafe {
        libc::gethostuuid(host.as_mut_ptr(), &timeout) != 0
            || libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                boot.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            ) != 0
    } || size != boot.len()
        || boot[36] != 0
        || host == [0; 16]
    {
        return None;
    }
    Some((host, parse_id(&boot[..36], true)?))
}

#[cfg(target_os = "linux")]
fn unix_ids() -> Option<([u8; 16], [u8; 16])> {
    use std::fs;
    let host = fs::read("/etc/machine-id").ok()?;
    let boot = fs::read("/proc/sys/kernel/random/boot_id").ok()?;
    Some((
        parse_id(host.strip_suffix(b"\n").unwrap_or(&host), false)?,
        parse_id(boot.strip_suffix(b"\n").unwrap_or(&boot), true)?,
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn unix_ids() -> Option<([u8; 16], [u8; 16])> {
    None
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn parse_id(bytes: &[u8], dashed: bool) -> Option<[u8; 16]> {
    if bytes.len() != if dashed { 36 } else { 32 } {
        return None;
    }
    let mut digits = bytes.iter().enumerate().filter_map(|(i, &byte)| {
        (byte != b'-' || !dashed || !matches!(i, 8 | 13 | 18 | 23)).then_some(byte)
    });
    let mut id = [0; 16];
    for byte in &mut id {
        let high = char::from(digits.next()?).to_digit(16)?;
        let low = char::from(digits.next()?).to_digit(16)?;
        *byte = ((high << 4) | low) as u8;
    }
    (digits.next().is_none() && id != [0; 16]).then_some(id)
}
