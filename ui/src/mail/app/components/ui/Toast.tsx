import { toast as sonnerToast, Toaster as SonnerToaster, type ExternalToast, type ToasterProps } from "sonner";
import { isMobile } from "../../utils/platform";
import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { ChevronDown, ChevronUp } from "lucide-react";
import { useToastTheme } from "../../../../components/ui/sonner";
import { mailErrorInfo } from "../../mail_errors";
import { useMailToasterId } from "../../pane_scope";

export type ToastType = "success" | "error" | "warning" | "info";

export interface StructuredMessage {
  summary: string;
  detail: string;
}

const TOAST_FN: Record<ToastType, typeof sonnerToast.success> = {
  success: sonnerToast.success,
  error: sonnerToast.error,
  warning: sonnerToast.warning,
  info: sonnerToast.info,
};

/**
 * A failed backend call as a toast: the localized `summary` the user reads, with the backend's
 * structured `{ code, message, details }` behind "details" instead of the raw message up front.
 */
export function errorToastMessage(error: unknown, summary: string): StructuredMessage {
  const info = mailErrorInfo(error);
  const lines = [info.code !== "UNKNOWN" ? info.code : null, info.message || null];
  if (Object.keys(info.details).length > 0) lines.push(JSON.stringify(info.details, null, 2));
  const detail = lines.filter(Boolean).join("\n");
  return { summary, detail };
}

function StructuredToast({ summary, detail }: StructuredMessage) {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(false);

  return (
    <div className="flex flex-col gap-1 text-sm w-full" data-testid="structured-toast">
      <div className="flex items-center justify-between font-semibold gap-2">
        <span>{summary}</span>
        <button
          type="button"
          onClick={(e) => {
            e.stopPropagation();
            setExpanded(!expanded);
          }}
          className="mail-pressable flex h-6 w-6 shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground"
          aria-label={expanded ? t("toast.collapseDetails") : t("toast.expandDetails")}
          aria-expanded={expanded}
        >
          {expanded ? <ChevronUp className="h-4 w-4" /> : <ChevronDown className="h-4 w-4" />}
        </button>
      </div>
      {expanded && (
        <pre className="mt-1 max-h-40 overflow-y-auto rounded bg-muted/50 p-2 font-mono text-xs text-muted-foreground whitespace-pre-wrap break-all">
          {detail}
        </pre>
      )}
    </div>
  );
}

function toastFn(
  type: ToastType,
  message: string | StructuredMessage,
  title?: string,
  toasterId?: string,
) {
  const fn = TOAST_FN[type];
  const options: ExternalToast = toasterId ? { toasterId } : {};
  if (typeof message === "object" && message !== null && "summary" in message) {
    if (!message.detail) {
      fn(message.summary, options);
      return;
    }
    fn(<StructuredToast summary={message.summary} detail={message.detail} />, options);
  } else {
    if (title) {
      fn(title, { ...options, description: message as string });
    } else {
      fn(message as string, options);
    }
  }
}

/** Toasts of this mail pane: they show in its own toaster only, never the app's or another pane's. */
export function useToast() {
  const toasterId = useMailToasterId();
  return useMemo(() => ({
    toast: (type: ToastType, message: string | StructuredMessage, title?: string) => toastFn(type, message, title, toasterId),
    /** A toast with one action button (Undo); it stays up for `durationMs`. */
    toastAction: (type: ToastType, message: string, action: { label: string; onClick: () => void }, durationMs: number) =>
      TOAST_FN[type](message, { toasterId, duration: durationMs, action }),
  }), [toasterId]);
}

export function Toaster(props: ToasterProps) {
  return <ToasterBase {...props} />;
}

function ToasterBase(props: ToasterProps) {
  const { t } = useTranslation();
  const toasterId = useMailToasterId();
  // Follow the app theme: sonner otherwise defaults to light inside a dark Ferryx.
  const theme = useToastTheme();
  return (
    <SonnerToaster
      theme={theme}
      {...props}
      id={toasterId}
      // The app's own toaster already owns sonner's Alt+T focus key.
      hotkey={[]}
      containerAriaLabel={t("toast.region")}
      // The mail pane is the containing block of this fixed toaster, so it sits in the pane's
      // corner. Its list is a polite live region, so screen readers announce each toast.
      position={isMobile() ? "top-center" : "bottom-right"}
      offset={isMobile() ? "calc(env(safe-area-inset-top) + 12px)" : 16}
    />
  );
}
