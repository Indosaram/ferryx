import type { ComposeAttachment } from "../types";

const MAX_NAME_LENGTH = 128;

/** A file name without path or control characters, keeping the extension when it is shortened. */
export function safeAttachmentName(raw: string): string {
  const leaf = raw.split(/[\\/]/).pop() ?? "";
  // eslint-disable-next-line no-control-regex
  const name = leaf.replace(/[\u0000-\u001f\u007f\u202a-\u202e\u2066-\u2069]/g, "").replace(/^[.\s]+|[.\s]+$/g, "");
  if (!name) return "attachment";
  const characters = Array.from(name);
  if (characters.length <= MAX_NAME_LENGTH) return name;
  const dot = name.lastIndexOf(".");
  const extension = dot > 0 && name.length - dot <= 12 ? name.slice(dot) : "";
  return characters.slice(0, MAX_NAME_LENGTH - extension.length).join("") + extension;
}

const MIB = 1024 * 1024;
const ICLOUD_DOMAINS = new Set(["icloud.com", "me.com", "mac.com"]);

/**
 * The total attachment size the account's provider accepts in one message: 20 MB for iCloud
 * (support.apple.com/102198), otherwise the 25 MB of Gmail (support.google.com/mail/answer/6584).
 */
export function providerAttachmentLimit(accountEmail: string | undefined): number {
  const domain = accountEmail?.split("@").pop()?.toLowerCase() ?? "";
  return (ICLOUD_DOMAINS.has(domain) ? 20 : 25) * MIB;
}

/** The files of a local draft, which the encrypted store keeps with the draft itself. */
export function storedDraftAttachments(json: string): ComposeAttachment[] {
  return JSON.parse(json) as ComposeAttachment[];
}

export function getMimeType(filename: string): string {
  const ext = filename.split(".").pop()?.toLowerCase() ?? "";
  const mimeMap: Record<string, string> = {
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
  return mimeMap[ext] ?? "application/octet-stream";
}
