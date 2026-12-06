//! Private entry point run inside the helper sandbox, before app bootstrap.

use std::io::{self, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::Command;

pub const ENTRY: &str = "--internal-helper-supervisor";
pub const PATH: &str = "/stashd-helper-supervisor";
pub const STARTED: u8 = 1;
pub const EXITED: u8 = 2;
pub const FAILED: u8 = 3;

pub fn run() -> io::Result<()> {
    let mut args = std::env::args_os().skip(2);
    let fd: RawFd = args
        .next()
        .and_then(|fd| fd.to_str()?.parse().ok())
        .filter(|fd| *fd >= 3)
        .ok_or(io::Error::other("Missing helper status descriptor"))?;
    let program = args
        .next()
        .ok_or(io::Error::other("Missing helper executable"))?;
    // Do not let the tool inherit the channel or access it through its supervisor.
    // SAFETY: this fresh process exclusively owns its inherited descriptors.
    let mut report = unsafe {
        if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0
            || libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1
        {
            return Err(io::Error::last_os_error());
        }
        UnixStream::from_raw_fd(fd)
    };
    let mut child = Command::new(program).args(args).spawn()?;
    report.write_all(&[STARTED])?;
    match child.wait()?.code() {
        Some(code) => report.write_all(&[EXITED, code as u8]),
        None => report.write_all(&[FAILED, 0]),
    }
}
