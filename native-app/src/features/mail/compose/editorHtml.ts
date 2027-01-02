import { packed } from "./generated/editorPage";
import type { EditorLook, EditorStart } from "./protocol";

/** No network at all: a quoted message may name pictures anywhere, and only those inside it are drawn. */
const policy = (nonce: string) =>
  ["default-src 'none'", `script-src 'nonce-${nonce}'`, "style-src 'unsafe-inline'", "img-src data: blob:", "base-uri 'none'", "form-action 'none'"].join("; ");

/** Keeps text from ending the element that carries it. */
const inScript = (value: unknown) => JSON.stringify(value).replace(/</g, "\\u003c").replace(/\u2028/g, "\\u2028").replace(/\u2029/g, "\\u2029");

const UNPACK = `(async()=>{const n=document.currentScript.nonce;const b=Uint8Array.from(atob(PACKED),c=>c.charCodeAt(0));
const t=await new Response(new Blob([b]).stream().pipeThrough(new DecompressionStream("gzip"))).text();
const s=document.createElement("script");s.nonce=n;s.textContent=t;document.body.append(s)})()
.catch(()=>ReactNativeWebView.postMessage('{"on":"failed"}'))`;

export function editorHtml({ start, look, plain, nonce }: { start: EditorStart; look: EditorLook; plain: boolean; nonce: string }): string {
  return `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="${policy(nonce)}"><meta name="viewport" content="width=device-width, initial-scale=1, maximum-scale=1"></head><body><div id="root"></div><script type="application/json" id="document">${inScript({ start, look, plain })}</script><script nonce="${nonce}">${UNPACK.replace("PACKED", `"${packed}"`)}</script></body></html>`;
}
