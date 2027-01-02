import { describe, expect, it } from "vitest";
import { terminalPaste } from "./terminalPaste";

describe("terminalPaste", () => {
  it("leaves a plain line alone and brackets what has line breaks", () => {
    expect(terminalPaste("ls -l 한글", false)).toBe("ls -l 한글");
    expect(terminalPaste("a\r\nb\rc", false)).toBe("\x1b[200~a\nb\nc\x1b[201~");
  });
  it("brackets a line for a program that asked for it", () => {
    expect(terminalPaste("ls", true)).toBe("\x1b[200~ls\x1b[201~");
  });
  it("cannot be ended or steered from inside", () => {
    expect(terminalPaste("a\x1b[20\x1b[201~1~\x03\u009bb", true)).toBe("\x1b[200~a [20 [201~1~ b\x1b[201~");
  });
  it("sends nothing for nothing", () => {
    expect(terminalPaste("\u0080", true)).toBe("");
  });
});
