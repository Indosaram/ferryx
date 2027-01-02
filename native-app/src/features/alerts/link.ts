// Where the tap on an alert leads. The computer writes the link, so only these exact forms count
// (crates/ferryx-hub-proto/src/supervisor/push_policy.rs).

/** A session is `<host>:<id of the session on it>`; null opens the list. */
export type AlertLink =
  | { panel: "decision" | "session"; sessionRef: string | null }
  | { panel: "chat"; threadId: string }
  /** One message in the chat of a session. */
  | { panel: "chat"; sessionId: string; messageId: string | null }
  /** The mail feature reads its own links. */
  | { panel: "mail"; url: string };

/** Native code reports the tap on a notice about a mail connection with this. */
const MAIL_ATTENTION = "ferryx-mail-attention";
const LONGEST = 2048;
/** As forms encode it, and nothing that decodes to a control character or beyond ASCII. */
const SAFE = /^(?:[\w.*+-]|%[2-6][0-9a-f]|%7[0-9a-e])+$/i;

export function alertLinkOf(url: string): AlertLink | null {
  if (url === MAIL_ATTENTION) return { panel: "mail", url };
  if (url.length > LONGEST) return null;
  // Computers wrote this before /?panel=decision.
  if (url === "/#/supervisor") return { panel: "decision", sessionRef: null };
  const fields = fieldsOf(url.startsWith("/#/supervisor?") ? `/?panel=decision&${url.slice("/#/supervisor?".length)}` : url);
  if (!fields) return null;
  const { panel, ...rest } = fields;
  const names = Object.keys(rest).sort().join();
  if (panel === "mail") return names === "" || names === "scheduled" ? { panel, url } : null;
  if (panel === "decision" || panel === "session") {
    if (names !== "" && names !== "session") return null;
    const { session } = rest;
    return { panel, sessionRef: session && /^[^:]+:./.test(session) ? session : null };
  }
  if (panel !== "chat") return null;
  if (names === "thread") return { panel, threadId: rest.thread! };
  return names === "session" || names === "message,session" ? { panel, sessionId: rest.session!, messageId: rest.message ?? null } : null;
}

function fieldsOf(url: string): Record<string, string> | null {
  if (!url.startsWith("/?")) return null;
  const fields: Record<string, string> = {};
  for (const part of url.slice(2).split("&")) {
    const [name = "", value = "", ...more] = part.split("=");
    if (!/^[a-z]+$/.test(name) || name in fields || more.length > 0 || !SAFE.test(value)) return null;
    fields[name] = decodeURIComponent(value.replaceAll("+", " "));
  }
  return fields;
}
