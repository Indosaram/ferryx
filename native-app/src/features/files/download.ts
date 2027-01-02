// Hands a file to the phone: saved to the cache, then to the system's share sheet.
import { Directory, File, Paths } from "expo-file-system";
import { shareAsync } from "expo-sharing";
import { Platform } from "react-native";

import type { Send } from "../preview/computer";
import type { Opened } from "./load";
import { pipeStream, type ReadOptions } from "./ranges";
import { type OpenedStream } from "./reference";

export class DownloadError extends Error {
  override readonly name = "DownloadError";
}

const ROOT = "opened-files";
/** Android does not say when the app that got a file has read it. */
const KEEP_MS = 60 * 60 * 1000;
/** The folders of files that are still being written. */
const writing = new Set<string>();

/** Removes what was handed out long ago, and what an app that was killed left half done. */
export function clearHandedOut(now = Date.now()): void {
  const root = new Directory(Paths.cache, ROOT);
  if (!root.exists) return;
  for (const entry of root.list()) {
    if (!writing.has(entry.name) && !(now - Number(entry.name) < KEEP_MS)) entry.delete();
  }
}

/** Writes a file into a folder of its own, named after the time. Half a file must never look like a whole one. */
async function written(path: string, write: (file: File) => Promise<void> | void): Promise<File> {
  clearHandedOut();
  let time = Date.now();
  while (new Directory(Paths.cache, ROOT, String(time)).exists) time += 1;
  const folder = new Directory(Paths.cache, ROOT, String(time));
  folder.create({ intermediates: true });
  writing.add(folder.name);
  try {
    const file = new File(folder, path.split(/[\\/]/).pop()?.replace(/[:*?"<>|%#]/g, "_") || "file");
    file.create();
    await write(file);
    return file;
  } catch (error) {
    folder.delete();
    throw error;
  } finally {
    writing.delete(folder.name);
  }
}

export const downloadStream = (send: Send, stream: OpenedStream, options: ReadOptions): Promise<File> =>
  written(stream.relPath, async (file) => {
    const handle = file.open();
    try {
      if (!(await pipeStream(send, stream, options, (chunk) => handle.writeBytes(chunk)))) throw new DownloadError("the computer stopped sending the file");
    } finally {
      handle.close();
    }
  });

/** What the viewer already holds needs no second read. */
export async function saveOpened(send: Send, { path, document, stream }: Opened, options: ReadOptions): Promise<File> {
  if (stream && "source" in document && "url" in document.source) return downloadStream(send, stream, options);
  return written(path, (file) => {
    if ("text" in document) file.write(document.text);
    else if ("base64" in document.source) file.write(document.source.base64, { encoding: "base64" });
  });
}

export const discard = (file: File): void => file.parentDirectory.delete();

/** Opens the share sheet. On iOS the other app has its own copy when the sheet is done. */
export async function handOver(file: File): Promise<void> {
  try {
    await shareAsync(file.uri);
  } finally {
    if (Platform.OS === "ios") discard(file);
  }
}
