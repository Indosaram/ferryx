/** A refusal of the mail engine. Screens branch on `code` and `details`, never on the message. */
export class MailError extends Error {
  constructor(
    readonly code: string,
    message: string,
    readonly details: Readonly<Record<string, unknown>> = {},
  ) {
    super(message);
    this.name = "MailError";
  }
}

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null && !Array.isArray(value);

/** The error of a failed call; what did not come from the engine is UNKNOWN. */
export function mailError(error: unknown): MailError {
  if (error instanceof MailError) return error;
  if (isRecord(error) && typeof error.code === "string") {
    return new MailError(error.code, typeof error.message === "string" ? error.message : error.code, isRecord(error.details) ? error.details : {});
  }
  return new MailError("UNKNOWN", error instanceof Error ? error.message : String(error));
}

/** The account has to be signed in again. */
export function needsSignIn(error: unknown): boolean {
  const { code, details } = mailError(error);
  return code === "MAIL_AUTH_REQUIRED" || (details.kind ?? details.error_type) === "auth";
}

/** The mail store of this phone cannot be read any more: its key is gone. */
export const needsReset = (error: unknown): boolean => mailError(error).details.needsReset === true;
