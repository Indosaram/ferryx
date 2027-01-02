import { useState, useRef, useEffect, useCallback } from "react";
import { Sparkles, Undo2, Loader2, ChevronDown } from "lucide-react";
import { useTranslation } from "react-i18next";
import * as api from "../../api";
import { errorToastMessage, useToast } from "../ui/Toast";

interface ToneAdjustButtonProps {
  body: string;
  bodyHtml?: string;
  splitBody?: (text: string, html: string) => { userText: string; signatureText: string; quoteText: string; signatureHtml: string; quoteHtml: string };
  setBody: (text: string) => void;
  setBodyHtml?: (html: string) => void;
  plainTextToHtml: (text: string) => string;
}

type ToneType = "professional" | "friendly" | "concise" | "formal";

export function ToneAdjustButton({
  body,
  bodyHtml,
  splitBody,
  setBody,
  setBodyHtml,
  plainTextToHtml,
}: ToneAdjustButtonProps) {
  const { toast } = useToast();
  const { t } = useTranslation();
  const toneLabel = useCallback((tone: ToneType) => t(`compose.tone.${tone}`), [t]);
  const [loading, setLoading] = useState(false);
  const currentBodyRef = useRef(body);
  currentBodyRef.current = body;
  const currentHtmlRef = useRef(bodyHtml);
  currentHtmlRef.current = bodyHtml;
  const [previousHtml, setPreviousHtml] = useState<string | null>(null);
  const inFlightRef = useRef(false);
  const [previousBody, setPreviousBody] = useState<string | null>(null);
  // The body text produced by the last rewrite (or undo). Undo is only safe
  // while the draft still equals it; any later edit would be discarded.
  const [rewrittenBody, setRewrittenBody] = useState<string | null>(null);
  const canUndo = previousBody !== null && rewrittenBody === body;
  const [isOpen, setIsOpen] = useState(false);
  const dropdownRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    function handleClickOutside(event: MouseEvent) {
      if (dropdownRef.current && !dropdownRef.current.contains(event.target as Node)) {
        setIsOpen(false);
      }
    }
    document.addEventListener("mousedown", handleClickOutside);
    return () => document.removeEventListener("mousedown", handleClickOutside);
  }, []);

  useEffect(() => {
    if (!isOpen) return;
    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        setIsOpen(false);
      }
    }
    document.addEventListener("keydown", handleKeyDown);
    return () => document.removeEventListener("keydown", handleKeyDown);
  }, [isOpen]);

  useEffect(() => {
    if (!isOpen) return;
    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        setIsOpen(false);
      }
    }
    document.addEventListener("keydown", handleKeyDown, true);
    return () => document.removeEventListener("keydown", handleKeyDown, true);
  }, [isOpen]);

  const handleAdjust = useCallback(async (tone: ToneType) => {
    if (inFlightRef.current) return;
    if (!body.trim()) {
      toast("error", t("compose.tone.needsText"));
      return;
    }

    setIsOpen(false);
    setLoading(true);
    inFlightRef.current = true;
    try {
      const parts = splitBody?.(body, bodyHtml ?? "");
      const result = await api.adjustTone({
        text: parts?.userText ?? body,
        tone,
      });
      if (currentBodyRef.current !== body || currentHtmlRef.current !== bodyHtml) {
        toast("error", t("compose.tone.changedDuringRewrite"));
        return;
      }
      setPreviousBody(body);
      setPreviousHtml(bodyHtml ?? plainTextToHtml(body));
      const nextBody = result.adjusted_text + (parts?.signatureText ?? "") + (parts?.quoteText ?? "");
      setRewrittenBody(nextBody);
      setBody(nextBody);
      if (setBodyHtml) {
        setBodyHtml(plainTextToHtml(result.adjusted_text) + (parts?.signatureHtml ?? "") + (parts?.quoteHtml ?? ""));
      }
      toast("success", t("compose.tone.adjusted", { tone: toneLabel(tone) }));
    } catch (err) {
      toast("error", errorToastMessage(err, t("compose.tone.failed")));
    } finally {
      inFlightRef.current = false;
      setLoading(false);
    }
  }, [body, bodyHtml, splitBody, toast, setBody, setBodyHtml, plainTextToHtml, t, toneLabel]);

  useEffect(() => {
    const handleAdjustToneEvent = (e: Event) => {
      const customEvent = e as CustomEvent<{ tone?: ToneType }>;
      const targetTone = customEvent.detail?.tone ?? "professional";
      void handleAdjust(targetTone);
    };

    window.addEventListener("maho-adjust-tone", handleAdjustToneEvent);
    return () => {
      window.removeEventListener("maho-adjust-tone", handleAdjustToneEvent);
    };
  }, [handleAdjust]);

  const handleUndo = useCallback(() => {
    if (canUndo && previousBody !== null) {
      const current = body;
      setRewrittenBody(previousBody);
      setBody(previousBody);
      if (setBodyHtml) {
        setBodyHtml(previousHtml ?? plainTextToHtml(previousBody));
      }
      setPreviousBody(current); // Toggle redo
      setPreviousHtml(bodyHtml ?? plainTextToHtml(current));
      toast("success", t("compose.tone.undone"));
    }
  }, [body, bodyHtml, canUndo, previousHtml, previousBody, toast, setBody, setBodyHtml, plainTextToHtml, t]);

  return (
    <div className="relative flex items-center gap-1.5" ref={dropdownRef} data-testid="tone-adjust-container">
      <button
        type="button"
        onClick={() => setIsOpen(!isOpen)}
        disabled={loading}
        className="mail-pressable flex h-10 pointer-coarse:h-11 items-center gap-1.5 rounded-lg px-3 text-sm text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-50"
        aria-label={t("compose.tone.rewriteMessage")}
      >
        {loading ? (
          <Loader2 size={14} className="animate-spin text-primary" />
        ) : (
          <Sparkles size={14} className="text-primary" />
        )}
        <span>{t("compose.tone.rewrite")}</span>
        <ChevronDown size={12} className="opacity-60" />
      </button>

      {isOpen && (
        <div className="absolute top-full left-0 z-50 mt-1 w-40 rounded-xl border border-border bg-background p-1.5 shadow-lg animate-in fade-in slide-in-from-top-1 duration-150">
          {(["professional", "friendly", "concise", "formal"] as ToneType[]).map((tone) => (
            <button
              key={tone}
              type="button"
              onClick={() => void handleAdjust(tone)}
              className="flex h-8 pointer-coarse:h-11 w-full items-center rounded-md px-2.5 text-left text-sm text-foreground hover:bg-surface-hover capitalize transition-colors"
            >
              {toneLabel(tone)}
            </button>
          ))}
        </div>
      )}

      {canUndo && (
        <button
          type="button"
          onClick={handleUndo}
          className="mail-pressable flex h-10 w-10 items-center justify-center rounded-lg text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring pointer-coarse:h-11 pointer-coarse:w-11"
          title={t("compose.tone.undoRewrite")}
          aria-label={t("compose.tone.undoAria")}
        >
          <Undo2 size={14} />
        </button>
      )}
    </div>
  );
}
