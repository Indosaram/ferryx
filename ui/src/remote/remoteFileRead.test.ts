import { describe, expect, it, vi } from "vitest";

import { readWholeFile, type FileReadSend } from "./remoteFileRead";

const chunk = (offset: number, data: string, eof: boolean, version = "v1") => ({
  status: 200,
  body: JSON.stringify({
    relPath: "a.png",
    text: "",
    kind: "image",
    mediaType: "image/png",
    size: 6,
    offset,
    eof,
    version,
    dataBase64: btoa(data),
  }),
});

describe("readWholeFile", () => {
  it("joins the chunks of one image and sends the version back", async () => {
    const send = vi.fn<FileReadSend>()
      .mockResolvedValueOnce(chunk(0, "abc", false))
      .mockResolvedValueOnce(chunk(3, "def", true));
    const outcome = await readWholeFile(send, { path: "a.png" }, {});
    expect(outcome?.ok && new TextDecoder().decode(outcome.file.bytes!)).toBe("abcdef");
    expect(JSON.parse(send.mock.calls[1]![0])).toMatchObject({ offset: 3, version: "v1" });
  });

  it("refuses a file whose version changes between chunks", async () => {
    const send = vi.fn<FileReadSend>()
      .mockResolvedValueOnce(chunk(0, "abc", false))
      .mockResolvedValueOnce(chunk(3, "def", true, "v2"));
    const outcome = await readWholeFile(send, { path: "a.png" }, {});
    expect(outcome?.ok === false && outcome.response?.status).toBe(409);
  });

  it("retries without the new fields against a computer that does not know them", async () => {
    const send = vi.fn<FileReadSend>()
      .mockResolvedValueOnce({ status: 400, body: JSON.stringify({ error: { code: "INVALID_REQUEST" } }) })
      .mockResolvedValueOnce({ status: 200, body: JSON.stringify({ relPath: "a.md", text: "hi" }) });
    const outcome = await readWholeFile(send, { path: "a.md", registryId: "omo" }, {});
    expect(outcome?.ok && outcome.file.text).toBe("hi");
    expect(JSON.parse(send.mock.calls[1]![0])).toEqual({ path: "a.md" });
  });

  it("stops asking once the viewer is closed", async () => {
    const controller = new AbortController();
    const send = vi.fn<FileReadSend>(async () => {
      controller.abort();
      return chunk(0, "abc", false);
    });
    await expect(readWholeFile(send, { path: "a.png" }, { signal: controller.signal })).rejects.toThrow();
    expect(send).toHaveBeenCalledTimes(1);
  });
});
