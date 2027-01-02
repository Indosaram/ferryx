import type { SFSymbol } from "expo-symbols";

import type { ColorName } from "./theme/palette";

type Glyphs = Readonly<Record<string, { ios: SFSymbol; android: string }>>;

/** One name for the SF Symbol and the Material Symbols code point that mean the same. */
export const icons = {
  add: { ios: "plus", android: "\ue145" },
  alarm: { ios: "alarm", android: "\ue855" },
  alert: { ios: "exclamationmark.triangle", android: "\ue002" },
  archive: { ios: "archivebox", android: "\ue149" },
  assistant: { ios: "sparkles", android: "\ue65f" },
  attach: { ios: "paperclip", android: "\ue226" },
  branch: { ios: "arrow.triangle.branch", android: "\ue97a" },
  calendar: { ios: "calendar", android: "\uebcc" },
  chat: { ios: "bubble.left", android: "\ue0b7" },
  check: { ios: "checkmark", android: "\ue5ca" },
  chevron: { ios: "chevron.right", android: "\ue5cc" },
  clock: { ios: "clock", android: "\ue8b5" },
  close: { ios: "xmark", android: "\ue5cd" },
  collapse: { ios: "chevron.up", android: "\ue5ce" },
  computer: { ios: "desktopcomputer", android: "\ue30a" },
  copy: { ios: "doc.on.doc", android: "\ue14d" },
  delete: { ios: "trash", android: "\ue872" },
  delegate: { ios: "person.badge.plus", android: "\uea4d" },
  document: { ios: "doc.text", android: "\ue873" },
  download: { ios: "arrow.down.to.line", android: "\uf090" },
  edit: { ios: "pencil", android: "\ue3c9" },
  error: { ios: "exclamationmark.circle", android: "\ue000" },
  expand: { ios: "chevron.down", android: "\ue5cf" },
  folder: { ios: "folder", android: "\ue2c7" },
  forward: { ios: "arrowshape.turn.up.right", android: "\ue154" },
  image: { ios: "photo", android: "\ue3f4" },
  info: { ios: "info.circle", android: "\ue88e" },
  label: { ios: "tag", android: "\ue892" },
  link: { ios: "link", android: "\ue157" },
  lock: { ios: "lock", android: "\ue897" },
  mail: { ios: "envelope", android: "\ue158" },
  mic: { ios: "mic", android: "\ue029" },
  more: { ios: "ellipsis", android: "\ue5d4" },
  mute: { ios: "bell.slash", android: "\ue7f6" },
  notifications: { ios: "bell", android: "\ue7f4" },
  offline: { ios: "wifi.slash", android: "\ue648" },
  palette: { ios: "paintpalette", android: "\ue40a" },
  person: { ios: "person", android: "\ue7fd" },
  pin: { ios: "pin", android: "\uf10d" },
  print: { ios: "printer", android: "\ue8ad" },
  question: { ios: "questionmark.circle", android: "\ue887" },
  refresh: { ios: "arrow.clockwise", android: "\ue5d5" },
  reply: { ios: "arrowshape.turn.up.left", android: "\ue15e" },
  replyAll: { ios: "arrowshape.turn.up.left.2", android: "\ue15f" },
  scan: { ios: "qrcode.viewfinder", android: "\uf206" },
  search: { ios: "magnifyingglass", android: "\ue8b6" },
  send: { ios: "arrow.up", android: "\ue5d8" },
  settings: { ios: "gearshape", android: "\ue8b8" },
  star: { ios: "star", android: "\ue838" },
  starred: { ios: "star.fill", android: "\ue838" },
  stop: { ios: "stop.fill", android: "\ue047" },
  terminal: { ios: "terminal", android: "\ueb8e" },
  translate: { ios: "character.bubble", android: "\ue8e2" },
  undo: { ios: "arrow.uturn.backward", android: "\ue166" },
  view: { ios: "eye", android: "\ue8f4" },
} as const satisfies Glyphs;
export type IconName = keyof typeof icons;

export type IconProps = {
  name: IconName;
  /** At the normal text size; it grows with the text. */
  size?: number;
  color?: ColorName;
  /** What the icon says when no text beside it says the same. */
  label?: string;
};

/** Icons grow with the text beside them, but not past the size where they crowd it out. */
export const iconScale = (fontScale: number) => Math.min(Math.max(fontScale, 1), 1.8);
