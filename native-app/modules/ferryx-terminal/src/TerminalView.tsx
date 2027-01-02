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
  /**
   * The one ordered way for JavaScript to write to the terminal: reports `data` through onInput, after
   * everything typed before it, also a syllable or other text that is still being composed. Send all
   * bytes of your own this way (key dock, a cleaned paste, quick replies) and write to the session
   * only from onInput. Bytes written to the session directly can overtake what the view still holds.
   */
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
  /**
   * iOS only, false unless set: Option on a hardware keyboard with a letter, digit or punctuation key is
   * Meta (Escape before the key). Otherwise it types what the keyboard layout has there, such as @ or
   * [ on a German one. Option with arrows is Meta either way.
   */
  optionAsMeta?: boolean;
  onInput: (event: NativeSyntheticEvent<TerminalInput>) => void;
  /**
   * The keyboard inserted text with line breaks in one piece, as its clipboard does, or the user pasted
   * with a hardware keyboard. It has not been sent: clean it like any other paste, then pass it to
   * `send`. What was typed before it has been reported through onInput already.
   */
  onPaste?: (event: NativeSyntheticEvent<{ text: string }>) => void;
  onGeometryChange?: (event: NativeSyntheticEvent<TerminalGeometry>) => void;
};

/**
 * Draws a terminal screen from the grid messages of a Ferryx host and takes keyboard input for it.
 * Everything that has to happen per key or per frame does so in native code.
 */
export const TerminalView = requireNativeView<TerminalViewProps>("FerryxTerminal");
