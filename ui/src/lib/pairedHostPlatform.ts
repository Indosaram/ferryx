import { useMemo, useSyncExternalStore } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { AccountMachineView } from "../remote/accountSession";
import { extractPairedHostError } from "./pairedHostInventory";
import { normalizeHostPlatform, type HostPlatform } from "./platform";
import { bootTrace } from "./tauri";

export const PAIRED_HOST_PLATFORM_EVENT = "paired_host_platform_changed";
export const PAIRED_HOST_PLATFORM_LIST_COMMAND = "paired_host_platform_list";

export type PairedHostPlatformEntry = {
  hostId: string;
  generation: string;
  platform: HostPlatform;
  updatedAtMs: number;
};
export type PairedHostPlatformSnapshot = { supported: boolean; entries: Record<string, PairedHostPlatformEntry> };
export type PairedHostPlatformView = { supported: boolean; entry: PairedHostPlatformEntry | null };

const emptySnapshot: PairedHostPlatformSnapshot = { supported: false, entries: {} };
let snapshot = emptySnapshot;
let bootstrapped: Promise<void> | null = null;
let unlisten: (() => void) | null = null;
let listenPromise: Promise<void> | null = null;
let lifecycle = 0;
let liveEventSeen = false;
const listeners = new Set<() => void>();

function publish(supported: boolean, entries = snapshot.entries): void {
  if (snapshot.supported === supported && snapshot.entries === entries) return;
  snapshot = { supported, entries };
  for (const listener of listeners) listener();
}

/** Native payloads are untrusted; normalize only string platform reports. */
function decodeEntry(value: unknown): PairedHostPlatformEntry | null {
  if (!value || typeof value !== "object") return null;
  const v = value as Record<string, unknown>;
  if (typeof v.hostId !== "string" || !v.hostId.trim()
    || typeof v.generation !== "string" || !v.generation.trim()
    || typeof v.updatedAtMs !== "number" || !Number.isFinite(v.updatedAtMs)) return null;
  return {
    hostId: v.hostId,
    generation: v.generation,
    platform: normalizeHostPlatform(typeof v.platform === "string" ? v.platform : null),
    updatedAtMs: v.updatedAtMs,
  };
}

function ownEntry(entries: PairedHostPlatformSnapshot["entries"], hostId: string): PairedHostPlatformEntry | null {
  return Object.prototype.hasOwnProperty.call(entries, hostId) ? entries[hostId] : null;
}

/** Epochs are ordered numerically when available; opaque generation strings remain valid. */
function upsert(entries: PairedHostPlatformSnapshot["entries"], entry: PairedHostPlatformEntry) {
  const current = ownEntry(entries, entry.hostId);
  if (current) {
    if (/^[0-9]+$/.test(entry.generation) && /^[0-9]+$/.test(current.generation)
      && BigInt(entry.generation) < BigInt(current.generation)) return entries;
    if (entry.generation === current.generation
      && (entry.updatedAtMs < current.updatedAtMs
        || (entry.updatedAtMs === current.updatedAtMs && entry.platform === current.platform))) return entries;
  }
  return { ...entries, [entry.hostId]: entry };
}

function applyEvent(payload: unknown): void {
  const entry = decodeEntry(payload);
  if (!entry) return;
  liveEventSeen = true;
  publish(true, upsert(snapshot.entries, entry));
}

function applyList(payload: unknown): boolean {
  const value = payload as { supported?: unknown; entries?: unknown } | null;
  const supported = value?.supported === true;
  let entries = snapshot.entries;
  if (supported && Array.isArray(value?.entries)) {
    for (const raw of value.entries) {
      const entry = decodeEntry(raw);
      if (entry) entries = upsert(entries, entry);
    }
  }
  publish(liveEventSeen || supported, entries);
  return value?.supported === false;
}

function isUnsupported(err: unknown): boolean {
  const { code } = extractPairedHostError(err);
  return code === "UNKNOWN_COMMAND" || code === "UNSUPPORTED"
    || (typeof err === "string" && /unknown command|command .+ not found/i.test(err));
}

function recordUnavailable(operation: "listen" | "list", err: unknown): void {
  try {
    void bootTrace("paired.platform.unavailable", { operation, code: extractPairedHostError(err).code })
      ?.catch(() => undefined);
  } catch {
    // Best-effort diagnostics; raw native errors never leave this boundary.
  }
}

/** One initial list plus events, without polling. Transient failures permit an explicit retry. */
export function bootstrapPairedHostPlatforms(): Promise<void> {
  if (!isTauri()) return Promise.resolve();
  if (bootstrapped) return bootstrapped;
  const epoch = lifecycle;
  listenPromise ??= listen<unknown>(PAIRED_HOST_PLATFORM_EVENT, event => {
    if (epoch === lifecycle) applyEvent(event.payload);
  }).then(dispose => {
    if (epoch === lifecycle) unlisten = dispose;
    else dispose();
  }).catch((err: unknown) => {
    if (epoch !== lifecycle) return;
    listenPromise = null;
    recordUnavailable("listen", err);
  });
  bootstrapped = (async () => {
    await listenPromise;
    if (epoch !== lifecycle) return;
    let unsupported = false;
    try {
      const list = await invoke<unknown>(PAIRED_HOST_PLATFORM_LIST_COMMAND);
      if (epoch !== lifecycle) return;
      unsupported = applyList(list);
    } catch (err) {
      if (epoch !== lifecycle) return;
      unsupported = isUnsupported(err);
      publish(liveEventSeen);
      if (!unsupported) bootstrapped = null;
      recordUnavailable("list", err);
    }
    if (epoch === lifecycle && !listenPromise && !unsupported) bootstrapped = null;
  })();
  return bootstrapped;
}

export function getPairedHostPlatforms(): PairedHostPlatformSnapshot {
  return snapshot;
}

export function subscribePairedHostPlatforms(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function getPairedHostPlatform(hostId: string): PairedHostPlatformView {
  return { supported: snapshot.supported, entry: ownEntry(snapshot.entries, hostId) };
}

export function usePairedHostPlatform(hostId: string): PairedHostPlatformView {
  const supported = useSyncExternalStore(subscribePairedHostPlatforms, () => snapshot.supported, () => false);
  const entry = useSyncExternalStore(subscribePairedHostPlatforms, () => ownEntry(snapshot.entries, hostId), () => null);
  return useMemo(() => ({ supported, entry }), [supported, entry]);
}

export function resolvePairedHostPlatform(
  hostId: string,
  generation: string | null | undefined,
  snapshot: PairedHostPlatformSnapshot,
  accountMachines?: ReadonlyArray<Pick<AccountMachineView, "machineId" | "platform">>,
  machineId?: string | null,
): HostPlatform {
  const entry = ownEntry(snapshot.entries, hostId);
  if (entry && (!generation || entry.generation === generation)) return entry.platform;
  const machine = machineId ? accountMachines?.find(machine => machine.machineId === machineId) : undefined;
  return normalizeHostPlatform(machine?.platform);
}

export function resetPairedHostPlatformsForTests(): void {
  lifecycle += 1;
  unlisten?.();
  unlisten = null;
  listenPromise = null;
  bootstrapped = null;
  liveEventSeen = false;
  snapshot = emptySnapshot;
  listeners.clear();
}

import.meta.hot?.dispose(resetPairedHostPlatformsForTests);
