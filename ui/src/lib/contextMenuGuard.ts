const NON_TEXT_INPUT_TYPES = new Set([
  "button",
  "checkbox",
  "color",
  "file",
  "hidden",
  "image",
  "radio",
  "range",
  "reset",
  "submit",
]);

const INTERNAL_FOCUS_SINK_SELECTOR =
  '[data-testid="native-terminal-focus-sink"], [data-testid="browser-offscreen-keyboard"]';

const CONTENT_EDITABLE_SELECTOR =
  '[contenteditable="true"], [contenteditable=""], [contenteditable="plaintext-only"]';

function normalizeTargetElement(target: EventTarget | null): Element | null {
  if (target instanceof Element) return target;
  if (target instanceof Node) return target.parentElement;
  return null;
}

function isEditableTarget(target: Element): boolean {
  if (target.closest(INTERNAL_FOCUS_SINK_SELECTOR)) return false;
  const input = target.closest("input");
  if (input) {
    const type = (input.getAttribute("type") ?? "text").toLowerCase();
    return !NON_TEXT_INPUT_TYPES.has(type);
  }
  if (target.closest("textarea")) return true;
  if (target instanceof HTMLElement && target.isContentEditable) return true;
  return Boolean(target.closest(CONTENT_EDITABLE_SELECTOR));
}

export function hasSelectionAtPoint(
  target: Element | null,
  clientX: number,
  clientY: number,
  container?: Element | null,
): boolean {
  if (typeof window === "undefined" || typeof window.getSelection !== "function") return false;
  const selection = window.getSelection();
  if (!selection || selection.isCollapsed || selection.rangeCount === 0) return false;
  if (!selection.toString().trim()) return false;
  const range = selection.getRangeAt(0);
  if (container) {
    const intersects =
      typeof range.intersectsNode === "function"
        ? range.intersectsNode(container)
        : container.contains(range.commonAncestorContainer) ||
          range.commonAncestorContainer.contains(container);
    if (!intersects) return false;
  }
  // Keyboard-triggered contextmenu events (Shift+F10 / ContextMenu key) often arrive at (0, 0).
  if (clientX === 0 && clientY === 0) {
    if (!target) return false;
    return (
      target.contains(range.commonAncestorContainer) ||
      range.commonAncestorContainer.contains(target)
    );
  }
  const rects = typeof range.getClientRects === "function" ? Array.from(range.getClientRects()) : [];
  const candidates = rects.length > 0 ? rects : [range.getBoundingClientRect()];
  const pad = 4;
  return candidates.some(
    (rect) =>
      rect.width > 0 &&
      rect.height > 0 &&
      clientX >= rect.left - pad &&
      clientX <= rect.right + pad &&
      clientY >= rect.top - pad &&
      clientY <= rect.bottom + pad,
  );
}

export function installContextMenuGuard(isDesktop: boolean): () => void {
  if (!isDesktop) return () => {};

  const handleContextMenu = (event: MouseEvent) => {
    if (event.defaultPrevented) return;
    const target = normalizeTargetElement(event.target);
    if (!target) {
      event.preventDefault();
      return;
    }
    if (target.closest('[data-context-menu="allow"]')) return;
    if (isEditableTarget(target)) return; // Allow native text edit / spellcheck context menu
    if (hasSelectionAtPoint(target, event.clientX, event.clientY)) return; // Allow copying selected text
    if (import.meta.env.DEV && event.altKey) return; // Alt+RightClick in DEV allows Inspect Element
    event.preventDefault();
  };
  window.addEventListener("contextmenu", handleContextMenu);
  return () => window.removeEventListener("contextmenu", handleContextMenu);
}
