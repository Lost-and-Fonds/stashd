use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use laravel::{Error, Result};
use rustix::fs::{CWD, Dir, Mode, OFlags, ResolveFlags, openat2};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const BATCH: usize = 100;
const DIRECTORY: OFlags = OFlags::DIRECTORY;

pub fn root_path(path: PathBuf, allow_missing: bool) -> Result<PathBuf> {
    if !path.is_absolute()
        || path
            .as_os_str()
            .as_encoded_bytes()
            .split(|byte| *byte == b'/')
            .any(|part| matches!(part, b"." | b".."))
    {
        return Err(Error::msg(
            "Filesystem roots must be absolute and cannot traverse . or ..",
        ));
    }
    let mut canonical = PathBuf::new();
    for component in path.components() {
        canonical.push(component);
        match fs::symlink_metadata(&canonical) {
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if allow_missing && error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(Error::msg(
                    "Filesystem root traverses a symlink or non-directory",
                ));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(canonical)
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Cursor {
    frames: Vec<Frame>,
    skipped: u64,
    first: Option<String>,
    root_device: u64,
    root_inode: u64,
}

#[derive(Clone, Deserialize, Serialize)]
struct Frame {
    path: String,
    position: usize,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Coverage {
    Exhaustive,
    Partial { excluded: u64, first: String },
}

pub enum Progress {
    More(Cursor),
    Finished(Coverage),
}

#[derive(Serialize)]
pub struct Observation {
    pub(super) id: String,
    relative_path: String,
    size: u64,
    mtime: i64,
}

pub struct Scan {
    root: PathBuf,
    directory: File,
    cursor: Cursor,
    stack: Vec<Option<(File, Dir)>>,
}

impl Scan {
    pub fn resume(root: PathBuf, cursor: Option<Cursor>) -> Result<Self> {
        let directory = File::from(openat2(
            CWD,
            &root,
            DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?);
        let identity = directory.metadata()?;
        let cursor = cursor.unwrap_or_else(|| Cursor {
            frames: vec![Frame {
                path: String::new(),
                position: 0,
            }],
            skipped: 0,
            first: None,
            root_device: identity.dev(),
            root_inode: identity.ino(),
        });
        if cursor.root_device != identity.dev() || cursor.root_inode != identity.ino() {
            return Err(Error::msg(
                "Input root changed since the durable checkpoint",
            ));
        }
        let stack = (0..cursor.frames.len()).map(|_| None).collect();
        Ok(Self {
            root,
            directory,
            cursor,
            stack,
        })
    }

    pub fn next_batch(&mut self) -> Result<(Vec<Observation>, Progress)> {
        self.verify_root()?;
        let mut items = Vec::new();
        let mut visited = 0;
        while let Some(frame) = self.cursor.frames.last_mut() {
            let slot = self.stack.last_mut().expect("matching directory frame");
            if slot.is_none() {
                let opened = if frame.path.is_empty() {
                    self.directory.try_clone()
                } else {
                    open_relative(&self.directory, &frame.path, DIRECTORY)
                };
                let (file, mut entries) =
                    match opened.and_then(|file| Ok((Dir::read_from(&file)?, file))) {
                        Ok((entries, file)) => (file, entries),
                        Err(error) if frame.path.is_empty() => return Err(error.into()),
                        Err(_) => {
                            self.skip("Directory unavailable");
                            self.pop();
                            continue;
                        }
                    };
                if frame.position > 0 && entries.nth(frame.position - 1).transpose()?.is_none() {
                    self.skip("Directory shortened before resume");
                    self.pop();
                    continue;
                }
                *slot = Some((file, entries));
            }
            let (parent, entries) = slot.as_mut().expect("directory was opened");
            let Some(entry) = entries.next().transpose()? else {
                self.pop();
                continue;
            };
            frame.position += 1;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let found = name
                .to_str()
                .ok()
                .filter(|name| valid_name(name))
                .map(|name| {
                    let path = if frame.path.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{}/{name}", frame.path)
                    };
                    (name, path)
                });
            if let Some((name, path)) = found {
                // Only an already-open parent descriptor and a validated
                // immediate child name are used for filesystem observations.
                if let Ok(file) = open_relative(parent, name, OFlags::PATH)
                    && let Ok(meta) = file.metadata()
                {
                    if meta.is_dir() {
                        match open_relative(parent, name, DIRECTORY)
                            .and_then(|file| Ok((Dir::read_from(&file)?, file)))
                        {
                            Ok((entries, file)) => {
                                self.cursor.frames.push(Frame { path, position: 0 });
                                self.stack.push(Some((file, entries)));
                            }
                            Err(_) => self.skip("Directory unavailable"),
                        }
                    } else if meta.is_file() {
                        if File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).is_err() {
                            self.skip("Regular file is unreadable");
                        } else {
                            items.push(Observation {
                                id: format!("{:x}", Sha256::digest(path.as_bytes())),
                                relative_path: path,
                                size: meta.len(),
                                mtime: meta.mtime(),
                            });
                        }
                    } else {
                        self.skip("Special or linked filesystem entry excluded");
                    }
                } else {
                    self.skip("Entry unavailable or not a regular file or directory");
                }
            } else {
                self.skip("Unsupported relative filename");
            }
            visited += 1;
            if visited == BATCH {
                self.verify_root()?;
                return Ok((items, Progress::More(self.cursor.clone())));
            }
        }
        self.verify_root()?;
        let coverage = match self.cursor.first.take() {
            None => Coverage::Exhaustive,
            Some(first) => Coverage::Partial {
                excluded: self.cursor.skipped,
                first,
            },
        };
        Ok((items, Progress::Finished(coverage)))
    }

    fn pop(&mut self) {
        self.cursor.frames.pop();
        self.stack.pop();
    }

    fn skip(&mut self, reason: &str) {
        self.cursor.skipped += 1;
        self.cursor.first.get_or_insert_with(|| reason.to_owned());
    }

    fn verify_root(&self) -> Result<()> {
        let current = File::from(openat2(
            CWD,
            &self.root,
            DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?);
        let original = self.directory.metadata()?;
        let current = current.metadata()?;
        if original.ino() != current.ino() || original.dev() != current.dev() {
            return Err(Error::msg("Input root changed during discovery"));
        }
        Ok(())
    }
}

fn valid_name(name: &str) -> bool {
    !name.contains('\\')
        && !name.bytes().any(|byte| byte.is_ascii_control())
        && !name
            .as_bytes()
            .get(..2)
            .is_some_and(|bytes| bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

pub(super) fn valid_relative(path: &str) -> bool {
    path.split('/')
        .all(|part| !matches!(part, "" | "." | "..") && valid_name(part))
}

fn open_relative(parent: &File, relative: &str, flags: OFlags) -> std::io::Result<File> {
    let access = if flags.contains(OFlags::PATH) {
        OFlags::empty()
    } else {
        OFlags::RDONLY | OFlags::NONBLOCK
    };
    Ok(File::from(openat2(
        parent,
        relative,
        flags | access | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?))
}
