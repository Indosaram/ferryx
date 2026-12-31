import { useEffect, useMemo, useState } from "react";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";

import {
  browserImportTypeLabel,
  cancelBrowserImport,
  describeBrowserImportResult,
  importPasswordFile,
  listBrowserImportSources,
  PASSWORD_FILE_FORMATS,
  runBrowserImport,
  type BrowserImportSource,
  type BrowserImportType,
  type BrowserImportTypeResult,
  type PasswordFileFormat,
} from "../../lib/browserImport";
import { errorDetail, plainError, userFacingError, type PlainError } from "../../lib/userFacingError";
import { localized, tr } from "../../mail/app/i18n/language";
import { Button } from "../ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "../ui/dialog";
import { ErrorNote } from "../ui/ErrorNote";

type Profile = { id: string; name: string };

type Props = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** Ferryx profiles that keep data (private is excluded by the caller). */
  profiles: Profile[];
  defaultProfileId: string;
};

const PASSWORD_FILE_SOURCE = "password-file";
const selectClass =
  "h-8 w-full rounded-md border border-border bg-background px-2 text-[13px] text-foreground outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-60";

const RUN_ERROR_TEXT: Record<string, string> = localized<Record<string, string>>({
  en: {
    "unknown-source": "That browser is no longer available. Refresh the list and pick it again.",
    "invalid-profile": "Choose a Ferryx profile to import into.",
    "private-profile": "Private browsing keeps nothing. Choose another profile.",
    busy: "Another import is running.",
    "no-data-dir": "Ferryx could not find its data folder.",
  },
  ko: {
    "unknown-source": "해당 브라우저를 더 이상 찾을 수 없습니다. 목록을 새로 고친 뒤 다시 선택하세요.",
    "invalid-profile": "가져올 대상 Ferryx 프로필을 선택하세요.",
    "private-profile": "시크릿 브라우징에는 데이터를 저장할 수 없습니다. 다른 프로필을 선택하세요.",
    busy: "다른 가져오기 작업이 실행 중입니다.",
    "no-data-dir": "Ferryx 데이터 폴더를 찾지 못했습니다.",
  },
});

const KNOWN_TYPE_ERROR_CODES = new Set([
  "not-found",
  "permission-denied",
  "locked",
  "key-unavailable",
  "parse",
  "io",
  "cancelled",
  "no-destination",
  "unsupported",
  "no-file",
  "sink-failed",
  "store-failed",
  "vault-unavailable",
  "cleanup-failed",
]);

function importError(error: unknown, lead: string): PlainError {
  if (error && typeof error === "object") {
    const details = (error as { details?: { reason?: unknown } }).details;
    const reason = typeof details?.reason === "string" ? details.reason : null;
    const known = reason ? RUN_ERROR_TEXT[reason] : undefined;
    if (known) return { text: known, detail: errorDetail(error) };
  }
  return plainError(error, lead);
}

function renderImportResultLine(result: BrowserImportTypeResult): string {
  if (result.error && !KNOWN_TYPE_ERROR_CODES.has(result.error.code)) {
    return `${browserImportTypeLabel(result.type)}: ${userFacingError(result.error)}`;
  }
  return describeBrowserImportResult(result);
}

export function ImportBrowserDataDialog({ open, onOpenChange, profiles, defaultProfileId }: Props) {
  const [sources, setSources] = useState<BrowserImportSource[] | null>(null);
  const [loadError, setLoadError] = useState<PlainError | null>(null);
  const [sourceId, setSourceId] = useState("");
  const [profileId, setProfileId] = useState(defaultProfileId);
  const [types, setTypes] = useState<ReadonlySet<BrowserImportType>>(new Set());
  const [passwordFormat, setPasswordFormat] = useState<PasswordFileFormat>("onePasswordPux");
  const [passwordFile, setPasswordFile] = useState<string | null>(null);
  const [running, setRunning] = useState(false);
  const [results, setResults] = useState<BrowserImportTypeResult[] | null>(null);
  const [runError, setRunError] = useState<PlainError | null>(null);

  useEffect(() => {
    if (!open) return;
    let live = true;
    setSources(null);
    setLoadError(null);
    setResults(null);
    setRunError(null);
    listBrowserImportSources().then(
      (found) => {
        if (!live) return;
        setSources(found);
        setSourceId((current) => current || (found[0]?.id ?? PASSWORD_FILE_SOURCE));
      },
      (error: unknown) => {
        if (!live) return;
        setSources([]);
        setSourceId(PASSWORD_FILE_SOURCE);
        setLoadError(importError(error, tr("Couldn't find installed browsers.", "설치된 브라우저를 찾지 못했습니다.")));
      },
    );
    return () => {
      live = false;
    };
  }, [open]);

  const source = useMemo(
    () => sources?.find((candidate) => candidate.id === sourceId) ?? null,
    [sources, sourceId],
  );

  // Offer every type the source has, checked by default.
  useEffect(() => {
    setTypes(new Set(source?.types ?? []));
    setPasswordFile(null);
  }, [source]);

  // Results describe the last import; a new source, profile, format or file starts a new one.
  useEffect(() => {
    setResults(null);
    setRunError(null);
  }, [sourceId, profileId, passwordFormat, passwordFile]);

  const fromPasswordFile = sourceId === PASSWORD_FILE_SOURCE;
  const needsPasswordCsv = Boolean(source?.passwordsNeedFile && types.has("passwords"));
  const canRun =
    !running &&
    Boolean(profileId) &&
    (fromPasswordFile ? Boolean(passwordFile) : types.size > 0 && (!needsPasswordCsv || Boolean(passwordFile)));

  const chooseFile = async (extensions: string[]) => {
    const picked = await openFileDialog({ multiple: false, filters: [{ name: "Password export", extensions }] });
    if (typeof picked === "string") setPasswordFile(picked);
  };

  const toggle = (type: BrowserImportType) => {
    setTypes((current) => {
      const next = new Set(current);
      if (next.has(type)) next.delete(type);
      else next.add(type);
      return next;
    });
  };

  const run = async () => {
    setRunning(true);
    setResults(null);
    setRunError(null);
    try {
      if (fromPasswordFile) {
        if (!passwordFile) return;
        setResults([await importPasswordFile({ format: passwordFormat, path: passwordFile, profileId })]);
      } else {
        const report = await runBrowserImport({
          sourceId,
          profileId,
          types: [...types],
          ...(needsPasswordCsv && passwordFile ? { passwordCsvPath: passwordFile } : {}),
        });
        setResults(report.results);
      }
    } catch (error) {
      setRunError(importError(error, tr("Couldn't import browser data.", "브라우저 데이터를 가져오지 못했습니다.")));
    } finally {
      setRunning(false);
    }
  };

  const formatEntry = PASSWORD_FILE_FORMATS.find((entry) => entry.format === passwordFormat);

  return (
    <Dialog open={open} onOpenChange={(next) => (!running ? onOpenChange(next) : undefined)}>
      <DialogContent closeDisabled={running} aria-describedby="import-browser-data-description">
        {/* Enter/exit motion comes from the shared DialogContent recipe (data-[state] animate-in/animate-out, motion-reduce guarded). */}
        <DialogTitle>Import browser data</DialogTitle>
        <DialogDescription id="import-browser-data-description">
          Bring bookmarks, history, cookies and passwords from another browser or a password manager.
        </DialogDescription>

        <div className="grid gap-3">
          <label className="grid gap-1 text-[13px]">
            <span className="text-muted-foreground">Import from</span>
            <select
              aria-label="Import from"
              className={selectClass}
              value={sourceId}
              disabled={running || sources === null}
              onChange={(event) => setSourceId(event.target.value)}
            >
              {sources === null ? <option value="">Looking for browsers…</option> : null}
              {sources?.map((candidate) => (
                <option key={candidate.id} value={candidate.id}>
                  {candidate.name}
                </option>
              ))}
              <option value={PASSWORD_FILE_SOURCE}>Password manager export file</option>
            </select>
          </label>
          {loadError ? (
            <ErrorNote error={loadError} className="text-[13px]" />
          ) : null}
          {sources !== null && sources.length === 0 && !loadError ? (
            <div className="text-[13px] text-muted-foreground">No other browsers were found on this computer.</div>
          ) : null}

          <label className="grid gap-1 text-[13px]">
            <span className="text-muted-foreground">Into Ferryx profile</span>
            <select
              aria-label="Into Ferryx profile"
              className={selectClass}
              value={profileId}
              disabled={running}
              onChange={(event) => setProfileId(event.target.value)}
            >
              {profiles.map((profile) => (
                <option key={profile.id} value={profile.id}>
                  {profile.name}
                </option>
              ))}
            </select>
          </label>

          {fromPasswordFile ? (
            <div className="grid gap-2">
              <label className="grid gap-1 text-[13px]">
                <span className="text-muted-foreground">File format</span>
                <select
                  aria-label="File format"
                  className={selectClass}
                  value={passwordFormat}
                  disabled={running}
                  onChange={(event) => {
                    setPasswordFormat(event.target.value as PasswordFileFormat);
                    setPasswordFile(null);
                  }}
                >
                  {PASSWORD_FILE_FORMATS.map((entry) => (
                    <option key={entry.format} value={entry.format}>
                      {entry.label}
                    </option>
                  ))}
                </select>
              </label>
              <FilePicker
                file={passwordFile}
                disabled={running}
                onChoose={() => void chooseFile(formatEntry?.extensions ?? ["csv"])}
              />
            </div>
          ) : source ? (
            <fieldset className="grid gap-1.5" disabled={running}>
              <legend className="mb-1 text-[13px] text-muted-foreground">Data</legend>
              {source.types.map((type) => (
                <label key={type} className="flex items-center gap-2 text-[13px]">
                  <input type="checkbox" checked={types.has(type)} onChange={() => toggle(type)} />
                  {browserImportTypeLabel(type)}
                </label>
              ))}
              {source.requiresFullDiskAccess ? (
                <div className="text-[13px] text-muted-foreground">
                  macOS asks for Full Disk Access before Ferryx can read {source.name}.
                </div>
              ) : null}
              {needsPasswordCsv ? (
                <div className="grid gap-1">
                  <div className="text-[13px] text-muted-foreground">
                    {source.name} passwords: export them to a CSV file first (File › Export › Passwords).
                  </div>
                  <FilePicker file={passwordFile} disabled={running} onChoose={() => void chooseFile(["csv"])} />
                </div>
              ) : null}
            </fieldset>
          ) : null}
        </div>

        {results ? (
          <ul aria-label="Import results" className="grid gap-1 text-[13px]">
            {results.map((result) => (
              <li key={result.type} className={result.error ? "text-destructive" : "text-foreground"}>
                {renderImportResultLine(result)}
                {result.notes.map((note) => (
                  <div key={note} className="text-[13px] text-muted-foreground">
                    {note}
                  </div>
                ))}
              </li>
            ))}
          </ul>
        ) : null}
        {runError ? (
          <ErrorNote error={runError} className="text-[13px]" />
        ) : null}

        <div className="flex justify-end gap-2">
          {running && !fromPasswordFile ? (
            <Button type="button" variant="outline" size="sm" onClick={() => void cancelBrowserImport()}>
              Stop
            </Button>
          ) : (
            <Button type="button" variant="outline" size="sm" onClick={() => onOpenChange(false)}>
              {results ? "Done" : "Cancel"}
            </Button>
          )}
          <Button type="button" size="sm" disabled={!canRun} onClick={() => void run()}>
            {running ? "Importing…" : "Import"}
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  );
}

function FilePicker({ file, disabled, onChoose }: { file: string | null; disabled: boolean; onChoose: () => void }) {
  return (
    <div className="flex items-center gap-2">
      <Button type="button" variant="outline" size="sm" disabled={disabled} onClick={onChoose}>
        Choose file…
      </Button>
      <span className="min-w-0 truncate font-mono text-[13px] text-muted-foreground">{file ?? "No file chosen"}</span>
    </div>
  );
}
