import { Phone } from "lucide-react";
import { useState } from "react";
import { createPortal } from "react-dom";

import { cn } from "../../lib/cn";
import { desktopLiveVoicePort, getAttachedLiveVoicePort, type LiveVoicePort } from "../../lib/liveVoiceClient";
import type { UnifiedSupervisorClient, UnifiedSupervisorView } from "../../lib/unifiedSupervisor";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { desktopVoicePort } from "../../lib/voiceCallPort";
import { VoiceCallSurface } from "./VoiceCallSurface";
import { appLanguage } from "../../mail/app/i18n/language";

function isDesktopTauriRuntime(): boolean {
  if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return false;
  const nav = typeof navigator !== "undefined" ? navigator : null;
  const ua = nav?.userAgent ?? "";
  const platform = nav?.platform ?? "";
  return !(/iPhone|iPad|iPod|Android/i.test(ua) || /iPhone|iPad|iPod|Android/i.test(platform));
}

function CallOverlay({
  view,
  client,
  projectId,
  port,
  livePort,
  activeSessionRef,
  activeSessionTitle,
  onConverse,
  onClose,
}: {
  view: UnifiedSupervisorView | null;
  client: UnifiedSupervisorClient | null;
  projectId: string | null;
  port?: (() => VoiceCallPort) | null;
  livePort?: (() => LiveVoicePort | null) | LiveVoicePort | null;
  activeSessionRef?: string | null;
  activeSessionTitle?: string | null;
  onConverse?: (text: string) => Promise<string>;
  onClose: () => void;
}) {
  const [voice] = useState<VoiceCallPort | null>(() => {
    if (port === null) return null;
    return (port ?? desktopVoicePort)();
  });
  const [live] = useState<LiveVoicePort | null>(() => {
    if (livePort === null) return null;
    if (livePort !== undefined) {
      return typeof livePort === "function" ? livePort() : livePort;
    }
    const attached = getAttachedLiveVoicePort(voice);
    if (attached) return attached;
    if (port === undefined && isDesktopTauriRuntime()) {
      return desktopLiveVoicePort();
    }
    return null;
  });
  return createPortal(
    <VoiceCallSurface
      view={view}
      client={client}
      projectId={projectId}
      port={voice}
      livePort={live}
      activeSessionRef={activeSessionRef}
      activeSessionTitle={activeSessionTitle}
      onConverse={onConverse}
      onClose={onClose}
    />,
    document.body,
  );
}

export function SupervisorCallButton({
  view,
  client,
  projectId,
  port,
  livePort,
  activeSessionRef,
  activeSessionTitle,
  onConverse,
  variant = "icon",
  disabled = false,
  className,
}: {
  view: UnifiedSupervisorView | null;
  client: UnifiedSupervisorClient | null;
  projectId: string | null;
  port?: (() => VoiceCallPort) | null;
  livePort?: (() => LiveVoicePort | null) | LiveVoicePort | null;
  activeSessionRef?: string | null;
  activeSessionTitle?: string | null;
  onConverse?: (text: string) => Promise<string>;
  variant?: "icon" | "pill" | "mobile";
  /** Keeps its place while there is nobody to call. */
  disabled?: boolean;
  className?: string;
}) {
  const [open, setOpen] = useState(false);
  const ko = appLanguage() === "ko";
  return (
    <>
      <button
        type="button"
        disabled={disabled}
        onClick={() => setOpen(true)}
        aria-label={ko ? "수퍼바이저와 음성 통화 시작" : "Start a voice call with the supervisor"}
        title={ko ? "수퍼바이저와 통화" : "Call the supervisor"}
        data-testid="supervisor-call"
        className={cn(
          variant === "pill"
            ? "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-[7px] bg-primary/15 px-2.5 text-[12.5px] font-semibold text-status-working transition-colors hover:bg-primary/25 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            : variant === "mobile"
              ? "grid size-11 shrink-0 place-items-center rounded-full text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              : "inline-flex size-5 shrink-0 items-center justify-center rounded text-muted-foreground hover:bg-white/[0.08] hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          "disabled:pointer-events-none disabled:opacity-50",
          className,
        )}
      >
        {variant === "mobile" ? (
          <Phone className="size-[19px]" aria-hidden />
        ) : (
          <>
            <Phone className={variant === "pill" ? "size-3.5" : "size-3"} aria-hidden />
            {variant === "pill" ? <span>{ko ? "수퍼바이저와 통화" : "Call supervisor"}</span> : null}
          </>
        )}
      </button>
      {open ? (
        <CallOverlay
          view={view}
          client={client}
          projectId={projectId}
          port={port}
          livePort={livePort}
          activeSessionRef={activeSessionRef}
          activeSessionTitle={activeSessionTitle}
          onConverse={onConverse}
          onClose={() => setOpen(false)}
        />
      ) : null}
    </>
  );
}
