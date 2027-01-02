import { classifyAssetReference, resolveMarkdownDocumentPath } from "./reference";

export type LinkTarget = Readonly<{ kind: "file"; path: string; line?: number } | { kind: "web"; url: string } | { kind: "loopback" } | { kind: "refused" }>;

const ABSOLUTE = /^(?:[\\/]|[a-z]:|~)/i;
const LOOPBACK = /^(?:localhost|.*\.localhost|127(?:\.\d+){3}|0\.0\.0\.0|\[::1?\]|\[::ffff:(?:7f[0-9a-f]{2}:[0-9a-f]{1,4}|0:0|127(?:\.\d+){3}|0\.0\.0\.0)\])$/i;

/** An address other apps may open. This phone's own loopback serves only this app. */
export function webTarget(href: string): LinkTarget {
  let url: URL;
  try {
    url = new URL(href.startsWith("//") ? `https:${href}` : href);
  } catch (error) {
    if (error instanceof TypeError) return { kind: "refused" };
    throw error;
  }
  if (url.protocol === "mailto:") return { kind: "web", url: url.href };
  if (url.protocol !== "https:" && url.protocol !== "http:") return { kind: "refused" };
  const host = url.hostname.replace(/\.$/, "");
  return LOOPBACK.test(host) ? { kind: "loopback" } : { kind: "web", url: url.href };
}

const decoded = (path: string) => (/^(?:[^%]|%[0-9a-f]{2})*$/i.test(path) ? decodeURIComponent(path) : path);

/** What a link inside the document at `from` points to. */
export function linkTarget(from: string, href: string): LinkTarget {
  if (/^mailto:/i.test(href)) return webTarget(href);
  switch (classifyAssetReference(href).kind) {
    case "remote":
      return webTarget(href);
    case "local": {
      const [path = "", fragment = ""] = href.split("#", 2);
      const file = decoded(path.replace(/\?.*$/, "").replace(/^file:\/\/(?:localhost)?/i, ""));
      const line = /^L(\d+)/.exec(fragment)?.[1];
      return { kind: "file", path: ABSOLUTE.test(file) ? file : resolveMarkdownDocumentPath(from, file), ...(line ? { line: Number(line) } : {}) };
    }
    case "fragment":
    case "inline":
    case "unsafe":
      return { kind: "refused" };
  }
}
