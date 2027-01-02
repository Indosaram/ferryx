import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, TextInput, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { ErrorNote } from "../../ui/ErrorNote";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, radius, space, TOUCH } from "../../ui/tokens";
import { Touch } from "../../ui/Touch";
import {
  INLINE_IMAGE_MAX_BYTES,
  RICH_TEXT_DEBOUNCE_MS,
  type RichTextActiveFormats,
  type RichTextComposerProps,
  type RichTextEditorCommands,
  type RichTextEditorFlushResult,
} from "./composeTypes";

const EMPTY_FORMATS: RichTextActiveFormats = {
  bold: false,
  italic: false,
  strike: false,
  link: false,
  bulletList: false,
  orderedList: false,
  blockquote: false,
};

const ALLOWED_LINK_SCHEMES = new Set(["https:", "http:", "mailto:"]);
const UNSAFE_URL_CHARS_RE = /[\u0000-\u001f\u007f\s"'<>]/;
const RASTER_IMAGE_DATA_URL_RE = /^data:image\/(?!svg\+xml\b)[a-z0-9.+-]+;base64,/i;

export type LinkValidationResult =
  | { readonly ok: true; readonly href: string }
  | { readonly ok: false; readonly message: string };

/**
 * Validates link URLs against an explicit scheme allowlist (fixes Section 1 Defect #1).
 * Empty string is allowed and removes the active link.
 */
export function validateLinkUrl(raw: string): LinkValidationResult {
  const trimmed = raw.trim();
  if (trimmed === "") {
    return { ok: true, href: "" };
  }
  const schemeMatch = trimmed.match(/^([a-zA-Z][a-zA-Z0-9+.-]*:)/);
  const rawScheme = schemeMatch?.[1];
  if (!rawScheme) {
    return { ok: false, message: "Enter a full URL starting with https://, http://, or mailto:." };
  }
  const scheme = rawScheme.toLowerCase();
  if (!ALLOWED_LINK_SCHEMES.has(scheme)) {
    return { ok: false, message: "Only https://, http://, and mailto: links are allowed." };
  }
  if (UNSAFE_URL_CHARS_RE.test(trimmed)) {
    return { ok: false, message: "Enter a valid URL." };
  }
  try {
    const parsed = new URL(trimmed);
    if (!ALLOWED_LINK_SCHEMES.has(parsed.protocol)) {
      return { ok: false, message: "Only https://, http://, and mailto: links are allowed." };
    }
    if ((parsed.protocol === "https:" || parsed.protocol === "http:") && !parsed.hostname) {
      return { ok: false, message: "Enter a valid URL." };
    }
    if (parsed.protocol === "mailto:" && !parsed.pathname.trim()) {
      return { ok: false, message: "Enter a valid URL." };
    }
  } catch {
    return { ok: false, message: "Enter a valid URL." };
  }
  return { ok: true, href: trimmed };
}

type ToolbarButtonProps = {
  readonly label: string;
  readonly accessibilityLabel: string;
  readonly active?: boolean;
  readonly disabled?: boolean;
  readonly onPress: () => void;
  readonly testID: string;
};

function ToolbarButton({
  label,
  accessibilityLabel,
  active = false,
  disabled = false,
  onPress,
  testID,
}: ToolbarButtonProps) {
  const { colors } = useTheme();
  return (
    <Touch
      testID={testID}
      accessibilityRole="button"
      accessibilityLabel={accessibilityLabel}
      accessibilityState={{ selected: active, disabled }}
      disabled={disabled}
      feedback="dim"
      onPress={onPress}
      style={[
        styles.toolbarButton,
        { backgroundColor: active ? colors.primary : colors.control },
        disabled && styles.disabled,
      ]}
    >
      <Text variant="secondary" color={active ? "onPrimary" : "text"}>
        {label}
      </Text>
    </Touch>
  );
}

/**
 * Native rich-text mail editor wrapper with formatting toolbar, safe link bar,
 * inline image insertion (2 MB limit), and 150ms debounced emission with imperative flush.
 */
export function RichTextComposer({
  content,
  onChange,
  onPendingEdit,
  flushRef,
  debounceMs = RICH_TEXT_DEBOUNCE_MS,
  autoFocus = false,
  mobile = true,
  placeholder = "Write your message",
  editable = true,
  sanitizeEmailHtml,
  EditorSurface,
  pickInlineImage,
  onImageTooLarge,
  testID,
}: RichTextComposerProps) {
  const { colors } = useTheme();
  const largeText = useWindowDimensions().fontScale >= LARGE_TEXT;
  const sanitizedContent = useMemo(
    () => sanitizeEmailHtml(content),
    [content, sanitizeEmailHtml],
  );

  const [activeFormats, setActiveFormats] = useState<RichTextActiveFormats>(EMPTY_FORMATS);
  const [linkBarOpen, setLinkBarOpen] = useState(false);
  const [linkInput, setLinkInput] = useState("");
  const [editorError, setEditorError] = useState<string | null>(null);
  const [pickingImage, setPickingImage] = useState(false);

  const commandsRef = useRef<RichTextEditorCommands | null>(null);
  const mountedRef = useRef(true);
  const editVersionRef = useRef(0);
  const flushSeqRef = useRef(0);
  const pendingTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const hasPendingEditRef = useRef(false);
  const pendingHtmlRef = useRef(sanitizedContent);
  const lastEmittedHtmlRef = useRef(sanitizedContent);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;
  const onPendingEditRef = useRef(onPendingEdit);
  onPendingEditRef.current = onPendingEdit;

  const flush = useCallback(async (): Promise<RichTextEditorFlushResult> => {
    if (pendingTimerRef.current !== null) {
      clearTimeout(pendingTimerRef.current);
      pendingTimerRef.current = null;
    }
    const hadPendingEdit = hasPendingEditRef.current;
    const versionAtStart = editVersionRef.current;
    const flushSeq = ++flushSeqRef.current;
    const commands = commandsRef.current;

    let latestHtml: string;
    if (commands) {
      try {
        latestHtml = await commands.getHtml();
      } catch {
        latestHtml = pendingHtmlRef.current;
      }
    } else {
      latestHtml = pendingHtmlRef.current;
    }

    if (!mountedRef.current) {
      return { html: pendingHtmlRef.current, hadPendingEdit: false };
    }
    if (editVersionRef.current !== versionAtStart || flushSeq !== flushSeqRef.current) {
      return { html: pendingHtmlRef.current, hadPendingEdit: hasPendingEditRef.current };
    }

    hasPendingEditRef.current = false;
    pendingHtmlRef.current = latestHtml;

    if (hadPendingEdit && latestHtml !== lastEmittedHtmlRef.current) {
      lastEmittedHtmlRef.current = latestHtml;
      onChangeRef.current(latestHtml);
    }
    return { html: latestHtml, hadPendingEdit };
  }, []);

  useEffect(() => {
    if (flushRef) {
      flushRef.current = flush;
    }
    return () => {
      if (flushRef && flushRef.current === flush) {
        flushRef.current = null;
      }
    };
  }, [flush, flushRef]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (pendingTimerRef.current !== null) {
        clearTimeout(pendingTimerRef.current);
        pendingTimerRef.current = null;
      }
    };
  }, []);

  // Sync external content only when no local debounced edit is pending (fixes Section 1 Defect #2).
  useEffect(() => {
    if (hasPendingEditRef.current) return;
    if (sanitizedContent === lastEmittedHtmlRef.current) return;
    editVersionRef.current += 1;
    lastEmittedHtmlRef.current = sanitizedContent;
    pendingHtmlRef.current = sanitizedContent;
    commandsRef.current?.setHtml(sanitizedContent);
  }, [sanitizedContent]);

  const handleHtmlChange = useCallback(
    (nextHtml: string) => {
      editVersionRef.current += 1;
      pendingHtmlRef.current = nextHtml;
      if (debounceMs <= 0) {
        if (pendingTimerRef.current !== null) {
          clearTimeout(pendingTimerRef.current);
          pendingTimerRef.current = null;
        }
        hasPendingEditRef.current = false;
        lastEmittedHtmlRef.current = nextHtml;
        onChangeRef.current(nextHtml);
        return;
      }

      if (!hasPendingEditRef.current) {
        hasPendingEditRef.current = true;
        onPendingEditRef.current?.();
      }
      if (pendingTimerRef.current !== null) {
        clearTimeout(pendingTimerRef.current);
      }
      pendingTimerRef.current = setTimeout(() => {
        pendingTimerRef.current = null;
        if (!mountedRef.current || !hasPendingEditRef.current) return;
        hasPendingEditRef.current = false;
        const htmlToEmit = pendingHtmlRef.current;
        lastEmittedHtmlRef.current = htmlToEmit;
        onChangeRef.current(htmlToEmit);
      }, debounceMs);
    },
    [debounceMs],
  );

  const handleReady = useCallback(
    (commands: RichTextEditorCommands) => {
      commandsRef.current = commands;
      if (autoFocus && editable) {
        commands.focusEnd();
      }
      const expectedHtml = pendingHtmlRef.current;
      const versionAtReady = editVersionRef.current;
      void commands
        .getHtml()
        .then((surfaceHtml) => {
          if (
            !mountedRef.current ||
            commandsRef.current !== commands ||
            editVersionRef.current !== versionAtReady
          ) {
            return;
          }
          if (expectedHtml !== surfaceHtml) {
            commands.setHtml(expectedHtml);
          }
        })
        .catch(() => {
          // Ignore surface read errors during initialization.
        });
    },
    [autoFocus, editable],
  );

  const openLinkBar = useCallback(() => {
    setEditorError(null);
    const previousUrl = commandsRef.current?.getLinkHref() ?? "";
    setLinkInput(previousUrl);
    setLinkBarOpen(true);
  }, []);

  const closeLinkBar = useCallback(() => {
    setLinkBarOpen(false);
    setEditorError(null);
  }, []);

  const applyLink = useCallback(() => {
    const validated = validateLinkUrl(linkInput);
    if (!validated.ok) {
      setEditorError(validated.message);
      return;
    }
    setEditorError(null);
    if (validated.href === "") {
      commandsRef.current?.unsetLink();
    } else {
      commandsRef.current?.setLink(validated.href);
    }
    setLinkBarOpen(false);
  }, [linkInput]);

  const handleInsertImage = useCallback(async () => {
    if (!editable || pickingImage) return;
    setEditorError(null);
    setPickingImage(true);
    try {
      const asset = await pickInlineImage();
      if (!mountedRef.current || asset === null) return;
      if (asset.sizeBytes > INLINE_IMAGE_MAX_BYTES) {
        setEditorError("Image is too large. Choose an image under 2 MB.");
        onImageTooLarge?.();
        return;
      }
      if (!RASTER_IMAGE_DATA_URL_RE.test(asset.dataUrl.trim())) {
        setEditorError("Only raster image files can be inserted.");
        return;
      }
      const alt = asset.fileName.replace(/\.[^.]+$/, "");
      commandsRef.current?.insertImage({ src: asset.dataUrl, alt });
    } catch {
      if (!mountedRef.current) return;
      setEditorError("Could not insert the image. Please try another file.");
    } finally {
      if (mountedRef.current) {
        setPickingImage(false);
      }
    }
  }, [editable, onImageTooLarge, pickInlineImage, pickingImage]);

  const showStrike = !mobile;
  const showBlockquote = !mobile;
  // CHECK: Contract Section 1 lists Undo/Redo as desktop-only (`showUndo = !mobile`),
  // while Defect #6 flags hiding Undo/Redo on phones as a defect not to copy.
  // Keeping Undo and Redo available on mobile here.
  const showUndo = true;
  const showRedo = true;

  return (
    <View testID={testID} style={styles.container}>
      <View
        accessibilityRole="toolbar"
        accessibilityLabel="Formatting toolbar"
        style={[styles.toolbar, { backgroundColor: colors.surface, borderColor: colors.border }]}
      >
        <ToolbarButton
          testID="toolbar-bold"
          label="B"
          accessibilityLabel="Bold"
          active={activeFormats.bold}
          disabled={!editable}
          onPress={() => commandsRef.current?.toggleBold()}
        />
        <ToolbarButton
          testID="toolbar-italic"
          label="I"
          accessibilityLabel="Italic"
          active={activeFormats.italic}
          disabled={!editable}
          onPress={() => commandsRef.current?.toggleItalic()}
        />
        {showStrike ? (
          <ToolbarButton
            testID="toolbar-strike"
            label="S"
            accessibilityLabel="Strikethrough"
            active={activeFormats.strike}
            disabled={!editable}
            onPress={() => commandsRef.current?.toggleStrike()}
          />
        ) : null}
        <ToolbarButton
          testID="toolbar-link"
          label="Link"
          accessibilityLabel="Insert or edit link"
          active={activeFormats.link || linkBarOpen}
          disabled={!editable}
          onPress={openLinkBar}
        />
        <ToolbarButton
          testID="toolbar-image"
          label="Image"
          accessibilityLabel="Insert inline image"
          disabled={!editable || pickingImage}
          onPress={() => void handleInsertImage()}
        />
        <ToolbarButton
          testID="toolbar-bullet-list"
          label="Bullets"
          accessibilityLabel="Bullet list"
          active={activeFormats.bulletList}
          disabled={!editable}
          onPress={() => commandsRef.current?.toggleBulletList()}
        />
        <ToolbarButton
          testID="toolbar-ordered-list"
          label="Numbered"
          accessibilityLabel="Ordered list"
          active={activeFormats.orderedList}
          disabled={!editable}
          onPress={() => commandsRef.current?.toggleOrderedList()}
        />
        {showBlockquote ? (
          <ToolbarButton
            testID="toolbar-blockquote"
            label="Quote"
            accessibilityLabel="Blockquote"
            active={activeFormats.blockquote}
            disabled={!editable}
            onPress={() => commandsRef.current?.toggleBlockquote()}
          />
        ) : null}
        {showUndo ? (
          <ToolbarButton
            testID="toolbar-undo"
            label="Undo"
            accessibilityLabel="Undo"
            disabled={!editable}
            onPress={() => commandsRef.current?.undo()}
          />
        ) : null}
        {showRedo ? (
          <ToolbarButton
            testID="toolbar-redo"
            label="Redo"
            accessibilityLabel="Redo"
            disabled={!editable}
            onPress={() => commandsRef.current?.redo()}
          />
        ) : null}
      </View>

      {linkBarOpen ? (
        <View
          testID="link-bar"
          style={[
            styles.linkBar,
            largeText && styles.linkBarStacked,
            { backgroundColor: colors.surface, borderColor: colors.border },
          ]}
        >
          <TextInput
            testID="link-url-input"
            accessibilityLabel="Link URL"
            accessibilityHint="Leave blank and save to remove the link"
            value={linkInput}
            onChangeText={(text) => {
              setLinkInput(text);
              setEditorError(null);
            }}
            onSubmitEditing={applyLink}
            placeholder="https://example.com"
            placeholderTextColor={colors.textTertiary}
            autoCapitalize="none"
            autoCorrect={false}
            keyboardType="url"
            returnKeyType="done"
            style={[styles.linkInput, { color: colors.text, borderColor: colors.inputBorder }]}
          />
          <View style={[styles.linkActions, largeText && styles.linkActionsStacked]}>
            <Button testID="link-save" kind="primary" label="Save" wide={largeText} onPress={applyLink} />
            <Button testID="link-cancel" kind="plain" label="Cancel" wide={largeText} onPress={closeLinkBar} />
          </View>
        </View>
      ) : null}

      {editorError ? (
        <View style={styles.errorWrap}>
          <ErrorNote message={editorError} />
        </View>
      ) : null}

      <View
        style={[
          styles.editorWrap,
          { backgroundColor: colors.surface, borderColor: colors.inputBorder },
        ]}
      >
        <EditorSurface
          testID="rich-text-surface"
          initialHtml={sanitizedContent}
          placeholder={placeholder}
          autoFocus={autoFocus}
          editable={editable}
          accessibilityLabel="Message body"
          onHtmlChange={handleHtmlChange}
          onActiveFormatsChange={setActiveFormats}
          onBlur={() => {
            void flush();
          }}
          onReady={handleReady}
        />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  container: { gap: space.s, paddingHorizontal: space.l },
  toolbar: {
    flexDirection: "row",
    flexWrap: "wrap",
    gap: space.xs,
    padding: space.s,
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
  },
  toolbarButton: {
    minWidth: TOUCH,
    minHeight: TOUCH,
    paddingHorizontal: space.m,
    borderRadius: radius.control,
    alignItems: "center",
    justifyContent: "center",
  },
  disabled: { opacity: 0.45 },
  linkBar: {
    flexDirection: "row",
    alignItems: "center",
    gap: space.s,
    padding: space.s,
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
  },
  linkBarStacked: { flexDirection: "column", alignItems: "stretch" },
  linkInput: {
    flex: 1,
    minHeight: TOUCH,
    paddingHorizontal: space.m,
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
    fontSize: 16,
  },
  linkActions: { flexDirection: "row", alignItems: "center", gap: space.xs },
  linkActionsStacked: { flexDirection: "column", alignItems: "stretch" },
  errorWrap: { marginHorizontal: -space.l },
  editorWrap: {
    minHeight: 200,
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
    overflow: "hidden",
  },
});
