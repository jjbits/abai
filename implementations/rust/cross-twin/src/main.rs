//! The Rust twin of the cross-check. Its declarations and its run match
//! implementations/typescript/cross-check/twin/twin.ts; the driver in
//! implementations/cross-check runs both and compares their answers.

use std::process::ExitCode;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use abai_stub::app::Abaigram;
use abai_stub::declare::{Capability, Cell, Decision, Declarations, Event, Turn};
use abai_stub::entry::run_entry;
use abai_stub::manifest::{Field, Mode, Policy, Schema};
use abai_stub::region::cells::Cell as CountCell;
use serde_json::json;

/// What the handlers share with the loop.
struct State {
    count: AtomicI64,
    count_cell: OnceLock<CountCell<i64>>,
    label: Mutex<String>,
}

impl State {
    /// Set the count and its cell; the count before.
    fn set_count(&self, to: i64) -> i64 {
        let was = self.count.swap(to, Ordering::SeqCst);
        if let Some(cell) = self.count_cell.get() {
            cell.set(to);
        }
        was
    }
}

/// The `to` parameter as a whole number.
fn to_param(params: abai_stub::region::calls::Params<'_>) -> Result<i64, String> {
    params.get::<serde_json::Value>()?["to"]
        .as_i64()
        .ok_or_else(|| "to is not a whole number".to_string())
}

fn declarations(state: &Arc<State>) -> Declarations {
    let (on_reset, on_peek, on_careful, on_label) =
        (state.clone(), state.clone(), state.clone(), state.clone());
    Declarations::new("twin", [Mode::Turns, Mode::Sidecar])
        .root(env!("CARGO_MANIFEST_DIR"))
        .entry("../target/debug/cross-twin abai")
        .check_run("../target/debug/cross-twin")
        .audit_path("./audit.jsonl")
        .install_content("abai/install.md")
        .use_content("abai/use.md")
        .turns_content("abai/turns")
        .cell(Cell::int("count", "How far the counter has got."))
        .cell(
            Cell::int("step", "How much each tick adds.")
                .knob(1)
                .range_int(1, 100),
        )
        .cell(
            Cell::int("limit", "Where the count stops.")
                .knob(50)
                .confirm(),
        )
        .cell(
            Cell::string("label", "The word printed beside the count.")
                .knob("count")
                .max(64)
                .on_change(move |value| {
                    let label = value.get::<String>()?;
                    if label.is_empty() {
                        return Err("the label cannot be empty".to_string());
                    }
                    *on_label.label.lock().map_err(|e| e.to_string())? = label;
                    Ok(())
                }),
        )
        .event(
            Event::new("milestone", "The count passed a multiple of ten.")
                .payload(
                    Schema::new()
                        .field("count", Field::int())
                        .field("label", Field::string().max(64)),
                )
                .wakes_always(),
        )
        .event(Event::new("tick", "One tick.").payload(Schema::new().field("count", Field::int())))
        .capability(
            Capability::new("reset", "Set the count back to a value.")
                .params(Schema::new().field("to", Field::int()))
                .result(Schema::new().field("was", Field::int()))
                .mutate()
                .policy(Policy::Auto)
                .example(json!({"to": 0}))
                .handler(move |params| Ok(json!({"was": on_reset.set_count(to_param(params)?)}))),
        )
        .capability(
            Capability::new("peek", "Read the count.")
                .result(Schema::new().field("count", Field::int()))
                .example(json!({}))
                .handler(move |_params| Ok(json!({"count": on_peek.count.load(Ordering::SeqCst)}))),
        )
        .capability(
            Capability::new("careful", "Set the count, with the person's consent.")
                .params(Schema::new().field("to", Field::int()))
                .result(Schema::new().field("was", Field::int()))
                .mutate()
                .policy(Policy::Confirm)
                .example(json!({"to": 1}))
                .handler(move |params| Ok(json!({"was": on_careful.set_count(to_param(params)?)}))),
        )
        .capability(
            Capability::new("wipe", "Forbidden to the agent.")
                .mutate()
                .policy(Policy::Forbid)
                .handler(|_params| Ok(json!({}))),
        )
        .decision(
            Decision::options(
                "on_limit",
                ["wrap", "stop"],
                "stop",
                "5s",
                "Asked when the count reaches its limit.",
            )
            .context(Schema::new().field("count", Field::int())),
        )
        .decision(
            Decision::options("never", ["a", "b"], "a", "5s", "Never put to the agent.")
                .policy(Policy::Forbid),
        )
        .turn(Turn::new("every_ten", "30s", "After each ten ticks."))
}

/// The value after `--ticks` when it is digits only and at most 2^53 - 1,
/// as in the TypeScript twin; otherwise none.
fn ticks(args: &[String]) -> Option<u64> {
    let at = args.iter().position(|arg| arg == "--ticks")?;
    let text = args.get(at + 1)?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|n| *n < 1u64 << 53)
}

fn main() -> ExitCode {
    let state = Arc::new(State {
        count: AtomicI64::new(0),
        count_cell: OnceLock::new(),
        label: Mutex::new("count".to_string()),
    });
    let app = match Abaigram::new(&declarations(&state)) {
        Ok(app) => app.with_harness(abai_harness::embedded()),
        Err(error) => {
            eprintln!("twin: {error}");
            return ExitCode::from(2);
        }
    };
    if let Ok(cell) = app.cell::<i64>("count") {
        let _ = state.count_cell.set(cell);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = run_entry(&app, &args) {
        return ExitCode::from(code.clamp(0, 255) as u8);
    }

    let ticks = ticks(&args).unwrap_or(30);
    let handles = (|| {
        Ok::<_, abai_stub::region::cells::HandleError>((
            app.knob::<i64>("step")?,
            app.knob::<i64>("limit")?,
            app.event("tick")?,
            app.event("milestone")?,
            app.decision("on_limit")?,
            app.decision("never")?,
            app.turn("every_ten")?,
        ))
    })();
    let (step, limit, tick_event, milestone, on_limit, never, every_ten) = match handles {
        Ok(handles) => handles,
        Err(error) => {
            eprintln!("twin: {error}");
            return ExitCode::from(2);
        }
    };

    for tick in 1..=ticks {
        let before = state.count.load(Ordering::SeqCst);
        let now = before + step.get();
        state.set_count(now);
        tick_event.emit(|payload| payload.int("count", now));
        if now / 10 != before / 10 {
            let label = state.label.lock().map(|l| l.clone()).unwrap_or_default();
            milestone.emit(|payload| {
                payload.int("count", now);
                payload.text("label", &label);
            });
        }
        if tick == 1 {
            never.ask(&json!({}));
        }
        if now >= limit.get() {
            if on_limit.ask(&json!({"count": now})).as_str() == "wrap" {
                state.set_count(0);
            } else {
                break;
            }
        }
        if tick % 10 == 0 {
            every_ten.give();
        }
        app.safepoint();
    }
    println!("twin: count {}", state.count.load(Ordering::SeqCst));
    ExitCode::SUCCESS
}
