//! `pack`: the package of a Rust abaigram for this machine's target, as
//! the updater of contract section 4.6 installs it. A package is a gzip
//! of a tar holding one release, `<name>/<version>/`: the program in
//! `bin/`, its harness beside it when it declares sidecar,
//! `abaigram.yaml`, the content the manifest names, and
//! `abai-release.json` naming the release. An installed copy is
//! `<name>/` with that release in it and the link `current` to it.
//!
//! The manifest comes from the packed program itself, as `check` reads
//! it; the package is read back as an installed copy before the tool says
//! it is done.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use abai_harness::archive::{Entry, tar_gz, unpack};
use abai_harness::update::{CURRENT_LINK, RELEASE_FILE, TARGET, installed_copy, package_name};
use abai_stub::manifest::{Manifest, Mode};
use serde_json::{Value, json};

use crate::args::PackArgs;
use crate::check::ENTRY_TIMEOUT;
use crate::command::{
    CommandOptions, CommandRun, MAX_OUTPUT_BYTES, interrupted, last_plain_line, run_command,
    signal_name, subject_env,
};
use crate::sign::{fail, lexical};
use crate::subject::{MANIFEST_FILE, load_subject, shell_quote};
use crate::{Failure, Io};

/// The harness binary's file name.
pub const HARNESS_FILE: &str = "abai-harness";
/// Files of the repository's root a package carries when they are there.
pub const ROOT_FILES: [&str; 2] = ["README.md", "LICENSE"];
/// The content paths the stub reads when the manifest names none.
pub const DEFAULT_INSTALL: &str = "abai/install.md";
pub const DEFAULT_USE: &str = "abai/use.md";
pub const DEFAULT_TURNS: &str = "abai/turns";

const VERB: &str = "pack";

fn file(path: String, mode: u32, data: Vec<u8>) -> Entry {
    Entry {
        path,
        mode,
        data: Some(data),
    }
}

/// Why a run did not succeed, in a few words.
fn run_failure(run: &CommandRun) -> String {
    let how = match (run.code, run.signal) {
        _ if run.timed_out => "it took too long".to_string(),
        (Some(code), _) => format!("it exited {code}"),
        (None, Some(signal)) => format!("it was ended by {}", signal_name(signal)),
        (None, None) => "it did not start".to_string(),
    };
    match last_plain_line(&run.stderr) {
        "" => how,
        words => format!("{how}: {words}"),
    }
}

/// The harness binary: `--harness`, else `abai-harness` beside this
/// executable, else the first on the PATH.
fn find_harness(args: &PackArgs, io: &Io<'_>) -> Option<PathBuf> {
    if let Some(given) = &args.harness {
        return Some(lexical(&io.cwd.join(given)));
    }
    let beside = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .ok()
        .and_then(|exe| Some(exe.parent()?.join(HARNESS_FILE)))
        .filter(|path| path.is_file());
    beside.or_else(|| {
        use std::os::unix::fs::PermissionsExt;
        io.var("PATH")?
            .split(':')
            .filter(|dir| !dir.is_empty())
            .map(|dir| Path::new(dir).join(HARNESS_FILE))
            .find(|path| {
                std::fs::metadata(path)
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
    })
}

/// A content path's parts, when it is inside the repository: relative,
/// with no `..`. None otherwise.
fn inside(path: &str) -> Option<Vec<String>> {
    let path = Path::new(path);
    let mut parts = Vec::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::Normal(name) => parts.push(name.to_str()?.to_string()),
            _ => return None,
        }
    }
    (!parts.is_empty()).then_some(parts)
}

/// The version a text ends with as `(<before> <version>)`, as the stub's
/// `entry` check and the harness's `--version` line say it.
fn stub_version_after(text: &str, before: &str) -> Option<String> {
    let rest = text.trim_end().strip_suffix(')')?;
    let at = rest.rfind(before)?;
    let version = &rest[at + before.len()..];
    (!version.is_empty() && !version.contains(char::is_whitespace)).then(|| version.to_string())
}

/// What is at `parts` under `root`, refusing a link at any step: None when
/// nothing is there.
fn plain(root: &Path, parts: &[String]) -> Result<Option<std::fs::Metadata>, String> {
    let mut path = root.to_path_buf();
    let mut last = None;
    for part in parts {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "{} is a link; a package holds plain files",
                    path.display()
                ));
            }
            Ok(meta) => last = Some(meta),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    Ok(last)
}

/// The packed files, by their path inside the release.
type Files = BTreeMap<String, Entry>;

/// One plain file at `parts` under `root`, packed at the same path.
fn add_file(root: &Path, parts: &[String], at: &str, files: &mut Files) -> Result<(), String> {
    let path = parts
        .iter()
        .fold(root.to_path_buf(), |path, part| path.join(part));
    let data = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let inside = format!("{at}/{}", parts.join("/"));
    files.insert(inside.clone(), file(inside, 0o644, data));
    Ok(())
}

/// Every plain file under `dir`, recursively, as entries at `<at>/...`;
/// dot-files are left out and a link is refused.
fn content_files(dir: &Path, at: &str, files: &mut Files) -> Result<(), String> {
    let listing = std::fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let mut names: Vec<String> = Vec::new();
    for item in listing {
        let item = item.map_err(|error| format!("{}: {error}", dir.display()))?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|name| format!("{}: a name in a package is text", dir.join(name).display()))?;
        if !name.starts_with('.') {
            names.push(name);
        }
    }
    names.sort();
    for name in names {
        let path = dir.join(&name);
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let inside = format!("{at}/{name}");
        if meta.file_type().is_symlink() {
            return Err(format!(
                "{} is a link; a package holds plain files",
                path.display()
            ));
        } else if meta.is_dir() {
            content_files(&path, &inside, files)?;
        } else if meta.is_file() {
            let data =
                std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
            files.insert(inside.clone(), file(inside, 0o644, data));
        } else {
            return Err(format!(
                "{} is not a plain file; a package holds plain files",
                path.display()
            ));
        }
    }
    Ok(())
}

/// The content the stub reads (contract section 8), packed at its own
/// paths under `at`: the identity, which must be there, and the install
/// file, the use file and the turns directory when they are.
fn content(root: &Path, manifest: &Manifest, at: &str, files: &mut Files) -> Result<(), String> {
    let declared = &manifest.content;
    // (path, whether it is the turns directory, whether it must be there)
    let slots = [
        (declared.identity.as_str(), false, true),
        (
            declared.install.as_deref().unwrap_or(DEFAULT_INSTALL),
            false,
            false,
        ),
        (
            declared.use_.as_deref().unwrap_or(DEFAULT_USE),
            false,
            false,
        ),
        (
            declared.turns.as_deref().unwrap_or(DEFAULT_TURNS),
            true,
            false,
        ),
    ];
    for (path, turns, required) in slots {
        let Some(parts) = inside(path) else {
            return Err(format!("{path}: content must be inside the repository"));
        };
        let full = root.join(path);
        match plain(root, &parts)? {
            None if required => return Err(format!("{}: no such file", full.display())),
            None => {}
            Some(meta) if turns && meta.is_dir() => {
                content_files(&full, &format!("{at}/{}", parts.join("/")), files)?;
            }
            Some(meta) if !turns && meta.is_file() => add_file(root, &parts, at, files)?,
            Some(_) if turns => return Err(format!("{}: not a directory", full.display())),
            Some(_) => return Err(format!("{}: not a plain file", full.display())),
        }
    }
    Ok(())
}

/// The files with a directory entry for each directory they are in, in
/// one sorted order: a directory comes before what is in it.
fn with_directories(files: Vec<Entry>) -> Vec<Entry> {
    let mut directories = std::collections::BTreeSet::new();
    for entry in &files {
        let mut at = 0;
        while let Some(slash) = entry.path[at..].find('/') {
            directories.insert(entry.path[..at + slash].to_string());
            at += slash + 1;
        }
    }
    let mut entries: Vec<Entry> = directories
        .into_iter()
        .map(|path| Entry {
            path,
            mode: 0o755,
            data: None,
        })
        .chain(files)
        .collect();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries
}

/// Unpack the package, link `current` to its release, and read it as an
/// installed copy: it must be this release of this program for this
/// target, in `<name>/`.
fn reads_back(package: &Path, name: &str, version: &str) -> Result<(), String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let dir = std::env::temp_dir().join(format!("abaikit-pack-{}-{nanos}", std::process::id()));
    let read = (|| {
        std::fs::create_dir(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        unpack(package, &dir, name, u64::MAX)?;
        let dir = dir
            .canonicalize()
            .map_err(|error| format!("{}: {error}", dir.display()))?;
        let base = dir.join(name);
        std::os::unix::fs::symlink(version, base.join(CURRENT_LINK))
            .map_err(|error| format!("the link {CURRENT_LINK} could not be made: {error}"))?;
        let copy = installed_copy(&base.join(version).join("bin").join(name), name)?;
        if copy.name != name
            || copy.version != version
            || copy.target != TARGET
            || copy.base != base
        {
            return Err(format!(
                "it reads as {} {} for {} in {}",
                copy.name,
                copy.version,
                copy.target,
                copy.base.display()
            ));
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    read
}

/// Run `pack` and return its exit code.
pub fn run_pack(args: &PackArgs, io: &mut Io<'_>) -> Result<u8, Failure> {
    if !lexical(&io.cwd.join(&args.repo))
        .join(MANIFEST_FILE)
        .is_file()
    {
        return Err(Failure::usage(format!(
            "{}: no {MANIFEST_FILE} in it (is the repository an abaigram yet?)",
            args.repo
        )));
    }
    let subject = load_subject(&args.repo, &io.cwd)?;
    let root = subject.root.clone();
    let name = subject.name.clone();

    // the program file, which the entry most likely runs
    let program = match &args.bin {
        Some(bin) => lexical(&io.cwd.join(bin)),
        None => root.join("target").join("release").join(&name),
    };
    if !program.is_file() {
        return fail(
            io,
            VERB,
            format!(
                "{}: not a file; build it first, or name it with --bin",
                program.display()
            ),
        );
    }
    let base = program
        .file_name()
        .map(|base| base.to_string_lossy().into_owned())
        .unwrap_or_default();
    if base != name {
        return fail(
            io,
            VERB,
            format!("the program file is {base}, and the package's command must be {name}"),
        );
    }
    // the whole manifest, from the packed program itself: this tool reads no YAML
    let env = subject_env(&io.env, &[]);
    let run = |command: &str| {
        run_command(
            command,
            &CommandOptions {
                cwd: &root,
                env: &env,
                timeout: ENTRY_TIMEOUT,
                max_output_bytes: MAX_OUTPUT_BYTES,
            },
        )
    };
    let quoted = shell_quote(&program.display().to_string());
    let not_printed = |reason: String| {
        format!(
            "{} did not print a manifest: {reason}; a package is made on the machine it is for",
            program.display()
        )
    };
    let printed = run(&format!("{quoted} abai manifest --json"));
    if let Some(signal) = interrupted() {
        return Err(Failure::Interrupted(signal));
    }
    let parsed = if printed.code == Some(0) {
        serde_json::from_str::<Manifest>(&printed.stdout).map_err(|error| error.to_string())
    } else {
        Err(run_failure(&printed))
    };
    let manifest = match parsed {
        Ok(manifest) => manifest,
        Err(reason) => return fail(io, VERB, not_printed(reason)),
    };

    // abaigram.yaml as it is, once it is what the packed program prints
    let shown = run(&format!("{quoted} abai manifest"));
    if let Some(signal) = interrupted() {
        return Err(Failure::Interrupted(signal));
    }
    if shown.code != Some(0) {
        return fail(io, VERB, not_printed(run_failure(&shown)));
    }
    if shown.stdout != subject.manifest_text {
        return fail(
            io,
            VERB,
            format!(
                "abaigram.yaml is stale; run: {} manifest > abaigram.yaml",
                subject.entry
            ),
        );
    }

    if manifest.update.is_none() {
        return fail(
            io,
            VERB,
            format!(
                "{name} declares no update: a release would never be found by an installed copy"
            ),
        );
    }
    if let Some(path) = manifest
        .harness
        .as_ref()
        .and_then(|harness| harness.path.as_deref())
    {
        return fail(
            io,
            VERB,
            format!(
                "{name} declares harness.path {path}: a packaged program finds its harness beside it, so leave the declaration out"
            ),
        );
    }
    let audit = &manifest.audit.path;
    if !(audit.starts_with('/') || audit.starts_with("~/")) {
        return fail(
            io,
            VERB,
            format!(
                "{name} declares the audit path {audit} inside the program's directory, which an update replaces: leave it out for the default (~/.abai/audit/{name}.jsonl) or give a path under ~/"
            ),
        );
    }

    // the harness, for a program that declares sidecar: of the program's stub
    let harness = if manifest.modes.contains(&Mode::Sidecar) {
        let Some(harness) = find_harness(args, io) else {
            return fail(
                io,
                VERB,
                "abai-harness was not found; name it with --harness",
            );
        };
        let doctor_command = format!("{quoted} abai doctor --offline --json");
        let doctor = run(&doctor_command);
        if let Some(signal) = interrupted() {
            return Err(Failure::Interrupted(signal));
        }
        let entry_detail = serde_json::from_str::<Value>(&doctor.stdout)
            .ok()
            .and_then(|report| {
                report["checks"]
                    .as_array()?
                    .iter()
                    .find(|check| check["name"] == "entry")?["detail"]
                    .as_str()
                    .map(str::to_string)
            });
        let built_with = match &entry_detail {
            Some(detail) => stub_version_after(detail, "(abai stub ")
                .ok_or_else(|| format!("its entry check says \"{detail}\"")),
            None if doctor.code == Some(0) || !doctor.stdout.is_empty() => {
                Err("it printed no entry check".to_string())
            }
            None => Err(run_failure(&doctor)),
        };
        let built_with = match built_with {
            Ok(version) => version,
            Err(reason) => {
                return fail(
                    io,
                    VERB,
                    format!(
                        "{} abai doctor --offline --json did not say its stub version: {reason}",
                        program.display()
                    ),
                );
            }
        };
        let shown = run(&format!(
            "{} --version",
            shell_quote(&harness.display().to_string())
        ));
        if let Some(signal) = interrupted() {
            return Err(Failure::Interrupted(signal));
        }
        // a harness that printed nothing is one that did not run
        if shown.code != Some(0) && shown.stdout.is_empty() {
            return fail(
                io,
                VERB,
                format!("{} --version: {}", harness.display(), run_failure(&shown)),
            );
        }
        let line = shown.stdout.strip_suffix('\n').unwrap_or(&shown.stdout);
        let Some(for_stub) = stub_version_after(line, "(stub ") else {
            return fail(
                io,
                VERB,
                format!(
                    "{} --version did not say its stub version: it printed \"{line}\"",
                    harness.display()
                ),
            );
        };
        if for_stub != built_with {
            return fail(
                io,
                VERB,
                format!(
                    "{} is for stub {for_stub}, and {name} was built with stub {built_with}: the package's harness must match its stub",
                    harness.display()
                ),
            );
        }
        Some(harness)
    } else {
        if args.harness.is_some() {
            return Err(Failure::usage(format!(
                "pack --harness is for a program that declares sidecar mode, and {name} does not"
            )));
        }
        None
    };

    // the release's files, at <name>/<version>/
    let at = format!("{name}/{}", args.version);
    let mut files = Files::new();
    if let Err(reason) = content(&root, &manifest, &at, &mut files) {
        return fail(io, VERB, reason);
    }
    for extra in ROOT_FILES {
        let parts = [extra.to_string()];
        let added = match plain(&root, &parts) {
            Ok(Some(meta)) if meta.is_file() => add_file(&root, &parts, &at, &mut files),
            Ok(_) => Ok(()),
            Err(reason) => Err(reason),
        };
        if let Err(reason) = added {
            return fail(io, VERB, reason);
        }
    }
    let read =
        |path: &Path| std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()));
    let mut bins = vec![(program.clone(), name.clone())];
    if let Some(harness) = &harness {
        bins.push((harness.clone(), HARNESS_FILE.to_string()));
    }
    for (path, as_name) in bins {
        match read(&path) {
            Ok(data) => {
                let inside = format!("{at}/bin/{as_name}");
                files.insert(inside.clone(), file(inside, 0o755, data));
            }
            Err(reason) => return fail(io, VERB, reason),
        }
    }
    let yaml_at = format!("{at}/{MANIFEST_FILE}");
    files.insert(
        yaml_at.clone(),
        file(yaml_at, 0o644, subject.manifest_text.clone().into_bytes()),
    );
    let release = json!({"name": name, "version": args.version, "target": TARGET});
    let release_at = format!("{at}/{RELEASE_FILE}");
    files.insert(
        release_at.clone(),
        file(release_at, 0o644, format!("{release}\n").into_bytes()),
    );
    let count = files.len();
    let packed = match tar_gz(&with_directories(files.into_values().collect())) {
        Ok(packed) => packed,
        Err(reason) => return fail(io, VERB, reason),
    };

    // written aside, then put in place
    let out = match &args.out {
        Some(out) => {
            let out = lexical(&io.cwd.join(out));
            if !out.is_dir() {
                return fail(io, VERB, format!("{}: not a directory", out.display()));
            }
            out
        }
        None => {
            let out = root.join("dist");
            if let Err(error) = std::fs::create_dir_all(&out) {
                return fail(io, VERB, format!("{}: {error}", out.display()));
            }
            out
        }
    };
    let file_name = package_name(&name, &args.version, TARGET);
    let package = out.join(&file_name);
    let temp = out.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let written = std::fs::write(&temp, &packed).and_then(|()| std::fs::rename(&temp, &package));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return fail(io, VERB, format!("{}: {error}", out.display()));
    }

    if let Err(reason) = reads_back(&package, &name, &args.version) {
        let _ = std::fs::remove_file(&package);
        return fail(
            io,
            VERB,
            format!("the package does not read back: {reason}"),
        );
    }
    writeln!(
        io.out,
        "wrote {} ({count} files, {} bytes)",
        package.display(),
        packed.len()
    )?;
    writeln!(
        io.out,
        "sign it with: abaikit-rs sign {}",
        package.display()
    )?;
    writeln!(
        io.out,
        "a person installs it with: mkdir -p <dir> <a directory on the PATH>; tar -xzf {file_name} -C <dir>; ln -sfn {version} <dir>/{name}/current; ln -sf <dir>/{name}/current/bin/{name} <a directory on the PATH>/{name}",
        version = args.version
    )?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_content_path_must_stay_inside_the_repository() {
        assert_eq!(
            inside("abai/identity.md"),
            Some(vec!["abai".to_string(), "identity.md".to_string()])
        );
        assert_eq!(
            inside("./identity.md"),
            Some(vec!["identity.md".to_string()])
        );
        assert_eq!(inside("../x/identity.md"), None);
        assert_eq!(inside("abai/../../x.md"), None);
        assert_eq!(inside("/abs/identity.md"), None);
        assert_eq!(inside(""), None);
    }

    #[test]
    fn the_stub_version_is_read_from_the_end_of_a_line() {
        assert_eq!(
            stub_version_after(
                "./target/release/p abai reached (abai stub 0.1.0)",
                "(abai stub "
            ),
            Some("0.1.0".to_string())
        );
        assert_eq!(
            stub_version_after("abai-harness 0.2.0 (stub 0.1.0)\n", "(stub "),
            Some("0.1.0".to_string())
        );
        assert_eq!(stub_version_after("abai-harness 0.2.0", "(stub "), None);
        assert_eq!(stub_version_after("x (stub )", "(stub "), None);
    }

    #[test]
    fn directories_come_before_what_is_in_them() {
        let entries = with_directories(vec![
            file("p/1.0.0/bin/p".to_string(), 0o755, vec![]),
            file("p/1.0.0/abai/turns/x.md".to_string(), 0o644, vec![]),
            file("p/1.0.0/abai-release.json".to_string(), 0o644, vec![]),
            file("p/1.0.0/abai/identity.md".to_string(), 0o644, vec![]),
        ]);
        let paths: Vec<(&str, bool)> = entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.data.is_none()))
            .collect();
        assert_eq!(
            paths,
            [
                ("p", true),
                ("p/1.0.0", true),
                ("p/1.0.0/abai", true),
                ("p/1.0.0/abai-release.json", false),
                ("p/1.0.0/abai/identity.md", false),
                ("p/1.0.0/abai/turns", true),
                ("p/1.0.0/abai/turns/x.md", false),
                ("p/1.0.0/bin", true),
                ("p/1.0.0/bin/p", false),
            ]
        );
    }
}
