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

let currentSnapshot: MailPaletteBridgeSnapshot | null = null;
const listeners = new Set<() => void>();

function emit(): void {
  for (const listener of listeners) listener();
}

export function publishMailPaletteBridge(snapshot: MailPaletteBridgeSnapshot | null): void {
  currentSnapshot = snapshot;
  emit();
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
