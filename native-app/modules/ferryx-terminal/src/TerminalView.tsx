import { requireNativeView } from "expo";
import type { Ref } from "react";
import type { ColorValue, NativeSyntheticEvent, ViewProps } from "react-native";

export type TerminalTheme = { foreground: ColorValue; background: ColorValue; cursor: ColorValue };

/** Characters to send to the terminal exactly as they are, encoded as UTF-8. */
export type TerminalInput = {
  data: string;
  /** When the keyboard delivered them, on the clock that TerminalRef.applyFrame answers with. */
  timeStamp: number;
};

/** How many cells fit in the view. */
export type TerminalGeometry = { cols: number; rows: number };

export type TerminalRef = {
  /**
   * Shows one `grid` or `gridDiff` message, given as the text the host sent. Resolves once it is on
   * screen, with the time that happened in milliseconds, or with null while the terminal is out of
   * sight. Rejects with ERR_INVALID_FRAME, and changes nothing, if the text is not such a message.
   */
  applyFrame: (message: string) => Promise<number | null>;
  /** Clears the screen and drops text that is still being composed, before showing another session. */
  reset: () => Promise<void>;
  /** Reports `data` through onInput, after everything typed before it. */
  send: (data: string) => Promise<void>;
  /** Shows the keyboard. */
  focus: () => Promise<void>;
  /** Hides the keyboard. */
  blur: () => Promise<void>;
};

export type TerminalViewProps = ViewProps & {
  ref?: Ref<TerminalRef>;
  fontSize: number;
  theme: TerminalTheme;
  onInput: (event: NativeSyntheticEvent<TerminalInput>) => void;
  /**
   * The keyboard inserted text with line breaks in one piece, as its clipboard does. It has not been
   * sent: clean it like any other paste first.
   */
  onPaste?: (event: NativeSyntheticEvent<{ text: string }>) => void;
  onGeometryChange?: (event: NativeSyntheticEvent<TerminalGeometry>) => void;
};

/**
 * Draws a terminal screen from the grid messages of a Ferryx host and takes keyboard input for it.
 * Everything that has to happen per key or per frame does so in native code.
 */
export const TerminalView = requireNativeView<TerminalViewProps>("FerryxTerminal");
