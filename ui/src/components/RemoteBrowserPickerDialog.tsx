import { useCallback, useEffect, useRef, useState, useSyncExternalStore, type FormEvent } from "react";
import { Download, Globe, Loader2, X } from "lucide-react";

import {
  browserTabLabel,
  closePairedBrowserTab,
  getPairedBrowserEngineStatus,
  installPairedBrowserEngine,
  isPairedEngineInstallable,
  listPairedBrowserTabs,
  openOrReusePairedBrowserTab,
  readPairedErrorCode,
  toPairedMachineTab,
  type PairedBrowserTabs,
  type PairedMachineTab,
} from "../lib/pairedBrowserTabs";
import {
  HEADLESS_BROWSER_ID_PREFIX,
  normalizeTabUrl,
  type BrowserSessionSummary,
} from "../remote/headlessBrowserApi";
import { userFacingError } from "../lib/userFacingError";
import { remoteHostStore, selectHostList, type HostEndpoint } from "../state/remoteHostStore";
import { Button } from "./ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "./ui/dialog";
import { IconButton } from "./ui/IconButton";
import { Input } from "./ui/input";

type OpenTab = (hostId: string, browserId: string, label: string) => void;

const ENGINE_POLL_INTERVAL_MS = 1_500;
const ENGINE_INSTALL_TIMEOUT_MS = 10 * 60 * 1_000;
const TERMINAL_POLL_ERROR_CODES = new Set([
  "PAIRED_HOST_UNAVAILABLE",
  "DAEMON_UPDATE_REQUIRED",
  "UNAUTHORIZED",
  "STALE_HOST_GENERATION",
  "MACHINE_GRANT_REQUIRED",
  "UNSUPPORTED_CAPABILITY",
  "NATIVE_CONTEXT_REQUIRED",
]);

type EngineInstallUiState =
  | { kind: "idle" }
  | { kind: "prompt"; pendingUrl: string }
  | { kind: "installing"; pendingUrl: string };

function MachineTabs({ host, onOpen }: { host: HostEndpoint; onOpen: OpenTab }) {
  const [listing, setListing] = useState<PairedBrowserTabs | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [url, setUrl] = useState("");
  const [busy, setBusy] = useState(false);
  const [installState, setInstallState] = useState<EngineInstallUiState>({ kind: "idle" });
  const mountedRef = useRef(true);
  const pollTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const clearPollTimer = useCallback(() => {
    if (pollTimerRef.current !== null) {
      clearTimeout(pollTimerRef.current);
      pollTimerRef.current = null;
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      clearPollTimer();
    };
  }, [clearPollTimer]);

  const load = useCallback(async (live: () => boolean) => {
    try {
      const next = await listPairedBrowserTabs(host);
      if (live()) setListing(next);
    } catch (cause) {
      if (live()) setError(userFacingError(cause, { action: "list its browser tabs" }));
    }
  }, [host]);

  useEffect(() => {
    if (!host.online) {
      clearPollTimer();
      return;
    }
    let live = true;
    setError(null);
    void load(() => live);
    return () => {
      live = false;
    };
  }, [clearPollTimer, host.online, load]);

  const name = host.displayName?.trim() || host.name;

  const openOnHost = useCallback(async (targetUrl: string) => {
    const normalized = normalizeTabUrl(targetUrl);
    if (!normalized) return;
    setBusy(true);
    setError(null);
    try {
      const tab = await openOrReusePairedBrowserTab(host, normalized);
      if (!mountedRef.current) return;
      setInstallState({ kind: "idle" });
      onOpen(host.hostId, tab.browserId, browserTabLabel({ ...tab, url: tab.url ?? normalized }));
    } catch (cause) {
      if (!mountedRef.current) return;
      const code = readPairedErrorCode(cause);
      if (code === "BROWSER_ENGINE_NOT_INSTALLED") {
        if (!isPairedEngineInstallable(cause)) {
          setInstallState({ kind: "idle" });
          setError(`No background browser is published for ${name}'s platform.`);
        } else {
          setInstallState({ kind: "prompt", pendingUrl: normalized });
          setError(`${name} does not have a background browser installed yet.`);
        }
      } else {
        setError(userFacingError(cause, { action: "open that page" }));
      }
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  }, [host, name, onOpen]);

  const startEnginePoll = useCallback((pendingUrl: string, startedAt: number) => {
    clearPollTimer();
    const tick = async () => {
      if (!mountedRef.current) return;
      if (Date.now() - startedAt >= ENGINE_INSTALL_TIMEOUT_MS) {
        setInstallState({ kind: "prompt", pendingUrl });
        setError(`Installing the background browser on ${name} timed out. Try again.`);
        return;
      }
      const latestHost = remoteHostStore.getState().hosts[host.hostId] ?? host;
      if (!latestHost.online) {
        setInstallState({ kind: "prompt", pendingUrl });
        setError(`${name} went offline while installing the background browser.`);
        return;
      }
      try {
        const status = await getPairedBrowserEngineStatus(latestHost);
        if (!mountedRef.current) return;
        if (status.ready) {
          setInstallState({ kind: "idle" });
          await openOnHost(pendingUrl);
          return;
        }
        if (!status.installing && status.lastInstall && !status.lastInstall.ok) {
          setInstallState({ kind: "prompt", pendingUrl });
          setError(status.lastInstall.message || `Background browser install failed on ${name}.`);
          return;
        }
        pollTimerRef.current = setTimeout(() => void tick(), ENGINE_POLL_INTERVAL_MS);
      } catch (cause) {
        if (!mountedRef.current) return;
        const code = readPairedErrorCode(cause);
        if (code && TERMINAL_POLL_ERROR_CODES.has(code)) {
          setInstallState({ kind: "prompt", pendingUrl });
          setError(userFacingError(cause, { action: "check background browser install status" }));
          return;
        }
        pollTimerRef.current = setTimeout(() => void tick(), ENGINE_POLL_INTERVAL_MS);
      }
    };
    pollTimerRef.current = setTimeout(() => void tick(), ENGINE_POLL_INTERVAL_MS);
  }, [clearPollTimer, host, name, openOnHost]);

  const handleInstallEngine = useCallback(async (pendingUrl: string) => {
    setBusy(true);
    setError(null);
    setInstallState({ kind: "installing", pendingUrl });
    try {
      const answer = await installPairedBrowserEngine(host);
      if (!mountedRef.current) return;
      if (answer.installed) {
        setBusy(false);
        await openOnHost(pendingUrl);
        return;
      }
      setBusy(false);
      startEnginePoll(pendingUrl, Date.now());
    } catch (cause) {
      if (!mountedRef.current) return;
      setBusy(false);
      const code = readPairedErrorCode(cause);
      if (code === "BROWSER_ENGINE_INSTALL_BUSY") {
        // Another client already started the install — join its status poll.
        startEnginePoll(pendingUrl, Date.now());
        return;
      }
      if (code === "BROWSER_ENGINE_NOT_INSTALLED" && !isPairedEngineInstallable(cause)) {
        setInstallState({ kind: "idle" });
        setError(`No background browser is published for ${name}'s platform.`);
        return;
      }
      setInstallState({ kind: "prompt", pendingUrl });
      setError(userFacingError(cause, { action: "install the background browser" }));
    }
  }, [host, name, openOnHost, startEnginePoll]);

  const run = async (action: string, task: () => Promise<void>) => {
    if (!mountedRef.current) return;
    setBusy(true);
    setError(null);
    try {
      await task();
    } catch (cause) {
      if (mountedRef.current) {
        setError(userFacingError(cause, { action }));
      }
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const submit = (event: FormEvent) => {
    event.preventDefault();
    const target = normalizeTabUrl(url);
    if (!target) return;
    void openOnHost(target);
  };

  const close = (tab: BrowserSessionSummary) =>
    run("close that tab", async () => {
      await closePairedBrowserTab(host, tab.browserId);
      await load(() => mountedRef.current);
    });

  const machineTabs: readonly PairedMachineTab[] = listing
    ? (listing.machineTabs ?? listing.tabs.map((tab) => toPairedMachineTab(host, tab)))
    : [];
  const liveTabs = machineTabs.filter((tab) => tab.state === "live");
  const asleepTabs = listing?.canOpen
    ? machineTabs.filter((tab) => tab.state === "asleep" && Boolean(tab.url?.trim()))
    : [];

  return (
    <section aria-label={name} className="flex flex-col gap-1.5">
      <h3 className="text-[12px] font-medium text-foreground">{name}</h3>
      {!host.online ? <p className="text-[12px] text-muted-foreground">Offline</p> : null}
      {host.online && !listing && !error ? <p role="status" className="text-[12px] text-muted-foreground">Loading tabs...</p> : null}
      {error ? <p role="alert" className="text-[12px] text-status-warning">{error}</p> : null}
      {installState.kind === "prompt" ? (
        <div className="flex items-center gap-2 rounded-md border border-border bg-muted/40 px-2.5 py-2">
          <Button
            type="button"
            size="sm"
            disabled={busy}
            onClick={() => void handleInstallEngine(installState.pendingUrl)}
          >
            <Download className="mr-1.5 size-3.5" aria-hidden="true" />
            {`Install background browser on ${name}`}
          </Button>
        </div>
      ) : null}
      {installState.kind === "installing" ? (
        <p role="status" className="flex items-center gap-1.5 text-[12px] text-muted-foreground">
          <Loader2 className="size-3.5 animate-spin" aria-hidden="true" />
          {`Installing background browser on ${name}…`}
        </p>
      ) : null}
      {host.online && listing && liveTabs.length === 0 && asleepTabs.length === 0 ? (
        <p className="text-[12px] text-muted-foreground">
          No open tabs on this machine.
        </p>
      ) : null}
      {host.online && liveTabs.length > 0 ? (
        <ul className="flex flex-col">
          {liveTabs.map((tab) => {
            const isHeadless = tab.owner === "headless" || tab.browserId.startsWith(HEADLESS_BROWSER_ID_PREFIX);
            const isHiddenDesktop = !isHeadless && tab.visible === false;
            return (
              <li key={tab.browserId} className="flex items-center gap-1">
                <button
                  type="button"
                  disabled={busy || installState.kind === "installing"}
                  onClick={() => onOpen(host.hostId, tab.browserId, browserTabLabel(tab))}
                  className="flex min-w-0 flex-1 items-center gap-2 rounded-md px-2 py-1.5 text-left text-[12px] hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <Globe className="size-3.5 shrink-0 text-primary" aria-hidden="true" />
                  <span className="truncate text-foreground">{browserTabLabel(tab)}</span>
                  {isHeadless ? (
                    <span className="shrink-0 rounded bg-muted px-1.5 py-0.5 text-[10px] text-muted-foreground">
                      Background
                    </span>
                  ) : isHiddenDesktop ? (
                    <span
                      title="Hidden tab — showing it focuses that computer"
                      className="shrink-0 rounded bg-muted px-1.5 py-0.5 text-[10px] text-muted-foreground"
                    >
                      Hidden
                    </span>
                  ) : null}
                  <span className="min-w-0 flex-1 truncate text-muted-foreground">{tab.url}</span>
                </button>
                {isHeadless ? (
                  <IconButton label={`Close ${browserTabLabel(tab)}`} disabled={busy} onClick={() => void close(tab)}>
                    <X className="size-3.5" aria-hidden="true" />
                  </IconButton>
                ) : null}
              </li>
            );
          })}
        </ul>
      ) : null}
      {host.online && asleepTabs.length > 0 ? (
        <div className="flex flex-col gap-1 pt-1">
          <p className="text-[11px] font-medium text-muted-foreground">{`Saved on ${name}`}</p>
          <ul className="flex flex-col">
            {asleepTabs.map((tab) => (
              <li key={tab.tabId || tab.browserId} className="flex items-center gap-1">
                <button
                  type="button"
                  disabled={busy || installState.kind === "installing"}
                  onClick={() => {
                    if (tab.url) void openOnHost(tab.url);
                  }}
                  className="flex min-w-0 flex-1 items-center gap-2 rounded-md px-2 py-1.5 text-left text-[12px] text-muted-foreground hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <Globe className="size-3.5 shrink-0 opacity-70" aria-hidden="true" />
                  <span className="truncate text-foreground">{browserTabLabel(tab)}</span>
                  <span className="shrink-0 rounded bg-muted px-1.5 py-0.5 text-[10px] text-muted-foreground">
                    Asleep
                  </span>
                  <span className="min-w-0 flex-1 truncate text-muted-foreground">{tab.url}</span>
                </button>
              </li>
            ))}
          </ul>
        </div>
      ) : null}
      {host.online && listing?.canOpen ? (
        <form onSubmit={submit} className="flex items-center gap-2">
          <Input
            value={url}
            onChange={(event) => setUrl(event.target.value)}
            aria-label={`Address to open on ${name}`}
            placeholder="Open a new tab: example.com or localhost:3000"
            autoCapitalize="none"
            autoCorrect="off"
            spellCheck={false}
            className="h-8"
          />
          <Button type="submit" size="sm" disabled={busy || installState.kind === "installing" || !url.trim()}>Open</Button>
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
