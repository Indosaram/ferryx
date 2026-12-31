/**
 * Rewrites an HTML document so its local assets travel inside it. The page renders in a sandbox
 * without `allow-same-origin`, so its origin is opaque and a Blob URL made by this window does
 * not load there in every engine; `data:` URLs and inline `<style>`/`<script>` text do, in
 * WKWebView, Android WebView, WebView2 and WebKitGTK.
 */
import { tr } from "../mail/app/i18n/language";
import {
  ASSET_LIMITS,
  assetFailureReason,
  classifyAssetReference,
  toBase64,
  type AssetLoader,
} from "./previewAssets";

export type InlinedHtml = { readonly html: string; readonly skipped: readonly string[] };

const CSS_REFERENCE =
  /\/\*[\s\S]*?\*\/|@import\s+(?:url\(\s*)?(["']?)([^"');\s]+)\1\s*\)?([^;]*);|url\(\s*(?:"([^"]*)"|'([^']*)'|([^"')\s]*))\s*\)/gi;

const URL_ATTRIBUTES =
  'img[src], source[src], video[src], video[poster], audio[src], track[src], link[rel~="icon" i][href]';

async function replaceAsync(
  text: string,
  pattern: RegExp,
  replace: (match: RegExpExecArray) => Promise<string>,
): Promise<string> {
  let out = "";
  let at = 0;
  for (const match of Array.from(text.matchAll(pattern))) {
    out += text.slice(at, match.index) + (await replace(match as RegExpExecArray));
    at = match.index + match[0].length;
  }
  return out + text.slice(at);
}

export async function inlineHtmlAssets(source: string, loader: AssetLoader): Promise<InlinedHtml> {
  const parsed = new DOMParser().parseFromString(source, "text/html");
  const skipped = new Set<string>();

  const skip = (reference: string, reason: string) => skipped.add(`${reference}: ${reason}`);

  const dataUrl = async (chain: readonly string[]): Promise<string | null> => {
    const reference = chain[chain.length - 1]!;
    if (classifyAssetReference(reference).kind !== "local") return null;
    try {
      const asset = await loader.load(chain);
      return `data:${asset.mediaType};base64,${toBase64(asset.bytes)}`;
    } catch (error) {
      skip(reference, assetFailureReason(error));
      return null;
    }
  };

  const textOf = async (chain: readonly string[]): Promise<string | null> => {
    try {
      return new TextDecoder().decode((await loader.load(chain)).bytes);
    } catch (error) {
      skip(chain[chain.length - 1]!, assetFailureReason(error));
      return null;
    }
  };

  const css = (text: string, parents: readonly string[]): Promise<string> =>
    replaceAsync(text, CSS_REFERENCE, async (match) => {
      const [whole, , imported, media, double, single, bare] = match;
      if (whole.startsWith("/*")) return whole;
      const reference = (imported ?? double ?? single ?? bare ?? "").trim();
      if (classifyAssetReference(reference).kind !== "local") return whole;
      const chain = [...parents, reference];
      if (parents.includes(reference)) {
        skip(reference, tr("import cycle", "순환 가져오기"));
        return "";
      }
      if (chain.length > ASSET_LIMITS.depth) {
        skip(reference, tr("nested too deeply", "중첩이 너무 깊습니다"));
        return "";
      }
      if (imported !== undefined) {
        const sheet = await textOf(chain);
        if (sheet === null) return "";
        const body = await css(sheet, chain);
        return media?.trim() ? `@media ${media.trim()} {\n${body}\n}` : body;
      }
      const url = await dataUrl(chain);
      return url === null ? whole : `url("${url}")`;
    });

  // The host resolves relative references against a local <base>; keeping it would only
  // redirect the fragment links of the rendered page.
  for (const base of Array.from(parsed.querySelectorAll("base[href]"))) {
    if (classifyAssetReference(base.getAttribute("href") ?? "").kind === "local") base.remove();
  }

  // Sequential, so the asset limits drop the same references every time.
  for (const style of Array.from(parsed.querySelectorAll("style"))) {
    style.textContent = await css(style.textContent ?? "", []);
  }
  for (const element of Array.from(parsed.querySelectorAll("[style]"))) {
    element.setAttribute("style", await css(element.getAttribute("style") ?? "", []));
  }
  for (const link of Array.from(parsed.querySelectorAll('link[rel~="stylesheet" i][href]'))) {
    const href = link.getAttribute("href")!.trim();
    if (classifyAssetReference(href).kind !== "local") continue;
    const sheet = await textOf([href]);
    if (sheet === null) continue;
    const style = parsed.createElement("style");
    const media = link.getAttribute("media");
    if (media) style.setAttribute("media", media);
    style.textContent = await css(sheet, [href]);
    link.replaceWith(style);
  }
  for (const script of Array.from(parsed.querySelectorAll("script[src]"))) {
    const src = script.getAttribute("src")!.trim();
    if (classifyAssetReference(src).kind !== "local") continue;
    const code = await textOf([src]);
    if (code === null) continue;
    script.removeAttribute("src");
    script.textContent = code.replace(/<\/(script)/gi, "<\\/$1");
  }
  for (const element of Array.from(parsed.querySelectorAll(URL_ATTRIBUTES))) {
    for (const attribute of ["src", "poster", "href"]) {
      const value = element.getAttribute(attribute)?.trim();
      if (!value) continue;
      const url = await dataUrl([value]);
      if (url !== null) element.setAttribute(attribute, url);
    }
  }
  for (const element of Array.from(parsed.querySelectorAll("img[srcset], source[srcset]"))) {
    const srcset = element.getAttribute("srcset")!;
    // A data: candidate contains commas of its own; such a list is left as written.
    if (srcset.includes("data:")) continue;
    const candidates: string[] = [];
    for (const candidate of srcset.split(",")) {
      const [reference, ...descriptor] = candidate.trim().split(/\s+/);
      if (!reference) continue;
      const url = await dataUrl([reference]);
      candidates.push([url ?? reference, ...descriptor].join(" "));
    }
    element.setAttribute("srcset", candidates.join(", "));
  }

  const doctype = parsed.doctype ? `<!DOCTYPE ${parsed.doctype.name}>\n` : "";
  return { html: doctype + parsed.documentElement.outerHTML, skipped: Array.from(skipped) };
}

/** Whether the page names anything `inlineHtmlAssets` would have to fetch. */
export function hasLocalHtmlAssets(source: string): boolean {
  return /<(?:img|source|video|audio|track|link|script)\b[^>]*\b(?:src|srcset|poster|href)\s*=|url\(|@import/i.test(source);
}
