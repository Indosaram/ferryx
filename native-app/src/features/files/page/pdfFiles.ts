import { fromBase64 } from "../../../../../ui/src/lib/previewAssets";
// Made by build.ts out of pdfjs-dist: character maps for CJK text and the image decoders.
import files from "pdf-files";

/** pdf.js asks for these by name; here they come with the page, because it may not load anything. */
export class CarriedFiles {
  async fetch({ filename }: { filename: string }): Promise<Uint8Array> {
    const data = files[filename];
    if (data === undefined) throw new Error(`${filename} is not part of this app`);
    return fromBase64(data);
  }
}
