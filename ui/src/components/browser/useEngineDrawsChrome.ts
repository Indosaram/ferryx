import { useEffect, useState } from "react";
import { isTauri } from "@tauri-apps/api/core";

import { isOffscreenSession } from "../../lib/browserOffscreen";
import type { BrowserEngine } from "../../lib/types";

/**
 * Whether a tab's engine draws its own toolbar (back/forward, reload, address bar, extensions,
 * menu) inside the page view: a Chromium tab, unless Chromium paints off screen in this session
 * (a native Wayland session), where Ferryx draws the chrome as it does for the system webview.
 * Ferryx draws no second address row over such a tab (plan T12: the engine draws the chrome).
 */
export function useEngineDrawsChrome(engine: BrowserEngine | undefined): boolean {
  const chromium = engine === "chromium";
  const offscreen = useOffscreenSession(chromium);
  return chromium && !offscreen;
}

/** Whether Chromium tabs paint off screen in this session; asked only once a Chromium tab shows. */
function useOffscreenSession(chromium: boolean): boolean {
  const [offscreen, setOffscreen] = useState(false);
  useEffect(() => {
    if (!chromium || !isTauri()) return;
    let disposed = false;
    void isOffscreenSession().then((value) => {
      if (!disposed) setOffscreen(value);
    });
    return () => {
      disposed = true;
    };
  }, [chromium]);
  return offscreen;
}
