use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub const COUNT: usize = 32;
pub const LINKED_LIMIT: usize = 100;

const STORE: &[u8] = b"/nix/store/";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: String,
    pub size: u64,
    #[serde(default)]
    pub files: u64,
    /// Files that load an interpreter or libraries from `/nix/store`, at most [`LINKED_LIMIT`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nix_linked: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Contents {
    pub files: u64,
    pub nix_linked: Vec<String>,
}

pub fn validate_name(name: &str) -> Result<()> {
    crate::server::core::repo_config::validate_recipe_name(name)
        .with_context(|| format!("invalid artifact name {name:?}"))?;
    ensure!(
        !name.starts_with(['.', '-']),
        "artifact names must not start with . or -"
    );
    Ok(())
}

pub fn file_name(name: &str) -> String {
    format!("{name}.tar")
}

/// Counts the regular files of a tar archive and finds the ones that need `/nix/store`.
pub fn inspect(path: &Path) -> Result<Contents> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let mut contents = Contents::default();
    let (mut long_name, mut pax_path) = (None, None);
    let mut header = [0u8; 512];
    let mut offset = 0;
    while offset + 512 <= length {
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut header)?;
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let size = number(&header[124..136])?;
        let data = offset + 512;
        let padded = size
            .checked_next_multiple_of(512)
            .context("tar entry size overflow")?;
        offset = data
            .checked_add(padded)
            .context("tar entry size overflow")?;
        ensure!(offset <= length, "the artifact archive is truncated");
        match header[156] {
            b'L' => long_name = Some(text(&mut file, data, size)?),
            b'x' => pax_path = pax(&text(&mut file, data, size)?),
            b'g' | b'K' => {}
            kind => {
                let name = pax_path
                    .take()
                    .or(long_name.take())
                    .unwrap_or_else(|| ustar_name(&header));
                if matches!(kind, 0 | b'0' | b'7') {
                    contents.files += 1;
                    if contents.nix_linked.len() < LINKED_LIMIT
                        && nix_linked(&mut file, data, size)?
                    {
                        contents.nix_linked.push(name);
                    }
                }
            }
        }
    }
    Ok(contents)
}

fn number(field: &[u8]) -> Result<u64> {
    if field[0] & 0x80 != 0 {
        return field[1..]
            .iter()
            .try_fold(u64::from(field[0] & 0x7f), |value, byte| {
                value
                    .checked_mul(256)
                    .map(|value| value | u64::from(*byte))
                    .context("tar size overflow")
            });
    }
    let digits = std::str::from_utf8(field)?.trim_matches(['\0', ' ']);
    if digits.is_empty() {
        return Ok(0);
    }
    Ok(u64::from_str_radix(digits, 8)?)
}

fn text(file: &mut File, offset: u64, size: u64) -> Result<String> {
    ensure!(size <= 1 << 20, "tar metadata entry exceeds 1 MiB");
    let bytes = read(file, offset, size as usize)?;
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

fn pax(records: &str) -> Option<String> {
    records.lines().find_map(|record| {
        let (_, field) = record.split_once(' ')?;
        field.strip_prefix("path=").map(str::to_owned)
    })
}

fn ustar_name(header: &[u8; 512]) -> String {
    let field = |bytes: &[u8]| {
        let end = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    };
    let name = field(&header[..100]);
    let prefix = field(&header[345..500]);
    if &header[257..263] == b"ustar\0" && !prefix.is_empty() {
        format!("{prefix}/{name}")
    } else {
        name
    }
}

fn read(file: &mut File, offset: u64, length: usize) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// A file inside the archive, read only within its own bounds.
struct Entry<'a> {
    file: &'a mut File,
    start: u64,
    size: u64,
}

impl Entry<'_> {
    fn read(&mut self, offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        match (offset.checked_add(length), self.start.checked_add(offset)) {
            (Some(end), Some(file_offset)) if end <= self.size && length <= 1 << 20 => {
                Ok(Some(read(self.file, file_offset, length as usize)?))
            }
            _ => Ok(None),
        }
    }

    fn string(&mut self, offset: u64, limit: u64) -> Result<Option<Vec<u8>>> {
        let length = limit.min(4096).min(self.size.saturating_sub(offset));
        Ok(self.read(offset, length)?.map(|mut bytes| {
            bytes.truncate(
                bytes
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(bytes.len()),
            );
            bytes
        }))
    }
}

fn nix_linked(file: &mut File, start: u64, size: u64) -> Result<bool> {
    let mut entry = Entry { file, start, size };
    let Some(magic) = entry.read(0, 16.min(size))? else {
        return Ok(false);
    };
    if let Some(line) = magic.strip_prefix(b"#!") {
        let line = entry.string(2, 256)?.unwrap_or_else(|| line.to_vec());
        return Ok(line.trim_ascii_start().starts_with(STORE));
    }
    if magic.len() < 16 || &magic[..4] != b"\x7fELF" {
        return Ok(false);
    }
    elf(&mut entry, magic[4] == 2, magic[5] == 2).or(Ok(false))
}

fn elf(entry: &mut Entry, wide: bool, big: bool) -> Result<bool> {
    let integer = |bytes: &[u8]| -> u64 {
        let mut value = 0u64;
        for index in 0..bytes.len() {
            let byte = if big {
                bytes[index]
            } else {
                bytes[bytes.len() - 1 - index]
            };
            value = value << 8 | u64::from(byte);
        }
        value
    };
    let word = if wide { 8 } else { 4 };
    let header = entry
        .read(0, if wide { 64 } else { 52 })?
        .context("short ELF header")?;
    let (table, size, count) = if wide {
        (
            integer(&header[32..40]),
            integer(&header[54..56]),
            integer(&header[56..58]),
        )
    } else {
        (
            integer(&header[28..32]),
            integer(&header[42..44]),
            integer(&header[44..46]),
        )
    };
    ensure!(
        count <= 4096 && size >= if wide { 56 } else { 32 },
        "invalid program headers"
    );
    let mut loads = Vec::new();
    let mut dynamic = None;
    for index in 0..count {
        let ph_offset = index
            .checked_mul(size)
            .and_then(|off| table.checked_add(off))
            .context("ELF program header offset overflow")?;
        let item = entry
            .read(ph_offset, size)?
            .context("short program header")?;
        let field = |offset: usize| integer(&item[offset..offset + word]);
        let (offset, address, length) = if wide {
            (field(8), field(16), field(32))
        } else {
            (field(4), field(8), field(16))
        };
        match integer(&item[..4]) {
            1 => loads.push((offset, address, length)),
            2 => dynamic = Some((offset, length)),
            3 if entry
                .string(offset, length)?
                .is_some_and(|path| path.starts_with(STORE)) =>
            {
                return Ok(true);
            }
            _ => {}
        }
    }
    let Some((offset, length)) = dynamic else {
        return Ok(false);
    };
    let pair = 2 * word as u64;
    let (mut strings, mut paths) = (None, Vec::new());
    for index in 0..(length / pair).min(4096) {
        let dyn_offset = index
            .checked_mul(pair)
            .and_then(|off| offset.checked_add(off))
            .context("ELF dynamic entry offset overflow")?;
        let item = entry
            .read(dyn_offset, pair)?
            .context("short dynamic entry")?;
        let (tag, value) = (integer(&item[..word]), integer(&item[word..]));
        match tag {
            0 => break,
            5 => strings = Some(value),
            1 | 15 | 29 => paths.push(value),
            _ => {}
        }
    }
    let Some(address) = strings else {
        return Ok(false);
    };
    let Some(base) = loads
        .iter()
        .find(|(_, start, length)| (*start..start.saturating_add(*length)).contains(&address))
        .and_then(|(offset, start, _)| {
            address
                .checked_sub(*start)
                .and_then(|delta| offset.checked_add(delta))
        })
    else {
        bail!("the string table is outside every loaded segment");
    };
    for path in paths {
        let Some(str_offset) = base.checked_add(path) else {
            continue;
        };
        let found = entry.string(str_offset, 4096)?.unwrap_or_default();
        if found.windows(STORE.len()).any(|window| window == STORE) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_plain_file_names() {
        for name in ["dist", "app-1.2_x86.64", "a"] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
        for name in [
            "",
            ".",
            "..",
            ".hidden",
            "-x",
            "a/b",
            "a b",
            &"x".repeat(65),
        ] {
            assert!(validate_name(name).is_err(), "{name}");
        }
    }

    fn elf(interpreter: Option<&str>, dynamic: &[(u64, &str)]) -> Vec<u8> {
        let mut image = vec![0u8; 2048];
        image[..4].copy_from_slice(b"\x7fELF");
        image[4] = 2;
        image[5] = 1;
        image[32..40].copy_from_slice(&64u64.to_le_bytes());
        image[54..56].copy_from_slice(&56u16.to_le_bytes());
        image[56..58].copy_from_slice(&3u16.to_le_bytes());
        let base = 0x40_0000u64;
        let mut header = |index: usize, kind: u32, offset: u64, length: u64| {
            let at = 64 + index * 56;
            image[at..at + 4].copy_from_slice(&kind.to_le_bytes());
            image[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
            image[at + 16..at + 24].copy_from_slice(&(base + offset).to_le_bytes());
            image[at + 32..at + 40].copy_from_slice(&length.to_le_bytes());
        };
        header(0, 1, 0, 2048);
        if let Some(path) = interpreter {
            header(1, 3, 256, path.len() as u64 + 1);
        }
        header(2, 2, 1024, 16 * (dynamic.len() as u64 + 2));
        if let Some(path) = interpreter {
            image[256..256 + path.len()].copy_from_slice(path.as_bytes());
        }
        let mut strings = 513;
        let mut entries = vec![(5u64, base + 512)];
        for (tag, value) in dynamic {
            image[strings..strings + value.len()].copy_from_slice(value.as_bytes());
            entries.push((*tag, (strings - 512) as u64));
            strings += value.len() + 1;
        }
        for (index, (tag, value)) in entries.iter().enumerate() {
            let at = 1024 + index * 16;
            image[at..at + 8].copy_from_slice(&tag.to_le_bytes());
            image[at + 8..at + 16].copy_from_slice(&value.to_le_bytes());
        }
        image
    }

    fn archive(files: &[(&str, Vec<u8>)], format: &str) -> Result<(tempfile::TempDir, Contents)> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("root");
        for (name, bytes) in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, bytes)?;
        }
        let tar = directory.path().join("artifact.tar");
        let status = std::process::Command::new("tar")
            .arg(format!("--format={format}"))
            .arg("-cf")
            .arg(&tar)
            .arg("-C")
            .arg(&root)
            .arg(".")
            .status()?;
        ensure!(status.success(), "tar failed");
        let mut contents = inspect(&tar)?;
        contents.nix_linked.sort();
        Ok((directory, contents))
    }

    #[test]
    fn archives_mark_files_that_need_the_nix_store() -> Result<()> {
        let store = "/nix/store/00000000000000000000000000000000-glibc/lib/ld-linux-x86-64.so.2";
        let deep = format!("{}tool", "nested/".repeat(20));
        let files = [
            ("plain.txt", b"text".to_vec()),
            ("bin/interpreted", elf(Some(store), &[])),
            (
                "bin/system",
                elf(Some("/lib64/ld-linux-x86-64.so.2"), &[(1, "libc.so.6")]),
            ),
            (
                "bin/runpath",
                elf(
                    None,
                    &[(1, "libc.so.6"), (29, "$ORIGIN:/nix/store/x-lib/lib")],
                ),
            ),
            (
                "bin/needed",
                elf(None, &[(1, "/nix/store/x-lib/lib/libz.so.1")]),
            ),
            ("bin/static", elf(None, &[])),
            (
                "bin/script",
                b"#! /nix/store/x-bash/bin/bash\necho\n".to_vec(),
            ),
            ("bin/portable", b"#!/bin/sh\necho\n".to_vec()),
            (deep.as_str(), elf(Some(store), &[])),
        ];
        for format in ["gnu", "posix"] {
            let (_directory, contents) = archive(&files, format)?;
            assert_eq!(contents.files, 9, "{format}");
            let mut expected = vec![
                "./bin/interpreted".to_owned(),
                "./bin/needed".into(),
                "./bin/runpath".into(),
                "./bin/script".into(),
                format!("./{deep}"),
            ];
            expected.sort();
            assert_eq!(contents.nix_linked, expected, "{format}");
        }
        Ok(())
    }

    #[test]
    fn binaries_built_by_nix_are_nix_linked() -> Result<()> {
        let Some(shell) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|directory| directory.join("bash"))
            .find(|path| path.is_file())
            .and_then(|path| path.canonicalize().ok())
            .filter(|path| path.starts_with("/nix/store"))
        else {
            return Ok(());
        };
        let (_directory, contents) = archive(&[("bash", std::fs::read(shell)?)], "gnu")?;
        assert_eq!(contents.nix_linked, ["./bash"]);
        Ok(())
    }

    #[test]
    fn malformed_files_are_not_marked_and_bad_archives_fail() -> Result<()> {
        let mut truncated = elf(Some("/nix/store/x/ld.so"), &[]);
        truncated.truncate(100);
        let mut hostile = elf(None, &[(1, "x")]);
        hostile[1024 + 8..1024 + 16].copy_from_slice(&u64::MAX.to_le_bytes());
        let (_directory, contents) = archive(
            &[
                ("short", truncated),
                ("hostile", hostile),
                ("empty", Vec::new()),
            ],
            "gnu",
        )?;
        assert_eq!((contents.files, contents.nix_linked.len()), (3, 0));
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("broken.tar");
        let mut header = [0u8; 512];
        header[..4].copy_from_slice(b"file");
        header[124..135].copy_from_slice(b"00000077777");
        header[156] = b'0';
        std::fs::write(&path, header)?;
        assert!(inspect(&path).is_err());

        // Base-256 size = u64::MAX must fail cleanly without arithmetic overflow panic.
        let mut overflow_header = [0u8; 512];
        overflow_header[..4].copy_from_slice(b"huge");
        overflow_header[124] = 0x80;
        overflow_header[128..136].copy_from_slice(&u64::MAX.to_be_bytes());
        overflow_header[156] = b'0';
        std::fs::write(&path, overflow_header)?;
        assert!(inspect(&path).is_err());

        // ELF with overflowing phoff must be treated as malformed without panicking.
        let mut overflow_elf = elf(None, &[]);
        overflow_elf[32..40].copy_from_slice(&(u64::MAX - 8).to_le_bytes());
        let (_dir2, contents2) = archive(&[("overflow", overflow_elf)], "gnu")?;
        assert_eq!((contents2.files, contents2.nix_linked.len()), (1, 0));
        Ok(())
    }
}
