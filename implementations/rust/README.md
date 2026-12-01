# abai in Rust

A Rust stub and a Rust harness, made for each other. They follow the
contract in `spec/abaigrammar.md`. They do not talk to the TypeScript
pair: a Rust program takes the Rust harness, and nothing else.

## What is here

| Crate | What it is |
|---|---|
| `abai-stub` | The library a program includes to become an abaigram. No HTTP, no model code. |
| `abai-harness` | The agent's half: a library a program can link, and the binary `abai-harness`. |
| `abaikit` | The authoring tool, the binary `abaikit-rs`: `check`, `learnabai`, and the release verbs `pack`, `keygen`, `pubkey`, `sign`. |
| `example-counter` | A small abaigram that declares one of everything. |

`learnabai.md` is the guide a coding agent follows to make a Rust
abaigram or retrofit a Rust program; `abaikit-rs learnabai` prints it.

## A program

```rust
use abai_stub::app::Abaigram;
use abai_stub::declare::{Cell, Decision, Declarations, Turn};
use abai_stub::entry::run_entry;
use abai_stub::manifest::Mode;

let declarations = Declarations::new("counter", [Mode::Turns, Mode::Thread, Mode::Sidecar])
    .cell(Cell::int("count", "How far the count has got."))
    .cell(Cell::int("step", "How much a tick adds.").knob(1))
    .decision(Decision::options("on_limit", ["wrap", "stop"], "stop", "5s", "At the limit."))
    .turn(Turn::new("each_lap", "30s", "After a lap."));

// one line links the harness, for turns and thread modes
let app = Abaigram::new(&declarations)?.with_harness(abai_harness::embedded());

// `<prog> abai ...` is served here; any other arguments are the program's own
let args: Vec<String> = std::env::args().skip(1).collect();
if let Some(code) = run_entry(&app, &args) {
    std::process::exit(code);
}

let count = app.cell::<i64>("count")?;
let step = app.knob::<i64>("step")?;
let on_limit = app.decision("on_limit")?;
```

A program that declares only sidecar mode leaves out `abai-harness` and
`with_harness`: it links the stub alone and finds the `abai-harness`
binary when it needs it.

The program's content is beside it: `abai/identity.md` (required),
`abai/install.md`, `abai/use.md`, and a file per turn or decision when
it has more to say (`abai/turns/<name>.md`).

## The three modes

The first mode in the declarations is the default. `ABAI_MODE` picks
another one the program declares.

| Mode | Where the agent runs | When it runs |
|---|---|---|
| `turns` | on the program's thread | only inside a touchpoint |
| `thread` | on a thread of its own in the program | live; the program wakes it |
| `sidecar` | in the `abai-harness` process | live; the two share the region as a mapped file |

In sidecar mode the program finds the binary in this order:
`ABAI_HARNESS_BIN`, `abai-harness` beside the program, in an installed
release (only when `abai-release.json` is beside `bin`), the manifest's
`harness.path`, `rust_harness.bin` in `~/.abai/config.json`, then
`abai-harness` on the PATH.

## The entry

```
<prog> abai                  open a session
<prog> abai install          run the install touchpoint
<prog> abai run -- ARGS      sidecar launch: the harness starts "<prog> ARGS" as its child
<prog> abai config ...       the machine's model and network settings
<prog> abai doctor [--offline] [--json] [--root DIR]
<prog> abai manifest [--json]
<prog> abai mcp              serve the agent's tools to an MCP client on stdio
<prog> abai update [--check]  look for a newer release now and install it
```

The harness binary has verbs of its own for programs that are already
running in sidecar mode:

```
abai-harness list [--json]
abai-harness attach  (PID | NAME)     serve the program until it ends
abai-harness session (PID | NAME)     talk to its agent; leave with /quit
abai-harness mcp     (PID | NAME)     serve its agent's tools to an MCP client
abai-harness run [--auto] -- PROGRAM ARGS
abai-harness update --mode M --exe PATH   a stub-only program's update, asked by its entry
```

## The model

The harness has a small client of its own for two API shapes: Anthropic
Messages, and OpenAI-compatible chat completions (which is what
FreeToken speaks). API keys only.

```
<prog> abai config set provider anthropic
<prog> abai config set model <model id>
<prog> abai config set key anthropic        # asks for the key
<prog> abai config show
```

The settings are in `~/.abai/config.json` and the keys in
`~/.abai/credentials.json`, the same files the TypeScript harness uses.
Fields this harness does not know are kept as they are.

With no model configured an attach fails at once and the program runs
as the plain program.

## What the agent can do

`abai_status`, `abai_transcript`, `abai_cells`, `abai_set`, `abai_call`,
`abai_decide`, `abai_audit` in every mode. `abai_watch` and `abai_timer`
in thread and sidecar modes. `abai_lifecycle` in sidecar mode.
`abai_peers`, `abai_send` and `abai_messages` when the run may be on a
network. Under MCP also `abai_wait`, `abai_prompt` and, from the harness
binary, `abai_attach`.

Every act of control is written to the program's audit log with the
agent's reason. The harness writes the log; the stub only counts
touchpoints nobody served.

## The network

A program that declares `network` can be a member of an aiip network.
The `aiip` daemon is found or started, a run joins with an invite from
`ABAI_NET_TOKEN`, and the state is kept in `~/.abai/net/<program>/` or
in `ABAI_NET_DIR`.

```
<prog> abai config net
<prog> abai config net join --token -
<prog> abai config net create <name> --as <member>
<prog> abai config net invite <net> --for <member>
<prog> abai config net leave <net>
```

A member's message wakes the agent as `abai.net.message`. Messages
travel in the aiap v1 envelope, and each one is an audit line.

## Updating

A program that declares `.update(source, keys)` updates itself at a
start. The gate is in the stub and reads one file; the check runs at most
once a day, by the linked harness, or by the `abai-harness` beside a
stub-only program. A newer release signed by a declared key is unpacked
beside the installed one, the link `current` is moved to it, and the same
command line runs again in the same process. The release an update came
from is kept; older ones are removed. A process that is still running two
updates later has lost the files of its release; the manifest's
deviations say so. `<prog> abai config set
autoupdate off`, or `ABAI_AUTOUPDATE=off` for one run, turns it off;
`<prog> abai update` looks now. An installed copy is releases behind a link:

```
<dir>/<prog>/current -> 1.4.0
<dir>/<prog>/1.4.0/bin/<prog>
<dir>/<prog>/1.4.0/abaigram.yaml, abai/..., abai-release.json
```

The question to the source has 3 s, the downloads 120 s; a package is at
most 200 MiB, and 1 GiB unpacked. Windows is not covered. A release:

```
abaikit-rs keygen                    # once
cargo build --release
abaikit-rs pack . --version 1.4.0    # on each target's machine
abaikit-rs sign dist/*.tar.gz        # once, with every package in dist
```

## Where this differs

From the contract, on purpose:

- Under launch the program is attached while it registers its
  declarations, not before `main()`.
- A program built with `panic = "abort"` cannot survive a panic in the
  harness thread, so it must not declare thread mode.
- The null harness (`ABAI_HARNESS=null` and `exercise`) stays in the
  program's process in every mode and has no thread of its own. It works
  on the program's thread, inside `attach()`, touchpoints and safepoints,
  and reads events only then.
- Keys are in a file, not the system credential store.
- `status` does not report the program's resource use.
- An update keeps the release it came from and removes older ones, so a
  process still running two updates later has lost its files.

From the TypeScript harness:

- No account logins, and two API shapes instead of every provider.
- The model's answer is taken whole, not streamed.
- The authoring tool is `abaikit-rs`, with `check`, `learnabai`, `pack`,
  `keygen`, `pubkey` and `sign`: no `new`, `abaify` or `run`. It is not
  an abaigram itself.
- An update replaces nothing in place: releases sit side by side behind
  a link, where the TypeScript pair has npm rewrite the package's
  directory.
- The MCP server must be attached to a program when it starts.
- Running programs are listed in `~/.abai/run-rust/`.
- Sidecar mode needs a Unix system.

## Checking an abaigram

```
abaikit-rs check <repo> [--level N] [--mode M] [--runs N] [--timeout S] [--json]
abaikit-rs learnabai [--section ID] [--json] [--skill]
abaikit-rs keygen [--key FILE]
abaikit-rs pubkey [--key FILE]
abaikit-rs sign [--key FILE] [--out DIR] PACKAGE...   (or sign --add [--key FILE] [--out DIR])
abaikit-rs pack <repo> --version V [--bin FILE] [--harness FILE] [--out DIR]
```

`check` gives a repository its conformance level (contract section 12)
with no model. It runs the entry for level 1, then the manifest's
`check.run` under the null harness in each declared mode for levels 2 to
4, and measures the overhead with the null harness attached. A program
gets it by declaring `.check_run("<a short command>")`; the example
does, and reaches level 4.

`learnabai --skill` installs the guide as the skill `learnabai-rust`.

## Building and testing

```
cargo build --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The suite needs no network and no model: the model is a local server
with scripted answers, and the aiip daemon is a fake. It takes about
35 seconds once built.

The cost rules of the contract's section 11 are tested by counting
allocations (`abai-stub/tests/cost.rs`).
