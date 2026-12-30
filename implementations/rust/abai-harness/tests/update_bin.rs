//! Updating at start with real processes (contract section 4.6): a program
//! is installed as a release in a temporary directory
//! (`apps/<name>/0.1.0`, with the link `apps/<name>/current` to it), a
//! local server plays the source with a newer signed release, and the
//! program is started through the link, as a person's PATH link would.
#![cfg(unix)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use abai_harness::archive::{self, Entry};
use abai_harness::update::{SIGNATURE_NAME, SUMS_NAME, TARGET, package_name};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};

const HARNESS: &str = env!("CARGO_BIN_EXE_abai-harness");

/// The directory the examples are built into. Cargo builds a package's own
/// binary for its tests, and not always its examples, so they are built
/// here, once.
fn examples() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let mut build = Command::new(env!("CARGO"));
            build
                .args(["build", "--quiet", "--offline", "-p", "abai-harness"])
                .args(["--example", "update_program"])
                .args(["--example", "update_stub_program"])
                .current_dir(env!("CARGO_MANIFEST_DIR"));
            // what cargo set for this test binary is not passed on: a
            // dependency's build script would see it as a change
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
            assert!(built.success(), "the test programs did not build");
            let dir = Path::new(HARNESS).parent().unwrap().join("examples");
            for name in ["update_program", "update_stub_program"] {
                assert!(dir.join(name).is_file(), "{name} is missing");
            }
            dir
        })
        .clone()
}

// ------------------------------------------------------------------ the shelf

#[derive(Debug, Clone)]
struct Answer {
    status: u16,
    body: Vec<u8>,
}

#[derive(Debug, Default)]
struct ShelfState {
    routes: HashMap<String, Answer>,
    releases: Vec<Value>,
    /// Each request line, in order.
    lines: Vec<String>,
}

/// A fake Forgejo that holds one repository's releases: one accept thread,
/// a thread a connection, HTTP/1.1 with `connection: close`.
#[derive(Debug)]
struct Shelf {
    addr: SocketAddr,
    origin: String,
    state: Arc<Mutex<ShelfState>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

fn serve(stream: TcpStream, releases_path: &str, state: &Mutex<ShelfState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut header = String::new();
    loop {
        header.clear();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
    }
    let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
    let path = target.split('?').next().unwrap_or("").to_string();
    let answer = {
        let mut state = state.lock().unwrap();
        state.lines.push(line.trim_end().to_string());
        match state.routes.get(&path) {
            Some(answer) => answer.clone(),
            None if path == releases_path => Answer {
                status: 200,
                body: Value::Array(state.releases.clone())
                    .to_string()
                    .into_bytes(),
            },
            None => Answer {
                status: 404,
                body: b"not found".to_vec(),
            },
        }
    };
    let mut stream = stream;
    let head = format!(
        "HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        answer.status,
        answer.body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&answer.body);
    let _ = stream.flush();
}

impl Shelf {
    fn start(name: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let releases_path = format!("/api/v1/repos/abaigrams/{name}/releases");
        let state = Arc::new(Mutex::new(ShelfState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, stopped, path) = (state.clone(), stop.clone(), releases_path);
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let (shared, path) = (shared.clone(), path.clone());
                std::thread::spawn(move || serve(stream, &path, &shared));
            }
        });
        Self {
            addr,
            origin: format!("http://{addr}"),
            state,
            stop,
            thread: Some(thread),
        }
    }

    fn put(&self, path: &str, body: Vec<u8>) {
        self.state
            .lock()
            .unwrap()
            .routes
            .insert(path.to_string(), Answer { status: 200, body });
    }

    fn requests(&self) -> Vec<String> {
        self.state.lock().unwrap().lines.clone()
    }
}

impl Drop for Shelf {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ---------------------------------------------------------------- the fixture

fn pair() -> Ed25519KeyPair {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
    Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn release_json(name: &str, version: &str) -> String {
    json!({"name": name, "version": version, "target": TARGET}).to_string()
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

struct Fixture {
    dir: PathBuf,
    name: &'static str,
    shelf: Shelf,
    key: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `updemo` (links the harness) or `upstub` (links the stub alone),
/// installed as release 0.1.0 behind the link `current`, with 0.2.0 on
/// the shelf. `beside` puts the `abai-harness` binary in the release's
/// `bin/`, as a stub-alone package brings it. Release 0.2.0 holds the same
/// files plus a `marker`, which the program reports.
fn fixture(name: &'static str, beside: bool) -> Fixture {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let example = match name {
        "updemo" => "update_program",
        "upstub" => "update_stub_program",
        other => panic!("no example for {other}"),
    };
    let program = std::fs::read(examples().join(example)).unwrap();
    // short: a sidecar program's socket path has a small limit
    let dir = std::env::temp_dir().join(format!(
        "abai-ub-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let signer = pair();
    let f = Fixture {
        dir,
        name,
        shelf: Shelf::start(name),
        key: format!("ed25519:{}", STANDARD.encode(signer.public_key().as_ref())),
    };
    let root = f.release("0.1.0");
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::create_dir_all(root.join("abai")).unwrap();
    std::fs::write(root.join("bin").join(name), &program).unwrap();
    set_mode(&root.join("bin").join(name), 0o755);
    let harness = std::fs::read(HARNESS).unwrap();
    if beside {
        std::fs::write(root.join("bin/abai-harness"), &harness).unwrap();
        set_mode(&root.join("bin/abai-harness"), 0o755);
    }
    std::fs::write(root.join("abai-release.json"), release_json(name, "0.1.0")).unwrap();
    std::fs::write(root.join("abai/identity.md"), "You are the agent.\n").unwrap();
    std::os::unix::fs::symlink("0.1.0", f.base().join("current")).unwrap();
    let manifest = f.run(&["abai", "manifest"]);
    assert!(manifest.status.success(), "{}", text(&manifest.stderr));
    std::fs::write(root.join("abaigram.yaml"), &manifest.stdout).unwrap();

    // release 0.2.0: the same files, saying 0.2.0, and a marker
    let top = format!("{name}/0.2.0");
    let mut entries = vec![
        directory(name),
        directory(&top),
        directory(&format!("{top}/bin")),
        file(&format!("{top}/bin/{name}"), 0o755, &program),
    ];
    if beside {
        entries.push(file(&format!("{top}/bin/abai-harness"), 0o755, &harness));
    }
    entries.extend([
        file(&format!("{top}/abaigram.yaml"), 0o644, &manifest.stdout),
        directory(&format!("{top}/abai")),
        file(
            &format!("{top}/abai/identity.md"),
            0o644,
            b"You are the agent.\n",
        ),
        file(
            &format!("{top}/abai-release.json"),
            0o644,
            release_json(name, "0.2.0").as_bytes(),
        ),
        file(&format!("{top}/marker"), 0o644, b"0.2.0\n"),
    ]);
    let package = archive::tar_gz(&entries).unwrap();
    let package_file = package_name(name, "0.2.0", TARGET);
    let sums = format!("{}  {package_file}\n", sha256_hex(&package));
    let signature = format!(
        "{}\n",
        STANDARD.encode(signer.sign(sums.as_bytes()).as_ref())
    );
    let mut assets = Vec::new();
    for (asset, bytes) in [
        (package_file.as_str(), package),
        (SUMS_NAME, sums.into_bytes()),
        (SIGNATURE_NAME, signature.into_bytes()),
    ] {
        let path = f.download_path(asset);
        assets.push(
            json!({"name": asset, "browser_download_url": format!("{}{path}", f.shelf.origin)}),
        );
        f.shelf.put(&path, bytes);
    }
    f.shelf
        .state
        .lock()
        .unwrap()
        .releases
        .push(json!({"tag_name": "v0.2.0", "draft": false, "prerelease": false, "assets": assets}));
    f
}

fn directory(path: &str) -> Entry {
    Entry {
        path: path.to_string(),
        mode: 0o755,
        data: None,
    }
}

fn file(path: &str, mode: u32, data: &[u8]) -> Entry {
    Entry {
        path: path.to_string(),
        mode,
        data: Some(data.to_vec()),
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

impl Fixture {
    /// The copy's directory, which holds the releases and the link `current`.
    fn base(&self) -> PathBuf {
        self.dir.join("apps").join(self.name)
    }

    fn release(&self, version: &str) -> PathBuf {
        self.base().join(version)
    }

    /// What a person runs: the program through the link `current`.
    fn linked_exe(&self) -> PathBuf {
        self.base().join("current/bin").join(self.name)
    }

    /// What `current` points at.
    fn current(&self) -> String {
        std::fs::read_link(self.base().join("current"))
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    fn source(&self) -> String {
        format!("{}/abaigrams/{}", self.shelf.origin, self.name)
    }

    fn download_path(&self, file: &str) -> String {
        format!("/abaigrams/{}/releases/download/v0.2.0/{file}", self.name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(self.linked_exe());
        command
            .args(args)
            .env("ABAI_HOME", self.dir.join("home"))
            .env("HOME", &self.dir)
            .env("ABAI_TEST_SOURCE", self.source())
            .env("ABAI_TEST_KEY", &self.key)
            .env("ABAI_CHANNEL", "none")
            .env_remove("ABAI_MODE")
            .env_remove("ABAI_HARNESS")
            .env_remove("ABAI_AUTOUPDATE")
            .env_remove("ABAI_UPDATED")
            .env_remove("ABAI_HARNESS_BIN")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// The version of the release in use.
    fn installed_version(&self) -> String {
        release_version(&self.base().join("current"))
    }

    fn stamp(&self) -> Option<Value> {
        let path = self
            .dir
            .join("home/update")
            .join(format!("{}.json", self.name));
        let text = std::fs::read_to_string(path).ok()?;
        Some(serde_json::from_str(&text).unwrap())
    }
}

fn release_version(root: &Path) -> String {
    let text = std::fs::read_to_string(root.join("abai-release.json")).unwrap();
    let value: Value = serde_json::from_str(&text).unwrap();
    value["version"].as_str().unwrap().to_string()
}

/// The `started` lines of a run's standard output.
fn started(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|line| line.starts_with("started "))
        .map(str::to_string)
        .collect()
}

fn pid_of(line: &str) -> String {
    line.split_whitespace()
        .find_map(|part| part.strip_prefix("pid="))
        .unwrap()
        .to_string()
}

fn worked(stdout: &str) -> usize {
    stdout.lines().filter(|line| *line == "worked").count()
}

/// A plain start with `a b` that updates and runs the new release in the
/// same process.
fn assert_updated_at_start(f: &Fixture) {
    let out = f.run(&["a", "b"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    let lines = started(&stdout);
    assert_eq!(lines.len(), 2, "{stdout}\n{stderr}");
    let pid = pid_of(&lines[0]);
    assert_eq!(pid_of(&lines[1]), pid, "{stdout}");
    assert!(
        lines[0].ends_with("release=0.1.0 updated= args=a,b marker=no"),
        "{stdout}"
    );
    // the new release's program is the one that ran again
    assert!(
        lines[1].ends_with(&format!(
            "release=0.2.0 updated={}:{pid} args=a,b marker=yes",
            f.name
        )),
        "{stdout}"
    );
    assert_eq!(worked(&stdout), 1, "{stdout}");
    assert!(stderr.contains("updating 0.1.0 to 0.2.0"), "{stderr}");
    assert_eq!(f.current(), "0.2.0");
    assert_eq!(f.installed_version(), "0.2.0");
    // the release the update came from is kept
    assert_eq!(release_version(&f.release("0.1.0")), "0.1.0");
    assert!(f.release("0.1.0").join("bin").join(f.name).is_file());
    let stamp = f.stamp().unwrap();
    assert!(stamp.get("due").is_some(), "{stamp}");
    assert!(stamp.get("checked").is_some(), "{stamp}");
    assert_eq!(stamp["result"], "updated", "{stamp}");
    // the update's audit line carries the program's pid: the program's
    // own when the harness is linked in, the parent's when the program
    // runs `abai-harness update`
    let audit =
        std::fs::read_to_string(f.dir.join(".abai/audit").join(format!("{}.jsonl", f.name)))
            .unwrap();
    let update: Value = audit
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|line| line["act"] == "update")
        .expect("the update is audited");
    assert_eq!(update["pid"].to_string(), pid, "{update}");
    assert!(update.get("conn").is_none(), "{update}");
}

#[test]
fn a_plain_start_installs_the_newer_release_and_runs_it_in_the_same_process() {
    let f = fixture("updemo", false);
    assert_updated_at_start(&f);
}

#[test]
fn the_next_start_the_same_day_asks_the_source_nothing() {
    let f = fixture("updemo", false);
    assert_updated_at_start(&f);
    let asked = f.shelf.requests().len();
    let out = f.run(&["a", "b"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert_eq!(f.shelf.requests().len(), asked, "{:?}", f.shelf.requests());
    let lines = started(&stdout);
    assert_eq!(lines.len(), 1, "{stdout}");
    assert!(lines[0].contains("release=0.2.0"), "{stdout}");
}

#[test]
fn update_check_reports_the_newer_release_and_installs_nothing() {
    let f = fixture("updemo", false);
    let out = f.run(&["abai", "update", "--check"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("0.2.0 is available; installed 0.1.0"),
        "{stdout}\n{stderr}"
    );
    assert_eq!(f.installed_version(), "0.1.0");
    assert!(f.stamp().is_none());
}

#[test]
fn update_installs_the_newer_release_and_does_not_run_again() {
    let f = fixture("updemo", false);
    let out = f.run(&["abai", "update"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("updated 0.1.0 to 0.2.0"),
        "{stdout}\n{stderr}"
    );
    assert_eq!(started(&stdout).len(), 1, "{stdout}");
    assert_eq!(f.installed_version(), "0.2.0");
}

#[test]
fn with_autoupdate_or_the_harness_off_a_start_asks_nothing() {
    let f = fixture("updemo", false);
    for (name, value) in [("ABAI_AUTOUPDATE", "off"), ("ABAI_HARNESS", "off")] {
        let out = f.command(&["a"]).env(name, value).output().unwrap();
        let stdout = text(&out.stdout);
        assert_eq!(out.status.code(), Some(0), "{name}: {stdout}");
        assert_eq!(started(&stdout).len(), 1, "{name}: {stdout}");
        assert_eq!(worked(&stdout), 1, "{name}: {stdout}");
        assert!(f.shelf.requests().is_empty(), "{name}");
    }
    assert_eq!(f.installed_version(), "0.1.0");
}

#[test]
fn the_manifest_verb_does_not_check() {
    let f = fixture("updemo", false);
    let out = f.run(&["abai", "manifest"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(f.shelf.requests().is_empty());
    assert!(!f.dir.join("home/update").exists());
}

#[test]
fn a_tampered_package_is_not_installed_and_the_program_runs_as_it_is() {
    let f = fixture("updemo", false);
    let path = f.download_path(&package_name("updemo", "0.2.0", TARGET));
    f.shelf
        .put(&path, b"not the package that was signed".to_vec());
    let out = f.run(&["a"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    let lines = started(&stdout);
    assert_eq!(lines.len(), 1, "{stdout}");
    assert!(lines[0].contains("release=0.1.0"), "{stdout}");
    assert_eq!(worked(&stdout), 1, "{stdout}");
    assert!(stderr.contains("was not installed"), "{stderr}");
    assert_eq!(f.installed_version(), "0.1.0");
}

#[test]
fn a_stub_alone_program_is_updated_by_the_harness_beside_it() {
    let f = fixture("upstub", true);
    assert_updated_at_start(&f);
}

#[test]
fn a_stub_alone_program_with_no_harness_beside_it_runs_as_it_is() {
    let f = fixture("upstub", false);
    let out = f.run(&["a"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    assert_eq!(started(&stdout).len(), 1, "{stdout}");
    assert_eq!(worked(&stdout), 1, "{stdout}");
    assert_eq!(f.installed_version(), "0.1.0");
}

#[test]
fn a_stub_alone_program_checks_through_the_harness_beside_it() {
    let f = fixture("upstub", true);
    let out = f.run(&["abai", "update", "--check"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(stdout.contains("0.2.0 is available"), "{stdout}\n{stderr}");
    assert_eq!(f.installed_version(), "0.1.0");
}

#[test]
fn a_stub_alone_program_finds_the_harness_beside_it_for_doctor() {
    let f = fixture("upstub", true);
    // no ABAI_HARNESS_BIN (the command removes it), no harness.path in the
    // manifest, no configuration, and no abai-harness on the PATH
    assert!(!f.dir.join("home/config.json").exists());
    let out = f
        .command(&["abai", "doctor"])
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert!(
        !stdout.contains("the harness binary was not found"),
        "{stdout}\n{stderr}"
    );
    // the online half came from the binary beside the program: it says no model is set
    assert!(stdout.contains("fail online:"), "{stdout}\n{stderr}");
    // and how updating stands, from the manifest the entry handed over
    assert!(stdout.contains("update: source "), "{stdout}\n{stderr}");
    assert_eq!(out.status.code(), Some(1), "{stdout}\n{stderr}");
}

#[test]
fn update_run_twice_says_the_new_release_is_current_and_it_answers() {
    let f = fixture("updemo", false);
    let first = f.run(&["abai", "update"]);
    let (stdout, stderr) = (text(&first.stdout), text(&first.stderr));
    assert_eq!(first.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("updated 0.1.0 to 0.2.0"),
        "{stdout}\n{stderr}"
    );
    assert_eq!(f.current(), "0.2.0");

    let second = f.run(&["abai", "update"]);
    let (stdout, stderr) = (text(&second.stdout), text(&second.stderr));
    assert_eq!(second.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("is current (latest 0.2.0)"),
        "{stdout}\n{stderr}"
    );
    let lines = started(&stdout);
    assert_eq!(lines.len(), 1, "{stdout}");
    assert!(lines[0].contains("release=0.2.0 "), "{stdout}");
    assert!(lines[0].ends_with("marker=yes"), "{stdout}");
    assert_eq!(f.current(), "0.2.0");
    assert_eq!(release_version(&f.release("0.1.0")), "0.1.0");
}
