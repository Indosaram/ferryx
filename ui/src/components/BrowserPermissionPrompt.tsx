import { useEffect, useRef, useState } from "react";
import { Camera, CircleAlert, MapPinOff, Mic, MonitorUp, ShieldQuestion, X } from "lucide-react";

import { browserErrorText, describeBrowserError, plainBrowserError } from "../lib/browserErrorText";
import type { PlainError } from "../lib/userFacingError";
import { localized, tr } from "../mail/app/i18n/language";
import {
  decideBrowserPermission,
  describeSitePermissionKinds,
  getBrowserMediaCapture,
  getPendingBrowserPermissions,
  onBrowserMediaCapture,
  onBrowserPermissionPrompt,
  onBrowserPermissionPromptClosed,
  onBrowserPermissionRefused,
  type BrowserMediaCapture,
  type BrowserPermissionPrompt,
  type BrowserPermissionRefusedCode,
  type BrowserPermissionRefusedPayload,
} from "../lib/browserSitePermissions";
import { ErrorNote } from "./ui/ErrorNote";

/** Why Ferryx refused without asking, keyed by the host's refusal code. */
const PERMISSION_REFUSED_TEXT: Record<BrowserPermissionRefusedCode, string> = localized({
  en: {
    GEOLOCATION_UNAVAILABLE:
      "wanted your location. Ferryx can't share location on this system, so the site was told no.",
  },
  ko: {
    GEOLOCATION_UNAVAILABLE:
      "에서 위치 정보를 요청했습니다. 이 시스템에서는 Ferryx가 위치를 공유할 수 없어 요청이 거부되었습니다.",
  },
});

/**
 * The browser pane's site permission prompt: which site, what it wants, Allow or Block, and
 * whether to remember the answer. Requests the user never answers stay denied by the host.
 */
export function BrowserPermissionPrompts({ browserId, privateTab = false }: { browserId: string; privateTab?: boolean }) {
  const [prompts, setPrompts] = useState<BrowserPermissionPrompt[]>([]);
  const [remember, setRemember] = useState(true);
  const [error, setError] = useState<PlainError | null>(null);
  const [refusal, setRefusal] = useState<BrowserPermissionRefusedPayload | null>(null);
  const requestSeqRef = useRef(0);
  const privateTabRef = useRef(privateTab);
  privateTabRef.current = privateTab;

  useEffect(() => {
    setPrompts([]);
    setRefusal(null);
    let cancelled = false;
    const seq = ++requestSeqRef.current;
    void getPendingBrowserPermissions(browserId).then(
      (pending) => {
        if (!cancelled) {
          setPrompts((current) => {
            const known = new Set(current.map((prompt) => prompt.requestId));
            return [...(pending ?? []).filter((prompt) => !known.has(prompt.requestId)), ...current];
          });
        }
      },
      (failure: unknown) => {
        if (!cancelled && seq === requestSeqRef.current) {
          setError(
            plainBrowserError(failure, {
              lead: tr("Site permission prompts unavailable:", "사이트 권한 요청을 사용할 수 없습니다."),
              context: "Site permissions",
              privateTab: privateTabRef.current,
            }),
          );
        }
      },
    );
    return () => {
      cancelled = true;
    };
  }, [browserId]);

  useEffect(() => {
    let disposed = false;
    const cleanups: (() => void)[] = [];
    const keep = (unlisten: () => void) => {
      if (disposed) unlisten();
      else cleanups.push(unlisten);
    };
    const fail = (failure: unknown) => {
      if (!disposed) {
        requestSeqRef.current += 1;
        setError(
          plainBrowserError(failure, {
            lead: tr("Site permission prompts unavailable:", "사이트 권한 요청을 사용할 수 없습니다."),
            context: "Site permissions listener",
            privateTab: privateTabRef.current,
          }),
        );
      }
    };
    void onBrowserPermissionPrompt((prompt) => {
      if (prompt.browserId !== browserId) return;
      setPrompts((current) =>
        current.some((existing) => existing.requestId === prompt.requestId) ? current : [...current, prompt],
      );
    }).then(keep, fail);
    void onBrowserPermissionPromptClosed((closed) => {
      if (closed.browserId !== browserId) return;
      setPrompts((current) => current.filter((prompt) => prompt.requestId !== closed.requestId));
    }).then(keep, fail);
    void onBrowserPermissionRefused((refused) => {
      if (refused.browserId === browserId) setRefusal(refused);
    }).then(keep, fail);
    return () => {
      disposed = true;
      cleanups.forEach((unlisten) => unlisten());
    };
  }, [browserId]);

  const prompt = prompts[0];
  const refusalNotice = refusal ? (
    <div
      role="status"
      data-testid="browser-permission-refused"
      data-refusal-code={refusal.code}
      className="flex items-center gap-2 border-b border-border bg-popover px-3 py-1.5 text-[11px]"
    >
      <MapPinOff className="size-3.5 shrink-0 text-muted-foreground" />
      <span className="min-w-0 flex-1">
        <span className="font-mono">{refusal.origin}</span>{" "}
        {PERMISSION_REFUSED_TEXT[refusal.code] ??
          tr(
            `was refused ${refusal.kind}: ${browserErrorText(refusal.code)}`,
            `의 ${refusal.kind} 요청이 거부되었습니다: ${browserErrorText(refusal.code)}`,
          )}
      </span>
      <button
        type="button"
        aria-label={tr("Dismiss", "닫기")}
        onClick={() => setRefusal(null)}
        className="rounded p-1 hover:bg-accent"
      >
        <X className="size-3.5" />
      </button>
    </div>
  ) : null;
  if (!prompt) {
    return error ? (
      <div className="flex items-start justify-between gap-2 border-b border-destructive/20 bg-destructive/10 px-3 py-1.5 text-xs text-destructive">
        <ErrorNote error={error} className="min-w-0 flex-1" />
        <button
          type="button"
          aria-label={tr("Dismiss", "닫기")}
          onClick={() => setError(null)}
          className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/10 hover:text-destructive"
        >
          <X className="size-3" aria-hidden="true" />
        </button>
      </div>
    ) : refusalNotice;
  }

  const answer = (allow: boolean) => {
    const keep = prompt.canRemember && remember;
    const seq = ++requestSeqRef.current;
    setPrompts((current) => current.filter((pending) => pending.requestId !== prompt.requestId));
    void decideBrowserPermission(prompt.requestId, allow, keep).then(
      () => {
        if (seq === requestSeqRef.current) setError(null);
      },
      (failure: unknown) => {
        if (seq === requestSeqRef.current) {
          setError(
            plainBrowserError(failure, {
              lead: tr("Site permission prompts unavailable:", "권한 결정을 저장하지 못했습니다."),
              context: "Site permission response",
              privateTab: privateTabRef.current,
            }),
          );
        }
      },
    );
  };

  return (
    // In flow inside the pane's toolbar wrapper, so the native page view already sits below it;
    // yielding would hide the very page asking for the permission.
    <div
      role="alertdialog"
      aria-label="Site permission request"
      data-native-terminal-yield="off"
      data-maho-nonmodal=""
      data-testid="browser-permission-prompt"
      className="flex flex-wrap items-center gap-2 border-b border-border bg-popover px-3 py-1.5 text-[11px]"
    >
      <ShieldQuestion className="size-3.5 shrink-0" />
      <span className="min-w-0 flex-1">
        <span className="font-mono">{prompt.origin}</span> wants to use{" "}
        <strong>{describeSitePermissionKinds(prompt.kinds).toLowerCase()}</strong>
        {prompts.length > 1 ? <span className="text-muted-foreground"> (+{prompts.length - 1} more)</span> : null}
      </span>
      {prompt.canRemember ? (
        <label className="flex items-center gap-1 text-muted-foreground">
          <input
            type="checkbox"
            aria-label="Remember this decision"
            checked={remember}
            onChange={(event) => setRemember(event.target.checked)}
            className="size-3.5 accent-foreground"
          />
          Remember
        </label>
      ) : null}
      <button type="button" onClick={() => answer(false)} className="rounded border border-border px-2 py-1 hover:bg-accent">
        Block
      </button>
      <button
        type="button"
        onClick={() => answer(true)}
        className="rounded border border-border bg-foreground px-2 py-1 text-background hover:opacity-90"
      >
        Allow
      </button>
      {error ? <ErrorNote error={error} className="basis-full text-[11px]" /> : null}
    </div>
  );
}

const EMPTY_CAPTURE = { camera: false, microphone: false, screen: false };

/** Camera, microphone and screen-sharing icons while the tab's page uses them. */
export function BrowserMediaCaptureIndicator({ browserId, privateTab = false }: { browserId: string; privateTab?: boolean }) {
  const [capture, setCapture] = useState<Pick<BrowserMediaCapture, "camera" | "microphone" | "screen"> & { origin?: string | null }>(
    EMPTY_CAPTURE,
  );
  // Without capture state the indicator cannot vouch that nothing is recording, so it says so.
  const [failure, setFailure] = useState<string | null>(null);
  const privateTabRef = useRef(privateTab);
  privateTabRef.current = privateTab;

  useEffect(() => {
    setCapture(EMPTY_CAPTURE);
    setFailure(null);
    let cancelled = false;
    void getBrowserMediaCapture(browserId).then(
      (current) => {
        // An IPC result without capture state (older host, unmocked invoke) means nothing known in use.
        if (!cancelled) setCapture(current ?? EMPTY_CAPTURE);
      },
      (error: unknown) => {
        if (!cancelled) {
          setFailure(describeBrowserError(error, { context: "Media capture status", privateTab: privateTabRef.current }));
        }
      },
    );
    return () => {
      cancelled = true;
    };
  }, [browserId]);

  useEffect(() => {
    let disposed = false;
    let cleanup: (() => void) | undefined;
    void onBrowserMediaCapture((next) => {
      if (next.browserId === browserId) setCapture(next);
    }).then(
      (unlisten) => {
        if (disposed) unlisten();
        else cleanup = unlisten;
      },
      (error: unknown) => {
        if (!disposed) {
          setFailure(describeBrowserError(error, { context: "Media capture listener", privateTab: privateTabRef.current }));
        }
      },
    );
    return () => {
      disposed = true;
      cleanup?.();
    };
  }, [browserId]);

  if (failure) {
    return (
      <CircleAlert
        className="size-3.5 text-status-warning"
        data-testid="browser-media-capture-unknown"
        aria-label={tr(`Camera and microphone use unknown: ${failure}`, `카메라와 마이크 사용 상태를 알 수 없습니다: ${failure}`)}
      />
    );
  }
  if (!capture.camera && !capture.microphone && !capture.screen) return null;
  const site = capture.origin ? ` by ${capture.origin}` : "";
  return (
    <div className="flex items-center gap-1 text-destructive" data-testid="browser-media-capture-indicator">
      {capture.camera ? <Camera className="size-3.5" aria-label={`Camera in use${site}`} /> : null}
      {capture.microphone ? <Mic className="size-3.5" aria-label={`Microphone in use${site}`} /> : null}
      {capture.screen ? <MonitorUp className="size-3.5" aria-label={`Screen shared${site}`} /> : null}
    </div>
  );
}
