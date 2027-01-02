// The native view in tests of the app. It does what the tests of this module hold the real ones to.
import { createElement, type ReactNode, useImperativeHandle } from "react";
import { type NativeSyntheticEvent, View } from "react-native";

import type { PastedImage, TerminalMatch, TerminalViewProps } from "./src/TerminalView";

/** The view that was drawn last, and the phone around it. */
export const shown = {
  props: {} as TerminalViewProps,
  frames: [] as string[],
  calls: [] as string[],
  clipboard: null as string | PastedImage | null,
  matches: [] as TerminalMatch[],
  copied: [] as string[],
};
export const event = <T,>(nativeEvent: T) => ({ nativeEvent }) as NativeSyntheticEvent<T>;

export const Terminal = {
  copy: async (text: string) => void shown.copied.push(text),
  readImage: async () => "AAAA",
  discardImage: async () => undefined,
};

export const LineKeys = ({ onLineBreak, children }: { onLineBreak: () => void; children: ReactNode }) =>
  createElement(View, { testID: "line-keys", onAccessibilityAction: onLineBreak }, children);

export function TerminalView({ ref, ...props }: TerminalViewProps) {
  shown.props = props;
  useImperativeHandle(ref, () => ({
    async applyFrame(message) {
      shown.frames.push(message);
      return 1;
    },
    reset: async () => undefined,
    async send(data) {
      if (data) shown.props.onInput(event({ data, timeStamp: 0, written: true }));
      else shown.calls.push("flush");
    },
    focus: async () => void shown.calls.push("focus"),
    blur: async () => void shown.calls.push("blur"),
    async copyScreen() {
      shown.calls.push("copyScreen");
      return shown.frames.length > 0;
    },
    async pasteClipboard() {
      const { clipboard } = shown;
      if (clipboard === null) return false;
      if (typeof clipboard === "string") shown.props.onPaste?.(event({ text: clipboard }));
      else shown.props.onPasteImage?.(event(clipboard));
      return true;
    },
    find: async () => shown.matches,
  }), []);
  return createElement(View, { testID: props.testID });
}
