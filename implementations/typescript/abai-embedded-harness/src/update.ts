// Updating at start (abaigrammar section 4.6).
//
// The stub's gate decides that a check is due and calls `runUpdate`. This
// module then asks the manifest's source for its releases, verifies the
// highest one against the manifest's keys, installs it over the installed
// copy with npm, and says so; the stub runs the same command line again.
// Any failure leaves the installed release where it is.
//
// The source is a Forgejo (or Gitea) repository: its releases API answers
// without a login. A release carries the `npm pack` of the program,
// `SHA256SUMS` and `SHA256SUMS.sig`.
//
// What the signature covers is the program's package, and the package
// carries its dependencies (`bundleDependencies`), the harness among them:
// npm installs it offline with an empty cache of its own, so npm adds
// nothing that was not signed. A package that names a dependency it does
// not carry is refused. (An install script of the package is the
// package's own code, and runs.)
//
// This file imports nothing of the agent or the model, so a plain run that
// reaches it loads only this and the configuration reader.
import { spawn as nodeSpawn, type SpawnOptions } from "node:child_process";
import { createHash, createPublicKey, randomBytes, verify } from "node:crypto";
import {
	accessSync,
	closeSync,
	constants,
	createReadStream,
	existsSync,
	linkSync,
	mkdirSync,
	mkdtempSync,
	openSync,
	readdirSync,
	readFileSync,
	realpathSync,
	renameSync,
	rmSync,
	statSync,
	unlinkSync,
	writeFileSync,
	writeSync,
} from "node:fs";
import { basename, dirname, join, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { createGunzip } from "node:zlib";
import type { Manifest } from "@abaigram/abai-stub";
import { abaiHome, autoupdateEnabled, readConfig } from "./config.ts";
import { ABAI_HARNESS_VERSION } from "./version.ts";

/** `off` turns updating at start off for one run. */
export const ENV_AUTOUPDATE = "ABAI_AUTOUPDATE";
/** The directory under the configuration directory that holds each program's stamp and lock. */
export const UPDATE_DIR = "update";
export const SUMS_NAME = "SHA256SUMS";
export const SIGNATURE_NAME = "SHA256SUMS.sig";

const RELEASE_MAX_BYTES = 1024 * 1024;
const SUMS_MAX_BYTES = 64 * 1024;
const SIGNATURE_MAX_BYTES = 4096;
/** The shelf's own cap on a package. */
const PACKAGE_MAX_BYTES = 200 * 1024 * 1024;
const MAX_REDIRECTS = 3;
/** A program name that is safe as a file name. */
const SAFE_NAME = /^[A-Za-z0-9][A-Za-z0-9._-]*$/;
/** The DER head of an ed25519 public key; the 32 raw bytes follow it. */
const ED25519_SPKI_HEAD = Buffer.from("302a300506032b6570032100", "hex");
const SIGNATURE_TEXT = /^[A-Za-z0-9+/]{86}==$/;
/** A line of `SHA256SUMS`: the hash, two spaces, a file name with no path. */
const SUMS_LINE = /^([0-9a-f]{64}) {2}([^/\\]+)$/;
/** A version in its one spelling: three numbers with no leading zero, and at most a pre-release suffix. */
const VERSION_TEXT = /^v?(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z.-]+))?$/;
/** How many releases are asked for: the newest ones, of which the highest version counts. */
const RELEASES_ASKED = 50;
/** The largest package.json read out of a package. */
const PACKED_MANIFEST_MAX_BYTES = 1024 * 1024;
/** How long npm has to end after it was asked to, before it is killed. */
const INSTALL_KILL_GRACE_MS = 5_000;

/** How long each part may take. */
export interface UpdateTimeouts {
	/** Asking the source for its latest release, at a start. */
	checkMs: number;
	/** The same, when the person asked with `abai update`. */
	askedCheckMs: number;
	/** Downloading the three files. */
	downloadMs: number;
	/** npm's install. */
	installMs: number;
	/** A lock older than this was left by a start that died. */
	lockStaleMs: number;
}

export const DEFAULT_UPDATE_TIMEOUTS: UpdateTimeouts = {
	checkMs: 3_000,
	askedCheckMs: 15_000,
	downloadMs: 120_000,
	installMs: 300_000,
	lockStaleMs: 15 * 60_000,
};

/** What `runUpdate` needs of a spawned npm. */
export interface InstallChild {
	pid?: number | undefined;
	stderr?: NodeJS.ReadableStream | null;
	once(event: "exit", listener: (code: number | null, signal: NodeJS.Signals | null) => void): this;
	once(event: "error", listener: (error: Error) => void): this;
	kill(signal?: NodeJS.Signals): boolean;
}

export type InstallSpawn = (command: string, args: string[], options: SpawnOptions) => InstallChild;

/**
 * `start`: the gate found a check due. `now`: the person ran `abai update`,
 * so the switches and the daily limit do not apply. `check`: `abai update
 * --check`, which reports and installs nothing.
 */
export type UpdateMode = "start" | "now" | "check";

/** One audit line, as the stub writes it (`act: update`, the release's version as the name). */
export interface UpdateAudit {
	/** The release's version. */
	version: string;
	/** `ok` installed; `error` refused; `failed` could not be downloaded or installed. */
	outcome: "ok" | "error" | "failed";
	/** The installed version. */
	from: string;
	source: string;
	error?: string;
}

export interface UpdateRequest {
	manifest: Manifest;
	/** The script this process was started with (`process.argv[1]`). */
	script: string;
	env: NodeJS.ProcessEnv;
	mode: UpdateMode;
	/** One line to the person, on standard error. */
	say(line: string): void;
	audit?(entry: UpdateAudit): void;
	/** This updater's own file; default: this module. It must belong to the installed copy it updates. */
	self?: string;
	fetch?: typeof fetch;
	spawn?: InstallSpawn;
	now?: () => number;
	timeouts?: Partial<UpdateTimeouts>;
}

export type UpdateResult =
	/** Nothing was asked of the source. */
	| { status: "skipped"; reason: string }
	/** The source did not answer. */
	| { status: "offline"; installed: string; reason: string }
	/** Nothing newer is published; `latest` is absent when the source has no release. */
	| { status: "current"; installed: string; latest?: string }
	/** `check` only: a newer release is published. */
	| { status: "available"; installed: string; latest: string }
	| { status: "updated"; from: string; to: string }
	/** The release is not one to install: unsigned, a signature or a hash that does not verify. */
	| { status: "refused"; installed: string; latest: string; reason: string }
	/** The release could not be downloaded or installed. */
	| { status: "failed"; installed: string; latest: string; reason: string };

/**
 * What is kept between a program's starts. `due` is the gate's: when a
 * check was last found due. The rest is this module's: when the source was
 * last asked, and how that ended.
 */
export interface UpdateStamp {
	due?: string;
	/** When the source was last asked, ISO 8601. */
	checked?: string;
	/** The highest version the source named then. */
	latest?: string;
	/** How that check ended: an `UpdateResult` status. */
	result?: string;
}

function errorMessage(error: unknown): string {
	return error instanceof Error ? error.message : String(error);
}

// ---------------------------------------------------------------- versions

interface Version {
	core: [number, number, number];
	pre: string | undefined;
	/** As written, without a leading `v`. */
	text: string;
}

export function parseVersion(text: string): Version | undefined {
	const match = VERSION_TEXT.exec(text);
	if (match === null) return undefined;
	const core: [number, number, number] = [Number(match[1]), Number(match[2]), Number(match[3])];
	if (!core.every((part) => Number.isSafeInteger(part))) return undefined;
	return { core, pre: match[4], text: match[0].replace(/^v/, "") };
}

/**
 * Whether a release replaces the installed version: its numbers are higher,
 * or they are equal and the installed one is a pre-release. A release that
 * is itself a pre-release never does.
 */
export function replaces(release: Version, installed: Version): boolean {
	if (release.pre !== undefined) return false;
	for (let i = 0; i < 3; i++) {
		const a = release.core[i] as number;
		const b = installed.core[i] as number;
		if (a !== b) return a > b;
	}
	return installed.pre !== undefined;
}

// ---------------------------------------------------------- the installed copy

export interface InstalledCopy {
	/** The package's directory, links resolved. */
	root: string;
	/** npm's prefix: the package is `<prefix>/lib/node_modules/<name>`. */
	prefix: string;
	/** The package's name. */
	name: string;
	version: string;
}

/**
 * The installed copy a script belongs to, or why it is not one. Only a
 * package of a global npm install is: `<prefix>/lib/node_modules/<name>`
 * with `<prefix>/bin` beside it. A source checkout, and a package that is
 * some project's dependency, are never replaced.
 */
export function installedCopy(script: string): InstalledCopy | string {
	let dir: string;
	try {
		dir = dirname(realpathSync(script));
	} catch {
		return "the program's own file was not found";
	}
	while (!existsSync(join(dir, "package.json"))) {
		const parent = dirname(dir);
		if (parent === dir) return "the program has no package.json";
		dir = parent;
	}
	let pkg: unknown;
	try {
		pkg = JSON.parse(readFileSync(join(dir, "package.json"), "utf8"));
	} catch {
		return "the program's package.json is not valid JSON";
	}
	const record = typeof pkg === "object" && pkg !== null ? (pkg as Record<string, unknown>) : {};
	if (typeof record.name !== "string" || typeof record.version !== "string") {
		return "the program's package.json has no name or version";
	}
	let modules = dirname(dir);
	if (basename(modules).startsWith("@")) modules = dirname(modules);
	const lib = dirname(modules);
	const prefix = dirname(lib);
	if (basename(modules) !== "node_modules" || basename(lib) !== "lib" || !linkedFrom(join(prefix, "bin"), dir)) {
		return "this copy is not a global npm install";
	}
	return { root: dir, prefix, name: record.name, version: record.version };
}

/** Whether a command in the prefix's `bin` is a link into the package: what npm's global install leaves. */
function linkedFrom(bin: string, root: string): boolean {
	let names: string[];
	try {
		names = readdirSync(bin);
	} catch {
		return false;
	}
	for (const name of names) {
		try {
			if (realpathSync(join(bin, name)).startsWith(root + sep)) return true;
		} catch {
			// a dangling link is not one into the package
		}
	}
	return false;
}

/** Whether this user can replace the copy: npm writes the package's directory, the one above it and the prefix's `bin`. */
function writable(copy: InstalledCopy): boolean {
	try {
		for (const dir of [copy.root, dirname(copy.root), join(copy.prefix, "bin")]) {
			accessSync(dir, constants.W_OK);
		}
		return true;
	} catch {
		return false;
	}
}

/** The file name `npm pack` gives a package at a version. */
export function packName(name: string, version: string): string {
	return `${name.replace(/^@/, "").replace("/", "-")}-${version}.tgz`;
}

// ------------------------------------------------------------------ the source

interface Source {
	origin: string;
	/** The newest published releases, as the API lists them. */
	releases: string;
}

/** The manifest's `source` as a repository of a Forgejo: `<base>/<owner>/<repo>`. */
export function parseSource(source: string): Source | string {
	let url: URL;
	try {
		url = new URL(source);
	} catch {
		return "update.source is not an address";
	}
	const loopback = ["127.0.0.1", "localhost", "[::1]"].includes(url.hostname);
	if (url.protocol !== "https:" && !(url.protocol === "http:" && loopback)) {
		return "update.source must be https";
	}
	if (url.username !== "" || url.password !== "" || url.search !== "" || url.hash !== "") {
		return "update.source must be a plain address";
	}
	const segments = url.pathname.split("/").filter((segment) => segment !== "");
	if (segments.length < 2) return "update.source must name a repository: <owner>/<name>";
	const [owner, repo] = segments.slice(-2) as [string, string];
	const base = segments
		.slice(0, -2)
		.map((segment) => `/${segment}`)
		.join("");
	return {
		origin: url.origin,
		releases: `${url.origin}${base}/api/v1/repos/${owner}/${repo}/releases?draft=false&pre-release=false&limit=${RELEASES_ASKED}`,
	};
}

/** A GET that stays on the source's origin: a redirect elsewhere is an error, not followed. */
async function get(fetchFn: typeof fetch, address: string, origin: string, signal: AbortSignal): Promise<Response> {
	let url = new URL(address);
	for (let hop = 0; ; hop++) {
		if (url.origin !== origin) throw new Error(`${url.origin} is not the source's origin`);
		const response = await fetchFn(url, {
			redirect: "manual",
			signal,
			headers: {
				accept: "application/json, application/octet-stream",
				"user-agent": `abai-update/${ABAI_HARNESS_VERSION}`,
			},
		});
		const location = response.status >= 300 && response.status < 400 ? response.headers.get("location") : null;
		if (location === null) return response;
		await response.body?.cancel();
		if (hop >= MAX_REDIRECTS) throw new Error("too many redirects");
		url = new URL(location, url);
	}
}

/** A response's body, refused past `max` bytes; `sink` is given each chunk as it arrives. */
async function drain(response: Response, max: number, sink: (chunk: Uint8Array) => void): Promise<void> {
	if (response.body === null) return;
	const reader = response.body.getReader();
	let size = 0;
	while (true) {
		const { done, value } = await reader.read();
		if (done) return;
		size += value.byteLength;
		if (size > max) {
			await reader.cancel();
			throw new Error(`larger than ${max} bytes`);
		}
		sink(value);
	}
}

async function download(
	fetchFn: typeof fetch,
	address: string,
	origin: string,
	max: number,
	signal: AbortSignal,
): Promise<Buffer> {
	const response = await get(fetchFn, address, origin, signal);
	if (!response.ok) {
		await response.body?.cancel();
		throw new Error(`status ${response.status}`);
	}
	const chunks: Uint8Array[] = [];
	await drain(response, max, (chunk) => chunks.push(chunk));
	return Buffer.concat(chunks);
}

/** Download to a file; resolves to the sha256 of what was written, in hex. */
async function downloadTo(
	fetchFn: typeof fetch,
	address: string,
	origin: string,
	path: string,
	signal: AbortSignal,
): Promise<string> {
	const response = await get(fetchFn, address, origin, signal);
	if (!response.ok) {
		await response.body?.cancel();
		throw new Error(`status ${response.status}`);
	}
	const hash = createHash("sha256");
	const file = openSync(path, "wx", 0o600);
	try {
		await drain(response, PACKAGE_MAX_BYTES, (chunk) => {
			hash.update(chunk);
			// all of the chunk: the file npm installs is the bytes that were hashed
			for (let written = 0; written < chunk.byteLength; ) {
				written += writeSync(file, chunk, written, chunk.byteLength - written);
			}
		});
	} finally {
		closeSync(file);
	}
	return hash.digest("hex");
}

interface Asset {
	name: string;
	url: string;
}

interface Release {
	version: Version;
	assets: Asset[];
}

/** One release of the API's list, or undefined when it is not one an update may install. */
function parseRelease(body: unknown): Release | undefined {
	if (typeof body !== "object" || body === null) return undefined;
	const record = body as Record<string, unknown>;
	if (record.draft === true || record.prerelease === true || typeof record.tag_name !== "string") return undefined;
	const version = parseVersion(record.tag_name);
	if (version === undefined || version.pre !== undefined) return undefined;
	const assets: Asset[] = [];
	for (const item of Array.isArray(record.assets) ? record.assets : []) {
		if (typeof item !== "object" || item === null) continue;
		const { name, browser_download_url: url } = item as Record<string, unknown>;
		if (typeof name === "string" && typeof url === "string") assets.push({ name, url });
	}
	return { version, assets };
}

function compare(a: Version, b: Version): number {
	for (let i = 0; i < 3; i++) {
		const difference = (a.core[i] as number) - (b.core[i] as number);
		if (difference !== 0) return difference;
	}
	return 0;
}

/** The release with the highest version in the API's list; undefined when it lists none an update may install. */
function highestRelease(body: unknown): Release | undefined {
	if (!Array.isArray(body)) throw new Error("the answer is not a list of releases");
	let highest: Release | undefined;
	for (const item of body) {
		const release = parseRelease(item);
		if (release !== undefined && (highest === undefined || compare(release.version, highest.version) > 0)) {
			highest = release;
		}
	}
	return highest;
}

// ------------------------------------------------------------- the package's own word

/** What a package holds of itself: its `package.json`, and the dependencies it carries inside. */
export interface PackedPackage {
	manifest: Record<string, unknown>;
	/** The names under `package/node_modules/` that have a `package.json`. */
	modules: Set<string>;
}

const PACKED_MODULE = /^package\/node_modules\/((?:@[^/]+\/)?[^/]+)\/package\.json$/;

/**
 * Read an `npm pack` file: its `package.json` and, when `whole`, which
 * packages it carries under `node_modules`. undefined when the file is not
 * such a package. Without `whole` the reading stops at `package.json`.
 */
async function readPacked(file: string, whole: boolean): Promise<PackedPackage | undefined> {
	const stream = createReadStream(file).pipe(createGunzip());
	let pending: Buffer = Buffer.alloc(0);
	/** Bytes of the current entry still to pass over, padding included. */
	let skip = 0;
	/** The size of package.json, once its header was read. */
	let wanted: number | undefined;
	let manifest: Record<string, unknown> | undefined;
	const modules = new Set<string>();
	const found = (): PackedPackage | undefined => (manifest === undefined ? undefined : { manifest, modules });
	try {
		for await (const chunk of stream) {
			pending = pending.length === 0 ? (chunk as Buffer) : Buffer.concat([pending, chunk as Buffer]);
			while (true) {
				if (skip > 0) {
					const passed = Math.min(skip, pending.length);
					pending = pending.subarray(passed);
					skip -= passed;
					if (skip > 0) break;
				}
				if (wanted !== undefined) {
					if (pending.length < wanted) break;
					const value: unknown = JSON.parse(pending.subarray(0, wanted).toString("utf8"));
					if (typeof value !== "object" || value === null || Array.isArray(value)) return undefined;
					manifest = value as Record<string, unknown>;
					if (!whole) return found();
					skip = Math.ceil(wanted / 512) * 512;
					wanted = undefined;
					continue;
				}
				if (pending.length < 512) break;
				const header = pending.subarray(0, 512);
				pending = pending.subarray(512);
				if (header.every((byte) => byte === 0)) return found(); // the end of the archive
				const text = (from: number, length: number): string => {
					const field = header.subarray(from, from + length);
					const end = field.indexOf(0);
					return field.subarray(0, end === -1 ? length : end).toString("utf8");
				};
				const size = Number.parseInt(text(124, 12).trim() || "0", 8);
				if (!Number.isSafeInteger(size) || size < 0) return undefined;
				const prefix = text(345, 155);
				const name = prefix === "" ? text(0, 100) : `${prefix}/${text(0, 100)}`;
				const type = text(156, 1);
				const plain = type === "0" || type === "";
				if (name === "package/package.json" && plain) {
					// a second one: what this read is not what npm would unpack last
					if (manifest !== undefined || size > PACKED_MANIFEST_MAX_BYTES) return undefined;
					wanted = size;
					continue;
				}
				const module = plain ? PACKED_MODULE.exec(name) : null;
				if (module !== null) modules.add(module[1] as string);
				skip = Math.ceil(size / 512) * 512;
			}
		}
		return found();
	} catch {
		return undefined;
	} finally {
		stream.destroy();
	}
}

/**
 * The `package.json` inside an `npm pack` file: what the package says it
 * is, read before anything is installed. undefined when the file is not
 * such a package.
 */
export async function packedManifest(file: string): Promise<Record<string, unknown> | undefined> {
	return (await readPacked(file, false))?.manifest;
}

/**
 * The dependencies a package names and does not carry inside itself. A
 * release is installed with no request to a registry and no use of npm's
 * cache, so that what runs is what was signed: every dependency must be in
 * the package. npm takes a dependency from the package only when
 * `bundleDependencies` names it (`true` names every one of `dependencies`),
 * and resolves any other itself; so each name of `dependencies`,
 * `optionalDependencies` and `peerDependencies` must be named there and
 * have its directory in the package. undefined when the package.json is not
 * one this can read.
 */
export function unbundled(packed: PackedPackage): string[] | undefined {
	const names = (value: unknown): string[] | undefined => {
		if (value === undefined) return [];
		if (typeof value !== "object" || value === null || Array.isArray(value)) return undefined;
		return Object.keys(value);
	};
	const { manifest } = packed;
	const dependencies = names(manifest.dependencies);
	const optional = names(manifest.optionalDependencies);
	const peer = names(manifest.peerDependencies);
	if (dependencies === undefined || optional === undefined || peer === undefined) return undefined;
	const declared = manifest.bundleDependencies ?? manifest.bundledDependencies;
	let bundled: Set<string>;
	if (declared === true) bundled = new Set(dependencies);
	else if (Array.isArray(declared) && declared.every((name) => typeof name === "string")) {
		bundled = new Set(declared as string[]);
	} else if (declared === undefined || declared === false) bundled = new Set();
	else return undefined;
	const wanted = [...new Set([...dependencies, ...optional, ...peer])];
	return wanted.filter((name) => !bundled.has(name) || !packed.modules.has(name));
}

/**
 * Why an `npm pack` file is not a release an installed copy would take: it
 * is not such a package, or it does not carry its dependencies. undefined
 * when it is one. `abaikit sign` asks before it signs.
 */
export async function packageProblem(file: string): Promise<string | undefined> {
	const packed = await readPacked(file, true);
	if (packed === undefined) return "it is not an npm package";
	const missing = unbundled(packed);
	if (missing === undefined) return "its package.json is not one npm reads";
	if (missing.length > 0) {
		return `it does not carry its dependencies (${missing.join(", ")}): package.json needs "bundleDependencies": true, and npm pack a complete node_modules`;
	}
	return undefined;
}

// ------------------------------------------------------------- verification

/** Whether `signature` is a signature of `message` by one of the manifest's keys. */
export function signedByOne(keys: readonly string[], message: Buffer, signature: Buffer): boolean {
	for (const key of keys) {
		if (!key.startsWith("ed25519:")) continue;
		const raw = Buffer.from(key.slice("ed25519:".length), "base64");
		if (raw.length !== 32) continue;
		try {
			const publicKey = createPublicKey({
				key: Buffer.concat([ED25519_SPKI_HEAD, raw]),
				format: "der",
				type: "spki",
			});
			if (verify(null, message, publicKey, signature)) return true;
		} catch {
			// not a key this build can read: the next one may be
		}
	}
	return false;
}

/**
 * Whether `SHA256SUMS.sig` holds a signature of `message` by one of the
 * keys: one signature a line, so a release can carry the old key's and the
 * new key's while keys change. A line that is not a signature is passed over.
 */
export function signatureVerifies(keys: readonly string[], message: Buffer, signatures: string): boolean {
	for (const line of signatures.split("\n")) {
		const text = line.trim();
		if (SIGNATURE_TEXT.test(text) && signedByOne(keys, message, Buffer.from(text, "base64"))) return true;
	}
	return false;
}

/** The hash the one line of `SHA256SUMS` naming a file gives it; undefined when no line names it, or more than one. */
export function sumOf(sums: string, name: string): string | undefined {
	const hashes: string[] = [];
	for (const line of sums.split("\n")) {
		const match = SUMS_LINE.exec(line.replace(/\r$/, ""));
		if (match !== null && match[2] === name) hashes.push(match[1] as string);
	}
	return hashes.length === 1 ? hashes[0] : undefined;
}

// ------------------------------------------------------- the stamp and the lock

function updateDir(home: string): string {
	const dir = join(home, UPDATE_DIR);
	mkdirSync(dir, { recursive: true, mode: 0o700 });
	return dir;
}

export function stampPath(home: string, name: string): string {
	return join(home, UPDATE_DIR, `${name}.json`);
}

export function readStamp(home: string, name: string): UpdateStamp | undefined {
	try {
		const value: unknown = JSON.parse(readFileSync(stampPath(home, name), "utf8"));
		if (typeof value !== "object" || value === null || Array.isArray(value)) return undefined;
		const record = value as Record<string, unknown>;
		const stamp: UpdateStamp = {};
		for (const key of ["due", "checked", "latest", "result"] as const) {
			const field = record[key];
			if (typeof field === "string") stamp[key] = field;
		}
		return stamp;
	} catch {
		return undefined;
	}
}

/** Change fields of the stamp, keeping the others. Never throws: a stamp that cannot be written is not worth a failed update. */
function writeStamp(home: string, name: string, change: UpdateStamp): void {
	let temp: string | undefined;
	try {
		const path = join(updateDir(home), `${name}.json`);
		temp = `${path}.${process.pid}.tmp`;
		writeFileSync(temp, `${JSON.stringify({ ...(readStamp(home, name) ?? {}), ...change })}\n`, { mode: 0o600 });
		renameSync(temp, path);
	} catch {
		try {
			if (temp !== undefined) unlinkSync(temp);
		} catch {
			// nothing was left
		}
	}
}

/**
 * Take the program's update lock without waiting; undefined when another
 * start holds it. A lock a dead start left is taken away by one start only:
 * the rename is the one step two starts cannot both make.
 */
function takeLock(home: string, name: string, staleMs: number, now: number): (() => void) | undefined {
	const path = join(updateDir(home), `${name}.lock`);
	const mine = `${process.pid}.${randomBytes(8).toString("hex")}`;
	const make = (): boolean => {
		try {
			writeFileSync(path, mine, { flag: "wx", mode: 0o600 });
			return true;
		} catch (error) {
			if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error;
			return false;
		}
	};
	if (!make()) {
		const aside = `${path}.${mine}`;
		try {
			if (now - statSync(path).mtimeMs <= staleMs) return undefined;
			renameSync(path, aside);
		} catch {
			return undefined; // another start took it, or took it away
		}
		try {
			// what was renamed is the old lock, unless a start replaced it in between: that one is put back
			if (now - statSync(aside).mtimeMs <= staleMs) {
				// a link, not a rename: it does not go over a lock a third start made meanwhile
				try {
					linkSync(aside, path);
				} catch {
					// that start holds the lock now
				}
				unlinkSync(aside);
				return undefined;
			}
			unlinkSync(aside);
		} catch {
			return undefined;
		}
		if (!make()) return undefined;
	}
	return () => {
		try {
			if (readFileSync(path, "utf8") === mine) unlinkSync(path);
		} catch {
			// released already
		}
	};
}

/** The scratch directory of an update, and the pattern of one a killed start left behind. */
function scratchPrefix(name: string): string {
	return `${name}.scratch-`;
}

function removeOldScratch(home: string, name: string): void {
	try {
		const dir = updateDir(home);
		const prefix = scratchPrefix(name);
		for (const entry of readdirSync(dir)) {
			if (entry.startsWith(prefix) && /^[A-Za-z0-9]{6}$/.test(entry.slice(prefix.length))) {
				rmSync(join(dir, entry), { recursive: true, force: true });
			}
		}
	} catch {
		// nothing to remove
	}
}

// ------------------------------------------------------------------ the install

/** The npm beside this node, which owns the prefix this node's packages are in; else the one on the PATH. */
function npmCommand(): string {
	const beside = join(dirname(process.execPath), "npm");
	return existsSync(beside) ? beside : "npm";
}

/** Run npm's global install of a package file into a prefix; resolves to why it failed, or undefined. */
function npmInstall(
	spawnFn: InstallSpawn,
	prefix: string,
	file: string,
	cache: string,
	env: NodeJS.ProcessEnv,
	timeoutMs: number,
): Promise<string | undefined> {
	return new Promise((resolve) => {
		let child: InstallChild;
		try {
			// npm's own output never reaches this process's standard output, which may be an MCP client's;
			// a group of its own, so that ending npm ends the scripts it started
			child = spawnFn(
				npmCommand(),
				// offline, and with a cache of its own that is empty: npm asks no registry and cannot
				// take from the machine's cache what the package does not carry
				[
					"install",
					"-g",
					"--prefix",
					prefix,
					"--offline",
					"--cache",
					cache,
					"--no-fund",
					"--no-audit",
					"--loglevel=error",
					file,
				],
				{ stdio: ["ignore", "ignore", "pipe"], env, detached: true },
			);
		} catch (error) {
			resolve(`npm could not be started: ${errorMessage(error)}`);
			return;
		}
		let tail = "";
		child.stderr?.on("data", (chunk: Buffer | string) => {
			tail = (tail + chunk.toString()).slice(-1000);
		});
		const end = (signal: NodeJS.Signals): void => {
			try {
				if (child.pid !== undefined) process.kill(-child.pid, signal);
				else child.kill(signal);
			} catch {
				child.kill(signal);
			}
		};
		let timedOut = false;
		let killer: NodeJS.Timeout | undefined;
		// asked to end first, so npm can put the old package back; killed only when it does not
		const timer = setTimeout(() => {
			timedOut = true;
			end("SIGTERM");
			killer = setTimeout(() => end("SIGKILL"), INSTALL_KILL_GRACE_MS);
		}, timeoutMs);
		const settle = (answer: string | undefined): void => {
			clearTimeout(timer);
			clearTimeout(killer);
			resolve(answer);
		};
		child.once("error", (error) => settle(`npm could not be started: ${errorMessage(error)}`));
		child.once("exit", (code, signal) => {
			if (code === 0) settle(undefined);
			else if (timedOut) settle(`npm install took longer than ${timeoutMs} ms`);
			else {
				const last = tail.trim().split("\n").pop() ?? "";
				settle(`npm install failed (${code === null ? signal : `exit ${code}`})${last === "" ? "" : `: ${last}`}`);
			}
		});
	});
}

// -------------------------------------------------------------------- the update

/**
 * Look for a newer release of the program and, unless the mode is `check`,
 * install it. Never throws: what happened is the result.
 */
export async function runUpdate(request: UpdateRequest): Promise<UpdateResult> {
	try {
		return await update(request);
	} catch (error) {
		return { status: "skipped", reason: errorMessage(error) };
	}
}

async function update(request: UpdateRequest): Promise<UpdateResult> {
	const { manifest, env, mode } = request;
	const fetchFn = request.fetch ?? fetch;
	const now = request.now ?? Date.now;
	const timeouts = { ...DEFAULT_UPDATE_TIMEOUTS, ...(request.timeouts ?? {}) };
	const name = manifest.name;
	const declared = manifest.update;
	if (declared === undefined) return { status: "skipped", reason: `${name} declares no update source` };
	if (!SAFE_NAME.test(name)) return { status: "skipped", reason: `${name} is not a name an update can use` };
	const source = parseSource(declared.source);
	if (typeof source === "string") return { status: "skipped", reason: source };
	const home = abaiHome(env);

	// 1. the switch, the installed copy, the lock
	if (mode === "start") {
		if (env[ENV_AUTOUPDATE]?.trim().toLowerCase() === "off") {
			return { status: "skipped", reason: `${ENV_AUTOUPDATE}=off` };
		}
		// a configuration that cannot be read does not say the person left updates on
		if (!autoupdateEnabled(readConfig(home))) return { status: "skipped", reason: "autoupdate is off" };
	}
	const copy = installedCopy(request.script);
	if (typeof copy === "string") return { status: "skipped", reason: copy };
	const installed = parseVersion(copy.version);
	if (installed === undefined) {
		return { status: "skipped", reason: `the installed version ${copy.version} is not a version` };
	}
	// the updater is the one that came with the copy, never one found elsewhere on the machine
	let self: string;
	try {
		self = realpathSync(request.self ?? fileURLToPath(import.meta.url));
	} catch {
		self = "";
	}
	if (!self.startsWith(copy.root + sep)) {
		return { status: "skipped", reason: "the updater is not the one this copy came with" };
	}
	if (mode !== "check" && !writable(copy)) {
		return { status: "skipped", reason: "this copy cannot be written by this user" };
	}

	// `check` installs nothing, so it neither waits on another start nor moves the daily limit
	const release = mode === "check" ? () => {} : takeLock(home, name, timeouts.lockStaleMs, now());
	if (release === undefined) return { status: "skipped", reason: `another start of ${name} is updating` };
	const checked = new Date(now()).toISOString();
	const finish = (result: UpdateResult): UpdateResult => {
		if (mode !== "check") {
			const latest = result.status === "updated" ? result.to : "latest" in result ? result.latest : undefined;
			writeStamp(home, name, { checked, ...(latest === undefined ? {} : { latest }), result: result.status });
		}
		return result;
	};
	let scratch: string | undefined;
	try {
		if (mode !== "check") {
			// asked by the person: the next check by itself is a day from now, as after any check
			if (mode === "now") writeStamp(home, name, { due: checked });
			removeOldScratch(home, name);
		}

		// 2. the highest published release
		let found: Release | undefined;
		try {
			const signal = AbortSignal.timeout(mode === "start" ? timeouts.checkMs : timeouts.askedCheckMs);
			const response = await get(fetchFn, source.releases, source.origin, signal);
			if (!response.ok) {
				await response.body?.cancel();
				throw new Error(
					response.status === 404 ? `${declared.source} is not a repository there` : `status ${response.status}`,
				);
			}
			const chunks: Uint8Array[] = [];
			await drain(response, RELEASE_MAX_BYTES, (chunk) => chunks.push(chunk));
			found = highestRelease(JSON.parse(Buffer.concat(chunks).toString("utf8")));
		} catch (error) {
			return finish({ status: "offline", installed: installed.text, reason: errorMessage(error) });
		}

		// 3. only a higher version
		if (found === undefined) return finish({ status: "current", installed: installed.text });
		const latest = found.version.text;
		if (!replaces(found.version, installed)) {
			return finish({ status: "current", installed: installed.text, latest });
		}
		if (mode === "check") return { status: "available", installed: installed.text, latest };

		const audit = (outcome: UpdateAudit["outcome"], error?: string): void => {
			request.audit?.({
				version: latest,
				outcome,
				from: installed.text,
				source: declared.source,
				...(error === undefined ? {} : { error }),
			});
		};
		const refused = (reason: string): UpdateResult => {
			audit("error", reason);
			request.say(`${name}: release ${latest} was not installed: ${reason}`);
			return finish({ status: "refused", installed: installed.text, latest, reason });
		};
		const failed = (reason: string): UpdateResult => {
			audit("failed", reason);
			request.say(`${name}: the update to ${latest} failed: ${reason}`);
			return finish({ status: "failed", installed: installed.text, latest, reason });
		};

		// 4. the package's name is worked out here, never taken from the source
		const packageName = packName(copy.name, latest);
		const wanted = [SUMS_NAME, SIGNATURE_NAME, packageName].map((asset) =>
			found.assets.filter((candidate) => candidate.name === asset),
		);
		const [sumsAssets, signatureAssets, packageAssets] = wanted as [Asset[], Asset[], Asset[]];
		if (sumsAssets.length !== 1 || signatureAssets.length !== 1) return refused("it is not signed");
		if (packageAssets.length !== 1) return refused(`it has no ${packageName}`);
		const assets = [sumsAssets[0], signatureAssets[0], packageAssets[0]] as [Asset, Asset, Asset];
		for (const asset of assets) {
			let origin: string;
			try {
				origin = new URL(asset.url).origin;
			} catch {
				origin = "";
			}
			if (origin !== source.origin) return refused(`${asset.name} is not on ${source.origin}`);
		}

		// 5. the two small files first: a release that is not signed for this package costs no large download
		const signal = AbortSignal.timeout(timeouts.downloadMs);
		let sums: Buffer;
		let signatures: string;
		try {
			sums = await download(fetchFn, assets[0].url, source.origin, SUMS_MAX_BYTES, signal);
			signatures = (await download(fetchFn, assets[1].url, source.origin, SIGNATURE_MAX_BYTES, signal)).toString(
				"utf8",
			);
		} catch (error) {
			return failed(`it could not be downloaded (${errorMessage(error)})`);
		}
		if (!signatureVerifies(declared.keys, sums, signatures)) return refused("its signature does not verify");
		const expected = sumOf(sums.toString("utf8"), packageName);
		if (expected === undefined) return refused(`${SUMS_NAME} does not name ${packageName} once`);

		// 6. the package: its hash, then what it says it is
		scratch = mkdtempSync(join(updateDir(home), scratchPrefix(name)));
		const file = join(scratch, packageName);
		let digest: string;
		try {
			digest = await downloadTo(fetchFn, assets[2].url, source.origin, file, signal);
		} catch (error) {
			return failed(`it could not be downloaded (${errorMessage(error)})`);
		}
		if (expected !== digest) return refused(`the hash of ${packageName} does not match`);
		const packed = await readPacked(file, true);
		const said = packed?.manifest;
		const packedVersion = typeof said?.version === "string" ? parseVersion(said.version) : undefined;
		if (packed === undefined || said?.name !== copy.name || packedVersion?.text !== latest) {
			return refused(`${packageName} is not ${copy.name} ${latest}`);
		}
		const missing = unbundled(packed);
		if (missing === undefined) return refused(`${packageName} has a package.json npm would not read`);
		if (missing.length > 0) {
			return refused(`${packageName} does not carry its dependencies (${missing.join(", ")})`);
		}

		// 7. the install, then the installed version read back
		request.say(`${name}: updating ${installed.text} to ${latest} from ${source.origin}`);
		const problem = await npmInstall(
			request.spawn ?? nodeSpawn,
			copy.prefix,
			file,
			join(scratch, "npm-cache"),
			env,
			timeouts.installMs,
		);
		if (problem !== undefined) return failed(problem);
		const after = installedCopy(request.script);
		if (typeof after === "string" || parseVersion(after.version)?.text !== latest) {
			return failed(
				`npm finished, and the installed version is ${typeof after === "string" ? "unknown" : after.version}`,
			);
		}

		// 8. the record
		audit("ok");
		request.say(`${name}: updated to ${latest}`);
		return finish({ status: "updated", from: installed.text, to: latest });
	} finally {
		if (scratch !== undefined) rmSync(scratch, { recursive: true, force: true });
		release();
	}
}

/** What `abai update` prints for a result. */
export function describeUpdate(name: string, result: UpdateResult): string {
	switch (result.status) {
		case "skipped":
			return `${name}: not checked: ${result.reason}`;
		case "offline":
			return `${name}: the source did not answer (${result.reason}); installed ${result.installed}`;
		case "current":
			return result.latest === undefined
				? `${name}: installed ${result.installed}; the source has no release`
				: `${name}: installed ${result.installed} is current (latest ${result.latest})`;
		case "available":
			return `${name}: ${result.latest} is available; installed ${result.installed}`;
		case "updated":
			return `${name}: updated ${result.from} to ${result.to}`;
		case "refused":
			return `${name}: release ${result.latest} was not installed: ${result.reason}; installed ${result.installed}`;
		case "failed":
			return `${name}: the update to ${result.latest} failed: ${result.reason}; installed ${result.installed}`;
	}
}

/** What `doctor` reports of updating, with no network call. */
export function updateStatus(
	manifest: Manifest,
	env: NodeJS.ProcessEnv,
	script: string | undefined,
): string | undefined {
	const declared = manifest.update;
	if (declared === undefined) return undefined;
	const home = abaiHome(env);
	let autoupdate: string;
	if (env[ENV_AUTOUPDATE]?.trim().toLowerCase() === "off") autoupdate = `off (${ENV_AUTOUPDATE})`;
	else {
		try {
			autoupdate = autoupdateEnabled(readConfig(home)) ? "on" : "off";
		} catch {
			autoupdate = "off (the configuration cannot be read)";
		}
	}
	const copy = script === undefined ? "the program's own file is not known" : installedCopy(script);
	const stamp = SAFE_NAME.test(manifest.name) ? readStamp(home, manifest.name) : undefined;
	return [
		`source ${declared.source}`,
		`autoupdate ${autoupdate}`,
		typeof copy === "string" ? `not updated here (${copy})` : `installed ${copy.version}`,
		stamp?.checked === undefined
			? "never checked"
			: `last checked ${stamp.checked}${stamp.result === undefined ? "" : ` (${stamp.result}${stamp.latest === undefined ? "" : `, latest ${stamp.latest}`})`}`,
	].join("; ");
}
