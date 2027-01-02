// Files of a message: uploaded to the computer when they are picked, and named in the text.
import { CryptoDigestAlgorithm, digest, randomUUID } from "expo-crypto";

import { jsonOf, recordOf } from "../../machines/agents";
import { strings } from "../../../strings";
import type { ChatLane } from "../transcript/contract";
import { type FileReceipt, referenceChatRoute, referenceFileLimitMessage, referenceMentionPathOf, stageReferenceChatFile } from "./shared";
import { isUnknown, post, readQuery } from "./wire";

export type PickedFile = { readonly name: string; readonly type: string; readonly size: number; bytes(): Promise<Uint8Array>; /** Removes the copy the picker made. */ discard(): void };
export type Uploaded = { readonly files: readonly FileReceipt[]; readonly problem: string | null };

const UPLOAD_MS = 120_000;
const NAMES_SHOWN = 3;
/** Checked before a file is read: a large video must not fill the memory of the phone. */
export const MAX_FILE_BYTES = 10 * 1024 * 1024;

class FileRefusal extends Error {
  constructor(readonly code: string, readonly details?: unknown) {
    super(code);
  }
}

const hex = (bytes: ArrayBuffer) => [...new Uint8Array(bytes)].map((byte) => byte.toString(16).padStart(2, "0")).join("");

/** React Native's signal lacks the method that the shared code calls. */
function signal(): AbortSignal {
  return Object.assign(new AbortController().signal, { throwIfAborted: () => undefined });
}

async function removeById(lane: ChatLane, id: string): Promise<boolean> {
  try {
    const answer = await lane.link.connection()?.fetch(`${referenceChatRoute(lane.session.sessionId, `files/${encodeURIComponent(id)}`)}?${readQuery({ ...lane, target: lane.target && { target: lane.target.target } })}`, { method: "DELETE" });
    return answer !== undefined && ((answer.status >= 200 && answer.status < 300) || (answer.status === 404 && recordOf(jsonOf(answer)?.error) !== null));
  } catch {
    return false;
  }
}

/** False when the computer still has it: it may be part of a message that is on its way. */
export const removeFile = (lane: ChatLane, file: FileReceipt) => removeById(lane, file.receipt.attachmentId);

function reasonOf(error: unknown): { readonly text: string; readonly all: boolean } {
  const say = strings.chatWriting.files;
  const { code, details } = error instanceof Error ? (error as { code?: unknown; details?: unknown }) : {};
  const limit = referenceFileLimitMessage(code, details);
  if (limit) return { text: limit, all: recordOf(details)?.limit === "fileCount" };
  if (code === "FORBIDDEN") return { text: say.viewOnly, all: true };
  if (code === "NO_CONNECTION" || code === "NO_TARGET") return { text: say.offline, all: true };
  return { text: say.failed, all: true };
}

/** Uploads one after the other. What could not be added is named, and the rest still goes. */
export async function uploadFiles(lane: ChatLane, picked: readonly PickedFile[], before: readonly FileReceipt[]): Promise<Uploaded> {
  const files: FileReceipt[] = [];
  const skipped: string[] = [];
  const reasons = new Set<string>();
  const { target } = lane;
  try {
    for (const [index, file] of picked.entries()) {
      try {
        if (!target) throw new FileRefusal("NO_TARGET");
        const used = [...before, ...files];
        files.push(await stageReferenceChatFile(
          {
            transport: {
              async stage(_target, params) {
                const reply = await post(lane, "files", { requestId: randomUUID(), params, timeoutMs: UPLOAD_MS });
                if (!reply.ok) throw new FileRefusal(isUnknown(reply) ? "FAILED" : reply.code, reply.details);
                return reply.data;
              },
              cancel: (_target, id) => removeById(lane, id),
              remove: (_target, id) => removeById(lane, id),
            },
            digest: async (bytes) => hex(await digest(CryptoDigestAlgorithm.SHA256, new Uint8Array(bytes))),
          },
          target,
          {
            name: file.name, type: file.type, size: file.size,
            arrayBuffer: async () => {
              const bytes = await file.bytes();
              return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer;
            },
          },
          signal(),
          { fileCount: used.length, turnBytes: used.reduce((sum, { receipt }) => sum + receipt.sizeBytes, 0) },
        ));
      } catch (error) {
        const reason = reasonOf(error);
        reasons.add(reason.text);
        const left = reason.all ? picked.slice(index) : [file];
        skipped.push(...left.map(({ name }) => name));
        if (reason.all) break;
      }
    }
  } finally {
    for (const file of picked) file.discard();
  }
  return { files, problem: problemOf(picked.length, skipped, [...reasons]) };
}

function problemOf(count: number, skipped: readonly string[], reasons: readonly string[]): string | null {
  if (skipped.length === 0) return null;
  if (count === 1) return reasons.join(" ");
  const more = skipped.length - NAMES_SHOWN;
  return strings.chatWriting.files.skipped(skipped.slice(0, NAMES_SHOWN).join(", "), Math.max(0, more), reasons.join(" "));
}

export const pathOfFile = ({ mentionText }: FileReceipt): string => referenceMentionPathOf(mentionText) ?? "";

/** The text without the file's name. */
export function withoutMention(text: string, file: FileReceipt): string {
  const mention = `@${pathOfFile(file)}`;
  const at = text.indexOf(mention);
  if (at < 0) return text;
  const after = text.slice(at + mention.length);
  return text.slice(0, at) + (after.startsWith(" ") ? after.slice(1) : after);
}
export const isNamed = (text: string, file: FileReceipt): boolean => text.includes(`@${pathOfFile(file)}`);
