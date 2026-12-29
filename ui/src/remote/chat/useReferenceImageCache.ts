import { useCallback, useEffect, useRef, useState } from "react";
import type { ReferenceFileReceipt, ReferenceImageRef, ReferenceImageResponse } from "./referenceTypes";

const MAX_CACHED_IMAGES = 32;

function decodeBase64ToBlob(base64: string, mediaType: string): Blob | null {
  try {
    const binary = atob(base64);
    const bytes = new Uint8Array(binary.length);
    for (let index = 0; index < binary.length; index += 1) {
      bytes[index] = binary.charCodeAt(index);
    }
    return new Blob([bytes], { type: mediaType || "application/octet-stream" });
  } catch {
    return null;
  }
}

function safeCreateObjectUrl(blob: Blob): string | null {
  if (typeof URL === "undefined" || typeof URL.createObjectURL !== "function") return null;
  try {
    return URL.createObjectURL(blob);
  } catch {
    return null;
  }
}

function safeRevokeObjectUrl(url: string | null | undefined): void {
  if (!url || typeof URL === "undefined" || typeof URL.revokeObjectURL !== "function") return;
  try {
    URL.revokeObjectURL(url);
  } catch {
    // ignore in non-browser test environments
  }
}

export interface UseReferenceImageCacheArgs {
  readonly enabled: boolean;
  readonly targetKey: string | null;
  readonly loadImage: (image: ReferenceImageRef, signal: AbortSignal, original: boolean) => Promise<ReferenceImageResponse | null>;
}

/** The preview of `image`, or with `original` the full picture; `null` until it has loaded. */
export type ReferenceImageResolver = (image: ReferenceImageRef, original?: boolean) => string | null;

/**
 * Resolves `ReferenceImageRef` items through an authenticated loader into bounded LRU `blob:`
 * URLs, triggering a render once a newly requested ref finishes loading. An image the latest
 * render asked for is never evicted, so the cache exceeds its bound while more images than that
 * are on screen: evicting one would only make the next render fetch it again. Revokes all URLs
 * when the target changes or the host unmounts.
 */
export function useReferenceImageCache({
  enabled,
  targetKey,
  loadImage,
}: UseReferenceImageCacheArgs): ReferenceImageResolver {
  const [version, setVersion] = useState(0);
  const cacheRef = useRef<Map<string, string>>(new Map());
  const inFlightRef = useRef<Set<string>>(new Set());
  const failedRef = useRef<Set<string>>(new Set());
  /** The keys asked for since the render that first used `version`. */
  const requestedRef = useRef<{ version: number; keys: Set<string> }>({ version: 0, keys: new Set() });
  /** Preview keys the host answered with the original picture. */
  const wholeRef = useRef<Set<string>>(new Set());
  const abortRef = useRef<AbortController | null>(null);
  const loadImageRef = useRef(loadImage);
  loadImageRef.current = loadImage;

  const clearAll = useCallback(() => {
    abortRef.current?.abort();
    abortRef.current = null;
    for (const url of cacheRef.current.values()) {
      safeRevokeObjectUrl(url);
    }
    cacheRef.current.clear();
    inFlightRef.current.clear();
    failedRef.current.clear();
    wholeRef.current.clear();
  }, []);

  useEffect(() => {
    clearAll();
    if (enabled && targetKey) {
      abortRef.current = new AbortController();
    }
    setVersion((current) => current + 1);
    return clearAll;
  }, [clearAll, enabled, targetKey]);

  // A new version hands every mounted image a new resolver, so once that render has committed
  // the requested keys are the images still on screen.
  useEffect(() => {
    for (const [key, url] of cacheRef.current) {
      if (cacheRef.current.size <= MAX_CACHED_IMAGES) break;
      if (requestedRef.current.keys.has(key)) continue;
      cacheRef.current.delete(key);
      safeRevokeObjectUrl(url);
    }
  }, [version]);

  return useCallback(
    (image: ReferenceImageRef, original = false): string | null => {
      if (!enabled || !targetKey || !image.ref) return null;
      const previewKey = `${targetKey}\0${image.ref}`;
      const wantsOriginal = original && !(wholeRef.current.has(previewKey) && cacheRef.current.has(previewKey));
      const cacheKey = wantsOriginal ? `${previewKey}\0original` : previewKey;
      // `version` also refreshes the callback identity when a newly resolved blob lands.
      if (version > requestedRef.current.version) {
        requestedRef.current = { version, keys: new Set() };
      }
      requestedRef.current.keys.add(cacheKey);
      const existing = cacheRef.current.get(cacheKey);
      if (existing !== undefined) {
        // Refresh LRU order.
        cacheRef.current.delete(cacheKey);
        cacheRef.current.set(cacheKey, existing);
        return existing;
      }
      if (inFlightRef.current.has(cacheKey) || failedRef.current.has(cacheKey)) {
        return null;
      }
      const controller = abortRef.current;
      if (!controller || controller.signal.aborted) return null;
      inFlightRef.current.add(cacheKey);
      void loadImageRef
        .current(image, controller.signal, wantsOriginal)
        .then((response) => {
          inFlightRef.current.delete(cacheKey);
          if (controller.signal.aborted) return;
          if (!response || !response.contentBase64) {
            failedRef.current.add(cacheKey);
            return;
          }
          const blob = decodeBase64ToBlob(response.contentBase64, response.mediaType || image.mediaType);
          const objectUrl = blob ? safeCreateObjectUrl(blob) : null;
          if (!objectUrl) {
            failedRef.current.add(cacheKey);
            return;
          }
          cacheRef.current.set(cacheKey, objectUrl);
          if (response.thumbnail !== true) wholeRef.current.add(cacheKey);
          setVersion((current) => current + 1);
        })
        .catch(() => {
          inFlightRef.current.delete(cacheKey);
          if (!controller.signal.aborted) {
            failedRef.current.add(cacheKey);
          }
        });
      return null;
    },
    [enabled, targetKey, version],
  );
}

/**
 * Keeps local `blob:` thumbnail URLs for staged image files while they remain in the composer,
 * automatically revoking URLs once removed, sent, or unmounted.
 */
export function useStagedAttachmentPreviews(stagedFiles: readonly ReferenceFileReceipt[]) {
  const urlsRef = useRef<Map<string, string>>(new Map());

  const registerPreview = useCallback((attachmentId: string, file: File) => {
    if (!file.type.startsWith("image/")) return;
    const previous = urlsRef.current.get(attachmentId);
    if (previous) safeRevokeObjectUrl(previous);
    const next = safeCreateObjectUrl(file);
    if (next) urlsRef.current.set(attachmentId, next);
  }, []);

  const revokePreview = useCallback((attachmentId: string) => {
    const existing = urlsRef.current.get(attachmentId);
    if (existing) {
      safeRevokeObjectUrl(existing);
      urlsRef.current.delete(attachmentId);
    }
  }, []);

  useEffect(() => {
    const liveIds = new Set(stagedFiles.map((entry) => entry.receipt.attachmentId));
    for (const [id, url] of Array.from(urlsRef.current.entries())) {
      if (!liveIds.has(id)) {
        safeRevokeObjectUrl(url);
        urlsRef.current.delete(id);
      }
    }
  }, [stagedFiles]);

  useEffect(() => () => {
    for (const url of urlsRef.current.values()) {
      safeRevokeObjectUrl(url);
    }
    urlsRef.current.clear();
  }, []);

  const previewUrl = useCallback(
    (receipt: ReferenceFileReceipt): string | null => urlsRef.current.get(receipt.receipt.attachmentId) ?? null,
    [],
  );

  return { registerPreview, revokePreview, previewUrl };
}
