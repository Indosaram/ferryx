/**
 * The chat's one fenced code block (ovis grammar): a bordered card on the chat surface, a quiet
 * header with the fence language in mono and an icon-only copy control that morphs into a check,
 * a hairline under the header, and the highlighted body on the same surface.
 *
 * Long lines wrap by default because a phone has no room for a sideways scroller inside the
 * stream; the wrap toggle sits beside copy for the reader who wants columns kept.
 */
import React, { useEffect, useRef, useState } from "react";
import { AlertCircle, Check, Copy, WrapText } from "lucide-react";
import { copyTextToClipboard } from "../../../lib/clipboard";
import { cn } from "../../../lib/cn";
import { useChatDensity } from "../ChatDensityContext";
import { HighlightedCodeLines } from "./codeHighlight";

/** How long the copy icon stays a check: long enough to see, short enough to copy again. */
const COPIED_MS = 1400;

export interface ChatCodeBlockProps {
  readonly codeText: string;
  readonly language: string;
  readonly className?: string;
}

export const ChatCodeBlock: React.FC<ChatCodeBlockProps> = ({ codeText, language, className, ...props }) => {
  const density = useChatDensity();
  const [copied, setCopied] = useState(false);
  const [copyFailed, setCopyFailed] = useState(false);
  const [wrap, setWrap] = useState(true);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => () => {
    if (timerRef.current) clearTimeout(timerRef.current);
  }, []);

  const handleCopy = async (event: React.MouseEvent) => {
    event.stopPropagation();
    if (timerRef.current) clearTimeout(timerRef.current);
    const ok = await copyTextToClipboard(codeText);
    setCopied(ok);
    setCopyFailed(!ok);
    timerRef.current = setTimeout(() => {
      setCopied(false);
      setCopyFailed(false);
    }, COPIED_MS);
  };

  const isDiff = language === "diff" || language === "patch";
  const codeBody = isDiff
    ? codeText.split("\n").map((line, index) => (
        <span
          key={index}
          className={cn(
            "block",
            line.startsWith("+") && !line.startsWith("+++") && "bg-status-success/15",
            line.startsWith("-") && !line.startsWith("---") && "bg-chat-danger/15",
          )}
        >
          {line.length > 0 ? line : " "}
        </span>
      ))
    : <HighlightedCodeLines code={codeText} fenceLanguage={language} className="chat-markdown-codeblock w-full" />;

  const control = cn(
    "inline-flex items-center justify-center rounded-md text-chat-foreground-tertiary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
    density === "desktop" ? "size-7" : "size-11",
  );

  return (
    <div
      dir="ltr"
      data-testid="chat-code-block"
      className="chat-markdown-codeblock my-3 overflow-hidden rounded-xl border border-chat-border bg-chat-surface"
    >
      <div
        className={cn(
          "flex items-center justify-between gap-2 border-b border-chat-border pl-3.5 pr-1",
          density === "desktop" ? "h-9" : "h-11",
        )}
      >
        <span className="font-mono text-[12px] text-chat-foreground-tertiary">{language || "code"}</span>
        <span className="flex items-center">
          <button
            type="button"
            aria-pressed={wrap}
            aria-label="Wrap"
            title="Wrap long lines"
            onClick={() => setWrap((prev) => !prev)}
            className={cn(control, wrap && "text-chat-foreground-secondary")}
          >
            <WrapText aria-hidden="true" className="size-3.5" />
          </button>
          <button
            type="button"
            onClick={handleCopy}
            data-copied={copied ? "true" : undefined}
            aria-label={copied ? "Copied" : copyFailed ? "Copy failed" : "Copy code"}
            title={copied ? "Copied" : copyFailed ? "Copy failed" : "Copy code"}
            className={control}
          >
            {copied ? (
              <Check aria-hidden="true" className="size-3.5 text-status-success" />
            ) : copyFailed ? (
              <AlertCircle aria-hidden="true" className="size-3.5 text-chat-danger" />
            ) : (
              <Copy aria-hidden="true" className="size-3.5" />
            )}
          </button>
        </span>
        <span role="status" className="sr-only">
          {copied ? "Code copied" : copyFailed ? "Couldn't copy the code" : ""}
        </span>
      </div>
      <div
        className={cn(
          "px-3.5 py-3 font-mono text-[0.8125rem] leading-[1.65] text-chat-foreground",
          wrap ? "whitespace-pre-wrap break-words" : "overflow-x-auto scrollbar-sleek",
        )}
      >
        <pre dir="ltr" className={cn("!m-0 !bg-transparent !p-0", wrap && "whitespace-pre-wrap break-words")}>
          <code className={className} {...props}>
            {codeBody}
          </code>
        </pre>
      </div>
    </div>
  );
};
