import { useEffect, useRef, useState } from "react";
import { ShieldAlert, ShieldQuestion, X } from "lucide-react";
import { toast } from "sonner";

import { plainBrowserError } from "../lib/browserErrorText";
import { copyTextToClipboard } from "../lib/clipboard";
import type { PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import {
  controllerName,
  describeGrantTarget,
  describeScopes,
  grantRisk,
  getBrowserAgentOverview,
  onBrowserAgentApprovals,
  resolveBrowserAgentApproval,
  type ApprovalResolution,
  type BrowserAgentApproval,
  type BrowserAgentController,
} from "../lib/browserAgent";
import { Button } from "./ui/button";
import { ErrorNote } from "./ui/ErrorNote";

/**
 * Consent card for browser automation: shows the oldest pending pairing, origin grant or
 * one-time capability request and resolves it. It sits at the top of the app chrome, above
 * the tab bar, so a Chromium engine window over a browser pane never hides it.
 */
export function BrowserAgentApprovalCard() {
  const [pending, setPending] = useState<BrowserAgentApproval[]>([]);
  const [controllers, setControllers] = useState<BrowserAgentController[]>([]);
  const [remember, setRemember] = useState(false);
  // Scripts on every website: Approve stays off until the user ticks the acknowledgement.
  const [acknowledged, setAcknowledged] = useState(false);
  const [busy, setBusy] = useState(false);
  // `requestId` names the request a failed answer was for; a failed refresh has none.
  const [error, setError] = useState<{ requestId: string | null; error: PlainError } | null>(null);
  const refreshSeqRef = useRef(0);

  useEffect(() => {
    let cancelled = false;
    // The event stream is only a wake-up: a single event can be lost (a webview (re)load
    // racing the emit, a listener registered after it), and one lost event must not hide
    // every pending card until the next change (F3 r3b, todo 76: six grant requests pending,
    // no card). Every wake-up and the mount re-read the authoritative overview, so the card
    // tracks the backend's pending list no matter which events arrived.
    const refresh = () => {
      const seq = ++refreshSeqRef.current;
      return getBrowserAgentOverview().then(
        (overview) => {
          if (cancelled || !overview) return;
          setPending(overview.pending);
          setControllers(overview.controllers);
          setError((shown) => (shown?.requestId ? shown : null));
        },
        (failure: unknown) => {
          if (!cancelled && seq === refreshSeqRef.current) {
            setError({ requestId: null, error: plainBrowserError(failure, { context: "Agent approvals" }) });
          }
        },
      );
    };
    // Subscribe before the first read so a request arriving in between is not missed.
    const unlisten = onBrowserAgentApprovals(() => {
      if (cancelled) return;
      void refresh();
    });
    void refresh();
    return () => {
      cancelled = true;
      void unlisten.then((stop) => stop());
    };
  }, []);

  const current = pending[0];
  useEffect(() => {
    setRemember(false);
    setAcknowledged(false);
  }, [current?.id]);
  // A failed answer whose card is gone is told in a toast, never under the next request's title.
  useEffect(() => {
    if (!error?.requestId || error.requestId === current?.id) return;
    const { text, detail } = error.error;
    toast.error(
      text,
      detail
        ? { action: { label: tr("Copy details", "자세히 복사"), onClick: () => void copyTextToClipboard(detail) } }
        : undefined,
    );
    setError(null);
  }, [current?.id, error]);

  if (!current) return null;

  const resolve = (resolution: ApprovalResolution) => {
    // Answers cannot overlap (the buttons are busy), so a failed one is always reported, even when
    // another request's event refreshed the list meanwhile.
    setBusy(true);
    void resolveBrowserAgentApproval(current.id, resolution)
      .then(
        // The backend's changed event normally replaces the list; drop the card at once anyway.
        () => {
          setError(null);
          setPending((list) => list.filter((item) => item.id !== current.id));
        },
        (failure: unknown) => {
          setError({ requestId: current.id, error: plainBrowserError(failure, { context: "Agent approval response" }) });
        },
      )
      .finally(() => setBusy(false));
  };

  const { title, detail } = describeApproval(current, controllers);
  const risk = current.kind === "originGrant" ? grantRisk(current.breadth, current.scopes) : "normal";
  const approveBlocked = risk === "evalAll" && !acknowledged;

  return (
    <div
      role="alertdialog"
      aria-labelledby="browser-agent-approval-title"
      data-testid="browser-agent-approval"
      // A card above the tab bar, not a modal: the Browser-mode tab chords keep working.
      data-maho-nonmodal=""
      data-risk={risk}
      className={`fixed left-1/2 top-2 z-[60] w-[min(440px,calc(100vw-24px))] -translate-x-1/2 rounded-lg border bg-popover p-3 text-popover-foreground shadow-lg ${
        risk === "evalAll" ? "border-2 border-destructive" : risk === "broad" ? "border-amber-500" : "border-border"
      }`}
    >
      <div className="flex items-start gap-2">
        {risk === "normal" ? (
          <ShieldQuestion className="mt-0.5 h-4 w-4 shrink-0 text-primary" aria-hidden />
        ) : (
          <ShieldAlert
            className={`mt-0.5 h-4 w-4 shrink-0 ${risk === "evalAll" ? "text-destructive" : "text-amber-500"}`}
            aria-hidden
          />
        )}
        <div className="min-w-0 flex-1">
          <p id="browser-agent-approval-title" className="break-words text-[13px] font-medium">
            {title}
          </p>
          <p className="mt-1 text-[12px] text-muted-foreground">{detail}</p>
          {risk === "broad" ? (
            <p data-testid="browser-agent-approval-broad" className="mt-2 rounded border border-amber-500/50 bg-amber-500/10 px-2 py-1 text-[12px]">
              {current.kind === "originGrant" && current.breadth === "allSites"
                ? "This covers every website you open, including ones you are signed in to. "
                : "This covers the whole domain, including subdomains you may not use. "}
              Passwords, cookies and site storage still need a grant for each exact site.
            </p>
          ) : null}
          {risk === "evalAll" ? (
            <div
              role="alert"
              data-testid="browser-agent-approval-eval-all"
              className="mt-2 rounded border border-destructive bg-destructive/10 px-2 py-1.5 text-[12px] text-destructive"
            >
              <p className="font-semibold">Scripts on every website</p>
              <p className="mt-0.5">
                This agent could run any code on every page you open, including your email, bank and work accounts, and
                read or change anything those pages show. Saved passwords stay blocked on every site while this grant
                exists. Only allow this for an agent you fully trust.
              </p>
              <label className="mt-1.5 flex items-center gap-2 font-medium">
                <input
                  type="checkbox"
                  checked={acknowledged}
                  onChange={(event) => setAcknowledged(event.target.checked)}
                  data-testid="browser-agent-approval-eval-all-ack"
                />
                I understand, let it run scripts on every website
              </label>
            </div>
          ) : null}
          {current.kind === "originGrant" ? (
            <label className="mt-2 flex items-center gap-2 text-[12px]">
              <input
                type="checkbox"
                checked={remember}
                onChange={(event) => setRemember(event.target.checked)}
                data-testid="browser-agent-approval-remember"
              />
              Keep this permission after Ferryx restarts
            </label>
          ) : null}
          {pending.length > 1 ? (
            <p className="mt-1 text-[11px] text-muted-foreground">{pending.length - 1} more waiting</p>
          ) : null}
          {error && (error.requestId === null || error.requestId === current.id) ? (
            <div className="mt-1 flex items-start justify-between gap-2">
              <ErrorNote error={error.error} className="min-w-0 flex-1 text-[11px]" />
              <button
                type="button"
                aria-label={tr("Dismiss", "닫기")}
                onClick={() => setError(null)}
                className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/10 hover:text-destructive"
              >
                <X className="size-3" aria-hidden="true" />
              </button>
            </div>
          ) : null}
          <div className="mt-3 flex justify-end gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={busy}
              onClick={() => resolve("deny")}
              className="h-7 px-3 text-[12px]"
            >
              Deny
            </Button>
            {current.kind === "nativeCapability" ? (
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={busy}
                onClick={() => resolve("approveForSession")}
                className="h-7 px-3 text-[12px]"
              >
                Allow for this session
              </Button>
            ) : null}
            <Button
              type="button"
              size="sm"
              disabled={busy || approveBlocked}
              variant={risk === "evalAll" ? "destructive" : "default"}
              onClick={() => resolve(remember ? "approvePersistent" : "approveOnce")}
              className="h-7 px-3 text-[12px]"
            >
              {current.kind === "pairController" ? "Allow" : "Approve"}
            </Button>
          </div>
        </div>
      </div>
    </div>
  );
}

function describeApproval(
  approval: BrowserAgentApproval,
  controllers: BrowserAgentController[],
): { title: string; detail: string } {
  switch (approval.kind) {
    case "pairController":
      return {
        title: `Allow "${approval.label}" to control the browser?`,
        detail: tr(
          "A local program asks to pair as a browser automation controller. It gets no page access until you allow sites.",
          "로컬 프로그램이 브라우저 자동화 제어기로 연결을 요청했습니다. 사이트를 허용하기 전까지는 페이지에 접근할 수 없습니다.",
        ),
      };
    case "originGrant": {
      const target = describeGrantTarget(approval.origin, approval.breadth);
      const where =
        approval.breadth === "allSites"
          ? "on every website"
          : approval.breadth === "domain"
            ? `on ${target}`
            : "on this site only";
      return {
        title: `Let ${controllerName(controllers, approval.controller)} use ${target}?`,
        detail: `It could ${describeScopes(approval.scopes)} ${where}.`,
      };
    }
    case "fileCapability":
      return {
        title: `Let ${controllerName(controllers, approval.controller)} run ${approval.tool} once?`,
        detail: `It may write or read ${approval.path} once, for the next call only.`,
      };
    case "nativeCapability":
      return {
        title: `Let ${controllerName(controllers, approval.controller)} run ${approval.tool} once?`,
        detail: "Approve covers the next call only; Allow for this session keeps it until Ferryx quits.",
      };
  }
}
