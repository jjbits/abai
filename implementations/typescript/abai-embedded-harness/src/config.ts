// Machine-level configuration (abaigrammar section 9): one place per user,
// shared by every abaigram on the machine. `config.json` names the default
// provider and model and the connect timeout; `credentials.json`, mode
// 0600, holds one credential per provider in the shape the model layer
// stores. `ABAI_HOME` relocates the directory (tests, several setups).
import { randomUUID } from "node:crypto";
import {
	chmodSync,
	closeSync,
	existsSync,
	mkdirSync,
	openSync,
	readFileSync,
	renameSync,
	statSync,
	unlinkSync,
	writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join } from "node:path";
import type { AuthOperationOptions, Credential, CredentialInfo, CredentialStore } from "@arx-06/ai";

export const ENV_HOME = "ABAI_HOME";
export const CONFIG_FILE = "config.json";
export const CREDENTIALS_FILE = "credentials.json";
export const DEFAULT_CONNECT_TIMEOUT_MS = 30_000;

export interface AbaiConfig {
	/** The default provider, such as `anthropic` or `freetoken`. */
	provider?: string;
	/** The default model id within the provider. */
	model?: string;
	/** How long the first contact with the model may take before the harness detaches (section 4.3). */
	connectTimeoutMs: number;
	/** Provider settings that are not secrets. */
	providers?: Record<string, Record<string, string>>;
	/** The aiip binary that runs this machine's network identities (abaigrammar section 7, `network`). */
	aiip?: { bin?: string; [key: string]: unknown };
	/** A stable id for this installation, made by the first login that asks for one (OpenAI's do). */
	deviceId?: string;
	/** Whether an abaigram may update itself at start (abaigrammar section 4.6); on unless false. */
	autoupdate?: boolean;
	/** Top-level fields this harness does not know, kept as they are when the file is rewritten. */
	extra?: Record<string, unknown>;
}

/** The top-level keys this harness reads itself; every other key is kept in `extra`. */
const KNOWN_KEYS = new Set(["provider", "model", "connectTimeoutMs", "providers", "aiip", "deviceId", "autoupdate"]);

/** Whether updates at start are on: yes unless the configuration says false. */
export function autoupdateEnabled(config: AbaiConfig): boolean {
	return config.autoupdate !== false;
}

/** The configuration directory: `ABAI_HOME`, else `~/.abai`. */
export function abaiHome(env: NodeJS.ProcessEnv = process.env): string {
	const explicit = env[ENV_HOME]?.trim();
	if (explicit) return explicit;
	return join(env.HOME && env.HOME !== "" ? env.HOME : homedir(), ".abai");
}

/** Parse a private file; a corrupt one is reported by name only, never by a window of its text. */
function readJson(path: string): unknown {
	if (!existsSync(path)) return undefined;
	try {
		return JSON.parse(readFileSync(path, "utf8"));
	} catch {
		throw new Error(`${basename(path)} is not valid JSON`);
	}
}

/** The directory exists and is private, whether it was created now or earlier by something looser. */
function ensurePrivateDir(dir: string): void {
	mkdirSync(dir, { recursive: true, mode: 0o700 });
	if ((statSync(dir).mode & 0o077) !== 0) chmodSync(dir, 0o700);
}

/** Write a file atomically with a private mode. */
function writePrivate(path: string, text: string): void {
	ensurePrivateDir(dirname(path));
	const temp = `${path}.${process.pid}.tmp`;
	writeFileSync(temp, text, { mode: 0o600 });
	renameSync(temp, path);
}

/** A lock file taken with O_EXCL around a read-modify-write, with a bounded wait; stale locks are reclaimed. */
async function withFileLock<T>(path: string, task: () => Promise<T>): Promise<T> {
	const lock = `${path}.lock`;
	ensurePrivateDir(dirname(path));
	const deadline = Date.now() + 5_000;
	while (true) {
		try {
			closeSync(openSync(lock, "wx", 0o600));
			break;
		} catch (error) {
			if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error;
			try {
				if (Date.now() - statSync(lock).mtimeMs > 10_000) unlinkSync(lock); // a crashed writer's lock
			} catch {
				// gone already
			}
			if (Date.now() > deadline) throw new Error(`${basename(path)} is locked by another writer`);
			await new Promise((done) => setTimeout(done, 10));
		}
	}
	try {
		return await task();
	} finally {
		try {
			unlinkSync(lock);
		} catch {
			// already released
		}
	}
}

export function readConfig(home: string): AbaiConfig {
	const raw = readJson(join(home, CONFIG_FILE));
	// a missing file is an empty configuration; a file that is not an object is refused, as one that is not JSON is
	if (raw !== undefined && (typeof raw !== "object" || raw === null || Array.isArray(raw))) {
		throw new Error(`${CONFIG_FILE} is not a JSON object`);
	}
	const record = (raw ?? {}) as Record<string, unknown>;
	const timeout = record.connectTimeoutMs;
	let aiip: AbaiConfig["aiip"];
	if (typeof record.aiip === "object" && record.aiip !== null && !Array.isArray(record.aiip)) {
		const { bin, ...rest } = record.aiip as Record<string, unknown>;
		aiip = typeof bin === "string" ? { ...rest, bin } : rest;
		// nothing usable in it: read as absent, so a rewrite does not keep an empty object
		if (Object.keys(aiip).length === 0) aiip = undefined;
	}
	// fromEntries makes each an own field, `__proto__` included, where an assignment would not
	const extra: Record<string, unknown> = Object.fromEntries(
		Object.entries(record).filter(([key]) => !KNOWN_KEYS.has(key)),
	);
	return {
		...(typeof record.provider === "string" ? { provider: record.provider } : {}),
		...(typeof record.model === "string" ? { model: record.model } : {}),
		connectTimeoutMs: typeof timeout === "number" && timeout > 0 ? timeout : DEFAULT_CONNECT_TIMEOUT_MS,
		...(typeof record.providers === "object" && record.providers !== null
			? { providers: record.providers as Record<string, Record<string, string>> }
			: {}),
		...(aiip !== undefined ? { aiip } : {}),
		...(typeof record.deviceId === "string" && record.deviceId !== "" ? { deviceId: record.deviceId } : {}),
		// the person's off switch: a value that is not true reads as off, never as the default
		...(record.autoupdate === undefined ? {} : { autoupdate: record.autoupdate === true }),
		...(Object.keys(extra).length > 0 ? { extra } : {}),
	};
}

/** One flat object: the unknown fields first, then the known ones, which win over a same-named unknown field. */
export function writeConfig(home: string, config: AbaiConfig): void {
	const { extra, ...known } = config;
	const flat: Record<string, unknown> = Object.fromEntries([
		...Object.entries(extra ?? {}).filter(([key]) => !Object.hasOwn(known, key)),
		...Object.entries(known),
	]);
	writePrivate(join(home, CONFIG_FILE), `${JSON.stringify(flat, null, 2)}\n`);
}

/** This installation's device id: read from the configuration, else made once and kept there. */
export function deviceIdFor(home: string): string {
	const config = readConfig(home);
	if (config.deviceId) return config.deviceId;
	const deviceId = randomUUID();
	writeConfig(home, { ...config, deviceId });
	return deviceId;
}

/**
 * Credentials in a private file, read fresh on every access so another
 * process's `config` command is seen at once, written atomically. Every
 * write goes through one chain in this process and a lock file across
 * processes, and re-reads the file right before writing, so a write to
 * one provider never loses another's.
 */
export class FileCredentialStore implements CredentialStore {
	readonly path: string;
	private chain: Promise<unknown> = Promise.resolve();

	constructor(home: string) {
		this.path = join(home, CREDENTIALS_FILE);
	}

	private load(): Record<string, Credential> {
		const raw = readJson(this.path);
		return typeof raw === "object" && raw !== null ? (raw as Record<string, Credential>) : {};
	}

	private save(all: Record<string, Credential>): void {
		writePrivate(this.path, `${JSON.stringify(all, null, 2)}\n`);
	}

	private serialize<T>(task: () => Promise<T>): Promise<T> {
		const run = (): Promise<T> => withFileLock(this.path, task);
		const next = this.chain.then(run, run);
		this.chain = next.catch(() => undefined);
		return next;
	}

	async read(providerId: string, _options?: AuthOperationOptions): Promise<Credential | undefined> {
		return this.load()[providerId];
	}

	async list(_options?: AuthOperationOptions): Promise<readonly CredentialInfo[]> {
		return Object.entries(this.load()).map(([providerId, credential]) => ({ providerId, type: credential.type }));
	}

	modify(
		providerId: string,
		fn: (current: Credential | undefined) => Promise<Credential | undefined>,
		_options?: AuthOperationOptions,
	): Promise<Credential | undefined> {
		return this.serialize(async () => {
			const current = this.load()[providerId];
			const next = await fn(current);
			if (next === undefined) return current;
			const all = this.load(); // re-read: another provider's write may have landed while fn ran
			all[providerId] = next;
			this.save(all);
			return next;
		});
	}

	delete(providerId: string, _options?: AuthOperationOptions): Promise<void> {
		return this.serialize(async () => {
			const all = this.load();
			if (!(providerId in all)) return;
			delete all[providerId];
			this.save(all);
		});
	}
}
