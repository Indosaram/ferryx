/** One stored value; a change without a value removes the key. */
export type StoreEntry = { key: string; value: string | undefined };
export type KeyRule = { key: string | undefined; prefix: string | undefined };
export type WebSnapshot = { id: string | undefined; edit: bigint; entries: StoreEntry[]; unread: string[] };
export type Opened = {
  ready: boolean;
  unreadable: boolean;
  oldStorage: boolean;
  /** Milliseconds since 1970. */
  copySavedAt: bigint | undefined;
};
export type TakeOverPlan = { wantedBlobs: string[]; missing: string[]; mayBeOld: boolean };

/** The part of the generated Rust bindings this module uses; pass `bindings` of ferryx-core. */
export interface UpgradeStore {
  readonly TakeOverChoice: { Nothing: number; Copy: number; WithoutMissing: number; Fresh: number };
  upgradeStoreRules(): KeyRule[];
  upgradeStoreOpen(): Promise<Opened>;
  upgradeStorePlanTakeOver(snapshot: WebSnapshot | undefined): Promise<TakeOverPlan>;
  upgradeStoreStageBlob(key: string, value: string, data: string): Promise<void>;
  upgradeStoreTakeOver(snapshot: WebSnapshot | undefined, choice: number): Promise<void>;
  upgradeStoreAddPins(): Promise<{ pending: boolean }>;
  upgradeStoreEntries(): Promise<StoreEntry[]>;
  upgradeStoreRecord(entries: StoreEntry[]): Promise<void>;
}

/** The name of a Rust error. Its text and everything else about it stay out of logs. */
export function storeErrorName(error: unknown): string {
  const tag = (error as { tag?: unknown } | null)?.tag;
  return typeof tag === "string" ? tag : "Unknown";
}
