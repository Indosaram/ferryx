import { fromBase64 } from "../../../../../ui/src/lib/previewAssets";
// Made by build.ts out of pdfjs-dist: character maps for Korean and Japanese text and the image decoders.
import files from "pdf-files";

/** Within the plane that UCS-2 reaches, both maps name the same characters. */
const carried = (name: string) => files[name] ?? files[name.replace("-UCS2-", "-UTF16-")];

/** pdf.js asks for these by name; here they come with the page, because it may not load anything. */
export class CarriedFiles {
  async fetch({ filename }: { filename: string }): Promise<Uint8Array> {
    const data = carried(filename);
    if (data === undefined) throw new Error(`${filename} is not part of this app`);
    const unpacked = new Blob([new Uint8Array(fromBase64(data))]).stream().pipeThrough(new DecompressionStream("gzip"));
    return new Uint8Array(await new Response(unpacked).arrayBuffer());
  }
}
