use std::{io, os::unix::net::UnixStream};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::AsRawFd;

pub fn peer_credentials(stream: &UnixStream) -> io::Result<(Option<u32>, i32)> {
    #[cfg(target_os = "macos")]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: live socket fd and two valid writable pointers.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((Some(uid), 0))
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        socket_option(stream, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred)?;
        Ok((Some(cred.uid), cred.pid))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = stream;
        Ok((None, 0))
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn socket_option<T>(
    stream: &UnixStream,
    level: i32,
    option: i32,
    value: &mut T,
) -> io::Result<()> {
    let size = size_of::<T>() as libc::socklen_t;
    let mut len = size;
    // SAFETY: the buffer is writable for len bytes. Callers use only integer C layouts.
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            level,
            option,
            (value as *mut T).cast(),
            &mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if len != size {
        return Err(io::Error::other("unexpected socket credential size"));
    }
    Ok(())
}
