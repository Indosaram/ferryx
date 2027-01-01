// Hands a file to the phone: saved to the cache, then to the system's share sheet.
import { Directory, File, Paths } from "expo-file-system";
import { shareAsync } from "expo-sharing";

import type { Send } from "../preview/computer";
import type { Opened } from "./load";
import { pipeStream, type ReadOptions } from "./ranges";
import { type OpenedStream } from "./reference";

export class DownloadError extends Error {
  override readonly name = "DownloadError";
}

/** The place for handed out files. Whatever an earlier download left there is removed. */
function place(path: string): File {
  const folder = new Directory(Paths.cache, "opened-files");
  if (folder.exists) folder.delete();
  folder.create();
  const name = path.split(/[\\/]/).pop()?.replace(/[:*?"<>|%#]/g, "_") || "file";
  return new File(folder, name);
}

export async function downloadStream(send: Send, stream: OpenedStream, options: ReadOptions): Promise<File> {
  const file = place(stream.relPath);
  file.create();
  const handle = file.open();
  let whole = false;
  try {
    whole = await pipeStream(send, stream, options, (chunk) => handle.writeBytes(chunk));
  } finally {
    handle.close();
    // Half a file must never look like a whole one.
    if (!whole) file.delete();
  }
  if (!whole) throw new DownloadError("the computer stopped sending the file");
  return file;
}

/** What the viewer already holds needs no second read. */
export async function saveOpened(send: Send, { path, document, stream }: Opened, options: ReadOptions): Promise<File> {
  if (stream && "source" in document && "url" in document.source) return downloadStream(send, stream, options);
  const file = place(path);
  file.create();
  if ("text" in document) file.write(document.text);
  else if ("base64" in document.source) file.write(document.source.base64, { encoding: "base64" });
  return file;
}

export const handOver = (file: File): Promise<void> => shareAsync(file.uri);
