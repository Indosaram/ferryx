// First import: installs the crypto.randomUUID polyfill before any other module evaluates.
// It replaces an inline <script> in index.html, so the desktop CSP needs no 'unsafe-inline'.
import "./lib/uuid";
import { installTauriEventUnlistenGuard } from "./lib/tauriEventGuard";
import { isDesktopShell, isMobileCompanion } from "./lib/clientRuntime";
import React from "react";
import ReactDOM from "react-dom/client";
import { BUILD_STAMP } from "./lib/buildStamp";
import { installSettingsRuntimeBridge } from "./lib/settingsRuntimeBridge";
import { installContextMenuGuard } from "./lib/contextMenuGuard";
import { ContextMenuHost } from "./components/ui/ContextMenuHost";
import { RootErrorBoundary } from "./components/RootErrorBoundary";
import { isMacShortcutPlatform } from "./lib/shortcuts";
import { installShortcutDiagnostics } from "./lib/shortcutDiagnostics";
import { installPageHiddenAttribute } from "./lib/pageVisibility";
import { isSwitchDebugEnabled, switchDebug } from "./lib/switchDebug";
import { bootTrace, describeRejection } from "./lib/tauri";
import { applyCachedTerminalBackground } from "./lib/terminalSettings";
import { startUpgradeSnapshot } from "./remote/upgradeSnapshot";
import "./index.css";
import "./settings-runtime.css";

document.documentElement.classList.toggle("platform-macos", isMacShortcutPlatform());
installTauriEventUnlistenGuard();
const applyStoredSettings = () => {
  installSettingsRuntimeBridge();
  applyCachedTerminalBackground();
};
// The phone app can get newer data first, so nothing may read its storage before.
const phoneStorageReady = isMobileCompanion() ? startUpgradeSnapshot().then(applyStoredSettings) : null;
if (!phoneStorageReady) applyStoredSettings();
const stopPageHiddenAttribute = installPageHiddenAttribute();
import.meta.hot?.dispose(stopPageHiddenAttribute);

if (import.meta.env.DEV && import.meta.env.VITE_DISABLE_REACT_DEVTOOLS !== "1") {
  void import("react-grab");
  void import("react-scan");
}

const isTauriApp = isDesktopShell(typeof window !== "undefined" && Boolean((window as any).__TAURI_INTERNALS__));
const stopContextMenuGuard = installContextMenuGuard(isTauriApp);
import.meta.hot?.dispose(stopContextMenuGuard);
// The desktop mail engine syncs with Mail closed, so account session changes are handed over here.
if (isTauriApp) {
  void import("./mail/mailSync")
    .then(({ watchAccountSession }) => {
      const stop = watchAccountSession();
      import.meta.hot?.dispose(stop);
    })
    .catch((error: unknown) => console.warn("[mail] account session watch failed", error));
}
// Build identity is exposed for support: a stale phone bundle is then visible on the device itself.
document.documentElement.dataset.ferryxBuild = BUILD_STAMP;
console.info(`Ferryx ${isTauriApp ? "desktop" : "remote client"} build ${BUILD_STAMP}`);
// TEMPORARY-DIAGNOSTIC: install before App import, without changing routing.
// Only when switch-debug tracing is on (dev build or VITE_SWITCH_DEBUG=1), never in a plain release build.
if (isTauriApp && isSwitchDebugEnabled) {
  const stop = installShortcutDiagnostics();
  import.meta.hot?.dispose(stop);
}
void bootTrace(isTauriApp ? "tauri.detected" : "tauri.absent", { href: location.href });
const onWindowError = (event: ErrorEvent) => {
  switchDebug("shortcut.webview.error", { errorType: event.error instanceof Error ? event.error.name : typeof event.error });
  void bootTrace("window.error", {
    message: event.message,
    filename: event.filename?.split("/").pop(),
    line: event.lineno,
  });
};
const onUnhandledRejection = (event: PromiseRejectionEvent) => {
  switchDebug("shortcut.webview.unhandledrejection", { errorType: event.reason instanceof Error ? event.reason.name : typeof event.reason });
  void bootTrace("unhandled.rejection", { reason: describeRejection(event.reason).slice(0, 200) });
};
window.addEventListener("error", onWindowError);
window.addEventListener("unhandledrejection", onUnhandledRejection);
import.meta.hot?.dispose(() => {
  window.removeEventListener("error", onWindowError);
  window.removeEventListener("unhandledrejection", onUnhandledRejection);
});

async function boot() {
  const el = document.getElementById("root");
  if (!el) return;

  if (isTauriApp && new URLSearchParams(window.location.search).has("popout")) {
    void bootTrace("mail.popout.import.start");
    const { MailPopoutShell } = await import("./mail/MailPopoutShell");
    ReactDOM.createRoot(el).render(
      <React.StrictMode>
        <RootErrorBoundary>
          <MailPopoutShell />
          <ContextMenuHost />
        </RootErrorBoundary>
      </React.StrictMode>,
    );
    void bootTrace("mail.popout.render.done");
    return;
  }

  if (isTauriApp) {
    void bootTrace("app.import.start");
    // Resolve the new-vs-existing install default before App can persist any workspace state.
    // App's module graph only starts evaluating after this, so the default is in place first.
    const { loadAdvancedFeatures } = await import("./lib/advancedFeatures");
    loadAdvancedFeatures();
    const appModule = import("./App");
    // If a module below fails first, boot rejects with that error; this only keeps the App import
    // from also surfacing as an unhandled rejection. The await further down still sees its error.
    appModule.catch(() => undefined);
    const [
      { removeRetiredSessionStorageKeys, removeRetiredStorageKeys },
      { installNativeShortcutTablePush },
      { bootstrapPairedHostInventory },
      { bootstrapPairedHostReachability },
      { bootstrapPairedHostPlatforms },
      { bootstrapPairedHostRoute },
      tailscaleDiscovery,
      { installDesktopLaneLifecycleTransport },
      { startPerfCounters },
      { scheduleStartupBootstraps },
    ] = await Promise.all([
      import("./lib/storageKeys"),
      import("./lib/nativeShortcutTable"),
      import("./lib/pairedHostInventory"),
      import("./lib/pairedHostReachability"),
      import("./lib/pairedHostPlatform"),
      import("./lib/pairedHostRoute"),
      // Tailscale discovery publishes the app-global SSH host inventory; only the primary window
      // loads and runs it so a secondary window ("ws-<id>") does not race it.
      import("./lib/windowIdentity").then(({ isPrimaryWindow }) =>
        isPrimaryWindow() ? import("./lib/tailscaleDiscovery") : null,
      ),
      import("./lib/desktopLaneLifecycle"),
      import("./lib/perfCounters"),
      import("./state/startupSettled"),
    ]);
    // The per-desktop Inbox history and the Changes panel's line notes are gone; drop their keys.
    removeRetiredStorageKeys();
    removeRetiredSessionStorageKeys();
    const stopNativeShortcutTablePush = installNativeShortcutTablePush();
    import.meta.hot?.dispose(stopNativeShortcutTablePush);
    // Not secondary: restoring a paired project waits for this list, and the window settles only
    // once that project is restored, so a list that waited for settling would never be read.
    void bootstrapPairedHostInventory();
    // Paired-host probes and Tailscale discovery are secondary: they wait until the window has
    // painted its first meaningful content (or settled on an empty project or a boot error), so
    // they never compete with the session restore that decides when the window is revealed. Only a
    // project on a paired machine starts the paired ones earlier: its restore needs them.
    let stopDiscovery: (() => void) | null = null;
    const stopStartupBootstraps = scheduleStartupBootstraps({
      pairedHosts: () => {
        void bootstrapPairedHostReachability();
        void bootstrapPairedHostPlatforms();
        void bootstrapPairedHostRoute();
      },
      secondary: () => {
        if (tailscaleDiscovery) stopDiscovery = tailscaleDiscovery.startTailscaleDiscovery();
      },
    });
    import.meta.hot?.dispose(() => {
      stopStartupBootstraps();
      stopDiscovery?.();
    });
    installDesktopLaneLifecycleTransport();
    import.meta.hot?.dispose(startPerfCounters());
    const { default: App } = await appModule;
    void bootTrace("app.imported");
    ReactDOM.createRoot(el).render(
      <React.StrictMode>
        <RootErrorBoundary>
          <App />
          <ContextMenuHost />
        </RootErrorBoundary>
      </React.StrictMode>,
    );
    void bootTrace("render.done");
    return;
  }

  await phoneStorageReady;
  const { RemoteApp } = await import("./remote/RemoteApp");
  ReactDOM.createRoot(el).render(
    <React.StrictMode>
      <RootErrorBoundary>
        <RemoteApp />
        <ContextMenuHost />
      </RootErrorBoundary>
    </React.StrictMode>,
  );
}

boot().catch((error: unknown) => {
  console.error("Ferryx boot failed", error);
  void bootTrace("boot.failed", { reason: describeRejection(error).slice(0, 200) });
  // Plain DOM on purpose: React or the app bundle may be what failed to load. Tokens may be
  // missing too, so the screen leans on the inline document colours set in index.html.
  const el = document.getElementById("root");
  if (!el) return;
  const screen = document.createElement("main");
  screen.setAttribute("role", "alert");
  screen.style.cssText =
    "min-height:100dvh;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:1rem;" +
    "padding:max(env(safe-area-inset-top),1.5rem) 1.5rem max(env(safe-area-inset-bottom),1.5rem);" +
    "font:1rem/1.5 system-ui,sans-serif;text-align:center";
  const message = document.createElement("p");
  message.textContent = navigator.onLine === false
    ? "You're offline and Ferryx isn't saved on this device yet. Connect and reload."
    : "Ferryx couldn't start. Reload to try again.";
  const reload = document.createElement("button");
  reload.type = "button";
  reload.textContent = "Reload";
  reload.style.cssText =
    "min-height:2.75rem;padding:0 1.25rem;border-radius:0.5rem;border:1px solid currentColor;background:transparent;color:inherit;font:inherit";
  reload.addEventListener("click", () => location.reload());
  const build = document.createElement("p");
  build.textContent = `Build ${BUILD_STAMP}`;
  build.style.cssText = "font-size:0.75rem;opacity:0.7";
  screen.replaceChildren(message, reload, build);
  el.replaceChildren(screen);
});
