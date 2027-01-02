// What goes into the offline page of the phone app and what comes out. Only types: the app names
// them without loading any code that needs a DOM.

export type PrintContent = {
  subject: string;
  /** The lines under the subject, as label and value. */
  fields: readonly (readonly [label: string, value: string])[];
  /** Null prints `text`. */
  html: string | null;
  text: string;
};

export type ReadingStyle = {
  isDark: boolean;
  fontFamily: "system-ui" | "Georgia" | "Courier New";
  fontSize: number;
  /** The color of the screen around the message, as #rrggbb. */
  background: string;
};

export type BodyRequest = {
  kind: "body";
  html: string;
  blockImages: boolean;
  blockTrackers: boolean;
  /** Replaces the pieces of text that `segments` of the same `html` listed, in that order. */
  translation?: readonly string[];
} & ReadingStyle;

export type PreparedBody = {
  /** A whole page that is safe to show. */
  html: string;
  blockedCount: number;
  trackersBlocked: number;
  trackerDomains: string[];
};

export type OfflineWork = {
  body: { request: BodyRequest; answer: PreparedBody };
  print: { request: { kind: "print" } & PrintContent; answer: { html: string } };
  /** The pieces of text of a message, for a translator. */
  segments: { request: { kind: "segments"; html: string }; answer: { segments: string[] } };
};

export type OfflineRequest = OfflineWork[keyof OfflineWork]["request"];

/** The id comes back with the answer, so that no message is shown in the place of another. */
export type Envelope<Body> = { id: string; body: Body };
