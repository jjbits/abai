#!/usr/bin/env node
// The cross-check: run the same fixed probes against the TypeScript twin and
// the Rust twin, with no model, and compare what they answer.
//
//   node implementations/cross-check/cross-check.mjs [--json] [--only <id-prefix>] [--accept]
//
// Exit 0: no NEW, no unsorted and no stale item. 1: otherwise. 2: a build or driver failure.
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	realpathSync,
	rmSync,
	statSync,
	writeFileSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(HERE, "../..");
const TS_DIR = join(ROOT, "implementations/typescript");
const RS_DIR = join(ROOT, "implementations/rust");
const KNOWN_FILE = join(HERE, "known.json");

const SIDES = {
	typescript: {
		dir: join(TS_DIR, "cross-check/twin"),
		cmd: process.execPath,
		pre: ["twin.ts"],
		entry: "node twin.ts abai",
		checkRun: "node twin.ts",
	},
	rust: {
		dir: join(RS_DIR, "cross-twin"),
		cmd: undefined, // the executable cargo reports
		pre: [],
		entry: "../target/debug/cross-twin abai",
		checkRun: "../target/debug/cross-twin",
	},
};
const SIDE_NAMES = ["typescript", "rust"];

const CHILD_TIMEOUT_MS = 30_000;
const BUILD_TIMEOUT_MS = 240_000;
const MCP_REQUEST_TIMEOUT_MS = 30_000;
const MCP_CLOSE_TIMEOUT_MS = 15_000;
const EXIT_GRACE_MS = 500;
const DEADLINE_MS = 5 * 60_000;
const PIN_MAX = 300;
const TO_SORT = "TO SORT";
const ABSENT = "(absent)";
const MISSING = "missing";
const MANIFEST_REMOVED = ["entry", "check", "deviations", "harness"];
const AUDIT_VOLATILE = ["ts", "pid", "ms"];

// Volatile items, by id: compared by their JSON type only.
const VOLATILE = [
	/^(exercise|null|mcp)\.audit\[[^\]]*\]\.value\.(ts|pid|ms)$/, // audit line: time, process, duration
	/^mcp\.call\.abai_audit\.[^.]+\.result\.records\[[^\]]*\]\.value\.(ts|pid|ms)$/, // the same, in abai_audit
	/^mcp\.call\.abai_audit\.[^.]+\.result\.path$/, // where abai_audit says the file is
	/^mcp\.call\.abai_status\.[^.]+\.pid$/, // status: the process id
];

// Items where a version number is expected: there x.y.z becomes <version>, and nowhere else.
const VERSION_FIELDS = [
	/^mcp\.initialize\.result\.serverInfo\.version$/, // each package's own version
	/^entry\.doctor\.checks\[entry\]\.detail$/, // "... reached (abai stub x.y.z)"
];

// ---- arguments

class DriverFailure extends Error {}

function fail(message) {
	throw new DriverFailure(message);
}

function parseArgs(argv) {
	const out = { json: false, accept: false, only: undefined };
	for (let i = 0; i < argv.length; i++) {
		const arg = argv[i];
		if (arg === "--json") out.json = true;
		else if (arg === "--accept") out.accept = true;
		else if (arg === "--only") {
			const value = argv[i + 1];
			if (value === undefined || value === "" || value.startsWith("--")) fail("--only needs an id prefix");
			out.only = value;
			i++;
		} else fail(`unknown argument ${arg}`);
	}
	if (out.accept && out.only !== undefined) fail("--accept rewrites the whole file and cannot take --only");
	return out;
}

// ---- run state, cleanup, lock

let RUN_TMP; // this run's temp directory; every home is under it
let homeCount = 0;
let lockDir;
const live = new Set(); // children not yet settled

function killGroup(child, signal = "SIGKILL") {
	try {
		process.kill(-child.pid, signal);
	} catch {}
}

function cleanup() {
	for (const child of live) killGroup(child);
	live.clear();
	if (RUN_TMP) rmSync(RUN_TMP, { recursive: true, force: true });
	RUN_TMP = undefined;
	// the audit files are this run's only while it holds the lock
	if (!lockDir) return;
	for (const side of SIDE_NAMES) rmSync(auditPath(side), { force: true });
	rmSync(lockDir, { recursive: true, force: true });
	lockDir = undefined;
}

function abort(message) {
	console.error(`cross-check: ${message}`);
	cleanup();
	process.exit(2);
}

function takeLock() {
	const hash = createHash("sha256").update(ROOT).digest("hex").slice(0, 16);
	const dir = join(tmpdir(), `abai-cross-check-${hash}.lock`);
	for (let attempt = 0; attempt < 2; attempt++) {
		try {
			mkdirSync(dir);
			writeFileSync(join(dir, "pid"), String(process.pid));
			lockDir = dir;
			return;
		} catch (error) {
			if (error.code !== "EEXIST") throw error;
			// a lock left by a run that is gone is taken over
			let pid;
			try {
				pid = Number(readFileSync(join(dir, "pid"), "utf8"));
			} catch {}
			let alive = true;
			if (Number.isInteger(pid) && pid > 0) {
				try {
					process.kill(pid, 0);
				} catch (e) {
					alive = e.code === "EPERM";
				}
			}
			if (alive) break;
			rmSync(dir, { recursive: true, force: true });
		}
	}
	console.error("cross-check: another cross-check is running");
	process.exit(2);
}

// ---- children

// Children see only these variables from outside, plus HOME and ABAI_HOME set
// to this run's temp home. The builds also get what fnm and cargo need, since
// their defaults are under the real HOME:
//   FNM_DIR      where fnm keeps its Node versions (fnm exec fails without it)
//   CARGO_HOME   where cargo and the rustup proxies live
//   RUSTUP_HOME  where rustup keeps its toolchains and its default
//   RUSTUP_TOOLCHAIN  passed on only when set (an override)
const PASSED = ["PATH", "TMPDIR", "LANG", "LC_ALL", "TERM"];

function childEnv(home, extra = {}) {
	const env = {};
	for (const key of PASSED) if (process.env[key] !== undefined) env[key] = process.env[key];
	return { ...env, HOME: home, ABAI_HOME: home, ...extra };
}

function buildEnv(home) {
	const real = homedir();
	const extra = {
		FNM_DIR: process.env.FNM_DIR ?? join(real, ".local/share/fnm"),
		CARGO_HOME: process.env.CARGO_HOME ?? join(real, ".cargo"),
		RUSTUP_HOME: process.env.RUSTUP_HOME ?? join(real, ".rustup"),
	};
	if (process.env.RUSTUP_TOOLCHAIN) extra.RUSTUP_TOOLCHAIN = process.env.RUSTUP_TOOLCHAIN;
	return childEnv(home, extra);
}

function freshHome(side) {
	const home = join(RUN_TMP, `home-${++homeCount}-${side}`);
	mkdirSync(home);
	return home;
}

/**
 * Start a child in its own process group. `settled` gives
 * {code, signal, timedOut, error, stdout, stderr}; it settles on `close`, or a
 * short grace after `exit` when a pipe stays open.
 */
function start(cmd, args, { cwd, env, input, timeoutMs = CHILD_TIMEOUT_MS, onStdout }) {
	const child = spawn(cmd, args, { cwd, env, stdio: ["pipe", "pipe", "pipe"], detached: true });
	live.add(child);
	const out = { code: null, signal: null, timedOut: false, error: undefined, stdout: "", stderr: "" };
	const settled = new Promise((done) => {
		let finished = false;
		let grace;
		const finish = () => {
			if (finished) return;
			finished = true;
			clearTimeout(timer);
			clearTimeout(grace);
			live.delete(child);
			killGroup(child); // whatever the child left in its group
			child.stdout.destroy();
			child.stderr.destroy();
			done(out);
		};
		const timer = setTimeout(() => {
			out.timedOut = true;
			killGroup(child);
			grace = setTimeout(finish, EXIT_GRACE_MS);
		}, timeoutMs);
		child.stdout.on("data", (d) => {
			out.stdout += d;
			onStdout?.(String(d));
		});
		child.stderr.on("data", (d) => {
			out.stderr += d;
		});
		child.stdin.on("error", () => {});
		child.on("error", (error) => {
			out.error = error.message;
			finish();
		});
		child.on("exit", (code, signal) => {
			out.code = code;
			out.signal = signal;
			grace = setTimeout(finish, EXIT_GRACE_MS);
		});
		child.on("close", finish);
	});
	if (input !== undefined) child.stdin.end(input);
	return { child, settled };
}

/** A child that did not end by itself with an exit code is a driver failure. */
function mustEnd(side, probe, r) {
	if (r.error) fail(`${side}: ${probe}: the child could not run: ${r.error}`);
	if (r.timedOut) fail(`${side}: ${probe}: timed out`);
	if (r.signal) fail(`${side}: ${probe}: died of ${r.signal}`);
	if (typeof r.code !== "number") fail(`${side}: ${probe}: no exit code`);
}

function runSide(side, args, env, probe) {
	const s = SIDES[side];
	return start(s.cmd, [...s.pre, ...args], { cwd: s.dir, env, input: "" }).settled.then((r) => {
		mustEnd(side, probe, r);
		return r;
	});
}

/** Run both sides at once, each with its own fresh home. */
async function runBoth(probe, args, extraEnv = {}) {
	const homes = {};
	const results = {};
	await Promise.all(
		SIDE_NAMES.map(async (side) => {
			homes[side] = freshHome(side);
			results[side] = await runSide(side, args, childEnv(homes[side], extraEnv), probe);
		}),
	);
	return { results, homes };
}

function auditPath(side) {
	return join(SIDES[side].dir, "audit.jsonl");
}

function clearAudit() {
	for (const side of SIDE_NAMES) rmSync(auditPath(side), { force: true });
}

function readAudit(side, probe) {
	const file = auditPath(side);
	if (!existsSync(file)) return [];
	return readFileSync(file, "utf8")
		.split("\n")
		.filter((line) => line.trim() !== "")
		.map((line, n) => {
			const value = parseRaw(line);
			if (!isObject(value)) fail(`${side}: ${probe}: audit line ${n + 1} is not a JSON object: ${line.slice(0, 200)}`);
			return value;
		});
}

// ---- values

function isObject(value) {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Parse JSON text keeping each number as printed: a number whose text is not
 * what JSON.stringify would print becomes the string "<number TEXT>", so 7 and
 * 7.0 differ. Undefined when the text is not JSON.
 */
function parseRaw(text) {
	if (typeof text !== "string") return undefined;
	try {
		return JSON.parse(text, (_key, value, context) => {
			if (typeof value === "number" && context?.source !== undefined && context.source !== JSON.stringify(value)) {
				return `<number ${context.source}>`;
			}
			return value;
		});
	} catch {
		return undefined;
	}
}

function jsonType(value) {
	if (value === undefined || value === ABSENT) return "absent";
	if (value === null) return "null";
	if (Array.isArray(value)) return "array";
	if (typeof value === "string" && /^<number .+>$/.test(value)) return "number";
	return typeof value;
}

/** Stable text of a value: object keys sorted. */
function canon(value) {
	if (value === undefined) return JSON.stringify(ABSENT);
	if (Array.isArray(value)) return `[${value.map(canon).join(",")}]`;
	if (isObject(value)) {
		return `{${Object.keys(value)
			.sort()
			.map((k) => `${JSON.stringify(k)}:${canon(value[k])}`)
			.join(",")}}`;
	}
	return JSON.stringify(value);
}

/** What known.json keeps of a compared value. */
function pin(value) {
	const text = canon(value);
	if (text.length <= PIN_MAX) return JSON.parse(text);
	return { sha256: createHash("sha256").update(text).digest("hex"), head: text.slice(0, 120) };
}

function trimLines(text) {
	return text
		.split("\n")
		.map((line) => line.replace(/\s+$/, ""))
		.join("\n");
}

function lines(text) {
	const list = text.split("\n").map((line) => line.replace(/\r$/, ""));
	if (list.length > 0 && list[list.length - 1] === "") list.pop();
	return list;
}

function firstLine(text) {
	return text.split("\n").find((line) => line.trim() !== "") ?? ABSENT;
}

// ---- masking

function replaceAll(text, from, to) {
	return from ? text.split(from).join(to) : text;
}

/** Masks, inside one side's string, what differs by checkout, run or language. */
function maskString(text, side, home) {
	const s = SIDES[side];
	let out = String(text);
	for (const [from, to] of [
		[home, "<home>"],
		[RUN_TMP, "<tmp>"],
		[s.cmd, "<program>"],
		[s.dir, "<root>"],
		[s.entry, "<entry>"],
		[s.checkRun, "<check-run>"],
	]) {
		if (!from) continue;
		out = replaceAll(out, from, to);
		if (from.startsWith("/private/")) out = replaceAll(out, from.slice("/private".length), to);
	}
	return out;
}

function maskValue(value, side, home) {
	if (typeof value === "string") return maskString(value, side, home);
	if (Array.isArray(value)) return value.map((v) => maskValue(v, side, home));
	if (isObject(value)) {
		const out = {};
		for (const [k, v] of Object.entries(value)) out[k] = maskValue(v, side, home);
		return out;
	}
	return value;
}

function maskVersions(value) {
	if (typeof value === "string") return value.replace(/\b\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?\b/g, "<version>");
	if (Array.isArray(value)) return value.map(maskVersions);
	if (isObject(value)) return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, maskVersions(v)]));
	return value;
}

const isVolatile = (id) => VOLATILE.some((re) => re.test(id));

// ---- items

const items = [];

/** One compared item. Values are masked here, versions and volatile values by id. */
function add(group, id, values, homes = {}) {
	const item = { id, group };
	for (const side of SIDE_NAMES) {
		let value = values[side] === undefined ? ABSENT : maskValue(values[side], side, homes[side]);
		if (VERSION_FIELDS.some((re) => re.test(id))) value = maskVersions(value);
		if (isVolatile(id)) value = `<${jsonType(values[side])}>`;
		item[side] = value;
	}
	items.push(item);
}

/** Compare two JSON values fully: sorted keys at each object, every key of either side, arrays by position. */
function compareJson(group, base, a, b, homes) {
	const walk = (path, x, y) => {
		if (isVolatile(path)) {
			add(group, path, { typescript: x, rust: y }, homes);
			return;
		}
		if (isObject(x) && isObject(y)) {
			add(group, `${path}.keys`, { typescript: Object.keys(x).sort(), rust: Object.keys(y).sort() });
			const keys = [...new Set([...Object.keys(x), ...Object.keys(y)])].sort();
			for (const key of keys) walk(`${path}.${key}`, x[key], y[key]);
			return;
		}
		if (Array.isArray(x) && Array.isArray(y)) {
			add(group, `${path}.length`, { typescript: x.length, rust: y.length });
			for (let i = 0; i < Math.max(x.length, y.length); i++) walk(`${path}[${i}]`, x[i], y[i]);
			return;
		}
		add(group, path, { typescript: x, rust: y }, homes);
	};
	walk(base, a, b);
}

/** Compare two answer texts: fully as JSON when both parse, else as text with trailing whitespace trimmed per line. */
function compareText(group, base, a, b, homes) {
	const ja = parseRaw(a);
	const jb = parseRaw(b);
	if (ja !== undefined && jb !== undefined) {
		compareJson(group, base, ja, jb, homes);
		return;
	}
	add(group, `${base}.text`, { typescript: trimLines(a), rust: trimLines(b) }, homes);
}

const signature = (line) => [line.act, line.name, line.outcome, line.cause].map((v) => (v ?? "") + "").join(":");

/** Each line with its signature and the occurrence of that signature on its side. */
function keyed(lines) {
	const seen = new Map();
	return lines.map((line) => {
		const sig = signature(line);
		const n = (seen.get(sig) ?? 0) + 1;
		seen.set(sig, n);
		return { key: `${sig}#${n}`, line };
	});
}

function withoutVolatile(line) {
	return Object.fromEntries(Object.entries(line).filter(([k]) => !AUDIT_VOLATILE.includes(k)));
}

/** Pair audit lines across sides by signature and occurrence. */
function compareAudit(group, base, sides, homes) {
	const ks = { typescript: keyed(sides.typescript), rust: keyed(sides.rust) };
	add(group, `${base}.order`, {
		typescript: sides.typescript.map(signature),
		rust: sides.rust.map(signature),
	});
	const byKey = { typescript: new Map(), rust: new Map() };
	for (const side of SIDE_NAMES) for (const { key, line } of ks[side]) byKey[side].set(key, line);
	const order = [...ks.typescript.map((k) => k.key)];
	for (const { key } of ks.rust) if (!byKey.typescript.has(key)) order.push(key);
	for (const key of order) {
		const x = byKey.typescript.get(key);
		const y = byKey.rust.get(key);
		if (x && y) {
			add(group, `${base}[${key}].keys`, { typescript: Object.keys(x), rust: Object.keys(y) });
			const fields = [...new Set([...Object.keys(x), ...Object.keys(y)])];
			for (const field of fields) {
				add(group, `${base}[${key}].value.${field}`, { typescript: x[field], rust: y[field] }, homes);
			}
		} else if (x) {
			add(group, `${base}.only.typescript[${key}]`, { typescript: withoutVolatile(x), rust: ABSENT }, homes);
		} else {
			add(group, `${base}.only.rust[${key}]`, { typescript: ABSENT, rust: withoutVolatile(y) }, homes);
		}
	}
}

/** The null harness's report: the last stderr line that is a JSON object with `form`. */
function findReport(stderr) {
	const list = lines(stderr);
	for (let i = list.length - 1; i >= 0; i--) {
		const value = parseRaw(list[i]);
		if (isObject(value) && "form" in value) return { value, at: i };
	}
	return undefined;
}

// ---- probes

async function probeManifest(group) {
	const { results, homes } = await runBoth(group, ["abai", "manifest", "--json"]);
	const parsed = {};
	for (const side of SIDE_NAMES) {
		if (results[side].code !== 0) fail(`${side}: ${group}: manifest --json exited ${results[side].code}`);
		const value = parseRaw(results[side].stdout);
		if (!isObject(value)) fail(`${side}: ${group}: manifest --json did not print a JSON object`);
		for (const field of MANIFEST_REMOVED) delete value[field];
		parsed[side] = value;
	}
	add(group, "entry.manifest.exit", { typescript: results.typescript.code, rust: results.rust.code });
	compareJson(group, "entry.manifest", parsed.typescript, parsed.rust, homes);
}

async function probeDoctor(group) {
	const { results, homes } = await runBoth(group, ["abai", "doctor", "--offline", "--json"]);
	add(group, "entry.doctor.exit", { typescript: results.typescript.code, rust: results.rust.code });
	const parsed = {};
	for (const side of SIDE_NAMES) {
		const value = parseRaw(results[side].stdout);
		if (!isObject(value)) fail(`${side}: ${group}: doctor --offline --json did not print a JSON object`);
		if (!Array.isArray(value.checks)) fail(`${side}: ${group}: doctor --offline --json has no checks list`);
		parsed[side] = value;
	}
	const { typescript: ts, rust: rs } = parsed;
	const rest = (v) => Object.fromEntries(Object.entries(v).filter(([k]) => k !== "checks"));
	compareJson(group, "entry.doctor", rest(ts), rest(rs), homes);
	const named = (list) => keyedBy(list, (c) => String(c?.name));
	add(group, "entry.doctor.checks.order", { typescript: named(ts.checks).keys, rust: named(rs.checks).keys });
	const a = named(ts.checks).map;
	const b = named(rs.checks).map;
	for (const name of [...new Set([...a.keys(), ...b.keys()])]) {
		compareJson(group, `entry.doctor.checks[${name}]`, a.get(name), b.get(name), homes);
	}
}

/** A list keyed by a name, a repeated name with #n. */
function keyedBy(list, nameOf) {
	const map = new Map();
	const keys = [];
	for (const entry of list) {
		let key = nameOf(entry);
		for (let n = 2; map.has(key); n++) key = `${nameOf(entry)}#${n}`;
		map.set(key, entry);
		keys.push(key);
	}
	return { map, keys };
}

const EXIT_PROBES = [
	["no_verb", ["abai"], {}],
	["nonsense", ["abai", "nonsense"], {}],
	["manifest_bogus", ["abai", "manifest", "--bogus"], {}],
	["doctor_json_value", ["abai", "doctor", "--offline", "--json=1"], {}],
	["session_off", ["abai", "session"], { ABAI_HARNESS: "off" }],
	["mcp_off", ["abai", "mcp"], { ABAI_HARNESS: "off" }],
	["mcp_null", ["abai", "mcp"], { ABAI_HARNESS: "null" }],
	["update_check", ["abai", "update", "--check"], {}],
	["run_no_args", ["abai", "run"], {}],
];

async function probeExits(group) {
	clearAudit();
	for (const [name, args, env] of EXIT_PROBES) {
		const { results, homes } = await runBoth(`${group}.${name}`, args, env);
		const of = (f) => ({ typescript: f(results.typescript), rust: f(results.rust) });
		add(group, `entry.exit.${name}`, of((r) => r.code));
		add(group, `entry.exit.${name}.stderr.first`, of((r) => firstLine(r.stderr).trimEnd()), homes);
		add(group, `entry.exit.${name}.stdout.first`, of((r) => firstLine(r.stdout).trimEnd()), homes);
	}
	clearAudit();
}

async function probeRun(group, harness) {
	clearAudit();
	const { results, homes } = await runBoth(group, [], { ABAI_HARNESS: harness, ABAI_MODE: "turns" });
	const reports = {};
	for (const side of SIDE_NAMES) reports[side] = findReport(results[side].stderr);
	if (harness === "exercise") {
		for (const side of SIDE_NAMES) {
			if (results[side].code !== 0) fail(`${side}: ${group}: the exercise run exited ${results[side].code}`);
			if (!reports[side]) fail(`${side}: ${group}: the exercise run printed no report`);
		}
	}
	add(group, `${group}.exit`, { typescript: results.typescript.code, rust: results.rust.code });
	add(group, `${group}.stdout`, { typescript: lines(results.typescript.stdout), rust: lines(results.rust.stdout) }, homes);
	const otherStderr = (side) => lines(results[side].stderr).filter((_, i) => i !== reports[side]?.at);
	add(group, `${group}.stderr`, { typescript: otherStderr("typescript"), rust: otherStderr("rust") }, homes);
	add(group, `${group}.report.present`, {
		typescript: reports.typescript !== undefined,
		rust: reports.rust !== undefined,
	});
	if (reports.typescript && reports.rust) {
		compareJson(group, `${group}.report`, reports.typescript.value, reports.rust.value, homes);
	}
	compareAudit(
		group,
		`${group}.audit`,
		{ typescript: readAudit("typescript", group), rust: readAudit("rust", group) },
		homes,
	);
	clearAudit();
}

/** An MCP client on one side's `abai mcp`. */
class McpClient {
	constructor(side, env) {
		const s = SIDES[side];
		this.side = side;
		this.next = 1;
		this.waiting = new Map();
		this.unsolicited = [];
		this.ended = false;
		let buffer = "";
		const proc = start(s.cmd, [...s.pre, "abai", "mcp"], {
			cwd: s.dir,
			env,
			timeoutMs: DEADLINE_MS,
			onStdout: (d) => {
				buffer += d;
				let at = buffer.indexOf("\n");
				while (at >= 0) {
					this.line(buffer.slice(0, at));
					buffer = buffer.slice(at + 1);
					at = buffer.indexOf("\n");
				}
			},
		});
		this.child = proc.child;
		this.settled = proc.settled.then((r) => {
			this.ended = true;
			if (buffer.trim() !== "") this.line(buffer);
			for (const waiter of this.waiting.values()) waiter(undefined);
			this.waiting.clear();
			return r;
		});
	}

	/** One line from the server: an answer to a waiting request, or recorded as unsolicited. */
	line(text) {
		if (text.trim() === "") return;
		const message = parseRaw(text);
		const waiter = isObject(message) && !("method" in message) ? this.waiting.get(message.id) : undefined;
		if (waiter) {
			this.waiting.delete(message.id);
			waiter(message);
			return;
		}
		this.unsolicited.push(message === undefined ? { notJson: text } : message);
	}

	/** The answer to a request; a driver failure when there is none. */
	request(method, params, probe) {
		if (this.ended) fail(`${this.side}: ${probe}: the MCP server is gone`);
		const id = this.next++;
		return new Promise((done, reject) => {
			const timer = setTimeout(() => {
				this.waiting.delete(id);
				reject(new DriverFailure(`${this.side}: ${probe}: no answer in ${MCP_REQUEST_TIMEOUT_MS} ms`));
			}, MCP_REQUEST_TIMEOUT_MS);
			this.waiting.set(id, (message) => {
				clearTimeout(timer);
				if (message === undefined) reject(new DriverFailure(`${this.side}: ${probe}: the MCP server ended`));
				else done(message);
			});
			this.child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
		});
	}

	notify(method, params) {
		if (!this.ended) this.child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method, params })}\n`);
	}

	/** Close stdin and wait for the end. */
	async close(probe) {
		this.child.stdin.end();
		const timer = setTimeout(() => killGroup(this.child), MCP_CLOSE_TIMEOUT_MS);
		const r = await this.settled;
		clearTimeout(timer);
		if (r.signal === "SIGKILL" && !r.timedOut) fail(`${this.side}: ${probe}: did not end after stdin closed`);
		mustEnd(this.side, probe, r);
		return r;
	}
}

/** What an answer to tools/call carries: isError and the text. An RPC error is its own text. */
function toolOutcome(answer) {
	if (answer.error) {
		return { isError: `rpc-error ${answer.error.code}`, text: `rpc-error ${answer.error.code}: ${answer.error.message}` };
	}
	const result = answer.result ?? {};
	const text = Array.isArray(result.content) ? result.content.map((c) => c.text ?? "").join("\n") : "";
	return { isError: result.isError === true, text };
}

/** The parameter of abai_cells that takes the list of names: the first array property. */
function cellsListParam(tools) {
	const tool = tools?.find((t) => t.name === "abai_cells");
	const props = tool?.inputSchema?.properties ?? {};
	return Object.keys(props).find((k) => props[k]?.type === "array") ?? "names";
}

function getPath(value, path) {
	let at = value;
	for (const step of path) {
		if (step === "length") {
			if (!Array.isArray(at)) return MISSING;
			return at.length;
		}
		if (!isObject(at) || !(step in at)) return MISSING;
		at = at[step];
	}
	return at;
}

// abai_status through a mapping: [item, TypeScript path, Rust path]
const STATUS_MAP = [
	["attached", ["attached"], ["attached"]],
	["program", ["program", "name"], ["program"]],
	["mode", ["program", "mode"], ["mode"]],
	["connection", ["program", "connection"], ["connection"]],
	["watches.length", ["watches", "length"], ["watches", "length"]],
	["timers.length", ["timers", "length"], ["timers", "length"]],
	["budget.wakes_used", ["budget", "used"], ["budget", "wakes_used"]],
	["budget.tokens_used", ["budget", "tokensUsed"], ["budget", "tokens_used"]],
];

function compareStatus(group, base, texts, homes) {
	const parsed = { typescript: parseRaw(texts.typescript), rust: parseRaw(texts.rust) };
	for (const side of SIDE_NAMES) {
		if (!isObject(parsed[side])) {
			add(group, `${base}.unparsed.${side}`, {
				typescript: side === "typescript" ? texts.typescript : ABSENT,
				rust: side === "rust" ? texts.rust : ABSENT,
			});
		}
	}
	for (const [name, tsPath, rsPath] of STATUS_MAP) {
		add(
			group,
			`${base}.${name}`,
			{ typescript: getPath(parsed.typescript, tsPath), rust: getPath(parsed.rust, rsPath) },
			homes,
		);
	}
	const keysAt = (value, path) => {
		const at = getPath(value, path);
		return isObject(at) ? Object.keys(at) : MISSING;
	};
	add(group, `${base}.keys`, { typescript: keysAt(parsed.typescript, []), rust: keysAt(parsed.rust, []) });
	add(group, `${base}.budget.keys`, {
		typescript: keysAt(parsed.typescript, ["budget"]),
		rust: keysAt(parsed.rust, ["budget"]),
	});
}

/** The prompt's sections by heading line; the text before the first heading is its own section. */
function sections(text) {
	const out = [];
	let current = { heading: "(before the first heading)", body: [] };
	for (const line of text.split("\n")) {
		if (line.startsWith("#")) {
			out.push(current);
			current = { heading: line.replace(/^#+/, "").trim(), body: [] };
		} else current.body.push(line);
	}
	out.push(current);
	const { map, keys } = keyedBy(out, (s) => s.heading);
	return { map, keys };
}

function comparePrompt(group, texts, homes) {
	const parts = { typescript: sections(texts.typescript), rust: sections(texts.rust) };
	add(group, "mcp.prompt.order", { typescript: parts.typescript.keys, rust: parts.rust.keys }, homes);
	const body = (section) => trimLines(section.body.join("\n"));
	const order = [...parts.typescript.keys, ...parts.rust.keys.filter((k) => !parts.typescript.map.has(k))];
	for (const heading of order) {
		const x = parts.typescript.map.get(heading);
		const y = parts.rust.map.get(heading);
		if (x && y) add(group, `mcp.prompt[${heading}]`, { typescript: body(x), rust: body(y) }, homes);
		else if (x) add(group, `mcp.prompt.only.typescript[${heading}]`, { typescript: body(x), rust: ABSENT }, homes);
		else add(group, `mcp.prompt.only.rust[${heading}]`, { typescript: ABSENT, rust: body(y) }, homes);
	}
}

function compareAuditResult(group, base, texts, homes) {
	const parsed = { typescript: parseRaw(texts.typescript), rust: parseRaw(texts.rust) };
	if (!SIDE_NAMES.every((side) => isObject(parsed[side]) && Array.isArray(parsed[side].records))) {
		compareText(group, base, texts.typescript, texts.rust, homes);
		return;
	}
	for (const side of SIDE_NAMES) {
		parsed[side].records.forEach((record, n) => {
			if (!isObject(record)) fail(`${side}: ${base}: record ${n} is not a JSON object`);
		});
	}
	const rest = (v) => Object.fromEntries(Object.entries(v).filter(([k]) => k !== "records"));
	compareJson(group, base, rest(parsed.typescript), rest(parsed.rust), homes);
	compareAudit(
		group,
		`${base}.records`,
		{ typescript: parsed.typescript.records, rust: parsed.rust.records },
		homes,
	);
}

const LETTERS_65 = "abcdefghijklmnopqrstuvwxyz".repeat(3).slice(0, 65);

async function probeMcp(group) {
	clearAudit();
	const homes = {};
	const clients = {};
	for (const side of SIDE_NAMES) {
		homes[side] = freshHome(side);
		clients[side] = new McpClient(side, childEnv(homes[side], { ABAI_MODE: "turns" }));
	}
	const both = async (method, paramsOf, probe) => {
		const answers = {};
		await Promise.all(
			SIDE_NAMES.map(async (side) => {
				answers[side] = await clients[side].request(method, paramsOf(side), probe);
			}),
		);
		return answers;
	};

	const init = await both(
		"initialize",
		() => ({ protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "cross-check", version: "0" } }),
		"mcp.initialize",
	);
	for (const side of SIDE_NAMES) {
		if (!isObject(init[side].result)) fail(`${side}: mcp.initialize: no result: ${JSON.stringify(init[side])}`);
		clients[side].notify("notifications/initialized", {});
	}
	const initResult = (side) => {
		const { instructions, ...rest } = init[side].result;
		return rest;
	};
	compareJson(group, "mcp.initialize.result", initResult("typescript"), initResult("rust"), homes);
	add(
		group,
		"mcp.initialize.instructions",
		{
			typescript: trimLines(String(init.typescript.result.instructions ?? ABSENT)),
			rust: trimLines(String(init.rust.result.instructions ?? ABSENT)),
		},
		homes,
	);

	const listed = await both("tools/list", () => ({}), "mcp.tools");
	const tools = {};
	for (const side of SIDE_NAMES) {
		tools[side] = listed[side].result?.tools;
		if (!Array.isArray(tools[side]) || tools[side].length === 0) fail(`${side}: mcp.tools: no tool listed`);
	}
	const byName = (side) => keyedBy(tools[side], (t) => String(t?.name));
	const named = { typescript: byName("typescript"), rust: byName("rust") };
	add(group, "mcp.tools.order", { typescript: named.typescript.keys, rust: named.rust.keys });
	const toolOrder = [...named.typescript.keys, ...named.rust.keys.filter((k) => !named.typescript.map.has(k))];
	const sortedRequired = (tool) => {
		const schema = tool.inputSchema;
		if (!isObject(schema) || !Array.isArray(schema.required)) return tool;
		return { ...tool, inputSchema: { ...schema, required: [...schema.required].sort() } };
	};
	for (const name of toolOrder) {
		const x = named.typescript.map.get(name);
		const y = named.rust.map.get(name);
		if (x && y) compareJson(group, `mcp.tools[${name}]`, sortedRequired(x), sortedRequired(y), homes);
		else if (x) add(group, `mcp.tools.only.typescript[${name}]`, { typescript: x, rust: ABSENT }, homes);
		else add(group, `mcp.tools.only.rust[${name}]`, { typescript: ABSENT, rust: y }, homes);
	}
	const listParam = { typescript: cellsListParam(tools.typescript), rust: cellsListParam(tools.rust) };
	add(group, "mcp.tools.abai_cells.list_param", listParam);

	const calls = [
		["abai_status", "all", () => ({})],
		["abai_cells", "all", () => ({})],
		["abai_cells", "count_step", (side) => ({ [listParam[side]]: ["count", "step"] })],
		["abai_set", "step_5", () => ({ cell: "step", value: 5, reason: "faster" })],
		["abai_set", "step_500", () => ({ cell: "step", value: 500, reason: "probe" })],
		["abai_set", "count_1", () => ({ cell: "count", value: 1, reason: "probe" })],
		["abai_set", "nosuch_1", () => ({ cell: "nosuch", value: 1, reason: "probe" })],
		["abai_set", "label_empty", () => ({ cell: "label", value: "", reason: "probe" })],
		["abai_set", "limit_20", () => ({ cell: "limit", value: 20, reason: "probe" })],
		["abai_set", "step_2_no_reason", () => ({ cell: "step", value: 2 })],
		["abai_call", "reset_7", () => ({ capability: "reset", params: { to: 7 }, reason: "probe" })],
		["abai_call", "peek", () => ({ capability: "peek", reason: "probe" })],
		["abai_call", "reset_x", () => ({ capability: "reset", params: { to: "x" }, reason: "probe" })],
		["abai_call", "nosuch", () => ({ capability: "nosuch", reason: "probe" })],
		["abai_call", "wipe", () => ({ capability: "wipe", reason: "probe" })],
		["abai_call", "careful_3", () => ({ capability: "careful", params: { to: 3 }, reason: "probe" })],
		["abai_cells", "all_again", () => ({})],
		["abai_audit", "all", () => ({})],
		["abai_transcript", "all", () => ({})],
		["abai_prompt", "all", () => ({})],
		["abai_set", "step_fast", () => ({ cell: "step", value: "fast", reason: "probe" })],
		["abai_set", "label_65", () => ({ cell: "label", value: LETTERS_65, reason: "probe" })],
		["abai_call", "reset_null", () => ({ capability: "reset", params: null, reason: "probe" })],
		// a number written as text is read as the knob's type on both sides
		["abai_set", "step_text_9", () => ({ cell: "step", value: "9", reason: "probe" })],
		["abai_cells", "step_after_text", (side) => ({ [listParam[side]]: ["step"] })],
	];
	for (const [tool, label, argsOf] of calls) {
		const base = `mcp.call.${tool}.${label}`;
		const answers = await both("tools/call", (side) => ({ name: tool, arguments: argsOf(side) }), base);
		const out = { typescript: toolOutcome(answers.typescript), rust: toolOutcome(answers.rust) };
		add(group, `${base}.isError`, { typescript: out.typescript.isError, rust: out.rust.isError });
		const texts = { typescript: out.typescript.text, rust: out.rust.text };
		if (tool === "abai_status") compareStatus(group, base, texts, homes);
		else if (tool === "abai_prompt") comparePrompt(group, texts, homes);
		else if (tool === "abai_audit") compareAuditResult(group, `${base}.result`, texts, homes);
		else compareText(group, `${base}.result`, texts.typescript, texts.rust, homes);
	}

	const ends = {};
	await Promise.all(
		SIDE_NAMES.map(async (side) => {
			ends[side] = await clients[side].close("mcp.exit");
		}),
	);
	add(group, "mcp.exit", { typescript: ends.typescript.code, rust: ends.rust.code });
	add(group, "mcp.stderr", { typescript: lines(ends.typescript.stderr), rust: lines(ends.rust.stderr) }, homes);
	const unsolicited = { typescript: clients.typescript.unsolicited, rust: clients.rust.unsolicited };
	add(group, "mcp.unsolicited.count", { typescript: unsolicited.typescript.length, rust: unsolicited.rust.length });
	for (let i = 0; i < Math.max(unsolicited.typescript.length, unsolicited.rust.length); i++) {
		add(group, `mcp.unsolicited[${i}]`, { typescript: unsolicited.typescript[i], rust: unsolicited.rust[i] }, homes);
	}
	compareAudit(
		group,
		"mcp.audit",
		{ typescript: readAudit("typescript", group), rust: readAudit("rust", group) },
		homes,
	);
	clearAudit();
}

// ---- build

function newestUnder(path) {
	const st = statSync(path);
	if (!st.isDirectory()) return st.mtimeMs;
	let newest = 0;
	for (const entry of readdirSync(path)) {
		if (entry === "target" || entry === "node_modules" || entry.startsWith(".")) continue;
		newest = Math.max(newest, newestUnder(join(path, entry)));
	}
	return newest;
}

async function build() {
	const home = freshHome("build");
	const env = buildEnv(home);
	const ts = await start("fnm", ["exec", "--using=24", "npm", "run", "build"], {
		cwd: TS_DIR,
		env,
		input: "",
		timeoutMs: BUILD_TIMEOUT_MS,
	}).settled;
	if (ts.error || ts.timedOut || ts.signal || ts.code !== 0) {
		fail(`typescript: build: npm run build failed (${ts.error ?? ts.signal ?? (ts.timedOut ? "timeout" : `exit ${ts.code}`)})\n${`${ts.stdout}${ts.stderr}`.split("\n").slice(-20).join("\n")}`);
	}
	const rs = await start("cargo", ["build", "-p", "cross-twin", "--message-format=json"], {
		cwd: RS_DIR,
		env,
		input: "",
		timeoutMs: BUILD_TIMEOUT_MS,
	}).settled;
	if (rs.error || rs.timedOut || rs.signal || rs.code !== 0) {
		fail(`rust: build: cargo build failed (${rs.error ?? rs.signal ?? (rs.timedOut ? "timeout" : `exit ${rs.code}`)})\n${rs.stderr.split("\n").slice(-20).join("\n")}`);
	}
	let executable;
	for (const line of lines(rs.stdout)) {
		const message = parseRaw(line);
		if (message?.reason === "compiler-artifact" && message.target?.name === "cross-twin" && message.executable) {
			executable = message.executable;
		}
	}
	if (!executable || !existsSync(executable)) fail("rust: build: cargo reported no cross-twin executable");
	// the files cargo tracks by time: the Rust sources of the twin and of the crates it uses
	const sources = ["cross-twin/src", "abai-stub/src", "abai-harness/src", "abai-harness/build.rs"].map((p) =>
		join(RS_DIR, p),
	);
	const newest = Math.max(...sources.map(newestUnder));
	if (statSync(executable).mtimeMs < newest) fail(`rust: build: ${executable} is older than its sources`);
	SIDES.rust.cmd = executable;
}

// ---- known entries and verdicts

function loadKnown() {
	if (!existsSync(KNOWN_FILE)) return [];
	let known;
	try {
		known = JSON.parse(readFileSync(KNOWN_FILE, "utf8"));
	} catch (error) {
		fail(`known.json does not parse: ${error.message}`);
	}
	if (!Array.isArray(known)) fail("known.json is not an array");
	const ids = new Set();
	for (const entry of known) {
		const fields = ["id", "reason", "row", "typescript", "rust"];
		if (!isObject(entry) || !fields.every((f) => f in entry)) fail(`known.json: an entry lacks one of ${fields.join(", ")}`);
		if (typeof entry.id !== "string" || entry.id.includes("*")) fail(`known.json: ${entry.id}: ids are exact, no *`);
		if (ids.has(entry.id)) fail(`known.json: ${entry.id} is listed twice`);
		ids.add(entry.id);
	}
	return known;
}

function judge(selected, known) {
	const byId = new Map(known.map((entry) => [entry.id, entry]));
	const differs = new Set();
	for (const item of selected) {
		if (canon(item.typescript) === canon(item.rust)) {
			item.verdict = "same";
			continue;
		}
		differs.add(item.id);
		const entry = byId.get(item.id);
		if (!entry) {
			item.verdict = "NEW";
			continue;
		}
		item.reason = entry.reason;
		const moved = SIDE_NAMES.filter((side) => canon(pin(item[side])) !== canon(entry[side]));
		if (moved.length > 0) {
			item.verdict = "NEW";
			item.moved = moved;
		} else item.verdict = entry.reason === TO_SORT ? "unsorted" : "known";
	}
	const ids = new Set(selected.map((item) => item.id));
	const stale = known
		.filter((entry) => only === undefined || entry.id.startsWith(only))
		.filter((entry) => !differs.has(entry.id))
		.map((entry) => ({ ...entry, why: ids.has(entry.id) ? "no longer differs" : "no longer exists" }));
	return stale;
}

function accept(selected, known) {
	const byId = new Map(known.map((entry) => [entry.id, entry]));
	const next = [];
	const added = [];
	const updated = [];
	for (const item of selected) {
		if (item.verdict === "same") continue;
		const old = byId.get(item.id);
		const entry = {
			id: item.id,
			reason: old ? old.reason : TO_SORT,
			row: old ? old.row : "",
			typescript: pin(item.typescript),
			rust: pin(item.rust),
		};
		if (!old) added.push(item.id);
		else if (canon(old.typescript) !== canon(entry.typescript) || canon(old.rust) !== canon(entry.rust)) {
			updated.push(item.id);
		}
		next.push(entry);
	}
	const kept = new Set(next.map((entry) => entry.id));
	const removed = known.filter((entry) => !kept.has(entry.id)).map((entry) => entry.id);
	writeFileSync(KNOWN_FILE, `${JSON.stringify(next, null, "\t")}\n`);
	for (const id of added) console.log(`added ${id}`);
	for (const id of updated) console.log(`updated ${id}`);
	for (const id of removed) console.log(`removed ${id}`);
	console.log(`accept: ${added.length} added, ${updated.length} updated, ${removed.length} removed, ${next.length} entries`);
}

function cut(value) {
	const text = typeof value === "string" ? value : JSON.stringify(value);
	return text.length > 300 ? `${text.slice(0, 300)}...` : text;
}

function groupOf(id, groups) {
	return groups.filter((g) => id === g || id.startsWith(`${g}.`) || id.startsWith(`${g}[`)).sort((a, b) => b.length - a.length)[0];
}

// ---- main

let only;

async function main() {
	const args = parseArgs(process.argv.slice(2));
	only = args.only;
	if (parseRaw("7.0") !== "<number 7.0>") fail("this Node cannot read a number's source text; run it under Node 24");
	takeLock();
	RUN_TMP = realpathSync(mkdtempSync(join(tmpdir(), "abai-cross-")));
	const known = loadKnown();
	await build();
	const started = Date.now();
	const probes = [
		["entry.manifest", probeManifest],
		["entry.doctor", probeDoctor],
		["entry.exit", probeExits],
		["exercise", (g) => probeRun(g, "exercise")],
		["null", (g) => probeRun(g, "null")],
		["mcp", probeMcp],
	];
	const groups = [];
	for (const [group, probe] of probes) {
		if (only !== undefined && !(group.startsWith(only) || only.startsWith(group))) continue;
		groups.push(group);
		await probe(group);
	}
	const selected = items.filter((item) => only === undefined || item.id.startsWith(only));
	if (selected.length === 0) fail(`--only ${only} selects no item`);
	const ids = new Set();
	for (const item of selected) {
		if (ids.has(item.id)) fail(`the driver made the id ${item.id} twice`);
		ids.add(item.id);
	}
	const stale = judge(selected, known);
	const seconds = Number(((Date.now() - started) / 1000).toFixed(1));

	if (args.accept) {
		accept(selected, known);
		const after = loadKnown();
		for (const item of selected) {
			delete item.verdict;
			delete item.moved;
			delete item.reason;
		}
		const staleAfter = judge(selected, after);
		const bad = selected.filter((i) => i.verdict === "NEW" || i.verdict === "unsorted").length + staleAfter.length;
		return bad === 0 ? 0 : 1;
	}

	const count = (list, v) => list.filter((item) => item.verdict === v).length;
	const fresh = selected.filter((item) => item.verdict === "NEW");
	const unsorted = selected.filter((item) => item.verdict === "unsorted");
	if (args.json) {
		console.log(JSON.stringify({ seconds, items: selected, stale }, null, 2));
	} else {
		console.log(`cross-check: ${selected.length} items in ${seconds}s (probes only, build not counted)`);
		for (const group of groups) {
			const of = selected.filter((item) => item.group === group);
			const st = stale.filter((entry) => groupOf(entry.id, groups) === group).length;
			console.log(
				`  ${group.padEnd(16)} same ${count(of, "same")}, known ${count(of, "known")}, NEW ${count(of, "NEW")}, stale ${st}, unsorted ${count(of, "unsorted")}`,
			);
		}
		for (const item of fresh) {
			const how = item.moved ? ` (listed, but ${item.moved.join(" and ")} moved)` : "";
			console.log(`NEW ${item.id}${how}`);
			console.log(`    typescript: ${cut(item.typescript)}`);
			console.log(`    rust:       ${cut(item.rust)}`);
		}
		for (const item of unsorted) console.log(`unsorted ${item.id}`);
		for (const entry of stale) console.log(`stale ${entry.id}: ${entry.why} (${entry.reason})`);
	}
	return fresh.length === 0 && unsorted.length === 0 && stale.length === 0 ? 0 : 1;
}

for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => abort(`stopped by ${signal}`));
const deadline = setTimeout(() => abort(`not done in ${DEADLINE_MS / 1000} s`), DEADLINE_MS);
deadline.unref();

let exitCode = 2;
try {
	exitCode = await main();
} catch (error) {
	console.error(`cross-check: ${error instanceof DriverFailure ? error.message : (error?.stack ?? error)}`);
	exitCode = 2;
} finally {
	cleanup();
}
// what was printed reaches a pipe before the process goes: --json is longer than a pipe holds
// (a reader that has gone is no reason for another exit code)
process.stdout.on("error", () => process.exit(exitCode));
process.stdout.write("", () => process.exit(exitCode));
