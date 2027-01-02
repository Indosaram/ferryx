import type { SFSymbol } from "expo-symbols";

import type { ColorName } from "./theme/palette";

type Glyphs = Readonly<Record<string, { ios: SFSymbol; android: string }>>;

/** One name for the SF Symbol and the Material Symbols code point that mean the same. */
export const icons = {
  add: { ios: "plus", android: "\ue145" },
  alarm: { ios: "alarm", android: "\ue855" },
  alert: { ios: "exclamationmark.triangle", android: "\ue002" },
  archive: { ios: "archivebox", android: "\ue149" },
  arrowDown: { ios: "arrow.down", android: "\ue5db" },
  arrowLeft: { ios: "arrow.left", android: "\ue5c4" },
  arrowPad: { ios: "arrow.up.and.down.and.arrow.left.and.right", android: "\ue89f" },
  arrowRight: { ios: "arrow.right", android: "\ue5c8" },
  assistant: { ios: "sparkles", android: "\ue65f" },
  attach: { ios: "paperclip", android: "\ue226" },
  back: { ios: "chevron.left", android: "\ue5cb" },
  bold: { ios: "bold", android: "\ue238" },
  bookmark: { ios: "bookmark", android: "\ue866" },
  backspace: { ios: "delete.left", android: "\ue14a" },
  branch: { ios: "arrow.triangle.branch", android: "\ue97a" },
  calendar: { ios: "calendar", android: "\uebcc" },
  camera: { ios: "camera", android: "\ue412" },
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
  enter: { ios: "return", android: "\ue31b" },
  error: { ios: "exclamationmark.circle", android: "\ue000" },
  expand: { ios: "chevron.down", android: "\ue5cf" },
  fit: { ios: "arrow.up.left.and.arrow.down.right", android: "\ue56b" },
  filter: { ios: "line.3.horizontal.decrease", android: "\ue152" },
  filterOn: { ios: "line.3.horizontal.decrease.circle.fill", android: "\uef4f" },
  folder: { ios: "folder", android: "\ue2c7" },
  forward: { ios: "arrow.right", android: "\ue5c8" },
  fullscreen: { ios: "arrow.up.backward.and.arrow.down.forward", android: "\ue5d0" },
  globe: { ios: "globe", android: "\ue80b" },
  image: { ios: "photo", android: "\ue3f4" },
  hideKeyboard: { ios: "keyboard.chevron.compact.down", android: "\ue31a" },
  italic: { ios: "italic", android: "\ue23f" },
  keyboard: { ios: "keyboard", android: "\ue312" },
  forwardMail: { ios: "arrowshape.turn.up.right", android: "\ue154" },
  info: { ios: "info.circle", android: "\ue88e" },
  label: { ios: "tag", android: "\ue892" },
  link: { ios: "link", android: "\ue157" },
  lock: { ios: "lock", android: "\ue897" },
  mail: { ios: "envelope", android: "\ue158" },
  mic: { ios: "mic", android: "\ue029" },
  more: { ios: "ellipsis", android: "\ue5d4" },
  mute: { ios: "bell.slash", android: "\ue7f6" },
  notifications: { ios: "bell", android: "\ue7f4" },
  numbers: { ios: "list.number", android: "\ue242" },
  offline: { ios: "wifi.slash", android: "\ue648" },
  outline: { ios: "list.bullet", android: "\ue8de" },
  paste: { ios: "doc.on.clipboard", android: "\ue14f" },
  palette: { ios: "paintpalette", android: "\ue40a" },
  person: { ios: "person", android: "\ue7fd" },
  photo: { ios: "photo", android: "\ue410" },
  pin: { ios: "pin", android: "\uf10d" },
  print: { ios: "printer", android: "\ue8ad" },
  question: { ios: "questionmark.circle", android: "\ue887" },
  refresh: { ios: "arrow.clockwise", android: "\ue5d5" },
  quote: { ios: "text.quote", android: "\ue244" },
  redo: { ios: "arrow.uturn.forward", android: "\ue15a" },
  rotate: { ios: "rotate.right", android: "\ue41a" },
  reply: { ios: "arrowshape.turn.up.left", android: "\ue15e" },
  replyAll: { ios: "arrowshape.turn.up.left.2", android: "\ue15f" },
  scan: { ios: "qrcode.viewfinder", android: "\uf206" },
  search: { ios: "magnifyingglass", android: "\ue8b6" },
  selectText: { ios: "selection.pin.in.out", android: "\ue162" },
  send: { ios: "arrow.up", android: "\ue5d8" },
  sendMail: { ios: "paperplane", android: "\ue163" },
  sessions: { ios: "square.stack", android: "\ue53b" },
  settings: { ios: "gearshape", android: "\ue8b8" },
  signature: { ios: "signature", android: "\uf74c" },
  snooze: { ios: "moon", android: "\ue046" },
  star: { ios: "star", android: "\ue838" },
  starred: { ios: "star.fill", android: "\ue838" },
  strike: { ios: "strikethrough", android: "\ue246" },
  stop: { ios: "stop.fill", android: "\ue047" },
  taskDone: { ios: "checkmark.square", android: "\ue834" },
  taskOpen: { ios: "square", android: "\ue835" },
  terminal: { ios: "terminal", android: "\ueb8e" },
  tools: { ios: "slider.horizontal.3", android: "\ue429" },
  sun: { ios: "sun.max", android: "\ue518" },
  shrink: { ios: "pip.enter", android: "\ue911" },
  textSize: { ios: "textformat.size", android: "\ue262" },
  unarchive: { ios: "tray.and.arrow.up", android: "\ue169" },
  share: { ios: "square.and.arrow.up", android: "\ue80d" },
  undo: { ios: "arrow.uturn.backward", android: "\ue166" },
  wrap: { ios: "arrow.turn.down.left", android: "\ue25b" },
  zoomIn: { ios: "plus.magnifyingglass", android: "\ue8ff" },
  zoomOut: { ios: "minus.magnifyingglass", android: "\ue900" },
  translate: { ios: "character.bubble", android: "\ue8e2" },
  view: { ios: "eye", android: "\ue8f4" },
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
