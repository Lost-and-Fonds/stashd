use std::fs::File;
use std::io::{self, Seek};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use icu_casemap::CaseMapper;
use laravel::{Error, Result};
use rustix::fs::{
    AtFlags, CWD, Dir, FlockOperation, Mode, OFlags, ResolveFlags, flock, linkat, mkdirat, openat2,
};

use crate::records_and_archives::{Evidence, publication_boundary};

pub fn fold(value: &str) -> String {
    CaseMapper::new().fold_string(value).into_owned()
}

pub struct Destination {
    path: PathBuf,
    directory: File,
}

impl Destination {
    pub fn open(path: PathBuf) -> Result<Self> {
        let mut directory = File::open("/")?;
        for component in path.iter().skip(1) {
            let name = component
                .to_str()
                .ok_or_else(|| Error::msg("Broadcast root must be UTF-8"))?;
            directory = child_directory(&directory, name, true)?;
        }
        Ok(Self { path, directory })
    }

    pub fn try_lock(&self) -> Result<bool> {
        match flock(&self.directory, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn check_root(&self) -> Result<()> {
        let current = openat2(
            CWD,
            &self.path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?;
        same_inode(&self.directory, &File::from(current))
    }

    pub fn preflight(&self, relative: &str) -> Result<()> {
        self.check_root()?;
        let mut parts = relative.split('/').peekable();
        let mut directory = self.directory.try_clone()?;
        while let Some(part) = parts.next() {
            check_alias(&directory, part)?;
            match open(&directory, part, OFlags::PATH) {
                Ok(child) => {
                    let meta = child.metadata()?;
                    if parts.peek().is_some() && meta.is_dir() {
                        directory = child_directory(&directory, part, false)?;
                    } else if parts.peek().is_some() || !meta.is_file() {
                        return Err(Error::msg("Unsafe Broadcast destination entry"));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub fn stage(&self, relative: &str, mut stream: File, evidence: Evidence) -> Result<Staged> {
        let (directory, name) = self.parent(relative, true)?;
        check_alias(&directory, &name)?;
        let file = match open(&directory, &name, OFlags::PATH) {
            Ok(existing) => {
                if !existing.metadata()?.is_file() {
                    return Err(Error::msg("Broadcast destination must be a regular file"));
                }
                if Evidence::measure(File::open(fd_path(&existing))?)? != evidence {
                    return Err(Error::msg("Broadcast cannot replace differing bytes"));
                }
                Pending::Existing(existing)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // An unnamed inode cannot leave an orphan workspace on SIGKILL.
                let mut file = File::from(openat2(
                    &directory,
                    ".",
                    OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
                    Mode::RUSR | Mode::WUSR,
                    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
                )?);
                io::copy(&mut stream, &mut file)?;
                file.rewind()?;
                if Evidence::measure(&file)? != evidence {
                    return Err(Error::msg("Broadcast staging differs from archived bytes"));
                }
                publication_boundary("broadcast-staged");
                Pending::New(file)
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Staged {
            directory,
            name,
            file,
            evidence,
        })
    }

    fn parent(&self, relative: &str, create: bool) -> Result<(File, String)> {
        self.check_root()?;
        let mut parts = relative.split('/').peekable();
        let mut directory = self.directory.try_clone()?;
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                return Ok((directory, part.to_owned()));
            }
            if create {
                check_alias(&directory, part)?;
            }
            directory = child_directory(&directory, part, create)?;
        }
        Err(Error::msg("Empty Broadcast destination"))
    }
}

enum Pending {
    Existing(File),
    New(File),
}

pub struct Staged {
    directory: File,
    name: String,
    file: Pending,
    pub evidence: Evidence,
}

#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Publication {
    Skipped,
    Published,
}

impl Staged {
    pub(super) fn publish(&self, destination: &Destination, relative: &str) -> Result<Publication> {
        let (directory, _) = destination.parent(relative, false)?;
        same_inode(&self.directory, &directory)?;
        match &self.file {
            Pending::Existing(existing) => {
                let current = open(&directory, &self.name, OFlags::PATH)?;
                same_inode(&current, existing)?;
                Ok(Publication::Skipped)
            }
            Pending::New(file) => {
                linkat(
                    CWD,
                    fd_path(file),
                    &directory,
                    &self.name,
                    AtFlags::SYMLINK_FOLLOW,
                )?;
                Ok(Publication::Published)
            }
        }
    }
}

fn check_alias(directory: &File, name: &str) -> Result<()> {
    let folded = fold(name);
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        if let Ok(candidate) = entry.file_name().to_str()
            && candidate != name
            && (candidate.eq_ignore_ascii_case(name)
                || (!candidate.is_ascii() || !name.is_ascii()) && fold(candidate) == folded)
        {
            return Err(Error::msg("Case-folding destination collision"));
        }
    }
    Ok(())
}

fn fd_path(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

fn same_inode(before: &File, after: &File) -> Result<()> {
    let (before, after) = (before.metadata()?, after.metadata()?);
    if before.dev() != after.dev() || before.ino() != after.ino() {
        return Err(Error::msg("Broadcast destination changed during execution"));
    }
    Ok(())
}

fn open(parent: &File, name: &str, flags: OFlags) -> io::Result<File> {
    Ok(File::from(openat2(
        parent,
        name,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?))
}

fn child_directory(parent: &File, name: &str, create: bool) -> Result<File> {
    if create {
        match mkdirat(parent, name, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(open(parent, name, OFlags::DIRECTORY | OFlags::RDONLY)?)
}
