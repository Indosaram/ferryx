// Maho Inline Autocomplete floating composer (`role="dialog"`, triggered via
// `Cmd/Ctrl+J` or toolbar button). Strictly enforces `evaluateAutocompleteField`
// so password, OTP, payment card, and private-tab fields are always refused.

import {
  AlertCircle,
  Check,
  LoaderCircle,
  Lock,
  RefreshCw,
  Wand2,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  buildInlineAutocompletePrompt,
  evaluateAutocompleteField,
  generateLocalAutocompleteSuggestion,
  INLINE_AUTOCOMPLETE_MODES,
  type InlineAutocompleteFieldContext,
  type InlineAutocompleteMode,
} from "../../../lib/browserInlineAutocomplete";
import { extractParityError } from "../../../lib/browserParityIpc";
import { focusAppWebview } from "../../../lib/browserTauri";

export type InlineAutocompleteGenerateRequest = {
  mode: InlineAutocompleteMode;
  field: InlineAutocompleteFieldContext;
  instruction: string;
  prompt: string;
};

export type MahoInlineAutocompleteProps = {
  open: boolean;
  field: InlineAutocompleteFieldContext | null;
  onClose: () => void;
  onAccept: (text: string, mode: InlineAutocompleteMode) => void | Promise<void>;
  onGenerate?: (request: InlineAutocompleteGenerateRequest) => Promise<string> | string;
};

export function MahoInlineAutocomplete({
  open,
  field,
  onClose,
  onAccept,
  onGenerate,
}: MahoInlineAutocompleteProps) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const seqRef = useRef(0);

  const [mode, setMode] = useState<InlineAutocompleteMode>("draft");
  const [instruction, setInstruction] = useState("");
  const [suggestion, setSuggestion] = useState("");
  const [generating, setGenerating] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const eligibility = useMemo(() => evaluateAutocompleteField(field), [field]);

  const runGenerate = useCallback(
    async (nextMode: InlineAutocompleteMode, nextInstruction: string) => {
      if (!field || !eligibility.allowed) {
        setSuggestion("");
        return;
      }
      const seq = ++seqRef.current;
      setGenerating(true);
      setError(null);
      try {
        const prompt = buildInlineAutocompletePrompt({
          mode: nextMode,
          field,
          instruction: nextInstruction,
        });
        const result = onGenerate
          ? await onGenerate({ mode: nextMode, field, instruction: nextInstruction, prompt })
          : generateLocalAutocompleteSuggestion({ mode: nextMode, field, instruction: nextInstruction });
        if (seq !== seqRef.current) return;
        setSuggestion(result);
      } catch (err) {
        if (seq !== seqRef.current) return;
        setError(extractParityError(err, "Could not generate suggestion.").message);
        setSuggestion("");
      } finally {
        if (seq === seqRef.current) setGenerating(false);
      }
    },
    [eligibility.allowed, field, onGenerate],
  );

  useEffect(() => {
    if (!open) {
      seqRef.current += 1;
      setGenerating(false);
      setError(null);
      return;
    }
    dialogRef.current?.focus();
    void focusAppWebview()
      .catch(() => undefined)
      .then(() => dialogRef.current?.focus());

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      onClose();
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [onClose, open]);

  useEffect(() => {
    if (!open) return;
    if (!eligibility.allowed) {
      setSuggestion("");
      return;
    }
    void runGenerate(mode, instruction);
  }, [eligibility.allowed, instruction, mode, open, runGenerate]);

  if (!open) return null;

  const handleAccept = async () => {
    if (!eligibility.allowed || !suggestion.trim() || generating) return;
    setError(null);
    try {
      await Promise.resolve(onAccept(suggestion, mode));
      onClose();
    } catch (err) {
      setError(extractParityError(err, "Failed to insert suggestion.").message);
    }
  };

  return (
    <div
      ref={dialogRef}
      role="dialog"
      aria-modal="true"
      aria-label="Inline autocomplete"
      data-testid="maho-inline-autocomplete"
      data-native-terminal-occlusion="rect"
      tabIndex={-1}
      className="fixed bottom-6 left-1/2 z-50 w-[440px] max-w-[calc(100vw-2rem)] -translate-x-1/2 overflow-hidden rounded-xl border border-border bg-popover text-popover-foreground shadow-2xl outline-none"
    >
      <header className="flex items-center justify-between border-b border-border px-3 py-2">
        <div className="flex items-center gap-1.5 text-xs font-semibold">
          <Wand2 className="size-3.5 text-primary" aria-hidden="true" />
          <span>Inline Autocomplete</span>
        </div>
        <button
          type="button"
          aria-label="Dismiss inline autocomplete"
          onClick={onClose}
          className="inline-flex size-5 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground"
        >
          <X className="size-3.5" aria-hidden="true" />
        </button>
      </header>

      {!eligibility.allowed ? (
        <div
          role="status"
          data-testid="maho-inline-autocomplete-blocked"
          data-refusal-reason={eligibility.reason}
          className="flex flex-col gap-3 p-4"
        >
          <div className="flex items-start gap-2 rounded-lg border border-border bg-muted/50 p-3 text-xs">
            <Lock className="mt-0.5 size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
            <div className="min-w-0 flex-1">
              <div className="font-medium">Autocomplete unavailable for this field</div>
              <p className="mt-0.5 text-[11px] text-muted-foreground">{eligibility.message}</p>
            </div>
          </div>
          <div className="flex justify-end">
            <button
              type="button"
              onClick={onClose}
              className="h-7 rounded-md border border-border px-3 text-xs font-medium hover:bg-accent"
            >
              Dismiss
            </button>
          </div>
        </div>
      ) : (
        <div className="flex flex-col gap-2.5 p-3">
          <div role="radiogroup" aria-label="Autocomplete mode" className="flex flex-wrap gap-1">
            {INLINE_AUTOCOMPLETE_MODES.map((entry) => {
              const selected = entry.id === mode;
              return (
                <button
                  key={entry.id}
                  type="button"
                  role="radio"
                  aria-checked={selected}
                  data-testid={`maho-autocomplete-mode-${entry.id}`}
                  onClick={() => setMode(entry.id)}
                  className={`rounded-full px-2.5 py-1 text-[11px] font-medium transition-colors ${
                    selected
                      ? "bg-primary text-primary-foreground"
                      : "bg-muted/70 text-muted-foreground hover:bg-accent hover:text-foreground"
                  }`}
                >
                  {entry.label}
                </button>
              );
            })}
          </div>

          <input
            type="text"
            aria-label="Optional instruction"
            placeholder="Optional instruction (e.g. mention Friday deadline)…"
            value={instruction}
            onChange={(event) => setInstruction(event.target.value)}
            className="h-8 rounded-md border border-border bg-background px-2.5 text-xs text-foreground outline-none focus:ring-1 focus:ring-ring"
          />

          {error ? (
            <div
              role="alert"
              data-testid="maho-inline-autocomplete-error"
              className="flex items-start gap-1.5 rounded-md border border-destructive/40 bg-destructive/10 px-2.5 py-2 text-[11px] text-destructive"
            >
              <AlertCircle className="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
              <span>{error}</span>
            </div>
          ) : null}

          <div
            data-testid="maho-inline-autocomplete-preview"
            aria-live="polite"
            className="min-h-[68px] rounded-lg border border-border bg-muted/40 p-2.5 text-xs leading-relaxed text-foreground"
          >
            {generating ? (
              <div className="flex items-center gap-2 text-muted-foreground">
                <LoaderCircle className="size-3.5 animate-spin" aria-hidden="true" />
                <span>Generating suggestion…</span>
              </div>
            ) : (
              suggestion || <span className="text-muted-foreground">No suggestion yet.</span>
            )}
          </div>

          <div className="flex items-center justify-between gap-2 pt-0.5">
            <button
              type="button"
              disabled={generating}
              onClick={() => void runGenerate(mode, instruction)}
              className="inline-flex h-7 items-center gap-1 rounded-md border border-border px-2.5 text-xs font-medium hover:bg-accent disabled:opacity-40"
            >
              <RefreshCw className="size-3" aria-hidden="true" />
              <span>Regenerate</span>
            </button>
            <div className="flex items-center gap-1.5">
              <button
                type="button"
                onClick={onClose}
                className="h-7 rounded-md px-2.5 text-xs text-muted-foreground hover:bg-accent hover:text-foreground"
              >
                Dismiss
              </button>
              <button
                type="button"
                disabled={generating || !suggestion.trim()}
                data-testid="maho-inline-autocomplete-accept"
                onClick={() => void handleAccept()}
                className="inline-flex h-7 items-center gap-1 rounded-md bg-primary px-3 text-xs font-medium text-primary-foreground transition-opacity disabled:opacity-40"
              >
                <Check className="size-3.5" aria-hidden="true" />
                <span>Accept</span>
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
