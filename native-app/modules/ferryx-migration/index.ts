// Takes over the data of the app this one replaces: account, machine keys, drafts, preferences and
// themes. The store and its rules are in crates/ferryx-mobile-ffi/src/upgrade_store.
export { migrate, type Migration, type MigrationChoice, type MigrationNotice } from "./src/migrate";
export {
  type AccountSession, type ChatTexts, type Draft, type DraftTarget, type LastTarget, type PairedComputer, type PendingSignIn, PhoneData, type PhoneDataOptions,
  ANNOUNCE_LEVELS, type AnnounceLevel, type Preferences, type SavedHost, TOOL_CALL_VISIBILITIES, type ToolCallVisibility,
} from "./src/phoneData";
export { readOldOrigin } from "./src/oldOrigin";
export { UpgradeStorage } from "./src/storage";
export type { UpgradeStore } from "./src/store";
export { createStoredThemeStorage } from "./src/themeStorage";
