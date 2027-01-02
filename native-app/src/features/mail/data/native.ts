// The mail engine of this phone for `createPhoneMail`.
import { Linking, Platform } from "react-native";

import type { AlertOverview, MailAlertsApi } from "../../../../../ui/src/mail/mailAlerts";
import { bindings } from "../../../../modules/ferryx-core/src";
import { type HandOffAction, mailFiles } from "../../../../modules/ferryx-mail-background";
import { MailError } from "./errors";
import type { MailEngine, PhoneMailNative } from "./phone";

const HANDOFF: Record<HandOffAction, bindings.Handoff> = { open: bindings.Handoff.Open, save: bindings.Handoff.Save, share: bindings.Handoff.Share };
const ACTION: Record<bindings.Handoff, HandOffAction> = { [bindings.Handoff.Open]: "open", [bindings.Handoff.Save]: "save", [bindings.Handoff.Share]: "share" };

/** The engine tells the screens the code of a refusal, which Rust only gets in its own error. */
const refused = (error: unknown) => {
  const { code, message } = (error ?? {}) as { code?: unknown; message?: unknown };
  return bindings.ShellError.Refused.new({ code: typeof code === "string" ? code : undefined, message: String(message ?? error) });
};

function detailsOf(json: string): Record<string, unknown> {
  const details: unknown = JSON.parse(json);
  return typeof details === "object" && details !== null ? { ...details } : {};
}

const nameIn = <K extends string>(names: Record<K, number>, value: number) => (Object.keys(names) as K[]).find((name) => names[name] === value)!;
/** The name of a generated variant as the desktop writes it: BestEffort is bestEffort. */
const lower = <T extends string>(name: string) => (name.charAt(0).toLowerCase() + name.slice(1)) as T;

function alertsOf(engine: <T>(work: (engine: MailEngine) => Promise<T>) => Promise<T>): MailAlertsApi {
  const { AlertMode, AlertPreview, AlertReason, AlertState, SettingsScreen } = bindings;
  const MODE = { off: AlertMode.Off, all: AlertMode.All, people: AlertMode.People };
  const PREVIEW = { sender_subject: AlertPreview.SenderSubject, sender_only: AlertPreview.SenderOnly, generic: AlertPreview.Generic };
  const change = ({ problem, revokedHandle }: bindings.AlertChange) => ({ problem: problem ?? null, revokedHandle: revokedHandle ?? null });
  return {
    overview: () =>
      engine(async (mail): Promise<AlertOverview> => {
        const { permission = null, platform, accounts, ...rest } = await mail.alertOverview();
        return {
          ...rest,
          permission,
          platform: platform as AlertOverview["platform"],
          accounts: accounts.map(({ provider, mode, preview, state, reason, lastChecked, computer, fast, ...account }) => ({
            ...account,
            provider: provider as AlertOverview["accounts"][number]["provider"],
            mode: nameIn(MODE, mode),
            preview: nameIn(PREVIEW, preview),
            state: lower(AlertState[state]),
            reason: reason === undefined ? null : lower(AlertReason[reason]),
            lastChecked: lastChecked === undefined ? null : Number(lastChecked),
            computer: computer ? { ...computer, handle: computer.handle ?? null } : null,
            fast: fast ? { ...fast, unavailable: fast.unavailable ?? null } : null,
          })),
        };
      }),
    delivery: () => engine((mail) => mail.alertsDelivery()),
    attention: () => engine((mail) => mail.alertsAttention()),
    set: (accountId, mode, preview, newMail, token) => engine(async (mail) => change(await mail.setAlert(accountId, MODE[mode], PREVIEW[preview], newMail, token))),
    requestPermission: () => engine(async (mail) => void (await mail.enablePush())),
    openSettings: (screen) => engine((mail) => mail.openAlertSettings(screen === "battery" ? SettingsScreen.Battery : SettingsScreen.Notifications)),
    graphConsent: (accountId) => engine((mail) => mail.consentToOutlookAlerts(accountId)),
    googleIdToken: (nonce) => engine((mail) => mail.googleIdToken(nonce)),
    hostSelect: (accountId, token) => engine((mail) => mail.selectAlertHost(accountId, token)),
    hostRemove: (accountId) => engine((mail) => mail.removeAlertHost(accountId)),
    setComputer: (accountId, computer) => engine((mail) => mail.setAlertComputer(accountId, computer ? { ...computer } : undefined)),
    setFast: (accountId, on, consent) => engine(async (mail) => change(await mail.setFastAlerts(accountId, on, consent))),
  };
}

/** `enablePush` is the phone's permission question and its push token (plan todo 10). */
export const phoneMailNative = (enablePush: PhoneMailNative["enablePush"]): PhoneMailNative => ({
  alerts: alertsOf,
  launch: (shell) => bindings.launchMail(shell),
  refusal: (error) => (bindings.MailCallError.Refused.instanceOf(error) ? new MailError(error.inner.code, error.inner.message, detailsOf(error.inner.details)) : null),
  handOff: {
    of: (action) => HANDOFF[action],
    async run(path, name, action) {
      try {
        return await mailFiles.handOff(path, name, ACTION[action]);
      } catch (error) {
        throw refused(error);
      }
    },
  },
  async enablePush(options) {
    try {
      return await enablePush(options);
    } catch (error) {
      throw refused(error);
    }
  },
  notice: ({ id, dueAt, title, body }) => bindings.ScheduledNotice.create({ id, dueAtMs: BigInt(dueAt.getTime()), title, body }),
  links(listener) {
    // Android gives a mailto: link and a share to the engine in its own activity.
    if (Platform.OS !== "ios") return () => {};
    Linking.getInitialURL().then((link) => link && listener(link), () => {});
    const subscription = Linking.addEventListener("url", ({ url }) => listener(url));
    return () => subscription.remove();
  },
});
