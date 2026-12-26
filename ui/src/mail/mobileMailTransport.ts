// The phone app's own mail engine (`mobile/src-tauri/src/mail`). Every optional method of
// `MailTransport` is implemented or explicitly unsupported here, so nothing reaches the desktop
// commands, which do not exist on a phone. Accounts of a paired computer stay on the separate
// `remote` transport: `kind` names which store a screen is showing.

import { Channel, convertFileSrc, invoke } from "@tauri-apps/api/core";
import { toIpcError } from "@/lib/tauri";
import { listen } from "@tauri-apps/api/event";
import type { AlertChange, AlertDelivery, AlertOverview, HostWatchRequest, MailAlertsApi } from "./mailAlerts";
import type { InboundCompose, MailBackendEvent, MailHandlerResult, MailStatus, MailTransport, ScheduleNotice } from "./shellTransport";

export const MAIL_UNSUPPORTED = "MAIL_UNSUPPORTED";

export interface MobileMailTransport extends Required<MailTransport> {
  readonly kind: "mobile";
  readonly alerts: MailAlertsApi;
  shareAttachment(token: string): Promise<{ ok: boolean; errorMsg: string }>;
  /** A Google ID token for relay registration; the caller sends it on and never stores it. */
  googleIdToken(nonce: string): Promise<string>;
  /** Deletes an unreadable local store after the user confirmed it. */
  resetStore(confirmed: boolean): Promise<void>;
}

function unsupported(feature: string): { code: string; message: string; details: Record<string, unknown> } {
  return { code: MAIL_UNSUPPORTED, message: `${feature} is not available on this phone yet`, details: { feature } };
}

export function createMobileMailTransport(): MobileMailTransport {
  let launchToken: Promise<string> | null = null;

  // Served only to the bundled app origin; a preview frame cannot read it.
  const launch = (): Promise<string> => {
    launchToken ??= fetch(convertFileSrc("token", "ferryx-mail"), { cache: "no-store" })
      .then(async (response) => {
        const body = response.ok ? ((await response.json()) as { token?: unknown }) : null;
        if (typeof body?.token !== "string") throw new Error("the mail launch token was refused");
        return body.token;
      })
      .catch((error: unknown) => {
        launchToken = null;
        throw error;
      });
    return launchToken;
  };

  const command = async <T>(name: string, args: Record<string, unknown> = {}): Promise<T> =>
    invoke<T>(name, { launch: await launch(), ...args });

  const failure = (error: unknown) => {
    const { code, message, details } = toIpcError(error);
    return { code, message, details: details ?? {} };
  };

  // `false` from the backend means the user dismissed the sheet, which is not an error.
  const handOff = async (name: string, path: string) => {
    try {
      const done = await command<boolean>(name, { path });
      return { ok: true, errorMsg: "", done };
    } catch (error) {
      const structured = failure(error);
      return { ok: false, errorMsg: structured.message, error: structured, done: false };
    }
  };

  const listeners = new Set<(event: MailBackendEvent) => void>();

  // The sign-in command resolves after the account exists, but the screens start waiting for
  // accounts-changed only once `beginOAuth` has returned, so it is announced again after that.
  const announceAccounts = () => {
    setTimeout(() => {
      for (const listener of listeners) listener({ kind: "accountsChanged", accountId: "" });
    }, 0);
  };

  const alerts: MailAlertsApi = {
    overview: () => command<AlertOverview>("cmd_mail_alert_overview"),
    delivery: () => command<AlertDelivery>("cmd_mail_alerts_delivery"),
    attention: () => command<string[]>("cmd_mail_alerts_attention"),
    set: (accountId, mode, preview, newMail, googleIdToken) =>
      command<AlertChange>("cmd_mail_alert_set", { accountId, mode, preview, newMail, googleIdToken: googleIdToken ?? null }),
    async requestPermission() {
      await command("cmd_mail_push_enable");
    },
    async openSettings(screen) {
      await command("cmd_mail_alert_open_settings", { screen });
    },
    async graphConsent(accountId) {
      await command("cmd_mail_graph_alerts_consent", { accountId });
    },
    googleIdToken: (nonce) => command<string>("cmd_mail_google_id_token", { nonce }),
    hostSelect: (accountId, googleIdToken) =>
      command<HostWatchRequest>("cmd_mail_alerts_host_select", { accountId, googleIdToken: googleIdToken ?? null }),
    async hostRemove(accountId) {
      await command("cmd_mail_alerts_host_remove", { accountId });
    },
    async setComputer(accountId, computer) {
      await command("cmd_mail_alert_computer", { accountId, computer });
    },
    setFast: (accountId, on, consentVersion) =>
      command<AlertChange>("cmd_mail_alert_fast", { accountId, on, consentVersion: consentVersion ?? null }),
  };

  return {
    kind: "mobile",
    alerts,

    async call(method: string, args: readonly unknown[]): Promise<MailHandlerResult> {
      try {
        const value = await command<unknown>("cmd_mail_call", {
          method,
          args: args.map((arg) => (typeof arg === "bigint" ? arg.toString() : arg)),
        });
        return { ok: true, resultJson: JSON.stringify(value ?? null) };
      } catch (error) {
        const structured = failure(error);
        return { ok: false, resultJson: structured.message, error: structured };
      }
    },

    // The backend subscription never creates the store, so `passive` needs no separate path.
    subscribe(listener) {
      let disposed = false;
      let subscription: number | null = null;
      const channel = new Channel<MailBackendEvent>();
      const deliver = (event: MailBackendEvent) => {
        if (!disposed) listener(event);
      };
      channel.onmessage = deliver;
      listeners.add(deliver);
      const release = (id: number) => {
        void command("cmd_mail_unsubscribe", { subscription: id }).catch((error: unknown) => {
          console.warn("[mail] unsubscribe failed", error);
        });
      };
      void command<number>("cmd_mail_subscribe", { onEvent: channel })
        .then((id) => {
          if (disposed) release(id);
          else subscription = id;
        })
        .catch((error: unknown) => console.warn("[mail] event subscription failed", error));
      return () => {
        if (disposed) return;
        disposed = true;
        listeners.delete(deliver);
        if (subscription !== null) release(subscription);
      };
    },

    async status(): Promise<MailStatus> {
      try {
        return await command<MailStatus>("cmd_mail_status");
      } catch (error) {
        console.warn("[mail] status failed", error);
        return { configured: false, opened: false };
      }
    },

    async openAttachment(token: string) {
      const { ok, errorMsg, error } = await handOff("cmd_mail_open_attachment", token);
      return { ok, errorMsg, error };
    },

    // The system names the destination, so `savedPath` is empty when nothing was saved.
    async saveAttachment(token: string, filename?: string) {
      const { ok, errorMsg, done } = await handOff("cmd_mail_save_attachment", token);
      const name = filename || token.split(/[\\/]/).pop()?.replace(/^[0-9a-f]{64}_/, "") || "attachment";
      return { ok, errorMsg, savedPath: done ? name : "" };
    },

    async shareAttachment(token: string) {
      const { ok, errorMsg } = await handOff("cmd_mail_share_attachment", token);
      return { ok, errorMsg };
    },

    async downloadAttachmentBlob(token: string) {
      // Tauri's postMessage fallback delivers raw bytes as a JSON array instead of an ArrayBuffer.
      const data = await command<ArrayBuffer | number[]>("cmd_mail_read_attachment", { path: token });
      return new Blob([Array.isArray(data) ? new Uint8Array(data) : data]);
    },

    // Resolves when the user has finished at the provider; a denial, a cancellation or a missing
    // build setting comes back as `errorJson`.
    async beginOAuth(provider: string, reauthorizeAccountId: string) {
      try {
        const { state } = await command<{ state: string }>("cmd_mail_oauth_start", {
          provider,
          reauthorizeAccountId,
        });
        announceAccounts();
        return { ok: true, errorJson: "", state };
      } catch (error) {
        const structured = failure(error);
        return { ok: false, errorJson: structured.message, state: "", error: structured };
      }
    },

    async cancelOAuth(state: string) {
      try {
        return await command<{ accepted: boolean }>("cmd_mail_oauth_cancel", { state });
      } catch (error) {
        console.warn("[mail] sign-in cancel failed", error);
        return { accepted: false };
      }
    },

    // Android may finish a sign-in after the system killed the app behind the browser.
    watchSignIn(onFailure) {
      const take = () => {
        void command<string | null>("cmd_mail_oauth_take_failure")
          .then((code) => {
            if (code) onFailure(code);
          })
          .catch((error: unknown) => console.warn("[mail] sign-in result could not be read", error));
      };
      const announced = listen("ferryx-mail:sign-in", () => {
        announceAccounts();
        take();
      });
      announced.catch((error: unknown) => console.warn("[mail] sign-in subscription failed", error));
      take();
      return () => {
        void announced.then((unlisten) => unlisten(), () => {});
      };
    },

    googleIdToken: (nonce: string) => command<string>("cmd_mail_google_id_token", { nonce }),

    async getDownloadDir(): Promise<{ path: string }> {
      const error = unsupported("Choosing a download folder");
      throw Object.assign(new Error(error.message), error);
    },

    takeInbound: () => command<InboundCompose | null>("cmd_mail_take_inbound"),

    // Android hands over through another activity, so returning to the app is the signal there;
    // iOS also announces links that arrive while the app is already in front.
    watchInbound(listener) {
      const onVisible = () => {
        if (document.visibilityState === "visible") listener();
      };
      document.addEventListener("visibilitychange", onVisible);
      const announced = listen("ferryx-mail:inbound", () => listener());
      announced.catch((error: unknown) => console.warn("[mail] inbound subscription failed", error));
      return () => {
        document.removeEventListener("visibilitychange", onVisible);
        void announced.then((unlisten) => unlisten(), () => {});
      };
    },

    syncScheduleNotifications: (notices: readonly ScheduleNotice[]) =>
      command<{ permission: boolean }>("cmd_mail_notice_sync", { notices }),

    async setOutboxNotice(title: string, body: string) {
      await command("cmd_mail_notice_outbox_text", { title, body });
    },

    async resetStore(confirmed: boolean) {
      await command("cmd_mail_reset", { confirmed });
    },
  };
}
