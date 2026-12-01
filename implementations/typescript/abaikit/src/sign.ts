// abaikit keygen, pubkey and sign: the key that signs an abaigram's
// releases, and the signed SHA256SUMS of a release (section 4.6, "A
// release."). They need no app, no harness and no model.
import { createHash, createPrivateKey, createPublicKey, generateKeyPairSync, type KeyObject, sign } from "node:crypto";
import {
	chmodSync,
	createReadStream,
	existsSync,
	mkdirSync,
	readFileSync,
	renameSync,
	rmSync,
	statSync,
	writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { packageProblem } from "@abaigram/abai-embedded-harness/update";
import type { ParsedArgs } from "./bin.ts";
import { type AbaikitIo, errorMessage } from "./io.ts";

/** A package's file name in `SHA256SUMS`. */
const PACKAGE_NAME = /^[A-Za-z0-9][A-Za-z0-9._-]*$/;

/** A line of a `SHA256SUMS` this tool writes, and the updater reads. */
const SUMS_LINE = /^[0-9a-f]{64} {2}[A-Za-z0-9][A-Za-z0-9._-]*$/;

/** The tool's own output, never a package. */
const OUTPUT_NAMES: readonly string[] = ["SHA256SUMS", "SHA256SUMS.sig"];

/**
 * The key file: `--key` against the working directory, else `signing.key` in
 * abai's home. An `ABAI_HOME` or `HOME` that is empty or blank is unset.
 */
export function keyPath(key: string | undefined, io: AbaikitIo): string {
	if (key !== undefined) return resolve(io.cwd, key);
	const abaiHome = io.env.ABAI_HOME?.trim();
	if (abaiHome) return join(abaiHome, "signing.key");
	const home = io.env.HOME?.trim();
	return join(home ? home : homedir(), ".abai", "signing.key");
}

/** The package names of a `SHA256SUMS` this tool wrote, or undefined when it is not one. */
function sumsNames(text: string): string[] | undefined {
	if (text === "" || !text.endsWith("\n")) return undefined;
	const lines = text
		.slice(0, -1)
		.split("\n")
		.map((line) => line.replace(/\r$/, ""));
	if (!lines.every((line) => SUMS_LINE.test(line))) return undefined;
	return lines.map((line) => line.slice(66));
}

/** The names an earlier `SHA256SUMS` lists, as far as they can be read; none when there is no such file. */
function earlierNames(path: string): string[] {
	let text: string;
	try {
		text = readFileSync(path, "utf8");
	} catch {
		return [];
	}
	return text
		.split("\n")
		.map((line) => /^[0-9a-f]{64} [ *](.+)$/.exec(line.replace(/\r$/, ""))?.[1])
		.filter((name): name is string => name !== undefined);
}

/** How many signatures an earlier `SHA256SUMS.sig` holds: its non-blank lines. */
function earlierSignatures(path: string): number {
	try {
		return readFileSync(path, "utf8")
			.split("\n")
			.filter((line) => line.trim() !== "").length;
	} catch {
		return 0;
	}
}

function removeQuietly(path: string): void {
	try {
		rmSync(path, { force: true });
	} catch {
		// nothing to clean up
	}
}

/** `ed25519:` and the base64 of the 32-byte raw public key, as a manifest's update names it. */
export function publicKeyText(privateKey: KeyObject): string {
	const der = createPublicKey(privateKey).export({ format: "der", type: "spki" });
	return `ed25519:${der.subarray(-32).toString("base64")}`;
}

/** The private key in the file, or the reason it is not there. */
function readKey(path: string): { key: KeyObject } | { reason: string } {
	let pem: Buffer;
	try {
		pem = readFileSync(path);
	} catch (error) {
		const code = (error as NodeJS.ErrnoException).code;
		return { reason: code === "ENOENT" ? "no such file" : errorMessage(error) };
	}
	let key: KeyObject;
	try {
		key = createPrivateKey({ key: pem, format: "pem", type: "pkcs8" });
	} catch {
		return { reason: "not an ed25519 private key in PKCS#8 PEM" };
	}
	if (key.asymmetricKeyType !== "ed25519") return { reason: "not an ed25519 private key in PKCS#8 PEM" };
	return { key };
}

export function runKeygen(parsed: Extract<ParsedArgs, { verb: "keygen" }>, io: AbaikitIo): number {
	const path = keyPath(parsed.key, io);
	if (existsSync(path)) {
		io.err(`abaikit keygen: ${path} exists; a signing key is never overwritten`);
		return 1;
	}
	const { privateKey } = generateKeyPairSync("ed25519");
	const dir = dirname(path);
	const created = !existsSync(dir);
	mkdirSync(dir, { recursive: true, mode: 0o700 });
	// a directory keygen made is private whatever the umask; one that was there is left as it is
	if (created) chmodSync(dir, 0o700);
	try {
		// wx: a file made between the check and here is not overwritten either
		writeFileSync(path, privateKey.export({ type: "pkcs8", format: "pem" }), { flag: "wx", mode: 0o600 });
	} catch (error) {
		if ((error as NodeJS.ErrnoException).code === "EEXIST") {
			io.err(`abaikit keygen: ${path} exists; a signing key is never overwritten`);
			return 1;
		}
		throw error;
	}
	io.err(
		`the signing key is in ${path}; keep a copy somewhere safe: without it no installed copy accepts another release`,
	);
	io.out(`${publicKeyText(privateKey)}\n`);
	return 0;
}

export function runPubkey(parsed: Extract<ParsedArgs, { verb: "pubkey" }>, io: AbaikitIo): number {
	const path = keyPath(parsed.key, io);
	const read = readKey(path);
	if ("reason" in read) {
		io.err(`abaikit pubkey: ${path}: ${read.reason}`);
		return 1;
	}
	io.out(`${publicKeyText(read.key)}\n`);
	return 0;
}

/** The file's sha256 in lowercase hexadecimal, streamed, since a package may be large. */
function hashFile(path: string): Promise<string> {
	return new Promise((done, fail) => {
		const hash = createHash("sha256");
		const stream = createReadStream(path);
		stream.on("data", (chunk) => hash.update(chunk));
		stream.on("error", fail);
		stream.on("end", () => done(hash.digest("hex")));
	});
}

function isFile(path: string): boolean {
	try {
		return statSync(path).isFile();
	} catch {
		return false;
	}
}

function isDirectory(path: string): boolean {
	try {
		return statSync(path).isDirectory();
	} catch {
		return false;
	}
}

export async function runSign(parsed: Extract<ParsedArgs, { verb: "sign" }>, io: AbaikitIo): Promise<number> {
	const path = keyPath(parsed.key, io);
	const read = readKey(path);
	if ("reason" in read) {
		io.err(`abaikit sign: ${path}: ${read.reason}; make one with: abaikit keygen`);
		return 1;
	}
	const { key } = read;
	const signer = publicKeyText(key);
	if (parsed.add) {
		const out = resolve(io.cwd, parsed.out ?? ".");
		const sumsPath = join(out, "SHA256SUMS");
		const sigPath = join(out, "SHA256SUMS.sig");
		if (!isFile(sumsPath)) {
			io.err(`abaikit sign: ${sumsPath}: not found`);
			return 1;
		}
		const sums = readFileSync(sumsPath);
		const listed = sumsNames(sums.toString("utf8"));
		if (listed === undefined) {
			io.err(`abaikit sign: ${sumsPath}: not a SHA256SUMS this tool wrote`);
			return 1;
		}
		io.out(`signing: ${listed.join(", ")}\n`);
		const signature = sign(null, sums, key).toString("base64");
		let existing = existsSync(sigPath) ? readFileSync(sigPath, "utf8") : "";
		if (existing.split("\n").some((line) => line.replace(/\r$/, "") === signature)) {
			io.out(`${sigPath} already has the signature by ${signer}\n`);
			return 0;
		}
		if (existing !== "" && !existing.endsWith("\n")) existing += "\n";
		const temp = join(out, `.SHA256SUMS.sig.${process.pid}.tmp`);
		try {
			writeFileSync(temp, `${existing}${signature}\n`);
			renameSync(temp, sigPath);
		} catch (error) {
			removeQuietly(temp);
			io.err(`abaikit sign: ${out}: ${errorMessage(error)}`);
			return 1;
		}
		io.out(`added a signature by ${signer} to ${sigPath}\n`);
		return 0;
	}
	const files = parsed.files.map((file) => ({ given: file, path: resolve(io.cwd, file) }));
	const names = new Set<string>();
	for (const file of files) {
		if (OUTPUT_NAMES.includes(basename(file.path))) {
			io.err(`abaikit sign: ${basename(file.path)}: this is the tool's own output, not a package`);
			return 1;
		}
		if (!isFile(file.path)) {
			io.err(`abaikit sign: ${file.given}: not a file`);
			return 1;
		}
		const name = basename(file.path);
		if (names.has(name)) {
			io.err(`abaikit sign: two files are named ${name}`);
			return 1;
		}
		if (!PACKAGE_NAME.test(name)) {
			io.err(`abaikit sign: ${name}: a package's name is letters, digits, dots, dashes and underscores`);
			return 1;
		}
		names.add(name);
	}
	// an npm package that does not carry its dependencies is refused by every installed copy: said here, before it is signed
	for (const file of files) {
		if (!file.path.endsWith(".tgz")) continue;
		const problem = await packageProblem(file.path);
		if (problem !== undefined) {
			io.err(`abaikit sign: ${basename(file.path)}: ${problem}`);
			return 1;
		}
	}
	const out = parsed.out !== undefined ? resolve(io.cwd, parsed.out) : dirname(files[0].path);
	if (!isDirectory(out)) {
		io.err(`abaikit sign: ${out}: not a directory`);
		return 1;
	}
	const lines: { name: string; hash: string }[] = [];
	for (const file of files) lines.push({ name: basename(file.path), hash: await hashFile(file.path) });
	lines.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
	const sums = Buffer.from(lines.map((line) => `${line.hash}  ${line.name}\n`).join(""));
	const sumsPath = join(out, "SHA256SUMS");
	const sigPath = join(out, "SHA256SUMS.sig");
	const dropped = earlierNames(sumsPath).filter((name) => !names.has(name));
	const signatures = earlierSignatures(sigPath);
	// all or nothing: both are written aside, then put in place
	const sumsTemp = join(out, `.SHA256SUMS.${process.pid}.tmp`);
	const sigTemp = join(out, `.SHA256SUMS.sig.${process.pid}.tmp`);
	try {
		writeFileSync(sumsTemp, sums);
		writeFileSync(sigTemp, `${sign(null, sums, key).toString("base64")}\n`);
		renameSync(sigTemp, sigPath);
		renameSync(sumsTemp, sumsPath);
	} catch (error) {
		removeQuietly(sumsTemp);
		removeQuietly(sigTemp);
		io.err(`abaikit sign: ${out}: ${errorMessage(error)}`);
		return 1;
	}
	// a release is signed in one run, with all its packages: what the earlier pair held beyond this run is gone
	if (dropped.length > 0) {
		io.err(`abaikit sign: the earlier SHA256SUMS also named ${dropped.join(", ")}; they are not in the new one`);
	}
	if (signatures > 1) {
		io.err(`abaikit sign: the earlier SHA256SUMS.sig held ${signatures} signatures; the new one holds one`);
	}
	io.out(`wrote ${sumsPath} and ${sigPath}, signed by ${signer}\n`);
	return 0;
}
