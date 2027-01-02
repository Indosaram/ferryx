import { push } from "../../../modules/ferryx-push";

/** Asks for the permission and registers this phone. On iPhone the native side hands the token to the mail engine. */
export async function enablePush(): Promise<{ granted: boolean; tokenStored: boolean }> {
  if (push.provider === null) throw Object.assign(new Error("this build has no push service"), { code: "PUSH_UNAVAILABLE" });
  if ((await push.askPermission()) !== "granted") return { granted: false, tokenStored: false };
  await push.token();
  return { granted: true, tokenStored: true };
}
