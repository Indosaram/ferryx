// Opening a tab on the computer, and installing the browser engine it needs when it is missing.
import { strings } from "../../strings";
import { BrowserRouteError, getEngineInstallStatus, type HostRequest, installBrowserEngine, normalizeTabUrl, openHeadlessTab, parseEngineInstallFrame, type Tab } from "./reference";
import { refusalOf } from "./refusals";

const say = strings.browser;
const POLL_MS = 3_000;
const POLLS = 300;

export type NewTabPhase =
  | { kind: "form"; error: string | null }
  | { kind: "opening" }
  | { kind: "needsInstall" }
  /** `joined`: the install was running already. */
  | { kind: "installing"; received: number | null; total: number | null; joined: boolean }
  | { kind: "installFailed"; message: string; detail: string | null }
  | { kind: "unsupported" };

const REASONS: Readonly<Record<string, string>> = {
  diskFull: say.install.diskFull,
  network: say.install.network,
  partial: say.install.partial,
  checksumMismatch: say.install.unverified,
  badSignature: say.install.unverified,
  unsigned: say.install.unverified,
  unsupported: say.install.noEngine,
};

export type NewTab = Readonly<{
  open: (address: string) => void;
  install: () => void;
  /** Back to the address form. */
  reset: () => void;
  /** An event of the computer. */
  onEvent: (event: unknown) => void;
  stop: () => void;
}>;

export function createNewTab(request: HostRequest, onPhase: (phase: NewTabPhase) => void, onOpened: (tab: Tab) => void): NewTab {
  let phase: NewTabPhase = { kind: "form", error: null };
  let wanted: string | null = null;
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const set = (next: NewTabPhase) => {
    if (stopped) return;
    if (next.kind !== "installing") clearTimeout(timer);
    phase = next;
    onPhase(next);
  };
  const failed = (message: string, detail: string | null) => set({ kind: "installFailed", message, detail });
  const failedFor = (reason: string | null, detail: string) => failed((reason && REASONS[reason]) || say.install.failed, detail || null);

  const open = async (url: string) => {
    wanted = url;
    set({ kind: "opening" });
    try {
      const tab = await openHeadlessTab(request, url);
      wanted = null;
      set({ kind: "form", error: null });
      if (!stopped) onOpened(tab);
    } catch (error) {
      const code = error instanceof BrowserRouteError ? error.code : null;
      if (code === "BROWSER_ENGINE_NOT_INSTALLED") set({ kind: "needsInstall" });
      else if (code === "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED") set({ kind: "unsupported" });
      else set({ kind: "form", error: openError(error) });
    }
  };
  const installed = () => (wanted === null ? set({ kind: "form", error: null }) : void open(wanted));

  // The events tell of the progress. The poll finds an end whose event never came.
  const poll = (left: number) => {
    timer = setTimeout(async () => {
      const status = await getEngineInstallStatus(request).catch((error: unknown) => {
        console.warn("the install status could not be read", error);
        return null;
      });
      if (stopped || phase.kind !== "installing") return;
      if (!status || status.installing) return left > 1 ? poll(left - 1) : failed(say.install.silent, null);
      const { lastInstall: last } = status;
      if (status.ready || last?.ok) installed();
      else if (last) failedFor(last.reason, last.message);
      else failed(say.install.stopped, null);
    }, POLL_MS);
  };
  const install = async () => {
    set({ kind: "installing", received: null, total: null, joined: false });
    try {
      const answer = await installBrowserEngine(request);
      // The install may have ended by an event while the answer was on its way.
      if (stopped || phase.kind !== "installing") return;
      if (answer.installed) return installed();
      set({ ...phase, joined: !answer.started });
      poll(POLLS);
    } catch (error) {
      const refused = refusalOf(error);
      failed(refused.code === "BROWSER_FORBIDDEN" ? say.install.viewOnly : say.install.failed, error instanceof Error ? error.message : null);
    }
  };
  return {
    open: (address) => void open(normalizeTabUrl(address)),
    install: () => void install(),
    reset: () => set({ kind: "form", error: null }),
    onEvent(event) {
      const update = parseEngineInstallFrame(event);
      if (!update) return;
      if (update.kind === "progress") {
        if (phase.kind !== "installing" && phase.kind !== "needsInstall" && phase.kind !== "installFailed") return;
        const watching = phase.kind === "installing";
        const joined = phase.kind === "installing" ? phase.joined : true;
        set({ kind: "installing", received: update.receivedBytes, total: update.totalBytes, joined });
        if (!watching) poll(POLLS);
      } else if (phase.kind === "installing") {
        if (update.ok) installed();
        else failedFor(update.reason, update.message);
      }
    },
    stop() {
      stopped = true;
      clearTimeout(timer);
    },
  };
}

function openError(error: unknown): string {
  const { code, message } = refusalOf(error);
  return code.startsWith("BROWSER_") ? message : say.openFailed;
}
