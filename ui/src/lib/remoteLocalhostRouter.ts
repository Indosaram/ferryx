import { toast } from "../components/ui/sonner";
import { userFacingError } from "./userFacingError";
import { remoteHostStore, type HostEndpoint } from "../state/remoteHostStore";
import {
  routeHttpLink,
  type LinkDestination,
  type LinkOriginContext,
  type LinkRoutingSource,
  type RemoteLocalhostOpenRequest,
} from "./linkRouting";
import {
  browserTabLabel,
  getPairedBrowserEngineStatus,
  installPairedBrowserEngine,
  isPairedEngineInstallable,
  openOrReusePairedBrowserTab,
  readPairedErrorCode,
} from "./pairedBrowserTabs";
import {
  startPairedForward,
  stopPairedForward,
  type PairedForwardView,
  type StartPairedForwardArgs,
} from "./pairedForwards";
import {
  rewriteLoopbackUrlForLocalPort,
  type ParsedRemoteLoopback,
} from "./remoteLoopbackLink";
import { describeTunnelFailure } from "./sshTunnelErrors";
import {
  hostRevisionFromList,
  listTunnels,
  SshTunnelBridgeError,
  startTunnel,
  stopTunnel,
  type StartTunnelOptions,
  type TunnelListResponse,
  type TunnelStartResponse,
  type TunnelStopResponse,
  type TunnelView,
} from "./sshTunnels";

const ENGINE_POLL_INTERVAL_MS = 1_500;
const ENGINE_INSTALL_TIMEOUT_MS = 10 * 60 * 1_000;
const TERMINAL_ENGINE_POLL_CODES = new Set([
  "PAIRED_HOST_UNAVAILABLE",
  "DAEMON_UPDATE_REQUIRED",
  "UNAUTHORIZED",
  "STALE_HOST_GENERATION",
  "MACHINE_GRANT_REQUIRED",
  "UNSUPPORTED_CAPABILITY",
  "NATIVE_CONTEXT_REQUIRED",
]);

export interface RemoteLocalhostRouterDeps {
  getPairedHost?: (hostId: string) => HostEndpoint | undefined;
  openOrReusePairedTab?: typeof openOrReusePairedBrowserTab;
  installPairedEngine?: typeof installPairedBrowserEngine;
  getPairedEngineStatus?: typeof getPairedBrowserEngineStatus;
  openRemoteBrowserTab: (hostId: string, browserId: string, label: string) => void;
  startPairedForward?: (args: StartPairedForwardArgs) => Promise<PairedForwardView>;
  stopPairedForward?: (forwardId: string) => Promise<boolean>;
  listSshTunnels?: () => Promise<TunnelListResponse>;
  startSshTunnel?: (options: StartTunnelOptions) => Promise<TunnelStartResponse>;
  stopSshTunnel?: (runtimeId: string) => Promise<TunnelStopResponse>;
  openLocalUrl?: (
    url: string,
    options: { shiftKey?: boolean; modifierKey?: boolean; source?: LinkRoutingSource },
  ) => Promise<LinkDestination>;
  notify?: {
    info: (message: string, opts?: { action?: { label: string; onClick: () => void }; cancel?: { label: string; onClick: () => void } }) => unknown;
    error: (message: string, opts?: { action?: { label: string; onClick: () => void } }) => unknown;
    success: (message: string) => unknown;
  };
  pollIntervalMs?: number;
  installTimeoutMs?: number;
}

function readErrorCode(cause: unknown): string | null {
  if (cause instanceof SshTunnelBridgeError) return cause.code;
  return readPairedErrorCode(cause);
}

function isCompatibleLoopbackRemoteHost(
  tunnelRemoteHost: string,
  parsed: ParsedRemoteLoopback,
): boolean {
  const normalized = tunnelRemoteHost.trim().toLowerCase().replace(/^\[|\]$/g, "");
  if (parsed.targetLoopbackHost === "::1") {
    return normalized === "::1" || normalized === "localhost";
  }
  if (!parsed.allowIpv6Fallback) {
    return normalized === "127.0.0.1" || normalized === "localhost";
  }
  return normalized === "127.0.0.1" || normalized === "localhost" || normalized === "::1";
}

const inFlightEngineInstalls = new Map<string, Promise<void>>();

function findReusableSshTunnel(
  views: readonly TunnelView[],
  hostId: string,
  parsed: ParsedRemoteLoopback,
): TunnelView | null {
  const listening = views.filter(
    (view) =>
      view.hostId === hostId
      && view.state === "listening"
      && view.remotePort === parsed.port
      && view.localPort > 0
      && isCompatibleLoopbackRemoteHost(view.remoteHost, parsed),
  );
  if (listening.length === 0) return null;
  // Prefer a tunnel already bound to the exact requested port when multiple exist.
  return listening.find((view) => view.localPort === parsed.port) ?? listening[0];
}

function getValidatedPairedHost(
  hostId: string,
  hostLabel: string,
  getHost: (id: string) => HostEndpoint | undefined,
): { ok: true; host: HostEndpoint; generation: string } | { ok: false; message: string } {
  const host = getHost(hostId);
  if (!host) {
    return { ok: false, message: `${hostLabel} is no longer paired.` };
  }
  if (host.authStatus !== "paired" || host.grantScope !== "machine") {
    return { ok: false, message: `${hostLabel} needs machine pairing before opening its localhost links.` };
  }
  if (!host.online) {
    return { ok: false, message: `${hostLabel} is offline. Bring it online to open localhost links.` };
  }
  const generation = host.generation?.trim();
  if (!generation) {
    return { ok: false, message: `${hostLabel} is refreshing its pairing state. Try again in a moment.` };
  }
  return { ok: true, host, generation };
}

async function openPairedPortForward(
  host: HostEndpoint,
  generation: string,
  hostLabel: string,
  parsed: ParsedRemoteLoopback,
  request: RemoteLocalhostOpenRequest,
  deps: Required<
    Pick<
      RemoteLocalhostRouterDeps,
      "startPairedForward" | "stopPairedForward" | "openLocalUrl" | "notify"
    >
  >,
): Promise<"port-forward" | "refused"> {
  try {
    const forward = await deps.startPairedForward({
      hostId: host.hostId,
      generation,
      remoteHost: parsed.targetLoopbackHost,
      remotePort: parsed.port,
      preferredLocalPort: parsed.port,
      fallbackIpv6Loopback: parsed.allowIpv6Fallback,
    });
    const localUrl = rewriteLoopbackUrlForLocalPort(parsed, forward.localPort);
    await deps.openLocalUrl(localUrl, {
      shiftKey: request.shiftKey,
      modifierKey: request.modifierKey,
      source: request.source,
    });
    deps.notify.info(`Forwarding ${hostLabel}:${parsed.port} → localhost:${forward.localPort}`, {
      action: {
        label: "Stop",
        onClick: () => {
          void deps.stopPairedForward(forward.forwardId).catch(() => undefined);
        },
      },
    });
    return "port-forward";
  } catch (cause) {
    const code = readErrorCode(cause);
    if (code === "UNSUPPORTED_CAPABILITY" || code === "PAIRED_HOST_CAPABILITY_UNAVAILABLE") {
      deps.notify.error(`${hostLabel} needs a newer Ferryx daemon to forward localhost ports.`);
    } else if (code === "FORWARD_LIMIT_REACHED") {
      deps.notify.error("Too many active port forwards. Stop one in Settings > Remote and try again.");
    } else {
      deps.notify.error(userFacingError(cause, { action: `forward port ${parsed.port} from ${hostLabel}` }));
    }
    return "refused";
  }
}

async function installEngineAndOpen(
  host: HostEndpoint,
  hostLabel: string,
  parsed: ParsedRemoteLoopback,
  deps: Required<
    Pick<
      RemoteLocalhostRouterDeps,
      | "getPairedHost"
      | "openOrReusePairedTab"
      | "installPairedEngine"
      | "getPairedEngineStatus"
      | "openRemoteBrowserTab"
      | "notify"
      | "pollIntervalMs"
      | "installTimeoutMs"
    >
  >,
): Promise<void> {
  const existingInstall = inFlightEngineInstalls.get(host.hostId);
  if (existingInstall) {
    deps.notify.info(`Background browser installation is already in progress on ${hostLabel}…`);
    return existingInstall;
  }

  const run = (async () => {
    deps.notify.info(`Installing background browser on ${hostLabel}…`);
    const latestHost = () => deps.getPairedHost(host.hostId) ?? host;
    try {
      const answer = await deps.installPairedEngine(latestHost());
      if (answer.installed) {
        const opened = await deps.openOrReusePairedTab(latestHost(), parsed.remoteUrl);
        deps.openRemoteBrowserTab(
          host.hostId,
          opened.browserId,
          browserTabLabel({ ...opened, url: opened.url ?? parsed.remoteUrl }),
        );
        return;
      }
    } catch (cause) {
      const code = readErrorCode(cause);
      if (code !== "BROWSER_ENGINE_INSTALL_BUSY") {
        deps.notify.error(userFacingError(cause, { action: `install the background browser on ${hostLabel}` }));
        return;
      }
    }

    const deadline = Date.now() + deps.installTimeoutMs;
    while (Date.now() < deadline) {
      await new Promise<void>((resolve) => setTimeout(resolve, deps.pollIntervalMs));
      const current = deps.getPairedHost(host.hostId);
      if (!current || current.authStatus !== "paired" || current.grantScope !== "machine") {
        deps.notify.error(`${hostLabel} is no longer paired.`);
        return;
      }
      try {
        const status = await deps.getPairedEngineStatus(current);
        if (status.ready) {
          const opened = await deps.openOrReusePairedTab(latestHost(), parsed.remoteUrl);
          deps.openRemoteBrowserTab(
            host.hostId,
            opened.browserId,
            browserTabLabel({ ...opened, url: opened.url ?? parsed.remoteUrl }),
          );
          return;
        }
        if (!status.installing && status.lastInstall && !status.lastInstall.ok) {
          deps.notify.error(
            status.lastInstall.message || `Background browser install failed on ${hostLabel}.`,
          );
          return;
        }
      } catch (cause) {
        const code = readErrorCode(cause);
        if (code && TERMINAL_ENGINE_POLL_CODES.has(code)) {
          deps.notify.error(userFacingError(cause, { action: `check background browser install on ${hostLabel}` }));
          return;
        }
      }
    }
    deps.notify.error(`Installing background browser on ${hostLabel} timed out.`);
  })();

  inFlightEngineInstalls.set(host.hostId, run);
  try {
    await run;
  } finally {
    if (inFlightEngineInstalls.get(host.hostId) === run) {
      inFlightEngineInstalls.delete(host.hostId);
    }
  }
}

async function openSshPortForward(
  origin: Extract<LinkOriginContext, { kind: "ssh" }>,
  parsed: ParsedRemoteLoopback,
  request: RemoteLocalhostOpenRequest,
  deps: Required<
    Pick<
      RemoteLocalhostRouterDeps,
      "listSshTunnels" | "startSshTunnel" | "stopSshTunnel" | "openLocalUrl" | "notify"
    >
  >,
): Promise<"port-forward" | "refused"> {
  let list: TunnelListResponse;
  try {
    list = await deps.listSshTunnels();
  } catch (cause) {
    const code = readErrorCode(cause);
    if (cause instanceof SshTunnelBridgeError && cause.failureCode) {
      deps.notify.error(describeTunnelFailure(cause.failureCode, null));
    } else if (code === "UNSUPPORTED_CAPABILITY" || code === "DAEMON_UPDATE_REQUIRED") {
      deps.notify.error("Ferryx's background service needs an update to forward SSH localhost ports.");
    } else {
      deps.notify.error(userFacingError(cause, { action: `forward port ${parsed.port} over SSH` }));
    }
    return "refused";
  }

  const reused = findReusableSshTunnel(list.views, origin.hostId, parsed);
  if (reused) {
    const localUrl = rewriteLoopbackUrlForLocalPort(parsed, reused.localPort);
    await deps.openLocalUrl(localUrl, {
      shiftKey: request.shiftKey,
      modifierKey: request.modifierKey,
      source: request.source,
    });
    const isSavedTunnel = list.definitions.some(
      (group) => group.hostId === origin.hostId && group.specs.some((spec) => spec.id === reused.specId),
    );
    deps.notify.info(`Using SSH forward ${origin.hostLabel}:${parsed.port} → localhost:${reused.localPort}`, {
      action: reused.runtimeId && !isSavedTunnel
        ? {
            label: "Stop",
            onClick: () => {
              if (reused.runtimeId) {
                void deps.stopSshTunnel(reused.runtimeId).catch(() => undefined);
              }
            },
          }
        : undefined,
    });
    return "port-forward";
  }

  const startOnce = async (
    hostRevision: number,
    localPort: number | null,
  ): Promise<{ ok: true; view: TunnelView } | { ok: false; error: unknown }> => {
    try {
      const response = await deps.startSshTunnel({
        hostId: origin.hostId,
        hostRevision,
        spec: {
          label: `${origin.hostLabel}:${parsed.port}`,
          localPort,
          remoteHost: parsed.sshRemoteHost,
          remotePort: parsed.port,
          enabled: true,
        },
      });
      return { ok: true, view: response.view };
    } catch (error) {
      return { ok: false, error };
    }
  };

  let revision = hostRevisionFromList(list, origin.hostId);
  let attempt = await startOnce(revision, parsed.port);

  // If the host config revision moved since `listTunnels`, refresh once and retry.
  if (
    !attempt.ok
    && attempt.error instanceof SshTunnelBridgeError
    && attempt.error.reason === "host_revision_stale"
  ) {
    try {
      list = await deps.listSshTunnels();
      revision = hostRevisionFromList(list, origin.hostId);
      attempt = await startOnce(revision, parsed.port);
    } catch (refreshError) {
      attempt = { ok: false, error: refreshError };
    }
  }

  // Handle BOTH resolved `state: "failed", failure: "port_in_use"` AND rejected `port_in_use`.
  if (attempt.ok && attempt.view.state === "failed" && attempt.view.failure === "port_in_use") {
    // Stop the failed runtime first so no ghost `Failed` row remains in Settings > Remote.
    if (attempt.view.runtimeId) {
      await deps.stopSshTunnel(attempt.view.runtimeId).catch(() => undefined);
    }
    attempt = await startOnce(revision, null);
  } else if (
    !attempt.ok
    && attempt.error instanceof SshTunnelBridgeError
    && attempt.error.failureCode === "port_in_use"
  ) {
    attempt = await startOnce(revision, null);
  }

  if (!attempt.ok) {
    if (attempt.error instanceof SshTunnelBridgeError && attempt.error.failureCode) {
      deps.notify.error(describeTunnelFailure(attempt.error.failureCode, null));
    } else {
      deps.notify.error(
        userFacingError(attempt.error, { action: `forward port ${parsed.port} from ${origin.hostLabel}` }),
      );
    }
    return "refused";
  }

  const view = attempt.view;
  if (view.state !== "listening" || view.localPort <= 0) {
    const reason = view.failure
      ? describeTunnelFailure(view.failure, view.failurePiece)
      : `Could not open SSH forward to ${origin.hostLabel}:${parsed.port}.`;
    deps.notify.error(reason);
    return "refused";
  }

  const localUrl = rewriteLoopbackUrlForLocalPort(parsed, view.localPort);
  await deps.openLocalUrl(localUrl, {
    shiftKey: request.shiftKey,
    modifierKey: request.modifierKey,
    source: request.source,
  });
  deps.notify.info(`Forwarding ${origin.hostLabel}:${parsed.port} → localhost:${view.localPort}`, {
    action: view.runtimeId
      ? {
          label: "Stop",
          onClick: () => {
            if (view.runtimeId) {
              void deps.stopSshTunnel(view.runtimeId).catch(() => undefined);
            }
          },
        }
      : undefined,
  });
  return "port-forward";
}

/**
 * Handles a loopback URL (`localhost`, `*.localhost`, `127.0.0.1`, `[::1]`, `0.0.0.0`, `[::]`)
 * clicked inside a paired (`daemon:`) or SSH (`ssh:`) terminal or chat.
 */
export async function routeRemoteLocalhostLink(
  request: RemoteLocalhostOpenRequest,
  depsInput: RemoteLocalhostRouterDeps,
): Promise<"remote-browser" | "port-forward" | "refused"> {
  const deps = {
    getPairedHost: depsInput.getPairedHost ?? ((hostId: string) => remoteHostStore.getState().hosts[hostId]),
    openOrReusePairedTab: depsInput.openOrReusePairedTab ?? openOrReusePairedBrowserTab,
    installPairedEngine: depsInput.installPairedEngine ?? installPairedBrowserEngine,
    getPairedEngineStatus: depsInput.getPairedEngineStatus ?? getPairedBrowserEngineStatus,
    openRemoteBrowserTab: depsInput.openRemoteBrowserTab,
    startPairedForward: depsInput.startPairedForward ?? startPairedForward,
    stopPairedForward: depsInput.stopPairedForward ?? stopPairedForward,
    listSshTunnels: depsInput.listSshTunnels ?? listTunnels,
    startSshTunnel: depsInput.startSshTunnel ?? startTunnel,
    stopSshTunnel: depsInput.stopSshTunnel ?? stopTunnel,
    openLocalUrl: depsInput.openLocalUrl ?? ((url, opts) => routeHttpLink(url, opts)),
    notify: depsInput.notify ?? toast,
    pollIntervalMs: depsInput.pollIntervalMs ?? ENGINE_POLL_INTERVAL_MS,
    installTimeoutMs: depsInput.installTimeoutMs ?? ENGINE_INSTALL_TIMEOUT_MS,
  };

  if (request.origin.kind === "ssh") {
    return openSshPortForward(request.origin, request.parsed, request, deps);
  }

  const hostLabel = request.origin.hostLabel;
  const validated = getValidatedPairedHost(request.origin.hostId, hostLabel, deps.getPairedHost);
  if (!validated.ok) {
    deps.notify.error(validated.message);
    return "refused";
  }
  const { host, generation } = validated;

  if (request.mode === "port-forward") {
    return openPairedPortForward(host, generation, hostLabel, request.parsed, request, deps);
  }

  // Paired host default: open or reuse live headless tab on the remote machine.
  try {
    const opened = await deps.openOrReusePairedTab(host, request.parsed.remoteUrl);
    deps.openRemoteBrowserTab(
      host.hostId,
      opened.browserId,
      browserTabLabel({ ...opened, url: opened.url ?? request.parsed.remoteUrl }),
    );
    return "remote-browser";
  } catch (cause) {
    const code = readErrorCode(cause);
    if (code === "UNSUPPORTED_CAPABILITY") {
      // Older host lacks headless browser — fall back cleanly to paired TCP port forwarding.
      return openPairedPortForward(host, generation, hostLabel, request.parsed, request, deps);
    }
    if (code === "BROWSER_ENGINE_NOT_INSTALLED") {
      const installable = isPairedEngineInstallable(cause);
      if (installable) {
        deps.notify.info(`${hostLabel} has no background browser installed.`, {
          action: {
            label: `Install on ${hostLabel}`,
            onClick: () => {
              void installEngineAndOpen(host, hostLabel, request.parsed, deps);
            },
          },
          cancel: {
            label: "Forward port instead",
            onClick: () => {
              void openPairedPortForward(host, generation, hostLabel, request.parsed, request, deps);
            },
          },
        });
      } else {
        deps.notify.info(`No background browser is published for ${hostLabel}'s platform.`, {
          action: {
            label: "Forward port instead",
            onClick: () => {
              void openPairedPortForward(host, generation, hostLabel, request.parsed, request, deps);
            },
          },
        });
      }
      return "refused";
    }
    deps.notify.error(userFacingError(cause, { action: `open ${request.parsed.remoteUrl} on ${hostLabel}` }));
    return "refused";
  }
}
