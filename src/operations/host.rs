use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use laravel::config::Section;
use laravel::{Error, Result, task};
use rustix::fs::{CWD, FlockOperation, Mode, OFlags, ResolveFlags, flock, openat2};

#[derive(Clone, Section)]
pub(crate) struct HostConfig {
    #[env("STASHD_OPERATIONS_LOCK")]
    lock: Option<PathBuf>,
}

impl HostConfig {
    /// The operator provisions one stable inode and shares it across host mount namespaces.
    pub(crate) async fn lock(&self, exclusive: bool) -> Result<Option<File>> {
        let explicit = self.lock.is_some();
        let path = self
            .lock
            .clone()
            .unwrap_or_else(|| "/run/lock/stashd-operations".into());
        let deployment = laravel::config()
            .section::<crate::plugins::CapacityConfig>()
            .deployment()
            .map(std::path::Path::to_owned);
        task::spawn_blocking(move || {
            if !path.is_absolute() {
                return Err(Error::msg(
                    "STASHD_OPERATIONS_LOCK requires an absolute path",
                ));
            }
            let opened = openat2(
                CWD,
                path,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            );
            let file = match opened {
                Ok(fd) => File::from(fd),
                Err(rustix::io::Errno::NOENT) if !explicit && !exclusive => return Ok(None),
                Err(rustix::io::Errno::NOENT) if !explicit => {
                    return Err(Error::msg("Provision /run/lock/stashd-operations or set STASHD_OPERATIONS_LOCK to the shared host lock file"));
                }
                Err(error) => return Err(error.into()),
            };
            if !file.metadata()?.is_file() {
                return Err(Error::msg("STASHD_OPERATIONS_LOCK must be a regular file"));
            }
            let mode = if exclusive {
                FlockOperation::NonBlockingLockExclusive
            } else {
                FlockOperation::NonBlockingLockShared
            };
            match flock(&file, mode) {
                Ok(()) => {
                    let mut binding = String::new();
                    (&file).take(4097).read_to_string(&mut binding)?;
                    let configured = deployment.as_deref().and_then(std::path::Path::to_str);
                    if binding.len() > 4096
                        || deployment.is_some() && configured.is_none()
                        || configured.unwrap_or("") != binding.trim_end_matches('\n')
                    {
                        return Err(Error::msg("The host lock must name the configured plugin cgroup, or be empty for local-only execution"));
                    }
                    Ok(Some(file))
                }
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    Err(Error::msg("Operations host capacity is already owned"))
                }
                Err(error) => Err(error.into()),
            }
        })
        .await?
    }
}
