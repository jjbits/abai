// The update gate (abaigrammar section 4.6): whether this start checks for a
// newer release. It makes no network call and loads no harness code. For a
// program that declares no `update` it is one comparison; for one that does,
// one read of a small file, and once a day one write of it.
//
// When a check is due the gate records the time itself, before the harness
// is loaded, so a start that the harness then turns away (updates off in the
// configuration, a source checkout) does not load the harness again at the
// next start.
import { mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { HarnessSelection } from "./env.ts";
import type { Manifest } from "./manifest/manifest.ts";

/** `off` turns updating at start off for one run; any other value is ignored. */
export const ENV_AUTOUPDATE = "ABAI_AUTOUPDATE";
/**
 * Set for the run an update starts, so the new release does not check again
 * at once: `<name>:<pid>`. It names the run, so a program that run starts
 * later, which inherits the variable, still checks for itself.
 */
export const ENV_UPDATED = "ABAI_UPDATED";

/** The mark for the run that replaces this process, or is its child. */
export function updatedMark(name: string): string {
	return `${name}:${process.pid}`;
}
/** The directory under the configuration directory that holds each program's check time. */
export const UPDATE_DIR = "update";
/** A program checks at most this often. */
export const UPDATE_INTERVAL_MS = 24 * 60 * 60 * 1000;

/** A program name that is safe as a file name. */
const SAFE_NAME = /^[A-Za-z0-9][A-Za-z0-9._-]*$/;

/** The configuration directory: `ABAI_HOME`, else `~/.abai`; undefined when the environment names no home. */
function homeFrom(env: NodeJS.ProcessEnv): string | undefined {
	const explicit = env.ABAI_HOME?.trim();
	if (explicit) return explicit;
	const user = env.HOME?.trim();
	return user ? join(user, ".abai") : undefined;
}

/** What the file holds, when it is a JSON object; else nothing. */
function readStamp(path: string): Record<string, unknown> {
	try {
		const value: unknown = JSON.parse(readFileSync(path, "utf8"));
		return typeof value === "object" && value !== null && !Array.isArray(value)
			? (value as Record<string, unknown>)
			: {};
	} catch {
		return {};
	}
}

/** Whether a check was found due less than a day in the past. No time, or one in the future: no. */
function dueLately(stamp: Record<string, unknown>, now: number): boolean {
	const due = typeof stamp.due === "string" ? Date.parse(stamp.due) : Number.NaN;
	return Number.isFinite(due) && due <= now && now - due < UPDATE_INTERVAL_MS;
}

/**
 * Whether a check is due at this start. When it is, the present time is
 * recorded first; when it cannot be recorded, no check is due, or every
 * start would check. The tests are the contract's, in its order.
 */
export function updateCheckDue(
	manifest: Manifest,
	harness: HarnessSelection,
	env: NodeJS.ProcessEnv,
	now: number = Date.now(),
): boolean {
	if (manifest.update === undefined) return false;
	if (harness !== "real") return false;
	if (env[ENV_AUTOUPDATE]?.trim().toLowerCase() === "off") return false;
	// the run an update started: this process, replaced, or its child
	const mark = env[ENV_UPDATED];
	if (mark === `${manifest.name}:${process.pid}` || mark === `${manifest.name}:${process.ppid}`) return false;
	const home = homeFrom(env);
	if (home === undefined || !SAFE_NAME.test(manifest.name)) return false;
	const dir = join(home, UPDATE_DIR);
	const path = join(dir, `${manifest.name}.json`);
	const stamp = readStamp(path);
	if (dueLately(stamp, now)) return false;
	const temp = `${path}.${process.pid}.tmp`;
	try {
		mkdirSync(dir, { recursive: true, mode: 0o700 });
		// what the last check left (when, and how it ended) is the harness's to keep
		writeFileSync(temp, `${JSON.stringify({ ...stamp, due: new Date(now).toISOString() })}\n`, { mode: 0o600 });
		renameSync(temp, path);
	} catch {
		try {
			unlinkSync(temp);
		} catch {
			// nothing was left
		}
		return false;
	}
	return true;
}
