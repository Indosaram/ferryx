import type { MigrationChoice, MigrationNotice } from "../modules/ferryx-migration/src/migrate";

/** The databases of the previous app, as its user knows them. */
const PARTS: Readonly<Record<string, string>> = {
  "idb:ferryx.account/": "the key your computers know this phone by",
  "idb:ferryx.themeBackgrounds/": "theme pictures",
};

const notices: Readonly<Record<MigrationNotice, string>> = {
  signInAgain:
    "Ferryx was rebuilt, and your sign-in could not be carried over. Sign in again to get your computers back. Mail on this phone is still here.",
  oldDataUnread: "Your data from the previous version of Ferryx could not be read in full.",
  newerVersion: "A newer version of Ferryx was used on this phone. Update Ferryx to go on. Nothing was changed.",
  locked: "Your saved sign-in is locked. Unlock the phone, then open Ferryx again.",
  storageFailed: "Ferryx could not read its saved data. Free up some space, then try again.",
  background: "Open Ferryx to finish the update.",
};

/** The button for a choice and what is lost by pressing it. */
function choice(way: MigrationChoice): { label: string; loses: string } {
  switch (way.kind) {
    case "copy":
      return {
        label: `Continue with the copy from ${way.savedAt.toLocaleString()}`,
        loses: "Later changes are lost. Messages that were waiting come back as drafts.",
      };
    case "without": {
      const parts = way.missing.map((part) => PARTS[part] ?? "some data").join(" and ");
      const pairing = way.missing.includes("idb:ferryx.account/") ? " You have to pair your computers again." : "";
      return { label: `Continue without ${parts}`, loses: `Everything else is kept.${pairing}` };
    }
    case "older":
      return {
        label: "Continue with the older data on this phone",
        loses: "Later changes are lost, and you may have to sign in again. Messages that were waiting come back as drafts.",
      };
    case "fresh":
      return { label: "Sign in fresh", loses: "Drafts, settings and paired computers of this phone are lost. Mail stays." };
  }
}

/** What the app says to people, in one place. Screens take their sentences from here. */
export const strings = {
  connectionsUnavailable: (reason: string) => `Connections are unavailable in this app. (${reason})`,
  /** Taking over the previous app's data, see modules/ferryx-migration. */
  migration: { notices, retry: "Try again", choice },
};
