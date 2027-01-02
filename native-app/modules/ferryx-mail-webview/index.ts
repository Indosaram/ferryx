// Untrusted mail in two web views that never meet. The offline page runs only Ferryx's own script, has
// no network, and turns a message into a safe page (packages/mail-html). `MessageView` shows that
// page without scripts and refuses its requests until the person allowed pictures.
import { requireNativeModule, requireNativeView } from "expo";
import type { ComponentType } from "react";
import type { ViewProps } from "react-native";

import type { Envelope, OfflineWork } from "../../../packages/mail-html/src/request";

type Native = {
  run(input: string, timeoutMs: number): Promise<string>;
  print(html: string, title: string): Promise<void>;
  /** iOS 18 and later. */
  readonly translates?: boolean;
  translate(segments: readonly string[], from: string, to: string): Promise<{ segments: string[]; from: string }>;
};

const native = () => requireNativeModule<Native>("FerryxMailWebview");

/** A message made to keep the page busy is given up after this. */
const TIMEOUT_MS = 8_000;

let asked = 0;
let last: Promise<unknown> = Promise.resolve();

/** Lets the offline page do one piece of work after the other. Rejects when it fails or takes too long. */
export function askOffline<Kind extends keyof OfflineWork>(request: OfflineWork[Kind]["request"] & { kind: Kind }): Promise<OfflineWork[Kind]["answer"]> {
  const id = String(++asked);
  const input: Envelope<OfflineWork[Kind]["request"]> = { id, body: request };
  const answer = last
    .then(() => native().run(JSON.stringify(input), TIMEOUT_MS))
    .then((text) => {
      const output = JSON.parse(text) as Envelope<OfflineWork[Kind]["answer"]>;
      if (output.id !== id) throw new Error("The offline page answered another request");
      return output.body;
    });
  last = answer.catch(() => undefined);
  return answer;
}

/** Opens the print dialog of the system for a page of the offline page. */
export const printPage = (html: string, title: string): Promise<void> => native().print(html, title);

/** The phone translates by itself, without sending the text anywhere. */
export const canTranslate = (): boolean => native().translates === true;

/** `from` is used when the text does not show its language. Rejects with TRANSLATION_UNAVAILABLE, _CANCELLED or _FAILED. */
export const translate = (segments: readonly string[], from: string, to: string) => native().translate(segments, from, to);

export type MessagePage = { id: string; html: string; pictures: boolean };

type PageEvent<Body> = { nativeEvent: { id: string } & Body };

export type MessageViewProps = ViewProps & {
  page: MessagePage;
  onHeight: (event: PageEvent<{ height: number }>) => void;
  onLink: (event: PageEvent<{ url: string }>) => void;
  /** The page cannot be shown; its plain text can. */
  onFailed: (event: PageEvent<unknown>) => void;
};

export const MessageView: ComponentType<MessageViewProps> = requireNativeView<MessageViewProps>("FerryxMailWebview");
