import { useCallback, useState } from "react";

import type { PickSource } from "../../../../modules/ferryx-composer";
import { strings } from "../../../strings";
import type { ChatLane } from "../transcript/contract";
import { MAX_FILE_BYTES, type PickedFile, uploadFiles } from "./files";
import { pasted, pickFiles, textFile } from "./picking";
import type { FileReceipt } from "./shared";

type Options = {
  readonly current: () => ChatLane;
  readonly files: () => readonly FileReceipt[];
  readonly onFiles: (added: readonly FileReceipt[]) => void;
  readonly onProblem: (problem: string) => void;
};

/** Choosing files and uploading them. What is picked while others upload goes after them. */
export function useAttachments({ current, files, onFiles, onProblem }: Options) {
  const [uploading, setUploading] = useState(0);
  const say = strings.chatWriting.files;

  const upload = useCallback(async (picked: readonly PickedFile[]): Promise<boolean> => {
    const fits = picked.filter(({ size }) => size <= MAX_FILE_BYTES);
    const large = picked.find((file) => !fits.includes(file));
    if (large) onProblem(say.tooLarge(large.name));
    if (fits.length === 0) return false;
    setUploading((count) => count + fits.length);
    const result = await uploadFiles(current(), fits, files());
    setUploading((count) => count - fits.length);
    if (result.files.length > 0) onFiles(result.files);
    if (result.problem) onProblem(result.problem);
    return result.files.length === picked.length;
  }, [current, files, onFiles, onProblem, say]);

  const add = useCallback((picked: readonly PickedFile[]) => upload(picked).finally(() => picked.forEach((file) => file.discard())), [upload]);

  const from = useCallback(async (source: PickSource) => {
    try {
      await add(await pickFiles(source));
    } catch (error) {
      onProblem((error as { code?: unknown } | null)?.code === "CAMERA_UNAVAILABLE" ? say.noCamera : say.notRead);
    }
  }, [add, onProblem, say]);

  /** Resolves with a short text, which belongs into the message itself. */
  const paste = useCallback(async (isLong: (text: string) => boolean): Promise<string | null> => {
    const found = await pasted().catch(() => null);
    if (found === null) onProblem(say.pasteEmpty);
    else if (typeof found !== "string") await add([found]);
    else if (isLong(found)) await add([textFile(found)]);
    else return found;
    return null;
  }, [add, onProblem, say]);

  return { uploading, add, from, paste };
}
