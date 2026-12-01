// abaikit keygen, pubkey and sign: the key file, the public key text, and a
// SHA256SUMS and SHA256SUMS.sig that the harness's verifier accepts.
import { createHash } from "node:crypto";
import {
	chmodSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	rmSync,
	statSync,
	writeFileSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { gzipSync } from "node:zlib";
import { afterEach, describe, expect, test } from "vitest";
import { signatureVerifies, sumOf } from "../../abai-embedded-harness/src/update.ts";
import { type AbaikitIo, main, parseArgs } from "../src/bin.ts";
import { keyPath } from "../src/sign.ts";

const PUBLIC_KEY = /^ed25519:[A-Za-z0-9+/]{42}[AEIMQUYcgkosw048]=\n$/;
const SIGNATURE_LINE = /^[A-Za-z0-9+/]{86}==\n$/;

const dirs: string[] = [];
afterEach(() => {
	for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function tempDir(): string {
	const dir = mkdtempSync(join(tmpdir(), "abaikit-sign-"));
	dirs.push(dir);
	return dir;
}

function capture(env: NodeJS.ProcessEnv, cwd: string) {
	const out: string[] = [];
	const err: string[] = [];
	const io: AbaikitIo = { out: (t) => out.push(t), err: (t) => err.push(`${t}\n`), env, cwd };
	return { io, out: () => out.join(""), err: () => err.join("") };
}

/** A working directory and an abai home of its own. */
function setup() {
	const cwd = tempDir();
	const home = join(cwd, "home");
	return { cwd, home, env: { ABAI_HOME: home, ABAI_HARNESS: "" } };
}

async function run(argv: string[], env: NodeJS.ProcessEnv, cwd: string) {
	const { io, out, err } = capture(env, cwd);
	const code = await main(argv, io);
	return { code, out: out(), err: err() };
}

async function keygen(env: NodeJS.ProcessEnv, cwd: string, key?: string): Promise<string> {
	const result = await run(key === undefined ? ["keygen"] : ["keygen", "--key", key], env, cwd);
	expect(result.code).toBe(0);
	return result.out.trimEnd();
}

function sha256(path: string): string {
	return createHash("sha256").update(readFileSync(path)).digest("hex");
}

/** An `npm pack` file: a gzip of a tar holding `package/package.json` and whatever else is given. */
function npmPack(manifest: Record<string, unknown>, more: [string, string][] = []): Buffer {
	const blocks: Buffer[] = [];
	for (const [name, text] of [["package/package.json", JSON.stringify(manifest)], ...more] as [string, string][]) {
		const data = Buffer.from(text);
		const header = Buffer.alloc(512);
		header.write(name, 0, 100);
		header.write("0000644\0", 100);
		header.write("0000000\0", 108);
		header.write("0000000\0", 116);
		header.write(`${data.length.toString(8).padStart(11, "0")}\0`, 124);
		header.write("00000000000\0", 136);
		header.fill(" ", 148, 156);
		header.write("0", 156);
		header.write("ustar\0", 257);
		header.write("00", 263);
		let sum = 0;
		for (const byte of header) sum += byte;
		header.write(`${sum.toString(8).padStart(6, "0")}\0 `, 148);
		blocks.push(header, data, Buffer.alloc((512 - (data.length % 512)) % 512));
	}
	blocks.push(Buffer.alloc(1024));
	return gzipSync(Buffer.concat(blocks));
}

/** Two packages in `dist`, given in the order b, a. */
function packages(cwd: string): { dist: string; a: string; b: string } {
	const dist = join(cwd, "dist");
	mkdirSync(dist);
	const a = join(dist, "a-1.0.0.tgz");
	const b = join(dist, "b-1.0.0.tgz");
	writeFileSync(a, npmPack({ name: "a", version: "1.0.0" }));
	writeFileSync(b, npmPack({ name: "b", version: "1.0.0", description: "longer" }));
	return { dist, a, b };
}

describe("keygen", () => {
	test("writes a key file with mode 0600, prints only the public key, and names the path on err", async () => {
		const { cwd, env } = setup();
		const result = await run(["keygen", "--key", "keys/k"], env, cwd);
		expect(result.code).toBe(0);
		expect(result.out).toMatch(PUBLIC_KEY);
		const path = join(cwd, "keys/k");
		expect(statSync(path).mode & 0o777).toBe(0o600);
		expect(result.err).toContain(path);
		expect(result.err).toContain("keep a copy somewhere safe");
	});

	test("defaults to <ABAI_HOME>/signing.key, else <HOME>/.abai/signing.key", async () => {
		const { cwd, home, env } = setup();
		await keygen(env, cwd);
		expect(statSync(join(home, "signing.key")).isFile()).toBe(true);
		const userHome = join(cwd, "user");
		await keygen({ HOME: userHome, ABAI_HARNESS: "" }, cwd);
		expect(statSync(join(userHome, ".abai/signing.key")).isFile()).toBe(true);
	});

	test("an ABAI_HOME or HOME that is blank is unset", async () => {
		const { cwd } = setup();
		const userHome = join(cwd, "user");
		await keygen({ ABAI_HOME: "  ", HOME: userHome, ABAI_HARNESS: "" }, cwd);
		expect(statSync(join(userHome, ".abai/signing.key")).isFile()).toBe(true);
		expect(existsSync(join(cwd, ".abai"))).toBe(false);
		expect(existsSync(join(cwd, "  "))).toBe(false);
		// an empty HOME falls back to the user's home directory, never the working directory
		const { io } = capture({ HOME: "" }, cwd);
		expect(keyPath(undefined, io)).toBe(join(homedir(), ".abai", "signing.key"));
	});

	test("makes the key's directory private only when it made it", async () => {
		const { cwd, env } = setup();
		await keygen(env, cwd, "fresh/k");
		expect(statSync(join(cwd, "fresh")).mode & 0o777).toBe(0o700);
		mkdirSync(join(cwd, "shared"));
		chmodSync(join(cwd, "shared"), 0o755);
		await keygen(env, cwd, "shared/k");
		expect(statSync(join(cwd, "shared")).mode & 0o777).toBe(0o755);
	});

	test("never overwrites a key", async () => {
		const { cwd, home, env } = setup();
		await keygen(env, cwd);
		const before = readFileSync(join(home, "signing.key"));
		const result = await run(["keygen"], env, cwd);
		expect(result.code).toBe(1);
		expect(result.err).toMatch(/exists; a signing key is never overwritten/);
		expect(readFileSync(join(home, "signing.key")).equals(before)).toBe(true);
	});
});

describe("pubkey", () => {
	test("prints the text keygen printed", async () => {
		const { cwd, env } = setup();
		const text = await keygen(env, cwd);
		const result = await run(["pubkey"], env, cwd);
		expect(result.code).toBe(0);
		expect(result.out).toBe(`${text}\n`);
	});

	test("refuses a missing key file and one that is not a key", async () => {
		const { cwd, env } = setup();
		const missing = await run(["pubkey", "--key", "nothing"], env, cwd);
		expect(missing.code).toBe(1);
		expect(missing.err).toMatch(/^abaikit pubkey: .*nothing: /m);
		writeFileSync(join(cwd, "hello"), "hello");
		const notKey = await run(["pubkey", "--key", "hello"], env, cwd);
		expect(notKey.code).toBe(1);
		expect(notKey.err).toMatch(/^abaikit pubkey: .*hello: /m);
	});
});

describe("sign", () => {
	test("writes SHA256SUMS sorted by name and a signature the verifier accepts", async () => {
		const { cwd, env } = setup();
		const key = await keygen(env, cwd);
		const { dist, a, b } = packages(cwd);
		const result = await run(["sign", "dist/b-1.0.0.tgz", "dist/a-1.0.0.tgz"], env, cwd);
		expect(result.code).toBe(0);
		expect(result.out).toBe(
			`wrote ${join(dist, "SHA256SUMS")} and ${join(dist, "SHA256SUMS.sig")}, signed by ${key}\n`,
		);
		const sumsBytes = readFileSync(join(dist, "SHA256SUMS"));
		const sums = sumsBytes.toString("utf8");
		expect(sums).toBe(`${sha256(a)}  a-1.0.0.tgz\n${sha256(b)}  b-1.0.0.tgz\n`);
		expect(sumOf(sums, "a-1.0.0.tgz")).toBe(sha256(a));
		expect(sumOf(sums, "b-1.0.0.tgz")).toBe(sha256(b));
		const sig = readFileSync(join(dist, "SHA256SUMS.sig"), "utf8");
		expect(sig).toMatch(SIGNATURE_LINE);
		expect(signatureVerifies([key], sumsBytes, sig)).toBe(true);
	});

	test("--out writes into that directory and not beside the files", async () => {
		const { cwd, env } = setup();
		await keygen(env, cwd);
		const { dist } = packages(cwd);
		const out = join(cwd, "out");
		mkdirSync(out);
		const result = await run(["sign", "--out", "out", "dist/a-1.0.0.tgz"], env, cwd);
		expect(result.code).toBe(0);
		expect(statSync(join(out, "SHA256SUMS")).isFile()).toBe(true);
		expect(statSync(join(out, "SHA256SUMS.sig")).isFile()).toBe(true);
		expect(() => statSync(join(dist, "SHA256SUMS"))).toThrow();
		expect(() => statSync(join(dist, "SHA256SUMS.sig"))).toThrow();
	});

	test("a signature by another key fails against the first and passes against its own", async () => {
		const { cwd, env } = setup();
		const first = await keygen(env, cwd);
		const second = await keygen(env, cwd, "other.key");
		const { dist } = packages(cwd);
		expect((await run(["sign", "--key", "other.key", "dist/a-1.0.0.tgz"], env, cwd)).code).toBe(0);
		const sums = readFileSync(join(dist, "SHA256SUMS"));
		const sig = readFileSync(join(dist, "SHA256SUMS.sig"), "utf8");
		expect(signatureVerifies([first], sums, sig)).toBe(false);
		expect(signatureVerifies([second], sums, sig)).toBe(true);
	});

	test("--add appends a second key's signature once", async () => {
		const { cwd, env } = setup();
		const first = await keygen(env, cwd);
		const second = await keygen(env, cwd, "other.key");
		const { dist } = packages(cwd);
		expect((await run(["sign", "dist/a-1.0.0.tgz", "dist/b-1.0.0.tgz"], env, cwd)).code).toBe(0);
		const added = await run(["sign", "--add", "--key", "other.key", "--out", "dist"], env, cwd);
		expect(added.code).toBe(0);
		const sigPath = join(dist, "SHA256SUMS.sig");
		expect(added.out).toBe(`signing: a-1.0.0.tgz, b-1.0.0.tgz\nadded a signature by ${second} to ${sigPath}\n`);
		const sums = readFileSync(join(dist, "SHA256SUMS"));
		const sig = readFileSync(sigPath, "utf8");
		expect(sig.split("\n")).toHaveLength(3);
		for (const line of sig.split("\n").slice(0, 2)) expect(`${line}\n`).toMatch(SIGNATURE_LINE);
		expect(signatureVerifies([first], sums, sig)).toBe(true);
		expect(signatureVerifies([second], sums, sig)).toBe(true);
		// without --out, the working directory: there, the key is ../other.key
		const again = await run(["sign", "--add", "--key", "../other.key"], env, dist);
		expect(again.code).toBe(0);
		expect(again.out).toBe(`signing: a-1.0.0.tgz, b-1.0.0.tgz\n${sigPath} already has the signature by ${second}\n`);
		expect(readFileSync(sigPath, "utf8")).toBe(sig);
	});

	test("--add without SHA256SUMS exits 1", async () => {
		const { cwd, env } = setup();
		await keygen(env, cwd);
		const result = await run(["sign", "--add"], env, cwd);
		expect(result.code).toBe(1);
		expect(result.err).toMatch(/SHA256SUMS: not found/);
	});

	test("refuses what it cannot sign", async () => {
		const { cwd, env } = setup();
		const noFile = await run(["sign"], env, cwd);
		expect(noFile.code).toBe(2);
		expect(noFile.err).toMatch(/^abaikit: sign needs at least one file$/m);
		const withAdd = await run(["sign", "--add", "x"], env, cwd);
		expect(withAdd.code).toBe(2);
		expect(withAdd.err).toMatch(/^abaikit: sign --add takes no file/m);

		const missingKey = await run(["sign", "--key", "none.key", "x"], env, cwd);
		expect(missingKey.code).toBe(1);
		expect(missingKey.err).toContain("abaikit keygen");

		await keygen(env, cwd);
		packages(cwd);
		const directory = await run(["sign", "dist"], env, cwd);
		expect(directory.code).toBe(1);
		expect(directory.err).toMatch(/^abaikit sign: dist: not a file$/m);

		mkdirSync(join(cwd, "other"));
		writeFileSync(join(cwd, "other/a-1.0.0.tgz"), npmPack({ name: "a", version: "1.0.0", description: "another" }));
		const twice = await run(["sign", "dist/a-1.0.0.tgz", "other/a-1.0.0.tgz"], env, cwd);
		expect(twice.code).toBe(1);
		expect(twice.err).toMatch(/^abaikit sign: two files are named a-1\.0\.0\.tgz$/m);

		writeFileSync(join(cwd, "bad name.tgz"), "bad");
		const badName = await run(["sign", "bad name.tgz"], env, cwd);
		expect(badName.code).toBe(1);
		expect(badName.err).toMatch(/bad name\.tgz: a package's name is letters, digits, dots, dashes and underscores/);
	});

	test("replaces an existing SHA256SUMS.sig", async () => {
		const { cwd, env } = setup();
		await keygen(env, cwd);
		const { dist } = packages(cwd);
		const sigPath = join(dist, "SHA256SUMS.sig");
		writeFileSync(sigPath, "old one\nold two\n");
		const result = await run(["sign", "dist/a-1.0.0.tgz"], env, cwd);
		expect(result.code).toBe(0);
		expect(readFileSync(sigPath, "utf8")).toMatch(SIGNATURE_LINE);
		expect(result.err).toBe("abaikit sign: the earlier SHA256SUMS.sig held 2 signatures; the new one holds one\n");
	});

	test("says what the replaced pair held that the new one does not", async () => {
		const { cwd, env } = setup();
		await keygen(env, cwd);
		const { dist } = packages(cwd);
		expect((await run(["sign", "dist/a-1.0.0.tgz", "dist/b-1.0.0.tgz"], env, cwd)).code).toBe(0);
		const sigPath = join(dist, "SHA256SUMS.sig");
		writeFileSync(sigPath, `${readFileSync(sigPath, "utf8")}${readFileSync(sigPath, "utf8")}`);
		const result = await run(["sign", "dist/a-1.0.0.tgz"], env, cwd);
		expect(result.code).toBe(0);
		expect(result.err).toBe(
			"abaikit sign: the earlier SHA256SUMS also named b-1.0.0.tgz; they are not in the new one\n" +
				"abaikit sign: the earlier SHA256SUMS.sig held 2 signatures; the new one holds one\n",
		);
		expect(readFileSync(join(dist, "SHA256SUMS"), "utf8")).toBe(
			`${sha256(join(dist, "a-1.0.0.tgz"))}  a-1.0.0.tgz\n`,
		);
	});

	test("refuses its own output as a package, writing nothing", async () => {
		const { cwd, env } = setup();
		await keygen(env, cwd);
		const { dist } = packages(cwd);
		expect((await run(["sign", "dist/a-1.0.0.tgz"], env, cwd)).code).toBe(0);
		const sums = readFileSync(join(dist, "SHA256SUMS"));
		const sig = readFileSync(join(dist, "SHA256SUMS.sig"));
		const result = await run(["sign", "dist/a-1.0.0.tgz", "dist/SHA256SUMS"], env, cwd);
		expect(result.code).toBe(1);
		expect(result.err).toBe("abaikit sign: SHA256SUMS: this is the tool's own output, not a package\n");
		expect(readFileSync(join(dist, "SHA256SUMS")).equals(sums)).toBe(true);
		expect(readFileSync(join(dist, "SHA256SUMS.sig")).equals(sig)).toBe(true);
	});

	test("writes the pair all or nothing", async () => {
		const { cwd, env } = setup();
		await keygen(env, cwd);
		const { dist } = packages(cwd);
		mkdirSync(join(dist, "SHA256SUMS.sig"));
		const result = await run(["sign", "dist/a-1.0.0.tgz"], env, cwd);
		expect(result.code).toBe(1);
		expect(result.err.startsWith(`abaikit sign: ${dist}: `)).toBe(true);
		expect(existsSync(join(dist, "SHA256SUMS"))).toBe(false);
		expect(readdirSync(dist).filter((name) => name.endsWith(".tmp"))).toEqual([]);
	});

	test("--add signs only a SHA256SUMS the updater would read", async () => {
		const { cwd, env } = setup();
		await keygen(env, cwd);
		const { dist } = packages(cwd);
		const sumsPath = join(dist, "SHA256SUMS");
		const sigPath = join(dist, "SHA256SUMS.sig");
		writeFileSync(sigPath, "earlier\n");
		const hash = "0".repeat(64);
		for (const text of ["", `${hash} *a.tgz\n`, `${hash} a.tgz\n`]) {
			writeFileSync(sumsPath, text);
			const result = await run(["sign", "--add", "--out", "dist"], env, cwd);
			expect(result.code, JSON.stringify(text)).toBe(1);
			expect(result.err).toBe(`abaikit sign: ${sumsPath}: not a SHA256SUMS this tool wrote\n`);
			expect(readFileSync(sigPath, "utf8")).toBe("earlier\n");
		}
		writeFileSync(sumsPath, `${hash}  a.tgz\r\n${hash}  b.tgz\r\n`);
		const crlf = await run(["sign", "--add", "--out", "dist"], env, cwd);
		expect(crlf.code).toBe(0);
		expect(crlf.out).toMatch(/^signing: a\.tgz, b\.tgz\nadded a signature by /);
	});
});

describe("the arguments of keygen, pubkey and sign", () => {
	test("parses each verb with every flag", () => {
		expect(parseArgs(["keygen", "--key", "k"])).toEqual({ verb: "keygen", key: "k" });
		expect(parseArgs(["keygen"])).toEqual({ verb: "keygen" });
		expect(parseArgs(["pubkey", "--key=k"])).toEqual({ verb: "pubkey", key: "k" });
		expect(parseArgs(["sign", "--key", "k", "--out", "o", "a.tgz", "b.tgz"])).toEqual({
			verb: "sign",
			key: "k",
			out: "o",
			add: false,
			files: ["a.tgz", "b.tgz"],
		});
		expect(parseArgs(["sign", "--add", "--key", "k", "--out", "o"])).toEqual({
			verb: "sign",
			key: "k",
			out: "o",
			add: true,
			files: [],
		});
		expect(() => parseArgs(["keygen", "x"])).toThrow(/^unexpected argument x$/);
		expect(() => parseArgs(["pubkey", "x"])).toThrow(/^unexpected argument x$/);
	});
});

describe("sign and what an installed copy takes", () => {
	test("an npm package that does not carry its dependencies is not signed", async () => {
		const { cwd, env } = setup();
		await keygen(env, cwd);
		const dependencies = { "dep-a": "1.0.0" };
		const cases: [string, Buffer, RegExp][] = [
			["plain", npmPack({ name: "p", version: "1.0.0", dependencies }), /does not carry its dependencies \(dep-a\)/],
			[
				"unlisted",
				npmPack({ name: "p", version: "1.0.0", dependencies }, [["package/node_modules/dep-a/package.json", "{}"]]),
				/does not carry its dependencies \(dep-a\)/,
			],
			[
				"optional",
				npmPack({ name: "p", version: "1.0.0", optionalDependencies: dependencies, bundleDependencies: true }),
				/does not carry its dependencies \(dep-a\)/,
			],
			["garbage", Buffer.from("not a package"), /it is not an npm package/],
		];
		for (const [name, bytes, expected] of cases) {
			const dir = join(cwd, name);
			mkdirSync(dir);
			writeFileSync(join(dir, "p-1.0.0.tgz"), bytes);
			const result = await run(["sign", `${name}/p-1.0.0.tgz`], env, cwd);
			expect(result.code, name).toBe(1);
			expect(result.err, name).toMatch(expected);
			expect(existsSync(join(dir, "SHA256SUMS")), name).toBe(false);
		}
	});

	test("an npm package that carries what it names is signed, and a package of another kind is not looked into", async () => {
		const { cwd, env } = setup();
		await keygen(env, cwd);
		mkdirSync(join(cwd, "ok"));
		writeFileSync(
			join(cwd, "ok/p-1.0.0.tgz"),
			npmPack({ name: "p", version: "1.0.0", dependencies: { "dep-a": "1.0.0" }, bundleDependencies: true }, [
				["package/node_modules/dep-a/package.json", "{}"],
			]),
		);
		// a Rust abaigram's package: its own format, checked by abaikit-rs pack
		writeFileSync(join(cwd, "ok/q-1.0.0-aarch64-apple-darwin.tar.gz"), "not looked into");
		const result = await run(["sign", "ok/p-1.0.0.tgz", "ok/q-1.0.0-aarch64-apple-darwin.tar.gz"], env, cwd);
		expect(result.code).toBe(0);
		expect(readFileSync(join(cwd, "ok/SHA256SUMS"), "utf8").split("\n").filter(Boolean)).toHaveLength(2);
	});
});
