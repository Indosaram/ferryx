// Opens a computer that was paired without the account: the fastest address that proves the
// pinned key, then its relay.
import { createEndpointRefreshController, fetchCapabilitiesPublishedOrigins, type PublishedOriginRecord } from "../../../../packages/remote-core/src/directPathUpgrade";
import type { CandidateEndpoint, DirectRouteDecision } from "../../../../packages/remote-core/src/directRoute";
import { type HomeRelay, type HomeRelayRoute, homeRelayOf, nextHomeRelay, normalizeAccountOrigin } from "../../../../packages/remote-core/src/homeRelay";
import { raceNativeDirectRoute } from "../../../../packages/remote-core/src/nativeDirectRoute";
import { directCandidateKeepsTrafficPrivate } from "../../../../packages/remote-core/src/relayE2E";

import { nativeDirectProbe } from "../../../modules/ferryx-core/src/remoteCore";
import { ConnectionError } from "../faults";
import type { LiveConnection, PairedComputer, RouteHint } from "../types";
import { refusal } from "./accountApi";
import { admits } from "./admission";
import { openRelay, type RelayPath, type WirePorts } from "./ports";
import { createRoutedConnection, PROBE_PATH, PROBE_TIMEOUT_MS, type DirectRoute } from "./routed";
import { directRouteOver } from "./streams";
import { HANDSHAKE_TIMEOUT_MS, transportOf } from "./tunnels";

const PRIORITY = { lan: 30, tailscale: 20 } as const;

function hintsOf(origins: readonly PublishedOriginRecord[]): RouteHint[] {
  return origins.map(({ kind, origin }) => {
    const type = kind === "tailscale" || kind === "tailnet" ? "tailscale" : "lan";
    return { type, url: origin, priority: PRIORITY[type] };
  });
}

/** `storeFailed`: the package has no code for a phone that could not read its own key or pins. */
type Raced = DirectRouteDecision & { storeFailed: boolean };
type Direct = Extract<DirectRouteDecision, { transport: "direct" }>;

/** Why no address may be used. A refusal comes from the computer itself, as only it has the pinned key. */
function noRoute({ rejected, storeFailed }: Raced, otherwise: string): ConnectionError {
  if (storeFailed) return new ConnectionError("ATTACH_STORE_FAILED", "the phone could not read its key or its pins");
  const code = ["MACHINE_KEY_CHANGED", "UNAUTHENTICATED"].find((known) => rejected.some((route) => route.code === known));
  const noneUnderstood = rejected.length > 0 && rejected.every((route) => route.code === "HANDSHAKE_FAILED");
  return new ConnectionError(code ?? (noneUnderstood ? "HANDSHAKE_FAILED" : otherwise), "no direct address proved the pinned key");
}

export function createPairedOpener(computer: PairedComputer, ports: WirePorts) {
  const { machineId, hostId } = computer;
  let { deviceToken } = computer;
  /** The record is a copy, so what was learned since is kept here. */
  let hints: readonly RouteHint[] = computer.hints;
  const relayOrigin = computer.relayOrigin ? normalizeAccountOrigin(computer.relayOrigin) : null;
  let home: HomeRelay | null = relayOrigin ? homeRelayOf(computer, relayOrigin) : null;
  const route: HomeRelayRoute = {
    current: () => home,
    answered(answer) {
      const next = nextHomeRelay(home, answer);
      if (next?.homeOrigin !== home?.homeOrigin || next?.routeEpoch !== home?.routeEpoch) ports.hosts.rememberHome(hostId, next);
      home = next;
    },
  };

  return async function open(signal: AbortSignal): Promise<LiveConnection> {
    const { attachPublicKey, enrollmentEpoch } = computer;
    if (!attachPublicKey || enrollmentEpoch === undefined) {
      throw new ConnectionError("REPAIR_REQUIRED", "the stored pairing has no key for this computer");
    }
    const { transport } = ports.preferences(hostId);
    const openRelayPath = (): RelayPath =>
      openRelay(ports, {
        relayOrigin: relayOrigin as string,
        route,
        machineId,
        enrollmentEpoch,
        machineAttachPublicKey: attachPublicKey,
        bearer: deviceToken,
        deps: {
          async fetch(url, init) {
            // The token may have been replaced since this path was made.
            const headers = { ...(init?.headers as Record<string, string>), Authorization: `Bearer ${deviceToken}` };
            const response = await ports.fetch(url, { ...init, headers });
            // The package keeps no Retry-After, and the relay means it.
            if (response.status === 429 || response.status === 503) throw await refusal(response, "ALLOCATE_SESSION_FAILED");
            return response;
          },
        },
      });

    const race = async (preference: "auto" | "direct"): Promise<Raced> => {
      const probe = nativeDirectProbe(ports.core);
      let storeFailed = false;
      const decision = await raceNativeDirectRoute({
        candidates: candidates(relayOrigin !== null),
        machineId,
        enrollmentEpoch,
        machineAttachPublicKey: attachPublicKey,
        async nativeDirectProbe(request, until) {
          const answer = await probe(request, until);
          storeFailed ||= !answer.ok && answer.code === "ATTACH_STORE_FAILED";
          return answer;
        },
        runtime: "native-mobile",
        transportPreference: preference,
        clock: ports.clock,
      });
      return { ...decision, storeFailed };
    };

    const openDirect = async ({ candidate, route: proven }: Direct, until?: AbortSignal): Promise<DirectRoute> => {
      const openStream = async () =>
        transportOf(
          await ports.core.openTunnel(
            {
              machineId,
              sessionId: "direct",
              enrollmentEpoch,
              pinnedMachineAttachPublicKey: attachPublicKey,
              directWsUrl: candidate.url.replace(/^http/, "ws"),
            },
            { timeoutMs: HANDSHAKE_TIMEOUT_MS, signal: until },
          ),
          ports,
        );
      const kind = candidate.type === "tailscale" ? "tailscale" : "lan";
      const opened = directRouteOver(kind, await openStream(), openStream);
      ports.hosts.rememberRoute(hostId, { kind, url: candidate.url, rttMs: proven.rttMs, at: proven.observedAtMs });
      return opened;
    };

    let direct: DirectRoute | undefined;
    if (transport !== "relay") {
      const decision = await race(transport);
      signal.throwIfAborted();
      if (decision.transport === "direct") {
        direct = await openDirect(decision, signal).catch((error: unknown) => {
          signal.throwIfAborted();
          if (transport === "direct" || !relayOrigin) throw error;
          ports.warn("the direct address answered the probe and then not");
          return undefined;
        });
      } else if (decision.transport === "none") {
        throw noRoute(decision, decision.code);
      } else if (!relayOrigin) {
        throw noRoute(decision, "MACHINE_OFFLINE");
      }
    } else if (!relayOrigin) {
      throw new ConnectionError("MACHINE_OFFLINE", "this computer was paired without a relay");
    }

    const connection = createRoutedConnection({
      machineId,
      deviceToken,
      clock: ports.clock,
      warn: ports.warn,
      initial: direct,
      openRelay: relayOrigin && transport !== "direct" ? openRelayPath : null,
      visible: () => ports.app.visible(),
      async replaceToken(previous, fresh) {
        await ports.hosts.replaceToken(hostId, previous, fresh);
        deviceToken = fresh;
      },
      // Back to a direct address when one answers again, for example at home.
      direct: {
        enabled: () => transport === "auto" && ports.preferences(hostId).transport !== "relay" && candidates(relayOrigin !== null).length > 0,
        readCapabilities: async () => ({ webRtc: true, stunServers: [] }),
        async open() {
          const decision = await race("direct");
          if (decision.transport !== "direct") throw new ConnectionError("DIRECT_ROUTE_UNAVAILABLE", "no direct address answered");
          return openDirect(decision);
        },
      },
    });
    const stop = () => connection.close();
    signal.addEventListener("abort", stop, { once: true });
    try {
      await admit(connection, signal);
    } catch (error) {
      connection.close();
      throw error;
    } finally {
      signal.removeEventListener("abort", stop);
    }
    keepHintsFresh(connection);
    return connection;
  };

  /**
   * The same rule as the current app: a computer paired through a relay leaves it only for an
   * address that is encrypted by itself.
   */
  function candidates(relayPaired: boolean): CandidateEndpoint[] {
    const known: RouteHint[] = [...hints];
    const { lastRoute } = computer;
    if (hints === computer.hints && lastRoute && !known.some((hint) => hint.url === lastRoute.url)) {
      known.unshift({ type: lastRoute.kind, url: lastRoute.url, priority: PRIORITY[lastRoute.kind] });
    }
    return known.filter((hint) => hint.type !== "relay" && directCandidateKeepsTrafficPrivate(relayPaired, hint));
  }

  /** Dials, and makes sure that the computer still takes this phone's token. */
  async function admit(connection: LiveConnection, signal: AbortSignal): Promise<void> {
    let answer: { status: number; body: Uint8Array };
    try {
      answer = await connection.fetch(PROBE_PATH, { timeoutMs: PROBE_TIMEOUT_MS + HANDSHAKE_TIMEOUT_MS, signal });
    } catch (error) {
      // The relay refused the token of a pairing, which says nothing about an account session.
      if ((error as { code?: unknown }).code === "UNAUTHORIZED") throw new ConnectionError("DEVICE_REVOKED", "the relay no longer accepts this pairing");
      throw error;
    }
    if (!admits(answer)) throw new ConnectionError("DEVICE_REVOKED", "the computer no longer accepts this phone");
  }

  function keepHintsFresh(connection: LiveConnection): void {
    const refresh = createEndpointRefreshController({
      fetchPublishedOrigins: (signal) => fetchCapabilitiesPublishedOrigins((path, init) => connection.fetch(path, init), signal),
      replaceHints(origins) {
        hints = hintsOf(origins);
        ports.hosts.replaceHints(hostId, [...hints]);
      },
      timers: {
        setInterval: (callback, ms) => ports.clock.every(ms, callback),
        clearInterval: (stop) => (stop as () => void)(),
      },
      visibility: {
        state: () => (ports.app.visible() ? "visible" : "hidden"),
        subscribe: (listener) => ports.app.subscribe(listener),
      },
      onError: () => ports.warn("the published addresses could not be read; the known ones stay"),
    });
    refresh.setConnected(true);
    void connection.closed.then(() => refresh.dispose());
  }
}
