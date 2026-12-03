use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use laravel::{Error, Result};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use serde::{Deserialize, Serialize};

use super::capacity::Bundle;
use super::telemetry::Workload;

const FILE: &str = "operations-capacity-v1.json";
const MAX_AGE_SECONDS: i64 = 30 * 60;
const MAX_BYTES: u64 = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OperatingPoints {
    pub envelope: Bundle,
    pub targets: BTreeMap<Workload, u32>,
    recorded: jiff::Timestamp,
}

impl OperatingPoints {
    pub fn new(envelope: Bundle, targets: BTreeMap<Workload, u32>) -> Self {
        Self {
            envelope,
            targets,
            recorded: jiff::Timestamp::now(),
        }
    }

    pub fn read(directory: &Path) -> Result<Option<Self>> {
        let fd = match openat2(
            CWD,
            directory.join(FILE),
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(Error::msg("Operations hint is not a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Error::msg("Operations hint exceeds size limit"));
        }
        let hint: Self = serde_json::from_slice(&bytes)?;
        let age = jiff::Timestamp::now().as_second() - hint.recorded.as_second();
        Ok((0..=MAX_AGE_SECONDS).contains(&age).then_some(hint))
    }

    pub fn save(self, directory: &Path) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, &self)?;
        file.flush()?;
        file.persist(directory.join(FILE))
            .map_err(|error| error.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_hint_is_discarded() {
        let directory = tempfile::tempdir().unwrap();
        let mut hint = OperatingPoints::new(Bundle::default(), [(Workload::Fixity, 3)].into());
        hint.recorded = jiff::Timestamp::UNIX_EPOCH;
        hint.save(directory.path()).unwrap();
        assert!(OperatingPoints::read(directory.path()).unwrap().is_none());
        OperatingPoints::new(Bundle::default(), [(Workload::Fixity, 3)].into())
            .save(directory.path())
            .unwrap();
        assert_eq!(
            OperatingPoints::read(directory.path())
                .unwrap()
                .unwrap()
                .targets[&Workload::Fixity],
            3
        );
    }
}
