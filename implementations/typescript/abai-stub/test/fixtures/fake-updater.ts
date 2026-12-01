// An updater that does what the test's environment says, in place of the
// harness package's: it notes each call in a file and answers a status.
import { appendFileSync } from "node:fs";

interface Request {
	manifest: { name: string; update?: { source: string } };
	script: string;
	mode: string;
	say(line: string): void;
	audit?(entry: { version: string; outcome: string; from: string; source: string }): void;
}

export async function runUpdate(request: Request): Promise<{ status: string }> {
	const log = process.env.FAKE_UPDATER_LOG;
	if (log) appendFileSync(log, `${JSON.stringify({ mode: request.mode, script: request.script })}\n`);
	const status = process.env.FAKE_UPDATE_STATUS ?? "current";
	if (status === "updated") {
		request.say(`${request.manifest.name}: updating 0.1.0 to 0.2.0`);
		request.audit?.({
			version: "0.2.0",
			outcome: "ok",
			from: "0.1.0",
			source: request.manifest.update?.source ?? "",
		});
	}
	return { status };
}

export function describeUpdate(name: string, outcome: { status: string }): string {
	return `${name}: fake ${outcome.status}`;
}
