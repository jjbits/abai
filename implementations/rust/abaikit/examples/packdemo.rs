//! The program of `pack`'s tests: a small abaigram that declares `update`,
//! links the stub and the harness, and otherwise prints its name.
//! Environment variables read at startup make one binary serve every test:
//!
//! - `PACKDEMO_PLAIN`: set, it declares no `update`.
//! - `PACKDEMO_SIDECAR`: set, its modes are sidecar and turns.
//! - `PACKDEMO_HARNESS_PATH`: set, it declares `.harness_path("bin/abai-harness")`.
//! - `PACKDEMO_AUDIT`: set, it declares `.audit_path("audit.jsonl")`.

use std::process::ExitCode;

use abai_stub::app::Abaigram;
use abai_stub::declare::Declarations;
use abai_stub::entry::run_entry;
use abai_stub::manifest::Mode;

/// A key that validates; nothing here is ever signed with it.
const KEY: &str = "ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

fn set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

fn declarations() -> Declarations {
    let modes = if set("PACKDEMO_SIDECAR") {
        vec![Mode::Sidecar, Mode::Turns]
    } else {
        vec![Mode::Turns]
    };
    let mut declared = Declarations::new("packdemo", modes).entry("./target/release/packdemo abai");
    if !set("PACKDEMO_PLAIN") {
        declared = declared.update("https://git.example.com/abaigrams/packdemo", [KEY]);
    }
    if set("PACKDEMO_HARNESS_PATH") {
        declared = declared.harness_path("bin/abai-harness");
    }
    if set("PACKDEMO_AUDIT") {
        declared = declared.audit_path("audit.jsonl");
    }
    declared
}

fn main() -> ExitCode {
    let app = match Abaigram::new(&declarations()) {
        Ok(app) => app.with_harness(abai_harness::embedded()),
        Err(error) => {
            eprintln!("packdemo: {error}");
            return ExitCode::from(2);
        }
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = run_entry(&app, &args) {
        return ExitCode::from(code.clamp(0, 255) as u8);
    }
    println!("packdemo");
    ExitCode::SUCCESS
}
