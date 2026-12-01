//! A small abaigram that links the stub alone, in sidecar mode, and
//! declares `update` from its environment, for the tests of updating at
//! start: its update is done by the `abai-harness` beside it. It says which
//! release it runs as, then hands its arguments to the standard entry.

use abai_stub::app::Abaigram;
use abai_stub::declare::Declarations;
use abai_stub::entry::run_entry;
use abai_stub::manifest::Mode;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut declarations = Declarations::new("upstub", [Mode::Sidecar]);
    if let Ok(source) = std::env::var("ABAI_TEST_SOURCE") {
        let key = std::env::var("ABAI_TEST_KEY").unwrap_or_default();
        declarations = declarations.update(&source, [key]);
    }
    let app = match Abaigram::new(&declarations) {
        Ok(app) => app,
        Err(error) => {
            eprintln!("{error:?}");
            std::process::exit(3);
        }
    };
    started(&args);
    if let Some(code) = run_entry(&app, &args) {
        std::process::exit(code);
    }
    println!("worked");
}

/// One line that says which process and which release this is.
fn started(args: &[String]) {
    use std::io::Write;
    // the release directory of the real file: the program is run through a link
    let release_dir = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.to_path_buf()));
    let release = release_dir
        .as_ref()
        .and_then(|dir| {
            let text = std::fs::read_to_string(dir.join("abai-release.json")).ok()?;
            let value: serde_json::Value = serde_json::from_str(&text).ok()?;
            value.get("version")?.as_str().map(str::to_string)
        })
        .unwrap_or_else(|| "none".to_string());
    let marker = if release_dir.is_some_and(|dir| dir.join("marker").exists()) {
        "yes"
    } else {
        "no"
    };
    println!(
        "started pid={} release={release} updated={} args={} marker={marker}",
        std::process::id(),
        std::env::var("ABAI_UPDATED").unwrap_or_default(),
        args.join(",")
    );
    let _ = std::io::stdout().flush();
}
