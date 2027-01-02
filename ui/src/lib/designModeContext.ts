import type { ExternalChromeAuthWallSignal, PickedElementPayload } from "./browserTauri";

/** Window event emitted when "Inspect for Agent" captures an element context chip. */
export const BROWSER_DESIGN_ELEMENT_PICKED_EVENT = "ferryx:browser-design-element-picked";

/** Window event emitted when an opt-in external Chrome tab hits an auth wall. */
export const EXTERNAL_CHROME_AUTH_WALL_EVENT = "ferryx:external-chrome-auth-wall";

export type DesignElementContextChip = {
  id: string;
  browserId: string;
  payload: PickedElementPayload;
  capturedAtMs: number;
};

const MAX_CHIP_LABEL_LEN = 48;
const MAX_PROMPT_HTML_CHARS = 4096;
const MAX_PROMPT_STYLE_ENTRIES = 16;

export function createDesignElementChip(
  browserId: string,
  payload: PickedElementPayload,
): DesignElementContextChip {
  const id =
    typeof globalThis.crypto?.randomUUID === "function"
      ? `el-${globalThis.crypto.randomUUID()}`
      : `el-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`;
  return {
    id,
    browserId,
    payload,
    capturedAtMs: Date.now(),
  };
}

/** Compact chip label such as `button.primary` or `<button>` bounded for toolbar/composer chips. */
export function formatElementChipLabel(payload: PickedElementPayload): string {
  const raw = payload.selector?.trim() || `<${payload.tagName || "element"}>`;
  if (raw.length <= MAX_CHIP_LABEL_LEN) return raw;
  return `${raw.slice(0, MAX_CHIP_LABEL_LEN - 1)}…`;
}

export function formatElementDimensions(payload: PickedElementPayload): string {
  const { width, height } = payload.boundingRect;
  return `${Math.round(width)}×${Math.round(height)}`;
}

/** Formats a structured, bounded context block delivered to the active agent / Chat View composer. */
export function formatElementContextPrompt(payload: PickedElementPayload): string {
  const lines: string[] = [
    `<inspected-element selector="${payload.selector}" tag="${payload.tagName}">`,
  ];
  if (payload.pageTitle || payload.pageUrl) {
    lines.push(
      `Page: ${payload.pageTitle ? `${payload.pageTitle} (${payload.pageUrl})` : payload.pageUrl}`,
    );
  }
  const { x, y, width, height } = payload.boundingRect;
  lines.push(
    `Bounds: x=${Math.round(x)}, y=${Math.round(y)}, width=${Math.round(width)}, height=${Math.round(height)}`,
  );
  if (payload.elementRef) {
    lines.push(`Ref: ${payload.elementRef}`);
  }
  const styles = Object.entries(payload.computedStyles ?? {}).slice(0, MAX_PROMPT_STYLE_ENTRIES);
  if (styles.length > 0) {
    lines.push(
      `Styles: ${styles.map(([prop, value]) => `${prop}: ${value}`).join("; ")}`,
    );
  }
  if (payload.outerHtml) {
    const html =
      payload.outerHtml.length > MAX_PROMPT_HTML_CHARS
        ? `${payload.outerHtml.slice(0, MAX_PROMPT_HTML_CHARS)}...[truncated]`
        : payload.outerHtml;
    lines.push("HTML:", html);
  }
  if (payload.screenshotPngBase64) {
    lines.push("Screenshot: cropped element PNG attached");
  }
  lines.push("</inspected-element>");
  return lines.join("\n");
}

type ChipListener = (chip: DesignElementContextChip) => void;
const chipListeners = new Set<ChipListener>();

export function dispatchDesignElementContext(chip: DesignElementContextChip): void {
  for (const listener of [...chipListeners]) {
    listener(chip);
  }
  if (typeof window !== "undefined") {
    window.dispatchEvent(
      new CustomEvent<DesignElementContextChip>(BROWSER_DESIGN_ELEMENT_PICKED_EVENT, {
        detail: chip,
      }),
    );
  }
}

export function subscribeDesignElementContext(listener: ChipListener): () => void {
  chipListeners.add(listener);
  return () => {
    chipListeners.delete(listener);
  };
}

type AuthWallListener = (signal: ExternalChromeAuthWallSignal) => void;
const authWallListeners = new Set<AuthWallListener>();

export function dispatchExternalChromeAuthWall(signal: ExternalChromeAuthWallSignal): void {
  for (const listener of [...authWallListeners]) {
    listener(signal);
  }
  if (typeof window !== "undefined") {
    window.dispatchEvent(
      new CustomEvent<ExternalChromeAuthWallSignal>(EXTERNAL_CHROME_AUTH_WALL_EVENT, {
        detail: signal,
      }),
    );
  }
}

export function subscribeExternalChromeAuthWall(listener: AuthWallListener): () => void {
  authWallListeners.add(listener);
  return () => {
    authWallListeners.delete(listener);
  };
}
