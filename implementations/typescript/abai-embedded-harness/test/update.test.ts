import type { SpawnOptions } from "node:child_process";
import { createHash, generateKeyPairSync, type KeyObject, sign } from "node:crypto";
import { EventEmitter } from "node:events";
import {
	chmodSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	realpathSync,
	rmSync,
	statSync,
	symlinkSync,
	utimesSync,
	writeFileSync,
} from "node:fs";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { PassThrough } from "node:stream";
import { gzipSync } from "node:zlib";
import type { Manifest } from "@abaigram/abai-stub";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, test } from "vitest";
import {
	describeUpdate,
	type InstallChild,
	type InstallSpawn,
	installedCopy,
	packedManifest,
	packName,
	parseSource,
	parseVersion,
	readStamp,
	replaces,
	runUpdate,
	SIGNATURE_NAME,
	SUMS_NAME,
	signatureVerifies,
	stampPath,
	sumOf,
	type UpdateAudit,
	type UpdateRequest,
	type UpdateResult,
	updateStatus,
} from "../src/update.ts";

// ---------------------------------------------------------------- keys

function keyPair(): { privateKey: KeyObject; text: string } {
	const { publicKey, privateKey } = generateKeyPairSync("ed25519");
	const raw = publicKey.export({ format: "der", type: "spki" }).subarray(-32);
	return { privateKey, text: `ed25519:${raw.toString("base64")}` };
}

const keyA = keyPair();
const keyB = keyPair();

function signLine(key: { privateKey: KeyObject }, message: Buffer | string): string {
	return sign(null, Buffer.from(message), key.privateKey).toString("base64");
}

function sha256(bytes: Buffer): string {
	return createHash("sha256").update(bytes).digest("hex");
}

// ---------------------------------------------------------------- packages

/** One ustar entry: a 512-byte header, then the content padded to a multiple of 512. */
function tarEntry(name: string, content: Buffer): Buffer {
	const header = Buffer.alloc(512);
	header.write(name, 0, 100, "utf8");
	header.write("0000644\0", 100, "ascii");
	header.write("0000000\0", 108, "ascii");
	header.write("0000000\0", 116, "ascii");
	header.write(`${content.length.toString(8).padStart(11, "0")}\0`, 124, "ascii");
	header.write(`${"0".repeat(11)}\0`, 136, "ascii");
	header.fill(" ", 148, 156);
	header.write("0", 156, "ascii");
	header.write("ustar\0", 257, "ascii");
	header.write("00", 263, "ascii");
	let sum = 0;
	for (const byte of header) sum += byte;
	header.write(`${sum.toString(8).padStart(6, "0")}\0 `, 148, "ascii");
	const body = Buffer.alloc(Math.ceil(content.length / 512) * 512);
	content.copy(body);
	return Buffer.concat([header, body]);
}

/** A gzip of a tar of the entries, ended by two zero blocks. */
function tarGz(entries: [string, Buffer][]): Buffer {
	return gzipSync(Buffer.concat([...entries.map(([name, content]) => tarEntry(name, content)), Buffer.alloc(1024)]));
}

/** What `npm pack` makes of a package: its package.json and a file, under `package/`. */
function pack(name: string, version: string, extra: [string, Buffer][] = []): Buffer {
	return tarGz([
		["package/package.json", Buffer.from(JSON.stringify({ name, version }))],
		["package/index.js", Buffer.from("console.log('demo');\n")],
		...extra,
	]);
}

// ---------------------------------------------------------------- the shelf

interface ReleaseBody {
	tag_name: string;
	draft: boolean;
	prerelease: boolean;
	assets: { name: string; browser_download_url: string }[];
}

interface Shelf {
	/** What the releases path answers: a list, a status, a body as written, or no answer at all. */
	releases: ReleaseBody[] | number | "hang" | { raw: string };
	/** The query string of each request to the releases path. */
	queries: string[];
	/** Bytes served at a path. */
	files: Map<string, Buffer>;
	/** A path that answers 302 with this location. */
	redirects: Map<string, string>;
	/** Requests per path. */
	hits: Map<string, number>;
}

function freshShelf(): Shelf {
	return { releases: [], queries: [], files: new Map(), redirects: new Map(), hits: new Map() };
}

let shelf: Shelf = freshShelf();
let server: Server;
let base: string;
/** A second origin that serves anything with 200 and counts what it got. */
let other: Server;
let otherBase: string;
let otherHits = 0;

const RELEASES_PATH = "/api/v1/repos/abaigrams/demo/releases";

function totalHits(): number {
	let total = 0;
	for (const count of shelf.hits.values()) total += count;
	return total;
}

function downloadHits(): number {
	let total = 0;
	for (const [path, count] of shelf.hits) if (path !== RELEASES_PATH) total += count;
	return total;
}

function serveShelf(req: IncomingMessage, res: ServerResponse): void {
	const url = new URL(req.url ?? "/", "http://x");
	const path = url.pathname;
	shelf.hits.set(path, (shelf.hits.get(path) ?? 0) + 1);
	// afterEach destroys open sockets, so none is kept alive for a later test's fetch to reuse
	res.setHeader("connection", "close");
	if (path === RELEASES_PATH) {
		shelf.queries.push(url.search);
		const releases = shelf.releases;
		if (releases === "hang") return;
		if (typeof releases === "number") {
			res.writeHead(releases);
			res.end();
			return;
		}
		res.writeHead(200, { "content-type": "application/json" });
		res.end(Array.isArray(releases) ? JSON.stringify(releases) : releases.raw);
		return;
	}
	const location = shelf.redirects.get(path);
	if (location !== undefined) {
		res.writeHead(302, { location });
		res.end();
		return;
	}
	const bytes = shelf.files.get(path);
	if (bytes !== undefined) {
		res.writeHead(200, { "content-type": "application/octet-stream" });
		res.end(bytes);
		return;
	}
	res.writeHead(404);
	res.end();
}

async function listen(handler: (req: IncomingMessage, res: ServerResponse) => void): Promise<[Server, string]> {
	const created = createServer(handler);
	await new Promise<void>((resolve) => created.listen(0, "127.0.0.1", resolve));
	const { port } = created.address() as AddressInfo;
	return [created, `http://127.0.0.1:${port}`];
}

async function close(target: Server): Promise<void> {
	target.closeAllConnections();
	await new Promise<void>((resolve, reject) => target.close((error) => (error ? reject(error) : resolve())));
}

beforeAll(async () => {
	[server, base] = await listen(serveShelf);
	[other, otherBase] = await listen((_req, res) => {
		otherHits++;
		res.writeHead(200);
		res.end("elsewhere");
	});
});

afterAll(async () => {
	await close(server);
	await close(other);
});

function source(): string {
	return `${base}/abaigrams/demo`;
}

function downloadPath(tag: string, name: string): string {
	return `/abaigrams/demo/releases/download/${tag}/${name}`;
}

interface PublishOptions {
	version: string;
	tag?: string;
	/** The package's file name; `demo-<version>.tgz` by default. */
	packageName?: string;
	/** The package's bytes; `pack("demo", version)` by default. */
	pkg?: Buffer;
	/** The text of SHA256SUMS; one line naming the package by default. */
	sums?: string;
	/** The text of SHA256SUMS.sig; one line by key A by default. */
	signature?: string;
	/** Asset names left out of the release. */
	omit?: string[];
	draft?: boolean;
	prerelease?: boolean;
	/** Append to the list of releases instead of replacing it. */
	add?: boolean;
}

interface Published {
	tag: string;
	packageName: string;
	pkg: Buffer;
	sums: string;
	/** The release as the list holds it. */
	body: ReleaseBody;
}

function publish(options: PublishOptions): Published {
	const tag = options.tag ?? `v${options.version}`;
	const packageName = options.packageName ?? `demo-${options.version}.tgz`;
	const pkg = options.pkg ?? pack("demo", options.version);
	const sums = options.sums ?? `${sha256(pkg)}  ${packageName}\n`;
	const signature = options.signature ?? `${signLine(keyA, sums)}\n`;
	const files: [string, Buffer][] = [
		[SUMS_NAME, Buffer.from(sums)],
		[SIGNATURE_NAME, Buffer.from(signature)],
		[packageName, pkg],
	];
	const assets: ReleaseBody["assets"] = [];
	for (const [name, bytes] of files) {
		if (options.omit?.includes(name)) continue;
		shelf.files.set(downloadPath(tag, name), bytes);
		assets.push({ name, browser_download_url: `${base}${downloadPath(tag, name)}` });
	}
	const body = { tag_name: tag, draft: options.draft ?? false, prerelease: options.prerelease ?? false, assets };
	if (options.add === true && Array.isArray(shelf.releases)) shelf.releases.push(body);
	else shelf.releases = [body];
	return { tag, packageName, pkg, sums, body };
}

/** Requests for the package of a published release. */
function packageHits(published: Published): number {
	return shelf.hits.get(downloadPath(published.tag, published.packageName)) ?? 0;
}

// ---------------------------------------------------------------- the fake npm

interface NpmCall {
	command: string;
	args: string[];
	options: SpawnOptions;
	/** The bytes of the package file at the time npm was called. */
	bytes: Buffer | undefined;
}

/** `stubborn` never exits by itself and ignores SIGTERM. */
type NpmBehaviour = "install" | "fail" | "unchanged" | "hang" | "stubborn";

interface FakeChild extends EventEmitter {
	stderr: PassThrough;
	kill(signal?: NodeJS.Signals): boolean;
}

let npmCalls: NpmCall[] = [];
let npmBehaviour: NpmBehaviour = "install";
let killed: (NodeJS.Signals | undefined)[] = [];
/** The package.json the fake install rewrites, and the name it writes there. */
let npmTarget: { packageJson: string; name: string } = { packageJson: "", name: "demo" };

const fakeNpm: InstallSpawn = (command, args, options) => {
	const file = args[args.length - 1] ?? "";
	npmCalls.push({ command, args, options, bytes: existsSync(file) ? readFileSync(file) : undefined });
	const child = new EventEmitter() as FakeChild;
	child.stderr = new PassThrough();
	const behaviour = npmBehaviour;
	child.kill = (signal) => {
		killed.push(signal);
		if (behaviour !== "stubborn" || signal === "SIGKILL")
			setImmediate(() => child.emit("exit", null, signal ?? null));
		return true;
	};
	if (behaviour === "fail") {
		setImmediate(() => {
			child.stderr.write("npm ERR! boom\n");
			setImmediate(() => child.emit("exit", 1, null));
		});
	} else if (behaviour === "unchanged") {
		setImmediate(() => child.emit("exit", 0, null));
	} else if (behaviour === "install") {
		void packedManifest(file).then((packed) => {
			const version = typeof packed?.version === "string" ? packed.version : "unknown";
			writeFileSync(npmTarget.packageJson, JSON.stringify({ name: npmTarget.name, version }));
			child.emit("exit", 0, null);
		});
	}
	return child as unknown as InstallChild;
};

// ---------------------------------------------------------------- the machine

const dirs: string[] = [];
let tmp: string;
let home: string;
let prefix: string;
let script: string;
/** The updater the installed copy came with. */
let selfPath: string;
let said: string[];
let audited: UpdateAudit[];

function packageDir(root: string, name: string): string {
	return join(root, "prefix", "lib", "node_modules", ...name.split("/"));
}

/** An installed copy of a package under `<root>/prefix`; returns the bin link. */
function install(root: string, name: string, version: string, withBin = true): string {
	const pkgDir = packageDir(root, name);
	mkdirSync(join(pkgDir, "dist"), { recursive: true });
	writeFileSync(join(pkgDir, "package.json"), JSON.stringify({ name, version }));
	writeFileSync(join(pkgDir, "dist", "main.js"), "console.log('demo');\n");
	const bin = join(root, "prefix", "bin");
	const link = join(bin, "demo");
	if (withBin) {
		mkdirSync(bin, { recursive: true });
		symlinkSync(`../lib/node_modules/${name}/dist/main.js`, link);
	}
	return link;
}

function setInstalled(version: string, name = "demo"): void {
	rmSync(join(tmp, "prefix"), { recursive: true, force: true });
	script = install(tmp, name, version);
	prefix = join(tmp, "prefix");
	const harness = join(packageDir(tmp, name), "node_modules", "@abaigram", "abai-embedded-harness", "dist");
	mkdirSync(harness, { recursive: true });
	selfPath = join(harness, "update.js");
	writeFileSync(selfPath, "// the updater\n");
	npmTarget = { packageJson: join(packageDir(tmp, name), "package.json"), name };
}

/** A program in a plain directory, as in a source checkout. */
function plainScript(): string {
	const dir = join(tmp, "checkout");
	mkdirSync(dir, { recursive: true });
	writeFileSync(join(dir, "package.json"), JSON.stringify({ name: "demo", version: "0.1.0" }));
	writeFileSync(join(dir, "main.js"), "");
	return join(dir, "main.js");
}

function manifest(overrides: Record<string, unknown> = {}): Manifest {
	return { name: "demo", update: { source: source(), keys: [keyA.text] }, ...overrides } as unknown as Manifest;
}

function writeConfigText(text: string): void {
	mkdirSync(home, { recursive: true });
	writeFileSync(join(home, "config.json"), text);
}

function updatePath(): string {
	return join(home, "update");
}

function lockPath(): string {
	return join(updatePath(), "demo.lock");
}

const OTHER_LOCK = "4242.another-start";

function makeLock(): void {
	mkdirSync(updatePath(), { recursive: true });
	writeFileSync(lockPath(), OTHER_LOCK);
}

function writeStampText(text: string): void {
	mkdirSync(updatePath(), { recursive: true });
	writeFileSync(stampPath(home, "demo"), text);
}

function request(overrides: Partial<UpdateRequest> = {}): UpdateRequest {
	return {
		manifest: manifest(),
		script,
		env: { ABAI_HOME: home },
		mode: "start",
		say: (line) => said.push(line),
		audit: (entry) => audited.push(entry),
		self: selfPath,
		spawn: fakeNpm,
		timeouts: { checkMs: 300, askedCheckMs: 300, downloadMs: 2000, installMs: 300 },
		...overrides,
	};
}

function run(overrides: Partial<UpdateRequest> = {}): Promise<UpdateResult> {
	return runUpdate(request(overrides));
}

function restoreBin(): void {
	try {
		chmodSync(join(prefix, "bin"), 0o755);
	} catch {
		// no bin to restore
	}
}

beforeEach(() => {
	tmp = mkdtempSync(join(tmpdir(), "abai-update-"));
	dirs.push(tmp);
	home = join(tmp, "home");
	setInstalled("0.1.0");
	said = [];
	audited = [];
	npmCalls = [];
	npmBehaviour = "install";
	killed = [];
	shelf = freshShelf();
	otherHits = 0;
});

afterEach(() => {
	server.closeAllConnections();
	restoreBin();
	for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

// ---------------------------------------------------------------- runUpdate, start

describe("runUpdate at a start", () => {
	test("a newer signed release is installed", async () => {
		const published = publish({ version: "0.2.0" });
		const result = await run();
		expect(result).toStrictEqual({ status: "updated", from: "0.1.0", to: "0.2.0" });

		expect(npmCalls).toHaveLength(1);
		const call = npmCalls[0] as NpmCall;
		expect(basename(call.command)).toBe("npm");
		expect(call.args).toContain("install");
		expect(call.args).toContain("-g");
		// nothing is fetched, and npm's cache is an empty one of its own: the package carries what it needs
		expect(call.args).toContain("--offline");
		const cache = call.args[call.args.indexOf("--cache") + 1] as string;
		expect(cache.startsWith(join(home, "update", "demo.scratch-"))).toBe(true);
		expect(existsSync(cache)).toBe(false);
		const at = call.args.indexOf("--prefix");
		expect(at).toBeGreaterThanOrEqual(0);
		expect(realpathSync(call.args[at + 1] as string)).toBe(realpathSync(prefix));
		const last = call.args[call.args.length - 1] as string;
		expect(last.endsWith("demo-0.2.0.tgz")).toBe(true);
		expect(call.bytes?.equals(published.pkg)).toBe(true);
		expect(call.options.stdio).toEqual(["ignore", "ignore", "pipe"]);
		expect(call.options.detached).toBe(true);

		expect(audited).toStrictEqual([{ version: "0.2.0", outcome: "ok", from: "0.1.0", source: source() }]);
		expect(said).toHaveLength(2);
		expect(said[0]).toContain("updating 0.1.0 to 0.2.0");
		expect(said[1]).toContain("updated to 0.2.0");

		const stamp = readStamp(home, "demo");
		expect(stamp?.latest).toBe("0.2.0");
		expect(stamp?.result).toBe("updated");
		expect(Number.isNaN(Date.parse(stamp?.checked ?? ""))).toBe(false);
		expect(readdirSync(updatePath())).toEqual(["demo.json"]);
		expect(existsSync(lockPath())).toBe(false);
	});

	test("the source is asked for the newest releases that are neither drafts nor pre-releases", async () => {
		publish({ version: "0.1.0" });
		await run();
		expect(shelf.queries).toEqual(["?draft=false&pre-release=false&limit=50"]);
	});

	test("the highest version wins over a later release listed before it", async () => {
		publish({ version: "1.4.3" });
		publish({ version: "2.0.0", add: true });
		const result = await run();
		expect(result).toStrictEqual({ status: "updated", from: "0.1.0", to: "2.0.0" });
	});

	test("a higher pre-release and a higher draft in the list are passed over", async () => {
		publish({ version: "0.2.0" });
		publish({ version: "0.3.0", prerelease: true, add: true });
		publish({ version: "0.4.0", draft: true, add: true });
		const result = await run();
		expect(result).toStrictEqual({ status: "updated", from: "0.1.0", to: "0.2.0" });
	});

	test("a list whose only higher entry has a pre-release tag leaves the program current", async () => {
		publish({ version: "0.1.0" });
		publish({ version: "0.2.0-rc.1", add: true });
		const result = await run();
		expect(result.status).toBe("current");
		expect(result.status === "current" && result.latest).not.toBe("0.2.0-rc.1");
		expect(npmCalls).toHaveLength(0);
	});

	test("a release whose tag is not spelled as a version is not installed", async () => {
		publish({ version: "0.02.0" });
		const result = await run();
		expect(result.status).toBe("current");
		expect(npmCalls).toHaveLength(0);
	});

	test("the same version published leaves the program current", async () => {
		publish({ version: "0.1.0" });
		const result = await run();
		expect(result).toStrictEqual({ status: "current", installed: "0.1.0", latest: "0.1.0" });
		expect(npmCalls).toHaveLength(0);
		expect(said).toEqual([]);
		expect(audited).toEqual([]);
		expect(downloadHits()).toBe(0);
	});

	test("a lower version published leaves the program current", async () => {
		setInstalled("0.3.0");
		publish({ version: "0.2.0" });
		const result = await run();
		expect(result.status).toBe("current");
		expect(npmCalls).toHaveLength(0);
	});

	test("a source with no release leaves the program current with no latest", async () => {
		shelf.releases = [];
		const result = await run();
		expect(result).toStrictEqual({ status: "current", installed: "0.1.0" });
		expect("latest" in result).toBe(false);
	});

	test("a source that answers 404 is not a repository and is offline", async () => {
		shelf.releases = 404;
		const result = await run();
		expect(result.status).toBe("offline");
		expect(result.status === "offline" && result.reason).toContain("is not a repository there");
	});

	test("an answer that is not a list is offline", async () => {
		shelf.releases = { raw: "{}" };
		const result = await run();
		expect(result.status).toBe("offline");
		expect(npmCalls).toHaveLength(0);
	});

	test("a source that answers 500 is offline and says nothing", async () => {
		shelf.releases = 500;
		const result = await run();
		expect(result.status).toBe("offline");
		expect(said).toEqual([]);
		expect(audited).toEqual([]);
		expect(readStamp(home, "demo")?.result).toBe("offline");
	});

	test("a source where nothing listens is offline", async () => {
		const [closed, closedBase] = await listen((_req, res) => res.end());
		await close(closed);
		const result = await run({
			manifest: manifest({ update: { source: `${closedBase}/abaigrams/demo`, keys: [keyA.text] } }),
		});
		expect(result.status).toBe("offline");
		expect(said).toEqual([]);
	});

	test("a source that never answers is offline within the check time", async () => {
		shelf.releases = "hang";
		const started = Date.now();
		const result = await run({ timeouts: { checkMs: 200, askedCheckMs: 300, downloadMs: 2000, installMs: 300 } });
		expect(result.status).toBe("offline");
		expect(Date.now() - started).toBeLessThan(1500);
	});

	test.each([
		["a pre-release", { version: "0.2.0", prerelease: true }],
		["a draft", { version: "0.2.0", draft: true }],
		["a pre-release tag", { version: "0.2.0-rc.1" }],
		["a tag that is not a version", { version: "0.2.0", tag: "nightly" }],
	] as [string, PublishOptions][])("%s is never installed", async (_name, options) => {
		publish(options);
		const result = await run();
		expect(result.status).toBe("current");
		expect(npmCalls).toHaveLength(0);
	});

	test("a release replaces an installed pre-release of the same numbers", async () => {
		setInstalled("0.2.0-rc.1");
		publish({ version: "0.2.0" });
		const result = await run();
		expect(result).toStrictEqual({ status: "updated", from: "0.2.0-rc.1", to: "0.2.0" });
	});

	test("a signature by a stranger's key is refused before the package is downloaded", async () => {
		const sums = `${sha256(pack("demo", "0.2.0"))}  demo-0.2.0.tgz\n`;
		const published = publish({ version: "0.2.0", sums, signature: `${signLine(keyB, sums)}\n` });
		const result = await run();
		expect(result.status).toBe("refused");
		expect(result.status === "refused" && result.reason).toContain("signature does not verify");
		expect(npmCalls).toHaveLength(0);
		expect(packageHits(published)).toBe(0);
		expect(audited).toHaveLength(1);
		expect(audited[0]?.outcome).toBe("error");
		expect(said).toHaveLength(1);
		expect(said[0]).toContain("was not installed");
	});

	test("a second signature line by the manifest's key verifies while keys change", async () => {
		const sums = `${sha256(pack("demo", "0.2.0"))}  demo-0.2.0.tgz\n`;
		publish({ version: "0.2.0", sums, signature: `${signLine(keyB, sums)}\n${signLine(keyA, sums)}\n` });
		const result = await run();
		expect(result.status).toBe("updated");
	});

	test("a signature file that is not base64 is refused before the package is downloaded", async () => {
		const published = publish({ version: "0.2.0", signature: "hello\n" });
		const result = await run();
		expect(result.status).toBe("refused");
		expect(result.status === "refused" && result.reason).toContain("signature does not verify");
		expect(packageHits(published)).toBe(0);
	});

	test("a release with no signature file is not signed", async () => {
		publish({ version: "0.2.0", omit: [SIGNATURE_NAME] });
		const result = await run();
		expect(result.status).toBe("refused");
		expect(result.status === "refused" && result.reason).toBe("it is not signed");
	});

	test("a release with no SHA256SUMS is not signed", async () => {
		publish({ version: "0.2.0", omit: [SUMS_NAME] });
		const result = await run();
		expect(result.status).toBe("refused");
		expect(result.status === "refused" && result.reason).toBe("it is not signed");
	});

	test("a package changed after signing is refused after one download", async () => {
		const published = publish({ version: "0.2.0" });
		shelf.files.set(downloadPath(published.tag, published.packageName), Buffer.from("tampered"));
		const result = await run();
		expect(result.status).toBe("refused");
		expect(result.status === "refused" && result.reason).toContain("hash of demo-0.2.0.tgz does not match");
		expect(npmCalls).toHaveLength(0);
		expect(packageHits(published)).toBe(1);
	});

	test("an older signed release served under a higher tag is refused before the package is downloaded", async () => {
		const old = pack("demo", "0.0.5");
		const published = publish({ version: "9.9.9", sums: `${sha256(old)}  demo-0.0.5.tgz\n` });
		const result = await run();
		expect(result.status).toBe("refused");
		expect(result.status === "refused" && result.reason).toContain("does not name demo-9.9.9.tgz once");
		expect(npmCalls).toHaveLength(0);
		expect(packageHits(published)).toBe(0);
	});

	test("a release whose only package is named for another version has no package", async () => {
		publish({ version: "9.9.9", packageName: "demo-0.0.5.tgz" });
		const result = await run();
		expect(result.status).toBe("refused");
		expect(result.status === "refused" && result.reason).toBe("it has no demo-9.9.9.tgz");
	});

	test("SHA256SUMS naming the package twice is refused before the package is downloaded", async () => {
		const hash = sha256(pack("demo", "0.2.0"));
		const published = publish({ version: "0.2.0", sums: `${hash}  demo-0.2.0.tgz\n${hash}  demo-0.2.0.tgz\n` });
		const result = await run();
		expect(result.status).toBe("refused");
		expect(result.status === "refused" && result.reason).toContain("does not name demo-0.2.0.tgz once");
		expect(packageHits(published)).toBe(0);
	});

	test("SHA256SUMS with one space and a star is refused", async () => {
		const hash = sha256(pack("demo", "0.2.0"));
		publish({ version: "0.2.0", sums: `${hash} *demo-0.2.0.tgz\n` });
		const result = await run();
		expect(result.status).toBe("refused");
		expect(npmCalls).toHaveLength(0);
	});

	test("a signed package whose own name is another is refused", async () => {
		publish({ version: "0.2.0", pkg: pack("other", "0.2.0") });
		const result = await run();
		expect(result).toStrictEqual({
			status: "refused",
			installed: "0.1.0",
			latest: "0.2.0",
			reason: "demo-0.2.0.tgz is not demo 0.2.0",
		});
		expect(npmCalls).toHaveLength(0);
	});

	/** A package that names two dependencies, carrying those listed in `carried` under node_modules. */
	function withDependencies(carried: string[], extra: Record<string, unknown> = {}): Buffer {
		const manifest = {
			name: "demo",
			version: "0.2.0",
			dependencies: { "dep-a": "1.0.0", "@scope/dep-b": "^2.0.0" },
			bundleDependencies: true,
			...extra,
		};
		return tarGz([
			["package/package.json", Buffer.from(JSON.stringify(manifest))],
			["package/index.js", Buffer.from("console.log('demo');\n")],
			...carried.map((name): [string, Buffer] => [
				`package/node_modules/${name}/package.json`,
				Buffer.from(JSON.stringify({ name })),
			]),
			// a dependency of a dependency is not one the package names
			["package/node_modules/dep-a/node_modules/deep/package.json", Buffer.from("{}")],
		]);
	}

	test("a package that carries every dependency it names is installed", async () => {
		publish({ version: "0.2.0", pkg: withDependencies(["dep-a", "@scope/dep-b"]) });
		const result = await run();
		expect(result).toStrictEqual({ status: "updated", from: "0.1.0", to: "0.2.0" });
	});

	test("a package that names a dependency it does not carry is refused, and npm is not run", async () => {
		publish({ version: "0.2.0", pkg: withDependencies(["dep-a"]) });
		const result = await run();
		expect(result).toStrictEqual({
			status: "refused",
			installed: "0.1.0",
			latest: "0.2.0",
			reason: "demo-0.2.0.tgz does not carry its dependencies (@scope/dep-b)",
		});
		expect(npmCalls).toHaveLength(0);
		expect(audited.map((entry) => entry.outcome)).toEqual(["error"]);
	});

	test("a package that carries none of its dependencies is refused with all of them named", async () => {
		publish({ version: "0.2.0", pkg: withDependencies([]) });
		const result = await run();
		expect(result.status === "refused" && result.reason).toBe(
			"demo-0.2.0.tgz does not carry its dependencies (dep-a, @scope/dep-b)",
		);
		expect(npmCalls).toHaveLength(0);
	});

	test("a dependency npm would resolve itself is refused although its directory is in the package", async () => {
		const all = ["dep-a", "@scope/dep-b", "opt-c", "peer-d"];
		const reason = (names: string) => `demo-0.2.0.tgz does not carry its dependencies (${names})`;
		const cases: [Record<string, unknown>, string][] = [
			// npm takes a dependency from the package only when bundleDependencies names it
			[{ bundleDependencies: undefined }, reason("dep-a, @scope/dep-b")],
			[{ bundleDependencies: false }, reason("dep-a, @scope/dep-b")],
			[{ bundleDependencies: ["dep-a"] }, reason("@scope/dep-b")],
			// `true` names the dependencies only: an optional or a peer one must be listed
			[{ optionalDependencies: { "opt-c": "1" } }, reason("opt-c")],
			[{ peerDependencies: { "peer-d": "1" } }, reason("peer-d")],
			[{ dependencies: ["dep-a"] }, "demo-0.2.0.tgz has a package.json npm would not read"],
			[{ bundleDependencies: "all" }, "demo-0.2.0.tgz has a package.json npm would not read"],
		];
		for (const [extra, expected] of cases) {
			npmCalls = [];
			publish({ version: "0.2.0", pkg: withDependencies(all, extra) });
			const result = await run();
			expect(result.status === "refused" && result.reason, JSON.stringify(extra)).toBe(expected);
			expect(npmCalls, JSON.stringify(extra)).toHaveLength(0);
		}
	});

	test("optional and peer dependencies listed in bundleDependencies and carried are accepted", async () => {
		const extra = {
			optionalDependencies: { "opt-c": "1" },
			peerDependencies: { "peer-d": "1" },
			bundledDependencies: ["dep-a", "@scope/dep-b", "opt-c", "peer-d"],
			bundleDependencies: undefined,
		};
		publish({ version: "0.2.0", pkg: withDependencies(["dep-a", "@scope/dep-b", "opt-c", "peer-d"], extra) });
		expect((await run()).status).toBe("updated");
	});

	test("a package with two package.json files of its own is refused", async () => {
		const twice = tarGz([
			["package/package.json", Buffer.from(JSON.stringify({ name: "demo", version: "0.2.0" }))],
			["package/package.json", Buffer.from(JSON.stringify({ name: "other", version: "9.9.9" }))],
		]);
		publish({ version: "0.2.0", pkg: twice });
		const result = await run();
		expect(result.status === "refused" && result.reason).toBe("demo-0.2.0.tgz is not demo 0.2.0");
		expect(npmCalls).toHaveLength(0);
	});

	test("a signed package whose own version is another is refused", async () => {
		publish({ version: "0.2.0", pkg: pack("demo", "0.3.0") });
		const result = await run();
		expect(result.status === "refused" && result.reason).toBe("demo-0.2.0.tgz is not demo 0.2.0");
		expect(npmCalls).toHaveLength(0);
	});

	test("a signed package that is not an archive is refused", async () => {
		publish({ version: "0.2.0", pkg: Buffer.from("not an archive") });
		const result = await run();
		expect(result.status === "refused" && result.reason).toBe("demo-0.2.0.tgz is not demo 0.2.0");
		expect(npmCalls).toHaveLength(0);
	});

	test("a SHA256SUMS larger than its cap fails to download", async () => {
		publish({ version: "0.2.0", sums: "x".repeat(70_000) });
		const result = await run();
		expect(result.status).toBe("failed");
		expect(result.status === "failed" && result.reason).toContain("could not be downloaded");
		expect(npmCalls).toHaveLength(0);
	});

	test("a SHA256SUMS.sig larger than its cap fails to download", async () => {
		publish({ version: "0.2.0", signature: "x".repeat(5_000) });
		const result = await run();
		expect(result.status).toBe("failed");
		expect(result.status === "failed" && result.reason).toContain("could not be downloaded");
		expect(npmCalls).toHaveLength(0);
	});

	test("a package on another origin is refused without asking that origin", async () => {
		const published = publish({ version: "0.2.0" });
		const asset = published.body.assets.find((item) => item.name === published.packageName);
		if (asset === undefined) throw new Error("no package asset");
		asset.browser_download_url = `${otherBase}${downloadPath(published.tag, published.packageName)}`;
		const result = await run();
		expect(result.status).toBe("refused");
		expect(result.status === "refused" && result.reason).toContain("is not on");
		expect(otherHits).toBe(0);
		expect(npmCalls).toHaveLength(0);
	});

	test("a package that redirects to another origin fails to download", async () => {
		const published = publish({ version: "0.2.0" });
		shelf.redirects.set(downloadPath(published.tag, published.packageName), `${otherBase}/the-package.tgz`);
		const result = await run();
		expect(result.status).toBe("failed");
		expect(result.status === "failed" && result.reason).toContain("could not be downloaded");
		expect(otherHits).toBe(0);
		expect(npmCalls).toHaveLength(0);
		expect(audited).toHaveLength(1);
		expect(audited[0]?.outcome).toBe("failed");
	});

	test("a package that redirects on the same origin is followed", async () => {
		const published = publish({ version: "0.2.0" });
		shelf.redirects.set(downloadPath(published.tag, published.packageName), "/storage/blob-1");
		shelf.files.set("/storage/blob-1", published.pkg);
		const result = await run();
		expect(result.status).toBe("updated");
		expect(shelf.hits.get("/storage/blob-1")).toBe(1);
	});

	test("a package download that answers 404 fails", async () => {
		const published = publish({ version: "0.2.0" });
		shelf.files.delete(downloadPath(published.tag, published.packageName));
		const result = await run();
		expect(result.status).toBe("failed");
		expect(npmCalls).toHaveLength(0);
	});

	test("autoupdate false in config.json skips without a request", async () => {
		publish({ version: "0.2.0" });
		writeConfigText(JSON.stringify({ autoupdate: false }));
		const result = await run();
		expect(result).toStrictEqual({ status: "skipped", reason: "autoupdate is off" });
		expect(totalHits()).toBe(0);
		expect(existsSync(stampPath(home, "demo"))).toBe(false);
	});

	test("a config.json that is not JSON skips without a request", async () => {
		publish({ version: "0.2.0" });
		writeConfigText("{ not json");
		const result = await run();
		expect(result.status).toBe("skipped");
		expect(totalHits()).toBe(0);
	});

	test("ABAI_AUTOUPDATE=off skips without a request", async () => {
		publish({ version: "0.2.0" });
		const result = await run({ env: { ABAI_HOME: home, ABAI_AUTOUPDATE: "off" } });
		expect(result.status).toBe("skipped");
		expect(totalHits()).toBe(0);
	});

	test("a copy in a plain directory is never replaced", async () => {
		publish({ version: "0.2.0" });
		const result = await run({ script: plainScript() });
		expect(result).toStrictEqual({ status: "skipped", reason: "this copy is not a global npm install" });
		expect(totalHits()).toBe(0);
	});

	test("an updater given no file of its own is not the one this copy came with", async () => {
		publish({ version: "0.2.0" });
		const { self: _self, ...rest } = request();
		const result = await runUpdate(rest);
		expect(result).toStrictEqual({ status: "skipped", reason: "the updater is not the one this copy came with" });
		expect(totalHits()).toBe(0);
	});

	test("an updater outside the copy is not the one this copy came with", async () => {
		publish({ version: "0.2.0" });
		const outside = join(tmp, "elsewhere", "update.js");
		mkdirSync(join(tmp, "elsewhere"), { recursive: true });
		writeFileSync(outside, "// another updater\n");
		const result = await run({ self: outside });
		expect(result).toStrictEqual({ status: "skipped", reason: "the updater is not the one this copy came with" });
		expect(totalHits()).toBe(0);
	});

	test.skipIf(process.getuid?.() === 0)("a copy this user cannot write is skipped without a request", async () => {
		publish({ version: "0.2.0" });
		chmodSync(join(prefix, "bin"), 0o555);
		try {
			const result = await run();
			expect(result).toStrictEqual({ status: "skipped", reason: "this copy cannot be written by this user" });
			expect(totalHits()).toBe(0);
			expect(said).toEqual([]);
		} finally {
			restoreBin();
		}
	});

	test("a fresh lock held by another start skips without a request", async () => {
		publish({ version: "0.2.0" });
		makeLock();
		const result = await run();
		expect(result).toStrictEqual({ status: "skipped", reason: "another start of demo is updating" });
		expect(totalHits()).toBe(0);
		expect(readFileSync(lockPath(), "utf8")).toBe(OTHER_LOCK);
	});

	test("a lock left twenty minutes ago has expired", async () => {
		publish({ version: "0.2.0" });
		makeLock();
		const old = new Date(Date.now() - 20 * 60_000);
		utimesSync(lockPath(), old, old);
		const result = await run();
		expect(result.status).toBe("updated");
		expect(readdirSync(updatePath()).filter((entry) => entry.startsWith("demo.lock"))).toEqual([]);
	});

	test("a scratch directory a killed start left is removed, and no other", async () => {
		publish({ version: "0.1.0" });
		const left = join(updatePath(), "demo.scratch-abc123");
		mkdirSync(left, { recursive: true });
		writeFileSync(join(left, "demo-0.2.0.tgz"), "partial");
		const others = ["other.scratch-abc123", "demo.scratch-abc123.scratch-zzzzzz"];
		for (const name of others) mkdirSync(join(updatePath(), name));
		await run();
		expect(existsSync(left)).toBe(false);
		for (const name of others) expect(existsSync(join(updatePath(), name))).toBe(true);
	});

	test("a refused run leaves no scratch directory and no lock", async () => {
		const published = publish({ version: "0.2.0" });
		shelf.files.set(downloadPath(published.tag, published.packageName), Buffer.from("tampered"));
		const result = await run();
		expect(result.status).toBe("refused");
		expect(readdirSync(updatePath())).toEqual(["demo.json"]);
	});

	test("npm exiting 1 fails the update", async () => {
		publish({ version: "0.2.0" });
		npmBehaviour = "fail";
		const result = await run();
		expect(result.status).toBe("failed");
		const reason = result.status === "failed" ? result.reason : "";
		expect(reason).toContain("npm install failed (exit 1)");
		expect(reason).toContain("boom");
		expect(audited).toHaveLength(1);
		expect(audited[0]?.outcome).toBe("failed");
		expect(said.some((line) => line.includes("failed"))).toBe(true);
		expect(readStamp(home, "demo")?.result).toBe("failed");
		expect(readdirSync(updatePath())).toEqual(["demo.json"]);
	});

	test("npm exiting 0 without changing the version fails the update", async () => {
		publish({ version: "0.2.0" });
		npmBehaviour = "unchanged";
		const result = await run();
		expect(result.status).toBe("failed");
		expect(result.status === "failed" && result.reason).toContain("the installed version is 0.1.0");
	});

	test("npm that never exits is asked to end after the install time", async () => {
		publish({ version: "0.2.0" });
		npmBehaviour = "hang";
		const result = await run({ timeouts: { checkMs: 300, askedCheckMs: 300, downloadMs: 2000, installMs: 200 } });
		expect(result.status).toBe("failed");
		expect(result.status === "failed" && result.reason).toContain("took longer than");
		expect(killed[0]).toBe("SIGTERM");
	});

	test("npm that ignores SIGTERM is killed after the grace", { timeout: 15_000 }, async () => {
		publish({ version: "0.2.0" });
		npmBehaviour = "stubborn";
		const result = await run({ timeouts: { checkMs: 300, askedCheckMs: 300, downloadMs: 2000, installMs: 200 } });
		expect(result.status).toBe("failed");
		expect(result.status === "failed" && result.reason).toContain("took longer than");
		expect(killed).toEqual(["SIGTERM", "SIGKILL"]);
	});

	test("a manifest with no update is skipped", async () => {
		const result = await run({ manifest: { name: "demo" } as unknown as Manifest });
		expect(result).toStrictEqual({ status: "skipped", reason: "demo declares no update source" });
		expect(totalHits()).toBe(0);
	});

	test("a manifest name that is not safe as a file name is skipped", async () => {
		const result = await run({ manifest: manifest({ name: "../x" }) });
		expect(result.status).toBe("skipped");
		expect(totalHits()).toBe(0);
	});

	test("a scoped package installs the release named for its scope", async () => {
		setInstalled("0.1.0", "@scope/demo");
		publish({ version: "0.2.0", packageName: "scope-demo-0.2.0.tgz", pkg: pack("@scope/demo", "0.2.0") });
		const result = await run();
		expect(result).toStrictEqual({ status: "updated", from: "0.1.0", to: "0.2.0" });
		expect((npmCalls[0]?.args.at(-1) ?? "").endsWith("scope-demo-0.2.0.tgz")).toBe(true);
	});
});

// ---------------------------------------------------------------- the stamp

describe("the stamp", () => {
	test("a start run keeps the gate's due and adds when it checked and how that ended", async () => {
		publish({ version: "0.1.0" });
		writeStampText(JSON.stringify({ due: "2026-11-29T00:00:00.000Z" }));
		await run();
		const stamp = readStamp(home, "demo");
		expect(stamp?.due).toBe("2026-11-29T00:00:00.000Z");
		expect(stamp?.checked).toBeDefined();
		expect(stamp?.result).toBe("current");
	});

	test("a start run does not create a due", async () => {
		publish({ version: "0.1.0" });
		await run();
		const stamp = readStamp(home, "demo");
		expect(stamp?.checked).toBeDefined();
		expect(stamp !== undefined && "due" in stamp).toBe(false);
	});

	test("a run the person asked for sets due to its own time", async () => {
		publish({ version: "0.1.0" });
		await run({ mode: "now", now: () => Date.parse("2026-11-30T12:00:00Z") });
		const stamp = readStamp(home, "demo");
		expect(stamp?.due).toBe("2026-11-30T12:00:00.000Z");
		expect(stamp?.checked).toBe("2026-11-30T12:00:00.000Z");
	});
});

// ---------------------------------------------------------------- runUpdate, now

describe("runUpdate when the person asks", () => {
	test("the switches do not apply", async () => {
		publish({ version: "0.2.0" });
		writeConfigText(JSON.stringify({ autoupdate: false }));
		const result = await run({ mode: "now", env: { ABAI_HOME: home, ABAI_AUTOUPDATE: "off" } });
		expect(result).toStrictEqual({ status: "updated", from: "0.1.0", to: "0.2.0" });
	});

	test("a source checkout is still never replaced", async () => {
		publish({ version: "0.2.0" });
		const result = await run({ mode: "now", script: plainScript() });
		expect(result.status).toBe("skipped");
		expect(npmCalls).toHaveLength(0);
	});

	test("a fresh lock held by another start skips", async () => {
		publish({ version: "0.2.0" });
		makeLock();
		const result = await run({ mode: "now" });
		expect(result).toStrictEqual({ status: "skipped", reason: "another start of demo is updating" });
		expect(totalHits()).toBe(0);
		expect(readFileSync(lockPath(), "utf8")).toBe(OTHER_LOCK);
	});
});

// ---------------------------------------------------------------- runUpdate, check

describe("runUpdate with check", () => {
	test("a newer release is reported and nothing is installed", async () => {
		publish({ version: "0.2.0" });
		const result = await run({ mode: "check" });
		expect(result).toStrictEqual({ status: "available", installed: "0.1.0", latest: "0.2.0" });
		expect(npmCalls).toHaveLength(0);
		expect([...shelf.hits.keys()]).toEqual([RELEASES_PATH]);
		expect(existsSync(stampPath(home, "demo"))).toBe(false);
		expect(audited).toEqual([]);
		expect(said).toEqual([]);
	});

	test("a check does not wait on another start's lock", async () => {
		publish({ version: "0.2.0" });
		makeLock();
		const before = statSync(lockPath()).mtimeMs;
		const result = await run({ mode: "check" });
		expect(result.status).toBe("available");
		expect(readFileSync(lockPath(), "utf8")).toBe(OTHER_LOCK);
		expect(statSync(lockPath()).mtimeMs).toBe(before);
	});

	test.skipIf(process.getuid?.() === 0)("a copy this user cannot write is still checked", async () => {
		publish({ version: "0.2.0" });
		chmodSync(join(prefix, "bin"), 0o555);
		try {
			const result = await run({ mode: "check" });
			expect(result).toStrictEqual({ status: "available", installed: "0.1.0", latest: "0.2.0" });
		} finally {
			restoreBin();
		}
	});
});

// ---------------------------------------------------------------- pure functions

describe("versions", () => {
	test.each(["1.2.3", "v1.2.3", "1.2.3-rc.1"])("%s parses", (text) => {
		expect(parseVersion(text)).toBeDefined();
	});

	test.each(["1.2", "x", "", "1.2.3.4", "1.02.3", "1.2.3+build", " 1.2.3", "1.2.3 "])("%j does not parse", (text) => {
		expect(parseVersion(text)).toBeUndefined();
	});

	test.each([
		["1.2.4", "1.2.3", true],
		["1.3.0", "1.2.9", true],
		["2.0.0", "1.9.9", true],
		["1.2.3", "1.2.3", false],
		["1.2.2", "1.2.3", false],
		["1.2.3", "1.2.3-rc.1", true],
		["1.2.4-rc.1", "1.2.3", false],
		["9.0.0-beta", "1.0.0-alpha", false],
	])("release %s replaces installed %s: %s", (release, installed, expected) => {
		const r = parseVersion(release);
		const i = parseVersion(installed);
		if (r === undefined || i === undefined) throw new Error("not a version");
		expect(replaces(r, i)).toBe(expected);
	});
});

describe("package names", () => {
	test("a plain and a scoped name give npm pack's file names", () => {
		expect(packName("demo", "1.0.0")).toBe("demo-1.0.0.tgz");
		expect(packName("@scope/demo", "1.0.0")).toBe("scope-demo-1.0.0.tgz");
	});
});

describe("packedManifest", () => {
	function file(bytes: Buffer): string {
		const path = join(tmp, "package.tgz");
		writeFileSync(path, bytes);
		return path;
	}

	test("a package gives its name and version", async () => {
		expect(await packedManifest(file(pack("demo", "1.2.3")))).toStrictEqual({ name: "demo", version: "1.2.3" });
	});

	test("a file that is not gzip gives nothing", async () => {
		expect(await packedManifest(file(Buffer.from("hello")))).toBeUndefined();
	});

	test("an archive with no package/package.json gives nothing", async () => {
		const bytes = tarGz([["package/index.js", Buffer.from("console.log(1);\n")]]);
		expect(await packedManifest(file(bytes))).toBeUndefined();
	});

	test("package/package.json is found as the second entry", async () => {
		const bytes = tarGz([
			["package/README.md", Buffer.from("r".repeat(700))],
			["package/package.json", Buffer.from(JSON.stringify({ name: "demo", version: "0.2.0" }))],
		]);
		expect(await packedManifest(file(bytes))).toStrictEqual({ name: "demo", version: "0.2.0" });
	});
});

describe("installedCopy", () => {
	test("the fixture is an installed copy", () => {
		const copy = installedCopy(script);
		if (typeof copy === "string") throw new Error(copy);
		expect(copy.name).toBe("demo");
		expect(copy.version).toBe("0.1.0");
		expect(realpathSync(copy.root)).toBe(realpathSync(join(prefix, "lib", "node_modules", "demo")));
		expect(realpathSync(copy.prefix)).toBe(realpathSync(prefix));
	});

	test("a package that is another package's dependency is refused", () => {
		const nested = join(prefix, "lib", "node_modules", "other", "node_modules", "demo");
		mkdirSync(nested, { recursive: true });
		writeFileSync(join(nested, "package.json"), JSON.stringify({ name: "demo", version: "0.1.0" }));
		writeFileSync(join(nested, "main.js"), "");
		expect(typeof installedCopy(join(nested, "main.js"))).toBe("string");
	});

	test("a prefix with no bin directory is refused", () => {
		const root = join(tmp, "nobin");
		install(root, "demo", "0.1.0", false);
		expect(installedCopy(join(packageDir(root, "demo"), "dist", "main.js"))).toBe(
			"this copy is not a global npm install",
		);
	});

	test("a bin that holds no link into the package is refused", () => {
		const root = join(tmp, "nolink");
		install(root, "demo", "0.1.0", false);
		const bin = join(root, "prefix", "bin");
		mkdirSync(bin, { recursive: true });
		writeFileSync(join(bin, "plain"), "#!/bin/sh\n");
		writeFileSync(join(root, "elsewhere.js"), "");
		symlinkSync(join(root, "elsewhere.js"), join(bin, "elsewhere"));
		expect(installedCopy(join(packageDir(root, "demo"), "dist", "main.js"))).toBe(
			"this copy is not a global npm install",
		);
	});

	test("a bin that holds only a dangling link is refused", () => {
		const root = join(tmp, "dangling");
		install(root, "demo", "0.1.0", false);
		const bin = join(root, "prefix", "bin");
		mkdirSync(bin, { recursive: true });
		symlinkSync("../lib/node_modules/demo/dist/missing.js", join(bin, "demo"));
		expect(installedCopy(join(packageDir(root, "demo"), "dist", "main.js"))).toBe(
			"this copy is not a global npm install",
		);
	});

	test("a script that does not exist is refused", () => {
		expect(typeof installedCopy(join(tmp, "missing.js"))).toBe("string");
	});

	test("a package.json that is not JSON is refused", () => {
		writeFileSync(join(prefix, "lib", "node_modules", "demo", "package.json"), "{ not json");
		expect(typeof installedCopy(script)).toBe("string");
	});
});

describe("sumOf", () => {
	const hash = "a".repeat(64);

	test("finds the hash on a two-space line", () => {
		expect(sumOf(`${"b".repeat(64)}  other.tgz\n${hash}  demo.tgz\n`, "demo.tgz")).toBe(hash);
	});

	test("tolerates CRLF line ends", () => {
		expect(sumOf(`${hash}  demo.tgz\r\n`, "demo.tgz")).toBe(hash);
	});

	test.each([
		["a missing name", `${hash}  other.tgz\n`, "demo.tgz"],
		["two lines naming it", `${hash}  demo.tgz\n${hash}  demo.tgz\n`, "demo.tgz"],
		["a name with a path", `${hash}  dir/demo.tgz\n`, "dir/demo.tgz"],
		["a one-space star line", `${hash} *demo.tgz\n`, "demo.tgz"],
		["an uppercase hash", `${"A".repeat(64)}  demo.tgz\n`, "demo.tgz"],
	])("gives nothing for %s", (_name, sums, name) => {
		expect(sumOf(sums, name)).toBeUndefined();
	});
});

describe("signatureVerifies", () => {
	const message = Buffer.from("the sums\n");
	const signature = signLine(keyA, message);

	test("A's signature verifies with A's key", () => {
		expect(signatureVerifies([keyA.text], message, signature)).toBe(true);
	});

	test("A's signature verifies when A's key is second", () => {
		expect(signatureVerifies([keyB.text, keyA.text], message, signature)).toBe(true);
	});

	test("A's signature does not verify with B's key", () => {
		expect(signatureVerifies([keyB.text], message, signature)).toBe(false);
	});

	test("a message one byte different does not verify", () => {
		expect(signatureVerifies([keyA.text], Buffer.from("the sums!"), signature)).toBe(false);
	});

	test("an empty signature does not verify", () => {
		expect(signatureVerifies([keyA.text], message, "")).toBe(false);
	});

	test("a key of an unknown kind or the wrong length is passed over", () => {
		const keys = [`rsa:${Buffer.alloc(32).toString("base64")}`, `ed25519:${Buffer.alloc(10).toString("base64")}`];
		expect(() => signatureVerifies(keys, message, signature)).not.toThrow();
		expect(signatureVerifies(keys, message, signature)).toBe(false);
		expect(signatureVerifies([...keys, keyA.text], message, signature)).toBe(true);
	});
});

describe("parseSource", () => {
	test("a repository on a forge gives the address of its releases", () => {
		const parsed = parseSource("https://git.example.com/abaigrams/demo");
		if (typeof parsed === "string") throw new Error(parsed);
		expect(parsed.releases).toBe(
			"https://git.example.com/api/v1/repos/abaigrams/demo/releases?draft=false&pre-release=false&limit=50",
		);
	});

	test("a forge under a base path keeps the base path", () => {
		const parsed = parseSource("https://h.example/forge/abaigrams/demo");
		if (typeof parsed === "string") throw new Error(parsed);
		expect(parsed.releases).toBe(
			"https://h.example/forge/api/v1/repos/abaigrams/demo/releases?draft=false&pre-release=false&limit=50",
		);
	});

	test("plain http is refused except on the loopback", () => {
		expect(typeof parseSource("http://git.example.com/a/b")).toBe("string");
		expect(typeof parseSource("http://127.0.0.1:1/a/b")).toBe("object");
	});

	test("one path segment is refused", () => {
		expect(typeof parseSource("https://git.example.com/demo")).toBe("string");
	});
});

describe("updateStatus", () => {
	test("a manifest with no update reports nothing", () => {
		expect(updateStatus({ name: "demo" } as unknown as Manifest, { ABAI_HOME: home }, script)).toBeUndefined();
	});

	test("an installed copy never checked", () => {
		const text = updateStatus(manifest(), { ABAI_HOME: home }, script) ?? "";
		expect(text).toContain(`source ${source()}`);
		expect(text).toContain("autoupdate on");
		expect(text).toContain("installed 0.1.0");
		expect(text).toContain("never checked");
	});

	test("a stamp with only the gate's due is never checked", () => {
		writeStampText(JSON.stringify({ due: "2026-11-29T00:00:00.000Z" }));
		expect(updateStatus(manifest(), { ABAI_HOME: home }, script)).toContain("never checked");
	});

	test("after a run the last check is reported", async () => {
		publish({ version: "0.1.0" });
		await run();
		expect(updateStatus(manifest(), { ABAI_HOME: home }, script)).toContain("last checked");
	});

	test("autoupdate false in config.json is reported off", () => {
		writeConfigText(JSON.stringify({ autoupdate: false }));
		expect(updateStatus(manifest(), { ABAI_HOME: home }, script)).toContain("autoupdate off");
	});

	test("a copy in a plain directory is not updated here", () => {
		expect(updateStatus(manifest(), { ABAI_HOME: home }, plainScript())).toContain("not updated here");
	});
});

describe("describeUpdate", () => {
	test.each([
		{ status: "skipped", reason: "autoupdate is off" },
		{ status: "offline", installed: "0.1.0", reason: "status 500" },
		{ status: "current", installed: "0.1.0" },
		{ status: "current", installed: "0.1.0", latest: "0.1.0" },
		{ status: "available", installed: "0.1.0", latest: "0.2.0" },
		{ status: "updated", from: "0.1.0", to: "0.2.0" },
		{ status: "refused", installed: "0.1.0", latest: "0.2.0", reason: "it is not signed" },
		{ status: "failed", installed: "0.1.0", latest: "0.2.0", reason: "npm install failed (exit 1)" },
	] as UpdateResult[])("one line for $status", (result) => {
		const line = describeUpdate("demo", result);
		expect(line.length).toBeGreaterThan(0);
		expect(line).not.toContain("\n");
		expect(line.startsWith("demo:")).toBe(true);
	});
});
