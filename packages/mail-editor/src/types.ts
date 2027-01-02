// Apart from body.ts, so that code without a DOM can name them.

/** The attribution line above a quoted reply or forward. */
export type QuoteHeader = (date: string, from: string) => string;
/** The message that is answered or forwarded. */
export type QuoteSource = { original_from: string; original_date: string; original_body_text: string | null; original_body_html: string | null };
export type SignatureBody = { body_html: string; body_text: string };
