import { useEffect, useState } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { isOffscreenSession } from "../../lib/browserOffscreen";
import type { BrowserEngine } from "../../lib/types";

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
  const [drawsChrome, setDrawsChrome] = useState(false);

  useEffect(() => {
    if (!chromium || !isTauri()) {
      setDrawsChrome(false);
      return;
    }
    let disposed = false;
    let querySeq = 0;
    let seenLiveChromiumState = false;

    const refresh = () => {
      const seq = ++querySeq;
      void Promise.all([
        isOffscreenSession(),
        invoke<boolean>("cmd_browser_engine_draws_chrome", {
          browserId: browserId ?? null,
        }).catch(() => false),
      ]).then(([offscreen, legacyDrawsChrome]) => {
        if (!disposed && seq === querySeq) {
          setDrawsChrome(!offscreen && Boolean(legacyDrawsChrome));
        }
      });
    };

    refresh();

    const cleanups: Array<() => void> = [];
    const registerListener = (
      eventName: string,
      handler: (event: { payload: unknown }) => void,
      onRegistered?: () => void,
    ) => {
      void Promise.resolve(listen(eventName, handler))
        .then((unlisten) => {
          if (disposed) {
            unlisten();
          } else {
            cleanups.push(unlisten);
            onRegistered?.();
          }
        })
        .catch(() => undefined);
    };

    // Re-query once right after subscribing to close the window where `Event::Created` /
    // `Event::Features` arrived while `listen()` was still resolving.
    registerListener(
      "browser_engine_features_changed",
      () => {
        refresh();
      },
      () => {
        refresh();
      },
    );
    registerListener("browser_state_changed", ({ payload }) => {
      if (!browserId) {
        return;
      }
      const record =
        payload && typeof payload === "object"
          ? (payload as { browserId?: unknown; engine?: unknown })
          : null;
      if (record?.browserId !== browserId) {
        return;
      }
      // Once the tab has reported a live Chromium state, `browser_engine_features_changed`
      // covers any subsequent capability change — avoid firing IPC on every title/load tick.
      if (!seenLiveChromiumState) {
        if (record.engine === "chromium") {
          seenLiveChromiumState = true;
        }
        refresh();
      }
    });

    return () => {
      disposed = true;
      for (const cleanup of cleanups) {
        cleanup();
      }
    };
  }, [chromium, browserId]);

  return chromium && drawsChrome;
}
