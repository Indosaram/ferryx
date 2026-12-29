// @vitest-environment node
import { describe, expect, it, vi } from "vitest";

import type { SupervisorFetch } from "./remoteSupervisor";
import { TerminalImagePasteError, uploadTerminalImage } from "./terminalImagePaste";

const image = (size: number) => new Blob([new Uint8Array(size)], { type: "image/png" });

describe("uploadTerminalImage", () => {
  it("sends the image in order as chunks of one upload and answers the quoted host path", async () => {
    const bodies: Array<{ uploadId: string; chunkIndex: number; totalChunks: number; fileName: string }> = [];
    const fetchLike: SupervisorFetch = async (_path, init) => {
      const body = JSON.parse(String(init?.body));
      bodies.push(body);
      const last = body.chunkIndex + 1 === body.totalChunks;
      return { status: 200, body: JSON.stringify({ chunkIndex: body.chunkIndex, remotePath: last ? "/tmp/a b/x.png" : null }) };
    };
    await expect(uploadTerminalImage(fetchLike, image(40 * 1024))).resolves.toBe("'/tmp/a b/x.png'");
    expect(bodies.map((body) => [body.chunkIndex, body.totalChunks])).toEqual([[0, 2], [1, 2]]);
    expect(new Set(bodies.map((body) => body.uploadId)).size).toBe(1);
    expect(bodies[0].fileName.endsWith(".png")).toBe(true);
  });

  it("stops at the first refusal", async () => {
    const fetchLike = vi.fn(async () => ({ status: 403, body: "" }));
    await expect(uploadTerminalImage(fetchLike, image(40 * 1024))).rejects.toBeInstanceOf(TerminalImagePasteError);
    expect(fetchLike).toHaveBeenCalledTimes(1);
  });
});
