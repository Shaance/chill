use std::{
    io::{self, BufReader},
    os::unix::net::UnixStream,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::protocol::socket_option;

pub struct Caller {
    pub pid: u32,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    exit: OwnedFd,
}

#[cfg(target_os = "macos")]
impl Caller {
    pub fn attach(reader: &mut BufReader<UnixStream>, _: i32) -> io::Result<Self> {
        use crate::protocol::{Reply, read_frame, send_frame};

        let (pid, version) = peer_generation(reader.get_ref())?;
        // SAFETY: kqueue takes no arguments and returns an owned, close-on-exec fd.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: ownership was just returned by kqueue.
        let exit = unsafe { OwnedFd::from_raw_fd(fd) };
        let watch = libc::kevent {
            ident: pid as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one initialized change, no event buffer and no event wait.
        if unsafe { libc::kevent(fd, &watch, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
            return Err(io::Error::last_os_error());
        }

        // LOCAL_PEERTOKEN looks up the last peer PID. Require a fresh reply from
        // the same PID generation after registration to fence PID reuse.
        let nonce = format!("{:032x}", u128::from_be_bytes(crate::storage::random()?));
        send_frame(reader.get_mut(), &Reply::ConfirmCaller(nonce.clone()))?;
        if read_frame::<String>(reader)? != nonce
            || peer_generation(reader.get_ref())? != (pid, version)
        {
            return Err(io::Error::other(
                "socket caller identity changed or confirmation failed",
            ));
        }
        Ok(Self { pid, exit })
    }

    pub fn departed(&self) -> io::Result<bool> {
        // SAFETY: kevent is a C struct whose fields allow zero initialization.
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: live kqueue, one writable event and a nonblocking timeout.
        match unsafe {
            libc::kevent(
                self.exit.as_raw_fd(),
                std::ptr::null(),
                0,
                &mut event,
                1,
                &timeout,
            )
        } {
            0 => Ok(false),
            1 if event.flags & libc::EV_ERROR != 0 => {
                Err(io::Error::from_raw_os_error(event.data as i32))
            }
            1 if event.fflags & libc::NOTE_EXIT != 0 => Ok(true),
            1 => Err(io::Error::other("unexpected caller exit event")),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

#[cfg(target_os = "macos")]
fn peer_generation(stream: &UnixStream) -> io::Result<(u32, u32)> {
    let mut token = [0u32; 8]; // Darwin audit_token_t
    socket_option(stream, libc::SOL_LOCAL, libc::LOCAL_PEERTOKEN, &mut token)?;
    if token[5] == 0 {
        return Err(io::Error::other("socket caller PID unavailable"));
    }
    Ok((token[5], token[7])) // audit_token_to_pid / audit_token_to_pidversion
}

#[cfg(target_os = "linux")]
impl Caller {
    pub fn attach(reader: &mut BufReader<UnixStream>, pid: i32) -> io::Result<Self> {
        if pid <= 0 {
            return Err(io::Error::other("socket caller PID unavailable"));
        }
        let mut fd = -1;
        socket_option(
            reader.get_ref(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            &mut fd,
        )?;
        // SAFETY: getsockopt transferred ownership of this close-on-exec pidfd.
        let exit = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self {
            pid: pid as u32,
            exit,
        })
    }

    pub fn departed(&self) -> io::Result<bool> {
        let mut event = libc::pollfd {
            fd: self.exit.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd and a nonblocking timeout.
        match unsafe { libc::poll(&mut event, 1, 0) } {
            0 => Ok(false),
            1 if event.revents & libc::POLLNVAL != 0 => {
                Err(io::Error::from_raw_os_error(libc::EBADF))
            }
            1 if event.revents & libc::POLLERR != 0 => Err(io::Error::from_raw_os_error(libc::EIO)),
            1 if event.revents & (libc::POLLIN | libc::POLLHUP) != 0 => Ok(true),
            1 => Err(io::Error::other("unexpected caller pidfd event")),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl Caller {
    pub fn attach(_: &mut BufReader<UnixStream>, _: i32) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "kernel caller identity unavailable",
        ))
    }

    pub fn departed(&self) -> io::Result<bool> {
        unreachable!("caller handles cannot be created on this platform")
    }
}
