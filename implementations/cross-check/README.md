# cross-check

A check that the Rust and the TypeScript implementations of abai answer the
same fixed probes the same way, with no model and no network. Two twin
programs declare the same abaigram (`twin`): `implementations/rust/cross-twin`
and `implementations/typescript/cross-check/twin/twin.ts`. Each generates its
own `abaigram.yaml` (`<entry> manifest > abaigram.yaml`); their `abai/`
content files are byte-identical.

`cross-check.mjs` builds both (`npm run build`; `cargo build -p cross-twin
--message-format=json`, which names the executable), runs each probe against
both twins with a fresh temp HOME and ABAI_HOME, and compares the answers item
by item. Probes: `entry.manifest`, `entry.doctor`, `entry.exit.*`, `exercise`
and `null` (a run under that null harness), `mcp` (a client on `abai mcp`).

Run it from the repository root under Node 24:

    fnm exec --using=24 node implementations/cross-check/cross-check.mjs
    fnm exec --using=24 node implementations/cross-check/cross-check.mjs --json
    fnm exec --using=24 node implementations/cross-check/cross-check.mjs --only mcp.call
    fnm exec --using=24 node implementations/cross-check/cross-check.mjs --accept

Two runs cannot share a checkout: the twins write `./audit.jsonl` in their
own directories. A lock makes a second run exit 2.

Verdicts: `same`; `known` (it differs, and both sides equal what its entry in
`known.json` pins); `NEW` (it differs and is not listed, or is listed but a
side moved); `unsorted` (listed with the reason `TO SORT`); `stale` (an entry
whose item no longer differs or no longer exists). Exit 0 with no NEW,
unsorted or stale item; 1 otherwise; 2 for a build or driver failure, such as
a child that timed out or died of a signal, an answer that is missing, or an
audit line that is not JSON. A failure is never compared as a value.

Numbers are compared as each side printed them (`7` and `7.0` differ).
Volatile values (audit `ts`, `pid`, `ms`; the `path` of an `abai_audit`
result) are compared by JSON type only.

## known.json

An entry is `{"id", "reason", "row", "typescript", "rust"}`. The id is
exact. `typescript` and `rust` pin each side's compared value, or
`{"sha256", "head"}` when its JSON text is over 300 characters, so a listed
difference that changes on either side shows as NEW again.

To take a change:

1. Run the check and read each NEW item.
2. Decide its state against `implementations/rust/.design/parity.md`.
3. Run with `--accept`: every differing item gets an entry with its current
   values; an existing entry keeps its reason and row; a new one gets
   `"reason": "TO SORT"`; stale entries are removed.
4. Write the reason and row of each new entry by hand. The check stays red
   while a reason is `TO SORT`.

## What the check does not reach

- a session with a model
- consent being asked or denied: under MCP the client's consent stands, so
  every confirm act shows `consent: auto`
- `abai_decide` and `abai_wait`
- watches and timers
- thread and sidecar modes
- sidecar launch and lifecycle
- the network
- updating
- the text manifest (`abai manifest` without `--json`)
- anything the twin does not declare
