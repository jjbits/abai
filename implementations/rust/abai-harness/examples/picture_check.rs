//! A hand check that a real model is shown a picture: a small abaigram
//! whose capability gives the path of a picture file, and whose agent is
//! asked to say what the picture shows.
//!
//! `cargo run -q -p abai-harness --example picture_check -- <picture file>`
//!
//! The model is the machine's configured one (`ABAI_HOME`, else `~/.abai`).
//! `... --example picture_check -- abai config show` and the rest of the
//! standard entry work as in any abaigram.

use std::path::PathBuf;

use abai_stub::app::Abaigram;
use abai_stub::declare::{Capability, Declarations, Turn};
use abai_stub::entry::run_entry;
use abai_stub::manifest::{Field, Mode, Schema};
use serde_json::json;

const IDENTITY: &str = "You are the agent of picture-check, a program that checks that you can see a picture.\n\nWhen you are given the turn look: call the capability capture, look at the picture that comes with its result, then call the capability report with one sentence that says what the picture shows. If you were shown no picture, call report and say so, with the reason you were given.\n";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = std::env::temp_dir().join(format!("abai-picture-check-{}", std::process::id()));
    let made = std::fs::create_dir_all(root.join("abai"))
        .and_then(|()| std::fs::write(root.join("abai/identity.md"), IDENTITY));
    if let Err(error) = made {
        eprintln!("picture-check: {}: {error}", root.display());
        std::process::exit(2);
    }
    let code = run(&args, &root);
    let _ = std::fs::remove_dir_all(&root);
    std::process::exit(code);
}

fn run(args: &[String], root: &PathBuf) -> i32 {
    // the picture, as an absolute path: a marked value names a file so
    let picture = args
        .first()
        .filter(|arg| *arg != "abai")
        .and_then(|arg| std::fs::canonicalize(arg).ok())
        .and_then(|path| path.to_str().map(str::to_string))
        .unwrap_or_default();
    let shot = picture.clone();
    let declarations = Declarations::new("picture-check", [Mode::Turns])
        .root(root)
        .capability(
            Capability::new("capture", "Give the picture to look at.")
                .result(Schema::new().field("shot", Field::string().max(1024).picture()))
                .handler(move |_| {
                    println!("picture-check: the agent called capture");
                    Ok(json!({"shot": shot}))
                }),
        )
        .capability(
            Capability::new("report", "Say what the picture shows.")
                .params(Schema::new().field("seen", Field::string().max(1024)))
                .handler(|params| {
                    let seen = params
                        .get::<serde_json::Value>()
                        .ok()
                        .and_then(|given| Some(given.get("seen")?.as_str()?.to_string()))
                        .unwrap_or_default();
                    println!("picture-check: the agent reports: {seen}");
                    Ok(json!({}))
                }),
        )
        .turn(Turn::new("look", "120s", "Look at the picture and report."));
    let app = match Abaigram::new(&declarations) {
        Ok(app) => app.with_harness(abai_harness::embedded()),
        Err(error) => {
            eprintln!("picture-check: {error:?}");
            return 2;
        }
    };
    if let Some(code) = run_entry(&app, args) {
        return code;
    }
    if picture.is_empty() {
        eprintln!("picture-check: give the path of a picture file (PNG, JPEG, GIF or WebP)");
        return 2;
    }
    println!("picture-check: the picture is {picture}");
    if !app.attach() {
        eprintln!(
            "picture-check: no agent: {}",
            app.attach_error().unwrap_or_default()
        );
        return 1;
    }
    let look = match app.turn("look") {
        Ok(look) => look,
        Err(error) => {
            eprintln!("picture-check: {error}");
            return 2;
        }
    };
    if !look.give() {
        eprintln!(
            "picture-check: the turn was not taken ({}); `abai doctor` says whether the model can be reached",
            if app.attached() {
                "the agent is attached"
            } else {
                "the agent has gone"
            }
        );
        return 1;
    }
    0
}
