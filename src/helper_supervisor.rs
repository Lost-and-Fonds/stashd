//! Private entry point run inside the helper sandbox, before app bootstrap.

use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::Command;

pub const ENTRY: &str = "--internal-helper-supervisor";
pub const PATH: &str = "/stashd-helper-supervisor";
pub const STARTED: u8 = 1;
pub const EXITED: u8 = 2;
pub const FAILED: u8 = 3;

// Private launch data travels over the existing status socket, never through
// prlimit/bwrap command lines, environment, plugin RPC or the tool's stdin.
#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct Environment {
    pub name: String,
    pub value: String,
}

pub(crate) fn credential_name(name: &str) -> bool {
    name.len() <= 96
        && name.strip_prefix("STASHD_CREDENTIAL_").is_some_and(|key| {
            !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
}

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
    let mut command = Command::new(program);
    let mut data = Vec::new();
    (&mut report).take(128 * 1024).read_to_end(&mut data)?;
    if !data.is_empty() {
        let binding: Environment = serde_json::from_slice(&data)?;
        if !credential_name(&binding.name) {
            return Err(io::Error::other("Invalid helper binding"));
        }
        command.env(binding.name, binding.value);
    }
    let mut child = command.args(args).spawn()?;
    report.write_all(&[STARTED])?;
    match child.wait()?.code() {
        Some(code) => report.write_all(&[EXITED, code as u8]),
        None => report.write_all(&[FAILED, 0]),
    }
}
