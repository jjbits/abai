//! `keygen`, `pubkey`, `sign` and `pack`, run as the built binary in a
//! temporary directory per test: the key file and its format, the signed
//! `SHA256SUMS`, and the package of the `packdemo` example read back as
//! the updater reads it.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use abai_harness::update::{TARGET, installed_copy, signature_verifies, sum_of};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ring::signature::{Ed25519KeyPair, KeyPair};

const BIN: &str = env!("CARGO_BIN_EXE_abaikit-rs");

/// `cargo build` with these arguments, without what cargo set for this
/// test binary: a dependency's build script would see it as a change.
fn cargo_build(args: &[&str]) {
    let mut build = Command::new(env!("CARGO"));
    build
        .args(["build", "--quiet", "--offline"])
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        let per_crate = [
            "CARGO_MANIFEST_",
            "CARGO_PKG_",
            "CARGO_BIN_",
            "CARGO_CRATE_",
        ];
        if per_crate.iter().any(|prefix| name.starts_with(prefix))
            || name == "CARGO_PRIMARY_PACKAGE"
            || name == "CARGO_TARGET_TMPDIR"
        {
            build.env_remove(&name);
        }
    }
    let built = build.status().unwrap();
    assert!(built.success(), "cargo build {args:?} failed");
}

/// The `packdemo` example, built once.
fn packdemo() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            cargo_build(&["-p", "abaikit", "--example", "packdemo"]);
            let path = Path::new(BIN).parent().unwrap().join("examples/packdemo");
            assert!(path.is_file(), "{} is missing", path.display());
            path
        })
        .clone()
}

/// The `abai-harness` binary of this workspace, built once.
fn harness() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            cargo_build(&["-p", "abai-harness", "--bin", "abai-harness"]);
            let path = Path::new(BIN).parent().unwrap().join("abai-harness");
            assert!(path.is_file(), "{} is missing", path.display());
            path
        })
        .clone()
}

/// A temporary directory, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("abaikit-release-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    /// `abaikit-rs <args>` in `cwd`, with HOME in the scratch directory and
    /// no ABAI_HOME, then `env`: the exit code, out and err.
    fn tool_in(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
        let mut tool = Command::new(BIN);
        tool.args(args)
            .current_dir(cwd)
            .env_remove("ABAI_HOME")
            .env("HOME", self.path("home"))
            .env("ABAI_AUTOUPDATE", "off");
        for (name, value) in env {
            tool.env(name, value);
        }
        let done = tool.output().unwrap();
        (
            done.status.code().unwrap_or(-1),
            String::from_utf8(done.stdout).unwrap(),
            String::from_utf8(done.stderr).unwrap(),
        )
    }

    fn tool(&self, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
        self.tool_in(&self.0, args, env)
    }

    /// A new key at `relative`: its public key text.
    fn keygen(&self, relative: &str) -> String {
        let (code, out, err) = self.tool(&["keygen", "--key", relative], &[]);
        assert_eq!(code, 0, "{err}");
        out.trim_end().to_string()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Whether a text is a public key as a manifest names it: `ed25519:` and
/// the canonical padded base64 of 32 bytes.
fn is_public_key(text: &str) -> bool {
    text.strip_prefix("ed25519:").is_some_and(|encoded| {
        STANDARD
            .decode(encoded)
            .is_ok_and(|raw| raw.len() == 32 && STANDARD.encode(&raw) == encoded)
    })
}

/// The files in a directory whose names start with a dot: a temporary
/// file left behind.
fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|item| item.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.'))
        .collect()
}

#[test]
fn keygen_writes_a_private_key_once_and_prints_its_public_key() {
    let dir = Scratch::new("keygen");
    let (code, out, err) = dir.tool(&["keygen", "--key", "keys/signing.key"], &[]);
    assert_eq!(code, 0, "{err}");
    let key = dir.path("keys/signing.key");
    assert_eq!(out.lines().count(), 1);
    assert!(is_public_key(out.trim_end()), "{out}");
    assert_eq!(
        err,
        format!(
            "the signing key is in {}; keep a copy somewhere safe: without it no installed copy accepts another release\n",
            key.display()
        )
    );
    assert_eq!(mode(&key), 0o600);
    assert_eq!(mode(&dir.path("keys")), 0o700);
    let text = std::fs::read_to_string(&key).unwrap();
    assert!(text.starts_with("-----BEGIN PRIVATE KEY-----\n"));
    assert!(text.ends_with("-----END PRIVATE KEY-----\n"));

    // never overwritten
    let (code, out, err) = dir.tool(&["keygen", "--key", "keys/signing.key"], &[]);
    assert_eq!(code, 1);
    assert_eq!(out, "");
    assert_eq!(
        err,
        format!(
            "abaikit-rs keygen: {} exists; a signing key is never overwritten\n",
            key.display()
        )
    );
    assert_eq!(std::fs::read_to_string(&key).unwrap(), text);

    // the default: in ABAI_HOME, else in HOME/.abai
    let abai_home = dir.path("abai-home");
    let (code, _, err) = dir.tool(&["keygen"], &[("ABAI_HOME", abai_home.to_str().unwrap())]);
    assert_eq!(code, 0, "{err}");
    assert!(abai_home.join("signing.key").is_file());
    let (code, _, err) = dir.tool(&["keygen"], &[("ABAI_HOME", "  ")]);
    assert_eq!(code, 0, "{err}");
    assert!(dir.path("home/.abai/signing.key").is_file());
    assert_eq!(mode(&dir.path("home/.abai")), 0o700);
    let (code, _, err) = dir.tool(&["keygen"], &[("HOME", " ")]);
    assert_eq!(code, 1);
    assert_eq!(
        err,
        "abaikit-rs keygen: neither ABAI_HOME nor HOME is set\n"
    );
}

#[test]
fn pubkey_prints_the_public_key_of_a_key_file() {
    let dir = Scratch::new("pubkey");
    let printed = dir.keygen("signing.key");
    let (code, out, _) = dir.tool(&["pubkey", "--key", "signing.key"], &[]);
    assert_eq!(code, 0);
    assert_eq!(out, format!("{printed}\n"));

    let (code, out, err) = dir.tool(&["pubkey", "--key", "missing.key"], &[]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert_eq!(
        err,
        format!(
            "abaikit-rs pubkey: {}: no such file\n",
            dir.path("missing.key").display()
        )
    );
    std::fs::write(
        dir.path("other.key"),
        "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
    )
    .unwrap();
    let (code, _, err) = dir.tool(&["pubkey", "--key", "other.key"], &[]);
    assert_eq!(code, 1);
    assert!(
        err.ends_with(": not an ed25519 private key in PKCS#8 PEM\n"),
        "{err}"
    );
}

#[test]
fn a_key_node_wrote_is_read() {
    let dir = Scratch::new("node");
    let seed: [u8; 32] = std::array::from_fn(|at| at as u8 + 1);
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(&seed);
    let encoded = STANDARD.encode(&der);
    let mut pem = "-----BEGIN PRIVATE KEY-----\n".to_string();
    for line in encoded.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END PRIVATE KEY-----\n");
    std::fs::write(dir.path("node.key"), &pem).unwrap();

    let pair = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
    let expected = format!("ed25519:{}", STANDARD.encode(pair.public_key().as_ref()));
    let (code, out, err) = dir.tool(&["pubkey", "--key", "node.key"], &[]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, format!("{expected}\n"));
}

#[test]
fn sign_writes_the_sorted_sums_and_their_signature() {
    let dir = Scratch::new("sign");
    let public = dir.keygen("signing.key");
    std::fs::create_dir(dir.path("rel")).unwrap();
    std::fs::write(dir.path("rel/b-1.0.0-x.tar.gz"), b"bbb").unwrap();
    std::fs::write(dir.path("rel/a-1.0.0-x.tar.gz"), b"aaaa").unwrap();
    let (code, out, err) = dir.tool(
        &[
            "sign",
            "--key",
            "signing.key",
            "rel/b-1.0.0-x.tar.gz",
            "rel/a-1.0.0-x.tar.gz",
        ],
        &[],
    );
    assert_eq!(code, 0, "{err}");
    let sums_path = dir.path("rel/SHA256SUMS");
    let sig_path = dir.path("rel/SHA256SUMS.sig");
    assert_eq!(
        out,
        format!(
            "wrote {} and {}, signed by {public}\n",
            sums_path.display(),
            sig_path.display()
        )
    );
    let sums = std::fs::read_to_string(&sums_path).unwrap();
    assert_eq!(
        sums,
        format!(
            "{}  a-1.0.0-x.tar.gz\n{}  b-1.0.0-x.tar.gz\n",
            sha256(b"aaaa"),
            sha256(b"bbb")
        )
    );
    assert_eq!(sum_of(&sums, "a-1.0.0-x.tar.gz"), Some(sha256(b"aaaa")));
    assert_eq!(sum_of(&sums, "b-1.0.0-x.tar.gz"), Some(sha256(b"bbb")));
    let sig = std::fs::read_to_string(&sig_path).unwrap();
    assert_eq!(sig.lines().count(), 1);
    assert!(sig.ends_with('\n'));
    assert!(signature_verifies(&[public], sums.as_bytes(), &sig));
    assert!(leftovers(&dir.path("rel")).is_empty());
}

#[test]
fn sign_add_appends_one_signature_and_refuses_sums_it_did_not_write() {
    let dir = Scratch::new("add");
    let first = dir.keygen("first.key");
    let second = dir.keygen("second.key");
    std::fs::create_dir(dir.path("rel")).unwrap();
    std::fs::write(dir.path("rel/a.tar.gz"), b"a").unwrap();
    std::fs::write(dir.path("rel/b.tar.gz"), b"b").unwrap();
    let (code, _, err) = dir.tool(
        &["sign", "--key", "first.key", "rel/a.tar.gz", "rel/b.tar.gz"],
        &[],
    );
    assert_eq!(code, 0, "{err}");

    // --add works in the working directory unless --out says otherwise
    let sig_path = dir.path("rel/SHA256SUMS.sig");
    let (code, out, err) = dir.tool_in(
        &dir.path("rel"),
        &["sign", "--add", "--key", "../second.key"],
        &[],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        format!(
            "signing: a.tar.gz, b.tar.gz\nadded a signature by {second} to {}\n",
            sig_path.display()
        )
    );
    let sums = std::fs::read(dir.path("rel/SHA256SUMS")).unwrap();
    let sig = std::fs::read_to_string(&sig_path).unwrap();
    assert_eq!(sig.lines().count(), 2);
    assert!(signature_verifies(
        std::slice::from_ref(&first),
        &sums,
        &sig
    ));
    assert!(signature_verifies(
        std::slice::from_ref(&second),
        &sums,
        &sig
    ));

    // a second time adds nothing
    let (code, out, _) = dir.tool(
        &["sign", "--add", "--key", "second.key", "--out", "rel"],
        &[],
    );
    assert_eq!(code, 0);
    assert!(out.ends_with(&format!(
        "{} already has the signature by {second}\n",
        sig_path.display()
    )));
    assert_eq!(std::fs::read_to_string(&sig_path).unwrap(), sig);

    // a file with no final newline gets one before the new line
    std::fs::write(&sig_path, sig.trim_end()).unwrap();
    let third = dir.keygen("third.key");
    let (code, _, err) = dir.tool(
        &["sign", "--add", "--key", "third.key", "--out", "rel"],
        &[],
    );
    assert_eq!(code, 0, "{err}");
    let after = std::fs::read_to_string(&sig_path).unwrap();
    assert_eq!(after.lines().count(), 3);
    assert!(after.starts_with(&sig) && after.ends_with('\n'));
    assert!(signature_verifies(&[third], &sums, &after));

    // a SHA256SUMS this tool did not write
    let hash = sha256(b"x");
    for (tag, text) in [
        ("empty", String::new()),
        ("star", format!("{hash} *a.tar.gz\n")),
    ] {
        let other = dir.path(tag);
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("SHA256SUMS"), &text).unwrap();
        std::fs::write(other.join("SHA256SUMS.sig"), "kept\n").unwrap();
        let (code, out, err) =
            dir.tool(&["sign", "--add", "--key", "first.key", "--out", tag], &[]);
        assert_eq!((code, out.as_str()), (1, ""), "{tag}");
        assert_eq!(
            err,
            format!(
                "abaikit-rs sign: {}: not a SHA256SUMS this tool wrote\n",
                other.join("SHA256SUMS").display()
            )
        );
        assert_eq!(
            std::fs::read_to_string(other.join("SHA256SUMS.sig")).unwrap(),
            "kept\n"
        );
    }
}

#[test]
fn sign_refuses_what_is_not_a_package_and_a_missing_key() {
    let dir = Scratch::new("refuse");
    dir.keygen("signing.key");
    let sign = |args: &[&str]| {
        let mut all = vec!["sign", "--key", "signing.key"];
        all.extend_from_slice(args);
        dir.tool(&all, &[])
    };
    std::fs::write(dir.path("SHA256SUMS"), "").unwrap();
    let (code, _, err) = sign(&["SHA256SUMS"]);
    assert_eq!(code, 1);
    assert_eq!(
        err,
        "abaikit-rs sign: SHA256SUMS: this is the tool's own output, not a package\n"
    );

    std::fs::create_dir(dir.path("adir")).unwrap();
    let (code, _, err) = sign(&["adir"]);
    assert_eq!(
        (code, err.as_str()),
        (1, "abaikit-rs sign: adir: not a file\n")
    );

    std::fs::write(dir.path("_bad.tar.gz"), "x").unwrap();
    let (code, _, err) = sign(&["_bad.tar.gz"]);
    assert_eq!(code, 1);
    assert!(err.contains("_bad.tar.gz: a package's name is"), "{err}");

    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path(d)).unwrap();
        std::fs::write(dir.path(&format!("{d}/a.tar.gz")), d).unwrap();
    }
    let (code, _, err) = sign(&["d1/a.tar.gz", "d2/a.tar.gz"]);
    assert_eq!(
        (code, err.as_str()),
        (1, "abaikit-rs sign: two files are named a.tar.gz\n")
    );

    let (code, _, err) = dir.tool(&["sign", "--key", "none.key", "d1/a.tar.gz"], &[]);
    assert_eq!(code, 1);
    assert_eq!(
        err,
        format!(
            "abaikit-rs sign: {}: no such file; make one with: abaikit-rs keygen\n",
            dir.path("none.key").display()
        )
    );

    // a pair that cannot be put in place leaves nothing behind
    std::fs::create_dir(dir.path("d1/SHA256SUMS.sig")).unwrap();
    let (code, out, err) = sign(&["d1/a.tar.gz"]);
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert!(err.starts_with("abaikit-rs sign: "), "{err}");
    assert!(!dir.path("d1/SHA256SUMS").exists());
    assert!(dir.path("d1/SHA256SUMS.sig").is_dir());
    assert!(leftovers(&dir.path("d1")).is_empty());

    // a usage error: no package
    let (code, _, err) = sign(&[]);
    assert_eq!(code, 2);
    assert!(err.contains("sign needs at least one package"), "{err}");
}

/// A repository for `pack`: the example program copied to
/// `target/release/packdemo`, its content, and its manifest as the program
/// prints it with `env`.
fn fixture(dir: &Scratch, env: &[(&str, &str)]) -> PathBuf {
    let repo = dir.path("repo");
    std::fs::create_dir_all(repo.join("target/release")).unwrap();
    std::fs::create_dir_all(repo.join("abai")).unwrap();
    std::fs::copy(packdemo(), repo.join("target/release/packdemo")).unwrap();
    std::fs::write(repo.join("abai/identity.md"), "The demo of pack.\n").unwrap();
    let printed = Command::new(repo.join("target/release/packdemo"))
        .args(["abai", "manifest"])
        .current_dir(&repo)
        .env("ABAI_HOME", dir.path("home/.abai"))
        .env("ABAI_AUTOUPDATE", "off")
        .env_remove("ABAI_MODE")
        .env_remove("ABAI_HARNESS")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(printed.status.success(), "{printed:?}");
    std::fs::write(repo.join("abaigram.yaml"), &printed.stdout).unwrap();
    repo
}

/// Unpack a package into `<dir>/unpacked` and link `current` to the
/// release, as a person installs it: the copy's directory.
fn unpacked(dir: &Scratch, package: &Path, version: &str) -> PathBuf {
    let dest = dir.path("unpacked");
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir(&dest).unwrap();
    abai_harness::archive::unpack(package, &dest, "packdemo", 1 << 30).unwrap();
    let base = dest.join("packdemo");
    std::os::unix::fs::symlink(version, base.join("current")).unwrap();
    base
}

/// The paths in a directory, recursively, relative to it.
fn listing(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        for item in std::fs::read_dir(&at).unwrap() {
            let path = item.unwrap().path();
            if std::fs::symlink_metadata(&path).unwrap().is_dir() {
                stack.push(path.clone());
            }
            found.push(path.strip_prefix(dir).unwrap().display().to_string());
        }
    }
    found.sort();
    found
}

#[test]
fn pack_makes_a_package_that_reads_back_as_an_installed_copy() {
    let dir = Scratch::new("pack");
    let repo = fixture(&dir, &[]);
    std::fs::create_dir(repo.join("abai/turns")).unwrap();
    std::fs::write(repo.join("abai/turns/t.md"), "a turn\n").unwrap();
    std::fs::write(repo.join("abai/turns/each.md"), "each turn\n").unwrap();
    std::fs::write(repo.join("abai/turns/.hidden"), "not packed").unwrap();
    std::fs::write(repo.join("abai/install.md"), "Install it.\n").unwrap();
    std::fs::write(repo.join("abai/use.md"), "Use it.\n").unwrap();
    std::fs::write(repo.join("abai/notes.txt"), "not packed\n").unwrap();
    std::fs::write(repo.join("README.md"), "# packdemo\n").unwrap();
    let (code, out, err) = dir.tool(&["pack", repo.to_str().unwrap(), "--version", "1.4.0"], &[]);
    assert_eq!(code, 0, "{out}{err}");
    let file_name = format!("packdemo-1.4.0-{TARGET}.tar.gz");
    let package = repo.join(format!("dist/{file_name}"));
    let size = std::fs::metadata(&package).unwrap().len();
    // bin/packdemo, abaigram.yaml, identity.md, install.md, use.md,
    // turns/each.md, turns/t.md, abai-release.json, README.md
    assert_eq!(
        out,
        format!(
            "wrote {} (9 files, {size} bytes)\nsign it with: abaikit-rs sign {}\n\
             a person installs it with: mkdir -p <dir> <a directory on the PATH>; tar -xzf {file_name} -C <dir>; ln -sfn 1.4.0 <dir>/packdemo/current; \
             ln -sf <dir>/packdemo/current/bin/packdemo <a directory on the PATH>/packdemo\n",
            package.display(),
            package.display()
        )
    );
    assert!(leftovers(&repo.join("dist")).is_empty());

    let base = unpacked(&dir, &package, "1.4.0");
    assert_eq!(
        listing(base.parent().unwrap()),
        [
            "packdemo",
            "packdemo/1.4.0",
            "packdemo/1.4.0/README.md",
            "packdemo/1.4.0/abai",
            "packdemo/1.4.0/abai-release.json",
            "packdemo/1.4.0/abai/identity.md",
            "packdemo/1.4.0/abai/install.md",
            "packdemo/1.4.0/abai/turns",
            "packdemo/1.4.0/abai/turns/each.md",
            "packdemo/1.4.0/abai/turns/t.md",
            "packdemo/1.4.0/abai/use.md",
            "packdemo/1.4.0/abaigram.yaml",
            "packdemo/1.4.0/bin",
            "packdemo/1.4.0/bin/packdemo",
            "packdemo/current",
        ]
    );
    let copy = base.join("1.4.0");
    let program = copy.join("bin/packdemo");
    assert_eq!(
        std::fs::read(&program).unwrap(),
        std::fs::read(repo.join("target/release/packdemo")).unwrap()
    );
    assert_eq!(mode(&program), 0o755);
    assert_eq!(
        std::fs::read(copy.join("abaigram.yaml")).unwrap(),
        std::fs::read(repo.join("abaigram.yaml")).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(copy.join("abai/identity.md")).unwrap(),
        "The demo of pack.\n"
    );
    assert_eq!(mode(&copy.join("abai/identity.md")), 0o644);
    assert_eq!(
        std::fs::read_to_string(copy.join("abai/install.md")).unwrap(),
        "Install it.\n"
    );
    assert_eq!(
        std::fs::read_to_string(copy.join("abai-release.json")).unwrap(),
        format!("{{\"name\":\"packdemo\",\"version\":\"1.4.0\",\"target\":\"{TARGET}\"}}\n")
    );
    let installed = installed_copy(&program, "packdemo").unwrap();
    assert_eq!(installed.version, "1.4.0");
    assert_eq!(installed.target, TARGET);
    assert_eq!(installed.base, base);

    // a second pack of the version replaces the file
    let (code, _, err) = dir.tool(&["pack", repo.to_str().unwrap(), "--version", "1.4.0"], &[]);
    assert_eq!(code, 0, "{err}");
}

#[test]
fn pack_refuses_what_would_not_make_a_release() {
    let dir = Scratch::new("pack-refuse");
    let repo = fixture(&dir, &[]);
    let at = repo.to_str().unwrap();
    for version in [None, Some("1.4"), Some("01.4.0")] {
        let mut args = vec!["pack", at];
        if let Some(version) = version {
            args.extend(["--version", version]);
        }
        let (code, _, err) = dir.tool(&args, &[]);
        assert_eq!(code, 2, "{version:?}");
        assert!(
            err.contains("pack --version takes a version such as 1.4.0"),
            "{err}"
        );
    }

    let (code, _, err) = dir.tool(
        &[
            "pack",
            at,
            "--version",
            "1.4.0",
            "--bin",
            "nowhere/packdemo",
        ],
        &[],
    );
    assert_eq!(code, 1);
    assert_eq!(
        err,
        format!(
            "abaikit-rs pack: {}: not a file; build it first, or name it with --bin\n",
            dir.path("nowhere/packdemo").display()
        )
    );

    std::fs::copy(packdemo(), dir.path("other")).unwrap();
    let (code, _, err) = dir.tool(&["pack", at, "--version", "1.4.0", "--bin", "other"], &[]);
    assert_eq!(code, 1);
    assert_eq!(
        err,
        "abaikit-rs pack: the program file is other, and the package's command must be packdemo\n"
    );

    // a file that does not run here: the manifest comes from the packed program
    let text = dir.path("text/packdemo");
    std::fs::create_dir(dir.path("text")).unwrap();
    std::fs::write(&text, "not a program\n").unwrap();
    std::fs::set_permissions(&text, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (code, _, err) = dir.tool(
        &["pack", at, "--version", "1.4.0", "--bin", "text/packdemo"],
        &[],
    );
    assert_eq!(code, 1);
    assert!(
        err.starts_with(&format!(
            "abaikit-rs pack: {} did not print a manifest: it exited ",
            text.display()
        )),
        "{err}"
    );
    assert!(
        err.ends_with("; a package is made on the machine it is for\n"),
        "{err}"
    );

    let (code, _, err) = dir.tool(&["pack", at, "--version", "1.4.0", "--harness", "x"], &[]);
    assert_eq!(code, 2, "{err}");

    let yaml = std::fs::read_to_string(repo.join("abaigram.yaml")).unwrap();
    std::fs::write(repo.join("abaigram.yaml"), format!("{yaml}# a comment\n")).unwrap();
    let (code, _, err) = dir.tool(&["pack", at, "--version", "1.4.0"], &[]);
    assert_eq!(code, 1);
    assert_eq!(
        err,
        "abaikit-rs pack: abaigram.yaml is stale; run: ./target/release/packdemo abai manifest > abaigram.yaml\n"
    );
    std::fs::write(repo.join("abaigram.yaml"), &yaml).unwrap();

    // a link anywhere in what is packed
    std::fs::create_dir(repo.join("abai/turns")).unwrap();
    std::os::unix::fs::symlink("../identity.md", repo.join("abai/turns/link.md")).unwrap();
    std::fs::write(repo.join("README.txt"), "# packdemo\n").unwrap();
    std::os::unix::fs::symlink("README.txt", repo.join("README.md")).unwrap();
    for link in ["abai/turns/link.md", "README.md"] {
        let (code, _, err) = dir.tool(&["pack", at, "--version", "1.4.0"], &[]);
        assert_eq!(code, 1);
        assert_eq!(
            err,
            format!(
                "abaikit-rs pack: {} is a link; a package holds plain files\n",
                repo.join(link).display()
            )
        );
        std::fs::remove_file(repo.join(link)).unwrap();
    }
    // a link that is not packed is not looked at
    std::os::unix::fs::symlink("identity.md", repo.join("abai/stray.md")).unwrap();
    assert!(
        !repo
            .join(format!("dist/packdemo-1.4.0-{TARGET}.tar.gz"))
            .exists()
    );
    let (code, _, err) = dir.tool(&["pack", at, "--version", "1.4.0"], &[]);
    assert_eq!(code, 0, "{err}");

    // PACKDEMO_PLAIN leaves `update` out of the declarations
    let plain = [("PACKDEMO_PLAIN", "1")];
    std::fs::remove_dir_all(&repo).unwrap();
    let repo = fixture(&dir, &plain);
    let (code, _, err) = dir.tool(
        &["pack", repo.to_str().unwrap(), "--version", "1.4.0"],
        &plain,
    );
    assert_eq!(code, 1);
    assert_eq!(
        err,
        "abaikit-rs pack: packdemo declares no update: a release would never be found by an installed copy\n"
    );

    // PACKDEMO_AUDIT declares an audit path inside the release
    let audit = [("PACKDEMO_AUDIT", "1")];
    std::fs::remove_dir_all(&repo).unwrap();
    let repo = fixture(&dir, &audit);
    let (code, _, err) = dir.tool(
        &["pack", repo.to_str().unwrap(), "--version", "1.4.0"],
        &audit,
    );
    assert_eq!(code, 1);
    assert_eq!(
        err,
        "abaikit-rs pack: packdemo declares the audit path audit.jsonl inside the program's directory, \
         which an update replaces: leave it out for the default (~/.abai/audit/packdemo.jsonl) or give a path under ~/\n"
    );
}

#[test]
fn pack_carries_the_harness_of_a_sidecar_program() {
    let dir = Scratch::new("pack-sidecar");
    let sidecar = [("PACKDEMO_SIDECAR", "1")];
    let repo = fixture(&dir, &sidecar);
    let at = repo.to_str().unwrap().to_string();
    let harness = harness();
    let (code, out, err) = dir.tool(
        &[
            "pack",
            &at,
            "--version",
            "2.0.0",
            "--harness",
            harness.to_str().unwrap(),
        ],
        &sidecar,
    );
    assert_eq!(code, 0, "{out}{err}");
    let package = repo.join(format!("dist/packdemo-2.0.0-{TARGET}.tar.gz"));
    let copy = unpacked(&dir, &package, "2.0.0").join("2.0.0");
    assert_eq!(
        std::fs::read(copy.join("bin/abai-harness")).unwrap(),
        std::fs::read(&harness).unwrap()
    );
    assert_eq!(mode(&copy.join("bin/abai-harness")), 0o755);
    assert_eq!(
        installed_copy(&copy.join("bin/packdemo"), "packdemo")
            .unwrap()
            .version,
        "2.0.0"
    );

    // a harness for another stub
    let fake = dir.path("fake-harness");
    std::fs::write(&fake, "#!/bin/sh\necho 'abai-harness 9.9.9 (stub 9.9.9)'\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (code, _, err) = dir.tool(
        &[
            "pack",
            &at,
            "--version",
            "2.0.0",
            "--harness",
            fake.to_str().unwrap(),
        ],
        &sidecar,
    );
    assert_eq!(code, 1);
    assert_eq!(
        err,
        format!(
            "abaikit-rs pack: {} is for stub 9.9.9, and packdemo was built with stub {}: the package's harness must match its stub\n",
            fake.display(),
            abai_stub::ABAI_STUB_VERSION
        )
    );

    // a harness path in the declarations
    let declared = [("PACKDEMO_SIDECAR", "1"), ("PACKDEMO_HARNESS_PATH", "1")];
    std::fs::remove_dir_all(&repo).unwrap();
    let repo = fixture(&dir, &declared);
    let (code, _, err) = dir.tool(
        &[
            "pack",
            repo.to_str().unwrap(),
            "--version",
            "2.0.0",
            "--harness",
            harness.to_str().unwrap(),
        ],
        &declared,
    );
    assert_eq!(code, 1);
    assert_eq!(
        err,
        "abaikit-rs pack: packdemo declares harness.path bin/abai-harness: a packaged program finds its harness beside it, so leave the declaration out\n"
    );
}

#[test]
fn a_release_made_by_keygen_pack_and_sign_is_one_the_updater_accepts() {
    let dir = Scratch::new("release");
    let public = dir.keygen("signing.key");
    let repo = fixture(&dir, &[]);
    let (code, _, err) = dir.tool_in(&repo, &["pack", ".", "--version", "1.4.0"], &[]);
    assert_eq!(code, 0, "{err}");
    let name = format!("packdemo-1.4.0-{TARGET}.tar.gz");
    let relative = format!("dist/{name}");
    let (code, _, err) = dir.tool_in(&repo, &["sign", "--key", "../signing.key", &relative], &[]);
    assert_eq!(code, 0, "{err}");
    let sums = std::fs::read_to_string(repo.join("dist/SHA256SUMS")).unwrap();
    let sig = std::fs::read_to_string(repo.join("dist/SHA256SUMS.sig")).unwrap();
    assert!(signature_verifies(&[public], sums.as_bytes(), &sig));
    let package = std::fs::read(repo.join(&relative)).unwrap();
    assert_eq!(sum_of(&sums, &name), Some(sha256(&package)));
}
