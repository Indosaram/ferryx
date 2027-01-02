// Gets a picture of the chat out of it.
import * as Clipboard from "expo-clipboard";
import { Directory, File, Paths } from "expo-file-system";
import * as Sharing from "expo-sharing";

import type { HostImage } from "./requests";

const FOLDER = "shared-pictures";

/** The system's sheet, which also saves it. Another app may read the file until the next one is shared. */
export async function sharePicture({ base64, mediaType }: HostImage): Promise<void> {
  const folder = new Directory(Paths.cache, FOLDER);
  if (folder.exists) folder.delete();
  folder.create({ intermediates: true });
  const file = new File(folder, `ferryx-image.${mediaType.split("/")[1]!.replace("jpeg", "jpg").replace(/\W.*$/, "")}`);
  file.write(base64, { encoding: "base64" });
  await Sharing.shareAsync(file.uri, { mimeType: mediaType });
}

export const copyPicture = ({ base64 }: HostImage): Promise<void> => Clipboard.setImageAsync(base64);
