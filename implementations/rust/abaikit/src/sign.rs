//! `keygen`, `pubkey` and `sign`: the key that signs an abaigram's
//! releases, and the signed `SHA256SUMS` of a release (contract section
//! 4.6, "A release."). They need no program, no harness and no model.
//!
//! The key file is what Node writes for an ed25519 key, PKCS#8 PEM, so a
//! key made by the TypeScript `abaikit` signs here and the other way round.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ring::signature::{Ed25519KeyPair, KeyPair};

use crate::args::{KeyArgs, SignArgs};
use crate::{Failure, Io};

pub use abai_harness::update::{SIGNATURE_NAME, SUMS_NAME};

/// The key file's name in abai's home.
pub const KEY_FILE: &str = "signing.key";

/// The DER of a PKCS#8 ed25519 private key up to its 32-byte seed.
pub const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

const PEM_BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
const PEM_END: &str = "-----END PRIVATE KEY-----";
const NOT_A_KEY: &str = "not an ed25519 private key in PKCS#8 PEM";

/// Write a line to the error stream as `abaikit-rs <verb>: <message>`, and
/// fail with 1.
pub(crate) fn fail(
    io: &mut Io<'_>,
    verb: &str,
    message: impl std::fmt::Display,
) -> Result<u8, Failure> {
    writeln!(io.err, "abaikit-rs {verb}: {message}")?;
    Ok(1)
}

/// A path with its `.` and `..` parts taken out, as the words say, with
/// no look at the file system.
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The key file: `--key` against the working directory, else
/// `signing.key` in abai's home. An `ABAI_HOME` or `HOME` that is blank is
/// unset.
pub fn key_path(key: Option<&str>, io: &Io<'_>) -> Result<PathBuf, String> {
    if let Some(key) = key {
        return Ok(lexical(&io.cwd.join(key)));
    }
    let set = |name: &str| io.var(name).filter(|value| !value.trim().is_empty());
    if let Some(home) = set("ABAI_HOME") {
        return Ok(PathBuf::from(home).join(KEY_FILE));
    }
    match set("HOME") {
        Some(home) => Ok(PathBuf::from(home).join(".abai").join(KEY_FILE)),
        None => Err("neither ABAI_HOME nor HOME is set".to_string()),
    }
}

/// The PEM of the PKCS#8 DER of an ed25519 seed, as Node writes it.
pub fn pem_of(seed: &[u8; 32]) -> String {
    let mut der = PKCS8_PREFIX.to_vec();
    der.extend_from_slice(seed);
    let text = STANDARD.encode(der);
    let mut pem = format!("{PEM_BEGIN}\n");
    for line in text.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str(PEM_END);
    pem.push('\n');
    pem
}

/// The seed a key file's text holds, or None when it is not an ed25519
/// private key in PKCS#8 PEM.
pub fn seed_of(text: &str) -> Option<[u8; 32]> {
    let mut begun = false;
    let mut ended = false;
    let mut body = String::new();
    for line in text.lines() {
        match line.trim() {
            PEM_BEGIN if !begun => begun = true,
            PEM_END if begun && !ended => ended = true,
            other if begun && !ended => body.extend(other.chars().filter(|c| !c.is_whitespace())),
            "" => {}
            _ => return None,
        }
    }
    if !(begun && ended) {
        return None;
    }
    let der = STANDARD.decode(body).ok()?;
    if der.len() != 48 || der[..16] != PKCS8_PREFIX {
        return None;
    }
    der[16..].try_into().ok()
}

/// `ed25519:` and the base64 of the 32-byte public key, as a manifest's
/// `update` names it.
pub fn public_key_text(pair: &Ed25519KeyPair) -> String {
    format!("ed25519:{}", STANDARD.encode(pair.public_key().as_ref()))
}

/// The key pair in the file, or the reason it is not there.
fn read_key(path: &Path) -> Result<Ed25519KeyPair, String> {
    let bytes = std::fs::read(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "no such file".to_string()
        } else {
            error.to_string()
        }
    })?;
    let seed = std::str::from_utf8(&bytes)
        .ok()
        .and_then(seed_of)
        .ok_or(NOT_A_KEY)?;
    Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|_| NOT_A_KEY.to_string())
}

/// Run `keygen` and return its exit code.
pub fn run_keygen(args: &KeyArgs, io: &mut Io<'_>) -> Result<u8, Failure> {
    let verb = "keygen";
    let path = match key_path(args.key.as_deref(), io) {
        Ok(path) => path,
        Err(reason) => return fail(io, verb, reason),
    };
    let exists = |io: &mut Io<'_>| {
        fail(
            io,
            verb,
            format!(
                "{} exists; a signing key is never overwritten",
                path.display()
            ),
        )
    };
    if path.symlink_metadata().is_ok() {
        return exists(io);
    }
    let mut seed = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut seed)
        .map_err(|_| Failure::Other("no random bytes for a key".to_string()))?;
    let pair = Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|error| Failure::Other(format!("the key could not be made: {error}")))?;

    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty())
        && !dir.exists()
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            builder.mode(0o700);
            if let Err(error) = builder.create(dir) {
                return fail(io, verb, format!("{}: {error}", dir.display()));
            }
            // a directory keygen made is private whatever the umask
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        #[cfg(not(unix))]
        if let Err(error) = builder.create(dir) {
            return fail(io, verb, format!("{}: {error}", dir.display()));
        }
    }
    let mut options = std::fs::OpenOptions::new();
    // a file made between the look above and here is not overwritten either
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&path)
        .and_then(|mut file| file.write_all(pem_of(&seed).as_bytes()));
    match written {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return exists(io),
        Err(error) => return fail(io, verb, format!("{}: {error}", path.display())),
    }
    writeln!(
        io.err,
        "the signing key is in {}; keep a copy somewhere safe: without it no installed copy accepts another release",
        path.display()
    )?;
    writeln!(io.out, "{}", public_key_text(&pair))?;
    Ok(0)
}

/// Run `pubkey` and return its exit code.
pub fn run_pubkey(args: &KeyArgs, io: &mut Io<'_>) -> Result<u8, Failure> {
    let path = match key_path(args.key.as_deref(), io) {
        Ok(path) => path,
        Err(reason) => return fail(io, "pubkey", reason),
    };
    match read_key(&path) {
        Ok(pair) => {
            writeln!(io.out, "{}", public_key_text(&pair))?;
            Ok(0)
        }
        Err(reason) => fail(io, "pubkey", format!("{}: {reason}", path.display())),
    }
}

/// Whether a name is one a package may have in `SHA256SUMS`:
/// `^[A-Za-z0-9][A-Za-z0-9._-]*$`.
pub fn is_package_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The file's sha256 in lowercase hexadecimal, streamed, since a package
/// may be large.
pub fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => context.update(&buffer[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// The package names of a `SHA256SUMS` this tool wrote, or None when it is
/// not one: at least one line, a final newline, and every line the hash,
/// two spaces and a package's name.
pub fn sums_names(text: &str) -> Option<Vec<String>> {
    text.strip_suffix('\n')?
        .split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let (hash, rest) = line.split_at_checked(64)?;
            let name = rest.strip_prefix("  ")?;
            let lower_hex = hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            (lower_hex && is_package_name(name)).then(|| name.to_string())
        })
        .collect()
}

/// The names an earlier `SHA256SUMS` lists, as far as they can be read;
/// none when there is no such file.
fn earlier_names(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.split('\n')
        .filter_map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let (hash, rest) = line.split_at_checked(64)?;
            let lower_hex = hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            let name = rest
                .strip_prefix("  ")
                .or_else(|| rest.strip_prefix(" *"))?;
            (lower_hex && !name.is_empty()).then(|| name.to_string())
        })
        .collect()
}

/// How many signatures an earlier `SHA256SUMS.sig` holds: its non-blank lines.
fn earlier_signatures(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| {
            text.split('\n')
                .filter(|line| !line.trim().is_empty())
                .count()
        })
        .unwrap_or(0)
}

/// A temporary name beside a file, for writing it aside first.
fn temp_beside(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(".{name}.{}.tmp", std::process::id()))
}

/// Run `sign` and return its exit code.
pub fn run_sign(args: &SignArgs, io: &mut Io<'_>) -> Result<u8, Failure> {
    let verb = "sign";
    let path = match key_path(args.key.as_deref(), io) {
        Ok(path) => path,
        Err(reason) => {
            return fail(
                io,
                verb,
                format!("{reason}; make one with: abaikit-rs keygen"),
            );
        }
    };
    let pair = match read_key(&path) {
        Ok(pair) => pair,
        Err(reason) => {
            return fail(
                io,
                verb,
                format!(
                    "{}: {reason}; make one with: abaikit-rs keygen",
                    path.display()
                ),
            );
        }
    };
    let signer = public_key_text(&pair);
    if args.add {
        add_signature(args, &pair, &signer, io)
    } else {
        sign_packages(args, &pair, &signer, io)
    }
}

/// `sign --add`: one more signature of an existing `SHA256SUMS`.
fn add_signature(
    args: &SignArgs,
    pair: &Ed25519KeyPair,
    signer: &str,
    io: &mut Io<'_>,
) -> Result<u8, Failure> {
    let verb = "sign";
    let out = lexical(&io.cwd.join(args.out.as_deref().unwrap_or(".")));
    let sums_path = out.join(SUMS_NAME);
    let sig_path = out.join(SIGNATURE_NAME);
    if !sums_path.is_file() {
        return fail(io, verb, format!("{}: not found", sums_path.display()));
    }
    let sums = match std::fs::read(&sums_path) {
        Ok(sums) => sums,
        Err(error) => return fail(io, verb, format!("{}: {error}", sums_path.display())),
    };
    let Some(listed) = std::str::from_utf8(&sums).ok().and_then(sums_names) else {
        return fail(
            io,
            verb,
            format!("{}: not a SHA256SUMS this tool wrote", sums_path.display()),
        );
    };
    writeln!(io.out, "signing: {}", listed.join(", "))?;
    let signature = STANDARD.encode(pair.sign(&sums).as_ref());
    let mut existing = match std::fs::read_to_string(&sig_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return fail(io, verb, format!("{}: {error}", sig_path.display())),
    };
    if existing
        .split('\n')
        .any(|line| line.strip_suffix('\r').unwrap_or(line) == signature)
    {
        writeln!(
            io.out,
            "{} already has the signature by {signer}",
            sig_path.display()
        )?;
        return Ok(0);
    }
    if !existing.is_empty() && !existing.ends_with('\n') {
        existing.push('\n');
    }
    let temp = temp_beside(&out, SIGNATURE_NAME);
    let written = std::fs::write(&temp, format!("{existing}{signature}\n"))
        .and_then(|()| std::fs::rename(&temp, &sig_path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return fail(io, verb, format!("{}: {error}", out.display()));
    }
    writeln!(
        io.out,
        "added a signature by {signer} to {}",
        sig_path.display()
    )?;
    Ok(0)
}

/// `sign <package>...`: a new `SHA256SUMS` of the packages and its signature.
fn sign_packages(
    args: &SignArgs,
    pair: &Ed25519KeyPair,
    signer: &str,
    io: &mut Io<'_>,
) -> Result<u8, Failure> {
    let verb = "sign";
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for given in &args.packages {
        let path = lexical(&io.cwd.join(given));
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name == SUMS_NAME || name == SIGNATURE_NAME {
            return fail(
                io,
                verb,
                format!("{name}: this is the tool's own output, not a package"),
            );
        }
        if !path.is_file() {
            return fail(io, verb, format!("{given}: not a file"));
        }
        if files.iter().any(|(have, _)| *have == name) {
            return fail(io, verb, format!("two files are named {name}"));
        }
        if !is_package_name(&name) {
            return fail(
                io,
                verb,
                format!(
                    "{name}: a package's name is letters, digits, dots, dashes and underscores"
                ),
            );
        }
        files.push((name, path));
    }
    let out = match &args.out {
        Some(out) => lexical(&io.cwd.join(out)),
        None => files[0]
            .1
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| io.cwd.clone()),
    };
    if !out.is_dir() {
        return fail(io, verb, format!("{}: not a directory", out.display()));
    }
    let mut lines: Vec<(String, String)> = Vec::new();
    for (name, path) in &files {
        match hash_file(path) {
            Ok(hash) => lines.push((name.clone(), hash)),
            Err(error) => return fail(io, verb, format!("{}: {error}", path.display())),
        }
    }
    lines.sort();
    let sums: String = lines
        .iter()
        .map(|(name, hash)| format!("{hash}  {name}\n"))
        .collect();
    let sums_path = out.join(SUMS_NAME);
    let sig_path = out.join(SIGNATURE_NAME);
    let dropped: Vec<String> = earlier_names(&sums_path)
        .into_iter()
        .filter(|name| !files.iter().any(|(have, _)| have == name))
        .collect();
    let signatures = earlier_signatures(&sig_path);

    // all or nothing: both are written aside, then put in place
    let sums_temp = temp_beside(&out, SUMS_NAME);
    let sig_temp = temp_beside(&out, SIGNATURE_NAME);
    let signature = STANDARD.encode(pair.sign(sums.as_bytes()).as_ref());
    let written = std::fs::write(&sums_temp, &sums)
        .and_then(|()| std::fs::write(&sig_temp, format!("{signature}\n")))
        .and_then(|()| std::fs::rename(&sig_temp, &sig_path))
        .and_then(|()| std::fs::rename(&sums_temp, &sums_path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&sums_temp);
        let _ = std::fs::remove_file(&sig_temp);
        return fail(io, verb, format!("{}: {error}", out.display()));
    }
    // a release is signed in one run, with all its packages: what the
    // earlier pair held beyond this run is gone
    if !dropped.is_empty() {
        writeln!(
            io.err,
            "abaikit-rs sign: the earlier SHA256SUMS also named {}; they are not in the new one",
            dropped.join(", ")
        )?;
    }
    if signatures > 1 {
        writeln!(
            io.err,
            "abaikit-rs sign: the earlier SHA256SUMS.sig held {signatures} signatures; the new one holds one"
        )?;
    }
    writeln!(
        io.out,
        "wrote {} and {}, signed by {signer}",
        sums_path.display(),
        sig_path.display()
    )?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_goes_to_pem_and_back() {
        let seed: [u8; 32] = std::array::from_fn(|at| at as u8 + 1);
        let pem = pem_of(&seed);
        assert!(pem.starts_with("-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEI"));
        assert!(pem.ends_with("-----END PRIVATE KEY-----\n"));
        assert_eq!(seed_of(&pem), Some(seed));
        assert_eq!(seed_of(&pem.replace('\n', "\r\n")), Some(seed));
        assert_eq!(seed_of("not a key"), None);
        assert_eq!(seed_of(&pem.replace("MC4C", "MC5C")), None);
        assert_eq!(seed_of(&format!("{PEM_BEGIN}\n{PEM_END}\n")), None);
    }

    #[test]
    fn names_and_sums_are_what_the_updater_reads() {
        assert!(is_package_name("p-1.4.0-x86_64-unknown-linux-gnu.tar.gz"));
        assert!(!is_package_name(".hidden") && !is_package_name("a b") && !is_package_name(""));
        let hash = "a".repeat(64);
        assert_eq!(
            sums_names(&format!("{hash}  a.tar.gz\r\n{hash}  b\n")),
            Some(vec!["a.tar.gz".to_string(), "b".to_string()])
        );
        assert_eq!(sums_names(""), None);
        assert_eq!(sums_names("\n"), None);
        assert_eq!(sums_names(&format!("{hash}  a")), None);
        assert_eq!(sums_names(&format!("{hash} *a\n")), None);
        assert_eq!(sums_names(&format!("{}  a\n", "A".repeat(64))), None);
        assert_eq!(lexical(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
    }
}
