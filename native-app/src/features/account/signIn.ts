// One sign-in with an emailed link: the phone asks for the link, the person confirms it in a browser
// on any device, and the phone finds that out by asking. It outlives the screens that show it, and
// the app: the system may end that while the person reads the mail.
import type { PendingSignIn } from "../../../modules/ferryx-migration";
import { type ConnectionError, faultOf } from "../../connection/faults";
import type { AppStatePort, Clock } from "../../connection/types";
import { strings } from "../../strings";
import type { AccountService } from "./service";

export const POLL_MS = 2_000;
export const LINK_LIFE_MS = 10 * 60_000;
/** How far the clock of the phone may be set back without ending a link. */
const CLOCK_SLACK_MS = 60_000;
export const RESEND_MS = 30_000;
/** Failed polls in a row before the person is told. */
export const TROUBLE_AFTER = 3;

export type SignInState = {
  step: "email" | "waiting";
  email: string;
  /** A link is being asked for. */
  sending: boolean;
  /** When the link that still counts was asked for. Null once it can no longer be used. */
  sentAt: number | null;
  /** The service does not answer; the phone keeps asking. */
  trouble: boolean;
  error: string | null;
};

export type SignIn = {
  state(): SignInState;
  subscribe(listener: () => void): () => void;
  /** Asks for a link, or for a new one. Resolves with whether one is on its way. */
  send(email: string): Promise<boolean>;
  /** Forgets the link: another address is to be used. */
  cancel(): void;
  /** Goes on asking about a link of the run before. */
  resume(): void;
  /** Stops asking; the link stays for the next start. */
  dispose(): void;
};

export type SignInPorts = {
  service: Pick<AccountService, "requestLogin" | "pollLogin">;
  clock: Clock;
  app: AppStatePort;
  origin(): string;
  /** Where the link outlives the app. A credential: nothing but the sealed store may hold it. */
  links: { read(): PendingSignIn | null; keep(link: PendingSignIn | null): void };
  /** Stores the session; the app goes on from there. */
  signedIn(session: { origin: string; token: string; accountId: string; email: string | null }): Promise<void>;
};

const START: SignInState = { step: "email", email: "", sending: false, sentAt: null, trouble: false, error: null };

const codeOf = (error: unknown) => (error as Partial<ConnectionError> | null)?.code;
const statusOf = (error: unknown) => (error as Partial<ConnectionError> | null)?.status;

/** Why no link could be sent, in one sentence. */
export function sendError(error: unknown): string {
  const say = strings.account.signIn.errors;
  if (codeOf(error) === "MAIL_FAILED") return say.mailFailed;
  if (faultOf(error).code === "RATE_LIMITED" || statusOf(error) === 429) return say.tooMany;
  if (statusOf(error) === 400) return say.badEmail;
  return statusOf(error) === undefined && codeOf(error) !== "INVALID_RESPONSE" ? say.unreachable : say.sendFailed;
}

/** Why asking about the link is over, or null while it may still work. */
export function pollEnd(error: unknown): string | null {
  const say = strings.account.signIn.errors;
  const code = codeOf(error);
  if (code === "LOGIN_CODE_EXPIRED") return say.expired;
  if (code === "LOGIN_CODE_USED") return say.used;
  if (code === "LOGIN_HANDLE_INVALID") return say.invalid;
  return [400, 401, 403, 404].includes(statusOf(error) ?? 0) ? say.usedOrExpired : null;
}

export function createSignIn({ service, clock, app, origin, links, signedIn }: SignInPorts): SignIn {
  const listeners = new Set<() => void>();
  const alive = ({ sentAt }: PendingSignIn) => {
    const age = clock.now() - sentAt;
    return age >= -CLOCK_SLACK_MS && age < LINK_LIFE_MS;
  };
  let link = links.read();
  let state: SignInState = link && alive(link) ? { ...START, step: "waiting", email: link.email, sentAt: link.sentAt } : START;
  /** The running request for a link, or the link that is waited for. A newer one makes it stale. */
  let run: { stop: () => void } | null = null;

  const set = (change: Partial<SignInState>) => {
    state = { ...state, ...change };
    for (const listener of [...listeners]) listener();
  };
  const stop = () => {
    run?.stop();
    run = null;
  };
  function forget(): void {
    link = null;
    links.keep(null);
  }

  function wait(waited: PendingSignIn): () => Promise<void> {
    const { origin: server, handle, sentAt } = waited;
    let asking = false;
    let failures = 0;
    const ask = async () => {
      if (asking || run !== mine) return;
      if (!alive(waited)) return end(strings.account.signIn.errors.expired);
      asking = true;
      try {
        const answer = await service.pollLogin(server, handle);
        if (run !== mine) return;
        failures = 0;
        if (state.trouble) set({ trouble: false });
        if (answer.status === "pending") return;
        // The service gave its one answer, so nothing more is asked whatever the storing says.
        stop();
        link = null;
        const { token, accountId, email } = answer;
        await signedIn({ origin: server, token, accountId, email: email ?? state.email }).then(
          () => {
            stop();
            set(START);
          },
          () => {
            // Another link was asked for meanwhile: that one counts.
            if (run) return;
            forget();
            set({ sentAt: null, error: strings.account.signIn.errors.notSaved });
          },
        );
      } catch (error) {
        if (run !== mine) return;
        const over = pollEnd(error);
        if (over) return end(over);
        failures += 1;
        if (failures === TROUBLE_AFTER) set({ trouble: true });
      } finally {
        asking = false;
      }
    };
    const stopAsking = clock.every(POLL_MS, () => void ask());
    // The person comes back from the browser: no timer ran meanwhile.
    const stopWatching = app.subscribe((visible) => visible && void ask());
    const mine = {
      stop: () => {
        stopAsking();
        stopWatching();
      },
    };
    run = mine;
    set({ step: "waiting", sending: false, sentAt, trouble: false, error: null });
    return ask;

    function end(error: string): void {
      stop();
      forget();
      set({ sentAt: null, trouble: false, error });
    }
  }

  return {
    state: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    async send(given) {
      const email = given.trim();
      if (!email || state.sending) return false;
      stop();
      forget();
      const mine = { stop: () => {} };
      run = mine;
      set({ email, sending: true, error: null, trouble: false });
      const server = origin();
      try {
        const handle = await service.requestLogin(server, email);
        if (run !== mine) return false;
        link = { origin: server, handle, email, sentAt: clock.now() };
        links.keep(link);
        wait(link);
        return true;
      } catch (error) {
        if (run === mine) {
          run = null;
          // An older link is not asked about any more, so it does not count down either.
          set({ sending: false, sentAt: null, error: sendError(error) });
        }
        return false;
      }
    },
    cancel() {
      stop();
      forget();
      set({ ...START, email: state.email });
    },
    resume() {
      if (!link || run) return;
      if (alive(link)) void wait(link)();
      else forget();
    },
    dispose: stop,
  };
}
