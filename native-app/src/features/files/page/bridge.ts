import type { PageCommand, PageDocument, PageEvent, PageLook } from "../protocol";

declare global {
  interface Window {
    /** Present only in the app's own pages; see ViewerPage.tsx. */
    ReactNativeWebView?: { postMessage(message: string): void };
    ferryxCommand?: (command: PageCommand) => void;
  }
}

export const send = (event: PageEvent): void => window.ReactNativeWebView?.postMessage(JSON.stringify(event));

/** The part of a viewer the app can steer. Each viewer answers the commands it knows. */
export type View = Partial<{ [Name in PageCommand["do"]]: (command: Extract<PageCommand, { do: Name }>) => void }>;

let look: PageLook;
export const words = () => look.words;

export function applyLook(next: PageLook): void {
  look = next;
  const { style } = document.documentElement;
  style.colorScheme = next.scheme;
  for (const [name, color] of Object.entries(next.colors)) style.setProperty(`--${name}`, color);
  style.setProperty("--font-size", `${next.fontSize}px`);
  style.setProperty("--bottom", `${next.bottomInset}px`);
}

const element = (id: string): HTMLElement => {
  const found = document.getElementById(id);
  if (!found) throw new Error(`the page has no #${id}`);
  return found;
};

/** Starts the page with the document the app wrote into it. */
export function start(open: (content: PageDocument, root: HTMLElement) => View): void {
  const given = JSON.parse(element("document").textContent ?? "") as { content: PageDocument; look: PageLook };
  applyLook(given.look);
  const view: View = { look: (command) => applyLook(command.look), asset: answerAsset };
  const root = element("root");
  // An error nobody caught would leave an empty page; the app then offers to try again.
  window.addEventListener("error", (event) => event.message && send({ on: "failed", what: "file", detail: event.message }));
  window.addEventListener("unhandledrejection", (event) => send({ on: "failed", what: "file", detail: String(event.reason) }));
  Object.assign(view, open(given.content, root));
  window.ferryxCommand = (command) => {
    // The command picks its own handler, which TypeScript cannot follow through a union.
    (view[command.do] as ((command: PageCommand) => void) | undefined)?.(command);
  };
  send({ on: "ready" });
}

type Asset = { base64: string; mediaType: string };
const waiting = new Map<number, { resolve: (asset: Asset) => void; reject: (error: Error) => void }>();
let assets = 0;

/** Asks the app for a file a document names, which only the app can read from the computer. */
export function readAsset(chain: readonly string[]): Promise<Asset> {
  const id = (assets += 1);
  return new Promise((resolve, reject) => {
    waiting.set(id, { resolve, reject });
    send({ on: "asset", id, chain });
  });
}

function answerAsset({ id, asset }: Extract<PageCommand, { do: "asset" }>): void {
  const request = waiting.get(id);
  waiting.delete(id);
  if (!request) return;
  if ("error" in asset) request.reject(new Error(asset.error));
  else request.resolve(asset);
}

/** Every link is opened by the app, which decides between the viewer and the browser. */
export function openLinksInApp(root: HTMLElement): void {
  root.addEventListener("click", (event) => {
    const link = event.target instanceof Element ? event.target.closest("a[href]") : null;
    if (!link) return;
    event.preventDefault();
    const href = link.getAttribute("href") ?? "";
    if (href.startsWith("#")) document.getElementById(href.slice(1))?.scrollIntoView({ block: "start" });
    else send({ on: "link", href });
  });
}
