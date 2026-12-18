import { useEffect, useState } from "react";
import { CircleAlert, X } from "lucide-react";

import { onBrowserMediaUnsupported, type BrowserMediaUnsupported } from "../lib/browserEngineFallback";

const MESSAGE: Record<BrowserMediaUnsupported["kind"], string> = {
  decode: "This page's media uses codecs the Chromium engine doesn't include (such as H.264 or AAC).",
  drm: "This page needs DRM (Widevine), which the Chromium engine doesn't include.",
};

/**
 * Offers the system engine, which plays platform codecs and DRM, when a Chromium tab reports
 * media it cannot play. Choosing it is remembered for the site by the host. A report belongs to
 * the page it came from: the bar drops it when the tab's address changes.
 */
export function BrowserCodecFallbackBar({
  browserId,
  url,
  chromium,
  onOpenInSystemEngine,
}: {
  browserId: string;
  url: string;
  chromium: boolean;
  onOpenInSystemEngine: () => Promise<void>;
}) {
  const [report, setReport] = useState<BrowserMediaUnsupported | null>(null);
  const [opening, setOpening] = useState(false);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    setReport(null);
    setFailed(false);
  }, [url]);

  useEffect(() => {
    setReport(null);
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onBrowserMediaUnsupported((next) => {
      if (next.browserId === browserId) setReport(next);
    }).then(
      (cleanup) => {
        if (disposed) cleanup();
        else unlisten = cleanup;
      },
      () => undefined,
    );
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [browserId]);

  if (!report || !chromium) return null;

  const open = () => {
    setOpening(true);
    setFailed(false);
    onOpenInSystemEngine().then(
      () => setReport(null),
      () => setFailed(true),
    ).finally(() => setOpening(false));
  };

  return (
    <div
      role="status"
      data-testid="browser-codec-fallback"
      className="flex items-center gap-2 border-b border-status-warning-border bg-status-warning-container px-3 py-1.5 text-xs text-status-warning-on"
    >
      <CircleAlert className="size-3.5 shrink-0" />
      <span className="min-w-0 flex-1 truncate" title={MESSAGE[report.kind]}>
        {failed ? "Could not switch this page to the system engine." : MESSAGE[report.kind]}
      </span>
      <button
        type="button"
        disabled={opening}
        onClick={open}
        className="shrink-0 rounded px-2 py-0.5 font-medium hover:bg-accent disabled:opacity-60"
      >
        Open this page in the system engine
      </button>
      <button type="button" aria-label="Dismiss media notice" onClick={() => setReport(null)} className="rounded p-1 hover:bg-accent">
        <X className="size-3.5" />
      </button>
    </div>
  );
}
