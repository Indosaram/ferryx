import { useEffect, useRef, useState } from "react";
import { StyleSheet, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup } from "../../ui/Row";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import { estimateBase64Bytes, formatBytes, getMimeType, isDangerousAttachment } from "./attachmentSafety";
import type { AttachmentsSheetProps, ComposeAttachment } from "./types";
import { MAX_FILE_COUNT, MAX_FILE_SIZE, MAX_TOTAL_SIZE } from "./types";

/**
 * Manages attachments for a draft: adding, removing, clearing, enforcing size
 * and count limits, and confirming before opening dangerous attachments.
 *
 * CHECK: Contract Section 4 includes web drag-and-drop (`dataTransfer.types`,
 * `dragDepthRef`). Native iOS/Android uses the document picker (`onPickFiles`)
 * instead.
 *
 * CHECK: Contract Section 4 does not clamp `providerSizeLimitBytes` against
 * `MAX_TOTAL_SIZE` (Section 8 defect). Clamped here; verify whether a provider
 * is ever allowed to exceed 50 MiB total.
 *
 * CHECK: Contract Section 4 rejects the entire batch when count exceeds 10,
 * while skipping individual files that exceed per-file or total size. Preserved
 * here; verify whether native picker should behave symmetrically.
 */
export function AttachmentsSheet({
  isOpen,
  attachments,
  loading,
  offline,
  error,
  providerSizeLimitBytes,
  onPickFiles,
  onAddAttachments,
  onRemoveAttachment,
  onClearAttachments,
  onOpenAttachment,
  onRetry,
  onClose,
  onNotify,
  deps,
}: AttachmentsSheetProps) {
  const { fontScale } = useWindowDimensions();
  const largeText = fontScale >= deps.tokens.largeTextScale;
  const [isReading, setIsReading] = useState(false);
  const [pendingDangerous, setPendingDangerous] = useState<ComposeAttachment | null>(null);
  const [openingDangerous, setOpeningDangerous] = useState(false);

  const readingRef = useRef(false);
  const sessionRef = useRef(0);
  const prevOpenRef = useRef(isOpen);

  // Invalidate any in-flight file reads if the sheet closes or unmounts (fixes Section 8 defect).
  useEffect(() => {
    if (!isOpen && prevOpenRef.current) {
      sessionRef.current += 1;
      readingRef.current = false;
      setIsReading(false);
      setPendingDangerous(null);
    }
    prevOpenRef.current = isOpen;
  }, [isOpen]);

  useEffect(() => {
    return () => {
      sessionRef.current += 1;
      readingRef.current = false;
    };
  }, []);

  if (!isOpen) return null;

  const maxFileSize = Math.min(providerSizeLimitBytes ?? MAX_FILE_SIZE, MAX_FILE_SIZE);
  const maxTotalSize = Math.min(providerSizeLimitBytes ?? MAX_TOTAL_SIZE, MAX_TOTAL_SIZE);
  const maxTotalMb = Math.floor(maxTotalSize / (1024 * 1024));

  const existingTotalBytes = attachments.reduce((sum, item) => sum + estimateBase64Bytes(item.data), 0);

  const handlePick = async () => {
    if (readingRef.current) {
      onNotify("error", "Attachments are still loading.");
      return;
    }
    readingRef.current = true;
    setIsReading(true);
    const session = sessionRef.current;

    try {
      const incoming = await onPickFiles();
      if (session !== sessionRef.current) return;
      if (incoming.length === 0) return;

      if (attachments.length + incoming.length > MAX_FILE_COUNT) {
        deps.haptic("error");
        onNotify("error", `You can attach up to ${MAX_FILE_COUNT} files.`);
        return;
      }

      let runningTotal = existingTotalBytes;
      const accepted = [];
      for (const file of incoming) {
        if (file.size > maxFileSize) {
          deps.haptic("error");
          onNotify("error", `${file.name} exceeds the file size limit.`);
          continue;
        }
        if (runningTotal + file.size > maxTotalSize) {
          deps.haptic("error");
          onNotify("error", `Total attachment size cannot exceed ${maxTotalMb} MB.`);
          continue;
        }
        runningTotal += file.size;
        accepted.push(file);
      }

      if (accepted.length === 0) return;

      // Use allSettled so one failed file read does not discard valid files (fixes Section 8 defect).
      const results = await Promise.allSettled(
        accepted.map(async (file): Promise<ComposeAttachment> => {
          const raw = await file.readBase64();
          const commaIndex = raw.indexOf(",");
          const data = raw.startsWith("data:") && commaIndex !== -1 ? raw.slice(commaIndex + 1) : raw;
          if (!data) {
            throw new Error("encode");
          }
          return {
            filename: deps.safeAttachmentName(file.name),
            mime_type: file.mimeType || getMimeType(file.name),
            data,
          };
        }),
      );

      if (session !== sessionRef.current) return;

      const added: ComposeAttachment[] = [];
      let failedCount = 0;
      for (const result of results) {
        if (result.status === "fulfilled") {
          added.push(result.value);
        } else {
          failedCount += 1;
        }
      }

      if (failedCount > 0) {
        deps.haptic("error");
        onNotify(
          "error",
          failedCount === 1
            ? "Could not read one attachment."
            : `Could not read ${failedCount} attachments.`,
        );
      }

      if (added.length > 0) {
        deps.haptic("success");
        onAddAttachments(added);
      }
    } catch {
      if (session === sessionRef.current) {
        deps.haptic("error");
        onNotify("error", "Could not read selected attachments.");
      }
    } finally {
      if (session === sessionRef.current) {
        readingRef.current = false;
        setIsReading(false);
      }
    }
  };

  const handleOpen = async (item: ComposeAttachment) => {
    if (isDangerousAttachment({ filename: item.filename, mimeType: item.mime_type })) {
      setPendingDangerous(item);
      return;
    }
    try {
      await onOpenAttachment(item);
    } catch {
      deps.haptic("error");
      onNotify("error", `Could not open ${item.filename}.`);
    }
  };

  const confirmOpenDangerous = async () => {
    if (!pendingDangerous || openingDangerous) return;
    setOpeningDangerous(true);
    try {
      await onOpenAttachment(pendingDangerous);
      setPendingDangerous(null);
    } catch {
      deps.haptic("error");
      onNotify("error", `Could not open ${pendingDangerous.filename}.`);
    } finally {
      setOpeningDangerous(false);
    }
  };

  const summary = `${attachments.length}/${MAX_FILE_COUNT} files · ${formatBytes(existingTotalBytes)} of ${maxTotalMb} MB`;

  return (
    <Sheet title="Attachments" onClose={onClose}>
      <View style={[styles.body, { gap: deps.tokens.space.m }]}>
        {offline ? (
          <View style={[styles.banner, { paddingHorizontal: deps.tokens.space.l }]}>
            <Status kind="offline" label="Offline — attached files will upload when you reconnect" />
          </View>
        ) : null}

        {error ? (
          <ErrorNote
            message={error}
            action={onRetry ? { label: "Try again", onPress: onRetry } : undefined}
          />
        ) : null}

        {pendingDangerous ? (
          /* CHECK: Contract Section 4 notes dangerous-attachment confirmation UI is NOT SHOWN. */
          <View testID="dangerous-attachment-confirm" style={{ gap: deps.tokens.space.s }}>
            <ErrorNote
              message={`${pendingDangerous.filename} is a file type that can run code or harm your device. Open it only if you trust the sender.`}
            />
            <View
              style={[
                styles.actions,
                { paddingHorizontal: deps.tokens.space.l, gap: deps.tokens.space.s },
                largeText ? styles.actionsStacked : styles.actionsInline,
              ]}
            >
              <Button
                testID="confirm-open-dangerous"
                kind="destructive"
                wide={largeText}
                label="Open anyway"
                busy={openingDangerous}
                onPress={() => void confirmOpenDangerous()}
              />
              <Button
                testID="cancel-open-dangerous"
                kind="secondary"
                wide={largeText}
                label="Cancel"
                disabled={openingDangerous}
                onPress={() => setPendingDangerous(null)}
              />
            </View>
          </View>
        ) : null}

        {loading ? (
          <Loading label="Loading attachments" />
        ) : attachments.length === 0 ? (
          <EmptyState
            title="No attachments"
            message={`Add up to ${MAX_FILE_COUNT} files (${maxTotalMb} MB total).`}
            action={{ label: "Add files", onPress: () => void handlePick() }}
          />
        ) : (
          <>
            <RowGroup title="Attached files" footer={summary}>
              {attachments.map((item, index) => {
                const dangerous = isDangerousAttachment({
                  filename: item.filename,
                  mimeType: item.mime_type,
                });
                const sizeLabel = formatBytes(estimateBase64Bytes(item.data));
                return (
                  <Row
                    key={`${item.filename}-${index}`}
                    testID={`attachment-row-${index}`}
                    title={item.filename}
                    detail={item.mime_type}
                    value={sizeLabel}
                    status={dangerous ? { kind: "waiting", label: "Check before opening" } : undefined}
                    onPress={() => void handleOpen(item)}
                    menu={[
                      {
                        label: "Open",
                        onSelect: () => void handleOpen(item),
                      },
                      {
                        label: "Remove",
                        destructive: true,
                        onSelect: () => {
                          deps.haptic("commit");
                          onRemoveAttachment(index);
                        },
                      },
                    ]}
                  />
                );
              })}
            </RowGroup>

            <View
              style={[
                styles.actions,
                { paddingHorizontal: deps.tokens.space.l, gap: deps.tokens.space.s },
                largeText ? styles.actionsStacked : styles.actionsInline,
              ]}
            >
              <Button
                testID="add-attachments"
                kind="primary"
                wide
                label="Add files"
                busy={isReading}
                disabled={attachments.length >= MAX_FILE_COUNT}
                onPress={() => void handlePick()}
              />
              <Button
                testID="clear-attachments"
                kind="plain"
                wide={largeText}
                label="Remove all"
                disabled={isReading}
                onPress={() => {
                  deps.haptic("commit");
                  setPendingDangerous(null);
                  onClearAttachments();
                }}
              />
            </View>
          </>
        )}
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  body: { paddingBottom: 16 },
  banner: { flexDirection: "row", alignItems: "center" },
  actions: { alignItems: "stretch" },
  actionsInline: { flexDirection: "column" },
  actionsStacked: { flexDirection: "column" },
});
