// The registration of this phone for the alerts of each computer. An alert is sealed with a key that
// only the phone and that computer hold; Apple, Google and the relay see none of its words.
import type { AlertChoices, PhoneData } from "../../../modules/ferryx-migration";
import type { Push } from "../../../modules/ferryx-push";
import type { Engine } from "../../connection/engine";
import { faultOf } from "../../connection/faults";
import type { Link } from "../../connection/link";
import type { Clock, LiveConnection, Target } from "../../connection/types";
import { jsonOf } from "../machines/agents";

export type AlertProblem =
  /** This build has no way to receive alerts. */
  | "build"
  /** The person said no, and only the system's settings can change that. */
  | "denied"
  /** The computer is too old for this kind of phone. */
  | "unsupported"
  /** The computer has no registration of this phone. */
  | "unknownPhone"
  /** `detail` is what the computer, Apple or Google said. */
  | "refused"
  | "failed";

export class AlertError extends Error {
  constructor(readonly problem: AlertProblem, readonly detail?: string) {
    super(detail ?? problem);
  }
}

type Connection = Pick<LiveConnection, "fetch">;
type Ports = { push: Push; data: PhoneData; engine: Pick<Engine, "take" | "app" | "network">; clock: Clock };

const ANSWER_MS = 15_000;
/** The sign-out waits this long for computers to take the phone off their lists. */
const LEAVE_MS = 3_000;
/** A computer that is not there by then is tried when the app comes to the front again. */
const RENEW_MS = 60_000;
const REASON_LENGTH = 140;

/** Names a computer in the stored alert records, as the previous app does. */
export const alertHostOf = (target: Target): string => (target.kind === "account" ? target.machineId : target.computer.hostId);

async function post(connection: Connection, path: string, body?: unknown) {
  const response = await connection.fetch(`/api/v1/push/${path}`, {
    method: "POST",
    timeoutMs: ANSWER_MS,
    ...(body === undefined ? {} : { headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) }),
  });
  if (response.status >= 200 && response.status < 300) return jsonOf(response);
  if (response.status === 404 || response.status === 405) throw new AlertError(path === "test" ? "unknownPhone" : "unsupported");
  const answer = jsonOf(response);
  const said = typeof answer?.message === "string" ? answer.message : answer ? "" : new TextDecoder().decode(response.body).trim();
  throw new AlertError("refused", said.slice(0, REASON_LENGTH) || `HTTP ${response.status}`);
}

/** Mutes the alerts about one session, `<host>:<id of the session on it>`. It stays on the computer's list. */
export async function muteSession(connection: Connection, sessionRef: string, muted: boolean): Promise<void> {
  await post(connection, "session-mute", { sessionRef, muted });
}

/** A computer holds decisions back while a phone shows them, and words while the screen is recorded. */
export async function reportPresence(connection: Connection, presence: { visible: boolean; screenCaptured: boolean; privacySilence: boolean }): Promise<void> {
  await post(connection, "panel-presence", presence);
}

export type Alerts = ReturnType<typeof createAlerts>;

export function createAlerts({ push, data, engine, clock }: Ports) {
  const { provider } = push;
  let disposed = false;
  let renewing = false;
  /** Another token came while computers still got the last one. */
  let renewAgain = false;
  /** One change at a time for a computer, so that the last one wins on both sides. */
  const turns = new Map<string, Promise<unknown>>();
  let grants = grantsNow();

  function grantsNow(): Set<string> {
    return new Set(data.alertHosts().flatMap((hostId) => data.alerts(hostId).grant ?? []));
  }

  function inTurn<T>(hostId: string, work: () => Promise<T>): Promise<T> {
    const turn = (turns.get(hostId) ?? Promise.resolve()).catch(() => undefined).then(work);
    turns.set(hostId, turn);
    return turn;
  }

  async function register(hostId: string, connection: Connection): Promise<void> {
    if (!provider) throw new AlertError("build");
    const { token, sandbox } = await push.token().catch((error: Error) => {
      throw new AlertError("refused", error.message.slice(0, REASON_LENGTH));
    });
    const { grant: known } = data.alerts(hostId);
    const sealKeyB64 = known === null ? undefined : await push.ensureSealKey(known);
    const answer = await post(connection, provider, { token, sandbox, ...data.alertChoices(hostId), sealKeyB64 });
    const grant = typeof answer?.grant === "string" ? answer.grant.trim() || null : null;
    try {
      if (grant !== null && grant !== known) {
        const key = await push.ensureSealKey(grant);
        // First, or an alert sealed with the new key could come before the phone counts from 1 again.
        await push.resetLedger(grant);
        await post(connection, "seal-key", { sealKeyB64: key });
      }
      await data.setAlerts(hostId, { on: true, grant, token });
    } catch (error) {
      // Without its key, the phone could not read a single alert.
      await unsubscribe(connection).catch(() => undefined);
      throw error;
    }
  }

  const unsubscribe = (connection: Connection) => post(connection, `${provider}/unsubscribe`);

  /** Runs `work` with a connection of its own, unless none opens within `ms`. */
  async function reach(target: Target, ms: number, work: (connection: LiveConnection) => Promise<void>): Promise<void> {
    const hold = engine.take(target);
    const opening = opened(hold.link);
    let stop = () => {};
    try {
      const late = new Promise<never>((_, reject) => {
        stop = clock.after(ms, () => reject(new AlertError("failed", "the computer did not answer in time")));
      });
      await Promise.race([opening.connection.then(work), late]);
    } finally {
      stop();
      opening.cancel();
      hold.release();
    }
  }

  function targetOf(hostId: string): Target | null {
    const paired = data.hosts().find((host) => host.hostId === hostId);
    if (paired) return paired.computer && { kind: "paired", computer: paired.computer, name: paired.name };
    return data.session() && { kind: "account", machineId: hostId, name: hostId };
  }

  const stop = data.subscribe(() => {
    const now = grantsNow();
    // Signed out, forgotten, or named anew: what this computer still sends must stay unreadable.
    for (const grant of grants) {
      if (!now.has(grant)) push.forgetSealKey(grant).catch((error: Error) => console.warn("A seal key was not removed", error.message));
    }
    grants = now;
  });

  async function leave(hostIds: readonly string[]): Promise<void> {
    if (!engine.network.online()) return;
    await Promise.all(
      hostIds.map(async (hostId) => {
        const target = data.alerts(hostId).on ? targetOf(hostId) : null;
        if (!target) return;
        await reach(target, LEAVE_MS, async (connection) => void (await unsubscribe(connection))).catch((error: unknown) =>
          console.warn("A computer was not told to stop its alerts", faultOf(error).code),
        );
      }),
    );
  }

  return {
    provider,

    /** Asks for the permission if the system did not yet, then registers. */
    turnOn: (hostId: string, connection: Connection) =>
      inTurn(hostId, async () => {
        if (!provider) throw new AlertError("build");
        if ((await push.askPermission()) !== "granted") throw new AlertError("denied");
        await register(hostId, connection);
      }),

    /** The computer keeps the key, for when they are turned on again. */
    turnOff: (hostId: string, connection: Connection) =>
      inTurn(hostId, async () => {
        await unsubscribe(connection);
        await data.setAlerts(hostId, { ...data.alerts(hostId), on: false, token: null });
      }),

    /** While alerts are off, the phone keeps the choices for the next registration. */
    choose: (hostId: string, connection: Connection | null, choices: AlertChoices) =>
      inTurn(hostId, async () => {
        if (data.alerts(hostId).on) {
          if (!connection) throw new AlertError("failed");
          await post(connection, "preferences", choices);
        }
        await data.setAlertChoices(hostId, choices);
      }),

    /** How many devices the computer reached. */
    async test(connection: Connection): Promise<number> {
      const delivered = (await post(connection, "test"))?.delivered;
      return typeof delivered === "number" ? delivered : 0;
    },

    /** Takes this phone off the lists of computers that it is about to lose the access to. */
    leave,

    leaveAccount(): Promise<void> {
      const paired = new Set(data.hosts().map(({ hostId }) => hostId));
      return leave(data.alertHosts().filter((hostId) => !paired.has(hostId)));
    },

    /** Gives every computer with alerts on the token this phone has now. */
    async renew(): Promise<void> {
      const on = () => data.alertHosts().filter((hostId) => data.alerts(hostId).on);
      if (renewing) renewAgain = true;
      if (renewing || !provider || on().length === 0) return;
      renewing = true;
      try {
        if ((await push.permission()) !== "granted") return;
        const { token } = await push.token();
        const behind = on().filter((hostId) => data.alerts(hostId).token !== token);
        await Promise.all(
          behind.map(async (hostId) => {
            const target = targetOf(hostId);
            if (!target) return;
            await reach(target, RENEW_MS, (connection) =>
              // Turned off or removed since.
              inTurn(hostId, async () => (!disposed && data.alerts(hostId).on ? register(hostId, connection) : undefined)),
            ).catch((error: unknown) => console.warn("A computer did not get the new push token", error instanceof AlertError ? error.problem : faultOf(error).code));
          }),
        );
      } catch (error) {
        console.warn("The push token could not be read", (error as Error).message);
      } finally {
        renewing = false;
      }
      if (!renewAgain) return;
      renewAgain = false;
      if (!disposed) await this.renew();
    },

    dispose(): void {
      disposed = true;
      stop();
    },
  };
}

/** The connection of `link` once it has one. Cancelled, it never comes. */
function opened(link: Link): { connection: Promise<LiveConnection>; cancel: () => void } {
  let stop = () => {};
  const connection = new Promise<LiveConnection>((resolve, reject) => {
    const look = () => {
      const open = link.connection();
      const { phase } = link.state();
      if (!open && phase.name !== "stopped") return;
      stop();
      if (open) resolve(open);
      else if (phase.name === "stopped") reject(phase.fault);
    };
    stop = link.subscribe(look);
    look();
  });
  return { connection, cancel: () => stop() };
}
