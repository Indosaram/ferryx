import { useEffect, useState } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { isOffscreenSession } from "../../lib/browserOffscreen";
import type { BrowserEngine } from "../../lib/types";

type DrawsChromeEntry = {
  value: boolean;
  loaded: boolean;
  inFlight: Promise<boolean> | null;
  subscribers: Set<(next: boolean) => void>;
};

const drawsChromeByKey = new Map<string, DrawsChromeEntry>();
let totalDrawsChromeSubscribers = 0;
let featuresUnlisten: (() => void) | undefined;
let featuresListenerStarted = false;
let featuresListenerEpoch = 0;

function getOrCreateEntry(key: string): DrawsChromeEntry {
  let entry = drawsChromeByKey.get(key);
  if (!entry) {
    entry = { value: false, loaded: false, inFlight: null, subscribers: new Set() };
    drawsChromeByKey.set(key, entry);
  }
  return entry;
}

function queryDrawsChrome(key: string, browserId: string | undefined): Promise<boolean> {
  const entry = getOrCreateEntry(key);
  if (entry.inFlight) return entry.inFlight;
  const request = Promise.all([
    isOffscreenSession(),
    invoke<boolean>("cmd_browser_engine_draws_chrome", {
      browserId: browserId ?? null,
    }).catch(() => false),
  ])
    .then(([offscreen, legacyDrawsChrome]) => {
      const next = !offscreen && Boolean(legacyDrawsChrome);
      entry.value = next;
      entry.loaded = true;
      for (const cb of entry.subscribers) cb(next);
      return next;
    })
    .finally(() => {
      if (entry.inFlight === request) entry.inFlight = null;
    });
  entry.inFlight = request;
  return request;
}

function ensureFeaturesListener(): void {
  if (featuresListenerStarted) return;
  featuresListenerStarted = true;
  const epoch = ++featuresListenerEpoch;
  void Promise.resolve(
    listen("browser_engine_features_changed", () => {
      for (const [key, entry] of drawsChromeByKey.entries()) {
        if (entry.subscribers.size > 0) {
          void queryDrawsChrome(key, key === "__global__" ? undefined : key);
        } else {
          drawsChromeByKey.delete(key);
        }
      }
    }),
  )
    .then((unlisten) => {
      if (totalDrawsChromeSubscribers === 0 || epoch !== featuresListenerEpoch) {
        unlisten();
        if (epoch === featuresListenerEpoch) {
          featuresListenerStarted = false;
        }
      } else {
        featuresUnlisten = unlisten;
      }
    })
    .catch(() => {
      if (epoch === featuresListenerEpoch) {
        featuresListenerStarted = false;
      }
    });
}

function maybeReleaseFeaturesListener(): void {
  if (totalDrawsChromeSubscribers > 0) return;
  featuresListenerEpoch += 1;
  featuresUnlisten?.();
  featuresUnlisten = undefined;
  featuresListenerStarted = false;
}

/** @internal Test helper to reset shared engine-chrome capability cache. */
export function __resetEngineDrawsChromeCacheForTests(): void {
  drawsChromeByKey.clear();
  totalDrawsChromeSubscribers = 0;
  featuresListenerEpoch += 1;
  featuresUnlisten?.();
  featuresUnlisten = undefined;
  featuresListenerStarted = false;
}

/**
 * Whether a Chromium tab renders off screen (Wayland OSR), independently of whether the
 * Chromium engine draws its own top toolbar.
 */
export function useOffscreenSession(chromium: boolean): boolean {
  const [offscreen, setOffscreen] = useState(false);

  useEffect(() => {
    if (!chromium || !isTauri()) {
      setOffscreen(false);
      return;
    }
    let disposed = false;
    void isOffscreenSession().then((value) => {
      if (!disposed) setOffscreen(Boolean(value));
    });
    return () => {
      disposed = true;
    };
  }, [chromium]);

  return chromium && offscreen;
}

/**
 * Whether a tab's engine still draws Chromium's own top toolbar inside the page view.
 *
 * Ferryx's Chromium engine renders with `ChromeToolbarType::NONE` (announcing
 * `no-chrome-toolbar`), so Ferryx draws a single unified Aside-style header across both
 * engines. This hook only returns `true` if a live legacy engine binary on disk does not
 * advertise `no-chrome-toolbar`, preventing duplicate address bars until it is upgraded.
 *
 * Cached per `browserId` with in-flight deduplication and a single shared
 * `browser_engine_features_changed` listener across all mounted headers and panes.
 */
export function useEngineDrawsChrome(
  engine: BrowserEngine | undefined,
  browserId?: string,
): boolean {
  // Never query or attach global listeners when no tab is bound (e.g. an empty Space header
  // passing `tab={null}` -> `engine: undefined, browserId: undefined`).
  const chromium =
    engine !== "system" &&
    (browserId !== undefined ? browserId.length > 0 : engine === "chromium");
  const cacheKey = browserId || "__global__";
  const [drawsChrome, setDrawsChrome] = useState(() => {
    if (!chromium || !isTauri()) return false;
    const entry = drawsChromeByKey.get(cacheKey);
    return entry?.loaded ? entry.value : false;
  });

  useEffect(() => {
    if (!chromium || !isTauri()) {
      setDrawsChrome(false);
      return;
    }
    const entry = getOrCreateEntry(cacheKey);
    const cb = (next: boolean) => setDrawsChrome(next);
    entry.subscribers.add(cb);
    totalDrawsChromeSubscribers += 1;
    ensureFeaturesListener();

    if (entry.loaded) {
      setDrawsChrome(entry.value);
    } else {
      void queryDrawsChrome(cacheKey, browserId);
    }

    return () => {
      entry.subscribers.delete(cb);
      if (entry.subscribers.size === 0) {
        drawsChromeByKey.delete(cacheKey);
      }
      totalDrawsChromeSubscribers = Math.max(0, totalDrawsChromeSubscribers - 1);
      maybeReleaseFeaturesListener();
    };
  }, [chromium, browserId, cacheKey]);

  return chromium && drawsChrome;
}
