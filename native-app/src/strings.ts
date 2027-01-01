import type { MigrationChoice } from "../modules/ferryx-migration/src/migrate";
import type { StartNotice } from "./start/startPhone";

const ATTACH_KEY_DATABASE = "idb:ferryx.account/";
/** The databases of the previous app, as its user knows them. */
const PARTS: Readonly<Record<string, string>> = {
  [ATTACH_KEY_DATABASE]: "the key your computers know this phone by",
  "idb:ferryx.themeBackgrounds/": "theme pictures",
};

function lostParts({ missing, pictures }: { missing: string[]; pictures: string[] }): string {
  const named = missing.map((part) => PARTS[part] ?? "some data");
  if (pictures.length > 0) named.push(`the theme picture${pictures.length > 1 ? "s" : ""} ${pictures.join(", ")}`);
  return named.join(" and ");
}

const notices: Readonly<Record<StartNotice, string>> = {
  signInAgain:
    "Ferryx was rebuilt, and your sign-in could not be carried over. Sign in again to get your computers back. Mail on this phone is still here.",
  oldDataUnread: "Your data from the previous version of Ferryx could not be read in full.",
  newerVersion: "A newer version of Ferryx was used on this phone. Update Ferryx to go on. Nothing was changed.",
  locked: "Your saved sign-in is locked. Unlock the phone, then open Ferryx again.",
  storageFailed: "Ferryx could not read its saved data. Free up some space, then try again.",
  background: "Open Ferryx to finish the update.",
  noAnswer: "Getting your Ferryx data ready takes longer than it should. Wait a little longer with Try again, or close Ferryx and open it again.",
};

/** The button for a choice and what is lost by pressing it. */
function choice(way: MigrationChoice): { label: string; loses: string } {
  const lost = "missing" in way ? lostParts(way) : "";
  const pairing = "missing" in way && way.missing.includes(ATTACH_KEY_DATABASE) ? " You have to pair your computers again." : "";
  switch (way.kind) {
    case "copy":
      return {
        label: `Continue with the copy from ${way.savedAt.toLocaleString()}`,
        loses: "Later changes are lost. Messages that were waiting come back as drafts.",
      };
    case "without":
      return { label: `Continue without ${lost}`, loses: `Everything else is kept.${pairing}` };
    case "older":
      return {
        label: "Continue with the older data on this phone",
        loses:
          "Later changes are lost, and you may have to sign in again. Messages that were waiting come back as drafts." +
          (lost ? ` Also missing: ${lost}.${pairing}` : ""),
      };
    case "fresh":
      return { label: "Sign in fresh", loses: "Drafts, settings and paired computers of this phone are lost. Mail stays." };
  }
}

/** What the app says to people, in one place. Screens take their sentences from here. */
export const strings = {
  connectionsUnavailable: (reason: string) => `Connections are unavailable in this app. (${reason})`,
  /** Taking over the previous app's data, see modules/ferryx-migration. */
  migration: {
    notices,
    retry: "Try again",
    cancel: "Cancel",
    choice,
    loading: "Getting your Ferryx data ready",
    machineKeysPending: "Some security keys of your computers could not be saved yet. Ferryx tries again the next time it opens.",
    keyMissing: "The key your computers know this phone by could not be read or saved, so Ferryx does not connect yet. It tries again the next time it opens.",
  },
};
