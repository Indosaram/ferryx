// Gets a picture of the chat out of it.
import * as Clipboard from "expo-clipboard";
import { Directory, File, Paths } from "expo-file-system";
import * as Sharing from "expo-sharing";

import type { HostImage } from "./requests";

const FOLDER = "shared-pictures";

/** Another app may still read what was shared shortly ago. */
const READ_MS = 3_600_000;

/** The system's sheet, which also saves it. */
export async function sharePicture({ base64, mediaType }: HostImage): Promise<void> {
  const folder = new Directory(Paths.cache, FOLDER);
  folder.create({ intermediates: true, idempotent: true });
  for (const old of folder.list()) if (old instanceof File && Date.now() - (old.modificationTime ?? 0) > READ_MS) old.delete();
  const type = /^image\/(\w+)/.exec(mediaType)?.[1] ?? "png";
  const file = new File(folder, `ferryx-image-${Date.now()}.${type === "jpeg" ? "jpg" : type}`);
  file.write(base64, { encoding: "base64" });
  await Sharing.shareAsync(file.uri, { mimeType: mediaType });
}

export const copyPicture = ({ base64 }: HostImage): Promise<void> => Clipboard.setImageAsync(base64);
