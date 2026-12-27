// The tap link of a due scheduled mail (`mobile/src-tauri/src/mail/notices.rs`), kept until the
// prompt that shows it mounts. No dependencies: the shell's deep-link listener imports it.

export const SCHEDULED_TAP_EVENT = "ferryx-mail:scheduled-tap";

let tapped: string | null = null;

/** The scheduled row a `/?panel=mail&scheduled=<id>` link of this origin names, else null. */
export function parseScheduledLink(raw: string, origin: string = window.location.origin): string | null {
  let url: URL;
  try {
    url = new URL(raw, origin);
  } catch {
    return null;
  }
  if (url.origin !== origin || url.searchParams.get("panel") !== "mail") return null;
  const id = url.searchParams.get("scheduled");
  return id && /^[A-Za-z0-9._-]+$/.test(id) ? id : null;
}

/** Keeps a tapped scheduled-mail link. Returns false for any other link. */
export function captureScheduledLink(raw: string): boolean {
  const id = parseScheduledLink(raw);
  if (id === null) return false;
  tapped = id;
  window.dispatchEvent(new CustomEvent(SCHEDULED_TAP_EVENT));
  return true;
}

/** Whether a tap still waits for its prompt, which only an open mail view can show. */
export function hasScheduledTap(): boolean {
  return tapped !== null;
}

/** The last tapped row, at most once. */
export function takeScheduledTap(): string | null {
  const id = tapped;
  tapped = null;
  return id;
}
