import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, test } from "vitest";
import type { Manifest } from "../src/manifest/manifest.ts";
import { ENV_AUTOUPDATE, ENV_UPDATED, UPDATE_INTERVAL_MS, updateCheckDue, updatedMark } from "../src/update-gate.ts";

const dirs: string[] = [];
afterEach(() => {
	for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function home(): string {
	const dir = mkdtempSync(join(tmpdir(), "gate-home-"));
	dirs.push(dir);
	return dir;
}

const update = { source: "https://git.example.com/abaigrams/demo", keys: [`ed25519:${"A".repeat(43)}=`] };
const declared = { name: "demo", update } as unknown as Manifest;
const plain = { name: "demo" } as unknown as Manifest;
const NOW = Date.parse("2026-11-30T12:00:00Z");
const stamp = (dir: string) => join(dir, "update", "demo.json");

test("a program that declares no update is never due, and nothing is read or made", () => {
	const dir = home();
	expect(updateCheckDue(plain, "real", { ABAI_HOME: dir }, NOW)).toBe(false);
	expect(existsSync(join(dir, "update"))).toBe(false);
});

test("the first start is due and records the time; the next start is not due", () => {
	const dir = home();
	expect(updateCheckDue(declared, "real", { ABAI_HOME: dir }, NOW)).toBe(true);
	expect(JSON.parse(readFileSync(stamp(dir), "utf8"))).toEqual({ due: "2026-11-30T12:00:00.000Z" });
	expect(updateCheckDue(declared, "real", { ABAI_HOME: dir }, NOW + 1000)).toBe(false);
	expect(updateCheckDue(declared, "real", { ABAI_HOME: dir }, NOW + UPDATE_INTERVAL_MS - 1)).toBe(false);
});

test("a day later a check is due again", () => {
	const dir = home();
	updateCheckDue(declared, "real", { ABAI_HOME: dir }, NOW);
	expect(updateCheckDue(declared, "real", { ABAI_HOME: dir }, NOW + UPDATE_INTERVAL_MS)).toBe(true);
	expect(JSON.parse(readFileSync(stamp(dir), "utf8")).due).toBe(new Date(NOW + UPDATE_INTERVAL_MS).toISOString());
});

test("what the last check left in the file is kept when the time is recorded", () => {
	const dir = home();
	mkdirSync(join(dir, "update"));
	const left = {
		due: "2026-11-28T12:00:00.000Z",
		checked: "2026-11-28T12:00:01.000Z",
		latest: "0.2.0",
		result: "current",
	};
	writeFileSync(stamp(dir), JSON.stringify(left));
	expect(updateCheckDue(declared, "real", { ABAI_HOME: dir }, NOW)).toBe(true);
	expect(JSON.parse(readFileSync(stamp(dir), "utf8"))).toEqual({ ...left, due: "2026-11-30T12:00:00.000Z" });
});

test("the time the source was last asked does not count: only the time a check was found due", () => {
	const dir = home();
	mkdirSync(join(dir, "update"));
	writeFileSync(stamp(dir), JSON.stringify({ checked: new Date(NOW - 1000).toISOString() }));
	expect(updateCheckDue(declared, "real", { ABAI_HOME: dir }, NOW)).toBe(true);
});

test("the home is ~/.abai when ABAI_HOME is not set", () => {
	const dir = home();
	expect(updateCheckDue(declared, "real", { HOME: dir }, NOW)).toBe(true);
	expect(existsSync(join(dir, ".abai", "update", "demo.json"))).toBe(true);
});

test("no check under a null harness or with attach off, and no file is read or made", () => {
	for (const harness of ["off", "null", "exercise"] as const) {
		const dir = home();
		expect(updateCheckDue(declared, harness, { ABAI_HOME: dir }, NOW)).toBe(false);
		expect(existsSync(join(dir, "update"))).toBe(false);
	}
});

test("ABAI_AUTOUPDATE=off turns the check off for the run; any other value is ignored", () => {
	const dir = home();
	expect(updateCheckDue(declared, "real", { ABAI_HOME: dir, [ENV_AUTOUPDATE]: "off" }, NOW)).toBe(false);
	expect(updateCheckDue(declared, "real", { ABAI_HOME: dir, [ENV_AUTOUPDATE]: " OFF " }, NOW)).toBe(false);
	expect(existsSync(join(dir, "update"))).toBe(false);
	expect(updateCheckDue(declared, "real", { ABAI_HOME: dir, [ENV_AUTOUPDATE]: "on" }, NOW)).toBe(true);
});

test("the run an update started does not check: the mark names this program and this process, or its parent", () => {
	const dir = home();
	for (const mark of [updatedMark("demo"), `demo:${process.ppid}`]) {
		expect(updateCheckDue(declared, "real", { ABAI_HOME: dir, [ENV_UPDATED]: mark }, NOW), mark).toBe(false);
	}
	expect(existsSync(join(dir, "update"))).toBe(false);
});

test("a mark for another program or another process is not this run's: a program a run starts later checks", () => {
	for (const mark of [updatedMark("other"), "demo:1", "1", ""]) {
		const dir = home();
		expect(updateCheckDue(declared, "real", { ABAI_HOME: dir, [ENV_UPDATED]: mark }, NOW), mark).toBe(true);
	}
});

test("a time in the future, a file that is not JSON and a file with no time all mean a check is due", () => {
	for (const text of [JSON.stringify({ due: new Date(NOW + 60_000).toISOString() }), "not json", "{}", "[]", "7"]) {
		const dir = home();
		mkdirSync(join(dir, "update"));
		writeFileSync(stamp(dir), text);
		expect(updateCheckDue(declared, "real", { ABAI_HOME: dir }, NOW), text).toBe(true);
	}
});

test("when the time cannot be recorded, no check is due", () => {
	const dir = home();
	// the update directory's place is taken by a file
	writeFileSync(join(dir, "update"), "");
	expect(updateCheckDue(declared, "real", { ABAI_HOME: dir }, NOW)).toBe(false);
});

test("a name that is not a file name, and an environment with no home, are never due", () => {
	const dir = home();
	const odd = { name: "../demo", update } as unknown as Manifest;
	expect(updateCheckDue(odd, "real", { ABAI_HOME: dir }, NOW)).toBe(false);
	expect(updateCheckDue(declared, "real", {}, NOW)).toBe(false);
});
