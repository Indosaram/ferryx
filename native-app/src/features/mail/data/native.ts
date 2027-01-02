// The mail engine of this phone for `createPhoneMail`.
import { Linking, Platform } from "react-native";

import { bindings } from "../../../../modules/ferryx-core/src";
import { type HandOffAction, mailFiles } from "../../../../modules/ferryx-mail-background";
import { MailError } from "./errors";
import type { PhoneMailNative } from "./phone";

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

/** `enablePush` is the phone's permission question and its push token (plan todo 10). */
export const phoneMailNative = (enablePush: PhoneMailNative["enablePush"]): PhoneMailNative => ({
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
