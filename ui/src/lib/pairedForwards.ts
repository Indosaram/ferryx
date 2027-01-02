import { invoke, isTauri } from "@tauri-apps/api/core";

export const PAIRED_FORWARDS_CHANGED_EVENT = "ferryx:paired-forwards-changed";

export interface PairedForwardView {
  readonly forwardId: string;
  readonly hostId: string;
  readonly generation: string;
  readonly localPort: number;
  readonly remoteHost: string;
  readonly remotePort: number;
  readonly fallbackIpv6Loopback: boolean;
  readonly createdAtMs: number;
  readonly activeConnections: number;
}

export interface StartPairedForwardArgs {
  hostId: string;
  generation: string;
  remoteHost: "127.0.0.1" | "::1";
  remotePort: number;
  preferredLocalPort?: number;
  fallbackIpv6Loopback?: boolean;
}

function notifyPairedForwardsChanged(): void {
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent(PAIRED_FORWARDS_CHANGED_EVENT));
  }
}

export async function startPairedForward(args: StartPairedForwardArgs): Promise<PairedForwardView> {
  const result = await invoke<PairedForwardView>("cmd_paired_forward_start", {
    hostId: args.hostId,
    generation: args.generation,
    remoteHost: args.remoteHost,
    remotePort: args.remotePort,
    preferredLocalPort: args.preferredLocalPort ?? null,
    fallbackIpv6Loopback: args.fallbackIpv6Loopback ?? false,
  });
  notifyPairedForwardsChanged();
  return result;
}

export async function listPairedForwards(): Promise<PairedForwardView[]> {
  if (!isTauri()) return [];
  const raw = await invoke<unknown>("cmd_paired_forward_list");
  return Array.isArray(raw) ? (raw as PairedForwardView[]) : [];
}

export async function stopPairedForward(forwardId: string): Promise<boolean> {
  const stopped = await invoke<boolean>("cmd_paired_forward_stop", { forwardId });
  notifyPairedForwardsChanged();
  return stopped;
}
