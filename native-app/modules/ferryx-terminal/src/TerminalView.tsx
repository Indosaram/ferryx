import { requireNativeModule, requireNativeView } from "expo";
import type { Ref } from "react";
import type { ColorValue, NativeSyntheticEvent, ViewProps } from "react-native";

export type TerminalTheme = { foreground: ColorValue; background: ColorValue; cursor: ColorValue } & {
  selection: ColorValue;
  /** Everything a search found, and the one the person is at. */
  match: ColorValue;
  currentMatch: ColorValue;
};

/** Cells startCol to endCol, both included, of a row that reads `text`. */
export type TerminalMatch = { row: number; text: string; startCol: number; endCol: number };

/** What the program and the host behind the screen can do. */
export type TerminalModes = { bracketedPaste: boolean; search: boolean };

/** A picture the person pasted; empty if it could not be read. Read it with readImage, then discardImage it. */
export type PastedImage = { token?: string; mimeType?: string; size?: number };

/** Characters to send to the terminal exactly as they are, encoded as UTF-8. */
export type TerminalInput = {
  data: string;
  /** When the keyboard delivered them, on the clock that TerminalRef.applyFrame answers with. */
  timeStamp: number;
  /** They end with what TerminalRef.send was given; before that is only what it waited for. */
  written: boolean;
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
  /** Copies what is on the screen. False if that is nothing. */
  copyScreen: () => Promise<boolean>;
  /** Pastes through onPaste or onPasteImage. False if the clipboard has neither text nor a picture. */
  pasteClipboard: () => Promise<boolean>;
  /** Where the screen reads `query`, whatever the case. */
  find: (query: string) => Promise<TerminalMatch[]>;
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
  onPasteImage?: (event: NativeSyntheticEvent<PastedImage>) => void;
  /** Not while two fingers change the font size, and once when they are done. */
  onGeometryChange?: (event: NativeSyntheticEvent<TerminalGeometry>) => void;
  /** Font families in order of preference; the system's monospaced font if the phone has none of them. */
  fontFamilies?: string[];
  /** Keeps the screen on while the terminal is in view. */
  keepAwake?: boolean;
  /** Names of the entries in the view's own menus that the system does not name. */
  menuLabels: { copy: string; paste: string; selectAll: string; copyScreen: string; resetFontSize: string };
  /** Marks what a search found. `row` and `startCol` name the match the person is at, if it is in view. */
  found?: { matches: TerminalMatch[]; row?: number; startCol?: number };
  /**
   * A tap that ended no selection. `text` is the whole line of the program, also where the terminal
   * broke it, and `offset` the place in it, -1 right of the text.
   */
  onTap?: (event: NativeSyntheticEvent<{ text: string; offset: number }>) => void;
  /** Asks for other rows of the output: negative for earlier ones. */
  onScroll?: (event: NativeSyntheticEvent<{ rows: number }>) => void;
  /** A swipe across the terminal to the next or previous one. Never while the screen is wider than the view. */
  onSwipe?: (event: NativeSyntheticEvent<{ direction: "next" | "previous" }>) => void;
  /** Two fingers chose a size (`done` once they are off), or a menu asked for the original one (null). */
  onFontSize?: (event: NativeSyntheticEvent<{ size: number | null; done: boolean }>) => void;
  onModes?: (event: NativeSyntheticEvent<TerminalModes>) => void;
};

/**
 * Draws a terminal screen from the grid messages of a Ferryx host and takes keyboard input for it.
 * Everything that has to happen per key or per frame does so in native code.
 */
export const TerminalView = requireNativeView<TerminalViewProps>("FerryxTerminal");

type TerminalModule = {
  copy: (text: string) => Promise<void>;
  /** At most `length` bytes from `offset` on, in base64. */
  readImage: (token: string, offset: number, length: number) => Promise<string>;
  discardImage: (token: string) => Promise<void>;
};

export const Terminal = requireNativeModule<TerminalModule>("FerryxTerminal");

/** Around a multiline field whose Enter sends: reports Shift+Enter of a hardware keyboard, which React Native does not tell apart. */
export const LineKeys = requireNativeView<ViewProps & { onLineBreak: () => void }>("FerryxTerminal", "LineKeys");
