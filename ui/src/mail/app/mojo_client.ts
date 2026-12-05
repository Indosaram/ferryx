// The mail UI's backend handle on Ferryx: every `handler.<method>(...)` call of the Maho mail
// UI runs `<Method>` in the daemon-owned mail backend through `cmd_mail_call`, and answers in
// the shape the Maho mojom bindings returned (`{ ok, resultJson }`). Events arrive from the
// daemon as the `mail://event` Tauri event and reach the UI's listeners as before.
//
// Methods the Chromium page handler answered itself (navigation, OAuth tab, download dir) are
// implemented here on Ferryx's own surfaces.

import { invoke } from "@tauri-apps/api/core";
import { listen as listenTauri, type UnlistenFn } from "@tauri-apps/api/event";
import { openUrl } from "@tauri-apps/plugin-opener";
import { toIpcError } from "@/lib/tauri";
import type { PageCallbackRouter, PageHandlerRemote } from "./maho_mail_mojom";

export interface MailHandlerResult {
  readonly ok: boolean;
  readonly resultJson: string;
}

/** One event of the daemon's mail backend (`ferryx_mail::host::MailEvent`). */
export type MailBackendEvent =
  | { readonly kind: "accountsChanged"; readonly accountId: string }
  | { readonly kind: "authRequired"; readonly accountId: string; readonly provider: string; readonly reason: string }
  | { readonly kind: "authRefreshSucceeded"; readonly accountId: string }
  | {
      readonly kind: "newMail";
      readonly accountId: string;
      readonly emailId: string;
      readonly messageId: string;
      readonly sender: string;
      readonly subject: string;
      readonly cursor: number;
      readonly epoch: number;
    };

function toWire(value: unknown): unknown {
  // mojom int64 arguments are BigInt in the UI; JSON has no BigInt.
  return typeof value === "bigint" ? value.toString() : value;
}

/** The daemon answers with the backend's parsed JSON value; the UI parses `resultJson` again. */
function resultText(value: unknown): string {
  return JSON.stringify(value ?? null);
}

/** Runs one backend method; failures come back as `{ ok: false, resultJson: <message> }`. */
export async function callMail(method: string, args: readonly unknown[]): Promise<MailHandlerResult> {
  try {
    const value = await invoke<unknown>("cmd_mail_call", { method, args: args.map(toWire) });
    return { ok: true, resultJson: resultText(value) };
  } catch (error) {
    return { ok: false, resultJson: toIpcError(error).message };
  }
}

function backendMethod(name: string): string {
  return name.charAt(0).toUpperCase() + name.slice(1);
}

// --- Event fan-out -----------------------------------------------------------------------

type Listener = (event: MailBackendEvent) => void;
const listeners = new Set<Listener>();
let subscription: Promise<UnlistenFn> | null = null;

function ensureSubscribed(): void {
  if (subscription) return;
  subscription = listenTauri<MailBackendEvent>("mail://event", ({ payload }) => {
    for (const listener of listeners) listener(payload);
  });
  // The daemon forwards events once a window asks; this is idempotent across windows.
  void invoke("cmd_mail_watch").catch(() => undefined);
}

/** Subscribes to mail backend events; returns the unsubscribe function. */
export function onMailEvent(listener: Listener): () => void {
  ensureSubscribed();
  listeners.add(listener);
  return () => listeners.delete(listener);
}

// --- The callback router the Maho UI listens on --------------------------------------------


let nextListenerId = 1;
const routed = new Map<number, () => void>();

function route(map: (event: MailBackendEvent) => unknown[] | null) {
  return {
    addListener(listener: (...args: never[]) => void): number {
      const id = nextListenerId++;
      routed.set(
        id,
        onMailEvent((event) => {
          const args = map(event);
          if (args) (listener as (...a: unknown[]) => void)(...args);
        }),
      );
      return id;
    },
    removeListener(id: number) {
      routed.get(id)?.();
      routed.delete(id);
    },
  };
}

/** The backend never emits these; their listeners stay registered and silent. */
const silent = route(() => null);

export const callbackRouter = {
  removeListener(id: number) {
    routed.get(id)?.();
    routed.delete(id);
  },
  // The daemon owns the backend's lifetime: it is ready whenever a call can reach it.
  onLifecycleChanged: silent,
  onAccountsChanged: route((e) => (e.kind === "accountsChanged" ? [] : null)),
  onAuthRequired: route((e) => (e.kind === "authRequired" ? [e.accountId, e.provider, e.reason] : null)),
  onAuthRefreshSucceeded: route((e) => (e.kind === "authRefreshSucceeded" ? [e.accountId] : null)),
  onNewMail: route((e) => (e.kind === "newMail" ? [e.accountId, e.emailId, e.messageId] : null)),
  onMutation: silent,
  onOutbox: silent,
  onScheduler: silent,
  onAgentStream: silent,
  onCalendar: silent,
  onImport: silent,
  onSyncEvent: silent,
  onBackfillEvent: silent,
  onStatusChanged: silent,
  onBrowserUiPrefsChanged: silent,
} as unknown as Omit<PageCallbackRouter, "$">;

// --- Methods the page handler answered itself ----------------------------------------------

interface OAuthStart {
  readonly state?: string;
  readonly auth_url?: string;
}

const pageMethods = {
  /** Starts OAuth with a loopback redirect and opens the consent page in the system browser. */
  async beginOAuth(provider: string, reauthorizeAccountId: string) {
    const options = reauthorizeAccountId ? { reauthorize_account_id: reauthorizeAccountId } : {};
    const started = await callMail("OAuthLoopbackSignIn", [provider, JSON.stringify(options)]);
    if (!started.ok) return { ok: false, errorJson: started.resultJson, state: "" };
    let parsed: OAuthStart;
    try {
      parsed = JSON.parse(started.resultJson) as OAuthStart;
    } catch {
      return { ok: false, errorJson: "OAuth start returned no URL", state: "" };
    }
    if (!parsed.auth_url || !parsed.state) return { ok: false, errorJson: "OAuth start returned no URL", state: "" };
    await openUrl(parsed.auth_url);
    return { ok: true, errorJson: "", state: parsed.state };
  },
  async cancelOAuth(state: string) {
    const result = await callMail("OAuthCancel", [state]);
    return { accepted: result.ok };
  },
  /** The pane stays open; onboarding finishing just shows the mail client. */
  closeOnboarding(): void {},
  /** `token` is the cache path `DownloadAttachment` answered; the app checks it is one. */
  async openAttachment(token: string) {
    try {
      await invoke("cmd_mail_open_attachment", { path: token });
      return { ok: true, errorMsg: "" };
    } catch (error) {
      return { ok: false, errorMsg: toIpcError(error).message };
    }
  },
  async saveAttachment(token: string) {
    const filename = token.split(/[\\/]/).pop()?.replace(/^[0-9a-f]{64}_/, "") || "attachment";
    try {
      const savedPath = await invoke<string>("cmd_mail_save_attachment", { path: token, filename });
      return { ok: true, errorMsg: "", savedPath };
    } catch (error) {
      return { ok: false, errorMsg: toIpcError(error).message, savedPath: "" };
    }
  },
  async getDownloadDir() {
    const { downloadDir } = await import("@tauri-apps/api/path");
    return { path: await downloadDir() };
  },
};

/**
 * `handler.listEmails(accountId, folderId, limit, offset)` -> backend `ListEmails`. Typed as the
 * mojom bindings were, so every call site keeps its compile-time argument check.
 */
export const handler = new Proxy(pageMethods, {
  get(target, name) {
    if (typeof name !== "string") return undefined;
    if (name in target) return target[name as keyof typeof target];
    return (...args: unknown[]) => callMail(backendMethod(name), args);
  },
}) as unknown as Omit<PageHandlerRemote, "$">;

export function closeMojoClient(): void {
  for (const unlisten of routed.values()) unlisten();
  routed.clear();
}
