// A program that declares `update`, for the entry's tests: it says when it
// starts and when it reaches its own work, so a test sees a second start.
import { createAbaigram, runEntry } from "../../src/index.ts";

const app = createAbaigram(
	{
		name: "updating",
		entry: "node updating-program.ts abai",
		modes: ["turns"],
		update: {
			source: "https://git.example.com/abaigrams/updating",
			keys: [`ed25519:${"A".repeat(43)}=`],
		},
	},
	{ root: import.meta.dirname, ...(process.env.TEST_AUDIT ? { auditPath: process.env.TEST_AUDIT } : {}) },
);

const args = process.argv.slice(2);
console.log(`started pid=${process.pid} updated=${process.env.ABAI_UPDATED ?? ""} args=${args.join(",")}`);
const code = await runEntry(app, args);
if (code >= 0) process.exit(code);
console.log("worked");
