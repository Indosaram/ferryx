// Signature preservation contract around body manipulation.
import type { BodyParts, BodySplitter } from "./sendPorts";

export interface RewrittenBodyResult {
  readonly bodyText: string;
  readonly bodyHtml: string;
}

/**
 * Splits a compose body into user-authored text, signature, and quoted reply using the
 * injected `BodySplitter` port. If no splitter is provided, treats the entire body as user text.
 */
export function splitComposeBody(
  bodyText: string,
  bodyHtml: string,
  splitter?: BodySplitter,
): BodyParts {
  if (!splitter) {
    return {
      userText: bodyText,
      signatureText: "",
      quoteText: "",
      signatureHtml: "",
      quoteHtml: "",
    };
  }
  return splitter.splitBody(bodyText, bodyHtml);
}

/**
 * Checks whether the user-authored portion (excluding signature and quoted reply) has content.
 */
export function hasUserBodyContent(
  bodyText: string,
  bodyHtml: string,
  splitter?: BodySplitter,
): boolean {
  const parts = splitComposeBody(bodyText, bodyHtml, splitter);
  return parts.userText.trim().length > 0;
}

/**
 * Reattaches `signatureText`/`quoteText` and `signatureHtml`/`quoteHtml` unchanged after
 * replacing the user-authored portion.
 */
export function reassembleBodyWithSignature(
  adjustedUserText: string,
  adjustedUserHtml: string,
  parts: BodyParts,
): RewrittenBodyResult {
  return {
    bodyText: adjustedUserText + parts.signatureText + parts.quoteText,
    bodyHtml: adjustedUserHtml + parts.signatureHtml + parts.quoteHtml,
  };
}
