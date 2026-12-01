// The entry's part of updating at start (abaigrammar section 4.6): which
// starts check, the handover to the harness's updater, and the second start
// after an update. The updater here is a fixture; the real one is tested in
// the harness package.
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { afterEach, expect, test } from "vitest";

const program = resolve(import.meta.dirname, "fixtures/updating-program.ts");
const updater = resolve(import.meta.dirname, "fixtures/fake-updater.ts");
const counter = resolve(import.meta.dirname, "../examples/counter/counter.ts");
const dirs: string[] = [];
afterEach(() => {
	for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

interface Scene {
	home: string;
	log: string;
	audit: string;
	run(args: string[], env?: NodeJS.ProcessEnv, script?: string): { code: number | null; out: string; err: string };
	calls(): Array<{ mode: string; script: string }>;
}

function scene(): Scene {
	const dir = mkdtempSync(join(tmpdir(), "update-entry-"));
	dirs.push(dir);
	const home = join(dir, "home");
	const log = join(dir, "updater.log");
	const audit = join(dir, "audit.jsonl");
	return {
		home,
		log,
		audit,
		run(args, env = {}, script = program) {
			const result = spawnSync(process.execPath, [script, ...args], {
				cwd: dir,
				env: {
					...process.env,
					ABAI_MODE: "",
					ABAI_HARNESS: "",
					ABAI_AUTOUPDATE: "",
					ABAI_UPDATED: "",
					ABAI_HOME: home,
					ABAI_HARNESS_MODULE: updater,
					FAKE_UPDATER_LOG: log,
					FAKE_UPDATE_STATUS: "current",
					TEST_AUDIT: audit,
					...env,
				},
				encoding: "utf8",
				timeout: 20_000,
			});
			return { code: result.status, out: result.stdout, err: result.stderr };
		},
		calls() {
			if (!existsSync(log)) return [];
			return readFileSync(log, "utf8")
				.split("\n")
				.filter((line) => line !== "")
				.map((line) => JSON.parse(line));
		},
	};
}

const started = (out: string) => out.split("\n").filter((line) => line.startsWith("started "));

test("a plain start that is due a check asks the updater once, then does its own work", () => {
	const s = scene();
	const { code, out } = s.run(["a", "b"]);
	expect(code).toBe(0);
	expect(started(out)).toHaveLength(1);
	expect(out).toContain("worked");
	expect(s.calls()).toEqual([{ mode: "start", script: program }]);
	expect(existsSync(join(s.home, "update", "updating.json"))).toBe(true);
});

test("the next start the same day does not ask again", () => {
	const s = scene();
	s.run([]);
	const { code, out } = s.run([]);
	expect(code).toBe(0);
	expect(out).toContain("worked");
	expect(s.calls()).toHaveLength(1);
});

test("after an update the same command line runs again, in the same process, and does not check again", () => {
	const s = scene();
	const { code, out, err } = s.run(["a", "b"], { FAKE_UPDATE_STATUS: "updated" });
	expect(code).toBe(0);
	const lines = started(out);
	expect(lines).toHaveLength(2);
	const first = /^started pid=(\d+) updated= args=a,b$/.exec(lines[0] as string);
	// the mark names the run: this program, this process
	const second = /^started pid=(\d+) updated=updating:(\d+) args=a,b$/.exec(lines[1] as string);
	expect(first).not.toBeNull();
	expect(second).not.toBeNull();
	// the process was replaced, not given a child
	expect(second?.[1]).toBe(first?.[1]);
	expect(second?.[2]).toBe(first?.[1]);
	expect(out.match(/worked/g)).toHaveLength(1);
	expect(err).toContain("updating: updating 0.1.0 to 0.2.0");
	expect(s.calls()).toHaveLength(1);
	const line = JSON.parse(readFileSync(s.audit, "utf8").trim());
	expect(line).toMatchObject({
		act: "update",
		name: "0.2.0",
		outcome: "ok",
		value: { from: "0.1.0", to: "0.2.0", source: "https://git.example.com/abaigrams/updating" },
	});
});

test("the entry's session, install, mcp and run check; manifest, doctor and config do not", () => {
	for (const verb of [[], ["session"], ["install"], ["mcp"], ["run"]]) {
		const s = scene();
		s.run(["abai", ...verb]);
		expect(s.calls(), verb.join(" ")).toEqual([{ mode: "start", script: program }]);
	}
	for (const verb of [["manifest"], ["doctor", "--offline"], ["config"]]) {
		const s = scene();
		s.run(["abai", ...verb]);
		expect(s.calls(), verb.join(" ")).toEqual([]);
		expect(existsSync(join(s.home, "update"))).toBe(false);
	}
});

test("an updated entry verb runs again as the same verb", () => {
	const s = scene();
	const { out } = s.run(["abai", "mcp"], { FAKE_UPDATE_STATUS: "updated" });
	expect(started(out).map((line) => line.replace(/pid=\d+ /, "").replace(/updating:\d+/, "updating:PID"))).toEqual([
		"started updated= args=abai,mcp",
		"started updated=updating:PID args=abai,mcp",
	]);
	expect(s.calls()).toHaveLength(1);
});

test("no check under ABAI_HARNESS=off or a null harness, with ABAI_AUTOUPDATE=off, or in the run an update started", () => {
	for (const env of [
		{ ABAI_HARNESS: "off" },
		{ ABAI_HARNESS: "null" },
		{ ABAI_HARNESS: "exercise" },
		{ ABAI_AUTOUPDATE: "off" },
		// the mark an update leaves for the run it starts as its child: this program, the parent's pid
		{ ABAI_UPDATED: `updating:${process.pid}` },
	]) {
		const s = scene();
		const { out } = s.run([], env);
		expect(out, JSON.stringify(env)).toContain("worked");
		expect(s.calls(), JSON.stringify(env)).toEqual([]);
		expect(existsSync(join(s.home, "update")), JSON.stringify(env)).toBe(false);
	}
});

test("a mark that names another program or another run does not stop the check", () => {
	for (const mark of [`other:${process.pid}`, "updating:1", "1"]) {
		const s = scene();
		s.run([], { ABAI_UPDATED: mark });
		expect(s.calls(), mark).toHaveLength(1);
	}
});

test("a program that declares no update never reaches the updater and makes no update directory", () => {
	const s = scene();
	const { code } = s.run(["abai", "manifest", "--json"], {}, counter);
	expect(code).toBe(0);
	s.run(["1"], {}, counter);
	expect(s.calls()).toEqual([]);
	expect(existsSync(join(s.home, "update"))).toBe(false);
});

test("a start whose updater cannot be loaded runs as it is", () => {
	const s = scene();
	const { code, out } = s.run([], { ABAI_HARNESS_MODULE: join(s.home, "no-such-module.js") });
	expect(code).toBe(0);
	expect(started(out)).toHaveLength(1);
	expect(out).toContain("worked");
});

test("abai update asks now, whatever the switch and the daily limit say, and says what it found", () => {
	const s = scene();
	s.run([]);
	const { code, out } = s.run(["abai", "update"], { ABAI_AUTOUPDATE: "off" });
	expect(code).toBe(0);
	expect(out).toContain("updating: fake current");
	expect(s.calls().map((call) => call.mode)).toEqual(["start", "now"]);
});

test("abai update --check asks for a report only, and an update it reports is exit 0", () => {
	const s = scene();
	const { code, out } = s.run(["abai", "update", "--check"], { FAKE_UPDATE_STATUS: "available" });
	expect(code).toBe(0);
	expect(out).toContain("updating: fake available");
	expect(s.calls().map((call) => call.mode)).toEqual(["check"]);
});

test("abai update does not run the program again after it updated, and exits 0", () => {
	const s = scene();
	const { code, out } = s.run(["abai", "update"], { FAKE_UPDATE_STATUS: "updated" });
	expect(code).toBe(0);
	expect(started(out)).toHaveLength(1);
	expect(out).toContain("updating: fake updated");
});

test("abai update exits non-zero when the release was refused, failed, was not reached or was not checked", () => {
	for (const status of ["refused", "failed", "offline", "skipped"]) {
		const s = scene();
		expect(s.run(["abai", "update"], { FAKE_UPDATE_STATUS: status }).code, status).toBe(1);
	}
});

test("abai update does nothing under a null harness, and refuses an argument it does not know", () => {
	const s = scene();
	const off = s.run(["abai", "update"], { ABAI_HARNESS: "off" });
	expect(off.code).toBe(1);
	expect(off.err).toContain("update does nothing under ABAI_HARNESS=off");
	expect(s.run(["abai", "update", "--force"]).code).toBe(2);
	expect(s.calls()).toEqual([]);
});

test("abai update on a program that declares no update says so and exits non-zero", () => {
	const s = scene();
	const { code, err } = s.run(["abai", "update"], {}, counter);
	expect(code).toBe(1);
	expect(err).toContain("counter declares no update source");
});
