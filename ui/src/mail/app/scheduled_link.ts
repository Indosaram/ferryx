// The tap links that open Mail: a due scheduled mail (`mobile/src-tauri/src/mail/notices.rs`),
// kept until the prompt that shows it mounts, and a new-mail alert. No dependencies: the shell's deep-link listener imports it.

export const SCHEDULED_TAP_EVENT = "ferryx-mail:scheduled-tap";

let tapped: string | null = null;
let openRequested = false;

function mailLink(raw: string, origin: string): URL | null {
  let url: URL;
  try {
    url = new URL(raw, origin);
  } catch {
    return null;
  }
  return url.origin === origin && url.searchParams.get("panel") === "mail" ? url : null;
}

/** The scheduled row a `/?panel=mail&scheduled=<id>` link of this origin names, else null. */
export function parseScheduledLink(raw: string, origin: string = window.location.origin): string | null {
  const id = mailLink(raw, origin)?.searchParams.get("scheduled");
  return id && /^[A-Za-z0-9._-]+$/.test(id) ? id : null;
}

/** Keeps a tapped mail link: a scheduled row, or a request to open Mail. False for any other. */
export function captureMailLink(raw: string): boolean {
  const id = parseScheduledLink(raw);
  if (id !== null) tapped = id;
  else if (mailLink(raw, window.location.origin)?.search === "?panel=mail") openRequested = true;
  else return false;
  window.dispatchEvent(new CustomEvent(SCHEDULED_TAP_EVENT));
  return true;
}

/** Whether a tap still waits for Mail to be shown. Consumes a plain open request; a scheduled
 * row stays for its prompt, which only an open mail view can show. */
export function takeMailOpenRequest(): boolean {
  const open = openRequested || tapped !== null;
  openRequested = false;
  return open;
}

/** The last tapped row, at most once. */
export function takeScheduledTap(): string | null {
  const id = tapped;
  tapped = null;
  return id;
}
