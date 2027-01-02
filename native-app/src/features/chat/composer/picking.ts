// Files from the system's pickers and the clipboard, read only when they are uploaded.
import * as Clipboard from "expo-clipboard";
import { File } from "expo-file-system";

import { pick, type PickSource } from "../../../../modules/ferryx-composer";
import type { PickedFile } from "./files";

const inMemory = (name: string, type: string, bytes: Uint8Array): PickedFile => ({ name, type, size: bytes.byteLength, bytes: async () => bytes });
export const textFile = (text: string): PickedFile => inMemory("pasted text.txt", "text/plain", new TextEncoder().encode(text));

export async function pickFiles(source: PickSource): Promise<readonly PickedFile[]> {
  return (await pick(source)).map(({ uri, name, type, size }) => ({
    name, type, size,
    async bytes() {
      const copy = new File(uri);
      try {
        return await copy.bytes();
      } finally {
        copy.delete();
      }
    },
  }));
}

/** The picture on the clipboard as a file, else its text. Null when it holds neither. */
export async function pasted(): Promise<PickedFile | string | null> {
  if (await Clipboard.hasImageAsync()) {
    const image = await Clipboard.getImageAsync({ format: "png" });
    const base64 = image?.data.slice(image.data.indexOf(",") + 1);
    if (base64) return inMemory("pasted image.png", "image/png", Uint8Array.from(atob(base64), (letter) => letter.charCodeAt(0)));
  }
  return (await Clipboard.getStringAsync()) || null;
}
