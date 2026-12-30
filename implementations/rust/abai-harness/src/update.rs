//! Updating at start (contract section 4.6).
//!
//! The stub's gate decides that a check is due and calls [`run`]. This
//! module then asks the manifest's source for its releases, verifies the
//! highest one against the manifest's keys, unpacks its package beside the
//! installed copy, puts it in the copy's place, and says so; the stub runs
//! the same command line again. Any failure leaves the installed release
//! where it is.
//!
//! The source is a Forgejo (or Gitea) repository: its releases API answers
//! without a login. A release carries one package per target,
//! `<name>-<version>-<target>.tar.gz`, with `SHA256SUMS` and
//! `SHA256SUMS.sig`.
//!
//! An installed copy is a directory `<base>` that holds one directory per
//! release, named by its version, as a package unpacks
//! (`<base>/<version>/bin/<program>`, with `abai-release.json` beside
//! `bin`), and the link `<base>/current` to the release in use. The
//! program is run through that link. An update unpacks the new release
//! beside the others and points `current` at it in one step, a rename, so
//! there is always a whole release behind the link, and a process of the
//! program that is still running keeps the directory it started from. The
//! release an update came from is kept; older ones are removed.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use abai_stub::audit::{self, AuditLog, Entry};
use abai_stub::link::{UpdateMode, UpdateOutcome, UpdateStatus};
use abai_stub::manifest::Manifest;
use abai_stub::time::rfc3339;
use base64::Engine;
use serde_json::{Map, Value, json};

use crate::config;

/// `off` turns updating at start off for one run.
pub const ENV_AUTOUPDATE: &str = "ABAI_AUTOUPDATE";
/// The directory under the configuration directory that holds each
/// program's stamp and lock.
pub const UPDATE_DIR: &str = "update";
pub const SUMS_NAME: &str = "SHA256SUMS";
pub const SIGNATURE_NAME: &str = "SHA256SUMS.sig";
/// The file in an installed copy that says which release it is.
pub const RELEASE_FILE: &str = "abai-release.json";
/// The target this harness was built for: a release's package for this
/// machine carries it in its name.
pub const TARGET: &str = env!("ABAI_TARGET");

const RELEASES_MAX_BYTES: u64 = 1024 * 1024;
const SUMS_MAX_BYTES: u64 = 64 * 1024;
const SIGNATURE_MAX_BYTES: u64 = 4096;
/// The shelf's own cap on a package.
const PACKAGE_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// The most a package may unpack to.
const UNPACKED_MAX_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;
/// How many releases are asked for: the newest ones, of which the highest
/// version counts.
const RELEASES_ASKED: usize = 50;

/// How long each part may take.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// Asking the source for its releases, at a start.
    pub check: Duration,
    /// The same, when the person asked with `abai update`.
    pub asked_check: Duration,
    /// Downloading the three files.
    pub download: Duration,
    /// A lock older than this was left by a start that died.
    pub lock_stale: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            check: Duration::from_secs(3),
            asked_check: Duration::from_secs(15),
            download: Duration::from_secs(120),
            lock_stale: Duration::from_secs(15 * 60),
        }
    }
}

/// What an update is asked with.
pub struct Request<'a> {
    pub manifest: &'a Manifest,
    /// The program's own executable, links resolved.
    pub exe: &'a Path,
    pub mode: UpdateMode,
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// The time now, in milliseconds since the epoch.
    pub now_ms: u64,
    pub timeouts: Timeouts,
    /// One line to the person, on standard error.
    pub say: &'a mut dyn FnMut(&str),
    /// The program's process id, for the audit line: this process when
    /// the harness is linked into the program, the parent when the
    /// updater runs as `abai-harness update`.
    pub pid: u32,
}

impl std::fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("exe", &self.exe)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

/// How an update ended, with what it found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing was asked of the source.
    Skipped {
        reason: String,
    },
    /// The source did not answer.
    Offline {
        installed: String,
        reason: String,
    },
    /// Nothing newer is published; `latest` is None when the source has no release.
    Current {
        installed: String,
        latest: Option<String>,
    },
    /// `Check` only: a newer release is published.
    Available {
        installed: String,
        latest: String,
    },
    Updated {
        from: String,
        to: String,
    },
    /// The release is not one to install.
    Refused {
        installed: String,
        latest: String,
        reason: String,
    },
    /// The release could not be downloaded or installed.
    Failed {
        installed: String,
        latest: String,
        reason: String,
    },
}

impl Outcome {
    pub fn status(&self) -> UpdateStatus {
        match self {
            Self::Skipped { .. } => UpdateStatus::Skipped,
            Self::Offline { .. } => UpdateStatus::Offline,
            Self::Current { .. } => UpdateStatus::Current,
            Self::Available { .. } => UpdateStatus::Available,
            Self::Updated { .. } => UpdateStatus::Updated,
            Self::Refused { .. } => UpdateStatus::Refused,
            Self::Failed { .. } => UpdateStatus::Failed,
        }
    }

    /// What `abai update` prints for it.
    pub fn line(&self, name: &str) -> String {
        match self {
            Self::Skipped { reason } => format!("{name}: not checked: {reason}"),
            Self::Offline { installed, reason } => {
                format!("{name}: the source did not answer ({reason}); installed {installed}")
            }
            Self::Current {
                installed,
                latest: None,
            } => {
                format!("{name}: installed {installed}; the source has no release")
            }
            Self::Current {
                installed,
                latest: Some(latest),
            } => {
                format!("{name}: installed {installed} is current (latest {latest})")
            }
            Self::Available { installed, latest } => {
                format!("{name}: {latest} is available; installed {installed}")
            }
            Self::Updated { from, to } => format!("{name}: updated {from} to {to}"),
            Self::Refused {
                installed,
                latest,
                reason,
            } => format!(
                "{name}: release {latest} was not installed: {reason}; installed {installed}"
            ),
            Self::Failed {
                installed,
                latest,
                reason,
            } => format!("{name}: the update to {latest} failed: {reason}; installed {installed}"),
        }
    }

    /// The outcome as the stub takes it.
    pub fn into_stub(self, name: &str) -> UpdateOutcome {
        UpdateOutcome {
            status: self.status(),
            line: self.line(name),
        }
    }
}

// ---------------------------------------------------------------- versions

/// A version in its one spelling: three numbers with no leading zero, and
/// at most a pre-release suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub core: [u64; 3],
    pub pre: Option<String>,
    /// As written, without a leading `v`.
    pub text: String,
}

pub fn parse_version(text: &str) -> Option<Version> {
    let body = text.strip_prefix('v').unwrap_or(text);
    let (numbers, pre) = match body.split_once('-') {
        Some((numbers, pre)) => (numbers, Some(pre)),
        None => (body, None),
    };
    if let Some(pre) = pre
        && (pre.is_empty()
            || !pre
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')))
    {
        return None;
    }
    let mut core = [0u64; 3];
    let mut parts = numbers.split('.');
    for slot in &mut core {
        let part = parts.next()?;
        let plain = !part.is_empty()
            && part.chars().all(|c| c.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'));
        if !plain {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(Version {
        core,
        pre: pre.map(str::to_string),
        text: body.to_string(),
    })
}

/// Whether a release replaces the installed version: its numbers are
/// higher, or they are equal and the installed one is a pre-release. A
/// release that is itself a pre-release never does.
pub fn replaces(release: &Version, installed: &Version) -> bool {
    if release.pre.is_some() {
        return false;
    }
    match release.core.cmp(&installed.core) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => installed.pre.is_some(),
    }
}

// ------------------------------------------------------- the installed copy

/// The installed copy an executable belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledCopy {
    /// The copy's directory: it holds the releases and the link `current`.
    pub base: PathBuf,
    /// The release this executable is of: `<base>/<version>`.
    pub release: PathBuf,
    pub name: String,
    pub version: String,
    pub target: String,
}

/// The link in a copy's directory to the release in use.
pub const CURRENT_LINK: &str = "current";

/// What `abai-release.json` in a directory says, or why it says nothing.
fn read_release(root: &Path) -> Result<(String, String, String), String> {
    let text = std::fs::read_to_string(root.join(RELEASE_FILE))
        .map_err(|_| "this copy is not an installed release".to_string())?;
    let value: Value =
        serde_json::from_str(&text).map_err(|_| format!("{RELEASE_FILE} is not valid JSON"))?;
    let field = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    match (field("name"), field("version"), field("target")) {
        (Some(name), Some(version), Some(target)) => Ok((name, version, target)),
        _ => Err(format!("{RELEASE_FILE} has no name, version or target")),
    }
}

/// The release `<base>/current` points at: the name of a directory beside it.
fn current_release(base: &Path) -> Option<String> {
    let target = std::fs::read_link(base.join(CURRENT_LINK)).ok()?;
    let mut parts = target.components();
    match (parts.next(), parts.next()) {
        (Some(std::path::Component::Normal(name)), None) => name.to_str().map(str::to_string),
        _ => None,
    }
}

/// The installed copy an executable belongs to, or why it is not one. Only
/// `<base>/<version>/bin/<file>`, with `<base>/<version>/abai-release.json`
/// naming the program at that version and `<base>/current` pointing at
/// that release, is: a source checkout, a build directory, and a release
/// that is no longer the one in use are never replaced.
pub fn installed_copy(exe: &Path, program: &str) -> Result<InstalledCopy, String> {
    let not = || "this copy is not an installed release".to_string();
    let bin = exe.parent().ok_or_else(not)?;
    if bin.file_name().and_then(|name| name.to_str()) != Some("bin") {
        return Err(not());
    }
    let release = bin.parent().ok_or_else(not)?;
    let directory = release
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(not)?;
    let base = release.parent().ok_or_else(not)?;
    let (name, version, target) = read_release(release)?;
    if name != program {
        return Err(format!(
            "this copy is a release of {name}, not of {program}"
        ));
    }
    if version != directory {
        return Err(format!(
            "this release says it is {version}, and its directory is {directory}"
        ));
    }
    match current_release(base) {
        Some(current) if current == version => {}
        Some(current) => {
            return Err(format!(
                "this is release {version}, and the one in use is {current}"
            ));
        }
        None => return Err(not()),
    }
    Ok(InstalledCopy {
        base: base.to_path_buf(),
        release: release.to_path_buf(),
        name,
        version,
        target,
    })
}

/// The file name of a program's package for a version and a target.
pub fn package_name(name: &str, version: &str, target: &str) -> String {
    format!("{name}-{version}-{target}.tar.gz")
}

#[cfg(unix)]
fn writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(text) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `text` is a NUL-terminated string that lives through the call.
    unsafe { libc::access(text.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(not(unix))]
fn writable(_path: &Path) -> bool {
    false
}

// ---------------------------------------------------------------- the source

/// The manifest's `source` as a repository of a Forgejo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The scheme, host and port.
    pub origin: String,
    /// The newest published releases, as the API lists them.
    pub releases: String,
}

/// The scheme, host and port of an address, as written.
fn origin_of(url: &str) -> Option<&str> {
    let after = url.find("://")? + 3;
    let end = url[after..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |at| after + at);
    (end > after).then(|| &url[..end])
}

pub fn parse_source(source: &str) -> Result<Source, String> {
    let origin = origin_of(source).ok_or("update.source is not an address")?;
    let loopback = ["http://127.0.0.1", "http://localhost", "http://[::1]"]
        .iter()
        .any(|host| origin == *host || origin.starts_with(&format!("{host}:")));
    if !origin.starts_with("https://") && !loopback {
        return Err("update.source must be https".to_string());
    }
    if source.contains(['@', '?', '#']) {
        return Err("update.source must be a plain address".to_string());
    }
    let segments: Vec<&str> = source[origin.len()..]
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let [base @ .., owner, repo] = segments.as_slice() else {
        return Err("update.source must name a repository: <owner>/<name>".to_string());
    };
    let base: String = base.iter().map(|segment| format!("/{segment}")).collect();
    Ok(Source {
        origin: origin.to_string(),
        releases: format!(
            "{origin}{base}/api/v1/repos/{owner}/{repo}/releases?draft=false&pre-release=false&limit={RELEASES_ASKED}"
        ),
    })
}

type Response = ureq::http::Response<ureq::Body>;

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into()
}

/// A GET that stays on the source's origin: a redirect elsewhere is an
/// error, not followed. The whole of it, the body included, ends by
/// `deadline`.
fn get(
    agent: &ureq::Agent,
    address: &str,
    origin: &str,
    deadline: Instant,
) -> Result<Response, String> {
    let mut url = address.to_string();
    for _ in 0..=MAX_REDIRECTS {
        if origin_of(&url) != Some(origin) {
            return Err(format!("{url} is not on the source's origin"));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("it took too long".to_string());
        }
        let response = agent
            .get(&url)
            .config()
            .timeout_global(Some(left))
            .build()
            .header("accept", "application/json, application/octet-stream")
            .header(
                "user-agent",
                format!("abai-update/{}", crate::ABAI_HARNESS_VERSION),
            )
            .call()
            .map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        match location {
            Some(location) if (300..400).contains(&status) => {
                url = if location.starts_with("//") {
                    let scheme = origin.split("://").next().unwrap_or("https");
                    format!("{scheme}:{location}")
                } else if location.starts_with('/') {
                    format!("{origin}{location}")
                } else if location.contains("://") {
                    location
                } else {
                    return Err("a redirect to a relative address".to_string());
                };
            }
            _ => return Ok(response),
        }
    }
    Err("too many redirects".to_string())
}

fn ok_status(response: &Response) -> Result<(), String> {
    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(format!("status {status}"))
    }
}

fn download(
    agent: &ureq::Agent,
    address: &str,
    origin: &str,
    max: u64,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let mut response = get(agent, address, origin, deadline)?;
    ok_status(&response)?;
    response
        .body_mut()
        .with_config()
        .limit(max)
        .read_to_vec()
        .map_err(|error| error.to_string())
}

/// Download to a new file; the sha256 of what was written, in hex.
fn download_to(
    agent: &ureq::Agent,
    address: &str,
    origin: &str,
    path: &Path,
    deadline: Instant,
) -> Result<String, String> {
    let mut response = get(agent, address, origin, deadline)?;
    ok_status(&response)?;
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(PACKAGE_MAX_BYTES)
        .reader();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| error.to_string())?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        };
        hash.update(&buffer[..count]);
        file.write_all(&buffer[..count])
            .map_err(|error| error.to_string())?;
    }
    file.sync_all().map_err(|error| error.to_string())?;
    Ok(hex(hash.finish().as_ref()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Debug, Clone)]
struct Asset {
    name: String,
    url: String,
}

#[derive(Debug, Clone)]
struct Release {
    version: Version,
    assets: Vec<Asset>,
}

/// One release of the API's list, or None when it is not one an update may install.
fn parse_release(body: &Value) -> Option<Release> {
    if body.get("draft") == Some(&Value::Bool(true))
        || body.get("prerelease") == Some(&Value::Bool(true))
    {
        return None;
    }
    let version = parse_version(body.get("tag_name")?.as_str()?)?;
    if version.pre.is_some() {
        return None;
    }
    let assets = body
        .get("assets")
        .and_then(Value::as_array)
        .map(|assets| {
            assets
                .iter()
                .filter_map(|asset| {
                    Some(Asset {
                        name: asset.get("name")?.as_str()?.to_string(),
                        url: asset.get("browser_download_url")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Release { version, assets })
}

/// The release with the highest version in the API's list.
fn highest_release(body: &Value) -> Result<Option<Release>, String> {
    let list = body
        .as_array()
        .ok_or("the answer is not a list of releases")?;
    Ok(list.iter().filter_map(parse_release).reduce(|best, next| {
        if next.version.core > best.version.core {
            next
        } else {
            best
        }
    }))
}

// ------------------------------------------------------------ verification

/// Whether `signature` is a signature of `message` by one of the manifest's keys.
pub fn signed_by_one(keys: &[String], message: &[u8], signature: &[u8]) -> bool {
    keys.iter().any(|key| {
        let Some(text) = key.strip_prefix("ed25519:") else {
            return false;
        };
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(text) else {
            return false;
        };
        raw.len() == 32
            && ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &raw)
                .verify(message, signature)
                .is_ok()
    })
}

/// Whether `SHA256SUMS.sig` holds a signature of `message` by one of the
/// keys: one signature a line, so a release can carry the old key's and
/// the new key's while keys change. A line that is not a signature is
/// passed over.
pub fn signature_verifies(keys: &[String], message: &[u8], signatures: &str) -> bool {
    signatures.lines().any(|line| {
        base64::engine::general_purpose::STANDARD
            .decode(line.trim())
            .is_ok_and(|signature| {
                signature.len() == 64 && signed_by_one(keys, message, &signature)
            })
    })
}

/// The hash the one line of `SHA256SUMS` naming a file gives it; None when
/// no line names it, or more than one. A line is the hash, two spaces, a
/// file name with no path.
pub fn sum_of(sums: &str, name: &str) -> Option<String> {
    let mut found = sums.split('\n').filter_map(|line| {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let (hash, rest) = line.split_at_checked(64)?;
        let named = rest.strip_prefix("  ")?;
        let lower_hex = hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        (lower_hex && named == name && !named.contains(['/', '\\'])).then(|| hash.to_string())
    });
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

// ----------------------------------------------------- the stamp and the lock

fn update_dir(home: &Path) -> Result<PathBuf, String> {
    let dir = home.join(UPDATE_DIR);
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("{} could not be made: {error}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

pub fn stamp_path(home: &Path, name: &str) -> PathBuf {
    home.join(UPDATE_DIR).join(format!("{name}.json"))
}

/// What is kept between a program's starts: `due` is the gate's, the rest
/// (`checked`, `latest`, `result`) this module's.
pub fn read_stamp(home: &Path, name: &str) -> Map<String, Value> {
    std::fs::read_to_string(stamp_path(home, name))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// Change fields of the stamp, keeping the others. A stamp that cannot be
/// written is not worth a failed update.
fn write_stamp(home: &Path, name: &str, change: &[(&str, &str)]) {
    let Ok(dir) = update_dir(home) else {
        return;
    };
    let mut stamp = read_stamp(home, name);
    for (key, value) in change {
        stamp.insert((*key).to_string(), Value::String((*value).to_string()));
    }
    let path = dir.join(format!("{name}.json"));
    let temp = dir.join(format!("{name}.json.{}.tmp", std::process::id()));
    let written = std::fs::write(&temp, format!("{}\n", Value::Object(stamp)))
        .and_then(|()| std::fs::rename(&temp, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
}

fn age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.elapsed().unwrap_or(Duration::ZERO))
}

/// The update lock of a program, held until it is dropped.
#[derive(Debug)]
struct Lock {
    path: PathBuf,
    mine: String,
}

impl Drop for Lock {
    fn drop(&mut self) {
        // only the lock this start made: one taken over since is another start's
        if std::fs::read_to_string(&self.path).is_ok_and(|text| text == self.mine) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Take the program's update lock without waiting; None when another start
/// holds it. A lock a dead start left is taken away by one start only: the
/// rename is the one step two starts cannot both make.
fn take_lock(home: &Path, name: &str, stale: Duration) -> Option<Lock> {
    let dir = update_dir(home).ok()?;
    let path = dir.join(format!("{name}.lock"));
    let mut random = [0u8; 8];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random).ok()?;
    let mine = format!("{}.{}", std::process::id(), hex(&random));
    let make = || {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut file| file.write_all(mine.as_bytes()))
            .is_ok()
    };
    if !make() {
        if age(&path)? <= stale {
            return None;
        }
        let aside = dir.join(format!("{name}.lock.{mine}"));
        std::fs::rename(&path, &aside).ok()?;
        // what was renamed is the old lock, unless a start replaced it in between: that one is put back
        if age(&aside)? <= stale {
            // a link, not a rename: it does not go over a lock a third start made meanwhile
            let _ = std::fs::hard_link(&aside, &path);
            let _ = std::fs::remove_file(&aside);
            return None;
        }
        let _ = std::fs::remove_file(&aside);
        if !make() {
            return None;
        }
    }
    Some(Lock { path, mine })
}

fn scratch_prefix(name: &str) -> String {
    format!("{name}.scratch-")
}

/// Remove the scratch directories a killed start of this program left.
fn remove_old_scratch(dir: &Path, name: &str) {
    let prefix = scratch_prefix(name);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(rest) = file_name
            .to_str()
            .and_then(|text| text.strip_prefix(&prefix))
        else {
            continue;
        };
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// A directory that is removed when it is dropped.
#[derive(Debug)]
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_scratch(parent: &Path, prefix: &str) -> Result<Scratch, String> {
    let mut random = [0u8; 8];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random)
        .map_err(|_| "no random bytes".to_string())?;
    let path = parent.join(format!("{prefix}{}", hex(&random)));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&path)
        .map_err(|error| format!("{} could not be made: {error}", path.display()))?;
    Ok(Scratch(path))
}

// ------------------------------------------------------------------ the install

/// Why a package is not installed: it is not this release (`Refused`), or
/// it could not be unpacked or put in place (`Failed`).
#[derive(Debug)]
enum Unfit {
    Refused(String),
    Failed(String),
}

fn staging_prefix() -> &'static str {
    ".new-"
}

fn link_prefix() -> &'static str {
    ".current-"
}

/// A release that is being removed: renamed first, so a kill leaves no
/// half of one under its version's name.
fn removed_prefix() -> &'static str {
    ".old-"
}

/// Hold the copy's directory for one update: a lock on the directory
/// itself, which every start sees whatever its configuration directory,
/// and which ends with the process. None when another start holds it.
#[cfg(unix)]
fn lock_base(base: &Path) -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    let directory = std::fs::File::open(base).ok()?;
    // SAFETY: the descriptor is open for the whole call.
    let held = unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    held.then_some(directory)
}

#[cfg(not(unix))]
fn lock_base(_base: &Path) -> Option<std::fs::File> {
    None
}

/// Whether a file may be run by someone.
#[cfg(unix)]
fn runnable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runnable(path: &Path) -> bool {
    path.is_file()
}

/// Ask the system to write a directory's entries out; a failure is not one of the update.
fn sync_directory(path: &Path) {
    if let Ok(directory) = std::fs::File::open(path) {
        let _ = directory.sync_all();
    }
}

/// Remove what a killed update left in the copy's directory: a release
/// half unpacked, a link not yet put in place.
fn remove_old_staging(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(text) = file_name.to_str() else {
            continue;
        };
        let rest = text
            .strip_prefix(staging_prefix())
            .or_else(|| text.strip_prefix(link_prefix()))
            .or_else(|| text.strip_prefix(removed_prefix()));
        if rest.is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit()))
        {
            let path = entry.path();
            if path.is_dir() && !path.is_symlink() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Unpack the package in the copy's directory and see that it is this
/// program at this version for this target. Nothing in use is touched.
fn stage(copy: &InstalledCopy, file: &Path, exe: &Path, version: &str) -> Result<Scratch, Unfit> {
    // in the copy's directory, so putting the release in place is a rename on one file system
    let staging = make_scratch(&copy.base, staging_prefix()).map_err(Unfit::Failed)?;
    crate::archive::unpack(file, &staging.0, &copy.name, UNPACKED_MAX_BYTES)
        .map_err(Unfit::Refused)?;
    let fresh = staging.0.join(&copy.name).join(version);
    let (name, packed_version, target) = read_release(&fresh).map_err(|_| {
        Unfit::Refused(format!(
            "the package has no {}/{version}/{RELEASE_FILE}",
            copy.name
        ))
    })?;
    if name != copy.name || packed_version != version || target != copy.target {
        return Err(Unfit::Refused(format!(
            "the package is {name} {packed_version} for {target}, not {} {version} for {}",
            copy.name, copy.target
        )));
    }
    let program = exe
        .file_name()
        .ok_or_else(|| Unfit::Failed("the program's own file has no name".to_string()))?;
    // a release that cannot run would leave the program unable to repair itself
    if !runnable(&fresh.join("bin").join(program)) {
        return Err(Unfit::Refused(format!(
            "the package has no bin/{} that can be run",
            program.to_string_lossy()
        )));
    }
    let harness = Path::new("bin").join("abai-harness");
    if copy.release.join(&harness).is_file() && !runnable(&fresh.join(&harness)) {
        return Err(Unfit::Refused(
            "the package has no bin/abai-harness that can be run, and the installed release has one"
                .to_string(),
        ));
    }
    Ok(staging)
}

/// Put the unpacked release beside the installed one and point `current`
/// at it. The link is replaced by a rename, so at every moment it points
/// at a whole release: this one or the one before. When the link cannot
/// be moved, the new release is removed and the installed one stays in use.
fn install(copy: &InstalledCopy, staging: &Scratch, version: &str) -> Result<(), String> {
    let fresh = staging.0.join(&copy.name).join(version);
    let release = copy.base.join(version);
    // the release in use is the one this update started from, or another start changed it meanwhile
    if current_release(&copy.base).as_deref() != Some(copy.version.as_str()) {
        return Err("the release in use changed while this update was made".to_string());
    }
    // what an update that was killed after this step left: it is not the release in use
    if let Ok(found) = std::fs::symlink_metadata(&release) {
        let removed = if found.is_dir() {
            std::fs::remove_dir_all(&release)
        } else {
            std::fs::remove_file(&release)
        };
        removed.map_err(|error| format!("{} could not be removed: {error}", release.display()))?;
    }
    std::fs::rename(&fresh, &release)
        .map_err(|error| format!("the new release could not be put in place: {error}"))?;
    sync_directory(&copy.base);
    let linked = (|| -> Result<(), String> {
        let mut random = [0u8; 8];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random)
            .map_err(|_| "no random bytes".to_string())?;
        let link = copy.base.join(format!("{}{}", link_prefix(), hex(&random)));
        #[cfg(unix)]
        std::os::unix::fs::symlink(version, &link)
            .map_err(|error| format!("the link to the new release could not be made: {error}"))?;
        #[cfg(not(unix))]
        return Err("an update needs a Unix system in this build".to_string());
        #[cfg(unix)]
        std::fs::rename(&link, copy.base.join(CURRENT_LINK)).map_err(|error| {
            let _ = std::fs::remove_file(&link);
            format!("the link to the new release could not be put in place: {error}")
        })
    })();
    if let Err(error) = linked {
        let _ = std::fs::remove_dir_all(&release);
        return Err(error);
    }
    sync_directory(&copy.base);
    Ok(())
}

/// Remove the releases older than the one an update came from: a process
/// still running on that one keeps its directory until the update after.
/// A release of a higher version that someone put beside is not touched.
/// Each is renamed away first, so a kill leaves no half of a release
/// under its version's name; what the rename left is swept by the next update.
fn remove_older_releases(copy: &InstalledCopy, version: &str) {
    let Some(came_from) = parse_version(&copy.version) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&copy.base) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(text) = file_name.to_str() else {
            continue;
        };
        let path = entry.path();
        if text != version
            && text != copy.version
            && parse_version(text)
                .is_some_and(|parsed| parsed.text == text && parsed.core <= came_from.core)
            && path.is_dir()
            && !path.is_symlink()
            && read_release(&path).is_ok_and(|(name, ..)| name == copy.name)
        {
            let mut random = [0u8; 8];
            if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random)
                .is_err()
            {
                continue;
            }
            let aside = copy
                .base
                .join(format!("{}{}", removed_prefix(), hex(&random)));
            if std::fs::rename(&path, &aside).is_ok() {
                let _ = std::fs::remove_dir_all(&aside);
            }
        }
    }
}

// ------------------------------------------------------------------- the update

/// Look for a newer release of the program and, unless the mode is
/// `Check`, install it. What happened is the outcome.
pub fn run(request: Request) -> Outcome {
    let Request {
        manifest,
        exe,
        mode,
        env,
        now_ms,
        timeouts,
        say,
        pid,
    } = request;
    let name = manifest.name.as_str();
    let skipped = |reason: String| Outcome::Skipped { reason };
    let Some(declared) = &manifest.update else {
        return skipped(format!("{name} declares no update source"));
    };
    let safe = name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !safe {
        return skipped(format!("{name} is not a name an update can use"));
    }
    let source = match parse_source(&declared.source) {
        Ok(source) => source,
        Err(reason) => return skipped(reason),
    };
    let Some(home) = config::home(env) else {
        return skipped("neither ABAI_HOME nor HOME is set".to_string());
    };

    // 1. the switch, the installed copy, the lock
    if mode == UpdateMode::Start {
        if env(ENV_AUTOUPDATE).is_some_and(|value| value.trim().eq_ignore_ascii_case("off")) {
            return skipped(format!("{ENV_AUTOUPDATE}=off"));
        }
        // a configuration that cannot be read does not say the person left updates on
        match config::load_config(&home) {
            Ok(settings) if settings.autoupdate() => {}
            Ok(_) => return skipped("autoupdate is off".to_string()),
            Err(reason) => return skipped(reason),
        }
    }
    let copy = match installed_copy(exe, name) {
        Ok(copy) => copy,
        Err(reason) => return skipped(reason),
    };
    let Some(installed) = parse_version(&copy.version) else {
        return skipped(format!(
            "the installed version {} is not a version",
            copy.version
        ));
    };
    if copy.target != TARGET {
        return skipped(format!(
            "this copy is for {}, and this harness for {TARGET}",
            copy.target
        ));
    }
    let installed_text = installed.text.clone();
    if mode != UpdateMode::Check && !writable(&copy.base) {
        return skipped("this copy cannot be written by this user".to_string());
    }

    // `Check` installs nothing, so it neither waits on another start nor moves the daily limit
    let _lock = if mode == UpdateMode::Check {
        None
    } else {
        match take_lock(&home, name, timeouts.lock_stale) {
            Some(lock) => Some(lock),
            None => return skipped(format!("another start of {name} is updating")),
        }
    };
    // the copy's own directory is held too: two starts with different configuration
    // directories share the copy, not the lock above
    let _held = if mode == UpdateMode::Check {
        None
    } else {
        match lock_base(&copy.base) {
            Some(held) => {
                remove_old_staging(&copy.base);
                Some(held)
            }
            None => return skipped(format!("another start of {name} is updating")),
        }
    };
    let checked = rfc3339(now_ms);
    let finish = |outcome: Outcome| -> Outcome {
        if mode != UpdateMode::Check {
            let latest = match &outcome {
                Outcome::Updated { to, .. } => Some(to.clone()),
                Outcome::Current { latest, .. } => latest.clone(),
                Outcome::Available { latest, .. }
                | Outcome::Refused { latest, .. }
                | Outcome::Failed { latest, .. } => Some(latest.clone()),
                _ => None,
            };
            let mut change = vec![
                ("checked", checked.as_str()),
                ("result", outcome.status().as_str()),
            ];
            if let Some(latest) = &latest {
                change.push(("latest", latest.as_str()));
            }
            write_stamp(&home, name, &change);
        }
        outcome
    };
    if mode != UpdateMode::Check {
        // asked by the person: the next check by itself is a day from now, as after any check
        if mode == UpdateMode::Now {
            write_stamp(&home, name, &[("due", checked.as_str())]);
        }
        if let Ok(dir) = update_dir(&home) {
            remove_old_scratch(&dir, name);
        }
    }

    // 2. the highest published release
    let agent = agent();
    let asked = if mode == UpdateMode::Start {
        timeouts.check
    } else {
        timeouts.asked_check
    };
    let listed = (|| -> Result<Option<Release>, String> {
        let deadline = Instant::now() + asked;
        let mut response = get(&agent, &source.releases, &source.origin, deadline)?;
        if response.status().as_u16() == 404 {
            return Err(format!("{} is not a repository there", declared.source));
        }
        ok_status(&response)?;
        let body = response
            .body_mut()
            .with_config()
            .limit(RELEASES_MAX_BYTES)
            .read_to_vec()
            .map_err(|error| error.to_string())?;
        let value: Value =
            serde_json::from_slice(&body).map_err(|_| "the answer is not JSON".to_string())?;
        highest_release(&value)
    })();
    let found = match listed {
        Ok(found) => found,
        Err(reason) => {
            return finish(Outcome::Offline {
                installed: installed_text,
                reason,
            });
        }
    };

    // 3. only a higher version
    let Some(found) = found else {
        return finish(Outcome::Current {
            installed: installed_text,
            latest: None,
        });
    };
    let latest = found.version.text.clone();
    if !replaces(&found.version, &installed) {
        return finish(Outcome::Current {
            installed: installed_text,
            latest: Some(latest),
        });
    }
    if mode == UpdateMode::Check {
        return Outcome::Available {
            installed: installed_text,
            latest,
        };
    }

    let record = |outcome: &str, error: Option<&str>| {
        let path = audit::resolve(
            &manifest.audit.path,
            Some(&copy.release),
            env("HOME").map(PathBuf::from).as_deref(),
        );
        let mut log = AuditLog::open(path);
        let entry = Entry::new("update", &latest)
            .pid(pid)
            .outcome(outcome)
            .value(
                "value",
                &json!({"from": installed_text, "to": latest, "source": declared.source}),
            )
            .maybe("error", error);
        log.record(entry)
    };
    macro_rules! refused {
        ($reason:expr) => {{
            let reason: String = $reason;
            record("error", Some(&reason));
            say(&format!(
                "{name}: release {latest} was not installed: {reason}"
            ));
            return finish(Outcome::Refused {
                installed: installed_text,
                latest,
                reason,
            });
        }};
    }
    macro_rules! failed {
        ($reason:expr) => {{
            let reason: String = $reason;
            record("failed", Some(&reason));
            say(&format!("{name}: the update to {latest} failed: {reason}"));
            return finish(Outcome::Failed {
                installed: installed_text,
                latest,
                reason,
            });
        }};
    }

    // 4. the package's name is worked out here, never taken from the source
    let package = package_name(name, &latest, TARGET);
    let asset = |wanted: &str| -> Option<Option<&Asset>> {
        let mut named = found.assets.iter().filter(|asset| asset.name == wanted);
        let first = named.next();
        // exactly one: None when there are two
        named.next().is_none().then_some(first)
    };
    let (Some(Some(sums_asset)), Some(Some(signature_asset))) =
        (asset(SUMS_NAME), asset(SIGNATURE_NAME))
    else {
        refused!("it is not signed".to_string());
    };
    let Some(Some(package_asset)) = asset(&package) else {
        refused!(format!("it has no {package}"));
    };
    for asset in [sums_asset, signature_asset, package_asset] {
        if origin_of(&asset.url) != Some(source.origin.as_str()) {
            refused!(format!("{} is not on {}", asset.name, source.origin));
        }
    }

    // 5. the two small files first: a release that is not signed for this package costs no large download
    let deadline = Instant::now() + timeouts.download;
    let small = download(
        &agent,
        &sums_asset.url,
        &source.origin,
        SUMS_MAX_BYTES,
        deadline,
    )
    .and_then(|sums| {
        let signatures = download(
            &agent,
            &signature_asset.url,
            &source.origin,
            SIGNATURE_MAX_BYTES,
            deadline,
        )?;
        Ok((sums, String::from_utf8_lossy(&signatures).into_owned()))
    });
    let (sums, signatures) = match small {
        Ok(small) => small,
        Err(error) => failed!(format!("it could not be downloaded ({error})")),
    };
    if !signature_verifies(&declared.keys, &sums, &signatures) {
        refused!("its signature does not verify".to_string());
    }
    let Some(expected) = sum_of(&String::from_utf8_lossy(&sums), &package) else {
        refused!(format!("{SUMS_NAME} does not name {package} once"));
    };

    // 6. the package and its hash
    let scratch = match update_dir(&home).and_then(|dir| make_scratch(&dir, &scratch_prefix(name)))
    {
        Ok(scratch) => scratch,
        Err(error) => failed!(error),
    };
    let file = scratch.0.join(&package);
    let digest = match download_to(&agent, &package_asset.url, &source.origin, &file, deadline) {
        Ok(digest) => digest,
        Err(error) => failed!(format!("it could not be downloaded ({error})")),
    };
    if digest != expected {
        refused!(format!("the hash of {package} does not match"));
    }

    // what the package says it is, read before the copy is touched
    let staging = match stage(&copy, &file, exe, &latest) {
        Ok(staging) => staging,
        Err(Unfit::Refused(reason)) => refused!(reason),
        Err(Unfit::Failed(reason)) => failed!(reason),
    };

    // 7. the install, then the installed version read back
    say(&format!(
        "{name}: updating {installed_text} to {latest} from {}",
        source.origin
    ));
    if let Err(error) = install(&copy, &staging, &latest) {
        failed!(error);
    }
    match (
        current_release(&copy.base),
        read_release(&copy.base.join(&latest)),
    ) {
        (Some(current), Ok((_, installed_now, _)))
            if current == latest && installed_now == latest => {}
        _ => failed!("the release was put in place, and it is not the one in use".to_string()),
    }
    remove_older_releases(&copy, &latest);

    // 8. the record
    record("ok", None);
    say(&format!("{name}: updated to {latest}"));
    finish(Outcome::Updated {
        from: installed_text,
        to: latest,
    })
}

/// What `doctor` reports of updating, with no network call. None when the
/// program declares no update.
pub fn status(
    manifest: &Manifest,
    env: &dyn Fn(&str) -> Option<String>,
    exe: Option<&Path>,
) -> Option<String> {
    let declared = manifest.update.as_ref()?;
    let home = config::home(env);
    let autoupdate =
        if env(ENV_AUTOUPDATE).is_some_and(|value| value.trim().eq_ignore_ascii_case("off")) {
            format!("off ({ENV_AUTOUPDATE})")
        } else {
            match home.as_deref().map(config::load_config) {
                Some(Ok(settings)) if settings.autoupdate() => "on".to_string(),
                Some(Ok(_)) => "off".to_string(),
                _ => "off (the configuration cannot be read)".to_string(),
            }
        };
    let copy = match exe.map(|exe| installed_copy(exe, &manifest.name)) {
        Some(Ok(copy)) => format!("installed {}", copy.version),
        Some(Err(reason)) => format!("not updated here ({reason})"),
        None => "not updated here (the program's own file is not known)".to_string(),
    };
    let stamp = home
        .map(|home| read_stamp(&home, &manifest.name))
        .unwrap_or_default();
    let text = |key: &str| stamp.get(key).and_then(Value::as_str);
    let last = match text("checked") {
        None => "never checked".to_string(),
        Some(checked) => match (text("result"), text("latest")) {
            (Some(result), Some(latest)) => {
                format!("last checked {checked} ({result}, latest {latest})")
            }
            (Some(result), None) => format!("last checked {checked} ({result})"),
            _ => format!("last checked {checked}"),
        },
    };
    Some(format!(
        "source {}; autoupdate {autoupdate}; {copy}; {last}",
        declared.source
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{self, Entry as Packed};
    use abai_stub::declare::Declarations;
    use abai_stub::manifest::Mode;
    use base64::engine::general_purpose::STANDARD;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    const NOW: u64 = 1_796_040_000_000;
    const CHECKED: &str = "2026-11-30T12:00:00.000Z";
    const RELEASES_PATH: &str = "/api/v1/repos/abaigrams/demo/releases";
    const TIMEOUTS: Timeouts = Timeouts {
        check: Duration::from_millis(500),
        asked_check: Duration::from_millis(500),
        download: Duration::from_secs(3),
        lock_stale: Duration::from_secs(15 * 60),
    };

    // ------------------------------------------------------------ the shelf

    /// What the shelf answers on one path.
    #[derive(Debug, Clone)]
    enum Route {
        Answer {
            status: u16,
            headers: Vec<(String, String)>,
            body: Vec<u8>,
        },
        /// The connection is held open and nothing is ever sent.
        Never,
    }

    #[derive(Debug, Default)]
    struct ShelfState {
        routes: HashMap<String, Route>,
        /// What the releases path answers when no route is set for it.
        releases: Vec<Value>,
        /// Each request line, in order.
        lines: Vec<String>,
    }

    /// A fake Forgejo: one accept thread, a thread a connection, HTTP/1.1
    /// with `connection: close`. It ends when it is dropped.
    #[derive(Debug)]
    struct Shelf {
        addr: SocketAddr,
        origin: String,
        state: Arc<Mutex<ShelfState>>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    fn serve(stream: TcpStream, state: &Mutex<ShelfState>, stop: &AtomicBool) {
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
        let route = {
            let mut state = state.lock().unwrap();
            state.lines.push(line.trim_end().to_string());
            match state.routes.get(&path) {
                Some(route) => route.clone(),
                None if path == RELEASES_PATH => Route::Answer {
                    status: 200,
                    headers: Vec::new(),
                    body: Value::Array(state.releases.clone())
                        .to_string()
                        .into_bytes(),
                },
                None => Route::Answer {
                    status: 404,
                    headers: Vec::new(),
                    body: b"not found".to_vec(),
                },
            }
        };
        let mut stream = stream;
        match route {
            Route::Never => {
                while !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Route::Answer {
                status,
                headers,
                body,
            } => {
                let mut head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n",
                    body.len()
                );
                for (name, value) in &headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        }
    }

    impl Shelf {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let state = Arc::new(Mutex::new(ShelfState::default()));
            let stop = Arc::new(AtomicBool::new(false));
            let (shared, stopped) = (state.clone(), stop.clone());
            let thread = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let (shared, stopped) = (shared.clone(), stopped.clone());
                    std::thread::spawn(move || serve(stream, &shared, &stopped));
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

        fn source(&self) -> String {
            format!("{}/abaigrams/demo", self.origin)
        }

        fn route(&self, path: &str, route: Route) {
            self.state
                .lock()
                .unwrap()
                .routes
                .insert(path.to_string(), route);
        }

        fn put(&self, path: &str, body: Vec<u8>) {
            self.route(path, answer_with(200, body));
        }

        /// The request targets, in order.
        fn targets(&self) -> Vec<String> {
            self.state
                .lock()
                .unwrap()
                .lines
                .iter()
                .map(|line| line.split_whitespace().nth(1).unwrap_or("").to_string())
                .collect()
        }

        fn count(&self, path: &str) -> usize {
            self.targets()
                .iter()
                .filter(|target| target.split('?').next() == Some(path))
                .count()
        }

        fn releases(&self, change: impl FnOnce(&mut Vec<Value>)) {
            change(&mut self.state.lock().unwrap().releases);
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

    fn answer_with(status: u16, body: Vec<u8>) -> Route {
        Route::Answer {
            status,
            headers: Vec::new(),
            body,
        }
    }

    fn download_path(tag: &str, file: &str) -> String {
        format!("/abaigrams/demo/releases/download/{tag}/{file}")
    }

    // -------------------------------------------------- keys and packages

    fn pair() -> Ed25519KeyPair {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
    }

    fn key_text(pair: &Ed25519KeyPair) -> String {
        format!("ed25519:{}", STANDARD.encode(pair.public_key().as_ref()))
    }

    fn sign(pair: &Ed25519KeyPair, message: &[u8]) -> String {
        STANDARD.encode(pair.sign(message).as_ref())
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
    }

    fn sums_line(bytes: &[u8], file: &str) -> String {
        format!("{}  {file}\n", sha256_hex(bytes))
    }

    fn dir_entry(path: &str) -> Packed {
        dir_entry_mode(path, 0o755)
    }

    fn dir_entry_mode(path: &str, mode: u32) -> Packed {
        Packed {
            path: path.to_string(),
            mode,
            data: None,
        }
    }

    fn file_entry(path: &str, mode: u32, data: &[u8]) -> Packed {
        Packed {
            path: path.to_string(),
            mode,
            data: Some(data.to_vec()),
        }
    }

    fn release_json(name: &str, version: &str, target: &str) -> Vec<u8> {
        json!({"name": name, "version": version, "target": target})
            .to_string()
            .into_bytes()
    }

    fn bin_bytes(version: &str) -> Vec<u8> {
        format!("binary {version}").into_bytes()
    }

    /// The entries of a package of demo whose release file says these, in
    /// the directory `demo/<version>`.
    fn entries(name: &str, version: &str, target: &str) -> Vec<Packed> {
        entries_in(version, name, version, target)
    }

    /// The entries of a package of demo in the directory `demo/<dir>`,
    /// whose release file says `name`, `version` and `target`.
    fn entries_in(dir: &str, name: &str, version: &str, target: &str) -> Vec<Packed> {
        vec![
            dir_entry("demo"),
            dir_entry(&format!("demo/{dir}")),
            dir_entry(&format!("demo/{dir}/bin")),
            file_entry(&format!("demo/{dir}/bin/demo"), 0o755, &bin_bytes(version)),
            file_entry(&format!("demo/{dir}/abaigram.yaml"), 0o644, b"name: demo\n"),
            file_entry(
                &format!("demo/{dir}/abai-release.json"),
                0o644,
                &release_json(name, version, target),
            ),
        ]
    }

    fn package(version: &str) -> Vec<u8> {
        archive::tar_gz(&entries("demo", version, TARGET)).unwrap()
    }

    // ------------------------------------------------------------ the fixture

    struct Fx {
        dir: PathBuf,
        /// The copy's directory: `<dir>/apps/demo`.
        base: PathBuf,
        /// The release installed at the start: `<base>/0.1.0`.
        release: PathBuf,
        /// The real path of the program: `<release>/bin/demo`.
        exe: PathBuf,
        home: PathBuf,
        audit: PathBuf,
        shelf: Shelf,
        a: Ed25519KeyPair,
        b: Ed25519KeyPair,
        manifest: Manifest,
        env: HashMap<String, String>,
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&self.base, std::fs::Permissions::from_mode(0o755));
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn manifest_for(source: &str, key: &str, audit: &Path) -> Manifest {
        Declarations::new("demo", [Mode::Turns])
            .update(source, [key.to_string()])
            .audit_path(audit.to_str().unwrap())
            .manifest()
            .unwrap()
    }

    fn set_mode(path: &Path, mode: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = (path, mode);
    }

    fn mode_of(path: &Path) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            0
        }
    }

    impl Fx {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("abai-update-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let dir = std::fs::canonicalize(&dir).unwrap();
            let base = dir.join("apps").join("demo");
            let release = base.join("0.1.0");
            let home = dir.join("home");
            std::fs::create_dir_all(&home).unwrap();
            let audit = dir.join("audit.jsonl");
            let shelf = Shelf::start();
            let a = pair();
            let b = pair();
            let manifest = manifest_for(&shelf.source(), &key_text(&a), &audit);
            let env = HashMap::from([
                ("ABAI_HOME".to_string(), home.to_str().unwrap().to_string()),
                ("HOME".to_string(), dir.to_str().unwrap().to_string()),
            ]);
            let fx = Self {
                exe: release.join("bin/demo"),
                dir,
                base,
                release,
                home,
                audit,
                shelf,
                a,
                b,
                manifest,
                env,
            };
            fx.make_release("0.1.0");
            fx.point_current("0.1.0");
            assert_eq!(std::fs::canonicalize(&fx.exe).unwrap(), fx.exe);
            fx
        }

        /// Make the release directory `<base>/<version>` by hand, as a package unpacks.
        fn make_release(&self, version: &str) {
            let release = self.base.join(version);
            std::fs::create_dir_all(release.join("bin")).unwrap();
            let exe = release.join("bin/demo");
            std::fs::write(&exe, bin_bytes(version)).unwrap();
            set_mode(&exe, 0o755);
            std::fs::write(
                release.join(RELEASE_FILE),
                release_json("demo", version, TARGET),
            )
            .unwrap();
            std::fs::write(release.join("abaigram.yaml"), "name: demo\n").unwrap();
        }

        /// Point `<base>/current` at the release named `target`.
        fn point_current(&self, target: &str) {
            let link = self.base.join(CURRENT_LINK);
            let _ = std::fs::remove_file(&link);
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, &link).unwrap();
        }

        /// What `<base>/current` points at.
        fn current(&self) -> String {
            std::fs::read_link(self.base.join(CURRENT_LINK))
                .unwrap()
                .to_string_lossy()
                .into_owned()
        }

        /// The names in `<base>` that an update makes and must not leave.
        fn temporaries(&self) -> Vec<String> {
            Self::names(&self.base)
                .into_iter()
                .filter(|name| name.starts_with(".new-") || name.starts_with(".current-"))
                .collect()
        }

        /// Release `version` is in `<base>`, whole, with its own bytes.
        fn assert_release(&self, version: &str) {
            let release = self.base.join(version);
            assert_eq!(
                std::fs::read(release.join("bin/demo")).unwrap(),
                bin_bytes(version),
                "{version}"
            );
            assert_eq!(mode_of(&release.join("bin/demo")), 0o755, "{version}");
            assert_eq!(read_release(&release).unwrap().1, version);
            assert_eq!(
                std::fs::read(release.join("abaigram.yaml")).unwrap(),
                b"name: demo\n",
                "{version}"
            );
        }

        fn run(&self, mode: UpdateMode) -> (Outcome, Vec<String>) {
            let mut said = Vec::new();
            let env = |name: &str| self.env.get(name).cloned();
            let outcome = super::run(Request {
                manifest: &self.manifest,
                exe: &self.exe,
                mode,
                env: &env,
                now_ms: NOW,
                timeouts: TIMEOUTS,
                say: &mut |line: &str| said.push(line.to_string()),
                pid: std::process::id(),
            });
            (outcome, said)
        }

        fn start(&self) -> (Outcome, Vec<String>) {
            self.run(UpdateMode::Start)
        }

        /// Register files as the assets of a release with this tag, and put
        /// the release in the list. The index of the release in the list.
        fn publish_files(&self, tag: &str, files: Vec<(String, Vec<u8>)>) -> usize {
            let mut assets = Vec::new();
            for (name, bytes) in files {
                let path = download_path(tag, &name);
                assets.push(json!({"name": name, "browser_download_url": format!("{}{path}", self.shelf.origin)}));
                self.shelf.put(&path, bytes);
            }
            let mut at = 0;
            self.shelf.releases(|list| {
                list.push(
                    json!({"tag_name": tag, "draft": false, "prerelease": false, "assets": assets}),
                );
                at = list.len() - 1;
            });
            at
        }

        /// A release of these package bytes, signed by A.
        fn publish_package(&self, version: &str, bytes: Vec<u8>) -> usize {
            let file = package_name("demo", version, TARGET);
            let sums = sums_line(&bytes, &file);
            let signature = format!("{}\n", sign(&self.a, sums.as_bytes()));
            self.publish_files(
                &format!("v{version}"),
                vec![
                    (file, bytes),
                    (SUMS_NAME.to_string(), sums.into_bytes()),
                    (SIGNATURE_NAME.to_string(), signature.into_bytes()),
                ],
            )
        }

        fn publish(&self, version: &str) -> usize {
            self.publish_package(version, package(version))
        }

        fn package_path(&self, version: &str) -> String {
            download_path(
                &format!("v{version}"),
                &package_name("demo", version, TARGET),
            )
        }

        fn audit_lines(&self) -> Vec<Value> {
            std::fs::read_to_string(&self.audit)
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        fn stamp(&self) -> Option<Value> {
            let text = std::fs::read_to_string(self.home.join("update/demo.json")).ok()?;
            Some(serde_json::from_str(&text).unwrap())
        }

        fn names(dir: &Path) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        }

        fn update_names(&self) -> Vec<String> {
            Self::names(&self.home.join(UPDATE_DIR))
        }

        fn write_config(&self, text: &str) {
            std::fs::write(self.home.join("config.json"), text).unwrap();
        }

        fn lock_path(&self) -> PathBuf {
            self.home.join(UPDATE_DIR).join("demo.lock")
        }

        fn write_lock(&self) {
            std::fs::create_dir_all(self.home.join(UPDATE_DIR)).unwrap();
            std::fs::write(self.lock_path(), "4242.other").unwrap();
        }

        /// The installed copy is still 0.1.0, in use, and nothing was left beside it.
        fn assert_untouched(&self) {
            assert_eq!(self.current(), "0.1.0");
            assert_eq!(std::fs::read(&self.exe).unwrap(), bin_bytes("0.1.0"));
            self.assert_release("0.1.0");
            assert!(!self.base.join("0.2.0").exists());
            assert!(self.temporaries().is_empty(), "{:?}", self.temporaries());
            let names = Self::names(&self.base);
            assert_eq!(names, ["0.1.0", "current"], "{names:?}");
        }
    }

    fn reason(outcome: &Outcome) -> &str {
        match outcome {
            Outcome::Skipped { reason }
            | Outcome::Offline { reason, .. }
            | Outcome::Refused { reason, .. }
            | Outcome::Failed { reason, .. } => reason,
            other => panic!("no reason in {other:?}"),
        }
    }

    fn updated(from: &str, to: &str) -> Outcome {
        Outcome::Updated {
            from: from.to_string(),
            to: to.to_string(),
        }
    }

    fn assert_refused(outcome: &Outcome, needle: &str) {
        assert!(
            matches!(outcome, Outcome::Refused { .. }) && reason(outcome).contains(needle),
            "{outcome:?}"
        );
    }

    fn assert_failed(outcome: &Outcome, needle: &str) {
        assert!(
            matches!(outcome, Outcome::Failed { .. }) && reason(outcome).contains(needle),
            "{outcome:?}"
        );
    }

    fn assert_skipped(outcome: &Outcome, needle: &str) {
        assert!(
            matches!(outcome, Outcome::Skipped { .. }) && reason(outcome).contains(needle),
            "{outcome:?}"
        );
    }

    // ------------------------------------------------------------- mode Start

    #[test]
    fn a_newer_signed_release_is_installed_beside_the_copy_and_made_current() {
        let fx = Fx::new("newer");
        fx.publish("0.2.0");
        let (outcome, said) = fx.start();
        assert_eq!(outcome, updated("0.1.0", "0.2.0"));
        assert_eq!(fx.current(), "0.2.0");
        fx.assert_release("0.2.0");
        assert_eq!(
            std::fs::read(fx.base.join("current/bin/demo")).unwrap(),
            bin_bytes("0.2.0")
        );
        // the release the update came from is kept, whole
        fx.assert_release("0.1.0");
        let left = Fx::names(&fx.base);
        assert_eq!(left, ["0.1.0", "0.2.0", "current"], "{left:?}");
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(said[0].contains("updating 0.1.0 to 0.2.0"), "{said:?}");
        assert!(said[1].contains("updated to 0.2.0"), "{said:?}");
        let audit = fx.audit_lines();
        assert_eq!(audit.len(), 1, "{audit:?}");
        assert_eq!(audit[0]["act"], "update");
        assert_eq!(audit[0]["name"], "0.2.0");
        assert_eq!(audit[0]["outcome"], "ok");
        // the program's pid after the time, and no connection
        let keys: Vec<&str> = audit[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["ts", "pid", "act", "name", "outcome", "value"]);
        assert_eq!(audit[0]["pid"], std::process::id());
        assert_eq!(
            audit[0]["value"],
            json!({"from": "0.1.0", "to": "0.2.0", "source": fx.shelf.source()})
        );
        let stamp = fx.stamp().unwrap();
        assert_eq!(stamp["checked"], CHECKED);
        assert_eq!(stamp["latest"], "0.2.0");
        assert_eq!(stamp["result"], "updated");
        assert!(stamp.get("due").is_none(), "{stamp}");
        assert_eq!(fx.update_names(), ["demo.json"]);
    }

    #[test]
    fn a_second_update_removes_the_oldest_release_and_keeps_the_two_newest() {
        let mut fx = Fx::new("second");
        fx.publish("0.2.0");
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        assert_eq!(fx.current(), "0.2.0");
        fx.assert_release("0.1.0");
        fx.assert_release("0.2.0");
        // the next start runs through the link, from the release now in use
        fx.exe = std::fs::canonicalize(fx.base.join("current/bin/demo")).unwrap();
        assert_eq!(fx.exe, fx.base.join("0.2.0/bin/demo"));
        fx.publish("0.3.0");
        assert_eq!(fx.start().0, updated("0.2.0", "0.3.0"));
        assert_eq!(fx.current(), "0.3.0");
        fx.assert_release("0.3.0");
        fx.assert_release("0.2.0");
        assert!(!fx.base.join("0.1.0").exists());
        assert_eq!(Fx::names(&fx.base), ["0.2.0", "0.3.0", "current"]);
    }

    #[test]
    fn a_directory_that_is_not_a_release_of_this_program_is_never_removed() {
        let fx = Fx::new("not-releases");
        // no release file
        std::fs::create_dir_all(fx.base.join("0.0.1")).unwrap();
        std::fs::write(fx.base.join("0.0.1/x"), b"one").unwrap();
        // a release of another program
        std::fs::create_dir_all(fx.base.join("0.0.2/bin")).unwrap();
        std::fs::write(
            fx.base.join("0.0.2").join(RELEASE_FILE),
            release_json("other", "0.0.2", TARGET),
        )
        .unwrap();
        // not a version
        std::fs::create_dir_all(fx.base.join("notes")).unwrap();
        std::fs::write(fx.base.join("notes/x"), b"notes").unwrap();
        // a file named as a version
        std::fs::write(fx.base.join("0.0.3"), b"three").unwrap();
        // an older release of this program: the cleanup does remove it
        fx.make_release("0.0.4");
        fx.publish("0.2.0");
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        assert_eq!(std::fs::read(fx.base.join("0.0.1/x")).unwrap(), b"one");
        assert_eq!(
            read_release(&fx.base.join("0.0.2")).unwrap().0,
            "other".to_string()
        );
        assert_eq!(std::fs::read(fx.base.join("notes/x")).unwrap(), b"notes");
        assert_eq!(std::fs::read(fx.base.join("0.0.3")).unwrap(), b"three");
        assert!(!fx.base.join("0.0.4").exists());
        assert_eq!(
            Fx::names(&fx.base),
            [
                "0.0.1", "0.0.2", "0.0.3", "0.1.0", "0.2.0", "current", "notes"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn leftovers_of_a_killed_update_are_removed_and_other_names_are_left_alone() {
        let fx = Fx::new("leftovers");
        let staging = fx.base.join(".new-0123456789abcdef");
        std::fs::create_dir_all(staging.join("demo")).unwrap();
        std::fs::write(staging.join("demo/x"), b"x").unwrap();
        std::os::unix::fs::symlink("0.1.0", fx.base.join(".current-0123456789abcdef")).unwrap();
        std::fs::create_dir_all(fx.base.join(".new-zzzz")).unwrap();
        std::fs::write(fx.base.join(".new-zzzz/x"), b"z").unwrap();
        std::fs::create_dir_all(fx.base.join(".newer")).unwrap();
        fx.publish("0.2.0");
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        assert!(!staging.exists());
        assert!(
            std::fs::symlink_metadata(fx.base.join(".current-0123456789abcdef")).is_err(),
            "the leftover link is still there"
        );
        // the link was removed, not what it pointed at
        fx.assert_release("0.1.0");
        assert_eq!(std::fs::read(fx.base.join(".new-zzzz/x")).unwrap(), b"z");
        assert!(fx.base.join(".newer").is_dir());
        assert_eq!(
            Fx::names(&fx.base),
            [".new-zzzz", ".newer", "0.1.0", "0.2.0", "current"]
        );
    }

    #[test]
    fn a_leftover_directory_of_the_new_version_is_replaced() {
        let fx = Fx::new("leftover-release");
        std::fs::create_dir_all(fx.base.join("0.2.0/bin")).unwrap();
        std::fs::write(fx.base.join("0.2.0/junk"), b"junk").unwrap();
        std::fs::write(fx.base.join("0.2.0/bin/demo"), b"half").unwrap();
        fx.publish("0.2.0");
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        assert_eq!(fx.current(), "0.2.0");
        fx.assert_release("0.2.0");
        assert!(!fx.base.join("0.2.0/junk").exists());
        fx.assert_release("0.1.0");
        assert!(fx.temporaries().is_empty());
    }

    #[test]
    fn an_old_release_still_running_is_not_updated() {
        let fx = Fx::new("old-running");
        fx.make_release("0.2.0");
        fx.point_current("0.2.0");
        fx.publish("0.3.0");
        let (outcome, said) = fx.start();
        assert_skipped(&outcome, "the one in use is 0.2.0");
        assert!(said.is_empty(), "{said:?}");
        assert!(fx.shelf.targets().is_empty(), "{:?}", fx.shelf.targets());
        assert_eq!(fx.current(), "0.2.0");
        assert_eq!(Fx::names(&fx.base), ["0.1.0", "0.2.0", "current"]);
    }

    #[cfg(unix)]
    #[test]
    fn the_release_directories_get_the_mode_they_were_packed_with() {
        let fx = Fx::new("dir-mode");
        let entries = vec![
            dir_entry("demo"),
            dir_entry_mode("demo/0.2.0", 0o750),
            dir_entry_mode("demo/0.2.0/bin", 0o750),
            file_entry("demo/0.2.0/bin/demo", 0o755, &bin_bytes("0.2.0")),
            file_entry("demo/0.2.0/abaigram.yaml", 0o644, b"name: demo\n"),
            file_entry(
                "demo/0.2.0/abai-release.json",
                0o644,
                &release_json("demo", "0.2.0", TARGET),
            ),
        ];
        fx.publish_package("0.2.0", archive::tar_gz(&entries).unwrap());
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        assert_eq!(mode_of(&fx.base.join("0.2.0")), 0o750);
        assert_eq!(mode_of(&fx.base.join("0.2.0/bin")), 0o750);
        fx.assert_release("0.2.0");
    }

    #[cfg(unix)]
    #[test]
    fn installed_copy_takes_only_the_release_in_use_of_this_program() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("abai-update-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        // one copy a case: `<dir>/<case>/demo/<directory>` with a release file saying
        // `name` and `version`; the base is returned, its `current` link is the case's to make
        let make = |case: &str, name: &str, version: &str, directory: &str| -> PathBuf {
            let base = dir.join(case).join("demo");
            let release = base.join(directory);
            std::fs::create_dir_all(release.join("bin")).unwrap();
            std::fs::write(release.join("bin/demo"), b"x").unwrap();
            std::fs::write(
                release.join(RELEASE_FILE),
                release_json(name, version, TARGET),
            )
            .unwrap();
            base
        };
        let not = "this copy is not an installed release";

        // accepted
        let base = make("good", "demo", "0.1.0", "0.1.0");
        symlink("0.1.0", base.join("current")).unwrap();
        assert_eq!(
            installed_copy(&base.join("0.1.0/bin/demo"), "demo"),
            Ok(InstalledCopy {
                base: base.clone(),
                release: base.join("0.1.0"),
                name: "demo".into(),
                version: "0.1.0".into(),
                target: TARGET.into(),
            })
        );

        let mut cases: Vec<(&str, PathBuf, &str)> = Vec::new();
        // not <x>/bin/<file>
        let base = make("no-bin", "demo", "0.1.0", "0.1.0");
        symlink("0.1.0", base.join("current")).unwrap();
        std::fs::write(base.join("0.1.0/demo"), b"x").unwrap();
        cases.push(("no-bin", base.join("0.1.0/demo"), not));
        // no release file
        let base = make("no-release", "demo", "0.1.0", "0.1.0");
        symlink("0.1.0", base.join("current")).unwrap();
        std::fs::remove_file(base.join("0.1.0").join(RELEASE_FILE)).unwrap();
        cases.push(("no-release", base.join("0.1.0/bin/demo"), not));
        // another program's release
        let base = make("other", "other", "0.1.0", "0.1.0");
        symlink("0.1.0", base.join("current")).unwrap();
        cases.push(("other", base.join("0.1.0/bin/demo"), "is a release of"));
        // the release file's version is not its directory's name
        let base = make("misnamed", "demo", "0.1.1", "0.1.0");
        symlink("0.1.0", base.join("current")).unwrap();
        cases.push((
            "misnamed",
            base.join("0.1.0/bin/demo"),
            "and its directory is",
        ));
        // `current` points at another release
        let base = make("another", "demo", "0.1.0", "0.1.0");
        make("another", "demo", "0.2.0", "0.2.0");
        symlink("0.2.0", base.join("current")).unwrap();
        cases.push((
            "another",
            base.join("0.1.0/bin/demo"),
            "this is release 0.1.0, and the one in use is 0.2.0",
        ));
        // no `current`
        let base = make("no-current", "demo", "0.1.0", "0.1.0");
        cases.push(("no-current", base.join("0.1.0/bin/demo"), not));
        // `current` is a directory, not a link
        let base = make("current-dir", "demo", "0.1.0", "0.1.0");
        std::fs::create_dir_all(base.join("current/bin")).unwrap();
        cases.push(("current-dir", base.join("0.1.0/bin/demo"), not));
        // `current` points at the right release, by an absolute path
        let base = make("absolute", "demo", "0.1.0", "0.1.0");
        symlink(base.join("0.1.0"), base.join("current")).unwrap();
        cases.push(("absolute", base.join("0.1.0/bin/demo"), not));
        // `current` points at a path of two parts
        let base = make("two-parts", "demo", "0.1.0", "0.1.0");
        std::fs::create_dir_all(base.join("a/b")).unwrap();
        symlink("a/b", base.join("current")).unwrap();
        cases.push(("two-parts", base.join("0.1.0/bin/demo"), not));

        for (case, exe, needle) in cases {
            match installed_copy(&exe, "demo") {
                Err(reason) => {
                    if needle == not {
                        assert_eq!(reason, not, "{case}");
                    } else {
                        assert!(reason.contains(needle), "{case}: {reason}");
                    }
                }
                Ok(copy) => panic!("{case}: taken as {copy:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_release_that_is_not_newer_is_current_and_nothing_is_said_or_recorded() {
        let fx = Fx::new("same");
        let at = fx.publish("0.1.0");
        let (outcome, said) = fx.start();
        assert_eq!(
            outcome,
            Outcome::Current {
                installed: "0.1.0".into(),
                latest: Some("0.1.0".into())
            }
        );
        assert!(said.is_empty(), "{said:?}");
        assert!(!fx.audit.exists());
        assert_eq!(fx.shelf.targets().len(), 1, "{:?}", fx.shelf.targets());
        assert_eq!(fx.stamp().unwrap()["result"], "current");
        fx.assert_untouched();

        fx.shelf.releases(|list| {
            list.remove(at);
        });
        fx.publish("0.0.9");
        let (outcome, said) = fx.start();
        assert_eq!(
            outcome,
            Outcome::Current {
                installed: "0.1.0".into(),
                latest: Some("0.0.9".into())
            }
        );
        assert!(said.is_empty());

        fx.shelf.releases(Vec::clear);
        assert_eq!(
            fx.start().0,
            Outcome::Current {
                installed: "0.1.0".into(),
                latest: None
            }
        );
        assert!(!fx.audit.exists());
        // only the lists were asked for
        assert!(
            fx.shelf
                .targets()
                .iter()
                .all(|target| target.starts_with(RELEASES_PATH)),
            "{:?}",
            fx.shelf.targets()
        );
    }

    #[test]
    fn the_highest_version_counts_not_the_first_in_the_list() {
        let fx = Fx::new("highest");
        fx.publish("1.4.3");
        fx.publish("2.0.0");
        assert_eq!(fx.start().0, updated("0.1.0", "2.0.0"));
        let fx = Fx::new("highest-first");
        fx.publish("2.0.0");
        fx.publish("1.4.3");
        assert_eq!(fx.start().0, updated("0.1.0", "2.0.0"));
    }

    #[test]
    fn a_higher_pre_release_draft_or_odd_tag_is_passed_over() {
        type Change = fn(&mut Value);
        let changes: [(&str, Change); 4] = [
            ("prerelease", |release| release["prerelease"] = json!(true)),
            ("draft", |release| release["draft"] = json!(true)),
            ("rc", |release| release["tag_name"] = json!("v0.9.0-rc.1")),
            ("zero", |release| release["tag_name"] = json!("v0.09.0")),
        ];
        for (name, change) in changes {
            let fx = Fx::new(&format!("passed-{name}"));
            fx.publish("0.2.0");
            let at = fx.publish("0.9.0");
            fx.shelf.releases(|list| change(&mut list[at]));
            assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"), "{name}");
            assert_eq!(fx.shelf.count(&fx.package_path("0.9.0")), 0, "{name}");
        }
        // a pre-release alone is no release
        let fx = Fx::new("passed-alone");
        let at = fx.publish("0.2.0");
        fx.shelf
            .releases(|list| list[at]["tag_name"] = json!("v0.2.0-rc.1"));
        assert_eq!(
            fx.start().0,
            Outcome::Current {
                installed: "0.1.0".into(),
                latest: None
            }
        );
    }

    #[test]
    fn a_source_that_does_not_answer_well_is_offline_and_nothing_is_said() {
        let cases: [(&str, Option<Route>); 4] = [
            ("404", Some(answer_with(404, b"{}".to_vec()))),
            ("500", Some(answer_with(500, b"{}".to_vec()))),
            (
                "object",
                Some(answer_with(200, br#"{"releases":[]}"#.to_vec())),
            ),
            ("never", Some(Route::Never)),
        ];
        for (name, route) in cases {
            let fx = Fx::new(&format!("offline-{name}"));
            fx.publish("0.2.0");
            if let Some(route) = route {
                fx.shelf.route(RELEASES_PATH, route);
            }
            let started = Instant::now();
            let (outcome, said) = fx.start();
            let took = started.elapsed();
            assert!(
                matches!(outcome, Outcome::Offline { .. }),
                "{name}: {outcome:?}"
            );
            if name == "404" {
                assert!(
                    reason(&outcome).contains("is not a repository there"),
                    "{outcome:?}"
                );
            }
            if name == "never" {
                assert!(took < Duration::from_millis(2000), "{took:?}");
            }
            assert!(said.is_empty(), "{name}: {said:?}");
            assert_eq!(fx.stamp().unwrap()["result"], "offline", "{name}");
            assert!(!fx.audit.exists(), "{name}");
            fx.assert_untouched();
        }
        // nothing listens on the port
        let mut fx = Fx::new("offline-closed");
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        fx.manifest = manifest_for(
            &format!("http://127.0.0.1:{port}/abaigrams/demo"),
            &key_text(&fx.a),
            &fx.audit,
        );
        let (outcome, said) = fx.start();
        assert!(matches!(outcome, Outcome::Offline { .. }), "{outcome:?}");
        assert!(said.is_empty());
        assert_eq!(fx.stamp().unwrap()["result"], "offline");
    }

    #[test]
    fn the_list_is_asked_for_without_drafts_and_pre_releases() {
        let fx = Fx::new("query");
        fx.start();
        assert_eq!(
            fx.shelf.targets(),
            [format!(
                "{RELEASES_PATH}?draft=false&pre-release=false&limit=50"
            )]
        );
    }

    #[test]
    fn a_signature_by_another_key_is_refused_before_the_package_is_downloaded() {
        let fx = Fx::new("stranger");
        fx.publish("0.2.0");
        let sums = sums_line(&package("0.2.0"), &package_name("demo", "0.2.0", TARGET));
        fx.shelf.put(
            &download_path("v0.2.0", SIGNATURE_NAME),
            format!("{}\n", sign(&fx.b, sums.as_bytes())).into_bytes(),
        );
        let (outcome, said) = fx.start();
        assert_refused(&outcome, "signature does not verify");
        assert_eq!(fx.shelf.count(&fx.package_path("0.2.0")), 0);
        let audit = fx.audit_lines();
        assert_eq!(audit.len(), 1, "{audit:?}");
        assert_eq!(audit[0]["outcome"], "error");
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("was not installed"), "{said:?}");
        assert_eq!(fx.stamp().unwrap()["result"], "refused");
        fx.assert_untouched();
    }

    #[test]
    fn one_good_line_of_several_signatures_verifies_and_garbage_does_not() {
        let fx = Fx::new("two-lines");
        fx.publish("0.2.0");
        let sums = sums_line(&package("0.2.0"), &package_name("demo", "0.2.0", TARGET));
        fx.shelf.put(
            &download_path("v0.2.0", SIGNATURE_NAME),
            format!(
                "{}\n{}\n",
                sign(&fx.b, sums.as_bytes()),
                sign(&fx.a, sums.as_bytes())
            )
            .into_bytes(),
        );
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));

        let fx = Fx::new("garbage");
        fx.publish("0.2.0");
        fx.shelf.put(
            &download_path("v0.2.0", SIGNATURE_NAME),
            b"not a signature at all\n%%%\n".to_vec(),
        );
        let (outcome, _) = fx.start();
        assert_refused(&outcome, "signature does not verify");
        assert_eq!(fx.shelf.count(&fx.package_path("0.2.0")), 0);
        fx.assert_untouched();
    }

    #[test]
    fn a_release_with_no_signature_or_sums_or_two_sums_is_not_signed() {
        let drop_asset = |name: &'static str| {
            move |release: &mut Value| {
                release["assets"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|asset| asset["name"] != name);
            }
        };
        let fx = Fx::new("unsigned-sig");
        let at = fx.publish("0.2.0");
        fx.shelf
            .releases(|list| drop_asset(SIGNATURE_NAME)(&mut list[at]));
        let (outcome, said) = fx.start();
        assert_refused(&outcome, "it is not signed");
        assert_eq!(said.len(), 1);
        assert_eq!(fx.shelf.count(&fx.package_path("0.2.0")), 0);

        let fx = Fx::new("unsigned-sums");
        let at = fx.publish("0.2.0");
        fx.shelf
            .releases(|list| drop_asset(SUMS_NAME)(&mut list[at]));
        assert_refused(&fx.start().0, "it is not signed");

        let fx = Fx::new("unsigned-two");
        let at = fx.publish("0.2.0");
        fx.shelf.releases(|list| {
            let assets = list[at]["assets"].as_array_mut().unwrap();
            let sums = assets
                .iter()
                .find(|asset| asset["name"] == SUMS_NAME)
                .unwrap()
                .clone();
            assets.push(sums);
        });
        assert_refused(&fx.start().0, "it is not signed");
        assert_eq!(fx.shelf.count(&fx.package_path("0.2.0")), 0);
        fx.assert_untouched();
    }

    #[test]
    fn a_release_with_no_package_for_this_target_is_refused() {
        let fx = Fx::new("other-target");
        let bytes = package("0.2.0");
        let other = "demo-0.2.0-other-target.tar.gz".to_string();
        let sums = sums_line(&bytes, &other);
        let signature = format!("{}\n", sign(&fx.a, sums.as_bytes()));
        fx.publish_files(
            "v0.2.0",
            vec![
                (other, bytes),
                (SUMS_NAME.to_string(), sums.into_bytes()),
                (SIGNATURE_NAME.to_string(), signature.into_bytes()),
            ],
        );
        let (outcome, _) = fx.start();
        let wanted = format!("it has no {}", package_name("demo", "0.2.0", TARGET));
        assert_refused(&outcome, &wanted);
        assert_eq!(reason(&outcome), wanted);
        fx.assert_untouched();
    }

    #[test]
    fn an_old_signed_release_served_under_a_higher_tag_is_refused() {
        let fx = Fx::new("replay");
        let old = package("0.0.5");
        let sums = sums_line(&old, &package_name("demo", "0.0.5", TARGET));
        let signature = format!("{}\n", sign(&fx.a, sums.as_bytes()));
        fx.publish_files(
            "v9.9.9",
            vec![
                (package_name("demo", "9.9.9", TARGET), old),
                (SUMS_NAME.to_string(), sums.into_bytes()),
                (SIGNATURE_NAME.to_string(), signature.into_bytes()),
            ],
        );
        let (outcome, said) = fx.start();
        assert_refused(&outcome, "does not name");
        assert!(reason(&outcome).contains("once"), "{outcome:?}");
        assert_eq!(fx.shelf.count(&fx.package_path("9.9.9")), 0);
        assert_eq!(said.len(), 1);
        fx.assert_untouched();
    }

    #[test]
    fn sums_that_name_the_package_twice_or_with_a_star_are_refused() {
        let file = package_name("demo", "0.2.0", TARGET);
        let bytes = package("0.2.0");
        let hash = sha256_hex(&bytes);
        for (name, sums) in [
            ("twice", format!("{hash}  {file}\n{hash}  {file}\n")),
            ("star", format!("{hash} *{file}\n")),
        ] {
            let fx = Fx::new(&format!("sums-{name}"));
            let signature = format!("{}\n", sign(&fx.a, sums.as_bytes()));
            fx.publish_files(
                "v0.2.0",
                vec![
                    (file.clone(), bytes.clone()),
                    (SUMS_NAME.to_string(), sums.into_bytes()),
                    (SIGNATURE_NAME.to_string(), signature.into_bytes()),
                ],
            );
            let (outcome, _) = fx.start();
            assert_refused(&outcome, "does not name");
            assert_eq!(fx.shelf.count(&fx.package_path("0.2.0")), 0, "{name}");
            fx.assert_untouched();
        }
    }

    #[test]
    fn a_package_whose_hash_does_not_match_is_refused() {
        let fx = Fx::new("tampered");
        fx.publish("0.2.0");
        let mut bytes = package("0.2.0");
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fx.shelf.put(&fx.package_path("0.2.0"), bytes);
        let (outcome, said) = fx.start();
        assert_refused(
            &outcome,
            &format!(
                "the hash of {} does not match",
                package_name("demo", "0.2.0", TARGET)
            ),
        );
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(fx.audit_lines()[0]["outcome"], "error");
        fx.assert_untouched();
        assert_eq!(fx.update_names(), ["demo.json"]);
    }

    #[test]
    fn a_package_that_is_not_this_release_is_refused_and_the_copy_stays() {
        let mut outside = entries("demo", "0.2.0", TARGET);
        outside.push(file_entry("other/x", 0o644, b"x"));
        let no_release: Vec<Packed> = entries("demo", "0.2.0", TARGET)
            .into_iter()
            .filter(|entry| entry.path != "demo/0.2.0/abai-release.json")
            .collect();
        let no_bin: Vec<Packed> = entries("demo", "0.2.0", TARGET)
            .into_iter()
            .filter(|entry| entry.path != "demo/0.2.0/bin/demo")
            .collect();
        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            (
                "name",
                archive::tar_gz(&entries("other", "0.2.0", TARGET)).unwrap(),
                "the package is",
            ),
            (
                "version",
                archive::tar_gz(&entries_in("0.2.0", "demo", "0.3.0", TARGET)).unwrap(),
                "the package is demo 0.3.0 for",
            ),
            (
                "directory",
                archive::tar_gz(&entries("demo", "0.3.0", TARGET)).unwrap(),
                "the package has no demo/0.2.0/abai-release.json",
            ),
            (
                "target",
                archive::tar_gz(&entries("demo", "0.2.0", "other-target")).unwrap(),
                "the package is",
            ),
            (
                "no-release",
                archive::tar_gz(&no_release).unwrap(),
                "the package has no demo/0.2.0/abai-release.json",
            ),
            (
                "no-bin",
                archive::tar_gz(&no_bin).unwrap(),
                "the package has no bin/demo",
            ),
            (
                "outside",
                archive::tar_gz(&outside).unwrap(),
                "is not under demo/",
            ),
            ("not-gzip", b"this is not gzip".to_vec(), ""),
        ];
        for (name, bytes, needle) in cases {
            let fx = Fx::new(&format!("bad-{name}"));
            fx.publish_package("0.2.0", bytes);
            let (outcome, said) = fx.start();
            // what the package says it is is read before the copy is touched and before anything is announced
            assert_refused(&outcome, needle);
            let audit = fx.audit_lines();
            assert_eq!(audit.len(), 1, "{name}: {audit:?}");
            assert_eq!(audit[0]["outcome"], "error", "{name}");
            assert_eq!(said.len(), 1, "{name}: {said:?}");
            assert!(said[0].contains("was not installed"), "{name}: {said:?}");
            assert_eq!(fx.stamp().unwrap()["result"], "refused", "{name}");
            fx.assert_untouched();
            assert_eq!(fx.update_names(), ["demo.json"], "{name}");
        }
    }

    #[test]
    fn every_request_stays_on_the_source_origin() {
        // an asset on another origin
        let fx = Fx::new("origin-asset");
        let at = fx.publish("0.2.0");
        let file = package_name("demo", "0.2.0", TARGET);
        fx.shelf.releases(|list| {
            for asset in list[at]["assets"].as_array_mut().unwrap() {
                if asset["name"] == file.as_str() {
                    asset["browser_download_url"] =
                        json!(format!("https://elsewhere.example/{file}"));
                }
            }
        });
        let (outcome, _) = fx.start();
        assert_refused(&outcome, "is not on");
        fx.assert_untouched();

        // the package redirected to another origin (the same server, named otherwise)
        let fx = Fx::new("origin-redirect");
        fx.publish("0.2.0");
        let elsewhere = format!(
            "http://localhost:{}{}",
            fx.shelf.addr.port(),
            fx.package_path("0.2.0")
        );
        fx.shelf.route(
            &fx.package_path("0.2.0"),
            Route::Answer {
                status: 302,
                headers: vec![("location".into(), elsewhere)],
                body: Vec::new(),
            },
        );
        let (outcome, _) = fx.start();
        assert_failed(&outcome, "could not be downloaded");
        fx.assert_untouched();

        // redirected to another path on the shelf
        let fx = Fx::new("origin-moved");
        fx.publish("0.2.0");
        fx.shelf
            .put("/abaigrams/demo/moved/package", package("0.2.0"));
        fx.shelf.route(
            &fx.package_path("0.2.0"),
            Route::Answer {
                status: 302,
                headers: vec![(
                    "location".into(),
                    format!("{}/abaigrams/demo/moved/package", fx.shelf.origin),
                )],
                body: Vec::new(),
            },
        );
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        assert_eq!(fx.shelf.count("/abaigrams/demo/moved/package"), 1);

        // the package is not there
        let fx = Fx::new("origin-404");
        fx.publish("0.2.0");
        fx.shelf
            .route(&fx.package_path("0.2.0"), answer_with(404, b"no".to_vec()));
        let (outcome, _) = fx.start();
        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
        fx.assert_untouched();
    }

    #[test]
    fn sums_larger_than_the_limit_fail() {
        let fx = Fx::new("large-sums");
        fx.publish("0.2.0");
        fx.shelf
            .put(&download_path("v0.2.0", SUMS_NAME), vec![b'a'; 70_000]);
        let (outcome, _) = fx.start();
        assert_failed(&outcome, "could not be downloaded");
        assert_eq!(fx.shelf.count(&fx.package_path("0.2.0")), 0);
        fx.assert_untouched();
    }

    #[test]
    fn autoupdate_off_in_the_configuration_skips_without_a_request() {
        for (name, text) in [
            ("false", r#"{"autoupdate": false}"#),
            ("string", r#"{"autoupdate": "on"}"#),
        ] {
            let fx = Fx::new(&format!("config-{name}"));
            fx.publish("0.2.0");
            fx.write_config(text);
            let (outcome, said) = fx.start();
            assert_eq!(
                outcome,
                Outcome::Skipped {
                    reason: "autoupdate is off".into()
                },
                "{name}"
            );
            assert!(said.is_empty());
            assert!(fx.shelf.targets().is_empty(), "{name}");
            assert!(fx.stamp().is_none(), "{name}");
            fx.assert_untouched();
        }
        let fx = Fx::new("config-broken");
        fx.publish("0.2.0");
        fx.write_config("{ not json");
        let (outcome, _) = fx.start();
        assert!(matches!(outcome, Outcome::Skipped { .. }), "{outcome:?}");
        assert!(fx.shelf.targets().is_empty());
        assert!(fx.stamp().is_none());
    }

    #[test]
    fn abai_autoupdate_off_skips_without_a_request() {
        let mut fx = Fx::new("env-off");
        fx.publish("0.2.0");
        fx.env.insert(ENV_AUTOUPDATE.into(), "off".into());
        let (outcome, _) = fx.start();
        assert!(matches!(outcome, Outcome::Skipped { .. }), "{outcome:?}");
        assert!(fx.shelf.targets().is_empty());
        fx.assert_untouched();
    }

    #[test]
    fn a_copy_that_is_not_an_installed_release_is_never_replaced() {
        let mut fx = Fx::new("checkout");
        fx.publish("0.2.0");
        fx.exe = fx.dir.join("checkout/target/debug/demo");
        assert_eq!(
            fx.start().0,
            Outcome::Skipped {
                reason: "this copy is not an installed release".into()
            }
        );

        let other = fx.dir.join("apps/other");
        std::fs::create_dir_all(other.join("0.1.0/bin")).unwrap();
        std::fs::write(other.join("0.1.0/bin/demo"), b"x").unwrap();
        std::fs::write(
            other.join("0.1.0").join(RELEASE_FILE),
            release_json("other", "0.1.0", TARGET),
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("0.1.0", other.join(CURRENT_LINK)).unwrap();
        fx.exe = other.join("0.1.0/bin/demo");
        assert_skipped(&fx.start().0, "is a release of");

        fx.exe = fx.release.join("bin/demo");
        std::fs::write(
            fx.release.join(RELEASE_FILE),
            release_json("demo", "0.1.0", "other-target"),
        )
        .unwrap();
        assert_skipped(&fx.start().0, "this copy is for");
        assert!(fx.shelf.targets().is_empty());
        assert!(fx.temporaries().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_this_user_cannot_write_is_skipped_but_checked() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let fx = Fx::new("readonly");
        fx.publish("0.2.0");
        set_mode(&fx.base, 0o555);
        let (start, _) = fx.start();
        let requests = fx.shelf.targets().len();
        let (check, _) = fx.run(UpdateMode::Check);
        set_mode(&fx.base, 0o755);
        fx.assert_untouched();
        assert_eq!(
            start,
            Outcome::Skipped {
                reason: "this copy cannot be written by this user".into()
            }
        );
        assert_eq!(requests, 0);
        assert_eq!(
            check,
            Outcome::Available {
                installed: "0.1.0".into(),
                latest: "0.2.0".into()
            }
        );
    }

    #[test]
    fn a_fresh_lock_skips_and_a_stale_one_is_taken_over() {
        let fx = Fx::new("lock-fresh");
        fx.publish("0.2.0");
        fx.write_lock();
        let (outcome, _) = fx.start();
        assert_skipped(&outcome, "another start of demo is updating");
        assert!(fx.shelf.targets().is_empty());
        assert_eq!(
            std::fs::read_to_string(fx.lock_path()).unwrap(),
            "4242.other"
        );
        fx.assert_untouched();

        let fx = Fx::new("lock-stale");
        fx.publish("0.2.0");
        fx.write_lock();
        let old = std::time::SystemTime::now() - Duration::from_secs(20 * 60);
        std::fs::File::options()
            .write(true)
            .open(fx.lock_path())
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        let left: Vec<String> = fx
            .update_names()
            .into_iter()
            .filter(|name| name.starts_with("demo.lock"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn scratch_left_by_a_killed_start_is_removed_and_none_is_left_after_a_run() {
        let fx = Fx::new("scratch");
        fx.publish("0.2.0");
        let dir = fx.home.join(UPDATE_DIR);
        std::fs::create_dir_all(dir.join("demo.scratch-0123456789abcdef")).unwrap();
        std::fs::create_dir_all(dir.join("other.scratch-0123456789abcdef")).unwrap();
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        assert_eq!(
            fx.update_names(),
            ["demo.json", "other.scratch-0123456789abcdef"]
        );

        let fx = Fx::new("scratch-refused");
        fx.publish("0.2.0");
        fx.shelf.put(&fx.package_path("0.2.0"), package("0.3.0"));
        assert!(matches!(fx.start().0, Outcome::Refused { .. }));
        assert_eq!(fx.update_names(), ["demo.json"]);

        // a package that was unpacked beside the copy and then found to be another release
        let fx = Fx::new("scratch-unfit");
        fx.publish_package(
            "0.2.0",
            archive::tar_gz(&entries("demo", "0.3.0", TARGET)).unwrap(),
        );
        assert!(matches!(fx.start().0, Outcome::Refused { .. }));
        assert_eq!(fx.update_names(), ["demo.json"]);
        fx.assert_untouched();
    }

    #[test]
    fn a_manifest_with_no_update_is_skipped() {
        let mut fx = Fx::new("no-update");
        fx.manifest = Declarations::new("demo", [Mode::Turns]).manifest().unwrap();
        assert_eq!(
            fx.start().0,
            Outcome::Skipped {
                reason: "demo declares no update source".into()
            }
        );
        assert!(fx.shelf.targets().is_empty());
    }

    #[test]
    fn the_gates_due_is_kept_in_the_stamp() {
        let fx = Fx::new("due-kept");
        std::fs::create_dir_all(fx.home.join(UPDATE_DIR)).unwrap();
        std::fs::write(
            fx.home.join("update/demo.json"),
            r#"{"due":"2026-11-29T00:00:00.000Z"}"#,
        )
        .unwrap();
        fx.start();
        let stamp = fx.stamp().unwrap();
        assert_eq!(stamp["due"], "2026-11-29T00:00:00.000Z");
        assert_eq!(stamp["checked"], CHECKED);
        assert_eq!(stamp["result"], "current");
    }

    #[test]
    fn a_higher_release_put_beside_is_not_removed() {
        let fx = Fx::new("higher-beside");
        fx.make_release("2.0.0");
        fx.make_release("0.0.4");
        fx.publish("0.2.0");
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        assert_eq!(fx.current(), "0.2.0");
        fx.assert_release("2.0.0");
        fx.assert_release("0.1.0");
        assert!(!fx.base.join("0.0.4").exists());
        assert_eq!(Fx::names(&fx.base), ["0.1.0", "0.2.0", "2.0.0", "current"]);
    }

    #[test]
    fn a_package_whose_program_cannot_be_run_is_refused() {
        let fx = Fx::new("not-runnable");
        let entries: Vec<Packed> = entries("demo", "0.2.0", TARGET)
            .into_iter()
            .map(|mut entry| {
                if entry.path == "demo/0.2.0/bin/demo" {
                    entry.mode = 0o644;
                }
                entry
            })
            .collect();
        fx.publish_package("0.2.0", archive::tar_gz(&entries).unwrap());
        let (outcome, said) = fx.start();
        assert_refused(&outcome, "that can be run");
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("was not installed"), "{said:?}");
        fx.assert_untouched();
    }

    #[cfg(unix)]
    #[test]
    fn a_package_without_the_harness_the_installed_release_has_is_refused() {
        let with_harness = |mode: Option<u32>| -> Vec<u8> {
            let mut entries = entries("demo", "0.2.0", TARGET);
            if let Some(mode) = mode {
                entries.push(file_entry(
                    "demo/0.2.0/bin/abai-harness",
                    mode,
                    b"harness 0.2.0",
                ));
            }
            archive::tar_gz(&entries).unwrap()
        };
        let installed_harness = |fx: &Fx| {
            let harness = fx.release.join("bin/abai-harness");
            std::fs::write(&harness, b"harness 0.1.0").unwrap();
            set_mode(&harness, 0o755);
        };

        // the installed release has a harness, the package none
        let fx = Fx::new("harness-missing");
        installed_harness(&fx);
        fx.publish_package("0.2.0", with_harness(None));
        let (outcome, said) = fx.start();
        assert_refused(&outcome, "bin/abai-harness");
        assert_eq!(said.len(), 1, "{said:?}");
        fx.assert_untouched();

        // the package's harness can be run
        let fx = Fx::new("harness-runnable");
        installed_harness(&fx);
        fx.publish_package("0.2.0", with_harness(Some(0o755)));
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        assert_eq!(
            std::fs::read(fx.base.join("0.2.0/bin/abai-harness")).unwrap(),
            b"harness 0.2.0"
        );

        // the package's harness cannot be run
        let fx = Fx::new("harness-not-runnable");
        installed_harness(&fx);
        fx.publish_package("0.2.0", with_harness(Some(0o644)));
        let (outcome, _) = fx.start();
        assert_refused(&outcome, "bin/abai-harness");
        fx.assert_untouched();

        // an installed release without a harness takes a package without one:
        // a_newer_signed_release_is_installed_beside_the_copy_and_made_current covers it
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_where_the_new_release_goes_is_replaced() {
        let fx = Fx::new("dangling");
        std::os::unix::fs::symlink(fx.dir.join("nowhere"), fx.base.join("0.2.0")).unwrap();
        fx.publish("0.2.0");
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        let found = std::fs::symlink_metadata(fx.base.join("0.2.0")).unwrap();
        assert!(found.is_dir() && !found.is_symlink(), "{found:?}");
        assert_eq!(fx.current(), "0.2.0");
        fx.assert_release("0.2.0");
        assert!(!fx.dir.join("nowhere").exists());
    }

    #[cfg(unix)]
    #[test]
    fn another_start_holding_the_copys_directory_is_not_joined() {
        use std::os::fd::AsRawFd;
        let fx = Fx::new("base-held");
        fx.publish("0.2.0");
        let held = std::fs::File::open(&fx.base).unwrap();
        // SAFETY: the descriptor is open for the whole call.
        let taken = unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(taken, 0);

        let (outcome, said) = fx.start();
        assert_skipped(&outcome, "another start of demo is updating");
        assert!(said.is_empty(), "{said:?}");
        assert!(fx.shelf.targets().is_empty(), "{:?}", fx.shelf.targets());
        // the home lock taken before the directory's is let go
        assert!(!fx.lock_path().exists());
        assert!(
            !fx.update_names()
                .iter()
                .any(|name| name.starts_with("demo.lock")),
            "{:?}",
            fx.update_names()
        );
        fx.assert_untouched();

        // `Check` installs nothing and does not wait on the directory
        assert_eq!(
            fx.run(UpdateMode::Check).0,
            Outcome::Available {
                installed: "0.1.0".into(),
                latest: "0.2.0".into()
            }
        );

        drop(held);
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
    }

    #[test]
    fn a_release_renamed_away_by_a_killed_update_is_swept() {
        let fx = Fx::new("old-swept");
        let removed = fx.base.join(".old-0123456789abcdef");
        std::fs::create_dir_all(removed.join("bin")).unwrap();
        std::fs::write(removed.join("bin/demo"), b"old").unwrap();
        std::fs::write(removed.join(RELEASE_FILE), b"{}").unwrap();
        std::fs::create_dir_all(fx.base.join(".old-zzzz")).unwrap();
        std::fs::write(fx.base.join(".old-zzzz/x"), b"z").unwrap();
        std::fs::create_dir_all(fx.base.join(".older")).unwrap();
        fx.publish("0.2.0");
        assert_eq!(fx.start().0, updated("0.1.0", "0.2.0"));
        assert!(std::fs::symlink_metadata(&removed).is_err());
        assert_eq!(std::fs::read(fx.base.join(".old-zzzz/x")).unwrap(), b"z");
        assert!(fx.base.join(".older").is_dir());
        assert_eq!(
            Fx::names(&fx.base),
            [".old-zzzz", ".older", "0.1.0", "0.2.0", "current"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_release_in_use_changing_meanwhile_fails_the_install() {
        let fx = Fx::new("in-use-changed");
        let copy = installed_copy(&fx.exe, "demo").unwrap();
        let file = fx.dir.join(package_name("demo", "0.2.0", TARGET));
        std::fs::write(&file, package("0.2.0")).unwrap();
        let staging = stage(&copy, &file, &fx.exe, "0.2.0").unwrap();
        // another start changed the release in use after this one staged
        fx.make_release("0.1.5");
        fx.point_current("0.1.5");
        let error = install(&copy, &staging, "0.2.0").unwrap_err();
        assert!(
            error.contains("changed while this update was made"),
            "{error}"
        );
        assert!(std::fs::symlink_metadata(fx.base.join("0.2.0")).is_err());
        assert_eq!(fx.current(), "0.1.5");
        drop(staging);
        assert!(fx.temporaries().is_empty(), "{:?}", fx.temporaries());
        fx.assert_release("0.1.0");
    }

    // --------------------------------------------------------------- mode Now

    #[test]
    fn asked_now_the_switches_do_not_apply_and_the_next_check_is_a_day_away() {
        let mut fx = Fx::new("now");
        fx.publish("0.2.0");
        fx.write_config(r#"{"autoupdate": false}"#);
        fx.env.insert(ENV_AUTOUPDATE.into(), "off".into());
        assert_eq!(fx.run(UpdateMode::Now).0, updated("0.1.0", "0.2.0"));
        let stamp = fx.stamp().unwrap();
        assert_eq!(stamp["due"], CHECKED);
        assert_eq!(stamp["checked"], stamp["due"]);
    }

    #[test]
    fn asked_now_a_fresh_lock_still_skips() {
        let fx = Fx::new("now-lock");
        fx.publish("0.2.0");
        fx.write_lock();
        assert_skipped(
            &fx.run(UpdateMode::Now).0,
            "another start of demo is updating",
        );
        assert!(fx.shelf.targets().is_empty());
    }

    // ------------------------------------------------------------- mode Check

    #[test]
    fn check_reports_a_newer_release_and_changes_nothing() {
        let fx = Fx::new("check");
        fx.publish("0.2.0");
        let (outcome, said) = fx.run(UpdateMode::Check);
        assert_eq!(
            outcome,
            Outcome::Available {
                installed: "0.1.0".into(),
                latest: "0.2.0".into()
            }
        );
        let targets = fx.shelf.targets();
        assert_eq!(targets.len(), 1, "{targets:?}");
        assert!(targets[0].starts_with(RELEASES_PATH));
        assert!(fx.stamp().is_none());
        assert!(!fx.audit.exists());
        assert!(said.is_empty());
        fx.assert_untouched();
    }

    #[test]
    fn check_does_not_wait_on_the_lock() {
        let fx = Fx::new("check-lock");
        fx.publish("0.2.0");
        fx.write_lock();
        assert!(matches!(
            fx.run(UpdateMode::Check).0,
            Outcome::Available { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(fx.lock_path()).unwrap(),
            "4242.other"
        );
    }

    // -------------------------------------------------------- pure functions

    #[test]
    fn versions_have_one_spelling_and_only_a_higher_release_replaces() {
        for good in ["1.2.3", "v1.2.3", "1.2.3-rc.1", "0.0.0", "10.20.30"] {
            assert!(parse_version(good).is_some(), "{good}");
        }
        assert_eq!(parse_version("v1.2.3").unwrap().text, "1.2.3");
        assert_eq!(parse_version("v1.2.3").unwrap().core, [1, 2, 3]);
        assert_eq!(
            parse_version("1.2.3-rc.1").unwrap().pre.as_deref(),
            Some("rc.1")
        );
        for bad in [
            "1.02.3",
            "1.2.3+build",
            " 1.2.3",
            "1.2.3 ",
            "1.2",
            "x",
            "",
            "1.2.3.4",
            "1.2.3-",
        ] {
            assert!(parse_version(bad).is_none(), "{bad:?}");
        }
        let v = |text: &str| parse_version(text).unwrap();
        assert!(replaces(&v("1.2.4"), &v("1.2.3")));
        assert!(replaces(&v("2.0.0"), &v("1.9.9")));
        assert!(!replaces(&v("1.2.3"), &v("1.2.3")));
        assert!(!replaces(&v("1.2.2"), &v("1.2.3")));
        assert!(replaces(&v("1.2.3"), &v("1.2.3-rc.1")));
        assert!(!replaces(&v("1.2.4-rc.1"), &v("1.2.3")));
    }

    #[test]
    fn a_package_is_named_for_the_program_the_version_and_the_target() {
        assert_eq!(
            package_name("demo", "0.2.0", "aarch64-apple-darwin"),
            "demo-0.2.0-aarch64-apple-darwin.tar.gz"
        );
    }

    #[test]
    fn sum_of_finds_the_one_line_that_names_a_file() {
        let hash = "a".repeat(64);
        let other = "b".repeat(64);
        let sums = format!("{other}  other.tar.gz\n{hash}  demo.tar.gz\n");
        assert_eq!(sum_of(&sums, "demo.tar.gz"), Some(hash.clone()));
        assert_eq!(sum_of(&sums, "missing.tar.gz"), None);
        assert_eq!(
            sum_of(
                &format!("{hash}  demo.tar.gz\n{other}  demo.tar.gz\n"),
                "demo.tar.gz"
            ),
            None
        );
        assert_eq!(
            sum_of(&format!("{hash}  dir/demo.tar.gz\n"), "dir/demo.tar.gz"),
            None
        );
        assert_eq!(
            sum_of(&format!("{hash} *demo.tar.gz\n"), "demo.tar.gz"),
            None
        );
        assert_eq!(
            sum_of(&format!("{}  demo.tar.gz\n", "A".repeat(64)), "demo.tar.gz"),
            None
        );
        assert_eq!(
            sum_of(
                &format!("{other}  x\r\n{hash}  demo.tar.gz\r\n"),
                "demo.tar.gz"
            ),
            Some(hash)
        );
    }

    #[test]
    fn a_signature_verifies_against_one_of_the_keys() {
        let (a, b) = (pair(), pair());
        let (key_a, key_b) = (key_text(&a), key_text(&b));
        let message = b"the sums";
        let by_a = sign(&a, message);
        assert!(signature_verifies(
            std::slice::from_ref(&key_a),
            message,
            &by_a
        ));
        assert!(signature_verifies(
            &[key_b.clone(), key_a.clone()],
            message,
            &by_a
        ));
        assert!(!signature_verifies(
            std::slice::from_ref(&key_b),
            message,
            &by_a
        ));
        assert!(!signature_verifies(
            std::slice::from_ref(&key_a),
            b"other sums",
            &by_a
        ));
        assert!(!signature_verifies(
            std::slice::from_ref(&key_a),
            message,
            ""
        ));
        let unknown = format!("rsa:{}", STANDARD.encode(a.public_key().as_ref()));
        let short = format!("ed25519:{}", STANDARD.encode([7u8; 31]));
        assert!(signature_verifies(
            &[unknown.clone(), short.clone(), key_a],
            message,
            &by_a
        ));
        assert!(!signature_verifies(&[unknown, short], message, &by_a));
    }

    #[test]
    fn a_source_is_a_repository_on_an_https_or_loopback_origin() {
        let source = parse_source("https://git.example.com/abaigrams/demo").unwrap();
        assert_eq!(source.origin, "https://git.example.com");
        assert_eq!(
            source.releases,
            "https://git.example.com/api/v1/repos/abaigrams/demo/releases?draft=false&pre-release=false&limit=50"
        );
        assert_eq!(
            parse_source("https://git.example.com/forge/abaigrams/demo")
                .unwrap()
                .releases,
            "https://git.example.com/forge/api/v1/repos/abaigrams/demo/releases?draft=false&pre-release=false&limit=50"
        );
        assert!(parse_source("http://git.example.com/a/b").is_err());
        let loopback = parse_source("http://127.0.0.1:1/a/b").unwrap();
        assert_eq!(loopback.origin, "http://127.0.0.1:1");
        assert!(
            loopback
                .releases
                .starts_with("http://127.0.0.1:1/api/v1/repos/a/b/releases?")
        );
        assert!(parse_source("https://git.example.com/demo").is_err());
    }

    #[test]
    fn status_says_what_doctor_reports_without_a_request() {
        let fx = Fx::new("status");
        let env = |name: &str| fx.env.get(name).cloned();
        let plain = Declarations::new("demo", [Mode::Turns]).manifest().unwrap();
        assert_eq!(status(&plain, &env, Some(&fx.exe)), None);
        let text = status(&fx.manifest, &env, Some(&fx.exe)).unwrap();
        for part in [
            "source ",
            "autoupdate on",
            "installed 0.1.0",
            "never checked",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(fx.shelf.targets().is_empty());
        fx.start();
        let text = status(&fx.manifest, &env, Some(&fx.exe)).unwrap();
        assert!(text.contains("last checked"), "{text}");
        fx.write_config(r#"{"autoupdate": false}"#);
        let text = status(&fx.manifest, &env, Some(&fx.exe)).unwrap();
        assert!(text.contains("autoupdate off"), "{text}");
        let checkout = fx.dir.join("checkout/target/debug/demo");
        let text = status(&fx.manifest, &env, Some(&checkout)).unwrap();
        assert!(text.contains("not updated here"), "{text}");
    }

    #[test]
    fn each_outcome_is_one_line_and_has_its_status() {
        let s = |text: &str| text.to_string();
        let cases = [
            (Outcome::Skipped { reason: s("r") }, UpdateStatus::Skipped),
            (
                Outcome::Offline {
                    installed: s("0.1.0"),
                    reason: s("r"),
                },
                UpdateStatus::Offline,
            ),
            (
                Outcome::Current {
                    installed: s("0.1.0"),
                    latest: None,
                },
                UpdateStatus::Current,
            ),
            (
                Outcome::Current {
                    installed: s("0.1.0"),
                    latest: Some(s("0.1.0")),
                },
                UpdateStatus::Current,
            ),
            (
                Outcome::Available {
                    installed: s("0.1.0"),
                    latest: s("0.2.0"),
                },
                UpdateStatus::Available,
            ),
            (updated("0.1.0", "0.2.0"), UpdateStatus::Updated),
            (
                Outcome::Refused {
                    installed: s("0.1.0"),
                    latest: s("0.2.0"),
                    reason: s("r"),
                },
                UpdateStatus::Refused,
            ),
            (
                Outcome::Failed {
                    installed: s("0.1.0"),
                    latest: s("0.2.0"),
                    reason: s("r"),
                },
                UpdateStatus::Failed,
            ),
        ];
        for (outcome, expected) in cases {
            let line = outcome.line("demo");
            assert!(line.starts_with("demo:"), "{line}");
            assert!(!line.contains('\n'), "{line}");
            assert_eq!(outcome.status(), expected, "{outcome:?}");
            let stub = outcome.clone().into_stub("demo");
            assert_eq!(stub.status, expected);
            assert_eq!(stub.line, line);
        }
    }
}
