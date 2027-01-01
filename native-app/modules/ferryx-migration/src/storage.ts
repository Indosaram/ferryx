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

  keys(prefix: string): string[] {
    return [...this.values.keys()].filter((key) => key.startsWith(prefix));
  }

  /**
   * Records changes together, all or none; `null` removes a key. When that fails, the values are as
   * they were: a change that is not stored must not look as if it were. `PhoneData.signOut` is the way to sign
   * out: removing the account token alone makes the store remove more than this map knows.
   */
  set(changes: Readonly<Record<string, string | null>>): Promise<void> {
    const entries = Object.entries(changes).map(([key, value]) => ({ key, value: value ?? undefined }));
    const before = entries.map(({ key }) => ({ key, value: this.values.get(key) }));
    this.show(entries);
    // In the order they were made, also after one that failed.
    const written = this.last.catch(() => undefined).then(() => this.store.upgradeStoreRecord(entries));
    this.last = written;
    return written.catch((error: unknown) => {
      // A later change to the same key stays.
      this.show(before.filter((_, index) => this.values.get(entries[index]!.key) === entries[index]!.value));
      throw error;
    });
  }

  private show(entries: StoreEntry[]): void {
    for (const { key, value } of entries) {
      if (value === undefined) this.values.delete(key);
      else this.values.set(key, value);
    }
  }
}
