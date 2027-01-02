import { MAHO_SINK_MARKER, sanitizeEmailHtml } from "./sanitizeHtml";
import type { PrintContent } from "./request";
import { blockExternalResources } from "./trackerBlocker";

const escapeHtml = (text: string): string =>
  text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");

/** A message as a page for the printer. It never loads anything from the network. */
export function buildPrintHtml({ subject, fields, html, text }: PrintContent): string {
  const body = html
    ? blockExternalResources(sanitizeEmailHtml(html), { blockImages: true, blockTrackers: true }).html
    : `<pre style="white-space:pre-wrap;font-family:inherit;">${escapeHtml(text)}</pre>`;
  const rows = fields.map(
    ([label, value]) => `<tr><td class="header-label">${escapeHtml(label)}</td><td class="header-value">${escapeHtml(value)}</td></tr>`,
  );

  return `<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8" />
  <meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data: blob: cid:; style-src 'unsafe-inline'">
  <title>${escapeHtml(subject)}</title>
  <style>
    * { box-sizing: border-box; }
    body {
      margin: 0; padding: 24px 32px;
      font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;
      font-size: 14px; line-height: 1.6; color: #1a1a1a;
      background: #fff;
    }
    .email-header { margin-bottom: 24px; border-bottom: 2px solid #e5e7eb; padding-bottom: 16px; }
    .email-subject { font-size: 20px; font-weight: 600; margin: 0 0 12px 0; color: #111; }
    .header-table { width: 100%; border-collapse: collapse; }
    .header-table td { padding: 3px 0; vertical-align: top; }
    .header-label { font-weight: 600; color: #555; width: 60px; padding-right: 12px; }
    .header-value { color: #333; }
    .email-body { margin-top: 16px; }
    .email-body img { max-width: 100%; height: auto; }
    .email-body a { color: #2563eb; }
    @media print {
      body { padding: 0; }
      @page { margin: 1.5cm; }
      .email-body { page-break-inside: auto; }
      p, li, tr { page-break-inside: avoid; }
    }
  </style>
</head>
<body>
  <div class="email-header">
    <h1 class="email-subject">${escapeHtml(subject)}</h1>
    <table class="header-table">
      ${rows.join("\n      ")}
    </table>
  </div>
  <div class="email-body">${body}</div>
${MAHO_SINK_MARKER}
</html>`;
}
