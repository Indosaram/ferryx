import type { PhoneMail } from "./phone";
import type { MailSource } from "./source";

/**
 * Repairs an account whose sign-in failed. The phone signs in to Google and Microsoft again, because
 * the grant it has was refused; every other account tries its stored sign-in again.
 */
export async function reconnectAccount(source: MailSource | PhoneMail, accountId: string): Promise<void> {
  if ("signIn" in source) {
    const { auth_type: how, protocol } = await source.call("GetAccount", accountId);
    if (how === "oauth2_gmail") return source.signIn("gmail", accountId);
    // An account that was moved to Microsoft 365 consents to that again, not to IMAP and SMTP.
    if (how === "oauth2_outlook") return source.signIn(protocol === "graph" ? "outlook_graph" : "outlook", accountId);
  }
  await source.call("ReconnectAccount", accountId);
}
