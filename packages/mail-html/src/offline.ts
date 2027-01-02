// The script of the phone app's offline page: the web view that prepares untrusted messages. It has
// no network and no way out but the answer of `run`, and nothing it is given becomes part of its
// own document. What it answers is shown in another web view, which runs no script.
import { prepareIframeHtml } from "./emailHtmlProcessing";
import { buildPrintHtml } from "./printHtml";
import type { Envelope, OfflineRequest, OfflineWork } from "./request";
import { translatableSegments, withTranslation } from "./translation";

function work(request: OfflineRequest): OfflineWork[keyof OfflineWork]["answer"] {
  switch (request.kind) {
    case "body": {
      document.documentElement.style.setProperty("--background", request.background);
      const html = request.translation ? withTranslation(request.html, request.translation) : request.html;
      return prepareIframeHtml(html, { ...request, standalone: true });
    }
    case "print":
      return { html: buildPrintHtml(request) };
    case "segments":
      return { segments: translatableSegments(request.html) };
  }
}

/** Takes and gives JSON text. A failure throws, and the app shows the plain text of the message. */
export function run(input: string): string {
  const { id, body } = JSON.parse(input) as Envelope<OfflineRequest>;
  return JSON.stringify({ id, body: work(body) } satisfies Envelope<unknown>);
}

Object.assign(globalThis, { ferryxMail: { run } });
