import { useMemo, useRef, useState } from "react";
import { FileUp, Image as ImageIcon, Upload, X } from "lucide-react";

import type { ThemeDocumentV1, ThemeValidationError } from "../../lib/themeDocument";
import { RESERVED_THEME_IDS, resolveDocumentRoles, withInstalledThemeId } from "../../lib/themePalettes";
import { pairVsCodeThemes, parseAnyThemeImport } from "../../lib/vscodeThemeImport";
import { getPublishedEnvironmentThemes } from "../../lib/appearanceSettings";
import { isSupportedBackgroundFile, saveThemeBackground } from "../../lib/themeBackgroundStore";
import { toastError } from "../../lib/toastError";
import { tr } from "../../mail/app/i18n/language";
import { Button } from "../ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "../ui/dialog";
import { ErrorNote } from "../ui/ErrorNote";
import { ThemePreviewCircles } from "./ThemePreviewCircles";

export type ThemeImportDialogProps = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  installedThemes: ReadonlyArray<Pick<ThemeDocumentV1, "id" | "name">>;
  onImport: (doc: ThemeDocumentV1) => void;
};

const THEME_ID_MAX_LENGTH = 48;
const THEME_NAME_MAX_LENGTH = 48;
const MAX_THEME_FILE_BYTES = 256 * 1024;

export function ThemeImportDialog({
  open,
  onOpenChange,
  installedThemes,
  onImport,
}: ThemeImportDialogProps) {
  const [text, setText] = useState("");
  const [fileName, setFileName] = useState<string | undefined>(undefined);
  const [pairedDoc, setPairedDoc] = useState<ThemeDocumentV1 | null>(null);
  const [backgroundFile, setBackgroundFile] = useState<{ file: File; mimeType: string } | null>(null);
  const [fileError, setFileError] = useState<string | null>(null);
  const [dragActive, setDragActive] = useState(false);
  const fileInputRef = useRef<HTMLInputElement>(null);

  const parsed = useMemo(() => {
    // A theme installed under the id an earlier version derived from its name is still the same theme.
    if (pairedDoc) return { ok: true as const, doc: withInstalledThemeId(pairedDoc, installedThemes), format: "vscode" as const };
    if (!text.trim()) return null;
    const baseName = fileName?.replace(/\.(?:ferryx-theme\.json|t3-theme\.json|jsonc|json)$/i, "");
    const result = parseAnyThemeImport(text, baseName);
    return result.ok ? { ...result, doc: withInstalledThemeId(result.doc, installedThemes) } : result;
  }, [fileName, installedThemes, pairedDoc, text]);

  const protectedIds = new Set([...RESERVED_THEME_IDS, ...getPublishedEnvironmentThemes().map((theme) => theme.doc.id)]);
  const hasCollision = (id: string) => installedThemes.some((theme) => theme.id === id) || protectedIds.has(id);
  const conflict = parsed?.ok && hasCollision(parsed.doc.id);

  async function readFiles(fileList: FileList | File[]) {
    const files = Array.from(fileList);
    if (files.length === 0) return;
    setFileError(null);

    const jsonFiles: File[] = [];
    for (const file of files) {
      const lower = file.name.toLowerCase();
      if (/\.(?:png|jpe?g|webp)$/i.test(lower) || file.type.startsWith("image/")) {
        const checked = isSupportedBackgroundFile(file);
        if (!checked.ok) {
          setFileError(checked.message);
          return;
        }
        setBackgroundFile({ file, mimeType: checked.mimeType });
      } else {
        jsonFiles.push(file);
      }
    }

    if (jsonFiles.length === 0) return;
    for (const file of jsonFiles) {
      if (file.size > MAX_THEME_FILE_BYTES) {
        setFileError(`Theme file "${file.name}" exceeds the 256 KB limit.`);
        return;
      }
    }

    if (jsonFiles.length === 1) {
      const file = jsonFiles[0];
      setPairedDoc(null);
      setFileName(file.name);
      setText(await file.text());
      return;
    }

    const docs: ThemeDocumentV1[] = [];
    for (const file of jsonFiles) {
      const content = await file.text();
      const baseName = file.name.replace(/\.(?:ferryx-theme\.json|t3-theme\.json|jsonc|json)$/i, "");
      const res = parseAnyThemeImport(content, baseName);
      if (!res.ok) {
        setPairedDoc(null);
        setFileName(file.name);
        setText(content);
        return;
      }
      docs.push(res.doc);
    }
    const paired = pairVsCodeThemes(docs);
    setText("");
    if (paired.length > 1) {
      setPairedDoc(null);
      setFileName(undefined);
      setFileError("Choose one theme, or one matching light and dark pair.");
      return;
    }
    setPairedDoc(paired[0]);
    setFileName(jsonFiles.map((f) => f.name).join(" + "));
  }

  function handleConfirm(mode: "replace" | "keep-both") {
    if (!parsed || !parsed.ok) return;
    let doc = parsed.doc;
    if (mode === "keep-both" && hasCollision(doc.id)) {
      let suffix = 2;
      let nextId = `${doc.id.slice(0, THEME_ID_MAX_LENGTH - String(suffix).length - 1)}-${suffix}`;
      while (hasCollision(nextId)) {
        suffix += 1;
        nextId = `${doc.id.slice(0, THEME_ID_MAX_LENGTH - String(suffix).length - 1)}-${suffix}`;
      }
      const nameSuffix = ` (${suffix})`;
      doc = { ...doc, id: nextId, name: `${doc.name.slice(0, THEME_NAME_MAX_LENGTH - nameSuffix.length)}${nameSuffix}` };
    }
    if (backgroundFile) {
      void saveThemeBackground(doc.id, backgroundFile.file, {
        fileName: backgroundFile.file.name,
        mimeType: backgroundFile.mimeType,
      }).then((result) => {
        // The dialog is closed by now.
        if (!result.ok) {
          toastError(
            result,
            tr(
              `Imported ${doc.name}, but its wallpaper couldn't be saved.`,
              `${doc.name} 테마를 가져왔지만 배경 이미지를 저장하지 못했습니다.`,
            ),
          );
        }
      });
    }
    onImport(doc);
    setText("");
    setFileName(undefined);
    setPairedDoc(null);
    setBackgroundFile(null);
    setFileError(null);
    onOpenChange(false);
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-xl">
        <div className="space-y-1.5">
          <DialogTitle>Import T3 Code or VS Code theme</DialogTitle>
          <DialogDescription>
            Drop or paste a T3Code ThemeFile v1 JSON, shorthand palette, or VS Code theme (.json / .jsonc). You can also drop a companion wallpaper (.png, .jpg, .webp).
          </DialogDescription>
        </div>

        <div
          onDragOver={(event) => {
            event.preventDefault();
            setDragActive(true);
          }}
          onDragLeave={() => setDragActive(false)}
          onDrop={(event) => {
            event.preventDefault();
            setDragActive(false);
            if (event.dataTransfer.files?.length) void readFiles(event.dataTransfer.files);
          }}
          className={`flex flex-col items-center justify-center gap-2 rounded-lg border border-dashed p-4 text-center transition-colors ${
            dragActive ? "border-primary bg-accent/30" : "border-border bg-background/60"
          }`}
        >
          <Upload className="size-4 text-muted-foreground" aria-hidden="true" />
          <p className="text-[13px] text-muted-foreground">
            {fileName ? `Loaded ${fileName}` : "Drop a .json or .jsonc theme file here"}
          </p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => fileInputRef.current?.click()}
            className="h-7 gap-1.5 px-2.5 text-[13px]"
          >
            <FileUp className="size-3" aria-hidden="true" />
            Choose file
          </Button>
          <input
            ref={fileInputRef}
            type="file"
            multiple
            accept=".json,.jsonc,.ferryx-theme.json,.t3-theme.json,.png,.jpg,.jpeg,.webp,application/json,image/png,image/jpeg,image/webp"
            aria-label="Choose theme JSON or VS Code theme file"
            className="sr-only"
            onChange={(event) => {
              const files = event.target.files;
              if (files?.length) void readFiles(files);
              event.target.value = "";
            }}
          />
        </div>

        {backgroundFile ? (
          <div className="flex items-center justify-between gap-2 rounded-md border border-border bg-background/60 px-3 py-1.5 text-[13px] text-foreground">
            <span className="flex items-center gap-1.5 truncate">
              <ImageIcon className="size-3.5 shrink-0 text-primary" aria-hidden="true" />
              Wallpaper attached: {backgroundFile.file.name}
            </span>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              aria-label="Remove attached wallpaper"
              onClick={() => setBackgroundFile(null)}
              className="h-6 px-1.5"
            >
              <X className="size-3" aria-hidden="true" />
            </Button>
          </div>
        ) : null}

        <div className="space-y-1">
          <label htmlFor="theme-import-paste" className="block text-[13px] font-medium text-muted-foreground">
            Or paste JSON / JSONC
          </label>
          <textarea
            id="theme-import-paste"
            aria-label="Paste theme JSON or VS Code JSONC"
            value={text}
            onChange={(event) => {
              setPairedDoc(null);
              setFileError(null);
              setText(event.target.value);
            }}
            placeholder={'{\n  "name": "Nightfall",\n  "appearance": "dark",\n  "canvas": "rgb(26 27 38)",\n  "accent": "rgb(122 162 247)"\n}'}
            spellCheck={false}
            className="h-36 w-full rounded-md border border-input bg-background p-2.5 font-mono text-[13px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          />
        </div>

        {fileError ? (
          <ErrorNote error={fileError} className="rounded-md border border-destructive/40 bg-destructive/10 p-2.5 text-[13px]" />
        ) : null}

        {parsed && parsed.ok ? (
          <div className="flex items-center justify-between gap-3 rounded-lg border border-border bg-panel p-3">
            <div className="flex items-center gap-3">
              <ThemePreviewCircles
                label={parsed.doc.name}
                lightColors={
                  parsed.doc.appearance === "light" || parsed.doc.variants?.light
                    ? resolveDocumentRoles(parsed.doc, "light")
                    : undefined
                }
                darkColors={
                  parsed.doc.appearance === "dark" || parsed.doc.variants?.dark
                    ? resolveDocumentRoles(parsed.doc, "dark")
                    : undefined
                }
              />
              <div>
                <p className="text-[13px] font-semibold text-foreground">{parsed.doc.name}</p>
                <p className="text-[13px] text-muted-foreground">
                  Format: {parsed.format.toUpperCase()} · Base: {parsed.doc.appearance}
                  {parsed.doc.variants ? " · Light & Dark" : ""}
                  {parsed.doc.css ? " · Includes CSS" : ""}
                  {backgroundFile ? " · Wallpaper" : ""}
                </p>
                {parsed.format === "ferryx" ? <p role="status" className="text-[13px] text-muted-foreground">Legacy Ferryx compatibility import. Exports use T3Code ThemeFile v1.</p> : null}
              </div>
            </div>
            <div className="flex items-center gap-1.5">
              {conflict ? (
                <>
                  <Button type="button" size="sm" variant="outline" onClick={() => handleConfirm("keep-both")} className="h-7 px-2.5 text-[13px]">
                    Keep both
                  </Button>
                  <Button type="button" size="sm" disabled={protectedIds.has(parsed.doc.id)} onClick={() => handleConfirm("replace")} className="h-7 px-2.5 text-[13px]">
                    Replace existing
                  </Button>
                </>
              ) : (
                <Button type="button" size="sm" disabled={protectedIds.has(parsed.doc.id)} onClick={() => handleConfirm("replace")} className="h-7 px-2.5 text-[13px]">
                  Import & activate
                </Button>
              )}
            </div>
          </div>
        ) : null}

        {parsed && !parsed.ok ? (
          <ul role="alert" className="space-y-1 rounded-md border border-destructive/40 bg-destructive/10 p-2.5 text-[13px] text-destructive">
            {parsed.errors.map((err: ThemeValidationError, idx: number) => (
              <li key={`${err.path}-${idx}`}>
                {err.path}: {err.message}
              </li>
            ))}
          </ul>
        ) : null}
      </DialogContent>
    </Dialog>
  );
}
