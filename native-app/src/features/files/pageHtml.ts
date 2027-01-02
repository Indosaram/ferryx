import type { PageDocument, PageLook } from "./protocol";

/** Loads nothing from the network but the pictures a document names, and runs only the script with the nonce. */
const policy = (nonce: string) =>
  [
    "default-src 'none'",
    `script-src 'nonce-${nonce}' 'wasm-unsafe-eval'`,
    "worker-src blob:",
    "style-src 'unsafe-inline'",
    "img-src data: blob: https:",
    "font-src data: blob:",
    "media-src 'self' data:",
    "connect-src 'self' data:",
    "frame-src 'self' about:",
    "base-uri 'none'",
    "form-action 'none'",
  ].join("; ");

/** Keeps text from ending the element that carries it. */
const inScript = (value: unknown) => JSON.stringify(value).replace(/</g, "\\u003c").replace(/\u2028/g, "\\u2028").replace(/\u2029/g, "\\u2029");

const UNPACK = `(async()=>{const n=document.currentScript.nonce;const b=Uint8Array.from(atob(PACKED),c=>c.charCodeAt(0));
const t=await new Response(new Blob([b]).stream().pipeThrough(new DecompressionStream("gzip"))).text();
const s=document.createElement("script");s.nonce=n;s.textContent=t;document.body.append(s)})()
.catch(e=>ReactNativeWebView.postMessage(JSON.stringify({on:"failed",what:"file",detail:String(e)})))`;

export type PageParts = Readonly<{ content: PageDocument; look: PageLook; nonce: string; packed: string; style: string }>;

/** One of the app's own pages with a document in it. */
export function pageHtml({ content, look, nonce, packed, style }: PageParts): string {
  return `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="${policy(nonce)}"><meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover"><style>${style}</style></head><body><div id="root"></div><script type="application/json" id="document">${inScript({ content, look })}</script><script nonce="${nonce}">${UNPACK.replace("PACKED", `"${packed}"`)}</script></body></html>`;
}

const STRANGER_COMMON = [
  "default-src 'none'",
  "script-src 'unsafe-inline'",
  "style-src 'unsafe-inline'",
  "img-src data: blob:",
  "font-src data: blob:",
  "media-src data: blob:",
  "connect-src 'none'",
  "base-uri 'none'",
  "form-action 'none'",
];
const STRANGER_SHELL_POLICY = [...STRANGER_COMMON, "frame-src 'self' about:"].join("; ");
const STRANGER_DOC_POLICY = STRANGER_COMMON.join("; ");

const withStrangerPolicy = (html: string): string => {
  const meta = `<meta http-equiv="Content-Security-Policy" content="${STRANGER_DOC_POLICY}">`;
  const doctype = /^\s*<!doctype[^>]*>/i.exec(html);
  return doctype ? `${doctype[0]}${meta}${html.slice(doctype[0].length)}` : `${meta}${html}`;
};

/**
 * Somebody else's HTML: in a frame that runs scripts but has no origin, no top window, no popups and
 * no forms, inside a page that has no connection to the app either.
 */
export function strangerHtml(html: string): string {
  const attribute = withStrangerPolicy(html).replace(/&/g, "&amp;").replace(/"/g, "&quot;");
  return `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="${STRANGER_SHELL_POLICY}"><meta name="viewport" content="width=device-width, initial-scale=1"><style>html,body{margin:0;height:100%;background:#fff}iframe{border:0;width:100%;height:100%;display:block}</style></head><body><iframe sandbox="allow-scripts" srcdoc="${attribute}"></iframe></body></html>`;
}
