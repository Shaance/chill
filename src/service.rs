//! Package lifecycle for the single per-user macOS scheduler.
use std::{
    env,
    ffi::{CStr, OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::{
    LEGACY_STATE_DIR, STATE_DIR, client, invalid,
    protocol::{
        Admission, Reply, Request,
        peer::{peer_credentials, socket_option},
        read_frame, send_frame,
    },
    scheduler,
    server::SOCKET,
    storage::{self, Storage},
};

// An installed service is recognized by its label, staged executable and exact plist bytes.
const LABEL: &str = "dev.shaance.workstation-coordinator";
const EXECUTABLE: &str = "service-workstation-coordinator";
const START_TIMEOUT: Duration = Duration::from_secs(8);
const IO_TIMEOUT: Duration = Duration::from_secs(2);

struct Package {
    root: PathBuf,
    agents: PathBuf,
    domain: String,
    uid: u32,
}

struct Loaded {
    pid: Option<libc::pid_t>,
}

#[derive(PartialEq, Eq)]
enum Plist {
    Absent,
    Matched,
    Other,
}

pub fn handle(root: &Path, args: &[OsString]) -> io::Result<i32> {
    let [action] = args else {
        return client::service(root, args);
    };
    let Some(action) = action.to_str() else {
        return client::service(root, args);
    };
    if !matches!(action, "install" | "status" | "resume" | "remove") {
        return client::service(root, args);
    }

    let package = Package::new(root)?;
    if matches!(action, "status" | "resume") && package.plist_state()? != Plist::Matched {
        return client::service(root, args);
    }
    if action == "status" {
        return package.status().or_else(|_| client::service(root, args));
    }
    if action == "remove" && !package.agents.exists() {
        return Err(invalid("no managed LaunchAgent is installed"));
    }

    let lifecycle = package.lock(action == "install")?;
    let installed = package.installed()?;
    if !installed && action == "resume" {
        return Err(invalid(
            "the LaunchAgent installation changed; check service status",
        ));
    }
    let loaded = match package.loaded() {
        Err(_) if action == "resume" => return client::service(root, args),
        loaded => loaded?,
    };
    if !installed && loaded.is_some() {
        return Err(invalid(
            "the LaunchAgent label is already loaded without our plist",
        ));
    }
    match action {
        "install" => package.install(installed, loaded, &lifecycle),
        "resume" => package.resume(loaded, &lifecycle),
        "remove" => package.remove(installed, loaded, &lifecycle),
        _ => unreachable!("service status handled separately"),
    }?;
    Ok(0)
}

impl Package {
    fn new(root: &Path) -> io::Result<Self> {
        let root = root.canonicalize()?;
        storage::private_dir(&root)?;
        // SAFETY: geteuid takes no arguments.
        let uid = unsafe { libc::geteuid() };
        let agents = user_home(uid)?.join("Library/LaunchAgents");
        Ok(Self {
            root,
            agents,
            domain: format!("gui/{uid}"),
            uid,
        })
    }

    fn plist_path(&self) -> PathBuf {
        self.agents.join(format!("{LABEL}.plist"))
    }

    fn executable(&self) -> PathBuf {
        self.root.join(EXECUTABLE)
    }

    fn plist(&self) -> io::Result<String> {
        let program = xml_path(&self.executable())?;
        let state = xml_path(&self.root)?;
        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\"><dict>\n\
             <key>Label</key><string>{LABEL}</string>\n\
             <key>ProgramArguments</key><array><string>{program}</string><string>serve</string></array>\n\
             <key>EnvironmentVariables</key><dict><key>{LEGACY_STATE_DIR}</key><string>{state}</string></dict>\n\
             <key>RunAtLoad</key><true/>\n\
             <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
             </dict></plist>\n"
        ))
    }

    fn plist_state(&self) -> io::Result<Plist> {
        let path = self.plist_path();
        match fs::symlink_metadata(&path) {
            Ok(info) if info.is_file() && info.uid() == self.uid && info.mode() & 0o022 == 0 => {
                let Ok(expected) = self.plist() else {
                    return Ok(Plist::Other);
                };
                if fs::read(path)? == expected.as_bytes() {
                    Ok(Plist::Matched)
                } else {
                    Ok(Plist::Other)
                }
            }
            Ok(_) => Ok(Plist::Other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Plist::Absent),
            Err(error) => Err(error),
        }
    }

    fn installed(&self) -> io::Result<bool> {
        match self.plist_state()? {
            Plist::Matched => Ok(true),
            Plist::Absent => Ok(false),
            Plist::Other => {
                let mut message = format!(
                    "refusing a foreign or modified LaunchAgent plist. Set {STATE_DIR} to the \
                     original state directory and run service remove with the retained trusted \
                     executable from the previous installation."
                );
                if self.has_executable().unwrap_or(false) {
                    message.push_str(&format!(
                        " If the selected directory is the original one, run its staged copy \
                         \"${STATE_DIR}/{EXECUTABLE}\" service remove."
                    ));
                }
                Err(invalid(message))
            }
        }
    }

    fn has_executable(&self) -> io::Result<bool> {
        match fs::symlink_metadata(self.executable()) {
            Ok(info)
                if info.is_file() && info.uid() == self.uid && info.mode() & 0o777 == 0o700 =>
            {
                Ok(true)
            }
            Ok(_) => Err(invalid(
                "service executable is not an owner-only regular file",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn lock(&self, create_agents: bool) -> io::Result<File> {
        if self.uid == 0 {
            return Err(invalid("the LaunchAgent must be managed as its GUI user"));
        }
        if create_agents {
            fs::create_dir_all(&self.agents)?;
        }
        let info = fs::symlink_metadata(&self.agents)?;
        if !info.is_dir() || info.uid() != self.uid || info.mode() & 0o022 != 0 {
            return Err(invalid(
                "LaunchAgents must be an owner-controlled directory",
            ));
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600)
            .open(self.agents.join(format!(".{LABEL}.lock")))?;
        let info = lock.metadata()?;
        if !info.is_file() || info.uid() != self.uid || info.mode() & 0o777 != 0o600 {
            return Err(invalid(
                "service lifecycle lock is not an owner-only regular file",
            ));
        }
        lock.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => {
                io::Error::other("another service lifecycle operation is in progress")
            }
            fs::TryLockError::Error(error) => error,
        })?;
        Ok(lock)
    }

    fn target(&self) -> String {
        format!("{}/{LABEL}", self.domain)
    }

    fn registered(&self) -> io::Result<bool> {
        let exact = launchctl(["print", &self.target()])?;
        // launchctl uses 113 for an unknown service. Ignore the undocumented print text.
        if exact.status.code() == Some(113) {
            success(launchctl(["print", &self.domain])?, "find GUI domain")?;
            return Ok(false);
        }
        success(exact, "locate LaunchAgent")?;
        Ok(true)
    }

    fn loaded(&self) -> io::Result<Option<Loaded>> {
        if !self.registered()? {
            return Ok(None);
        }
        let listing = success(launchctl(["list"])?, "read LaunchAgent PID")?;
        let listing = std::str::from_utf8(&listing.stdout).map_err(io::Error::other)?;
        let pid = listing
            .lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                let pid = fields.next()?;
                let _status = fields.next()?;
                (fields.next() == Some(LABEL) && fields.next().is_none()).then_some(pid)
            })
            .ok_or_else(|| {
                invalid(
                    "LaunchAgent PID is unavailable in this bootstrap context; use a GUI terminal",
                )
            })?;
        let pid = if pid == "-" {
            None
        } else {
            Some(
                pid.parse::<libc::pid_t>()
                    .ok()
                    .filter(|pid| *pid > 0)
                    .ok_or_else(|| invalid("invalid LaunchAgent PID"))?,
            )
        };
        Ok(Some(Loaded { pid }))
    }

    fn request(&self, loaded: &Loaded, request: Request) -> io::Result<Option<Admission>> {
        let expected = loaded
            .pid
            .ok_or_else(|| invalid("LaunchAgent is loaded without a running process"))?;
        let stream = UnixStream::connect(self.root.join(SOCKET))?;
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        let (uid, _) = peer_credentials(&stream)?;
        let mut peer: libc::pid_t = 0;
        socket_option(&stream, libc::SOL_LOCAL, libc::LOCAL_PEERPID, &mut peer)?;
        if uid != Some(self.uid) || peer != expected || executable_path(peer)? != self.executable()
        {
            return Err(invalid(
                "socket identity does not match the managed LaunchAgent",
            ));
        }
        if !self.has_executable()? {
            return Err(invalid("the managed service executable is missing"));
        }
        send_frame(&mut &stream, &request)?;
        match read_frame(&mut BufReader::new(stream))? {
            Reply::Admission(value) => Ok(value),
            Reply::Error(error) => Err(io::Error::other(error)),
            _ => Err(invalid(
                "LaunchAgent returned an unexpected admission reply",
            )),
        }
    }

    fn status(&self) -> io::Result<i32> {
        let installed = self.installed()?;
        let loaded = self.loaded()?;
        let reachable = loaded
            .as_ref()
            .filter(|_| installed)
            .and_then(|loaded| self.request(loaded, Request::Admission(None)).ok());
        print_status(installed, loaded.as_ref(), reachable);
        Ok(0)
    }

    fn start(&self, loaded: Option<Loaded>, lifecycle: &File) -> io::Result<Loaded> {
        if loaded.as_ref().and_then(|job| job.pid).is_none() {
            drop(Storage::lock(&self.root)?);
            let output = match loaded {
                Some(_) => mutate_launchctl(
                    lifecycle,
                    [OsStr::new("kickstart"), OsStr::new(&self.target())],
                )?,
                None => mutate_launchctl(
                    lifecycle,
                    [
                        OsStr::new("bootstrap"),
                        OsStr::new(&self.domain),
                        self.plist_path().as_os_str(),
                    ],
                )?,
            };
            success(output, "start LaunchAgent")?;
        }
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if let Some(loaded) = self.loaded()?
                && self.request(&loaded, Request::Admission(None)).is_ok()
            {
                return Ok(loaded);
            }
            if Instant::now() >= deadline {
                return Err(invalid(
                    "LaunchAgent is loaded but did not confirm its socket identity",
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn resume(&self, loaded: Option<Loaded>, lifecycle: &File) -> io::Result<()> {
        self.ensure_offline_executable(&loaded)?;
        let loaded = self.start(loaded, lifecycle)?;
        let admission = self.request(&loaded, Request::Admission(None))?;
        if admission != Some(Admission::Retiring) {
            match self.open_admission(&loaded) {
                Err(_)
                    if admission.is_none()
                        && matches!(
                            self.request(&loaded, Request::Admission(None)),
                            Ok(Some(Admission::Retiring))
                        ) => {}
                result => return result,
            }
        }

        let storage = self.retire_and_stop(Some(loaded), lifecycle)?;
        storage.write_admission(Admission::Paused)?;
        drop(storage);
        let loaded = self.start(None, lifecycle)?;
        self.open_admission(&loaded)
    }

    fn open_admission(&self, loaded: &Loaded) -> io::Result<()> {
        let admission = self.request(loaded, Request::Admission(Some(Admission::Open)))?;
        if admission != Some(Admission::Open) {
            return Err(invalid("LaunchAgent did not confirm open admission"));
        }
        print_status(true, Some(loaded), Some(admission));
        Ok(())
    }

    fn install(&self, installed: bool, loaded: Option<Loaded>, lifecycle: &File) -> io::Result<()> {
        if self.root.join(SOCKET).as_os_str().as_encoded_bytes().len() >= 104 {
            return Err(invalid(
                "state directory path is too long for the macOS control socket",
            ));
        }
        if !installed {
            let plist = self.plist()?;
            let storage = Storage::lock(&self.root)?;
            let current = fs::read(env::current_exe()?)?;
            let has_executable = self.has_executable()?;
            if has_executable && fs::read(self.executable())? != current {
                return Err(invalid("refusing an existing unowned service executable"));
            }
            write_plist(&self.plist_path(), &plist)?;
            File::open(&self.agents)?.sync_all()?;
            if !has_executable {
                self.copy_executable(&storage, &current)?;
            }
        } else {
            self.ensure_offline_executable(&loaded)?;
        }
        let loaded = self.start(loaded, lifecycle)?;
        let admission = self.request(&loaded, Request::Admission(None))?;
        print_status(true, Some(&loaded), Some(admission));
        Ok(())
    }

    fn copy_executable(&self, storage: &Storage, bytes: &[u8]) -> io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.root)?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(self.executable())?;
        storage.sync_directory()
    }

    fn ensure_offline_executable(&self, loaded: &Option<Loaded>) -> io::Result<()> {
        if self.has_executable()? {
            return Ok(());
        }
        if loaded.as_ref().and_then(|job| job.pid).is_some() {
            return Err(invalid("running service executable is missing"));
        }
        let storage = Storage::lock(&self.root)?;
        self.copy_executable(&storage, &fs::read(env::current_exe()?)?)
    }

    fn unload(&self, lifecycle: &File) -> io::Result<()> {
        let command = mutate_launchctl(
            lifecycle,
            [OsStr::new("bootout"), OsStr::new(&self.target())],
        )?;
        let deadline = Instant::now() + START_TIMEOUT;
        while self.registered()? {
            if Instant::now() >= deadline {
                success(command, "boot out LaunchAgent")?;
                return Err(invalid("LaunchAgent still loaded after bootout"));
            }
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn retire_and_stop(&self, loaded: Option<Loaded>, lifecycle: &File) -> io::Result<Storage> {
        if let Some(job) = &loaded
            && job.pid.is_some()
        {
            if self.request(job, Request::Retire)? != Some(Admission::Retiring) {
                return Err(invalid("LaunchAgent did not authorize removal"));
            }
            self.unload(lifecycle)?;
            let deadline = Instant::now() + START_TIMEOUT;
            let storage = loop {
                match Storage::lock(&self.root) {
                    Err(err)
                        if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(100));
                    }
                    result => break result?,
                }
            };
            if storage.admission()? != Admission::Retiring {
                return Err(invalid("LaunchAgent retirement was not durable"));
            }
            return Ok(storage);
        }

        // A dormant label may still start. Fence both a respawn and a
        // foreground daemon before checking grants and closing admission.
        let storage = Storage::lock(&self.root)?;
        scheduler::startup::retire_offline(&storage)?;
        if loaded.is_some() {
            self.unload(lifecycle)?;
        }
        Ok(storage)
    }

    fn remove(&self, installed: bool, loaded: Option<Loaded>, lifecycle: &File) -> io::Result<()> {
        if installed {
            let storage = self.retire_and_stop(loaded, lifecycle)?;
            if self.has_executable()? {
                fs::remove_file(self.executable())?;
                storage.sync_directory()?;
            }
            fs::remove_file(self.plist_path())?;
            File::open(&self.agents)?.sync_all()?;
            storage.write_admission(Admission::Paused)?;
        } else {
            if self.has_executable()? {
                return Err(invalid(
                    "refusing to remove a service executable without its plist",
                ));
            }
            let storage = Storage::lock(&self.root)?;
            if storage.admission()? == Admission::Retiring {
                // Complete a removal interrupted after unlinking the plist.
                File::open(&self.agents)?.sync_all()?;
                storage.write_admission(Admission::Paused)?;
            }
        }
        print_status(false, None, None);
        Ok(())
    }
}

fn user_home(uid: u32) -> io::Result<PathBuf> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buffer = [0u8; 16 * 1024];
    let mut result = std::ptr::null_mut();
    // SAFETY: all output pointers refer to writable buffers for this call.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            entry.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    if result.is_null() {
        return Err(invalid("could not resolve the GUI user's home directory"));
    }
    // SAFETY: successful lookup returned an initialized result with a string in buffer.
    let home = unsafe { CStr::from_ptr((*result).pw_dir) };
    let path = Path::new(OsStr::from_bytes(home.to_bytes()));
    if !path.is_absolute() {
        return Err(invalid("the GUI user's home must be absolute"));
    }
    Ok(path.to_owned())
}

fn executable_path(pid: libc::pid_t) -> io::Result<PathBuf> {
    let mut bytes = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: proc_pidpath receives a pointer to the writable buffer of the indicated size.
    if unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) } <= 0 {
        return Err(io::Error::last_os_error());
    }
    let bytes = CStr::from_bytes_until_nul(&bytes).map_err(io::Error::other)?;
    Path::new(OsStr::from_bytes(bytes.to_bytes())).canonicalize()
}

fn write_plist(path: &Path, plist: &str) -> io::Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().expect("plist has a parent"))?;
    temp.write_all(plist.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path)?;
    Ok(())
}

fn launchctl<const N: usize>(args: [&str; N]) -> io::Result<Output> {
    Command::new("/bin/launchctl").args(args).output()
}

fn mutate_launchctl<const N: usize>(lifecycle: &File, args: [&OsStr; N]) -> io::Result<Output> {
    // Keep the same lock open until launchctl finishes even if the caller
    // dies. A separate group keeps terminal interrupts with the caller.
    Command::new("/bin/sh")
        .args([
            "-c",
            "/bin/launchctl \"$@\" </dev/null; exit $?",
            "launchctl",
        ])
        .args(args)
        .process_group(0)
        .stdin(Stdio::from(lifecycle.try_clone()?))
        .output()
}

fn success(output: Output, operation: &str) -> io::Result<Output> {
    if output.status.success() {
        Ok(output)
    } else {
        Err(io::Error::other(format!(
            "{operation}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

fn print_status(installed: bool, loaded: Option<&Loaded>, admission: Option<Option<Admission>>) {
    println!(
        "installed={} loaded={} reachable={} admission={}",
        installed,
        loaded.is_some(),
        admission.is_some(),
        admission.flatten().map_or("unconfirmed", Admission::label)
    );
}

fn xml_path(path: &Path) -> io::Result<String> {
    let text = path
        .to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .ok_or_else(|| invalid("LaunchAgent paths must be UTF-8 without control characters"))?;
    Ok(text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_the_previous_launchagent_plist_byte_for_byte() {
        let agents = tempfile::tempdir().unwrap();
        let package = Package {
            root: PathBuf::from("/private/tmp/chill-preview"),
            agents: agents.path().to_owned(),
            domain: String::new(),
            uid: agents.path().metadata().unwrap().uid(),
        };
        let path = agents
            .path()
            .join("dev.shaance.workstation-coordinator.plist");
        let previous = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>dev.shaance.workstation-coordinator</string>
<key>ProgramArguments</key><array><string>/private/tmp/chill-preview/service-workstation-coordinator</string><string>serve</string></array>
<key>EnvironmentVariables</key><dict><key>WORKSTATION_COORDINATOR_STATE_DIR</key><string>/private/tmp/chill-preview</string></dict>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
</dict></plist>
"#;
        write_plist(&path, previous).unwrap();

        assert_eq!(package.plist().unwrap().as_bytes(), previous.as_bytes());
        assert!(matches!(package.plist_state().unwrap(), Plist::Matched));
    }
}
