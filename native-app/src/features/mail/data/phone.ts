// The mail of this phone: the engine in Rust, over its own encrypted store. Mail works here without a
// Ferryx account and without a computer.
import type { bindings } from "../../../../modules/ferryx-core/src";
import type { HandOffAction } from "../../../../modules/ferryx-mail-background";
import type { MailAlertsApi } from "../../../../../ui/src/mail/mailAlerts";
import type { AppStatePort } from "../../../connection/types";
import type { MailEvent } from "./events";
import { MailError, mailError } from "./errors";
import { type MailSource, type MailStatus, typedCalls } from "./source";

export type MailEngine = bindings.MailLike;
export type Inbound = bindings.InboundCompose;
export type SignInProvider = "gmail" | "outlook" | "outlook_graph";
export type DueNotice = { id: string; dueAt: Date; title: string; body: string };

/** What the engine and the phone need of each other. `native.ts` is the real one. */
export type PhoneMailNative = {
  launch(shell: bindings.MailShell): Promise<MailEngine>;
  /** What the engine refused, or null for any other error. */
  refusal(error: unknown): MailError | null;
  handOff: {
    of(action: HandOffAction): bindings.Handoff;
    run: bindings.MailShell["handOff"];
  };
  enablePush: bindings.MailShell["enablePush"];
  notice(notice: DueNotice): bindings.ScheduledNotice;
  /** Each call goes through the engine that `engine` gives it. */
  alerts(engine: <T>(work: (engine: MailEngine) => Promise<T>) => Promise<T>): MailAlertsApi;
  /** Links the app was opened with and those that arrive later. */
  links(listener: (link: string) => void): () => void;
};

export interface PhoneMail extends MailSource {
  readonly kind: "phone";
  /**
   * Opens the provider's page in the system browser and resolves when the account exists. With
   * `accountId` it repairs that account. Rejects with an OAUTH_* code.
   */
  signIn(provider: SignInProvider, accountId?: string): Promise<void>;
  /** Ends the sign-in that waits. False when none did. */
  cancelSignIn(): Promise<boolean>;
  /** A sign-in that ended after the system had closed the app. Each failure is told once. */
  onSignInFailure(listener: (code: string) => void): () => void;
  /** Deletes the store that cannot be read, with every account in it. Only after the person confirmed it. */
  reset(): Promise<void>;
  /** What was shared to Ferryx or asked for by a mailto: link, at most once. */
  takeInbound(): Promise<Inbound | null>;
  /** Something may wait for `takeInbound`. */
  onInbound(listener: () => void): () => void;
  /** False when the person does not allow notifications. */
  showDueNotices(notices: readonly DueNotice[]): Promise<boolean>;
  /** What the system says while mail waits to be sent and the app is closed. */
  setOutboxText(title: string, body: string): Promise<void>;
  /** How new mail is announced, which the server of Ferryx or a computer helps with. */
  readonly alerts: MailAlertsApi;
  dispose(): void;
}

const stripped = (path: string) => path.split(/[\\/]/).pop()?.replace(/^[0-9a-f]{64}_/, "") || "attachment";
/** The name of a downloaded attachment without the hash the engine keeps it under. */
export const attachmentName = (token: string, filename?: string): string => filename?.trim() || stripped(token);

export function createPhoneMail(native: PhoneMailNative, app: AppStatePort): PhoneMail {
  const listeners = new Set<(event: MailEvent) => void>();
  const inbound = new Set<() => void>();
  const failures = new Set<(code: string) => void>();
  /** Told to the next listener when nobody listened. */
  let untold: string | null = null;
  let subscription: bigint | null = null;
  let disposed = false;

  const emit = (event: MailEvent) => {
    if (!disposed) for (const listener of [...listeners]) listener(event);
  };
  const typed = (error: unknown) => native.refusal(error) ?? mailError(error);
  const warn = (what: string) => (error: unknown) => console.warn(`[mail] ${what}`, typed(error).code);

  // A launch that failed is tried again by the next call.
  let launched: Promise<MailEngine> | null = null;
  const launch = (): Promise<MailEngine> => {
    launched ??= native
      .launch({
        handOff: native.handOff.run,
        enablePush: native.enablePush,
        signInFinished() {
          emit({ kind: "accountsChanged", accountId: "" });
          takeFailure();
        },
      })
      .then(async (engine) => {
        const mine = await engine.subscribe({ onEvent: (json) => emit(JSON.parse(json) as MailEvent) });
        if (disposed) await engine.unsubscribe(mine);
        else subscription = mine;
        return engine;
      })
      .catch((error: unknown) => {
        launched = null;
        throw error;
      });
    return launched;
  };

  async function engine<T>(work: (engine: MailEngine) => Promise<T>): Promise<T> {
    try {
      return await work(await launch());
    } catch (error) {
      throw typed(error);
    }
  }

  function takeFailure() {
    engine((mail) => mail.takeSignInFailure()).then((code) => {
      if (!code) return;
      if (failures.size === 0) untold = code;
      for (const listener of [...failures]) listener(code);
    }, warn("the result of a sign-in could not be read"));
  }

  const tellInbound = () => {
    for (const listener of [...inbound]) listener();
  };
  const stopApp = app.subscribe((visible) => {
    engine((mail) => (visible ? mail.enteredForeground() : mail.enteredBackground())).catch(warn("the engine did not hear of the app's state"));
    // Android hands a share over through another activity, so coming back is the sign of it.
    if (visible) tellInbound();
  });
  const stopLinks = native.links((link) => {
    engine((mail) => mail.linksOpened([link])).then((mine) => {
      if (mine) tellInbound();
    }, warn("a link was not read"));
  });
  takeFailure();

  return {
    id: "phone",
    kind: "phone",
    ...typedCalls((method, args) => engine(async (mail) => JSON.parse(await mail.call(method, JSON.stringify(args))) as unknown)),
    alerts: native.alerts(engine),
    subscribe(listener) {
      listeners.add(listener);
      launch().catch(warn("mail does not report changes"));
      return () => listeners.delete(listener);
    },
    status: () => engine((mail): Promise<MailStatus> => mail.status()),
    handOff: (token, action) => engine((mail) => mail.handOffAttachment(token, native.handOff.of(action))),
    readAttachment: async (token) => new Uint8Array(await engine((mail) => mail.readAttachment(token))),
    async signIn(provider, accountId) {
      await engine((mail) => mail.signIn(provider, accountId));
      // The engine told of the account before it answered; who waited for the answer hears it again.
      emit({ kind: "accountsChanged", accountId: "" });
    },
    // The engine has one sign-in at a time and ends it whatever name it is given.
    cancelSignIn: () => engine(async (mail) => (await mail.cancelSignIn("")).accepted),
    onSignInFailure(listener) {
      failures.add(listener);
      if (untold) {
        const code = untold;
        untold = null;
        listener(code);
      }
      return () => failures.delete(listener);
    },
    async reset() {
      await engine((mail) => mail.reset(true));
      emit({ kind: "accountsChanged", accountId: "" });
    },
    takeInbound: () => engine(async (mail) => (await mail.takeInbound()) ?? null),
    onInbound(listener) {
      inbound.add(listener);
      return () => inbound.delete(listener);
    },
    showDueNotices: (notices) => engine(async (mail) => (await mail.syncNotices(notices.map(native.notice))).permission),
    setOutboxText: (title, body) => engine(async (mail) => mail.setOutboxText(title, body)),
    dispose() {
      disposed = true;
      stopApp();
      stopLinks();
      if (subscription !== null) void launched?.then((mail) => mail.unsubscribe(subscription!));
      listeners.clear();
      inbound.clear();
      failures.clear();
    },
  };
}
