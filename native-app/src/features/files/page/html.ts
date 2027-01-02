import { createAssetLoader, fromBase64 } from "../../../../../ui/src/lib/previewAssets";
import { hasLocalHtmlAssets, inlineHtmlAssets } from "../../../../../ui/src/lib/previewHtmlAssets";

import { readAsset, send, type View } from "./bridge";

/**
 * Puts the files an HTML document names into the document. Nothing of it runs here: the app shows
 * the result in a web view without any connection to the app.
 */
export function prepareHtml(source: string): View {
  const loader = createAssetLoader(async (chain) => {
    const asset = await readAsset(chain);
    return { mediaType: asset.mediaType, bytes: fromBase64(asset.base64) };
  });
  const inlined = hasLocalHtmlAssets(source) ? inlineHtmlAssets(source, loader) : Promise.resolve({ html: source, skipped: [] });
  void inlined
    .then(({ html, skipped }) => send({ on: "html", html, skipped }))
    .catch((error: unknown) => send({ on: "failed", what: "file", detail: String(error) }));
  return {};
}
