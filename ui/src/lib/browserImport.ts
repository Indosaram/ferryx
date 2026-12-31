import { invoke } from "@tauri-apps/api/core";

import { localized, tr } from "../mail/app/i18n/language";

/** Data a browser import can bring over. */
export type BrowserImportType = "bookmarks" | "history" | "cookies" | "passwords";

export const BROWSER_IMPORT_TYPES: readonly BrowserImportType[] = [
  "bookmarks",
  "history",
  "cookies",
  "passwords",
];

/** A browser profile found on this machine (`cmd_browser_import_sources`). */
export type BrowserImportSource = {
  id: string;
  browser: string;
  name: string;
  types: BrowserImportType[];
  requiresFullDiskAccess: boolean;
  /** Passwords come from a CSV the user exports (Safari). */
  passwordsNeedFile: boolean;
};

export type BrowserImportTypeResult = {
  type: BrowserImportType;
  /** Records the Ferryx store kept (bookmarks, history and passwords) or cookies applied. */
  imported: number;
  /** Records Ferryx already had; absent from older hosts. */
  duplicates?: number;
  /** Passwords not imported because Ferryx already saved a different one; absent from older hosts. */
  conflicts?: number;
  skipped: number;
  notes: string[];
  error: { code: string; message: string } | null;
};

export type BrowserImportReport = { results: BrowserImportTypeResult[] };

export type PasswordFileFormat =
  | "onePasswordCsv"
  | "onePasswordPux"
  | "bitwardenCsv"
  | "bitwardenOrganizationCsv"
  | "bitwardenJson"
  | "applePasswordsCsv"
  | "keepassxcCsv"
  | "keepassCsv";

export const PASSWORD_FILE_FORMATS: ReadonlyArray<{
  format: PasswordFileFormat;
  label: string;
  extensions: string[];
}> = [
  { format: "onePasswordPux", label: "1Password (.1pux)", extensions: ["1pux"] },
  { format: "onePasswordCsv", label: "1Password CSV", extensions: ["csv"] },
  { format: "bitwardenJson", label: "Bitwarden JSON", extensions: ["json"] },
  { format: "bitwardenCsv", label: "Bitwarden CSV", extensions: ["csv"] },
  { format: "bitwardenOrganizationCsv", label: "Bitwarden organization CSV", extensions: ["csv"] },
  { format: "applePasswordsCsv", label: "Apple Passwords / Safari CSV", extensions: ["csv"] },
  { format: "keepassxcCsv", label: "KeePassXC CSV", extensions: ["csv"] },
  { format: "keepassCsv", label: "KeePass CSV", extensions: ["csv"] },
];

export function listBrowserImportSources(): Promise<BrowserImportSource[]> {
  return invoke<BrowserImportSource[]>("cmd_browser_import_sources");
}

export function runBrowserImport(request: {
  sourceId: string;
  profileId: string;
  types: BrowserImportType[];
  passwordCsvPath?: string;
}): Promise<BrowserImportReport> {
  return invoke<BrowserImportReport>("cmd_browser_import_run", { request });
}

export function cancelBrowserImport(): Promise<boolean> {
  return invoke<boolean>("cmd_browser_import_cancel");
}

export function importPasswordFile(request: {
  format: PasswordFileFormat;
  path: string;
  profileId: string;
}): Promise<BrowserImportTypeResult> {
  return invoke<BrowserImportTypeResult>("cmd_browser_import_password_file", { request });
}

const TYPE_LABELS: Record<BrowserImportType, string> = localized<Record<BrowserImportType, string>>({
  en: {
    bookmarks: "Bookmarks",
    history: "History",
    cookies: "Cookies",
    passwords: "Passwords",
  },
  ko: {
    bookmarks: "북마크",
    history: "방문 기록",
    cookies: "쿠키",
    passwords: "비밀번호",
  },
});

export function browserImportTypeLabel(type: BrowserImportType): string {
  return TYPE_LABELS[type];
}

const TYPE_ERROR_MESSAGES: Record<string, string> = localized<Record<string, string>>({
  en: {
    "not-found": "Nothing to import was found in this profile.",
    "permission-denied": "Ferryx was not allowed to read this data. On macOS, grant Full Disk Access in System Settings.",
    locked: "The browser is using this data. Quit the browser and try again.",
    "key-unavailable": "The browser's encryption key was not available (Keychain or keyring access was denied).",
    parse: "The data could not be read.",
    io: "Reading the data failed.",
    cancelled: "Cancelled.",
    "no-destination": "Open a tab in this profile, then import again.",
    unsupported: "This browser does not offer this data.",
    "no-file": "Choose the passwords file exported from the browser.",
    "sink-failed": "Ferryx could not save the imported data.",
    "store-failed": "Ferryx could not save the imported data.",
    "vault-unavailable": "The password vault is unavailable, so no passwords were saved.",
    "cleanup-failed": "The import finished, but Ferryx could not delete its temporary file.",
  },
  ko: {
    "not-found": "이 프로필에서 가져올 데이터를 찾지 못했습니다.",
    "permission-denied": "Ferryx가 이 데이터를 읽을 권한이 없습니다. macOS 시스템 설정에서 전체 디스크 접근 권한을 허용하세요.",
    locked: "브라우저가 이 데이터를 사용 중입니다. 브라우저를 종료한 뒤 다시 시도하세요.",
    "key-unavailable": "브라우저의 암호화 키를 사용할 수 없습니다(키체인 또는 키링 접근이 거부됨).",
    parse: "데이터를 읽지 못했습니다.",
    io: "데이터를 읽는 데 실패했습니다.",
    cancelled: "취소되었습니다.",
    "no-destination": "이 프로필에서 탭을 연 뒤 다시 가져오세요.",
    unsupported: "이 브라우저는 해당 데이터를 제공하지 않습니다.",
    "no-file": "브라우저에서 내보낸 비밀번호 파일을 선택하세요.",
    "sink-failed": "가져온 데이터를 저장하지 못했습니다.",
    "store-failed": "가져온 데이터를 저장하지 못했습니다.",
    "vault-unavailable": "비밀번호 보관함을 사용할 수 없어 비밀번호가 저장되지 않았습니다.",
    "cleanup-failed": "가져오기는 완료되었지만 임시 파일을 삭제하지 못했습니다.",
  },
});

/** One line per type: counts, or the reason the type failed. */
export function describeBrowserImportResult(result: BrowserImportTypeResult): string {
  const label = browserImportTypeLabel(result.type);
  if (result.error) {
    const reason =
      TYPE_ERROR_MESSAGES[result.error.code] ??
      tr("Couldn't import this data.", "이 데이터를 가져오지 못했습니다.");
    return `${label}: ${reason}`;
  }
  const duplicates = result.duplicates ? `, ${result.duplicates} already in Ferryx` : "";
  const conflicts = result.conflicts
    ? `, ${result.conflicts} ${result.conflicts === 1 ? "login" : "logins"} kept because Ferryx already has a different password`
    : "";
  const skipped = result.skipped > 0 ? `, ${result.skipped} skipped` : "";
  return `${label}: ${result.imported} imported${duplicates}${conflicts}${skipped}`;
}

const RUN_ERROR_MESSAGES: Record<string, string> = localized<Record<string, string>>({
  en: {
    "unknown-source": "That browser is no longer available. Refresh the list and pick it again.",
    "invalid-profile": "Choose a Ferryx profile to import into.",
    "private-profile": "Private browsing keeps nothing. Choose another profile.",
    busy: "Another import is running.",
    "no-data-dir": "Ferryx could not find its data folder.",
  },
  ko: {
    "unknown-source": "해당 브라우저를 더 이상 사용할 수 없습니다. 목록을 새로 고친 뒤 다시 선택하세요.",
    "invalid-profile": "가져올 대상 Ferryx 프로필을 선택하세요.",
    "private-profile": "프라이빗 브라우징은 데이터를 저장하지 않습니다. 다른 프로필을 선택하세요.",
    busy: "다른 가져오기 작업이 진행 중입니다.",
    "no-data-dir": "Ferryx 데이터 폴더를 찾지 못했습니다.",
  },
});

/** The message for a whole-command failure (`BROWSER_IMPORT_FAILED` + `details.reason`). */
export function formatBrowserImportError(error: unknown): string {
  if (error && typeof error === "object") {
    const record = error as { details?: { reason?: unknown } };
    const reason = typeof record.details?.reason === "string" ? record.details.reason : null;
    if (reason && RUN_ERROR_MESSAGES[reason]) return RUN_ERROR_MESSAGES[reason];
  }
  return tr("Import failed.", "가져오기에 실패했습니다.");
}
