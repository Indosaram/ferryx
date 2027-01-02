// The files of a message. The engine takes them as base64 inside the request.
import { getMimeType, providerAttachmentLimit, safeAttachmentName } from "../../../../../ui/src/mail/app/utils/attachmentPolicy";
import type { PickedFile } from "../../chat/composer/files";
import type { Wire } from "../data";
import { composeWords } from "./words";

export { getMimeType, providerAttachmentLimit, safeAttachmentName };

export const MAX_FILES = 10;
export const MIB = 1024 * 1024;
/** What may stand inside the text. */
export const MAX_PICTURE_BYTES = 2 * MIB;

export const sizeOf = ({ data }: Pick<Wire.ComposeAttachment, "data">): number => Math.max(0, Math.floor((data.length * 3) / 4) - (data.endsWith("==") ? 2 : data.endsWith("=") ? 1 : 0));

const CHUNK = 0x7ffe; // A multiple of three, so that the parts join.
export function toBase64(bytes: Uint8Array): string {
  const parts: string[] = [];
  for (let at = 0; at < bytes.length; at += CHUNK) parts.push(btoa(String.fromCharCode(...bytes.subarray(at, at + CHUNK))));
  return parts.join("");
}

/** Reads what was picked while it fits. `problem` says what was left out. */
export async function readFiles(picked: readonly PickedFile[], already: readonly Wire.ComposeAttachment[], email: string | undefined): Promise<{ files: Wire.ComposeAttachment[]; problem: string | null }> {
  const say = composeWords.errors;
  const limit = providerAttachmentLimit(email);
  const files: Wire.ComposeAttachment[] = [];
  let problem: string | null = null;
  let total = already.reduce((sum, file) => sum + sizeOf(file), 0);
  for (const file of picked) {
    try {
      // Checked before it is read: a large video must not fill the memory of the phone.
      if (already.length + files.length >= MAX_FILES) problem = say.tooMany(MAX_FILES);
      else if (file.size > limit) problem = say.fileTooLarge(file.name, limit / MIB);
      else if (total + file.size > limit) problem = say.tooLarge(limit / MIB);
      else {
        const bytes = await file.bytes();
        total += bytes.byteLength;
        if (total > limit) problem = say.tooLarge(limit / MIB);
        else files.push({ filename: safeAttachmentName(file.name), mime_type: file.type || getMimeType(file.name), data: toBase64(bytes) });
      }
    } catch {
      problem = say.file;
    } finally {
      file.discard();
    }
  }
  return { files, problem };
}
