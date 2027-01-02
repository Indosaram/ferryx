import { File } from "expo-file-system";
import { shareAsync } from "expo-sharing";
import { Platform } from "react-native";

import { clearHandedOut, downloadStream, handOver, saveOpened } from "./download";
import { pipeStream } from "./ranges";
import type { OpenedStream } from "./reference";

const mockDisk = new Map<string, number[] | string>();

jest.mock("./ranges");
jest.mock("expo-sharing", () => ({ shareAsync: jest.fn(async () => {}) }));
jest.mock("expo-file-system", () => {
  const inside = (uri: string) => [...mockDisk.keys()].filter((key) => key.startsWith(`${uri}/`));
  class Directory {
    readonly uri: string;
    constructor(...parts: string[]) {
      this.uri = parts.join("/");
    }
    get name() {
      return this.uri.split("/").pop();
    }
    get exists() {
      return inside(this.uri).length > 0;
    }
    create() {}
    list() {
      return [...new Set(inside(this.uri).map((key) => key.slice(this.uri.length + 1).split("/")[0]!))].map((name) => new Directory(this.uri, name));
    }
    delete() {
      for (const key of inside(this.uri)) mockDisk.delete(key);
    }
  }
  class FakeFile {
    readonly uri: string;
    readonly parentDirectory: Directory;
    constructor(folder: Directory, name: string) {
      this.uri = `${folder.uri}/${name}`;
      this.parentDirectory = folder;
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
  return { File: FakeFile, Directory, Paths: { cache: "cache" } };
});

const pipe = jest.mocked(pipeStream);
const send = jest.fn();
const options = { signal: new AbortController().signal, onProgress: () => {} };
const stream: OpenedStream = { streamToken: "t", relPath: "out/film?.mp4", kind: "video", mediaType: "video/mp4", size: 3, version: "1" };

const HOUR = 60 * 60 * 1000;
const NOW = 1_800_000_000_000;

beforeEach(() => {
  mockDisk.clear();
  jest.spyOn(Date, "now").mockReturnValue(NOW);
});
afterEach(() => jest.restoreAllMocks());

test("a whole file is kept under a name every phone accepts and handed over", async () => {
  pipe.mockImplementation(async (_send, _stream, _options, write) => {
    write(new Uint8Array([1, 2]));
    write(new Uint8Array([3]));
    return true;
  });
  const file = await downloadStream(send, stream, options);
  expect([...mockDisk]).toEqual([[`cache/opened-files/${NOW}/film_.mp4`, [1, 2, 3]]]);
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
  expect([...mockDisk]).toEqual([[`cache/opened-files/${NOW}/b.md`, "# b"]]);
  expect(pipe).not.toHaveBeenCalled();
});

const save = (path: string) =>
  saveOpened(send, { path, line: null, document: { kind: "markdown", text: path }, origin: null, size: 3, stream: null, close: async () => {} }, options);

test.each([
  ["ios", 0],
  ["android", 1],
] as const)("on %s %i copies stay after the share sheet", async (os, left) => {
  jest.replaceProperty(Platform, "OS", os);
  await handOver(await save("a.md"));
  expect(mockDisk.size).toBe(left);
});

test("an hour later a copy is cleared, like one that an app which was killed left half done", async () => {
  mockDisk.set(`cache/opened-files/${NOW - HOUR}/old.md`, "old");
  mockDisk.set(`cache/opened-files/${NOW - HOUR + 1}/new.md`, "new");
  mockDisk.set("cache/opened-files/film.mp4/part", "left by an older version");
  clearHandedOut();
  expect([...mockDisk.values()]).toEqual(["new"]);
});

test("two files of one name do not write over each other", async () => {
  await save("a/b.md");
  await save("c/b.md");
  expect([...mockDisk.values()]).toEqual(["a/b.md", "c/b.md"]);
});

test("a file that takes longer than an hour to arrive is not cleared by the next one", async () => {
  let finish!: (whole: boolean) => void;
  pipe.mockImplementation((_send, _stream, _options, write) => {
    write(new Uint8Array([1]));
    return new Promise((resolve) => (finish = resolve));
  });
  const slow = downloadStream(send, stream, options);
  jest.mocked(Date.now).mockReturnValue(NOW + 2 * HOUR);
  await save("b.md");
  finish(true);
  expect(mockDisk.has((await slow).uri)).toBe(true);
});
