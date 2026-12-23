import { forwardRef, useEffect, useRef, type KeyboardEvent } from "react";

const PAGE_KEYS = new Set([
  "Enter", "Backspace", "Tab", "Escape", "Delete", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight",
  "PageUp", "PageDown", "Home", "End",
]);
const HANGUL_AT_END = /[\u1100-\u11ff\u3130-\u318f\uac00-\ud7a3]$/;
/** How long a syllable that may still change waits before it is sent. */
const SYLLABLE_SETTLE_MS = 400;

/**
 * The hidden field that takes the keyboard while the page is focused, so the system input method
 * composes here and only finished text reaches the page.
 */
export const RemoteBrowserKeyboard = forwardRef<HTMLTextAreaElement, {
  onText: (text: string) => void;
  onKey: (key: string) => void;
}>(function RemoteBrowserKeyboard({ onText, onKey }, ref) {
  const composing = useRef(false);
  const sent = useRef(0);
  const settle = useRef<ReturnType<typeof setTimeout> | null>(null);
  const clearSettle = () => {
    if (settle.current !== null) clearTimeout(settle.current);
    settle.current = null;
  };
  useEffect(() => clearSettle, []);

  const flush = (field: HTMLTextAreaElement) => {
    clearSettle();
    const text = field.value.slice(sent.current);
    field.value = "";
    sent.current = 0;
    if (text) onText(text);
  };
  const handleInput = (field: HTMLTextAreaElement) => {
    if (composing.current) return;
    // WebKit's Korean input rewrites the last syllable in place without composition events.
    if (!HANGUL_AT_END.test(field.value)) {
      flush(field);
      return;
    }
    const finished = field.value.slice(sent.current, -1);
    sent.current += finished.length;
    if (finished) onText(finished);
    clearSettle();
    settle.current = setTimeout(() => flush(field), SYLLABLE_SETTLE_MS);
  };
  const handleKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (composing.current || event.nativeEvent.isComposing || event.keyCode === 229) return;
    if (event.metaKey || event.ctrlKey || event.altKey || !PAGE_KEYS.has(event.key)) return;
    event.preventDefault();
    event.stopPropagation();
    flush(event.currentTarget);
    onKey(event.key);
  };
  return (
    <textarea
      ref={ref}
      data-testid="remote-browser-keyboard"
      aria-label="Type into the page"
      autoCapitalize="none"
      autoCorrect="off"
      spellCheck={false}
      className="pointer-events-none absolute bottom-0 left-0 size-px resize-none border-0 p-0 opacity-0 outline-none"
      onCompositionStart={() => {
        composing.current = true;
      }}
      onCompositionEnd={(event) => {
        composing.current = false;
        flush(event.currentTarget);
      }}
      onInput={(event) => handleInput(event.currentTarget)}
      onKeyDown={handleKeyDown}
      onBlur={(event) => {
        composing.current = false;
        flush(event.currentTarget);
      }}
    />
  );
});
