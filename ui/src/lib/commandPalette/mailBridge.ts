import { useSyncExternalStore } from "react";

/** Structural subset of the mail app's `PaletteCommand` so the bridge stays decoupled. */
export type BridgedMailCommand = {
  readonly id: string;
  readonly label: string;
  readonly shortcut?: string;
  readonly category: string;
  readonly handler: () => void;
  readonly enabled?: () => boolean;
  readonly disabledReason?: string;
};

export type MailPaletteBridgeSnapshot = {
  readonly commands: readonly BridgedMailCommand[];
  readonly openCompose?: () => void;
};

type RegistryEntry = {
  readonly priority: number;
  readonly snapshot: MailPaletteBridgeSnapshot;
};

const LEGACY_TOKEN = Symbol("mail-palette-bridge-legacy");
const entries = new Map<symbol, RegistryEntry>();
let currentSnapshot: MailPaletteBridgeSnapshot | null = null;
const listeners = new Set<() => void>();

function recomputeAndEmit(): void {
  let winner: RegistryEntry | null = null;
  for (const entry of entries.values()) {
    if (!winner || entry.priority >= winner.priority) {
      winner = entry;
    }
  }
  const next = winner?.snapshot ?? null;
  if (next === currentSnapshot) return;
  currentSnapshot = next;
  for (const listener of listeners) listener();
}

export function registerMailPaletteBridge(
  token: symbol,
  snapshot: MailPaletteBridgeSnapshot,
  priority = 1,
): void {
  entries.set(token, { priority, snapshot });
  recomputeAndEmit();
}

export function unregisterMailPaletteBridge(token: symbol): void {
  if (!entries.delete(token)) return;
  recomputeAndEmit();
}

export function publishMailPaletteBridge(snapshot: MailPaletteBridgeSnapshot | null): void {
  if (snapshot === null) {
    unregisterMailPaletteBridge(LEGACY_TOKEN);
  } else {
    registerMailPaletteBridge(LEGACY_TOKEN, snapshot, 0);
  }
}

export function getMailPaletteBridgeSnapshot(): MailPaletteBridgeSnapshot | null {
  return currentSnapshot;
}

export function subscribeMailPaletteBridge(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useMailPaletteBridge(): MailPaletteBridgeSnapshot | null {
  return useSyncExternalStore(
    subscribeMailPaletteBridge,
    getMailPaletteBridgeSnapshot,
    () => null,
  );
}
