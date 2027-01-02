import { useEffect } from "react";
import { Cable, ExternalLink, Globe, X } from "lucide-react";

import { saveBrowserSettings } from "../lib/browserSettings";
import {
  routeHttpLink,
  TERMINAL_LINK_ACTION_EVENT,
  type TerminalLinkActionRequest,
} from "../lib/linkRouting";
import { OPEN_VIA_LOCAL_PORT_FORWARD_LABEL } from "../lib/remoteLocalhostForward";
import { toastError } from "../lib/toastError";
import { toast } from "./ui/sonner";

export function TerminalLinkActions() {
  useEffect(() => {
    const handler = (event: Event) => {
      const detail = (event as CustomEvent<TerminalLinkActionRequest>).detail;
      const url = detail?.url;
      if (!url) return;

      let rememberChoice = false;
      toast.custom(
        (t) => {
          const open = async (destination: "builtin" | "external") => {
            toast.dismiss(t);
            try {
              await routeHttpLink(url, { source: "terminal", destination });
              if (rememberChoice) {
                saveBrowserSettings({
                  openLinksInBuiltInBrowser: destination === "builtin",
                  showTerminalLinkActions: false,
                });
              }
            } catch {
              // ignore routing error
            }
          };

          return (
            <div
              role="dialog"
              aria-label="Terminal link actions"
              data-native-terminal-yield="off"
              className="w-[min(26rem,calc(100vw-2rem))] rounded-xl border border-border bg-popover p-3 text-popover-foreground shadow-2xl"
            >
              <div className="flex items-start gap-3">
                <Globe className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
                <div className="min-w-0 flex-1">
                  <div className="text-xs font-semibold">Open terminal link</div>
                  <div className="mt-1 truncate font-mono text-[10px] text-muted-foreground" title={url}>
                    {url}
                  </div>
                </div>
                <button
                  type="button"
                  aria-label="Close link actions"
                  onClick={() => toast.dismiss(t)}
                  className="rounded p-1 hover:bg-accent"
                >
                  <X className="size-3.5" />
                </button>
              </div>
              <label className="mt-3 flex cursor-pointer items-center gap-2 text-[11px]">
                <input
                  type="checkbox"
                  defaultChecked={false}
                  onChange={(event) => { rememberChoice = event.currentTarget.checked; }}
                  className="size-3.5 accent-foreground focus-visible:ring-1 focus-visible:ring-ring"
                />
                Remember this choice
              </label>
              <div className="mt-1 text-[10px] text-muted-foreground">
                Change later in Settings &gt; Browser &gt; Link Routing.
              </div>
              <div className="mt-3 flex flex-wrap justify-end gap-2">
                {detail.forwardLocalhost ? (
                  <button
                    type="button"
                    onClick={() => {
                      toast.dismiss(t);
                      void detail.forwardLocalhost?.().catch((error) =>
                        toastError(error, "Could not open local port forward."),
                      );
                    }}
                    className="flex h-8 items-center gap-1.5 rounded-md border border-primary/50 bg-primary/10 px-2.5 text-[11px] font-medium text-foreground hover:bg-primary/20"
                  >
                    <Cable className="size-3.5" />
                    {OPEN_VIA_LOCAL_PORT_FORWARD_LABEL}
                  </button>
                ) : null}
                <button
                  type="button"
                  onClick={() => void open("external")}
                  className="flex h-8 items-center gap-1.5 rounded-md border border-border px-2.5 text-[11px] hover:bg-accent"
                >
                  <ExternalLink className="size-3.5" />
                  Web Browser
                </button>
                <button
                  type="button"
                  onClick={() => void open("builtin")}
                  className="flex h-8 items-center gap-1.5 rounded-md bg-foreground px-2.5 text-[11px] text-background hover:opacity-90"
                >
                  <Globe className="size-3.5" />
                  Built-in Browser
                </button>
              </div>
            </div>
          );
        },
        { duration: Infinity },
      );
    };

    window.addEventListener(TERMINAL_LINK_ACTION_EVENT, handler);
    return () => window.removeEventListener(TERMINAL_LINK_ACTION_EVENT, handler);
  }, []);

  return null;
}
