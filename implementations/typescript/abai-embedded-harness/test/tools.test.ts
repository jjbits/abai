// The tool specifications apart from any front end: what consent each act
// needs, decided before anything reaches the program.
import { describe, expect, test } from "vitest";
import { Harness } from "../src/harness.ts";
import { defaultOptions } from "../src/options.ts";
import { asDeclared, HARNESS_TOOLS, type ToolFront } from "../src/tools.ts";

const tool = (name: string) => {
	const spec = HARNESS_TOOLS.find((t) => t.name === name);
	if (!spec) throw new Error(`no tool ${name}`);
	return spec;
};

describe("abai_lifecycle's consent", () => {
	test("stop and restart ask the person; with nobody to ask they are denied before the program is reached", async () => {
		// a harness attached to nothing: any op that reached it would fail with "not attached"
		const harness = new Harness(defaultOptions("session"));
		const noChannel: ToolFront = { form: "session", hasUI: false, confirm: async () => false };
		expect(await tool("abai_lifecycle").run(harness, { op: "stop", reason: "r" }, noChannel)).toBe(
			"lifecycle stop was not consented; nothing was done",
		);
		expect(await tool("abai_lifecycle").run(harness, { op: "restart", reason: "r" }, noChannel)).toBe(
			"lifecycle restart was not consented; nothing was done",
		);
		// a person who says no
		const refusing: ToolFront = { form: "session", hasUI: true, confirm: async () => false };
		expect(await tool("abai_lifecycle").run(harness, { op: "stop", reason: "r" }, refusing)).toMatch(/not consented/);
		// pause needs no consent, so it reaches the harness, which is attached to nothing
		await expect(tool("abai_lifecycle").run(harness, { op: "pause", reason: "r" }, noChannel)).rejects.toThrow(
			/needs the harness that launched the program/,
		);
		await expect(tool("abai_lifecycle").run(harness, { op: "status", reason: "r" }, noChannel)).rejects.toThrow(
			/not attached/,
		);
	});

	test("under the MCP form the client's consent stands, and a person who says yes is approved", async () => {
		const harness = new Harness(defaultOptions("session"));
		const mcp: ToolFront = { form: "mcp", hasUI: false, confirm: async () => false };
		// consent auto: the op reaches the harness, which is attached to nothing
		await expect(tool("abai_lifecycle").run(harness, { op: "stop", reason: "r" }, mcp)).rejects.toThrow(
			/not attached/,
		);
		const agreeing: ToolFront = { form: "session", hasUI: true, confirm: async () => true };
		await expect(tool("abai_lifecycle").run(harness, { op: "stop", reason: "r" }, agreeing)).rejects.toThrow(
			/not attached/,
		);
	});
});

describe("a knob's value written as text", () => {
	// the same cases as the Rust harness's `as_declared`: the two read text the same way
	test("is read as the knob's declared type, and left alone when it does not read as one", () => {
		expect(asDeclared("int", "7")).toBe(7);
		expect(asDeclared("int", "-12")).toBe(-12);
		expect(asDeclared("int", "9007199254740991")).toBe(9007199254740991);
		expect(asDeclared("int", "007")).toBe(7);
		for (const left of [
			"",
			"-",
			"7.0",
			"+7",
			" 7",
			"7 ",
			"0x7",
			"seven",
			"9007199254740992",
			"1e3",
			"--1",
			"7\n",
			"７",
		]) {
			expect(asDeclared("int", left)).toBe(left);
		}
		expect(asDeclared("float", "0.5")).toBe(0.5);
		expect(asDeclared("float", "-.5")).toBe(-0.5);
		expect(asDeclared("float", "5.")).toBe(5);
		expect(asDeclared("float", "7")).toBe(7);
		expect(asDeclared("float", "1.e5")).toBe(100000);
		expect(asDeclared("float", "1E+5")).toBe(100000);
		expect(asDeclared("float", "1.5e3")).toBe(1500);
		expect(asDeclared("float", "2E-2")).toBe(0.02);
		for (const left of [
			"",
			".",
			"-",
			"1e",
			"e5",
			"+1",
			"1.2.3",
			"inf",
			"NaN",
			"1e999",
			"0x1p3",
			"1 ",
			"1e-",
			"1e+",
			"--1",
			"1e5e5",
			"1e+-5",
			"-.e5",
		]) {
			expect(asDeclared("float", left)).toBe(left);
		}
		expect(asDeclared("bool", "true")).toBe(true);
		expect(asDeclared("bool", "false")).toBe(false);
		expect(asDeclared("bool", "True")).toBe("True");
		expect(asDeclared("bool", "1")).toBe("1");
		// text stays text for a knob of text, and what is not text is not touched
		expect(asDeclared("string", "7")).toBe("7");
		expect(asDeclared("enum", "true")).toBe("true");
		expect(asDeclared("int", 7.5)).toBe(7.5);
		expect(asDeclared(undefined, "7")).toBe("7");
	});
});
