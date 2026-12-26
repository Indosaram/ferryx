// End-to-end encrypted sync of mail decisions, run by this device's mail engine. The remote mail
// source of a paired computer never gets it: the computer refuses these methods.

import { invoke } from "@tauri-apps/api/core";
import { useEffect } from "react";

import {
  ACCOUNT_SESSION_CHANGED_EVENT,
  getStoredAccount,
} from "../remote/accountSession";
import { getMailTransport, type MailTransport } from "./shellTransport";

export type MailSyncState = "signedOut" | "notSetUp" | "needsKey" | "on";

export interface MailSyncStatus {
  readonly state: MailSyncState;
  /** Milliseconds since the epoch; 0 before the first sync. */
  readonly lastSyncedAt: number;
  readonly error: string | null;
}

export interface MailSyncRecovery {
  readonly code: string;
  readonly qrSvg: string;
}

export class MailSyncError extends Error {
  constructor(
    readonly code: string,
    message: string,
  ) {
    super(message);
  }
}

async function request<T>(transport: MailTransport, method: string, args: readonly string[] = []): Promise<T> {
  const result = await transport.call(method, args);
  if (!result.ok) throw new MailSyncError(result.error?.code ?? "MAIL_FAILED", result.resultJson);
  return JSON.parse(result.resultJson) as T;
}

/** Gives the mail engine the app's account session; empty strings mean signed out. */
export function handOverAccountSession(transport: MailTransport): Promise<MailSyncStatus> {
  const account = getStoredAccount();
  return request(transport, "MailSyncConfigure", [account?.accountOrigin ?? "", account?.sessionToken ?? ""]);
}

export const mailSyncApi = (transport: MailTransport) => ({
  status: () => handOverAccountSession(transport),
  create: () => request<MailSyncStatus>(transport, "MailSyncCreate"),
  join: (code: string) => request<MailSyncStatus>(transport, "MailSyncJoin", [code]),
  syncNow: () => request<MailSyncStatus>(transport, "MailSyncNow"),
  recovery: () => request<MailSyncRecovery>(transport, "MailSyncRecovery"),
  disable: () => request<MailSyncStatus>(transport, "MailSyncDisable"),
  reset: () => request<MailSyncStatus>(transport, "MailSyncReset"),
});

/** Hands the session over while the mail client is open, and again whenever it changes. */
export function useMailSyncSession(): void {
  useEffect(() => {
    const transport = getMailTransport();
    if (transport.kind === "remote") return;
    const handOver = () => {
      // A failure shows in the settings pane, which hands the session over again.
      void handOverAccountSession(transport).catch((error: unknown) => {
        console.warn("[mail] account session hand-over failed", error);
      });
    };
    if (getStoredAccount()) handOver();
    window.addEventListener(ACCOUNT_SESSION_CHANGED_EVENT, handOver);
    return () => window.removeEventListener(ACCOUNT_SESSION_CHANGED_EVENT, handOver);
  }, []);
}

/**
 * Scans one QR code with the phone's camera; null when cancelled or not allowed. The camera is
 * behind the page (`windowed`), so the page hides itself except for a cancel button.
 */
export async function scanRecoveryCode(cancelLabel: string): Promise<string | null> {
  const permission = await invoke<{ camera: string }>("plugin:barcode-scanner|request_permissions");
  if (permission.camera !== "granted") return null;
  const style = document.createElement("style");
  style.textContent =
    "html,body{background:transparent!important}body>*:not([data-mail-scan]){visibility:hidden!important}";
  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.dataset.mailScan = "true";
  cancel.textContent = cancelLabel;
  cancel.style.cssText =
    "position:fixed;left:50%;bottom:calc(2rem + env(safe-area-inset-bottom));transform:translateX(-50%);z-index:2147483647;min-height:44px;padding:0 1.5rem;border-radius:8px;border:0;background:#fff;color:#000;pointer-events:auto";
  let cancelled = false;
  cancel.addEventListener("click", () => {
    cancelled = true;
    void invoke("plugin:barcode-scanner|cancel").catch((error: unknown) => {
      console.warn("[mail] scan cancel failed", error);
    });
  });
  document.head.append(style);
  document.body.append(cancel);
  try {
    const scanned = await invoke<{ content: string }>("plugin:barcode-scanner|scan", {
      windowed: true,
      formats: ["QR_CODE"],
    });
    return scanned.content;
  } catch (error) {
    if (cancelled) return null;
    throw error;
  } finally {
    cancel.remove();
    style.remove();
  }
}
