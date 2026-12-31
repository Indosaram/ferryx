import { AlertTriangle, FileText, ShieldAlert } from "lucide-react";

import { Button } from "./ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "./ui/dialog";

export type PasteHazard =
  | "nul_byte"
  | "bracketed_paste_end"
  | "bracketed_paste_start"
  | "control_sequence";

export type PasteDecision =
  | { kind: "clean"; text: string }
  | {
      kind: "dangerous";
      raw: string;
      sanitized: string;
      preview: string;
      reasons: PasteHazard[];
    }
  | {
      kind: "large";
      bytes: number;
      text: string;
      lineCount: number;
    };

export type PasteConfirmDialogProps = {
  open: boolean;
  decision: Exclude<PasteDecision, { kind: "clean" }> | null;
  onPasteSanitized: (text: string) => void;
  onPasteRaw: (text: string) => void;
  onCancel: () => void;
};

const HAZARD_LABELS: Record<PasteHazard, string> = {
  nul_byte: "Embedded NUL byte",
  bracketed_paste_end: "Bracketed paste end sequence",
  bracketed_paste_start: "Nested bracketed paste start sequence",
  control_sequence: "Control characters (ESC/C0/C1)",
};

const LARGE_PREVIEW_MAX_CHARS = 480;

function formatBytes(bytes: number): string {
  if (bytes >= 1024 * 1024) {
    return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
  }
  return `${(bytes / 1024).toFixed(1)} KiB`;
}

export function PasteConfirmDialog({
  open,
  decision,
  onPasteSanitized,
  onPasteRaw,
  onCancel,
}: PasteConfirmDialogProps) {
  if (!decision) {
    return null;
  }

  const isDangerous = decision.kind === "dangerous";

  return (
    <Dialog
      open={open}
      onOpenChange={(nextOpen) => {
        if (!nextOpen) {
          onCancel();
        }
      }}
    >
      <DialogContent className="max-w-lg border-border bg-card">
        {isDangerous ? (
          <div className="space-y-4">
            <div className="flex items-start gap-2.5 pr-6">
              <ShieldAlert
                className="mt-0.5 size-4 shrink-0 text-status-warning"
                aria-hidden="true"
              />
              <div className="space-y-1">
                <DialogTitle className="text-foreground">
                  Confirm unsafe paste
                </DialogTitle>
                <DialogDescription className="text-[12px] text-muted-foreground">
                  This clipboard text contains sequences that could escape bracketed paste or execute unexpected terminal actions.
                </DialogDescription>
              </div>
            </div>

            <div className="flex flex-wrap gap-1.5" role="list" aria-label="Detected paste hazards">
              {decision.reasons.map((reason) => (
                <span
                  key={reason}
                  role="listitem"
                  className="inline-flex items-center gap-1 rounded-md border border-border bg-background/60 px-2 py-0.5 text-[11px] font-medium text-status-warning"
                >
                  <AlertTriangle className="size-3 shrink-0" aria-hidden="true" />
                  {HAZARD_LABELS[reason]}
                </span>
              ))}
            </div>

            <div className="space-y-1">
              <p className="text-[11px] font-medium text-muted-foreground">
                Preview (control characters shown as visible symbols)
              </p>
              <pre
                data-testid="paste-preview"
                className="max-h-48 overflow-auto whitespace-pre-wrap break-all rounded-md border border-border bg-background p-2.5 font-mono text-[12px] text-foreground"
              >
                {decision.preview}
              </pre>
            </div>

            <div className="flex flex-wrap items-center justify-end gap-2 pt-1">
              <Button type="button" variant="outline" size="sm" onClick={onCancel}>
                Cancel
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="border-status-warning/40 text-status-warning hover:bg-surface-hover"
                onClick={() => onPasteRaw(decision.raw)}
              >
                Paste Raw
              </Button>
              <Button
                type="button"
                size="sm"
                onClick={() => onPasteSanitized(decision.sanitized)}
              >
                Paste Sanitized
              </Button>
            </div>
          </div>
        ) : (
          <div className="space-y-4">
            <div className="flex items-start gap-2.5 pr-6">
              <FileText
                className="mt-0.5 size-4 shrink-0 text-status-warning"
                aria-hidden="true"
              />
              <div className="space-y-1">
                <DialogTitle className="text-foreground">
                  Confirm large paste
                </DialogTitle>
                <DialogDescription className="text-[12px] text-muted-foreground">
                  This clipboard payload is {formatBytes(decision.bytes)} across {decision.lineCount.toLocaleString("en-US")} {decision.lineCount === 1 ? "line" : "lines"}.
                </DialogDescription>
              </div>
            </div>

            <pre
              data-testid="paste-preview"
              className="max-h-40 overflow-auto whitespace-pre-wrap break-all rounded-md border border-border bg-background p-2.5 font-mono text-[12px] text-muted-foreground"
            >
              {decision.text.length > LARGE_PREVIEW_MAX_CHARS
                ? `${decision.text.slice(0, LARGE_PREVIEW_MAX_CHARS)}…`
                : decision.text}
            </pre>

            <div className="flex items-center justify-end gap-2 pt-1">
              <Button type="button" variant="outline" size="sm" onClick={onCancel}>
                Cancel
              </Button>
              <Button
                type="button"
                size="sm"
                onClick={() => onPasteRaw(decision.text)}
              >
                Paste All
              </Button>
            </div>
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}
