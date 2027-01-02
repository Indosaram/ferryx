import type { AgentSendDelaySeconds } from "./types";
import { AGENT_SEND_DELAY_DEFAULT, AGENT_SEND_DELAY_OPTIONS } from "./types";

const EXTENSION_MIME_MAP: Readonly<Record<string, string>> = {
  pdf: "application/pdf",
  doc: "application/msword",
  docx: "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
  xls: "application/vnd.ms-excel",
  xlsx: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
  ppt: "application/vnd.ms-powerpoint",
  pptx: "application/vnd.openxmlformats-officedocument.presentationml.presentation",
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  svg: "image/svg+xml",
  webp: "image/webp",
  txt: "text/plain",
  csv: "text/csv",
  html: "text/html",
  zip: "application/zip",
  gz: "application/gzip",
  mp3: "audio/mpeg",
  mp4: "video/mp4",
};

const DANGEROUS_EXTENSIONS: ReadonlySet<string> = new Set([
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

const DANGEROUS_MIME_TYPES: ReadonlySet<string> = new Set([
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

export function getMimeType(filename: string): string {
  const clean = filename.trim();
  const dot = clean.lastIndexOf(".");
  if (dot <= 0 || dot === clean.length - 1) return "application/octet-stream";
  const ext = clean.slice(dot + 1).toLowerCase();
  return EXTENSION_MIME_MAP[ext] ?? "application/octet-stream";
}

/**
 * Computes decoded byte length from a base64 string without overcounting
 * trailing `=` padding (fixes contract Section 8 defect).
 */
export function estimateBase64Bytes(base64: string): number {
  const trimmed = base64.trim();
  if (trimmed.length === 0) return 0;
  let padding = 0;
  if (trimmed.endsWith("==")) padding = 2;
  else if (trimmed.endsWith("=")) padding = 1;
  return Math.max(0, Math.floor((trimmed.length * 3) / 4) - padding);
}

/**
 * Returns true if the attachment should require explicit user confirmation
 * before OS launch. Strips MIME parameters (e.g. `; charset=utf-8`) before
 * checking (fixes contract Section 8 defect).
 */
export function isDangerousAttachment(input: {
  readonly filename?: string | null;
  readonly mimeType?: string | null;
}): boolean {
  const filename = input.filename ?? "";
  const firstDot = filename.indexOf(".");
  if (firstDot !== -1) {
    const segments = filename.slice(firstDot + 1).split(".");
    for (const raw of segments) {
      const normalized = raw.replace(/[\u0000-\u001f\u007f\s]+/g, "").toLowerCase();
      if (normalized.length > 0 && DANGEROUS_EXTENSIONS.has(normalized)) {
        return true;
      }
    }
  }

  const rawMime = (input.mimeType ?? "").trim().toLowerCase();
  const baseMime = rawMime.split(";")[0]?.trim() ?? "";
  return baseMime.length > 0 && DANGEROUS_MIME_TYPES.has(baseMime);
}

/**
 * Strictly parses stored agent send delay seconds, rejecting trailing garbage
 * such as `"10abc"` (fixes contract Section 8 defect).
 */
export function parseAgentSendDelay(raw: string | null | undefined): AgentSendDelaySeconds {
  if (typeof raw !== "string") return AGENT_SEND_DELAY_DEFAULT;
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) return AGENT_SEND_DELAY_DEFAULT;
  const parsed = Number(trimmed);
  for (const option of AGENT_SEND_DELAY_OPTIONS) {
    if (option === parsed) return option;
  }
  return AGENT_SEND_DELAY_DEFAULT;
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const kb = bytes / 1024;
  if (kb < 1024) return `${kb.toFixed(1)} KB`;
  const mb = kb / 1024;
  return `${mb.toFixed(1)} MB`;
}
