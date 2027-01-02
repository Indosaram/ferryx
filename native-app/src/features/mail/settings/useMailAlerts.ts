import { randomUUID } from "expo-crypto";
import { useCallback, useEffect, useRef, useState } from "react";
import { AppState } from "react-native";

import type { AccountAlert, AlertDelivery, AlertMode, AlertOverview, AlertPreview } from "../../../../../ui/src/mail/mailAlerts";
import { type ComputerMail, mailError, type MailPlace, usePhoneMail } from "../data";
import { alertWords } from "./words/alerts";

/** The server or Google still needs the phone to prove the Gmail address. */
const NEEDS_GOOGLE = new Set(["MAIL_WATCH_GOOGLE_SIGN_IN", "MISSING_GOOGLE_TOKEN"]);
/** New-mail alerts of Outlook need a consent of their own. */
const NEEDS_GRAPH = "MAIL_ALERTS_REAUTH_REQUIRED";

/** `accountId` is empty for what concerns the whole phone. */
export type AlertProblem = { accountId: string; code: string; computer: string };
type Status = { overview: AlertOverview; delivery: AlertDelivery | null; attention: readonly string[] };

/** How new mail of this phone's accounts is announced, and everything that changes it. */
export function useMailAlerts() {
  const { phone, places, reach } = usePhoneMail();
  const api = phone.alerts;
  const [status, setStatus] = useState<Status | null>(null);
  const [failed, setFailed] = useState(false);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<AlertProblem | null>(null);
  const newest = useRef(0);
  /** One automatic restore per account and computer while the screen is open. */
  const restored = useRef(new Set<string>());
  const computers = places.filter(({ machine }) => machine !== null);

  const load = useCallback(async () => {
    const mine = ++newest.current;
    try {
      const overview = await api.overview();
      if (mine !== newest.current) return;
      setFailed(false);
      setStatus((now) => ({ delivery: null, attention: [], ...now, overview }));
      // Each of these failing only leaves its own note out.
      const unknown = (error: unknown) => void console.warn("[mail] the delivery of alerts is unknown", mailError(error).code);
      const [delivery, attention] = await Promise.all([api.delivery().catch(unknown), api.attention().catch(unknown)]);
      if (mine === newest.current) setStatus({ overview, delivery: delivery ?? null, attention: attention ?? [] });
    } catch (error) {
      console.warn("[mail] the alerts were not read", mailError(error).code);
      if (mine === newest.current) setFailed(true);
    }
  }, [api]);
  useEffect(() => {
    void load();
    // The system settings or a sign-in page may have changed what is true.
    const app = AppState.addEventListener("change", (state) => state === "active" && void load());
    return () => {
      newest.current = Infinity;
      app.remove();
    };
  }, [load]);

  async function run(accountId: string, work: () => Promise<string | null>, computer = "") {
    setBusy(true);
    setProblem(null);
    try {
      const code = await work();
      if (code) setProblem({ accountId, code, computer });
    } catch (error) {
      setProblem({ accountId, code: mailError(error).code, computer });
    }
    await load();
    setBusy(false);
  }

  const googleToken = () => api.googleIdToken(randomUUID().replaceAll("-", ""));

  async function withComputer<T>(key: string, work: (mail: ComputerMail) => Promise<T>): Promise<T | null> {
    const held = reach(key);
    if (!held) return null;
    try {
      return await work(held.mail);
    } finally {
      held.release();
    }
  }

  /** Answers with the code of a refusal. Without `asked` no sign-in page opens, and a computer that is away is left alone. */
  async function watchFrom(accountId: string, { id: key, label }: MailPlace, asked: boolean): Promise<string | null> {
    return withComputer(key, async (mail) => {
      if (!asked && !(await mail.capabilities().catch(() => null))) return null;
      let request;
      try {
        request = await api.hostSelect(accountId);
      } catch (error) {
        if (!NEEDS_GOOGLE.has(mailError(error).code)) throw error;
        if (!asked) return null;
        request = await api.hostSelect(accountId, await googleToken());
      }
      const refused = await mail.watch(request).catch(async (error: unknown) => {
        await api.hostRemove(accountId);
        throw error;
      });
      if (refused) await api.hostRemove(accountId);
      else await api.setComputer(accountId, { key, label });
      return refused;
    });
  }

  /** The server forgets the computer either way, so one that is away only logs. */
  const tellToStop = (key: string, handle: string) =>
    withComputer(key, (mail) => mail.unwatch(handle)).catch((error: unknown) => console.warn("[mail] the computer was not told to stop", mailError(error).code));

  const watch = (account: AccountAlert, computer: MailPlace, asked = true) => {
    restored.current.add(`${account.accountId} ${computer.id}`);
    return run(account.accountId, () => watchFrom(account.accountId, computer, asked), computer.label);
  };
  const chosenOf = ({ computer }: AccountAlert) => computers.find(({ id }) => id === computer?.key);

  // The computer that an account chose can be reached again and does not watch it yet.
  useEffect(() => {
    if (busy) return;
    for (const account of status?.overview.accounts ?? []) {
      const computer = chosenOf(account);
      if (!computer || account.mode === "off" || account.computer?.handle || restored.current.has(`${account.accountId} ${computer.id}`)) continue;
      return void watch(account, computer, false);
    }
  });

  return {
    status,
    failed,
    busy,
    problem,
    computers,
    load,
    watch,
    stopWatching: ({ accountId, computer }: AccountAlert) =>
      run(accountId, async () => {
        if (computer?.handle) await tellToStop(computer.key, computer.handle);
        await api.hostRemove(accountId);
        await api.setComputer(accountId, null);
        return null;
      }),
    save: (account: AccountAlert, mode: AlertMode, preview: AlertPreview) =>
      run(
        account.accountId,
        async () => {
          const set = (token?: string) => api.set(account.accountId, mode, preview, alertWords.newMail, token);
          let change = await set();
          if (change.problem === NEEDS_GRAPH) {
            await api.graphConsent(account.accountId);
            change = await set();
          } else if (change.problem && NEEDS_GOOGLE.has(change.problem)) {
            change = await set(await googleToken());
          }
          const computer = chosenOf(account);
          if (mode === "off") {
            if (change.revokedHandle && computer) await tellToStop(computer.id, change.revokedHandle);
          } else if (account.mode === "off" && computer) {
            return watchFrom(account.accountId, computer, true);
          }
          return change.problem;
        },
        account.computer?.label,
      ),
    setFast: (account: AccountAlert, on: boolean, consentVersion?: number) =>
      run(account.accountId, async () => {
        const change = await api.setFast(account.accountId, on, consentVersion);
        if (change.revokedHandle && account.computer) await tellToStop(account.computer.key, change.revokedHandle);
        return change.problem;
      }),
    allow: () => run("", async () => (await api.requestPermission(), null)),
    openSettings: (screen: "notifications" | "battery") => run("", async () => (await api.openSettings(screen), null)),
  };
}
