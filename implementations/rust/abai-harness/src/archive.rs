//! The package of a Rust abaigram: a gzip of a tar that holds one
//! directory. `abaikit-rs pack` writes it and the updater unpacks it, so
//! only what the one writes is what the other accepts: plain files and
//! directories under one top directory, with ustar names. A link, a device
//! or a path that leaves the top directory is refused.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

const BLOCK: usize = 512;
/// The most entries a package may hold.
const MAX_ENTRIES: usize = 100_000;

/// One file or directory of a package, by its path inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The path, with `/` between its parts and none at its ends.
    pub path: String,
    /// The permission bits.
    pub mode: u32,
    /// The bytes of a file; None for a directory.
    pub data: Option<Vec<u8>>,
}

fn octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    field[..width].copy_from_slice(&text.as_bytes()[text.len() - width..]);
    field[width] = 0;
}

/// A path as ustar holds it: the last 100 bytes as the name, what is
/// before them (up to 155 bytes, cut at a `/`) as the prefix.
fn split_name(path: &str) -> Result<(&str, &str), String> {
    if path.len() <= 100 {
        return Ok(("", path));
    }
    for (at, byte) in path.bytes().enumerate() {
        if byte == b'/' && at <= 155 && path.len() - at - 1 <= 100 {
            return Ok((&path[..at], &path[at + 1..]));
        }
    }
    Err(format!("{path} is too long a path for a package"))
}

fn header(entry: &Entry) -> Result<[u8; BLOCK], String> {
    let mut block = [0u8; BLOCK];
    let stored = if entry.data.is_none() {
        format!("{}/", entry.path)
    } else {
        entry.path.clone()
    };
    let (prefix, name) = split_name(&stored)?;
    block[..name.len()].copy_from_slice(name.as_bytes());
    octal(&mut block[100..108], u64::from(entry.mode & 0o7777));
    octal(&mut block[108..116], 0);
    octal(&mut block[116..124], 0);
    octal(
        &mut block[124..136],
        entry.data.as_ref().map_or(0, |data| data.len() as u64),
    );
    octal(&mut block[136..148], 0);
    block[148..156].fill(b' ');
    block[156] = if entry.data.is_some() { b'0' } else { b'5' };
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    block[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    let sum: u32 = block.iter().map(|byte| u32::from(*byte)).sum();
    let text = format!("{sum:06o}\0 ");
    block[148..156].copy_from_slice(text.as_bytes());
    Ok(block)
}

/// The tar of the entries, in their order.
pub fn tar(entries: &[Entry]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for entry in entries {
        checked_path(&entry.path)?;
        out.extend_from_slice(&header(entry)?);
        if let Some(data) = &entry.data {
            out.extend_from_slice(data);
            out.resize(out.len().div_ceil(BLOCK) * BLOCK, 0);
        }
    }
    out.resize(out.len() + 2 * BLOCK, 0);
    Ok(out)
}

/// The gzip of the tar of the entries: a package.
pub fn tar_gz(entries: &[Entry]) -> Result<Vec<u8>, String> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(&tar(entries)?)
        .and_then(|()| encoder.finish())
        .map_err(|error| format!("the package could not be compressed: {error}"))
}

/// A path of a package as its parts, or why it is not one: relative, with
/// no empty part, no `.` and no `..`.
fn checked_path(path: &str) -> Result<PathBuf, String> {
    let bad = || format!("{path:?} is not a path a package may hold");
    if path.is_empty() || path.contains('\0') || path.contains('\\') {
        return Err(bad());
    }
    let mut out = PathBuf::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(bad());
        }
        out.push(part);
    }
    if out
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        Ok(out)
    } else {
        Err(bad())
    }
}

fn field_text(field: &[u8]) -> Result<&str, String> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).map_err(|_| "a name in the package is not text".to_string())
}

fn field_octal(field: &[u8]) -> Result<u64, String> {
    let text = field_text(field)?.trim();
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| "a number in the package is not one".to_string())
}

/// Read exactly one block; false at the end of the input.
fn read_block(input: &mut dyn Read, block: &mut [u8; BLOCK]) -> Result<bool, String> {
    let mut filled = 0;
    while filled < BLOCK {
        match input.read(&mut block[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err("the package ends in the middle of a block".to_string()),
            Ok(count) => filled += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("the package could not be read: {error}")),
        }
    }
    Ok(true)
}

/// Unpack a package into `dest`, which exists and is empty. Every entry
/// must be under the directory `top`; the bytes written are at most
/// `max_bytes`. On an error `dest` holds what was written so far, and is
/// the caller's to remove.
pub fn unpack(file: &Path, dest: &Path, top: &str, max_bytes: u64) -> Result<(), String> {
    let opened = std::fs::File::open(file)
        .map_err(|error| format!("{} could not be opened: {error}", file.display()))?;
    let mut input = flate2::read::GzDecoder::new(std::io::BufReader::new(opened));
    let mut block = [0u8; BLOCK];
    let mut written: u64 = 0;
    // a directory gets the mode it was packed with once everything in it is written
    let mut directories: Vec<(PathBuf, u32)> = Vec::new();
    for _ in 0..MAX_ENTRIES {
        if !read_block(&mut input, &mut block)? || block.iter().all(|byte| *byte == 0) {
            #[cfg(unix)]
            for (path, mode) in directories.iter().rev() {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode))
                    .map_err(|error| format!("{} could not be written: {error}", path.display()))?;
            }
            return Ok(());
        }
        let stored: u32 = field_octal(&block[148..156])?
            .try_into()
            .map_err(|_| "a checksum in the package is not one".to_string())?;
        let sum: u32 = block
            .iter()
            .enumerate()
            .map(|(at, byte)| {
                if (148..156).contains(&at) {
                    32
                } else {
                    u32::from(*byte)
                }
            })
            .sum();
        if stored != sum {
            return Err("a header in the package does not match its checksum".to_string());
        }
        let name = field_text(&block[..100])?;
        let prefix = field_text(&block[345..500])?;
        let full = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let size = field_octal(&block[124..136])?;
        let mode = (field_octal(&block[100..108])? & 0o777) as u32;
        let directory = match block[156] {
            b'0' | 0 => false,
            b'5' => true,
            other => {
                return Err(format!(
                    "{full} is neither a file nor a directory (type {})",
                    char::from(other)
                ));
            }
        };
        let relative = checked_path(full.strip_suffix('/').unwrap_or(&full))?;
        if relative.components().next() != Some(Component::Normal(top.as_ref())) {
            return Err(format!("{full} is not under {top}/"));
        }
        let path = dest.join(&relative);
        if directory {
            if size != 0 {
                return Err(format!("{full} is a directory with contents"));
            }
            std::fs::create_dir_all(&path)
                .map_err(|error| format!("{} could not be made: {error}", path.display()))?;
            directories.push((path, mode));
            continue;
        }
        written = written.saturating_add(size);
        if written > max_bytes {
            return Err(format!(
                "the package unpacks to more than {max_bytes} bytes"
            ));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("{} could not be made: {error}", parent.display()))?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        let mut out = options
            .open(&path)
            .map_err(|error| format!("{} could not be written: {error}", path.display()))?;
        let copied = std::io::copy(&mut (&mut input).take(size), &mut out)
            .map_err(|error| format!("{} could not be written: {error}", path.display()))?;
        if copied != size {
            return Err("the package ends in the middle of a file".to_string());
        }
        // on the disk before the release is put in use
        out.sync_all()
            .map_err(|error| format!("{} could not be written: {error}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // the mode asked for, whatever the process's mask made of it
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .map_err(|error| format!("{} could not be written: {error}", path.display()))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        let padding = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
        std::io::copy(&mut (&mut input).take(padding), &mut std::io::sink())
            .map_err(|error| format!("the package could not be read: {error}"))?;
    }
    Err("the package holds too many entries".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("abai-archive-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file(path: &str, mode: u32, data: &[u8]) -> Entry {
        Entry {
            path: path.to_string(),
            mode,
            data: Some(data.to_vec()),
        }
    }

    fn directory(path: &str) -> Entry {
        Entry {
            path: path.to_string(),
            mode: 0o755,
            data: None,
        }
    }

    fn unpacked(name: &str, entries: &[Entry]) -> (PathBuf, Result<(), String>) {
        let dir = scratch(name);
        let package = dir.join("p.tar.gz");
        std::fs::write(&package, tar_gz(entries).unwrap()).unwrap();
        let dest = dir.join("out");
        std::fs::create_dir(&dest).unwrap();
        let result = unpack(&package, &dest, "demo", 1 << 20);
        (dest, result)
    }

    #[test]
    fn a_package_unpacks_to_what_was_packed_with_its_modes() {
        let long = format!("demo/{}/deep.txt", "d".repeat(120));
        let (dest, result) = unpacked(
            "round",
            &[
                directory("demo"),
                directory("demo/bin"),
                file("demo/bin/demo", 0o755, b"binary"),
                file("demo/abaigram.yaml", 0o644, b"name: demo\n"),
                file("demo/empty", 0o600, b""),
                file("demo/block", 0o644, &[7u8; 512]),
                file(&long, 0o644, b"deep"),
            ],
        );
        result.unwrap();
        assert_eq!(
            std::fs::read(dest.join("demo/bin/demo")).unwrap(),
            b"binary"
        );
        assert_eq!(
            std::fs::read(dest.join("demo/abaigram.yaml")).unwrap(),
            b"name: demo\n"
        );
        assert_eq!(std::fs::read(dest.join("demo/empty")).unwrap(), b"");
        assert_eq!(
            std::fs::read(dest.join("demo/block")).unwrap(),
            vec![7u8; 512]
        );
        assert_eq!(std::fs::read(dest.join(&long)).unwrap(), b"deep");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &str| {
                std::fs::metadata(dest.join(path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777
            };
            assert_eq!(mode("demo/bin/demo"), 0o755);
            assert_eq!(mode("demo/abaigram.yaml"), 0o644);
            assert_eq!(mode("demo/empty"), 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn directories_get_the_mode_they_were_packed_with() {
        use std::os::unix::fs::PermissionsExt;
        let with_mode = |path: &str, mode: u32| Entry {
            path: path.to_string(),
            mode,
            data: None,
        };
        let (dest, result) = unpacked(
            "dir-modes",
            &[
                directory("demo"),
                with_mode("demo/private", 0o750),
                with_mode("demo/readonly", 0o555),
                file("demo/readonly/inside", 0o644, b"inside"),
            ],
        );
        let mode = |path: &str| {
            std::fs::metadata(dest.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        let private = mode("demo/private");
        let readonly = mode("demo/readonly");
        let inside = std::fs::read(dest.join("demo/readonly/inside"));
        // so the directory can be removed
        let _ = std::fs::set_permissions(
            dest.join("demo/readonly"),
            std::fs::Permissions::from_mode(0o755),
        );
        let _ = std::fs::remove_dir_all(dest.parent().unwrap());
        result.unwrap();
        assert_eq!(private, 0o750);
        assert_eq!(readonly, 0o555);
        assert_eq!(inside.unwrap(), b"inside");
    }

    #[test]
    fn a_path_outside_the_top_directory_is_refused() {
        let (_, result) = unpacked("outside", &[file("other/x", 0o644, b"x")]);
        assert!(result.unwrap_err().contains("is not under demo/"));
        let (_, result) = unpacked("bare", &[file("x", 0o644, b"x")]);
        assert!(result.unwrap_err().contains("is not under demo/"));
    }

    #[test]
    fn a_path_with_dots_cannot_be_packed_or_unpacked() {
        for path in ["demo/../x", "demo/./x", "/demo/x", "demo//x", "demo/x/", ""] {
            assert!(tar(&[file(path, 0o644, b"x")]).is_err(), "{path}");
        }
        // a hand-made header that the writer would not make
        let mut bytes = tar(&[file("demo/aa/x", 0o644, b"x")]).unwrap();
        bytes[5..7].copy_from_slice(b"..");
        let sum: u32 = bytes[..BLOCK]
            .iter()
            .enumerate()
            .map(|(at, byte)| {
                if (148..156).contains(&at) {
                    32
                } else {
                    u32::from(*byte)
                }
            })
            .sum();
        bytes[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let dir = scratch("dots");
        let package = dir.join("p.tar.gz");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&bytes).unwrap();
        std::fs::write(&package, encoder.finish().unwrap()).unwrap();
        let dest = dir.join("out");
        std::fs::create_dir(&dest).unwrap();
        let error = unpack(&package, &dest, "demo", 1 << 20).unwrap_err();
        assert!(
            error.contains("is not a path a package may hold"),
            "{error}"
        );
        assert!(!dir.join("x").exists());
    }

    #[test]
    fn a_link_is_refused() {
        let mut bytes = tar(&[file("demo/link", 0o644, b"")]).unwrap();
        bytes[156] = b'2';
        let sum: u32 = bytes[..BLOCK]
            .iter()
            .enumerate()
            .map(|(at, byte)| {
                if (148..156).contains(&at) {
                    32
                } else {
                    u32::from(*byte)
                }
            })
            .sum();
        bytes[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let dir = scratch("link");
        let package = dir.join("p.tar.gz");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&bytes).unwrap();
        std::fs::write(&package, encoder.finish().unwrap()).unwrap();
        let dest = dir.join("out");
        std::fs::create_dir(&dest).unwrap();
        let error = unpack(&package, &dest, "demo", 1 << 20).unwrap_err();
        assert!(error.contains("neither a file nor a directory"), "{error}");
    }

    #[test]
    fn a_changed_header_a_cut_package_and_one_that_is_too_large_are_refused() {
        let dir = scratch("bad");
        let dest = dir.join("out");
        let package = dir.join("p.tar.gz");
        let gz = |bytes: &[u8]| {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(bytes).unwrap();
            encoder.finish().unwrap()
        };
        let good = tar(&[file("demo/x", 0o644, &[1u8; 2000])]).unwrap();
        let attempt = |bytes: &[u8], max: u64| {
            let _ = std::fs::remove_dir_all(&dest);
            std::fs::create_dir(&dest).unwrap();
            std::fs::write(&package, bytes).unwrap();
            unpack(&package, &dest, "demo", max)
        };
        let mut changed = good.clone();
        changed[0] = b'e';
        assert!(
            attempt(&gz(&changed), 1 << 20)
                .unwrap_err()
                .contains("checksum")
        );
        assert!(
            attempt(&gz(&good[..BLOCK + 700]), 1 << 20)
                .unwrap_err()
                .contains("middle of a file")
        );
        assert!(
            attempt(&gz(&good), 1999)
                .unwrap_err()
                .contains("more than 1999 bytes")
        );
        assert!(attempt(b"not gzip", 1 << 20).is_err());
        attempt(&gz(&good), 2000).unwrap();
    }

    #[test]
    fn a_file_is_never_written_over_another() {
        let (_, result) = unpacked(
            "twice",
            &[file("demo/x", 0o644, b"1"), file("demo/x", 0o644, b"2")],
        );
        assert!(result.unwrap_err().contains("could not be written"));
    }
}
