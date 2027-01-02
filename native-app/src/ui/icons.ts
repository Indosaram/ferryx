import type { SFSymbol } from "expo-symbols";

import type { ColorName } from "./theme/palette";

type Glyphs = Readonly<Record<string, { ios: SFSymbol; android: string }>>;

/** One name for the SF Symbol and the Material Symbols code point that mean the same. */
export const icons = {
  add: { ios: "plus", android: "\ue145" },
  alert: { ios: "exclamationmark.triangle", android: "\ue002" },
  archive: { ios: "archivebox", android: "\ue149" },
  arrowDown: { ios: "arrow.down", android: "\ue5db" },
  arrowLeft: { ios: "arrow.left", android: "\ue5c4" },
  arrowPad: { ios: "arrow.up.and.down.and.arrow.left.and.right", android: "\ue89f" },
  arrowRight: { ios: "arrow.right", android: "\ue5c8" },
  attach: { ios: "paperclip", android: "\ue226" },
  back: { ios: "chevron.left", android: "\ue5cb" },
  backspace: { ios: "delete.left", android: "\ue14a" },
  branch: { ios: "arrow.triangle.branch", android: "\ue97a" },
  calendar: { ios: "calendar", android: "\uebcc" },
  chat: { ios: "bubble.left", android: "\ue0b7" },
  check: { ios: "checkmark", android: "\ue5ca" },
  chevron: { ios: "chevron.right", android: "\ue5cc" },
  close: { ios: "xmark", android: "\ue5cd" },
  computer: { ios: "desktopcomputer", android: "\ue30a" },
  copy: { ios: "doc.on.doc", android: "\ue14d" },
  delete: { ios: "trash", android: "\ue872" },
  collapse: { ios: "chevron.up", android: "\ue5ce" },
  document: { ios: "doc.text", android: "\ue873" },
  edit: { ios: "pencil", android: "\ue3c9" },
  enter: { ios: "return", android: "\ue31b" },
  error: { ios: "exclamationmark.circle", android: "\ue000" },
  expand: { ios: "chevron.down", android: "\ue5cf" },
  filter: { ios: "line.3.horizontal.decrease", android: "\ue152" },
  filterOn: { ios: "line.3.horizontal.decrease.circle.fill", android: "\uef4f" },
  folder: { ios: "folder", android: "\ue2c7" },
  hideKeyboard: { ios: "keyboard.chevron.compact.down", android: "\ue31a" },
  keyboard: { ios: "keyboard", android: "\ue312" },
  link: { ios: "link", android: "\ue157" },
  lock: { ios: "lock", android: "\ue897" },
  mail: { ios: "envelope", android: "\ue158" },
  mic: { ios: "mic", android: "\ue029" },
  more: { ios: "ellipsis", android: "\ue5d4" },
  notifications: { ios: "bell", android: "\ue7f4" },
  offline: { ios: "wifi.slash", android: "\ue648" },
  paste: { ios: "doc.on.clipboard", android: "\ue14f" },
  palette: { ios: "paintpalette", android: "\ue40a" },
  person: { ios: "person", android: "\ue7fd" },
  pin: { ios: "pin", android: "\uf10d" },
  question: { ios: "questionmark.circle", android: "\ue887" },
  refresh: { ios: "arrow.clockwise", android: "\ue5d5" },
  scan: { ios: "qrcode.viewfinder", android: "\uf206" },
  search: { ios: "magnifyingglass", android: "\ue8b6" },
  send: { ios: "arrow.up", android: "\ue5d8" },
  sessions: { ios: "square.stack", android: "\ue53b" },
  settings: { ios: "gearshape", android: "\ue8b8" },
  snooze: { ios: "moon", android: "\ue046" },
  stop: { ios: "stop.fill", android: "\ue047" },
  sun: { ios: "sun.max", android: "\ue518" },
  shrink: { ios: "pip.enter", android: "\ue911" },
  terminal: { ios: "terminal", android: "\ueb8e" },
  textSize: { ios: "textformat.size", android: "\ue262" },
  unarchive: { ios: "tray.and.arrow.up", android: "\ue169" },
  undo: { ios: "arrow.uturn.backward", android: "\ue166" },
} as const satisfies Glyphs;
export type IconName = keyof typeof icons;

export type IconProps = {
  name: IconName;
  /** At the normal text size; it grows with the text. */
  size?: number;
  /** The same at every text size: in Android's header, whose height and own icons do not grow. */
  fixed?: boolean;
  color?: ColorName;
  /** What the icon says when no text beside it says the same. */
  label?: string;
};

/** Icons grow with the text beside them, but not past the size where they crowd it out. */
export const iconScale = (fontScale: number) => Math.min(Math.max(fontScale, 1), 1.8);
