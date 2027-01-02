// What the parts of a message need from the chat they are in.
import { createContext, useContext, useEffect, useState } from "react";

import type { HostImage } from "./requests";
import type { ImageRef, PayloadRef, PayloadResult } from "./shared";

export type Picture = { readonly ref: ImageRef; readonly preview: HostImage | null };
export type MessageText = { readonly entry: string; readonly text: string };

export interface ChatActions {
  /** Without it the computer serves no more than what the history carries. */
  readonly loadOutput: ((ref: string | PayloadRef) => Promise<PayloadResult>) | null;
  /** `original` instead of a smaller preview. */
  readonly loadImage: ((ref: ImageRef, original: boolean) => Promise<HostImage>) | null;
  openLink(href: string): void;
  openPicture(picture: Picture): void;
  sharePicture(picture: Picture): void;
  copyPicture(picture: Picture): void;
  /** Shows the message so that a part of it can be selected, copied and quoted. */
  selectText(message: MessageText): void;
  /** Null while nothing can be written. */
  readonly quote: ((message: MessageText) => void) | null;
  copy(text: string): Promise<boolean>;
  toggleWork(entry: string): void;
  /** What was opened or closed by hand, by its key: a row that scrolls away is not there to remember it. */
  readonly folds: Map<string, boolean>;
}

export interface ChatLook {
  readonly drawsMath: boolean;
  /** What the search in the chat looks for, in lower case; empty while it is closed. */
  readonly find: string;
  /** The row with the match that is looked at. */
  readonly findRow: string | null;
}

export const ActionsContext = createContext<ChatActions | null>(null);
export const LookContext = createContext<ChatLook>({ drawsMath: true, find: "", findRow: null });

export function useActions(): ChatActions {
  const actions = useContext(ActionsContext);
  if (!actions) throw new Error("useActions needs a chat above it");
  return actions;
}
export const useChatLook = (): ChatLook => useContext(LookContext);

/** Open or closed: as the person left it, and until then as `automatic` says. */
export function useFold(key: string, automatic: boolean): readonly [open: boolean, toggle: () => void] {
  const { folds } = useActions();
  const [own, setOwn] = useState(folds.get(key));
  const open = own ?? automatic;
  return [
    open,
    () => {
      folds.set(key, !open);
      setOwn(!open);
    },
  ];
}

const COPIED_MS = 1_600;

/** Copies, and says so for a moment. */
export function useCopy(): readonly [copied: boolean, copy: (text: string) => void] {
  const { copy } = useActions();
  const [copied, setCopied] = useState(0);
  useEffect(() => {
    if (copied === 0) return;
    const timer = setTimeout(() => setCopied(0), COPIED_MS);
    return () => clearTimeout(timer);
  }, [copied]);
  return [copied > 0, (text) => void copy(text).then((done) => done && setCopied((count) => count + 1))];
}
