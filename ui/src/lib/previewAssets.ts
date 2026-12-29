/**
 * Assets referenced by an opened Markdown or HTML document. Tauri-free: each host supplies a
 * `ReadAsset` (desktop command, phone ranged read). A reference travels as written, with the
 * chain of stylesheets that led to it; the host reads the parent files itself and decides.
 */
import { previewAnchorId } from "./previewMarkdown";

export type AssetData = { readonly mediaType: string; readonly bytes: Uint8Array };
export type ReadAsset = (chain: readonly string[], signal: AbortSignal) => Promise<AssetData>;

export const ASSET_LIMITS = {
  count: 64,
  fileBytes: 8 * 1024 * 1024,
  totalBytes: 24 * 1024 * 1024,
  /** Matches the host's chain ceiling: a reference plus five stylesheet hops. */
  depth: 6,
} as const;

export type AssetReference =
  | { readonly kind: "local" }
  | { readonly kind: "remote" }
  | { readonly kind: "fragment"; readonly id: string }
  | { readonly kind: "inline" }
  | { readonly kind: "unsafe" };

export function classifyAssetReference(reference: string): AssetReference {
  // Controls and spaces are ignored by WebViews when they sniff a scheme.
  // eslint-disable-next-line no-control-regex
  const cleaned = reference.replace(/[\u0000-\u0020]/g, "");
  if (!cleaned) return { kind: "unsafe" };
  if (cleaned.startsWith("#")) {
    let id = reference.trim().slice(1);
    if (/^(?:[^%]|%[0-9a-f]{2})*$/i.test(id)) {
      try {
        id = decodeURIComponent(id);
      } catch (error) {
        if (!(error instanceof URIError)) throw error;
      }
    }
    return { kind: "fragment", id: previewAnchorId(id) };
  }
  if (cleaned.startsWith("//")) return { kind: "remote" };
  const scheme = /^([a-z][a-z0-9+.-]+):/i.exec(cleaned)?.[1]?.toLowerCase();
  if (scheme === "http" || scheme === "https") return { kind: "remote" };
  if (scheme === "data" || scheme === "blob") return { kind: "inline" };
  if (scheme && scheme !== "file") return { kind: "unsafe" };
  return { kind: "local" };
}

export function toBase64(bytes: Uint8Array): string {
  let binary = "";
  for (let at = 0; at < bytes.length; at += 0x8000) {
    binary += String.fromCharCode(...bytes.subarray(at, at + 0x8000));
  }
  return btoa(binary);
}

export function fromBase64(data: string): Uint8Array {
  const binary = atob(data);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

export type AssetLoader = {
  readonly load: (chain: readonly string[]) => Promise<AssetData>;
  /** A Blob URL owned by this loader, revoked by `dispose`. */
  readonly url: (chain: readonly string[]) => Promise<string>;
  readonly dispose: () => void;
};

export class AssetSkipped extends Error {}

export function createAssetLoader(read: ReadAsset): AssetLoader {
  const controller = new AbortController();
  const cache = new Map<string, Promise<AssetData>>();
  const urls = new Map<string, string>();
  let total = 0;

  const load = (chain: readonly string[]): Promise<AssetData> => {
    const key = JSON.stringify(chain);
    let pending = cache.get(key);
    if (pending) return pending;
    if (cache.size >= ASSET_LIMITS.count) {
      return Promise.reject(new AssetSkipped(`over the ${ASSET_LIMITS.count} asset limit`));
    }
    pending = read(chain, controller.signal).then((asset) => {
      if (asset.bytes.length > ASSET_LIMITS.fileBytes) throw new AssetSkipped("file is too large");
      if (total + asset.bytes.length > ASSET_LIMITS.totalBytes) {
        throw new AssetSkipped("document assets are too large in total");
      }
      total += asset.bytes.length;
      return asset;
    });
    cache.set(key, pending);
    return pending;
  };

  return {
    load,
    url: async (chain) => {
      const asset = await load(chain);
      controller.signal.throwIfAborted();
      const key = JSON.stringify(chain);
      let url = urls.get(key);
      if (!url) {
        url = URL.createObjectURL(new Blob([asset.bytes as BlobPart], { type: asset.mediaType }));
        urls.set(key, url);
      }
      return url;
    },
    dispose: () => {
      controller.abort();
      for (const url of urls.values()) URL.revokeObjectURL(url);
      urls.clear();
    },
  };
}

export function assetFailureReason(error: unknown): string {
  if (error instanceof Error && error.message) return error.message;
  if (typeof error === "object" && error !== null) {
    const { message, code } = error as { message?: unknown; code?: unknown };
    if (typeof message === "string" && message) return message;
    if (typeof code === "string" && code) return code;
  }
  return "unavailable";
}
