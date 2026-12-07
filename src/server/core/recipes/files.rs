use std::{
    cell::Cell,
    fs::File,
    io::Read,
    os::fd::{AsRawFd, FromRawFd},
    path::{Component, Path},
};

use anyhow::{Context, Result, ensure};
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{AtFlags, OFlag, openat},
    sys::stat::{Mode, SFlag, fstatat},
};

pub const FILE_LIMIT: usize = 1024 * 1024;
const TOTAL_BYTES: usize = 8 * FILE_LIMIT;
const ENTRY_LIMIT: usize = 20_000;

pub struct Files {
    root: File,
    bytes: Cell<usize>,
    operations: Cell<usize>,
}

impl Files {
    pub fn new(root: &Path) -> Result<Self> {
        let root = File::open(root)?;
        ensure!(
            root.metadata()?.is_dir(),
            "repository root is not a directory"
        );
        Ok(Self {
            root,
            bytes: Cell::new(0),
            operations: Cell::new(0),
        })
    }

    fn charge(&self) -> Result<()> {
        let operations = self.operations.get() + 1;
        self.operations.set(operations);
        ensure!(
            operations <= 10_000,
            "repository file operation budget exhausted"
        );
        Ok(())
    }

    fn open(&self, path: &str) -> Result<Option<File>> {
        self.open_as(path, false)
    }

    fn probe(&self, path: &str) -> Result<Option<File>> {
        self.open_as(path, true)
    }

    fn open_as(&self, path: &str, probe: bool) -> Result<Option<File>> {
        self.charge()?;
        validate_path(path)?;
        let mut directory = self.root.try_clone()?;
        let components = Path::new(path)
            .components()
            .filter(|c| *c != Component::CurDir)
            .collect::<Vec<_>>();
        for (index, component) in components.iter().enumerate() {
            let mut flags =
                OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
            if index + 1 < components.len() {
                flags |= OFlag::O_DIRECTORY;
            }
            let fd = match openat(
                Some(directory.as_raw_fd()),
                component.as_os_str(),
                flags,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(Errno::ENOENT) => return Ok(None),
                Err(Errno::ELOOP | Errno::ENOTDIR) if probe => return Ok(None),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("opening repository path {path:?}; symlinks are not allowed")
                    });
                }
            };
            // Takes ownership of the descriptor returned by openat.
            directory = unsafe { File::from_raw_fd(fd) };
            let metadata = directory.metadata()?;
            if probe && !metadata.is_file() && !metadata.is_dir() {
                return Ok(None);
            }
            ensure!(
                metadata.is_file() || metadata.is_dir(),
                "repository path is not a regular file or directory"
            );
        }
        Ok(Some(directory))
    }

    pub fn exists(&self, path: &str) -> Result<bool> {
        Ok(self.probe(path)?.is_some())
    }

    pub fn is_file(&self, path: &str) -> Result<bool> {
        Ok(self
            .probe(path)?
            .map(|file| file.metadata())
            .transpose()?
            .is_some_and(|meta| meta.is_file()))
    }

    pub fn is_dir(&self, path: &str) -> Result<bool> {
        Ok(self
            .probe(path)?
            .map(|file| file.metadata())
            .transpose()?
            .is_some_and(|meta| meta.is_dir()))
    }

    pub fn read(&self, path: &str) -> Result<String> {
        String::from_utf8(self.read_bytes(path)?).context("repository file is not UTF-8")
    }

    pub fn hash(&self, patterns: &[String]) -> Result<String> {
        use sha2::Digest;
        ensure!(
            !patterns.is_empty() && patterns.len() <= 64,
            "files.hash needs 1 to 64 patterns"
        );
        let mut paths = std::collections::BTreeSet::new();
        for pattern in patterns {
            if pattern.contains(['*', '?', '[']) {
                paths.extend(self.glob(pattern)?);
            } else if self.is_file(pattern)? {
                paths.insert(pattern.clone());
            }
        }
        let mut digest = sha2::Sha256::new();
        for path in paths {
            let bytes = self.read_bytes(&path)?;
            digest.update(path.as_bytes());
            digest.update([0]);
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(&bytes);
        }
        Ok(format!("{:x}", digest.finalize()))
    }

    fn read_bytes(&self, path: &str) -> Result<Vec<u8>> {
        let file = self
            .open(path)?
            .with_context(|| format!("repository file {path:?} does not exist"))?;
        ensure!(
            file.metadata()?.is_file(),
            "repository read requires a regular file"
        );
        let mut bytes = Vec::new();
        file.take(FILE_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= FILE_LIMIT, "repository file exceeds 1 MiB");
        let total = self.bytes.get().saturating_add(bytes.len());
        self.bytes.set(total);
        ensure!(total <= TOTAL_BYTES, "repository read budget exceeds 8 MiB");
        Ok(bytes)
    }

    pub fn glob(&self, pattern: &str) -> Result<Vec<String>> {
        self.charge()?;
        validate_path(pattern)?;
        let pattern = glob::Pattern::new(pattern)?;
        let mut entries = Vec::new();
        let mut visited = 0;
        let fresh = openat(
            Some(self.root.as_raw_fd()),
            ".",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        // Takes ownership of a second root descriptor with its own read position.
        let root = unsafe { File::from_raw_fd(fresh) };
        Self::walk(root, "", 0, &mut visited, &mut entries)?;
        entries.retain(|path| {
            pattern.matches_with(
                path,
                glob::MatchOptions {
                    case_sensitive: true,
                    require_literal_separator: true,
                    require_literal_leading_dot: false,
                },
            )
        });
        entries.sort();
        Ok(entries)
    }

    fn walk(
        directory: File,
        prefix: &str,
        depth: usize,
        visited: &mut usize,
        files: &mut Vec<String>,
    ) -> Result<()> {
        ensure!(depth <= 64, "repository directory depth exceeds 64");
        let mut directory = Dir::from(directory)?;
        let fd = directory.as_raw_fd();
        for entry in directory.iter() {
            let entry = entry?;
            let name = entry
                .file_name()
                .to_str()
                .context("repository path is not UTF-8")?;
            if matches!(name, "." | ".." | ".git") {
                continue;
            }
            *visited += 1;
            ensure!(
                *visited <= ENTRY_LIMIT,
                "repository glob exceeds 20000 entries"
            );
            let path = format!("{prefix}{name}");
            ensure!(path.len() <= 4096, "repository path exceeds 4096 bytes");
            let metadata = fstatat(Some(fd), name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
            let kind = SFlag::from_bits_truncate(metadata.st_mode);
            if kind == SFlag::S_IFREG {
                files.push(path);
            } else if kind == SFlag::S_IFDIR {
                let child = openat(
                    Some(fd),
                    name,
                    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )?;
                // Takes ownership of the child-directory descriptor.
                let child = unsafe { File::from_raw_fd(child) };
                Self::walk(child, &format!("{path}/"), depth + 1, visited, files)?;
            }
        }
        Ok(())
    }
}

pub fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && path.len() <= 4096
            && !path.contains('\0')
            && Path::new(path)
                .components()
                .all(|component| match component {
                    Component::CurDir => true,
                    Component::Normal(name) => name != ".git",
                    _ => false,
                }),
        "path must remain within the repository and outside .git"
    );
    Ok(())
}
