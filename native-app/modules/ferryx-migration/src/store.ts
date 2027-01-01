/** One stored value; a change without a value removes the key. */
export type StoreEntry = { key: string; value: string | undefined };
export type KeyRule = { key: string | undefined; prefix: string | undefined };
export type WebSnapshot = {
  cursor: string | undefined;
  session: string | undefined;
  held: string | undefined;
  entries: StoreEntry[];
};
export type ImportReport = {
  signedIn: boolean;
  pinsPending: boolean;
  webWaiting: boolean;
  webGivenUp: boolean;
};

/** The part of the generated Rust bindings this module uses; pass `bindings` of ferryx-core. */
export interface UpgradeStore {
  upgradeStoreRules(): KeyRule[];
  upgradeStoreOpen(): Promise<{ needsWebExport: boolean; unreadable: boolean }>;
  upgradeStoreImportWeb(snapshot: WebSnapshot): Promise<string[]>;
  upgradeStoreImportWebBlob(key: string, value: string, data: string): Promise<void>;
  upgradeStoreFinishImport(webUnread: boolean): Promise<ImportReport>;
  upgradeStoreEntries(): Promise<StoreEntry[]>;
  upgradeStoreRecord(entries: StoreEntry[]): Promise<void>;
}

/** The name of a Rust error. Its text and everything else about it stay out of logs. */
export function storeErrorName(error: unknown): string {
  const tag = (error as { tag?: unknown } | null)?.tag;
  return typeof tag === "string" ? tag : "Unknown";
}
