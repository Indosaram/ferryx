// A picture pasted into the terminal: it is stored on the computer that runs the session, and the
// program gets its path, as with the desktop app.
import type { PastedImage } from "../../../modules/ferryx-terminal";
import type { LiveConnection } from "../../connection/types";
import { strings } from "../../strings";
import { quoteRemotePath } from "./shared";

const PATH = "/api/v1/workspace/paste-upload";
const CHUNK_BYTES = 32 * 1024;
const MAX_BYTES = 30 * 1024 * 1024;

/** The message is for the person. */
export class ImageRefused extends Error {}

export type ImageFiles = {
  readImage(token: string, offset: number, length: number): Promise<string>;
  discardImage(token: string): Promise<void>;
};

function refusal(status: number): ImageRefused {
  const say = strings.terminal.image;
  return new ImageRefused(status === 403 ? say.notAllowed : status === 404 ? say.update : say.failed);
}

/** Uploads the picture and answers its path on the computer, quoted for a shell. It always removes the phone's copy. */
export async function uploadImage({ token, mimeType = "", size = 0 }: PastedImage, connection: LiveConnection | null, files: ImageFiles, newId: () => string): Promise<string> {
  if (!token) throw new ImageRefused(strings.terminal.image.unreadable);
  try {
    if (size === 0 || size > MAX_BYTES) throw new ImageRefused(strings.terminal.image.tooLarge);
    if (!connection) throw refusal(0);
    const uploadId = newId();
    const ext = mimeType.split("/")[1]?.split(";")[0]?.replace(/[^a-zA-Z0-9]/g, "") || "png";
    const totalChunks = Math.ceil(size / CHUNK_BYTES);
    let path: unknown;
    for (let chunkIndex = 0; chunkIndex < totalChunks; chunkIndex += 1) {
      const response = await connection.fetch(PATH, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          requestId: newId(), uploadId, fileName: `paste-${uploadId}.${ext}`, chunkIndex, totalChunks,
          data: await files.readImage(token, chunkIndex * CHUNK_BYTES, CHUNK_BYTES),
        }),
      });
      if (response.status < 200 || response.status >= 300) throw refusal(response.status);
      path = (JSON.parse(new TextDecoder().decode(response.body)) as { remotePath?: unknown }).remotePath ?? path;
    }
    if (typeof path !== "string") throw refusal(0);
    return quoteRemotePath(path, path.includes("\\") ? "windows" : "posix");
  } finally {
    await files.discardImage(token).catch(() => undefined);
  }
}
