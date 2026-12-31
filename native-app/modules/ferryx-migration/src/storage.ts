import type { StoreEntry, UpgradeStore } from "./store";

/**
 * The stored values of this app under the names the previous app gave them, so that going back to it
 * finds them. Reads come from memory; a change is durable once its promise resolves.
 */
export class UpgradeStorage {
  private readonly values = new Map<string, string>();
  private last: Promise<void> = Promise.resolve();
  private readonly store: Pick<UpgradeStore, "upgradeStoreRecord">;

  constructor(store: Pick<UpgradeStore, "upgradeStoreRecord">, entries: StoreEntry[]) {
    this.store = store;
    for (const { key, value } of entries) if (value !== undefined) this.values.set(key, value);
  }

  get(key: string): string | null {
    return this.values.get(key) ?? null;
  }

  /**
   * Records changes together, all or none; `null` removes a key. Signing out is removing the account
   * token: the store then removes the rest of the account itself, so read the entries again.
   */
  set(changes: Readonly<Record<string, string | null>>): Promise<void> {
    const entries = Object.entries(changes).map(([key, value]) => ({ key, value: value ?? undefined }));
    for (const { key, value } of entries) {
      if (value === undefined) this.values.delete(key);
      else this.values.set(key, value);
    }
    // In the order they were made, also after one that failed.
    const written = this.last.catch(() => undefined).then(() => this.store.upgradeStoreRecord(entries));
    this.last = written;
    return written;
  }
}
