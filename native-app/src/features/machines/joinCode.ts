// The code a computer shows while it waits to join an account, typed or as the link in a QR code.
import { strings } from "../../strings";

/** What was typed, in the form XXXX-XXXX, or null while it is no whole code. */
export function typedCode(text: string): string | null {
  const plain = text.toUpperCase().replace(/[^A-Z0-9]/g, "");
  return plain.length === 8 ? `${plain.slice(0, 4)}-${plain.slice(4)}` : null;
}

export type Scanned = { code: string } | { error: "notFerryx" | "otherServer" };

/** Reads `<service>/approve?code=XXXX-XXXX`. A link of another service is not for this account. */
export function scannedCode(text: string, origin: string): Scanned {
  if (/^[A-Za-z0-9]{4}-?[A-Za-z0-9]{4}$/.test(text.trim())) return { code: typedCode(text)! };
  let url: URL;
  try {
    url = new URL(text.trim());
  } catch {
    return { error: "notFerryx" };
  }
  const code = url.pathname === "/approve" ? typedCode(url.searchParams.get("code") ?? "") : null;
  if (!code) return { error: "notFerryx" };
  return url.origin === origin ? { code } : { error: "otherServer" };
}

/** What someone pasted or typed into the field: a link there counts as one that was scanned. */
export const enteredCode = (text: string, origin: string): Scanned | null => {
  if (/^https?:/i.test(text.trim())) return scannedCode(text, origin);
  const code = typedCode(text);
  return code ? { code } : null;
};

/** Why a computer was not added, in one sentence. */
export function joinError(error: unknown): string {
  const say = strings.machines.addComputer.errors;
  const { code, status } = (error ?? {}) as { code?: string; status?: number };
  switch (code) {
    case "MACHINE_REQUEST_NOT_FOUND":
      return say.notFound;
    case "MACHINE_REQUEST_INVALID":
      return say.code;
    case "MACHINE_REQUEST_EXPIRED":
      return say.expired;
    case "MACHINE_REQUEST_DECIDED":
    case "MACHINE_REQUEST_DELIVERED":
      return say.decided;
    case "MACHINE_REQUEST_FOREIGN_ACCOUNT":
      return say.foreign;
    case "ACCOUNT_MACHINE_CLAIMED":
      return say.claimed;
    default:
      return status === undefined ? say.unreachable : status === 404 ? say.notFound : say.failed;
  }
}
