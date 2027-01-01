import { AppState } from "react-native";
import type { OldOriginAnswer, ReadOldOrigin } from "./oldOrigin";
import { UpgradeStorage } from "./storage";
import { storeErrorName, type StoreEntry, type TakeOverPlan, type UpgradeStore, type WebSnapshot } from "./store";

export type MigrationNotice = "signInAgain" | "oldDataUnread" | "newerVersion" | "locked" | "storageFailed" | "background";

/** What the user reads. The mail of the phone is in its own database and is not touched here. */
export const MIGRATION_NOTICES: Readonly<Record<MigrationNotice, string>> = {
  signInAgain:
    "Ferryx was rebuilt, and your sign-in could not be carried over. Sign in again to get your computers back. Mail on this phone is still here.",
  oldDataUnread: "Your data from the previous version of Ferryx could not be read in full.",
  newerVersion: "A newer version of Ferryx was used on this phone. Update Ferryx to go on. Nothing was changed.",
  locked: "Your saved sign-in is locked. Unlock the phone, then open Ferryx again.",
  storageFailed: "Ferryx could not read its saved data. Free up some space, then try again.",
  background: "Open Ferryx to finish the update.",
};

/** A way on without some of the data. Nothing is merged later, whatever the user picks. */
export type MigrationChoice =
  | { kind: "copy"; savedAt: Date }
  /** Databases that could not be read and have no copy, by the start of their keys. */
  | { kind: "without"; missing: string[] }
  | { kind: "older" }
  | { kind: "fresh" };

const PARTS: Readonly<Record<string, string>> = {
  "idb:ferryx.account/": "the key your computers know this phone by",
  "idb:ferryx.themeBackgrounds/": "theme pictures",
};

/** The button and what is lost by pressing it. */
export function describeChoice(choice: MigrationChoice): { label: string; explain: string } {
  switch (choice.kind) {
    case "copy":
      return {
        label: `Continue with the copy from ${choice.savedAt.toLocaleString()}`,
        explain: "Later changes are lost. Messages that were waiting come back as drafts.",
      };
    case "without": {
      const parts = choice.missing.map((part) => PARTS[part] ?? "some data").join(" and ");
      const pairing = choice.missing.includes("idb:ferryx.account/") ? " You have to pair your computers again." : "";
      return { label: `Continue without ${parts}`, explain: `Everything else is kept.${pairing}` };
    }
    case "older":
      return {
        label: "Continue with the older data on this phone",
        explain: "Later changes are lost, and you may have to sign in again. Messages that were waiting come back as drafts.",
      };
    case "fresh":
      return { label: "Sign in fresh", explain: "Drafts, settings and paired computers of this phone are lost. Mail stays." };
  }
}

export type Migration =
  | {
      state: "ready";
      storage: UpgradeStorage;
      /** Machine keys of the previous app that could not be saved yet; connecting can be refused. */
      machineKeysPending: boolean;
      notice: "signInAgain" | null;
    }
  /**
   * The previous app still owns the data, and nothing was changed. Write nothing. Offer a new try,
   * which is this call again, and the choices, which go into that call.
   */
  | { state: "blocked"; notice: MigrationNotice; choices: MigrationChoice[] };

/**
 * Runs at every start, before anything reads a stored value. The first start takes over all of the
 * previous app's data, once and whole; from then on it is this app's, until the user goes back.
 */
export async function migrate(
  store: UpgradeStore,
  readOldOrigin: ReadOldOrigin,
  choice?: MigrationChoice,
): Promise<Migration> {
  try {
    const opened = await store.upgradeStoreOpen();
    if (!opened.ready) {
      // A push can start the app. Nobody could answer a question then.
      if (AppState.currentState === "background") return blocked("background");
      const savedAt = opened.copySavedAt === undefined ? null : new Date(Number(opened.copySavedAt));
      const choices = await takeOver(store, readOldOrigin, { ...opened, savedAt }, choice);
      if (choices) return blocked("oldDataUnread", choices);
    }
    const machineKeysPending = await store.upgradeStoreAddPins().then(({ pending }) => pending, (error: unknown) => {
      console.warn("The machine keys were not added", storeErrorName(error));
      return true;
    });
    const entries: StoreEntry[] = await store.upgradeStoreEntries();
    return {
      state: "ready",
      storage: new UpgradeStorage(store, entries),
      machineKeysPending,
      notice: opened.ready && opened.unreadable ? "signInAgain" : null,
    };
  } catch (error) {
    const name = storeErrorName(error);
    console.warn("The previous app's data was not taken over", name);
    if (name === "NewerFormat") {
      if (choice?.kind === "fresh") return startFresh(store);
      return blocked("newerVersion", [{ kind: "fresh" }]);
    }
    return blocked(name === "KeyUnavailable" ? "locked" : "storageFailed");
  }
}

function blocked(notice: MigrationNotice, choices: MigrationChoice[] = []): Migration {
  return { state: "blocked", notice, choices };
}

async function startFresh(store: UpgradeStore): Promise<Migration> {
  try {
    await store.upgradeStoreTakeOver(undefined, store.TakeOverChoice.Fresh);
    return { state: "ready", storage: new UpgradeStorage(store, []), machineKeysPending: false, notice: null };
  } catch (error) {
    console.warn("The saved data could not be set aside", storeErrorName(error));
    return blocked("newerVersion", [{ kind: "fresh" }]);
  }
}

/** Returns what the user can choose from when it did not take the data over. */
async function takeOver(
  store: UpgradeStore,
  readOldOrigin: ReadOldOrigin,
  opened: { oldStorage: boolean; unreadable: boolean; savedAt: Date | null },
  choice: MigrationChoice | undefined,
): Promise<MigrationChoice[] | null> {
  const { Nothing, Copy, WithoutMissing, Fresh } = store.TakeOverChoice;
  if (choice?.kind === "fresh" || choice?.kind === "copy") {
    await store.upgradeStoreTakeOver(undefined, choice.kind === "fresh" ? Fresh : Copy);
    return null;
  }
  const choices: MigrationChoice[] = opened.savedAt ? [{ kind: "copy", savedAt: opened.savedAt }] : [];
  let snapshot: WebSnapshot | undefined = { id: undefined, edit: 0n, entries: [], unread: [] };
  // Without old storage, a store and a doubt, this is a new phone.
  if (opened.oldStorage || opened.savedAt || opened.unreadable) {
    snapshot = await readOldOrigin({ rules: store.upgradeStoreRules() }).then(snapshotOf, () => undefined);
    // The error can name a page or a value.
    if (!snapshot) console.warn("The previous app's web storage could not be read");
  }
  if (!snapshot && !opened.savedAt) return [{ kind: "fresh" }];

  let plan = await store.upgradeStorePlanTakeOver(snapshot);
  for (const key of plan.wantedBlobs) {
    const value = snapshot?.entries.find((entry) => entry.key === key)?.value;
    const data = await readOldOrigin({ background: key }).then((answer) => answer.data, () => null);
    if (value !== undefined && data !== null) await store.upgradeStoreStageBlob(key, value, data);
    else if (snapshot) {
      // A theme then shows without its picture, which is no reason to stop.
      console.warn("A theme picture of the previous app could not be read");
      snapshot = { ...snapshot, entries: snapshot.entries.filter((entry) => entry.key !== key) };
    }
  }
  if (plan.wantedBlobs.length > 0) plan = await store.upgradeStorePlanTakeOver(snapshot);
  const known = accepts(choice, plan, snapshot !== undefined);
  if (known || (!plan.mayBeOld && plan.missing.length === 0)) {
    await store.upgradeStoreTakeOver(snapshot, known ? WithoutMissing : Nothing);
    return null;
  }
  if (snapshot && plan.mayBeOld) choices.push({ kind: "older" });
  else if (snapshot) choices.push({ kind: "without", missing: plan.missing });
  return [...choices, { kind: "fresh" }];
}

/** Whether the user agreed to just this, and not to something that was found only now. */
function accepts(choice: MigrationChoice | undefined, plan: TakeOverPlan, readable: boolean): boolean {
  if (!readable) return false;
  if (choice?.kind === "older") return plan.mayBeOld;
  if (choice?.kind !== "without" || plan.mayBeOld) return false;
  return plan.missing.every((part) => choice.missing.includes(part));
}

function snapshotOf({ mark, entries, unread }: OldOriginAnswer): WebSnapshot {
  const [, id, edit] = /^([^:]+):(\d+)$/.exec(mark ?? "") ?? [];
  return { id, edit: BigInt(edit ?? 0), entries, unread };
}
