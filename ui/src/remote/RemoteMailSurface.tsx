import { lazy, Suspense, useCallback, useEffect, useRef, useState, type CSSProperties } from "react";
import { LoaderCircle } from "lucide-react";
import { cn } from "../lib/cn";
import { MailHostContext, MailPaneVisibleContext, MailPortalContainerContext, type MailHostKind } from "../mail/app/pane_scope";
import { MailPaneWidthContext, paneWidthStep } from "../mail/app/pane_width";
import { resolveMailLanguage } from "../mail/app/i18n/language";

/** Every Mail label the remote shell draws outside Mail itself, in Mail's resolved language. */
const REMOTE_MAIL_LABELS = {
  en: {
    tab: "Mail",
    open: "Open mail",
    loading: "Loading mail…",
    reconnecting: "Reconnecting…",
    unavailable: "Mail is unavailable until the connection is back.",
    addAccount: "Add mail account",
    openLocal: "Open mail on this phone",
    source: "Mail source",
    thisPhone: "This phone",
    computer: "Computer",
    signIn: "Sign in",
    back: "Back",
    checking: "Checking mail on this phone…",
    resetTitle: "Sign in to mail again",
    resetBody: "The key that protects the mail saved on this phone can no longer be read. Delete the saved copy, then add your accounts again. Mail on the server is not deleted, but drafts and unsent mail kept only on this phone are lost.",
    reset: "Delete saved mail and sign in again",
    resetConfirm: "Delete it now",
    cancel: "Cancel",
    resetFailed: "The saved mail could not be deleted. Try again.",
  },
  ko: {
    tab: "메일",
    open: "메일 열기",
    loading: "메일을 불러오는 중…",
    reconnecting: "다시 연결하는 중…",
    unavailable: "연결이 돌아올 때까지 메일을 열 수 없어요.",
    addAccount: "메일 계정 추가",
    openLocal: "이 휴대폰의 메일 열기",
    source: "메일 위치",
    thisPhone: "이 휴대폰",
    computer: "컴퓨터",
    signIn: "로그인",
    back: "뒤로",
    checking: "이 휴대폰의 메일을 확인하는 중…",
    resetTitle: "메일에 다시 로그인해야 해요",
    resetBody: "이 휴대폰에 저장한 메일을 보호하는 키를 더 이상 읽을 수 없어요. 저장본을 삭제한 뒤 계정을 다시 추가하세요. 서버의 메일은 삭제되지 않지만, 이 휴대폰에만 있는 임시 보관 메일과 보내지 않은 메일은 사라져요.",
    reset: "저장한 메일 삭제하고 다시 로그인",
    resetConfirm: "지금 삭제",
    cancel: "취소",
    resetFailed: "저장한 메일을 삭제하지 못했어요. 다시 시도하세요.",
  },
} as const;

export type RemoteMailLabels = (typeof REMOTE_MAIL_LABELS)[keyof typeof REMOTE_MAIL_LABELS];

export function remoteMailLabels(): RemoteMailLabels {
  return REMOTE_MAIL_LABELS[resolveMailLanguage()];
}

export function formatMailUnread(count: number): string {
  return count > 99 ? "99+" : String(count);
}

/** The one unread badge every remote Mail entry point draws. Renders nothing at zero. */
export function MailUnreadBadge({ count, testId, className }: { readonly count: number; readonly testId?: string; readonly className?: string }) {
  if (count <= 0) return null;
  return (
    <span
      data-testid={testId}
      className={cn(
        "grid h-5 min-w-5 place-items-center rounded-full bg-chat-danger px-1 text-phone-meta font-semibold leading-none tabular-nums text-chat-screen",
        className,
      )}
    >
      {formatMailUnread(count)}
    </span>
  );
}

const MailRoot = lazy(() => import("../mail/app/app").then((m) => ({ default: m.MailRoot })));
const MailSettings = lazy(() =>
  import("../mail/app/i18n")
    .then(() => import("../mail/settings/MailSettings"))
    .then((m) => ({ default: m.MailSettings })),
);

function settingsPaneFor(requested: unknown): string {
  if (requested === "mail-ai" || requested === "behavior") return "mail-behavior";
  return typeof requested === "string" && requested.startsWith("mail") ? requested : "mail-accounts";
}

export interface RemoteMailSurfaceProps {
  readonly host: Extract<MailHostKind, "remote-phone" | "remote-web">;
  readonly visible?: boolean;
  /** The secure channel dropped for a moment: Mail stays mounted and says it is reconnecting. */
  readonly reconnecting?: boolean;
  /** Opens Mail settings on this pane as soon as the surface mounts. */
  readonly initialSettingsPane?: string;
}

/**
 * Mail host surface for Ferryx Remote (phone tab & wide-web view mode). The Mail bundle itself
 * is lazy, so RemoteApp's initial load stays small and this surface owns the only loading state.
 */
export function RemoteMailSurface({ host, visible = true, reconnecting = false, initialSettingsPane }: RemoteMailSurfaceProps) {
  const labels = remoteMailLabels();
  const [settingsPane, setSettingsPane] = useState<string | null>(initialSettingsPane ?? null);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const [portalContainer, setPortalContainer] = useState<HTMLDivElement | null>(null);
  const [width, setWidth] = useState<number | null>(() =>
    typeof window !== "undefined" ? window.innerWidth : null,
  );

  const setRoot = useCallback((node: HTMLDivElement | null) => {
    rootRef.current = node;
    setPortalContainer(node);
  }, []);

  useEffect(() => {
    const root = rootRef.current;
    if (!root || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(([entry]) => {
      const next = Math.round(entry.contentRect.width);
      if (next > 0) setWidth(next);
    });
    observer.observe(root);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    if (!visible) return;
    const open = (event: Event) => {
      const pane = (event as CustomEvent<{ pane?: unknown }>).detail?.pane;
      setSettingsPane(settingsPaneFor(pane));
    };
    window.addEventListener("ferryx:mail-open-settings", open);
    return () => window.removeEventListener("ferryx:mail-open-settings", open);
  }, [visible]);

  return (
    <div
      ref={setRoot}
      tabIndex={-1}
      style={{ contain: "layout paint", containerType: "size" } as CSSProperties}
      className="mail-root relative flex min-h-0 min-w-0 flex-1 overflow-hidden bg-background text-foreground outline-none"
      data-testid="remote-mail-surface"
      data-mail-width={width === null ? undefined : paneWidthStep(width)}
    >
      {reconnecting ? (
        <div
          role="status"
          data-testid="remote-mail-reconnecting"
          className="pointer-events-none absolute inset-x-0 top-2 z-30 flex justify-center px-3"
        >
          <span className="flex items-center gap-2 rounded-full border border-chat-border bg-chat-surface-raised px-3 py-1.5 text-xs font-medium text-chat-foreground shadow-sm">
            <LoaderCircle aria-hidden="true" className="size-3.5 animate-spin motion-reduce:animate-none" />
            {labels.reconnecting}
          </span>
        </div>
      ) : null}
      <MailHostContext.Provider value={host}>
        <MailPaneVisibleContext.Provider value={visible}>
          <MailPortalContainerContext.Provider value={portalContainer}>
            <MailPaneWidthContext.Provider value={width}>
              <Suspense
                fallback={
                  <div
                    data-testid="remote-mail-loading"
                    aria-live="polite"
                    className="flex h-full w-full flex-col items-center justify-center gap-2 p-6 text-sm text-muted-foreground"
                  >
                    <LoaderCircle aria-hidden="true" className="size-5 animate-spin motion-reduce:animate-none" />
                    <span>{labels.loading}</span>
                  </div>
                }
              >
                <MailRoot />
                {settingsPane ? (
                  <MailSettings initialPane={settingsPane} onClose={() => setSettingsPane(null)} />
                ) : null}
              </Suspense>
            </MailPaneWidthContext.Provider>
          </MailPortalContainerContext.Provider>
        </MailPaneVisibleContext.Provider>
      </MailHostContext.Provider>
    </div>
  );
}
