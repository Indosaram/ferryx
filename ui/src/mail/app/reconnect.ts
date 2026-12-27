import * as api from "./api";
import { getMailTransport } from "../shellTransport";

/**
 * Repairs an account whose sign-in failed. The phone signs in to Google and Microsoft again,
 * because reconnecting would reuse the refused grant; every other account reconnects.
 */
export async function reconnectMailAccount(accountId: string): Promise<void> {
  if (getMailTransport().kind === "mobile") {
    const { auth_type: authType, protocol } = await api.getAccount(accountId);
    if (authType === "oauth2_gmail") {
      await api.startOAuth2("gmail", accountId);
      return;
    }
    if (authType === "oauth2_outlook") {
      // An account moved to Graph consents to Graph again, not to IMAP and SMTP.
      await api.startOAuth2(protocol === "graph" ? "outlook_graph" : "outlook", accountId);
      return;
    }
  }
  await api.reconnectAccount(accountId);
}
