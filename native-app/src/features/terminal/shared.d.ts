import type { TerminalMatch } from "../../../modules/ferryx-terminal";

export function parseInputControlMessage(value: unknown):
  | { readonly type: "inputAck"; readonly inputEpoch: string | number; readonly committedSeq: number }
  | { readonly type: "inputReset" }
  | null;

export type SearchResult = { readonly type: "searchResult"; readonly id: number; readonly matches: readonly TerminalMatch[]; readonly truncated: boolean };
/** Where the search scrolled to. Null: the history no longer has that row. */
export type SearchView = { readonly type: "searchView"; readonly row: number | null; readonly viewportRow: number | null };
export function parseSearchMessage(value: unknown): SearchResult | SearchView | null;

export type CustomKey = { readonly id: string; readonly label: string; readonly sequence: string; readonly chordLabel?: string };
export type KeyPack = { readonly id: string; readonly name: string; readonly builtIn?: boolean; readonly keys: readonly CustomKey[] };
export type DockConfig = { readonly version: 1; readonly activePackId: string; readonly favorites: readonly CustomKey[]; readonly customPacks: readonly KeyPack[] };
export const BUILTIN_AGENT_QA_KEYS: readonly CustomKey[];
export const BUILTIN_KEY_PACKS: readonly KeyPack[];
export const CORE_PACK_ID: string;
export const DEFAULT_MOBILE_KEY_DOCK_CONFIG: DockConfig;
export function loadMobileKeyDockConfig(storage: { getItem(key: string): string | null }): DockConfig;
export function parseKeySequenceInput(input: string): { readonly ok: true; readonly sequence: string; readonly chordLabel: string } | { readonly ok: false; readonly error: string };
export function validateCustomKeyInput(label: string, sequence: string): { readonly ok: true; readonly entry: Omit<CustomKey, "id"> } | { readonly ok: false; readonly error: string };
export function addFavoriteKey(config: DockConfig, entry: Omit<CustomKey, "id">): DockConfig;
export function removeFavoriteKey(config: DockConfig, id: string): DockConfig;
export function reorderFavoriteKey(config: DockConfig, id: string, direction: "up" | "down"): DockConfig;

export type LinkToken =
  | { readonly type: "url"; readonly target: string }
  | { readonly type: "file"; readonly path: string; readonly line?: number; readonly col?: number };
export function charIndexToGridCol(line: string, index: number): number;
export function tokenAtCell(runs: readonly { readonly text: string }[], column: number): LinkToken | null;

/** The text to send for a paste, or "" if nothing of it may be sent. */
export function terminalPaste(text: string, bracketedPaste: boolean): string;
export function quoteRemotePath(path: string, platform: "posix" | "windows"): string;
