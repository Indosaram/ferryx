import { FILE_LINK_EDITOR_STORAGE_KEY, getMigratedItem } from "./storageKeys";

export type FileLinkEditor = "system" | "vscode" | "cursor" | "zed";

export function parseFileLinkEditor(value: string | null): FileLinkEditor {
  switch (value) {
    case "vscode": case "cursor": case "zed": return value;
    default: return "system";
  }
}

export function loadFileLinkEditor(): FileLinkEditor {
  return parseFileLinkEditor(getMigratedItem(FILE_LINK_EDITOR_STORAGE_KEY));
}

export function saveFileLinkEditor(value: FileLinkEditor): void {
  window.localStorage.setItem(FILE_LINK_EDITOR_STORAGE_KEY, value);
}
