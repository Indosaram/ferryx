import { useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../../strings";
import { Button, IconButton, Loading, space, Text } from "../../../ui";
import { type PickedFile, pathOfFile, removeFile, uploadFiles } from "../composer/files";
import { pickFiles } from "../composer/picking";
import type { FileReceipt } from "../composer/shared";
import type { ChatLane } from "../transcript/contract";

type Entry = { readonly id: number; readonly file: PickedFile; readonly state: "uploading" | "failed" | "ready"; readonly receipt?: FileReceipt; readonly problem?: string };

/** Files that go with an answer. An answer waits until each is uploaded or removed. */
export function useAnswerFiles(current: () => ChatLane) {
  const [entries, setEntries] = useState<readonly Entry[]>([]);
  const latest = useRef(entries);
  const next = useRef(0);
  const change = (work: (now: readonly Entry[]) => readonly Entry[]) => {
    latest.current = work(latest.current);
    setEntries(latest.current);
  };
  const patch = (id: number, more: Partial<Entry>) => change((now) => now.map((entry) => (entry.id === id ? { ...entry, ...more } : entry)));

  async function upload({ id, file }: Entry): Promise<void> {
    patch(id, { state: "uploading", problem: undefined });
    const before = latest.current.flatMap(({ receipt }) => (receipt ? [receipt] : []));
    const { files: [receipt], problem } = await uploadFiles(current(), [file], before);
    const wanted = latest.current.some((entry) => entry.id === id);
    // A failed one is read again when it is retried.
    if (receipt || !wanted) file.discard();
    if (!wanted) return void (receipt && removeFile(current(), receipt));
    patch(id, receipt ? { state: "ready", receipt } : { state: "failed", problem: problem ?? undefined });
  }

  return {
    entries,
    /** Null while one is on its way or failed. */
    paths: entries.every(({ state }) => state === "ready") ? entries.flatMap(({ receipt }) => (receipt ? [pathOfFile(receipt)] : [])) : null,
    async add() {
      const added = (await pickFiles("files").catch(() => [])).map((file): Entry => ({ id: next.current++, file, state: "uploading" }));
      change((now) => [...now, ...added]);
      for (const entry of added) await upload(entry);
    },
    retry: (entry: Entry) => void upload(entry),
    remove(entry: Entry) {
      change((now) => now.filter(({ id }) => id !== entry.id));
      if (entry.state === "failed") entry.file.discard();
      if (entry.receipt) void removeFile(current(), entry.receipt);
    },
  };
}

export function AnswerFiles({ files: { entries, retry, remove } }: { files: ReturnType<typeof useAnswerFiles> }) {
  const say = strings.chatWriting;
  return entries.map((entry) => (
    <View key={entry.id} testID="answer-file" style={styles.file}>
      <View style={styles.words}>
        <Text variant="secondary" numberOfLines={1}>{entry.file.name}</Text>
        {entry.state === "failed" ? <Text variant="caption" color="danger" accessibilityLiveRegion="polite">{entry.problem ?? say.prompt.uploadFailed(entry.file.name)}</Text> : null}
      </View>
      {entry.state === "uploading" ? <Loading label={say.prompt.uploading} inline /> : null}
      {entry.state === "failed" ? <Button label={say.prompt.retry} kind="plain" onPress={() => retry(entry)} /> : null}
      <IconButton icon="close" label={say.files.remove(entry.file.name)} color="textSecondary" onPress={() => remove(entry)} />
    </View>
  ));
}

const styles = StyleSheet.create({
  file: { flexDirection: "row", alignItems: "center", gap: space.s },
  words: { flex: 1 },
});
