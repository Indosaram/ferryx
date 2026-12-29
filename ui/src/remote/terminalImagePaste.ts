// A clipboard image pasted into the phone terminal: it is staged on the host that runs the pane
// (`workspace/paste-upload`, the route paired desktops use) and its path is what gets pasted.
import { quoteRemotePath } from "../lib/remoteProject";
import { safeRandomUUID } from "../lib/uuid";
import type { SupervisorFetch, SupervisorHttpResponse } from "./remoteSupervisor";

const UPLOAD_PATH = "/api/v1/workspace/paste-upload";
const CHUNK_BYTES = 32 * 1024;
const MAX_IMAGE_BYTES = 30 * 1024 * 1024;

/** A refusal whose message is shown to the person as it is. */
export class TerminalImagePasteError extends Error {}

function refusal(status: number): TerminalImagePasteError {
  if (status === 403) return new TerminalImagePasteError("Pasting images needs control access to that computer.");
  if (status === 404) return new TerminalImagePasteError("Update Ferryx on that computer to paste images from here.");
  return new TerminalImagePasteError("That computer didn't take the image. Try pasting it again.");
}

function remotePathOf(res: SupervisorHttpResponse): string | null {
  const text = typeof res.body === "string" ? res.body : new TextDecoder().decode(res.body);
  const body = JSON.parse(text) as { remotePath?: unknown };
  return typeof body.remotePath === "string" ? body.remotePath : null;
}

function base64(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
}

/** Uploads the image and answers its path on the host, quoted for a shell. */
export async function uploadTerminalImage(fetchLike: SupervisorFetch, image: Blob): Promise<string> {
  if (image.size === 0 || image.size > MAX_IMAGE_BYTES) {
    throw new TerminalImagePasteError("That image is empty or over 30 MB, so it wasn't pasted.");
  }
  const bytes = new Uint8Array(await image.arrayBuffer());
  const uploadId = safeRandomUUID();
  const extension = /^image\/(png|jpeg|gif|webp)$/.exec(image.type)?.[1] ?? "png";
  const totalChunks = Math.ceil(bytes.length / CHUNK_BYTES);
  let remotePath: string | null = null;
  for (let chunkIndex = 0; chunkIndex < totalChunks; chunkIndex += 1) {
    const res = await fetchLike(UPLOAD_PATH, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        requestId: safeRandomUUID(),
        uploadId,
        fileName: `paste-${uploadId}.${extension}`,
        chunkIndex,
        totalChunks,
        data: base64(bytes.subarray(chunkIndex * CHUNK_BYTES, (chunkIndex + 1) * CHUNK_BYTES)),
      }),
    });
    if (res.status < 200 || res.status >= 300) throw refusal(res.status);
    remotePath = remotePathOf(res) ?? remotePath;
  }
  if (remotePath === null) throw refusal(0);
  return quoteRemotePath(remotePath, remotePath.includes("\\") ? "windows" : "posix");
}
