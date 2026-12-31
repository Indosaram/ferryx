import { useCallback, useEffect, useState, useSyncExternalStore, type FormEvent } from "react";
import { Globe, X } from "lucide-react";

import {
  browserTabLabel,
  closePairedBrowserTab,
  listPairedBrowserTabs,
  openPairedBrowserTab,
  type PairedBrowserTabs,
} from "../lib/pairedBrowserTabs";
import { HEADLESS_BROWSER_ID_PREFIX, normalizeTabUrl, type BrowserSessionSummary } from "../remote/headlessBrowserApi";
import { plainError, type PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import { remoteHostStore, selectHostList, type HostEndpoint } from "../state/remoteHostStore";
import { Button } from "./ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "./ui/dialog";
import { ErrorNote } from "./ui/ErrorNote";
import { IconButton } from "./ui/IconButton";
import { Input } from "./ui/input";

type OpenTab = (hostId: string, browserId: string, label: string) => void;

function MachineTabs({ host, onOpen }: { host: HostEndpoint; onOpen: OpenTab }) {
  const [listing, setListing] = useState<PairedBrowserTabs | null>(null);
  const [error, setError] = useState<PlainError | null>(null);
  const [url, setUrl] = useState("");
  const [busy, setBusy] = useState(false);

  const load = useCallback(async (live: () => boolean) => {
    try {
      const next = await listPairedBrowserTabs(host);
      if (live()) setListing(next);
    } catch (cause) {
      if (live()) setError(plainError(cause, tr("Couldn't list its browser tabs.", "브라우저 탭을 불러오지 못했습니다.")));
    }
  }, [host]);

  useEffect(() => {
    if (!host.online) return;
    let live = true;
    setError(null);
    void load(() => live);
    return () => {
      live = false;
    };
  }, [host.online, load]);

  const run = async (lead: string, task: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await task();
    } catch (cause) {
      setError(plainError(cause, lead));
    } finally {
      setBusy(false);
    }
  };
  const submit = (event: FormEvent) => {
    event.preventDefault();
    const target = normalizeTabUrl(url);
    if (!target) return;
    void run(tr("Couldn't open that page.", "페이지를 열지 못했습니다."), async () => {
      const tab = await openPairedBrowserTab(host, target);
      onOpen(host.hostId, tab.browserId, browserTabLabel({ ...tab, url: tab.url ?? target }));
    });
  };
  const close = (tab: BrowserSessionSummary) =>
    run(tr("Couldn't close that tab.", "탭을 닫지 못했습니다."), async () => {
      await closePairedBrowserTab(host, tab.browserId);
      await load(() => true);
    });

  const name = host.displayName?.trim() || host.name;
  return (
    <section aria-label={name} className="flex flex-col gap-1.5">
      <h3 className="text-[12px] font-medium text-foreground">{name}</h3>
      {!host.online ? <p className="text-[12px] text-muted-foreground">Offline</p> : null}
      {host.online && !listing && !error ? <p role="status" className="text-[12px] text-muted-foreground">Loading tabs...</p> : null}
      {error ? <ErrorNote error={error} className="text-status-warning" /> : null}
      {host.online && listing?.tabs.length === 0 ? (
        <p className="text-[12px] text-muted-foreground">
          No open tabs. Ferryx on that machine shares the browser tabs of the worktree it is showing.
        </p>
      ) : null}
      {host.online && listing ? (
        <ul className="flex flex-col">
          {listing.tabs.map((tab) => (
            <li key={tab.browserId} className="flex items-center gap-1">
              <button
                type="button"
                onClick={() => onOpen(host.hostId, tab.browserId, browserTabLabel(tab))}
                className="flex min-w-0 flex-1 items-center gap-2 rounded-md px-2 py-1.5 text-left text-[12px] hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <Globe className="size-3.5 shrink-0 text-primary" aria-hidden="true" />
                <span className="truncate text-foreground">{browserTabLabel(tab)}</span>
                <span className="min-w-0 flex-1 truncate text-muted-foreground">{tab.url}</span>
              </button>
              {tab.browserId.startsWith(HEADLESS_BROWSER_ID_PREFIX) ? (
                <IconButton label={`Close ${browserTabLabel(tab)}`} disabled={busy} onClick={() => void close(tab)}>
                  <X className="size-3.5" aria-hidden="true" />
                </IconButton>
              ) : null}
            </li>
          ))}
        </ul>
      ) : null}
      {host.online && listing?.canOpen ? (
        <form onSubmit={submit} className="flex items-center gap-2">
          <Input
            value={url}
            onChange={(event) => setUrl(event.target.value)}
            aria-label={`Address to open on ${name}`}
            placeholder="Open a new tab: example.com"
            autoCapitalize="none"
            autoCorrect="off"
            spellCheck={false}
            className="h-8"
          />
          <Button type="submit" size="sm" disabled={busy || !url.trim()}>Open</Button>
        </form>
      ) : null}
    </section>
  );
}

/** Picks a browser tab on a paired machine, or opens a new one there. */
export function RemoteBrowserPickerDialog({ onOpen, onClose }: { onOpen: OpenTab; onClose: () => void }) {
  const state = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const hosts = selectHostList(state)
    .filter((host) => host.authStatus === "paired" && host.grantScope === "machine")
    .sort((a, b) => Number(b.online) - Number(a.online));
  return (
    <Dialog open onOpenChange={(open) => (!open ? onClose() : undefined)}>
      <DialogContent data-testid="remote-browser-picker">
        <DialogTitle>Browser tab on another machine</DialogTitle>
        <DialogDescription>The page keeps running there, with that machine's logins and network.</DialogDescription>
        {hosts.length === 0 ? (
          <p className="text-[12px] text-muted-foreground">No paired machines. Pair one in Settings &gt; Remote.</p>
        ) : (
          <div className="flex max-h-[60vh] flex-col gap-4 overflow-y-auto">
            {hosts.map((host) => (
              <MachineTabs
                key={host.hostId}
                host={host}
                onOpen={(...target) => {
                  onClose();
                  onOpen(...target);
                }}
              />
            ))}
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}
