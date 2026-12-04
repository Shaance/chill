use crate::{
    protocol::{Admission, Audit, Invocation, Owner, Phase, Release, check_id},
    recovery::BootEvidence,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const RELEASE_INTENT: &str = "release-intent";
const ADMISSION: &str = "admission";
pub const STAGING_PREFIX: &str = ".record-";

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

    pub fn release_intent(&self) -> io::Result<Option<String>> {
        match fs::read_to_string(self.root.join(RELEASE_INTENT)) {
            Ok(id) => {
                check_id(&id)?;
                Ok(Some(id))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn write_release_intent(&self, id: &str) -> io::Result<()> {
        self.replace(&self.root.join(RELEASE_INTENT), id.as_bytes())
    }

    pub fn clear_release_intent(&self) {
        // A surviving intent is safe to repair. Cleanup cannot undo the decision.
        let _ = fs::remove_file(self.root.join(RELEASE_INTENT));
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

    pub fn ids(&self) -> io::Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let name = entry?.file_name();
            if let Some(name) = name.to_str() {
                if let Some(id) = name.strip_suffix(".json") {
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

    pub fn prune_output(&self, id: &str) -> io::Result<()> {
        prune_output(&self.root, &self.directory, id)
    }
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
