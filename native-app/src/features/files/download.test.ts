import { File } from "expo-file-system";
import { shareAsync } from "expo-sharing";

import { downloadStream, handOver, saveOpened } from "./download";
import { pipeStream } from "./ranges";
import type { OpenedStream } from "./reference";

const mockDisk = new Map<string, number[] | string>();

jest.mock("./ranges");
jest.mock("expo-sharing", () => ({ shareAsync: jest.fn(async () => {}) }));
jest.mock("expo-file-system", () => {
  class FakeFile {
    readonly uri: string;
    constructor(folder: { uri: string }, name: string) {
      this.uri = `${folder.uri}/${name}`;
    }
    create() {
      mockDisk.set(this.uri, []);
    }
    delete() {
      mockDisk.delete(this.uri);
    }
    write(text: string) {
      mockDisk.set(this.uri, text);
    }
    open() {
      const bytes: number[] = [];
      mockDisk.set(this.uri, bytes);
      return { writeBytes: (chunk: Uint8Array) => void bytes.push(...chunk), close() {} };
    }
  }
  class Directory {
    readonly exists = true;
    readonly uri: string;
    constructor(root: string, name: string) {
      this.uri = `${root}/${name}`;
    }
    create() {}
    delete() {
      for (const uri of [...mockDisk.keys()]) if (uri.startsWith(this.uri)) mockDisk.delete(uri);
    }
  }
  return { File: FakeFile, Directory, Paths: { cache: "cache" } };
});

const pipe = jest.mocked(pipeStream);
const send = jest.fn();
const options = { signal: new AbortController().signal, onProgress: () => {} };
const stream: OpenedStream = { streamToken: "t", relPath: "out/film?.mp4", kind: "video", mediaType: "video/mp4", size: 3, version: "1" };

beforeEach(() => mockDisk.clear());

test("a whole file is kept under a name every phone accepts and handed over", async () => {
  pipe.mockImplementation(async (_send, _stream, _options, write) => {
    write(new Uint8Array([1, 2]));
    write(new Uint8Array([3]));
    return true;
  });
  const file = await downloadStream(send, stream, options);
  expect([...mockDisk]).toEqual([["cache/opened-files/film_.mp4", [1, 2, 3]]]);
  await handOver(file);
  expect(shareAsync).toHaveBeenCalledWith(file.uri);
  expect(file).toBeInstanceOf(File);
});

test("half a file is never left behind, whether the computer stops or the read fails", async () => {
  pipe.mockImplementation(async (_send, _stream, _options, write) => {
    write(new Uint8Array([1]));
    return false;
  });
  await expect(downloadStream(send, stream, options)).rejects.toThrow("stopped sending");
  expect(mockDisk.size).toBe(0);
  pipe.mockRejectedValue(new Error("gone"));
  await expect(downloadStream(send, stream, options)).rejects.toThrow("gone");
  expect(mockDisk.size).toBe(0);
});

test("a text the viewer holds is saved without asking the computer again", async () => {
  pipe.mockClear();
  await saveOpened(send, { path: "a/b.md", line: null, document: { kind: "markdown", text: "# b" }, origin: null, size: 3, stream: null, close: async () => {} }, options);
  expect([...mockDisk]).toEqual([["cache/opened-files/b.md", "# b"]]);
  expect(pipe).not.toHaveBeenCalled();
});
