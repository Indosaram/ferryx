import { Phone } from "lucide-react";
import { useState } from "react";
import { createPortal } from "react-dom";

import { cn } from "../../lib/cn";
import type { UnifiedSupervisorClient, UnifiedSupervisorView } from "../../lib/unifiedSupervisor";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { desktopVoicePort } from "../../lib/voiceCallPort";
import { VoiceCallSurface } from "./VoiceCallSurface";

function CallOverlay({
  view,
  client,
  projectId,
  port,
  onConverse,
  onClose,
}: {
  view: UnifiedSupervisorView | null;
  client: UnifiedSupervisorClient | null;
  projectId: string | null;
  port?: (() => VoiceCallPort) | null;
  onConverse?: (text: string) => Promise<string>;
  onClose: () => void;
}) {
  const [voice] = useState<VoiceCallPort | null>(() => {
    if (port === null) return null;
    return (port ?? desktopVoicePort)();
  });
  return createPortal(
    <VoiceCallSurface
      view={view}
      client={client}
      projectId={projectId}
      port={voice}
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
  onConverse,
  variant = "icon",
  className,
}: {
  view: UnifiedSupervisorView | null;
  client: UnifiedSupervisorClient | null;
  projectId: string | null;
  port?: (() => VoiceCallPort) | null;
  onConverse?: (text: string) => Promise<string>;
  variant?: "icon" | "pill" | "mobile";
  className?: string;
}) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button
        type="button"
        onClick={() => setOpen(true)}
        aria-label="Start a voice call with the supervisor"
        title="Call the supervisor"
        data-testid="supervisor-call"
        className={cn(
          variant === "pill"
            ? "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-[7px] bg-primary/15 px-2.5 text-[12.5px] font-semibold text-status-working transition-colors hover:bg-primary/25 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            : variant === "mobile"
              ? "grid size-11 shrink-0 place-items-center rounded-full text-status-working transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              : "inline-flex size-5 shrink-0 items-center justify-center rounded text-muted-foreground hover:bg-white/[0.08] hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          className,
        )}
      >
        {variant === "mobile" ? (
          <span className="grid size-[34px] place-items-center rounded-full bg-primary/15">
            <Phone className="size-4" aria-hidden />
          </span>
        ) : (
          <>
            <Phone className={variant === "pill" ? "size-3.5" : "size-3"} aria-hidden />
            {variant === "pill" ? <span>Call supervisor</span> : null}
          </>
        )}
      </button>
      {open ? (
        <CallOverlay
          view={view}
          client={client}
          projectId={projectId}
          port={port}
          onConverse={onConverse}
          onClose={() => setOpen(false)}
        />
      ) : null}
    </>
  );
}
