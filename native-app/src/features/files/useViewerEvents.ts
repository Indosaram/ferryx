import * as Clipboard from "expo-clipboard";
import { Linking } from "react-native";

import { haptic } from "../../ui";
import { strings } from "../../strings";
import { broken, type Failure, locked } from "./failures";
import { linkTarget } from "./links";
import type { PageCommand, PageEvent } from "./protocol";
import { type ReadAsset, toBase64 } from "./reference";

export type EventPorts = Readonly<{
  /** The path of the open document, which its links and pictures count from. */
  path: string;
  run: (command: PageCommand) => void;
  readAsset: ReadAsset;
  signal: () => AbortSignal;
  openFile: (path: string, line?: number) => void;
  notify: (message: string) => void;
  fail: (failure: Failure) => void;
}>;

const say = strings.files;

export async function copyText(text: string, done: string, notify: (message: string) => void): Promise<void> {
  await Clipboard.setStringAsync(text);
  haptic("success");
  notify(done);
}

export function openLink({ path, openFile, notify }: Pick<EventPorts, "path" | "openFile" | "notify">, href: string): void {
  const target = linkTarget(path, href);
  switch (target.kind) {
    case "file":
      return openFile(target.path, target.line);
    case "web":
      Linking.openURL(target.url).catch((error: unknown) => {
        console.warn("no app opens this link", error);
        notify(say.linkRefused);
      });
      return;
    case "loopback":
      return notify(say.linkLoopback);
    case "refused":
      return notify(say.linkRefused);
  }
}

/** Does what a page cannot do by itself. What a page only reports is kept by viewerReducer. */
export async function answerPage(ports: EventPorts, event: PageEvent): Promise<void> {
  const { notify, run } = ports;
  switch (event.on) {
    case "link":
      return openLink(ports, event.href);
    case "asset": {
      const signal = ports.signal();
      const answer = await ports.readAsset(event.chain, signal).then(
        ({ bytes, mediaType }) => ({ base64: toBase64(bytes), mediaType }),
        (error: unknown) => ({ error: error instanceof Error ? error.message : String(error) }),
      );
      if (signal.aborted) return;
      return run({ do: "asset", id: event.id, asset: answer });
    }
    case "copy":
      return copyText(event.text, event.what === "row" ? say.rowCopied : say.copied, notify);
    case "picture": {
      const [copied, failed] = event.what === "image" ? [say.imageCopied, say.imageCopyFailed] : [say.frameCopied, say.frameCopyFailed];
      return Clipboard.setImageAsync(event.base64).then(
        () => {
          haptic("success");
          notify(copied);
        },
        (error: unknown) => {
          console.warn("the picture was not copied", error);
          notify(failed);
        },
      );
    }
    case "failed":
      switch (event.what) {
        case "file":
          return ports.fail(broken(event.detail));
        case "password":
          return ports.fail(locked);
        case "image":
          return notify(say.imageCopyFailed);
        case "frame":
          return notify(say.frameCopyFailed);
        case "fullscreen":
          return notify(say.fullScreenFailed);
      }
    // falls through is impossible: every failure returned above
    case "ready":
    case "outline":
    case "found":
    case "rows":
    case "cell":
    case "pages":
    case "overlay":
    case "html":
      return;
  }
}
