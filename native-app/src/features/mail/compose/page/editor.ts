// The mail editor inside the app: one document that scrolls by itself. ../EditorPage.tsx shows it.
import { Editor } from "@tiptap/core";

import { buildQuoteHtml, buildSignatureHtml, plainTextToHtml, replaceSignatureHtml } from "../../../../../../packages/mail-editor/src/body";
import { mailExtensions } from "../../../../../../packages/mail-editor/src/extensions";
import type { SignatureBody } from "../../../../../../packages/mail-editor/src/types";
import { sanitizeEmailHtml } from "../../../../../../packages/mail-html/src/sanitizeHtml";
import { type EditorCommand, type EditorContent, type EditorEvent, type EditorLook, type EditorStart, type Mark, MARKS } from "../protocol";
import { composeWords } from "../words";

declare global {
  interface Window {
    ReactNativeWebView: { postMessage(message: string): void };
    ferryxCommand?: (command: EditorCommand) => void;
  }
}

/** So long a pause in the typing sends the text to the app, which saves it. */
const PAUSE_MS = 300;

const { start, look, plain: plainAtFirst } = JSON.parse(document.getElementById("document")!.textContent) as { start: EditorStart; look: EditorLook; plain: boolean };
const tell = (event: EditorEvent) => window.ReactNativeWebView.postMessage(JSON.stringify(event));

function bodyOf(from: EditorStart): string {
  if ("html" in from) return sanitizeEmailHtml(from.html);
  const written = from.text ? `<p>${plainTextToHtml(from.text)}</p>` : "<p></p>";
  return written + (from.signature ? buildSignatureHtml(from.signature) : "") + buildQuoteHtml(from.quote ?? undefined, composeWords.quoteHeader);
}

let plain = plainAtFirst;
let pause: ReturnType<typeof setTimeout> | undefined;
let lastState = "";

const root = document.getElementById("root")!;
const style = document.createElement("style");
document.head.append(style);

function dress({ scheme, fontSize, colors, placeholder }: EditorLook) {
  style.textContent = `
:root{color-scheme:${scheme}}
html,body{margin:0;height:100%;background:${colors.screen};-webkit-text-size-adjust:100%}
#root{min-height:100%;display:flex}
.ProseMirror{flex:1;min-width:0;box-sizing:border-box;min-height:100%;padding:12px 16px 24px;outline:none;color:${colors.text};caret-color:${colors.link};font:${fontSize}px/1.45 -apple-system,system-ui,sans-serif;overflow-wrap:anywhere;-webkit-tap-highlight-color:transparent}
.ProseMirror p{margin:0 0 .5em}
.ProseMirror a{color:${colors.link}}
.ProseMirror img{max-width:100%;height:auto}
.ProseMirror img.ProseMirror-selectednode{outline:2px solid ${colors.link}}
.ProseMirror pre{white-space:pre-wrap}
.ProseMirror table{max-width:100%;display:block;overflow-x:auto}
.ProseMirror blockquote{margin:.5em 0;padding-left:12px;border-left:3px solid ${colors.border}}
.ProseMirror [data-maho-signature],.ProseMirror p[data-maho-quote]{color:${colors.textSecondary}}
.empty::before{content:${JSON.stringify(placeholder)};position:absolute;color:${colors.textSecondary};pointer-events:none}`;
}
dress(look);

const editor = new Editor({
  element: root,
  extensions: mailExtensions(),
  content: bodyOf(start),
  editorProps: {
    attributes: { role: "textbox", "aria-multiline": "true", "aria-label": look.label, autocapitalize: "sentences" },
    // Formatting and pictures from elsewhere come along only where they can be kept.
    handlePaste(view, event) {
      if (!plain) return false;
      const text = event.clipboardData?.getData("text/plain");
      if (text) view.dispatch(view.state.tr.insertText(text));
      return true;
    },
  },
  onUpdate() {
    clearTimeout(pause);
    pause = setTimeout(() => tell({ on: "content", ...content() }), PAUSE_MS);
    hint();
  },
  onTransaction: () => showState(),
  onFocus: () => tell({ on: "focus", focused: true }),
  onBlur() {
    tellNow();
    tell({ on: "focus", focused: false });
  },
});

/** Where the signature or the quote begins. */
function ownEnd(): number {
  let end = editor.state.doc.content.size;
  editor.state.doc.forEach((node, at) => {
    if (at < end && (node.type.name === "mahoSignature" || node.type.name === "mahoQuoteHeader" || node.attrs["data-maho-quote"] || node.attrs.mahoQuote)) end = at;
  });
  return end;
}

const textBetween = (from: number, to: number) => editor.state.doc.textBetween(from, to, "\n\n", (leaf) => (leaf.type.name === "hardBreak" ? "\n" : ""));

function content(): EditorContent {
  const text = editor.getText();
  return { html: plain ? plainTextToHtml(text) : editor.getHTML(), text, own: textBetween(0, ownEnd()).trim() };
}

function tellNow(id?: number) {
  clearTimeout(pause);
  tell({ on: "content", ...content(), ...(id === undefined ? {} : { id }) });
}

function hint() {
  const first = editor.view.dom.firstElementChild;
  const empty = ownEnd() <= (editor.state.doc.firstChild?.nodeSize ?? 0) && !textBetween(0, ownEnd()).trim() && !editor.isActive("image");
  editor.view.dom.classList.toggle("empty", empty && first?.tagName === "P" && !first.querySelector("img"));
}

function showState() {
  const state: EditorEvent = {
    on: "state",
    active: MARKS.filter((mark) => editor.isActive(mark)),
    link: (editor.getAttributes("link").href as string | undefined) ?? null,
    undo: editor.can().undo(),
    redo: editor.can().redo(),
  };
  const next = JSON.stringify(state);
  if (next === lastState) return;
  lastState = next;
  tell(state);
}

const TOGGLES: Record<Mark, () => void> = {
  bold: () => editor.chain().focus().toggleBold().run(),
  italic: () => editor.chain().focus().toggleItalic().run(),
  strike: () => editor.chain().focus().toggleStrike().run(),
  bulletList: () => editor.chain().focus().toggleBulletList().run(),
  orderedList: () => editor.chain().focus().toggleOrderedList().run(),
  blockquote: () => editor.chain().focus().toggleBlockquote().run(),
};

const replaceOwn = (html: string) => editor.chain().insertContentAt({ from: 0, to: ownEnd() }, html).run();

function sign(signature: SignatureBody | null) {
  editor.commands.setContent(replaceSignatureHtml(editor.getHTML(), signature ? buildSignatureHtml(signature) : "", ""), { emitUpdate: true });
}

function setLink(href: string | null) {
  const link = editor.chain().focus().extendMarkRange("link");
  if (!href) link.unsetLink().run();
  // Without a selection there is no text to carry the link.
  else if (editor.state.selection.empty && !editor.isActive("link")) editor.chain().focus().insertContent({ type: "text", text: href, marks: [{ type: "link", attrs: { href } }] }).run();
  else link.setLink({ href }).run();
}

window.ferryxCommand = (command) => {
  switch (command.do) {
    case "mark":
      return TOGGLES[command.mark]();
    case "undo":
      return void editor.chain().focus().undo().run();
    case "redo":
      return void editor.chain().focus().redo().run();
    case "focus":
      return void editor.commands.focus("start");
    case "link":
      return setLink(command.href);
    case "image":
      return void editor.chain().focus().setImage({ src: command.src, alt: command.alt }).run();
    case "signature":
      return sign(command.signature);
    case "template":
      return void replaceOwn(sanitizeEmailHtml(command.body.body_html || plainTextToHtml(command.body.body_text)));
    case "rewrite":
      if (content().own !== command.was) return tell({ on: "rewriteRefused" });
      return void replaceOwn(command.text.split(/\n{2,}/).map((part) => `<p>${plainTextToHtml(part)}</p>`).join(""));
    case "plain":
      plain = command.on;
      if (plain) editor.commands.setContent(plainTextToHtml(editor.getText()), { emitUpdate: false });
      return tellNow();
    case "look":
      return dress(command.look);
    case "tell":
      return tellNow(command.id);
  }
};

// A tap below the text means its end.
root.addEventListener("click", (event) => {
  if (event.target === root) editor.commands.focus("end");
});
hint();
showState();
tell({ on: "ready" });
tellNow();
