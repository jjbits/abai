// The TypeScript twin of the cross-check. Its declarations and its run match
// implementations/rust/cross-twin; the driver in implementations/cross-check
// runs both and compares their answers.
//
//   node twin.ts [--ticks N]        run the program
//   node twin.ts abai manifest
import { dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { type CellHandle, createAbaigram, runEntry } from "@abaigram/abai-stub";

let count = 0;
let label = "count";
let countCell: CellHandle<number> | undefined;

function setCount(to: number): number {
	const was = count;
	count = to;
	countCell?.set(to);
	return was;
}

function toParam(params: Record<string, unknown>): number {
	const to = params.to;
	if (typeof to !== "number" || !Number.isInteger(to)) throw new Error("to is not a whole number");
	return to;
}

const app = declare();

/** The twin's declarations; a bad one ends the program with exit code 2, as in the Rust twin. */
function declare() {
	try {
		return createAbaigram(
			{
				name: "twin",
				entry: "node twin.ts abai",
				modes: ["turns", "sidecar"],
				check: { run: "node twin.ts" },
				content: {
					identity: "abai/identity.md",
					install: "abai/install.md",
					use: "abai/use.md",
					turns: "abai/turns",
				},
				audit: { path: "./audit.jsonl" },
				cells: {
					count: { type: "int", access: "read", doc: "How far the counter has got." },
					step: { type: "int", access: "readwrite", default: 1, range: [1, 100], doc: "How much each tick adds." },
					limit: {
						type: "int",
						access: "readwrite",
						default: 50,
						policy: "confirm",
						doc: "Where the count stops.",
					},
					label: {
						type: "string",
						access: "readwrite",
						default: "count",
						max: 64,
						doc: "The word printed beside the count.",
						onChange: (value) => {
							if (value === "") throw new Error("the label cannot be empty");
							label = String(value);
						},
					},
				},
				events: {
					milestone: {
						payload: { count: "int", label: { type: "string", max: 64 } },
						wakes: "always",
						doc: "The count passed a multiple of ten.",
					},
					tick: { payload: { count: "int" }, doc: "One tick." },
				},
				capabilities: {
					reset: {
						params: { to: "int" },
						result: { was: "int" },
						effect: "mutate",
						policy: "auto",
						example: { to: 0 },
						doc: "Set the count back to a value.",
						handler: (params) => ({ was: setCount(toParam(params)) }),
					},
					peek: {
						params: {},
						result: { count: "int" },
						effect: "read",
						example: {},
						doc: "Read the count.",
						handler: () => ({ count }),
					},
					careful: {
						params: { to: "int" },
						result: { was: "int" },
						effect: "mutate",
						policy: "confirm",
						example: { to: 1 },
						doc: "Set the count, with the person's consent.",
						handler: (params) => ({ was: setCount(toParam(params)) }),
					},
					wipe: {
						params: {},
						result: {},
						effect: "mutate",
						policy: "forbid",
						doc: "Forbidden to the agent.",
						handler: () => ({}),
					},
				},
				decisions: {
					on_limit: {
						context: { count: "int" },
						options: ["wrap", "stop"],
						default: "stop",
						timeout: "5s",
						doc: "Asked when the count reaches its limit.",
					},
					never: {
						context: {},
						options: ["a", "b"],
						default: "a",
						policy: "forbid",
						timeout: "5s",
						doc: "Never put to the agent.",
					},
				},
				turns: {
					every_ten: { timeout: "30s", doc: "After each ten ticks." },
				},
			},
			{ root: dirname(fileURLToPath(import.meta.url)) },
		);
	} catch (error) {
		console.error(`twin: ${error instanceof Error ? error.message : String(error)}`);
		process.exit(2);
	}
}

try {
	countCell = app.cell<number>("count");
} catch {
	// as in the Rust twin: without the cell the count is kept, not published
}

const args = process.argv.slice(2);
const code = await runEntry(app, args);
if (code >= 0) process.exit(code);

const ticks = ticksOf(args) ?? 30;

/** The value after `--ticks` when it is digits only and at most 2^53 - 1, as in the Rust twin. */
function ticksOf(list: string[]): number | undefined {
	const at = list.indexOf("--ticks");
	const text = at >= 0 ? list[at + 1] : undefined;
	if (text === undefined || !/^[0-9]+$/.test(text)) return undefined;
	const value = Number(text);
	return Number.isSafeInteger(value) ? value : undefined;
}

const handles = (() => {
	try {
		return {
			step: app.knob<number>("step"),
			limit: app.knob<number>("limit"),
			tickEvent: app.event("tick"),
			milestone: app.event("milestone"),
		};
	} catch (error) {
		console.error(`twin: ${error instanceof Error ? error.message : String(error)}`);
		process.exit(2);
	}
})();
const { step, limit, tickEvent, milestone } = handles;

for (let tick = 1; tick <= ticks; tick++) {
	const before = count;
	const now = before + step.get();
	setCount(now);
	tickEvent.emit({ count: now });
	if (Math.trunc(now / 10) !== Math.trunc(before / 10)) milestone.emit({ count: now, label });
	if (tick === 1) await app.decide<string>("never", {});
	if (now >= limit.get()) {
		if ((await app.decide<string>("on_limit", { count: now })) === "wrap") setCount(0);
		else break;
	}
	if (tick % 10 === 0) await app.turn("every_ten");
	app.safepoint();
}
console.log(`twin: count ${count}`);
