// Attachment safety classification (Contract §4 + §8 MIME parameter fix).

// CHECK: Contract §4 states "(79 extensions: ...)" but explicitly enumerates 82 extensions.
// All 82 listed extensions are included below; confirm against the canonical web list.
export const DANGEROUS_EXTENSIONS: ReadonlySet<string> = new Set([
  // Windows executables & shortcuts
  "exe", "scr", "com", "pif", "msi", "bat", "cmd", "lnk", "gadget", "url", "cpl", "msc", "scf",
  // Windows scripts
  "ps1", "ps1xml", "psc1", "vbs", "vbe", "js", "jse", "wsf", "ws", "wsh", "hta", "reg",
  // macOS
  "app", "dmg", "pkg", "command", "workflow", "scpt", "applescript", "terminal", "webloc", "inetloc", "fileloc",
  // Linux
  "deb", "rpm", "appimage", "sh", "bash", "run", "desktop",
  // Runtimes
  "jar", "py", "pyw",
  // HTML / SVG
  "html", "htm", "xhtml", "shtml", "xht", "mht", "mhtml", "svg",
  // Disk images
  "iso", "img", "vhd", "vhdx",
  // Office macros
  "docm", "dotm", "xlsm", "xltm", "xlam", "pptm", "potm", "ppam", "ppsm",
  // Windows packages & misc
  "msix", "msixbundle", "appx", "appxbundle", "diagcab", "application", "appref-ms",
  "library-ms", "settingcontent-ms", "searchconnector-ms", "chm", "hlp", "xll", "one", "onepkg",
]);

export const DANGEROUS_MIME_TYPES: ReadonlySet<string> = new Set([
  "text/html",
  "application/x-msdownload",
  "application/x-sh",
  "application/x-msdos-program",
  "application/x-apple-diskimage",
  "application/x-debian-package",
  "application/java-archive",
  "application/vnd.microsoft.portable-executable",
  "application/xhtml+xml",
  "image/svg+xml",
  "multipart/related",
  "application/x-mimearchive",
  "application/vnd.ms-htmlhelp",
  "application/x-desktop",
  "application/hta",
  "application/x-ms-application",
]);

export interface AttachmentSafetyInput {
  readonly filename?: string | null;
  readonly mimeType?: string | null;
}

/** Strips MIME parameters (e.g. `; charset=utf-8`), whitespace, and lowercases. */
export function normalizeMimeType(mimeType: string | null | undefined): string {
  if (!mimeType) return "";
  const semicolon = mimeType.indexOf(";");
  const essence = semicolon === -1 ? mimeType : mimeType.slice(0, semicolon);
  return essence.trim().toLowerCase();
}

/**
 * Returns `true` when opening the attachment requires explicit user confirmation.
 * Fixes Contract §8 defect: MIME parameters (e.g. `text/html; charset=utf-8`) no longer bypass the check.
 */
export function isDangerousAttachment(input: AttachmentSafetyInput): boolean {
  const mime = normalizeMimeType(input.mimeType);
  if (mime.length > 0 && DANGEROUS_MIME_TYPES.has(mime)) {
    return true;
  }

  const rawName = input.filename ?? "";
  const firstDot = rawName.indexOf(".");
  if (firstDot === -1) return false;

  // Check every dotted segment after the first `.` (catches double extensions like `invoice.pdf.exe`).
  const segments = rawName.slice(firstDot + 1).split(".");
  for (const rawSegment of segments) {
    // Strip ASCII control characters (0x00-0x1F, 0x7F) and whitespace before matching.
    const cleaned = rawSegment.replace(/[\u0000-\u001f\u007f\s]+/g, "").toLowerCase();
    if (cleaned.length > 0 && DANGEROUS_EXTENSIONS.has(cleaned)) {
      return true;
    }
  }

  return false;
}
