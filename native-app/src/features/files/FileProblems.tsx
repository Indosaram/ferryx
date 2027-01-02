import { useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, ErrorNote, space, Text } from "../../ui";
import type { Failure } from "./failures";

const say = strings.files;

export function FileFailure({ failure, onRetry }: { failure: Failure; onRetry: () => void }) {
  const [open, setOpen] = useState(false);
  return (
    <View testID="file-error" style={styles.note}>
      <ErrorNote message={failure.message} action={failure.retryable ? { label: say.tryAgain, onPress: onRetry } : undefined} />
      {failure.detail ? <Button testID="error-details" kind="plain" label={open ? say.hideDetails : say.details} onPress={() => setOpen(!open)} /> : null}
      {open ? (
        <Text testID="error-detail" variant="mono" color="textSecondary" selectable>
          {failure.detail}
        </Text>
      ) : null}
    </View>
  );
}

const UNITS = ["B", "KB", "MB", "GB"];

export function sizeText(bytes: number): string {
  const unit = Math.min(Math.floor(Math.log2(Math.max(bytes, 1)) / 10), UNITS.length - 1);
  const value = bytes / 1024 ** unit;
  return `${unit > 0 && value < 10 ? value.toFixed(1) : Math.round(value)} ${UNITS[unit]}`;
}

export type LargeFileProps = { size: number; percent: number | null; failed: boolean; onDownload: () => void; onCancel: () => void };

export function LargeFile({ size, percent, failed, onDownload, onCancel }: LargeFileProps) {
  return (
    <View testID="file-large" style={[styles.note, styles.large]}>
      <Text style={styles.centered}>{say.large(sizeText(size))}</Text>
      {failed ? <ErrorNote message={say.downloadFailed} /> : null}
      {percent === null ? (
        <Button testID="download" kind="primary" label={say.download} onPress={onDownload} />
      ) : (
        <DownloadProgress percent={percent} onCancel={onCancel} />
      )}
    </View>
  );
}

export function DownloadProgress({ percent, onCancel }: { percent: number; onCancel: () => void }) {
  return (
    <View style={styles.progress}>
      <Text testID="download-progress" variant="secondary" color="textSecondary" accessibilityRole="progressbar" accessibilityValue={{ min: 0, max: 100, now: percent }}>
        {say.downloading(percent)}
      </Text>
      <Button testID="download-cancel" kind="plain" label={say.cancel} onPress={onCancel} />
    </View>
  );
}

const styles = StyleSheet.create({
  note: { padding: space.l, gap: space.m },
  large: { flex: 1, justifyContent: "center", alignItems: "center" },
  centered: { textAlign: "center" },
  progress: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", justifyContent: "center", gap: space.m },
});
