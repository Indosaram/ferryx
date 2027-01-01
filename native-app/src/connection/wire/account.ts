// Opens a computer of the account: over its relay, paired once per enrollment, then over WebRTC.
import { parseDirectWebRtcCapabilities } from "../../../../packages/remote-core/src/directPathUpgrade";
import { accountHomeRelayRoute } from "../../../../packages/remote-core/src/homeRelay";

import { ConnectionError, faultOf, isTransient } from "../faults";
import type { AccountSession, LiveConnection } from "../types";
import { admits, objectOf } from "./admission";
import { accountOrigin, refusal, requestGrant, type AccountComputer } from "./accountApi";
import { openRelay, type RelayPath, type WirePorts } from "./ports";
import { createRoutedConnection, PROBE_PATH, PROBE_TIMEOUT_MS } from "./routed";
import { openWebRtc } from "./webrtc";

interface Pairing {
  sessionToken: string;
  enrollmentEpoch: string;
  attachPublicKey: string;
  relayOrigin: string;
  deviceToken: string;
}

const MAX_REFUSALS = 3;
/** An answer that says no without a reason that stops the phone by itself, such as the plan. */
const isRefusal = (error: unknown): boolean => {
  const { code, status } = (error ?? {}) as { code?: unknown; status?: unknown };
  return typeof status === "number" && status >= 400 && status < 500 && ![401, 408, 425, 429].includes(status) && code !== "MACHINE_OFFLINE" && isTransient(faultOf(error));
};

/** Opens connections to one computer. What it learned by pairing is kept in memory only. */
export function createAccountOpener(machineId: string, ports: WirePorts) {
  let pairing: Pairing | null = null;
  let computer: AccountComputer | null = null;
  /** Pairings refused in a row. */
  let refusals = 0;

  return async function open(signal: AbortSignal): Promise<LiveConnection> {
    const session = ports.access.session();
    if (!session) throw new ConnectionError("UNAUTHORIZED", "no account session", 401);
    /** An answer for one account must never serve another one. */
    const stillOurs = () => {
      signal.throwIfAborted();
      const now = ports.access.session();
      if (now?.token !== session.token || now.origin !== session.origin) {
        throw new ConnectionError("SESSION_CHANGED", "the account changed while the computer was being opened");
      }
    };
    try {
      if (!computer || pairing?.sessionToken !== session.token) {
        const computers = await ports.computers(session, signal);
        stillOurs();
        computer = computers.find((row) => row.machineId === machineId) ?? null;
        if (!computer) throw new ConnectionError("MACHINE_NOT_FOUND", "the computer is not linked to this account");
        if (!computer.online) throw new ConnectionError("MACHINE_OFFLINE", "the relay does not see the computer");
      }
      const target = computer;
      if (pairing && pairing.sessionToken === session.token && pairing.enrollmentEpoch === target.enrollmentEpoch) {
        const known = pairing;
        const relay = relayOf(session, known);
        try {
          if (await accepted(relay, known, signal)) return connect(known, relay, stillOurs);
        } catch (error) {
          relay.close();
          if ((error as { code?: unknown }).code !== "UNAUTHENTICATED") throw error;
        }
        // The computer forgot this phone: pair once more, on a tunnel of its own.
        relay.close();
        pairing = null;
      }
      const connection = await pair(session, target, signal, stillOurs).catch((error: unknown) => {
        // A grant that is refused again and again is not asked for for ever.
        if (!isRefusal(error)) throw error;
        refusals += 1;
        throw refusals < MAX_REFUSALS ? error : new ConnectionError("PAIRING_REFUSED", "the account service or the computer refuses to pair this phone");
      });
      refusals = 0;
      return connection;
    } catch (error) {
      // The next attempt reads the list again: the computer may have been enrolled anew.
      const listed = computer !== null;
      computer = null;
      const { code, status } = (error ?? {}) as { code?: unknown; status?: unknown };
      if (listed && code === "UNAUTHORIZED" && status === 401) {
        // As in the current app only the list decides whether the session is over: one computer
        // that refuses it must not sign the phone out of all the others.
        await ports.computers(session, signal, true);
        throw new ConnectionError("UNAUTHENTICATED", "the account session is valid, but not for this computer");
      }
      throw error;
    }
  };

  function relayOf(session: AccountSession, { attachPublicKey, enrollmentEpoch, relayOrigin }: Omit<Pairing, "deviceToken" | "sessionToken">): RelayPath {
    const route = accountHomeRelayRoute(accountOrigin(session), machineId);
    return openRelay(ports, {
      relayOrigin,
      route,
      machineId,
      enrollmentEpoch,
      machineAttachPublicKey: attachPublicKey,
      bearer: session.token,
      deps: {
        // The account's own allocation takes no query, and its refusals carry what the person
        // must know: the plan, and when to ask again.
        fetch: async (url, init) => {
          // The session token opens the whole account, so it goes to the relay that issued it and
          // to the home that this relay named, and nowhere an answer about one computer points.
          const { origin } = new URL(url);
          if (origin !== accountOrigin(session) && origin !== route.current()?.homeOrigin) {
            throw new ConnectionError("INVALID_RELAY_ORIGIN", "the relay of the computer is not one of this account");
          }
          const response = await ports.fetch(url.replace(/\?e2e=1$/, ""), { ...init, redirect: "error" });
          if (!response.ok) throw await refusal(response, "ALLOCATE_SESSION_FAILED");
          return response;
        },
      },
    });
  }

  async function accepted(relay: RelayPath, { deviceToken }: Pairing, signal: AbortSignal): Promise<boolean> {
    const answer = await relay.fetchLike(PROBE_PATH, {
      headers: { Authorization: `Bearer ${deviceToken}` },
      timeoutMs: PROBE_TIMEOUT_MS,
      signal,
    });
    return admits(answer);
  }

  async function pair(session: AccountSession, target: AccountComputer, signal: AbortSignal, stillOurs: () => void): Promise<LiveConnection> {
    const attachKey = await ports.core.attachPublicKey();
    stillOurs();
    const grant = await requestGrant(ports, session, target, attachKey, signal);
    stillOurs();
    const proven = {
      enrollmentEpoch: target.enrollmentEpoch,
      attachPublicKey: grant.machineAttachPublicKey,
      relayOrigin: grant.relayOrigin ?? target.relayOrigin ?? accountOrigin(session),
    };
    const relay = relayOf(session, proven);
    const stop = () => relay.close();
    signal.addEventListener("abort", stop, { once: true });
    try {
      const answer = await relay.fetchLike("/api/v1/pair/exchange", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ code: grant.pairingToken, deviceName: session.deviceName, installationId: session.installationId }),
        signal,
      });
      const { token, code } = objectOf(answer.body);
      if (answer.status < 200 || answer.status >= 300) {
        // A 401 here refuses the grant, not the account session.
        throw new ConnectionError(typeof code === "string" && code !== "UNAUTHORIZED" ? code : "PAIR_EXCHANGE_FAILED", `pairing was refused (${answer.status})`, answer.status === 401 ? 400 : answer.status);
      }
      if (typeof token !== "string" || !token) throw new ConnectionError("INVALID_RESPONSE", "the pairing answer has no token");
      stillOurs();
      const made: Pairing = { ...proven, sessionToken: session.token, deviceToken: token };
      pairing = made;
      if (!(await accepted(relay, made, signal))) throw new ConnectionError("UNAUTHENTICATED", "the computer refuses the token it just gave");
      return connect(made, relay, stillOurs);
    } catch (error) {
      relay.close();
      throw error;
    } finally {
      signal.removeEventListener("abort", stop);
    }
  }

  function connect(known: Pairing, relay: RelayPath, stillOurs: () => void): LiveConnection {
    stillOurs();
    const session = ports.access.session() as AccountSession;
    return createRoutedConnection({
      machineId,
      deviceToken: known.deviceToken,
      clock: ports.clock,
      warn: ports.warn,
      visible: () => ports.app.visible(),
      async replaceToken(_previous, fresh) {
        known.deviceToken = fresh;
      },
      relay,
      openRelay: () => relayOf(session, known),
      direct: ports.createPeerConnection && {
        enabled: () => ports.preferences(machineId).directPath && ports.preferences(machineId).transport !== "relay",
        async readCapabilities(through) {
          const answer = await through.fetchLike("/api/v1/capabilities", { headers: { Authorization: `Bearer ${known.deviceToken}` } });
          if (answer.status !== 200) throw new ConnectionError("CAPABILITIES_UNAVAILABLE", "capabilities were refused", answer.status);
          return parseDirectWebRtcCapabilities(objectOf(answer.body));
        },
        open: (stunServers, through) => openWebRtc(ports, { machineId, ...known, stunServers, relay: through }),
      },
    });
  }
}
