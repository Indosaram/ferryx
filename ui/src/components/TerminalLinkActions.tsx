import { useEffect } from "react";
import { ArrowRightLeft, Copy, ExternalLink, Globe, Monitor, X } from "lucide-react";

import { saveBrowserSettings } from "../lib/browserSettings";
import { copyTextToClipboard } from "../lib/clipboard";
import {
  REMOTE_LOCALHOST_ACTION_EVENT,
  routeContextualLink,
  routeHttpLink,
  TERMINAL_LINK_ACTION_EVENT,
  type RemoteLocalhostActionRequest,
  type RemoteLocalhostDestination,
  type TerminalLinkActionRequest,
} from "../lib/linkRouting";
import { toast } from "./ui/sonner";

export function TerminalLinkActions() {
  useEffect(() => {
    const handler = (event: Event) => {
      const detail = (event as CustomEvent<TerminalLinkActionRequest>).detail;
      const url = detail?.url;
      if (!url) return;
      const source = detail.source ?? "terminal";

      let rememberChoice = false;
      toast.custom(
        (t) => {
          const open = async (destination: "builtin" | "external") => {
            toast.dismiss(t);
            try {
              await routeHttpLink(url, { source, destination });
              if (rememberChoice) {
                saveBrowserSettings({
                  linkClickTarget: destination,
                  modifierClickTarget: destination,
                  openLinksInBuiltInBrowser: destination === "builtin",
                  showTerminalLinkActions: false,
                });
              }
            } catch {
              // ignore routing error
            }
          };

          const copy = async () => {
            toast.dismiss(t);
            const ok = await copyTextToClipboard(url).catch(() => false);
            if (ok) toast.success("Link copied");
            else toast.error("Could not copy to clipboard.");
          };

          return (
            <div
              role="dialog"
              aria-label="Terminal link actions"
              data-native-terminal-yield="off"
              onKeyDown={(e) => {
                if (e.key === "Escape") {
                  e.preventDefault();
                  toast.dismiss(t);
                }
              }}
              className="w-[min(26rem,calc(100vw-2rem))] rounded-xl border border-border bg-popover p-3 text-popover-foreground shadow-2xl"
            >
              <div className="flex items-start gap-3">
                <Globe className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
                <div className="min-w-0 flex-1">
                  <div className="text-xs font-semibold">{source === "chat" ? "Open link" : "Open terminal link"}</div>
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
                <button
                  type="button"
                  onClick={() => void copy()}
                  className="flex h-8 items-center gap-1.5 rounded-md border border-border px-2.5 text-[11px] hover:bg-accent"
                >
                  <Copy className="size-3.5" />
                  Copy link
                </button>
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

    const remoteHandler = (event: Event) => {
      const detail = (event as CustomEvent<RemoteLocalhostActionRequest>).detail;
      if (!detail?.url || !detail.origin) return;

      let rememberChoice = false;
      const isPaired = detail.origin.kind === "paired";
      const hostLabel = detail.origin.hostLabel;

      toast.custom(
        (t) => {
          const choose = async (mode: RemoteLocalhostDestination) => {
            toast.dismiss(t);
            try {
              const outcome = await routeContextualLink(detail.url, {
                source: detail.source,
                origin: detail.origin,
                shiftKey: detail.shiftKey,
                modifierKey: detail.modifierKey,
                remoteLocalhostMode: mode,
                skipChooser: true,
              });
              if (
                outcome !== "refused" &&
                rememberChoice &&
                (mode === "remote-browser" || mode === "port-forward")
              ) {
                saveBrowserSettings({
                  remoteLocalhostAction: mode,
                  ...(detail.source === "chat" ? { showTerminalLinkActions: false } : {}),
                });
              }
            } catch {
              // ignore routing error
            }
          };

          const copy = async () => {
            toast.dismiss(t);
            const ok = await copyTextToClipboard(detail.url).catch(() => false);
            if (ok) toast.success("Link copied");
            else toast.error("Could not copy to clipboard.");
          };

          return (
            <div
              role="dialog"
              aria-label="Remote localhost link actions"
              data-native-terminal-yield="off"
              onKeyDown={(e) => {
                if (e.key === "Escape") {
                  e.preventDefault();
                  toast.dismiss(t);
                }
              }}
              className="w-[min(28rem,calc(100vw-2rem))] rounded-xl border border-border bg-popover p-3 text-popover-foreground shadow-2xl"
            >
              <div className="flex items-start gap-3">
                <Monitor className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
                <div className="min-w-0 flex-1">
                  <div className="text-xs font-semibold">Open localhost link from {hostLabel}</div>
                  <div className="mt-1 truncate font-mono text-[10px] text-muted-foreground" title={detail.url}>
                    {detail.url}
                  </div>
                </div>
                <button
                  type="button"
                  aria-label="Close remote link actions"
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
                  onChange={(e) => { rememberChoice = e.currentTarget.checked; }}
                  className="size-3.5 accent-foreground focus-visible:ring-1 focus-visible:ring-ring"
                />
                Remember this choice
              </label>
              <div className="mt-1 text-[10px] text-muted-foreground">
                Change later in Settings &gt; Browser &gt; Link Routing.
              </div>
              <div className="mt-3 flex flex-wrap justify-end gap-2">
                <button
                  type="button"
                  onClick={() => void copy()}
                  className="flex h-8 items-center gap-1.5 rounded-md border border-border px-2.5 text-[11px] hover:bg-accent"
                >
                  <Copy className="size-3.5" />
                  Copy
                </button>
                <button
                  type="button"
                  onClick={() => void choose("local")}
                  className="flex h-8 items-center gap-1.5 rounded-md border border-border px-2.5 text-[11px] hover:bg-accent"
                >
                  <ExternalLink className="size-3.5" />
                  Open locally
                </button>
                <button
                  type="button"
                  onClick={() => void choose("port-forward")}
                  className={
                    isPaired
                      ? "flex h-8 items-center gap-1.5 rounded-md border border-border px-2.5 text-[11px] hover:bg-accent"
                      : "flex h-8 items-center gap-1.5 rounded-md bg-foreground px-2.5 text-[11px] text-background hover:opacity-90"
                  }
                >
                  <ArrowRightLeft className="size-3.5" />
                  Forward port
                </button>
                {isPaired ? (
                  <button
                    type="button"
                    onClick={() => void choose("remote-browser")}
                    className="flex h-8 items-center gap-1.5 rounded-md bg-foreground px-2.5 text-[11px] text-background hover:opacity-90"
                  >
                    <Monitor className="size-3.5" />
                    Open on {hostLabel}
                  </button>
                ) : null}
              </div>
            </div>
          );
        },
        { duration: Infinity },
      );
    };

    window.addEventListener(TERMINAL_LINK_ACTION_EVENT, handler);
    window.addEventListener(REMOTE_LOCALHOST_ACTION_EVENT, remoteHandler);
    return () => {
      window.removeEventListener(TERMINAL_LINK_ACTION_EVENT, handler);
      window.removeEventListener(REMOTE_LOCALHOST_ACTION_EVENT, remoteHandler);
    };
  }, []);

  return null;
}
