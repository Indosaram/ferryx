import { parseNotebook, stripAnsi, type NotebookOutput } from "../../../../../ui/src/lib/ipynbParse";

import { openLinksInApp, send, type View, words } from "./bridge";
import { button, h } from "./dom";
import { finder } from "./find";
import { openLightbox } from "./lightbox";
import { drawMarkdown } from "./markdown";
import { codeBlock } from "./text";

const POLICY = "default-src 'none'; style-src 'unsafe-inline'; img-src data:";

/** HTML a notebook produced. Its frame runs no script, loads nothing and has no origin. */
function frame(html: string): HTMLElement {
  const box = h("iframe", { sandbox: "", class: "output-frame", title: words().output });
  box.srcdoc = `<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="${POLICY}"><style>body{margin:8px;font:14px system-ui;background:#fff;color:#111}table{border-collapse:collapse}td,th{border:1px solid #ccc;padding:4px 8px}</style>${html}`;
  return box;
}

function outputOf(output: NotebookOutput): HTMLElement {
  switch (output.kind) {
    case "text":
      return h("pre", {}, stripAnsi(output.text));
    case "error":
      return h("pre", { class: "failure" }, `${output.name}: ${stripAnsi(output.message)}`);
    case "html":
      return frame(output.html);
    case "image": {
      const src = `data:${output.mime};base64,${output.base64}`;
      return button(words().expandImage, "picture", () => openLightbox(src, words().output), h("img", { src, alt: words().output }));
    }
  }
}

export function openNotebook(text: string, root: HTMLElement): View {
  const notebook = parseNotebook(text);
  if (!notebook) {
    root.append(codeBlock(text, "json", true).code);
    return { find: finder(root).find };
  }
  const cells = h("div", { class: "notebook" });
  root.append(cells);
  const ids = new Map<string, number>();
  const headings = [];
  const search = finder(cells);
  for (const cell of notebook.cells) {
    if (cell.kind === "markdown") {
      const prose = h("article", { class: "prose" });
      headings.push(...drawMarkdown(cell.source, prose, ids));
      cells.append(prose);
      continue;
    }
    const count = cell.executionCount === null ? " " : String(cell.executionCount);
    const block = h(
      "section",
      { class: "cell-block" },
      h("div", { class: "cell-bar" }, h("span", {}, `${words().input} [${count}]`), button(words().copyCode, "copy", () => send({ on: "copy", what: "code", text: cell.source }), words().copyCode)),
      codeBlock(cell.source, cell.kind === "code" ? notebook.language : null, false).code,
    );
    if (cell.outputs.length > 0) {
      const outputs = h("div", { class: "outputs" }, ...cell.outputs.map(outputOf));
      const toggle = button(words().hideOutput, "toggle", () => {
        outputs.hidden = !outputs.hidden;
        const label = outputs.hidden ? words().showOutput : words().hideOutput;
        toggle.textContent = label;
        toggle.setAttribute("aria-label", label);
        toggle.setAttribute("aria-expanded", String(!outputs.hidden));
        search.refresh();
      }, words().hideOutput);
      toggle.setAttribute("aria-expanded", "true");
      block.append(toggle, outputs);
    }
    cells.append(block);
  }
  openLinksInApp(cells);
  send({ on: "outline", headings });
  return { find: search.find, jump: ({ id }) => Array.from(cells.querySelectorAll("[id]")).find((el) => el.id === id)?.scrollIntoView({ block: "start" }) };
}
