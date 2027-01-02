import { type MailError, mailError, needsSignIn } from "../data";

export type ErrorWords = { signIn: string; busy: string; ownerOnly: string; unreachable: string; unavailable: string; unsupported: string };

/**
 * What a failure means to the person. The engine's own message is a diagnosis and is only shown
 * as a detail. `lead` says what did not work.
 */
export function plainError(error: unknown, lead: string, words: ErrorWords & { oauth: Readonly<Record<string, string>> }): { text: string; detail: string | null } {
  const known: MailError = mailError(error);
  const why = reasonOf(known, words);
  return {
    text: words.oauth[known.code] ?? (why ? `${lead} ${why}` : lead),
    detail: [known.code, known.message].filter((part, at, all) => part && all.indexOf(part) === at).join(": ") || null,
  };
}

function reasonOf(error: MailError, words: ErrorWords): string | null {
  if (needsSignIn(error)) return words.signIn;
  if (error.code === "MAIL_RATE_LIMITED" || (error.details.kind ?? error.details.error_type) === "rate_limit") return words.busy;
  if (error.code === "MAIL_OWNER_ONLY") return words.ownerOnly;
  if (error.code === "MAIL_UNREACHABLE") return words.unreachable;
  if (error.code === "MAIL_UNSUPPORTED") return words.unsupported;
  return error.code === "MAIL_UNAVAILABLE" ? words.unavailable : null;
}
