// What is pasted into a terminal of another device: cleaned text, and paths quoted for its shell.

/** The text to send for a paste, or "" if nothing of it may be sent. */
export function terminalPaste(text: string, bracketedPaste: boolean): string {
  const clean = text
    .replace(/\r\n/g, "\n")
    .replace(/\r/g, "\n")
    // The bytes libghostty's paste encoder replaces with a space. Without ESC, nested or split
    // terminators like `\x1b[20\x1b[201~1~` can never re-form a bracketed-paste end.
    .replace(/[\u0000\u0003-\u0005\u0008\u000f\u0011-\u0013\u0015-\u0017\u001a-\u001c\u007f]/g, " ")
    // C1 controls go too, as in the desktop's sanitized paste: U+009B is a one-character CSI.
    .replace(/[\u0080-\u009f]/g, "");
  return clean && (bracketedPaste || clean.includes("\n")) ? `\x1b[200~${clean}\x1b[201~` : clean;
}

export function quoteRemotePath(path: string, platform: "posix" | "windows" | string): string {
  if (platform === "windows") {
    if (/[\s]/.test(path)) {
      return `"${path}"`;
    }
    return path;
  }
  if (/[\s'"\\$`!*?[\]();&|<>]/.test(path)) {
    return `'${path.replace(/'/g, `'\\''`)}'`;
  }
  return path;
}
