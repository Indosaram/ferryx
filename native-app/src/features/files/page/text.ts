import { splitPreviewLines } from "../../../../../ui/src/lib/previewMarkdown";
import { highlightLines, languageForPath } from "../../../../../ui/src/lib/previewHighlight";

import type { PageDocument } from "../protocol";
import type { View } from "./bridge";
import { h } from "./dom";
import { finder } from "./find";

/** Lines that are laid out together; parts that are off the screen cost nothing until they near it. */
const CHUNK = 100;

/** Like the file on disk: a final line break ends the last line, it does not start another. */
export function linesOf(text: string): string[] {
  if (text === "") return [];
  const lines = splitPreviewLines(text);
  if (lines.length > 1 && lines.at(-1) === "") lines.pop();
  return lines;
}

const fill = (line: HTMLElement, text: string) => void (line.textContent = text === "" ? "\n" : text);

/** Code with numbered lines. Returns the element and the lines in it. */
export function codeBlock(text: string, language: string | null, numbered: boolean): { code: HTMLElement; lines: HTMLElement[] } {
  const lines = linesOf(text).map((source, index) => {
    const line = h("div", { class: "line", "data-line": String(index + 1) });
    fill(line, source);
    return line;
  });
  const code = h("div", { class: numbered ? "code numbered" : "code", role: "document" });
  code.style.setProperty("--digits", String(String(lines.length).length));
  for (let at = 0; at < lines.length; at += CHUNK) {
    const part = lines.slice(at, at + CHUNK);
    const chunk = h("div", { class: "chunk" }, ...part);
    chunk.style.setProperty("--lines", String(part.length));
    code.append(chunk);
  }
  const colored = language === null ? null : highlightLines(text, language);
  // highlight.js escapes the text and adds nothing but its own spans.
  if (colored) for (const [index, line] of lines.entries()) if (colored[index]) line.innerHTML = colored[index];
  return { code, lines };
}

export function openText(content: Extract<PageDocument, { kind: "text" }>, root: HTMLElement): View {
  const { code, lines } = codeBlock(content.text, languageForPath(content.name) ?? content.language, true);
  root.append(code);
  const show = (number: number) => {
    const line = lines[Math.min(number, lines.length) - 1];
    if (!line) return;
    root.querySelector(".focused")?.classList.remove("focused");
    line.classList.add("focused");
    line.scrollIntoView({ block: "center" });
  };
  if (content.line !== null) requestAnimationFrame(() => show(content.line ?? 1));
  return {
    find: finder(root).find,
    wrap: ({ on }) => void code.classList.toggle("wrapped", on),
    line: ({ line }) => show(line),
  };
}
