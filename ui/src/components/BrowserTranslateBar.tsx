import { useCallback, useEffect, useRef, useState } from "react";
import { Languages, X } from "lucide-react";

import {
  runPageTranslation,
  type PageTranslationRequest,
  type PageTranslationSnapshot,
  type PageTranslationUnavailableReason,
} from "../lib/browserPageTranslation";
import { plainBrowserError } from "../lib/browserErrorText";
import { extractBrowserErrorCode } from "../lib/browserTauri";
import type { PlainError } from "../lib/userFacingError";
import { browserSessionOpening } from "../state/browserSessionHydration";
import {
  getTranslationTargetLang,
  saveTranslationTargetLang,
  SUPPORTED_LANGUAGES,
  type LanguageCode,
} from "../mail/app/hooks/useTranslation";
import { tr } from "../mail/app/i18n/language";
import { ErrorNote } from "./ui/ErrorNote";

export const PAGE_TRANSLATION_POLL_MS = 400;

const UNAVAILABLE: Record<PageTranslationUnavailableReason, { en: string; ko: string }> = {
  engine: {
    en: "On-device translation isn't available in this tab's engine.",
    ko: "이 탭의 엔진에서는 온디바이스 번역을 사용할 수 없습니다.",
  },
  pair: {
    en: "On-device translation doesn't support this language pair.",
    ko: "온디바이스 번역에서 지원하지 않는 언어 쌍입니다.",
  },
  model: {
    en: "This engine couldn't get the on-device model for this language pair.",
    ko: "이 언어 쌍의 온디바이스 번역 모델을 불러오지 못했습니다.",
  },
  "unknown-source": {
    en: "Couldn't detect this page's language.",
    ko: "이 페이지의 언어를 감지하지 못했습니다.",
  },
  "same-language": {
    en: "This page is already in that language.",
    ko: "이 페이지는 이미 해당 언어로 되어 있습니다.",
  },
};

function languageName(code: string | null): string {
  if (!code) return "an unknown language";
  return SUPPORTED_LANGUAGES.find((language) => language.code === code)?.name ?? code;
}

function isBusy(snapshot: PageTranslationSnapshot | null): boolean {
  return snapshot?.phase === "detecting" || snapshot?.phase === "downloading" || snapshot?.phase === "translating";
}

function statusText(snapshot: PageTranslationSnapshot | null): string {
  if (!snapshot) return "Checking this page…";
  switch (snapshot.phase) {
    case "detecting":
      return "Detecting the page language…";
    case "idle":
      return `This page is in ${languageName(snapshot.sourceLang)}.`;
    case "unavailable": {
      const copy = UNAVAILABLE[snapshot.reason];
      return tr(copy.en, copy.ko);
    }
    case "downloading":
      return `Downloading the ${languageName(snapshot.sourceLang)} → ${languageName(snapshot.targetLang)} model…`;
    case "translating":
      return snapshot.total > 0 ? `Translating… ${snapshot.done}/${snapshot.total}` : "Translating…";
    case "translated":
      return `Translated from ${languageName(snapshot.sourceLang)} to ${languageName(snapshot.targetLang)}.`;
    case "failed":
      return snapshot.restorable
        ? tr("Translation stopped before the whole page was translated.", "페이지 전체를 번역하기 전에 번역이 중단되었습니다.")
        : tr("Translation failed.", "번역에 실패했습니다.");
  }
}

export function BrowserTranslateToggle({ open, onToggle }: { open: boolean; onToggle: () => void }) {
  return (
    <button
      type="button"
      onClick={onToggle}
      aria-label="Translate page"
      aria-pressed={open}
      title="Translate this page on-device"
      data-testid="browser-translate-toggle"
      className={`inline-flex h-6 items-center gap-1 rounded px-1.5 text-[10px] hover:bg-accent hover:text-foreground ${open ? "bg-muted text-foreground" : "text-muted-foreground"}`}
    >
      <Languages className="size-3" aria-hidden="true" />
      Translate
    </button>
  );
}

/**
 * `sessionReady` is false while the pane's session does not exist yet (a restored tab that was
 * off screen at launch, an unloaded tab): the bar waits instead of asking a missing session, and
 * detects once the session is there. It also detects again whenever a load ends (`loading` goes
 * false), because a restored tab's session and page arrive after the bar may already be open,
 * and a reload replaces the document whose translation state the bar showed. A BROWSER_NOT_FOUND
 * answered while the tab's session is still being created (an on-screen tab restored at launch)
 * is not shown: the bar waits for that create and asks again.
 */
export function BrowserTranslateBar({
  browserId,
  url,
  loading,
  sessionReady,
  privateTab = false,
  onClose,
}: {
  browserId: string;
  url: string;
  loading: boolean;
  sessionReady: boolean;
  privateTab?: boolean;
  onClose: () => void;
}) {
  const [snapshot, setSnapshot] = useState<PageTranslationSnapshot | null>(null);
  const [error, setError] = useState<PlainError | null>(null);
  const [targetLang, setTargetLang] = useState<LanguageCode>(getTranslationTargetLang);
  const [loadsEnded, setLoadsEnded] = useState(0);
  const wasLoadingRef = useRef(loading);
  const requestRef = useRef(0);
  const privateTabRef = useRef(privateTab);
  privateTabRef.current = privateTab;

  const run = useCallback(
    (request: PageTranslationRequest) => {
      const id = ++requestRef.current;
      const send = () => {
        void runPageTranslation(browserId, request).then(
          (next) => {
            if (id === requestRef.current) {
              setError(null);
              setSnapshot(next);
            }
          },
          (err: unknown) => {
            if (id !== requestRef.current) return;
            const code = extractBrowserErrorCode(err);
            const opening = code === "BROWSER_NOT_FOUND" ? browserSessionOpening(browserId) : undefined;
            if (!opening) {
              setError(plainBrowserError(err, {
                lead: tr("Translation failed:", "번역에 실패했습니다."),
                context: "Translate page",
                privateTab: privateTabRef.current,
              }));
              return;
            }
            void opening.then(
              () => {
                if (id === requestRef.current) send();
              },
              () => {
                if (id === requestRef.current) {
                  setError(plainBrowserError(err, {
                    lead: tr("Translation failed:", "번역에 실패했습니다."),
                    context: "Translate page",
                    privateTab: privateTabRef.current,
                  }));
                }
              },
            );
          },
        );
      };
      send();
    },
    [browserId],
  );

  useEffect(() => {
    if (wasLoadingRef.current && !loading) setLoadsEnded((count) => count + 1);
    wasLoadingRef.current = loading;
  }, [loading]);

  useEffect(() => {
    setSnapshot(null);
    setError(null);
    if (!sessionReady) {
      requestRef.current += 1;
      return;
    }
    run({ op: "detect" });
  }, [run, url, sessionReady, loadsEnded]);

  useEffect(() => {
    if (!isBusy(snapshot)) return;
    const timer = setTimeout(() => run({ op: "status" }), PAGE_TRANSLATION_POLL_MS);
    return () => clearTimeout(timer);
  }, [run, snapshot]);

  const changeTarget = (next: LanguageCode) => {
    setTargetLang(next);
    saveTranslationTargetLang(next);
  };

  const showsTranslation =
    snapshot?.phase === "translated" ||
    snapshot?.phase === "translating" ||
    snapshot?.phase === "downloading" ||
    (snapshot?.phase === "failed" && snapshot.restorable);
  const canTranslate = snapshot !== null && snapshot.phase !== "detecting" && !(snapshot.phase === "unavailable" && snapshot.reason === "engine");
  const progress = snapshot?.phase === "downloading" ? snapshot.progress : null;

  const failedError: PlainError | null =
    error ?? (snapshot?.phase === "failed" ? { text: statusText(snapshot), detail: snapshot.message.trim() || null } : null);

  return (
    <div
      role="region"
      aria-label="Translate page"
      data-testid="browser-translate-bar"
      data-phase={snapshot?.phase ?? "pending"}
      data-reason={snapshot?.phase === "unavailable" ? snapshot.reason : undefined}
      className="flex items-center gap-2 border-b border-border bg-popover px-3 py-1.5 text-xs"
    >
      <Languages className="size-3.5 shrink-0" aria-hidden="true" />
      {failedError ? (
        <ErrorNote
          error={failedError}
          data-testid="browser-translate-status"
          className="min-w-0 flex-1 text-xs"
        />
      ) : (
        <span
          role="status"
          className="min-w-0 flex-1 truncate"
          data-testid="browser-translate-status"
        >
          {statusText(snapshot)}
        </span>
      )}
      {snapshot?.phase === "downloading" ? (
        <div
          role="progressbar"
          aria-label="Translation model download"
          aria-valuemin={0}
          aria-valuemax={100}
          aria-valuenow={progress === null ? undefined : Math.round(progress * 100)}
          className="h-1 w-20 shrink-0 overflow-hidden rounded-full bg-muted"
        >
          <div
            className={`h-full rounded-full bg-primary ${progress === null ? "w-1/3 animate-pulse" : ""}`}
            style={progress === null ? undefined : { width: `${Math.round(progress * 100)}%` }}
          />
        </div>
      ) : null}
      <label className="flex shrink-0 items-center gap-1 text-muted-foreground">
        To
        <select
          aria-label="Target language"
          value={targetLang}
          onChange={(event) => changeTarget(event.target.value as LanguageCode)}
          className="h-6 rounded border border-border bg-background px-1 text-xs text-foreground"
        >
          {SUPPORTED_LANGUAGES.map((language) => (
            <option key={language.code} value={language.code}>{language.name}</option>
          ))}
        </select>
      </label>
      {showsTranslation ? (
        <button
          type="button"
          onClick={() => run({ op: "restore" })}
          className="shrink-0 rounded border border-border px-2 py-0.5 font-medium hover:bg-accent"
        >
          Show original
        </button>
      ) : (
        <button
          type="button"
          disabled={!canTranslate}
          onClick={() => run({ op: "translate", targetLang })}
          className="shrink-0 rounded bg-primary px-2 py-0.5 font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-60"
        >
          Translate
        </button>
      )}
      <button type="button" aria-label="Close translate bar" onClick={onClose} className="rounded p-1 hover:bg-accent">
        <X className="size-3.5" />
      </button>
    </div>
  );
}
