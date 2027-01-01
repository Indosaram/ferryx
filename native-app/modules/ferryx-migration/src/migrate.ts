import type { ReadOldOrigin } from "./oldOrigin";
import { UpgradeStorage } from "./storage";
import { storeErrorName, type ImportReport, type StoreEntry, type UpgradeStore } from "./store";

export type MigrationNotice =
  | "signInAgain" | "olderChangesWait" | "olderChangesLost" | "newerVersion" | "locked" | "storageFailed";

/** What the user reads. The mail of the phone is in its own database and is not touched here. */
export const MIGRATION_NOTICES: Readonly<Record<MigrationNotice, string>> = {
  signInAgain:
    "Ferryx was rebuilt, and your sign-in could not be carried over. Sign in again to get your computers back. Mail on this phone is still here.",
  olderChangesWait:
    "The last changes you made before this update could not be read yet. Ferryx tries again the next time you open it.",
  olderChangesLost:
    "The last changes you made before this update could not be read. Check your drafts and settings.",
  newerVersion:
    "A newer version of Ferryx was used on this phone. Update Ferryx to go on. Nothing was changed.",
  locked: "Your saved sign-in is locked. Unlock the phone, then open Ferryx again.",
  storageFailed: "Ferryx could not read its saved data. Free up some space, then open Ferryx again.",
};

export type Migration =
  | {
      state: "ready";
      storage: UpgradeStorage;
      /**
       * "unconfirmed": the previous app may have ended this session, and its storage could not be
       * read. Ask the server whether the token is valid before showing or using the account, and
       * sign out when it is not.
       */
      session: "none" | "confirmed" | "unconfirmed";
      /** Machine keys of the previous app that could not be saved yet; connecting can be refused. */
      machineKeysPending: boolean;
      notice: MigrationNotice | null;
    }
  /** Nothing was changed; the app must not write its own values, and can try again. */
  | { state: "blocked"; notice: MigrationNotice };

/**
 * Runs at every start, before anything reads a stored value. The first start takes over the previous
 * app's data: from the copy it kept, or, when it never made one, from its web storage. When that
 * cannot be read, the app starts all the same and the next starts try again; the store counts them
 * and ends the attempts. What the user changes meanwhile is newer than what a later attempt finds.
 */
export async function migrate(store: UpgradeStore, readOldOrigin: ReadOldOrigin): Promise<Migration> {
  try {
    const opened = await store.upgradeStoreOpen();
    const webUnread = opened.needsWebExport && !(await importWeb(store, readOldOrigin));
    const report = await store.upgradeStoreFinishImport(webUnread);
    const entries: StoreEntry[] = await store.upgradeStoreEntries();
    return {
      state: "ready",
      storage: new UpgradeStorage(store, entries),
      session: !report.signedIn ? "none" : webUnread ? "unconfirmed" : "confirmed",
      machineKeysPending: report.pinsPending,
      notice: noticeOf(report, opened.unreadable),
    };
  } catch (error) {
    const name = storeErrorName(error);
    console.warn("The previous app's data was not taken over", name);
    return { state: "blocked", notice: BLOCKED[name] ?? "storageFailed" };
  }
}

function noticeOf({ signedIn, webWaiting, webGivenUp }: ImportReport, unreadable: boolean): MigrationNotice | null {
  if (!webWaiting && !webGivenUp && !unreadable) return null;
  if (!signedIn) return "signInAgain";
  if (webWaiting) return "olderChangesWait";
  return webGivenUp ? "olderChangesLost" : null;
}

const BLOCKED: Readonly<Record<string, MigrationNotice>> = {
  NewerFormat: "newerVersion",
  KeyUnavailable: "locked",
};

/** False when the old storage could not be read in full. An error of our own store is thrown instead. */
async function importWeb(store: UpgradeStore, readOldOrigin: ReadOldOrigin): Promise<boolean> {
  let old;
  try {
    old = await readOldOrigin({ rules: store.upgradeStoreRules() });
  } catch {
    // The error can name a page or a value.
    console.warn("The previous app's web storage could not be read");
    return false;
  }
  const values = new Map(old.entries.map(({ key, value }) => [key, value]));
  const wanted = await store.upgradeStoreImportWeb({
    cursor: old.cursor ?? undefined, session: old.session ?? undefined, held: undefined, entries: old.entries,
  });
  for (const key of wanted) {
    const value = values.get(key);
    try {
      const { data } = await readOldOrigin({ background: key });
      if (data !== null && value !== undefined) await store.upgradeStoreImportWebBlob(key, value, data);
    } catch {
      // A theme then shows without its picture, which is no reason to stop.
      console.warn("A theme background of the previous app could not be read");
    }
  }
  return old.unread.length === 0;
}
