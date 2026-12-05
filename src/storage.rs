use crate::{
    protocol::{Admission, Audit, Invocation, Owner, Phase, Release, check_id},
    recovery::BootEvidence,
};
use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "macos", test))]
use std::{ffi::CString, os::fd::AsRawFd};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const LEGACY_RELEASE_INTENT: &str = "release-intent";
const RELEASE_INTENTS: &str = "release-intents";
const ADMISSION: &str = "admission";
pub const STAGING_PREFIX: &str = ".record-";
const OBSERVATION_PREFIX: &str = "observation.";

#[cfg(any(target_os = "macos", test))]
pub(crate) struct ReplayInventory {
    pub(crate) ids: Vec<String>,
    pub(crate) observations: Vec<(String, [u8; 16])>,
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn observation_name(id: &str, nonce: [u8; 16]) -> CString {
    CString::new(format!(
        "{OBSERVATION_PREFIX}{id}.{:032x}",
        u128::from_be_bytes(nonce),
    ))
    .expect("validated observation name has no NUL")
}

#[cfg(any(target_os = "macos", test))]
fn parse_observation_name(name: &str) -> Option<(String, [u8; 16])> {
    let (id, nonce) = name.strip_prefix(OBSERVATION_PREFIX)?.split_once('.')?;
    check_id(id).ok()?;
    if nonce.len() != 32
        || !nonce
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some((
        id.to_owned(),
        u128::from_str_radix(nonce, 16).ok()?.to_be_bytes(),
    ))
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn unlink_helper_observation(
    directory: &File,
    id: &str,
    nonce: [u8; 16],
) -> io::Result<()> {
    check_id(id)?;
    let name = observation_name(id, nonce);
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

#[derive(Serialize, Deserialize)]
pub struct Record {
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Owner>,
    pub phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<BootEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<Release>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_boot: Option<BootEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<[u8; 16]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_grant: Option<PairedGrant>,
}

impl Record {
    #[cfg(any(target_os = "macos", test))]
    pub fn retains_observation(&self, nonce: [u8; 16]) -> bool {
        self.nonce == Some(nonce)
            && self.audit.is_some()
            && matches!(self.phase, Phase::Granted | Phase::Exited { .. })
    }

    pub fn grant_slot(&self) -> GrantSlot {
        self.paired_grant
            .as_ref()
            .map_or(GrantSlot::First, |grant| grant.slot)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantSlot {
    First,
    Second,
}

impl GrantSlot {
    pub fn other(self) -> Self {
        match self {
            Self::First => Self::Second,
            Self::Second => Self::First,
        }
    }
}

/// Grant-time link to the exact holder already durable in the opposite slot.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedGrant {
    pub slot: GrantSlot,
    pub peer_id: String,
    pub peer_nonce: [u8; 16],
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseIntent {
    pub id: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub nonce: Option<[u8; 16]>,
}

pub struct SpawnPermit(String, [u8; 16]);

impl SpawnPermit {
    pub fn into_identity(self) -> (String, [u8; 16]) {
        (self.0, self.1)
    }
}

pub struct Storage {
    root: PathBuf,
    directory: File,
    salt: [u8; 32],
}

pub fn private_dir(root: &Path) -> io::Result<()> {
    validate_private_dir(&fs::metadata(root)?)
}

pub fn validate_private_dir(metadata: &fs::Metadata) -> io::Result<()> {
    // SAFETY: geteuid takes no arguments.
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(crate::invalid(
            "state directory must be owned by you and have mode 0700",
        ));
    }
    Ok(())
}

pub fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes)
}

/// A 128-bit random identifier in the 32-lowercase-hex form `protocol::check_id` accepts.
pub fn random_hex_id() -> io::Result<String> {
    Ok(format!("{:032x}", u128::from_be_bytes(random()?)))
}

impl Storage {
    pub fn lock(root: &Path) -> io::Result<Self> {
        private_dir(root)?;
        let directory = File::open(root)?;
        // Rust opens close-on-exec. The directory itself is the flock inode.
        match directory.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "a coordinator already owns this state directory",
                ));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        let mut storage = Self {
            root: root.to_owned(),
            directory,
            salt: [0; 32],
        };
        let salt = root.join("salt");
        storage.salt = match fs::read(&salt) {
            Ok(bytes) => bytes
                .try_into()
                .map_err(|_| crate::invalid("invalid state salt"))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let bytes = random()?;
                storage.replace(&salt, &bytes)?;
                bytes
            }
            Err(error) => return Err(error),
        };
        Ok(storage)
    }

    pub fn fingerprint(&self, invocation: &Invocation) -> io::Result<String> {
        Ok(
            blake3::keyed_hash(&self.salt, &serde_json::to_vec(invocation)?)
                .to_hex()
                .to_string(),
        )
    }

    pub fn read(&self, id: &str) -> io::Result<Option<Record>> {
        read_record(&self.root, id)
    }

    pub fn write(&self, id: &str, record: &Record) -> io::Result<()> {
        self.replace(
            &self.root.join(format!("{id}.json")),
            &serde_json::to_vec(record)?,
        )
    }

    pub fn admission(&self) -> io::Result<Admission> {
        match fs::read(self.root.join(ADMISSION)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Admission::Open),
            Err(error) => Err(error),
        }
    }

    pub fn write_admission(&self, admission: Admission) -> io::Result<()> {
        self.replace(&self.root.join(ADMISSION), &serde_json::to_vec(&admission)?)
    }

    pub fn legacy_release_intent(&self) -> io::Result<Option<String>> {
        let Some(mut file) = open_release_marker(&self.root.join(LEGACY_RELEASE_INTENT))? else {
            return Ok(None);
        };
        let mut id = String::new();
        file.read_to_string(&mut id)?;
        check_id(&id)?;
        Ok(Some(id))
    }

    pub fn finish_legacy_release_migration(&self) -> io::Result<()> {
        fs::remove_file(self.root.join(LEGACY_RELEASE_INTENT))?;
        self.sync_directory()
    }

    fn release_directory(&self) -> io::Result<Option<PathBuf>> {
        let path = self.root.join(RELEASE_INTENTS);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => validate_private_dir(&metadata).map(|()| Some(path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn release_intents(&self) -> io::Result<Vec<ReleaseIntent>> {
        let Some(path) = self.release_directory()? else {
            return Ok(Vec::new());
        };
        let mut intents = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            let id = name
                .to_str()
                .ok_or_else(|| crate::invalid("invalid release intent name"))?;
            if id.starts_with(STAGING_PREFIX) && entry.file_type()?.is_file() {
                continue; // A crash can leave an uncommitted staging file.
            }
            intents.push(
                read_release_intent(&entry.path(), id)?
                    .ok_or_else(|| crate::invalid("missing release intent"))?,
            );
        }
        Ok(intents)
    }

    pub fn release_intent(&self, id: &str) -> io::Result<Option<ReleaseIntent>> {
        match self.release_directory()? {
            Some(path) => read_release_intent(&path.join(id), id),
            None => Ok(None),
        }
    }

    pub fn write_release_intent(&self, id: &str, nonce: Option<[u8; 16]>) -> io::Result<()> {
        check_id(id)?;
        let directory = match self.release_directory()? {
            Some(path) => path,
            None => {
                let path = self.root.join(RELEASE_INTENTS);
                fs::DirBuilder::new().mode(0o700).create(&path)?;
                path
            }
        };
        let path = directory.join(id);
        let intent = ReleaseIntent {
            id: id.to_owned(),
            nonce,
        };
        if read_release_intent(&path, id)?.is_some_and(|existing| existing != intent) {
            return Err(crate::invalid("release intent does not match grant"));
        }
        replace(
            &File::open(&directory)?,
            &path,
            &serde_json::to_vec(&intent)?,
        )?;
        // Establish the parent entry even when a previous writer saw an unsynced directory.
        self.sync_directory()
    }

    pub fn clear_release_intent(&self, id: &str) {
        // A surviving intent is safe to repair. Never clear another job's marker.
        let _ = fs::remove_file(self.root.join(RELEASE_INTENTS).join(id));
    }

    pub fn boot_evidence(&self) -> Option<BootEvidence> {
        BootEvidence::read(&self.salt)
    }

    pub fn grant(
        &self,
        id: &str,
        record: &mut Record,
        now: u64,
        boot: Option<&BootEvidence>,
    ) -> io::Result<SpawnPermit> {
        let nonce = random()?;
        record.nonce = Some(nonce);
        record.phase = Phase::Granted;
        record.boot = boot.cloned();
        record
            .audit
            .as_mut()
            .expect("queued jobs have an audit")
            .granted_ms = Some(now);
        self.write(id, record)?;
        Ok(SpawnPermit(id.to_owned(), nonce))
    }

    fn replace(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        replace(&self.directory, path, data)
    }

    pub(crate) fn ids(&self) -> io::Result<Vec<String>> {
        self.scan_ids(|_| {})
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn replay_inventory(&self) -> io::Result<ReplayInventory> {
        let mut observations = Vec::new();
        let ids = self.scan_ids(|name| observations.extend(parse_observation_name(name)))?;
        Ok(ReplayInventory { ids, observations })
    }

    fn scan_ids(&self, mut observe_name: impl FnMut(&str)) -> io::Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let name = entry?.file_name();
            if let Some(name) = name.to_str() {
                if name.starts_with(OBSERVATION_PREFIX) {
                    observe_name(name);
                } else if let Some(id) = name.strip_suffix(".json") {
                    check_id(id)?;
                    ids.push(id.to_owned());
                } else if name.starts_with(".record-") {
                    fs::remove_file(self.root.join(name))?;
                }
            }
        }
        Ok(ids)
    }

    fn output_paths(&self, id: &str) -> [PathBuf; 2] {
        output_paths(&self.root, id)
    }

    pub fn sync_directory(&self) -> io::Result<()> {
        self.directory.sync_all()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn open_output(&self, id: &str) -> io::Result<Option<[File; 2]>> {
        let [out, err] = self.output_paths(id);
        match (File::open(out), File::open(err)) {
            (Ok(out), Ok(err)) => Ok(Some([out, err])),
            (Err(e), _) | (_, Err(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            (Err(e), _) | (_, Err(e)) => Err(e),
        }
    }

    pub fn prune_helper_observation(&self, _id: &str, _nonce: Option<[u8; 16]>) {
        #[cfg(any(target_os = "macos", test))]
        if let Some(nonce) = _nonce
            && let Err(error) = unlink_helper_observation(&self.directory, _id, nonce)
        {
            let _ = writeln!(
                io::stderr().lock(),
                "chill: could not prune job {_id} helper observation: {error}"
            );
        }
    }

    pub fn prune_output(&self, id: &str) -> io::Result<()> {
        prune_output(&self.root, &self.directory, id)
    }
}

fn open_release_marker(path: &Path) -> io::Result<Option<File>> {
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) if file.metadata()?.is_file() => Ok(Some(file)),
        Ok(_) => Err(crate::invalid("release intent must be a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_release_intent(path: &Path, id: &str) -> io::Result<Option<ReleaseIntent>> {
    check_id(id)?;
    let Some(file) = open_release_marker(path)? else {
        return Ok(None);
    };
    let intent: ReleaseIntent = serde_json::from_reader(file)?;
    if intent.id != id {
        return Err(crate::invalid(
            "release intent ID does not match its filename",
        ));
    }
    Ok(Some(intent))
}

pub fn read_record(root: &Path, id: &str) -> io::Result<Option<Record>> {
    match File::open(root.join(format!("{id}.json"))) {
        Ok(file) => Ok(Some(serde_json::from_reader(file)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn replace(directory: &File, path: &Path, data: &[u8]) -> io::Result<()> {
    let mut temp = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempfile_in(path.parent().expect("record path has a parent"))?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    directory.sync_all()
}

fn output_paths(root: &Path, id: &str) -> [PathBuf; 2] {
    [
        root.join(format!("{id}.out")),
        root.join(format!("{id}.err")),
    ]
}

pub fn create_output(root: &Path, id: &str) -> io::Result<[File; 2]> {
    let [out, err] = output_paths(root, id);
    let mut files = OpenOptions::new();
    files.write(true).create_new(true).mode(0o600);
    let stdout = files.open(&out)?;
    let stderr = files.open(err).inspect_err(|_| {
        let _ = fs::remove_file(&out);
    })?;
    Ok([stdout, stderr])
}

pub fn prune_output(root: &Path, directory: &File, id: &str) -> io::Result<()> {
    let mut removed = false;
    for file in output_paths(root, id) {
        match fs::remove_file(file) {
            Ok(()) => removed = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if removed {
        directory.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn random_hex_id_is_a_valid_protocol_id() {
        let id = super::random_hex_id().unwrap();
        crate::protocol::check_id(&id).unwrap();
        assert_ne!(id, super::random_hex_id().unwrap());
    }
}
