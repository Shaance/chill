//! An optional attempt observation. A reserved descriptor cannot recreate its name.

use std::{
    ffi::CString,
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{FileExt, MetadataExt},
    },
};

use super::{MAX_HELPERS, MAX_OBSERVATION_BYTES, ObservedHelpers};
use crate::{execution::attempt_owner::Identity, protocol::check_id, storage::OBSERVATION_PREFIX};

const LIMIT: usize = MAX_OBSERVATION_BYTES + 128;

pub fn name(identity: &Identity) -> CString {
    CString::new(format!(
        "{OBSERVATION_PREFIX}{}.{:032x}",
        identity.id,
        u128::from_be_bytes(identity.nonce),
    ))
    .expect("validated observation name has no NUL")
}

pub fn identity_from_name(name: &str) -> Option<Identity> {
    let (id, nonce) = name.strip_prefix(OBSERVATION_PREFIX)?.split_once('.')?;
    check_id(id).ok()?;
    if nonce.len() != 32
        || !nonce
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some(Identity {
        id: id.to_owned(),
        nonce: u128::from_str_radix(nonce, 16).ok()?.to_be_bytes(),
    })
}

pub fn reserve(directory: &File, identity: &Identity) -> io::Result<File> {
    let name = name(identity);
    // SAFETY: The parent fd and the NUL-terminated leaf are live. O_CREAT
    // takes a mode argument; all other flags operate on this exact new leaf.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    file_from_call(fd)
}

fn file_from_call(fd: libc::c_int) -> io::Result<File> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: A successful openat transfers ownership of a new descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub fn publish(file: File, identity: &Identity, observed: &ObservedHelpers) {
    if let Ok(bytes) = serde_json::to_vec(&(identity, observed))
        && bytes.len() <= LIMIT
    {
        // A short write is intentionally left unreadable. This one optional
        // syscall is after core publication; there is no retry, sync or reopen.
        let _ = file.write_at(&bytes, 0);
    }
}

pub fn read(file: File, expected: &Identity) -> io::Result<Option<ObservedHelpers>> {
    let metadata = file.metadata()?;
    // SAFETY: geteuid has no arguments.
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o777 != 0o600
    {
        return Err(crate::invalid(
            "observation must be an owner-private regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Ok(None);
    }
    let Ok((identity, observed)) = serde_json::from_slice::<(Identity, ObservedHelpers)>(&bytes)
    else {
        return Ok(None);
    };
    let valid = identity == *expected
        && observed.ids.len() <= MAX_HELPERS
        && observed.ids.iter().enumerate().all(|(index, identity)| {
            identity.is_valid() && !observed.ids[..index].contains(identity)
        });
    Ok(valid.then_some(observed))
}

pub fn prune(directory: &File, identity: &Identity) -> io::Result<()> {
    check_id(&identity.id)?;
    let name = name(identity);
    // SAFETY: Unlink the exact observation name, without following symlinks or
    // removing directories. It is safe if its prior writer still has the fd.
    if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::NotFound {
        return Ok(());
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_delayed_optional_write_cannot_recreate_the_exact_evicted_name() {
        use crate::{execution::helper_observation::BirthIdentity, recovery::BootEvidence};

        let root = tempfile::tempdir().unwrap();
        let identity = Identity {
            id: "a".repeat(32),
            nonce: [1; 16],
        };
        let directory = File::open(root.path()).unwrap();
        let path = root.path().join(name(&identity).to_str().unwrap());
        let foreign = Identity {
            id: identity.id.clone(),
            nonce: [2; 16],
        };
        let unrelated = root.path().join(name(&foreign).to_str().unwrap());
        fs::write(&unrelated, b"other attempt").unwrap();
        assert_eq!(
            identity_from_name(name(&identity).to_str().unwrap()).as_ref(),
            Some(&identity)
        );

        fs::create_dir(&path).unwrap();
        assert!(reserve(&directory, &identity).is_err());
        assert!(prune(&directory, &identity).is_err());
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();

        let observation = ObservedHelpers {
            boot: BootEvidence::new(&[7; 32], b"host", b"boot"),
            truncated: false,
            ids: vec![BirthIdentity {
                pid: 42,
                start_tvsec: 10,
                start_tvusec: 0,
            }],
        };
        let reserved = reserve(&directory, &identity).unwrap();
        assert!(
            read(File::open(&path).unwrap(), &identity)
                .unwrap()
                .is_none()
        );
        publish(reserved, &identity, &observation);
        let recorded = read(File::open(&path).unwrap(), &identity)
            .unwrap()
            .unwrap();
        assert_eq!(recorded.ids, observation.ids);
        assert!(
            read(File::open(&path).unwrap(), &foreign)
                .unwrap()
                .is_none()
        );
        fs::write(&path, b"[{").unwrap();
        assert!(
            read(File::open(&path).unwrap(), &identity)
                .unwrap()
                .is_none()
        );

        prune(&directory, &identity).unwrap();
        let held_descriptor = reserve(&directory, &identity).unwrap();
        prune(&directory, &identity).unwrap();
        publish(held_descriptor, &identity, &observation);
        assert!(!path.exists());
        assert_eq!(fs::read(unrelated).unwrap(), b"other attempt");
    }
}
