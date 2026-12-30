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
<prog> abai run [OPTIONS] -- ARGS  sidecar launch: the harness starts "<prog> ARGS" as its child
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
abai-harness attach  (PID | NAME) [OPTIONS]   serve the program until it ends
abai-harness session (PID | NAME) [OPTIONS]   talk to its agent; leave with /quit
abai-harness mcp     (PID | NAME)             serve its agent's tools to an MCP client
abai-harness run [OPTIONS] -- PROGRAM ARGS
abai-harness update --mode M --exe PATH   a stub-only program's update, asked by its entry
abai-harness help
```

OPTIONS are `--auto` (no consent asked), `--deny-mutate` (refuse what
changes the program), `--budget N` (wakes per minute, in place of the
manifest's) and `--wake EVENT,...` (events that wake the agent beyond the
manifest's wakes). `mcp` takes all but `--auto`. `<prog> abai run` passes
them on to the binary. A `run` ended by a signal exits 128 plus its
number.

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

## Pictures

The agent's model can be shown pictures the program makes: a frame it
rendered, a chart, a capture of its window. A picture does not go
through the region. The program writes a file and gives its absolute
path in a string marked `picture` (contract section 5), and the harness
reads the file and sends it to the model with the value.

There are four places to mark, one for each way the program gives the
agent a value:

| Marked | Declared with | The agent sees the picture |
|---|---|---|
| a field of a capability's result | `Field::string().max(512).picture()` | with the result of its `abai_call` |
| a `read` string cell | `Cell::string(name, doc).max(512).picture()` | when it reads the cell by name with `abai_cells` |
| a field of an event's payload | `Field::string().max(512).picture()` | when the event wakes it |
| a field of a decision's context | `Field::string().max(512).picture()` | with the question |

```rust
Capability::new("capture", "Capture the window as it is now.")
    .result(Schema::new().field("shot", Field::string().max(512).picture()))
    .handler(move |_| {
        let path = renderer.capture_to_file()?;   // an absolute path
        Ok(json!({ "shot": path }))
    })
```

What the harness does and does not do:

- The file is PNG, JPEG, GIF or WebP, told by its bytes and not its
  name; at most 3,750,000 bytes and 8000 pixels on a side. A string's
  default `max` is 256 bytes, and a path cut short names no file: give
  the field room.
- An empty value means there is no picture, and nothing is said.
- A picture that cannot be shown is not an error of the call. The agent
  keeps the path and reads one line saying why: the path is not
  absolute, the file cannot be read, it is too large, it is not a
  picture, it has no end as its format has one (it may still be being
  written).
- At most four files are opened for one round of the agent's tool calls
  or for one wake, and the agent's conversation keeps at most four
  pictures. An older one is replaced by a line naming its file. It is
  shown again only when the program gives its value again: the agent
  calls the capability again, or reads the cell again.
- A read of every cell (`abai_cells` with no names) shows no picture,
  so a look at the program's state does not cost one each time. An
  event that does not wake the agent shows none either; its path is in
  the transcript.
- A provider that refuses a request carrying pictures (status 400,
  413, 415 or 422) is sent the request once more without them. If it
  takes that, the pictures were why. After two such refusals with no
  picture taken in between, no more pictures are read in the session,
  and the agent is told so with each path. If the request without them
  fails too, or the provider declines to answer it, nothing shows the
  pictures were why: they are put back, and the step ends as it would
  have. A known limit: a request refused for its length that fits
  without its pictures is counted as a refusal of pictures.
- A wake that follows several events shows the newest four of their
  pictures and names the older ones by path. A file given again by a
  later event is one picture.
- An MCP client's agent is given the path and no picture.

What the program does:

- Writes the file whole before giving the path: under another name,
  then renamed. The harness checks that the file has its format's end,
  not what is in its middle.
- Keeps the file while the agent may still read it.
- Offers only files it means the model's provider to receive. The
  harness reads whatever path a marked value holds, so a capability
  that returns a path it was given lets the agent ask for any picture
  file the program's user can read.

A watch with `changed` fires on every write of the cell, also when the
path written is the same as before.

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
- One harness attaches to a program at a time, so there are no claims
  (`abai_claim`, `--claim`), and the socket connection is always `k1`.
- The owner's addendum to the prompt (`Options.addendum`) is set by a
  program that links the harness, so it works in turns and thread mode;
  the separate binary of sidecar mode cannot be given one.
- The agent works in steps. What it does in a step lands when the step
  ends: an answer given with `abai_decide` applies then, and can be
  changed until then. A step ends at its deadline.
- A tool is offered only where it can work: no watches or timers in
  turns mode, lifecycle only in sidecar mode, the network tools only
  when a network is expected, `abai_attach` only under MCP.
- A watch is known by its cell and comparison, not by an id; a timer
  has no id. At most 32 of each.
- A value or parameters that cannot be right are refused before the
  person is asked, and every refusal is in the audit log.
- The audit log has one more act, `touchpoint`, for install and session.
- Tool results are compact JSON, and a refusal starts with its class
  (`invalid:`, `denied:`, `forbidden:`, `timeout:`, `unknown:`).
- `--all-events` does not exist: every event is read from the shared
  ring.

`.design/parity.md` has every behaviour of the two harnesses side by
side, 452 rows, each with its end state.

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
