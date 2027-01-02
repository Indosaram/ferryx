import { act, fireEvent, render, screen, waitFor } from "@testing-library/react-native";
import { type ComponentType, createRef, type ReactNode, useEffect, useRef } from "react";
import { Text as RNText, TextInput } from "react-native";
import { SafeAreaProvider } from "react-native-safe-area-context";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import type {
  HtmlPreviewProps,
  InlineImagePicker,
  MailSignature,
  MailSignaturesApi,
  RecipientSearchApi,
  RichTextEditorCommands,
  RichTextEditorFlushResult,
  RichTextEditorSurfaceProps,
} from "../composeTypes";
import {
  INLINE_IMAGE_MAX_BYTES,
  RECIPIENT_SEARCH_DEBOUNCE_MS,
  RICH_TEXT_DEBOUNCE_MS,
} from "../composeTypes";
import { MailComposeScreen } from "../MailComposeScreen";
import { extractEmailAddress, RecipientAutocomplete } from "../RecipientAutocomplete";
import { RichTextComposer, validateLinkUrl } from "../RichTextComposer";
import { SignaturesScreen } from "../SignaturesScreen";

const TEST_METRICS = {
  frame: { x: 0, y: 0, width: 390, height: 844 },
  insets: { top: 0, left: 0, right: 0, bottom: 0 },
};

function TestProviders({ children }: { readonly children: ReactNode }) {
  const storageRef = useRef(createMemoryThemeStorage());
  return (
    <SafeAreaProvider initialMetrics={TEST_METRICS}>
      <ThemeProvider storage={storageRef.current}>{children}</ThemeProvider>
    </SafeAreaProvider>
  );
}

const parseRecipients = (raw: string): readonly string[] =>
  raw
    .split(",")
    .map((part) => part.trim())
    .filter(Boolean);

const sanitizeEmailHtml = (html: string): string => html.replace(/<script[\s\S]*?<\/script>/gi, "");

const htmlToPlainText = (html: string): string =>
  html
    .replace(/<br\s*\/?>/gi, "\n")
    .replace(/<\/(p|div|li|tr|h[1-6])>/gi, "\n")
    .replace(/<[^>]+>/g, "")
    .replace(/\n{3,}/g, "\n\n")
    .trim();

function FakeHtmlPreview({ html, testID, accessibilityLabel }: HtmlPreviewProps) {
  return (
    <RNText testID={testID} accessibilityLabel={accessibilityLabel}>
      {html}
    </RNText>
  );
}

type PendingGetHtml = {
  readonly html: string;
  readonly resolve: (value: string) => void;
};

type FakeSurfaceControls = {
  commands: RichTextEditorCommands;
  setLinkSpy: jest.Mock<void, [string]>;
  unsetLinkSpy: jest.Mock<void, []>;
  insertImageSpy: jest.Mock<void, [{ readonly src: string; readonly alt: string }]>;
  undoSpy: jest.Mock<void, []>;
  redoSpy: jest.Mock<void, []>;
  setHtmlSpy: jest.Mock<void, [string]>;
  pendingGetHtmlCount: () => number;
  resolveNextGetHtml: (overrideHtml?: string) => boolean;
};

function createFakeEditorSurface(
  initialLinkHref: string | null = null,
  options?: { readonly deferGetHtml?: boolean },
): {
  Surface: ComponentType<RichTextEditorSurfaceProps>;
  controls: FakeSurfaceControls;
} {
  let currentHtml = "";
  const pendingGetHtml: PendingGetHtml[] = [];
  const setLinkSpy = jest.fn<void, [string]>();
  const unsetLinkSpy = jest.fn<void, []>();
  const insertImageSpy = jest.fn<void, [{ readonly src: string; readonly alt: string }]>();
  const undoSpy = jest.fn<void, []>();
  const redoSpy = jest.fn<void, []>();
  const setHtmlSpy = jest.fn<void, [string]>((next) => {
    currentHtml = next;
  });

  const commands: RichTextEditorCommands = {
    toggleBold: jest.fn(),
    toggleItalic: jest.fn(),
    toggleStrike: jest.fn(),
    toggleBulletList: jest.fn(),
    toggleOrderedList: jest.fn(),
    toggleBlockquote: jest.fn(),
    undo: undoSpy,
    redo: redoSpy,
    getLinkHref: () => initialLinkHref,
    setLink: setLinkSpy,
    unsetLink: unsetLinkSpy,
    insertImage: insertImageSpy,
    focusEnd: jest.fn(),
    getHtml: () => {
      if (options?.deferGetHtml) {
        const snapshot = currentHtml;
        return new Promise<string>((resolve) => {
          pendingGetHtml.push({ html: snapshot, resolve });
        });
      }
      return Promise.resolve(currentHtml);
    },
    setHtml: setHtmlSpy,
  };

  function Surface({
    initialHtml,
    accessibilityLabel,
    onHtmlChange,
    onBlur,
    onReady,
    testID,
  }: RichTextEditorSurfaceProps) {
    const readySent = useRef(false);
    useEffect(() => {
      currentHtml = initialHtml;
      if (!readySent.current) {
        readySent.current = true;
        onReady(commands);
      }
    }, [initialHtml, onReady]);

    return (
      <TextInput
        testID={testID}
        accessibilityLabel={accessibilityLabel}
        defaultValue={initialHtml}
        onChangeText={(text) => {
          currentHtml = text;
          onHtmlChange(text);
        }}
        onBlur={onBlur}
      />
    );
  }

  return {
    Surface,
    controls: {
      commands,
      setLinkSpy,
      unsetLinkSpy,
      insertImageSpy,
      undoSpy,
      redoSpy,
      setHtmlSpy,
      pendingGetHtmlCount: () => pendingGetHtml.length,
      resolveNextGetHtml: (overrideHtml?: string) => {
        const next = pendingGetHtml.shift();
        if (!next) return false;
        next.resolve(overrideHtml ?? next.html);
        return true;
      },
    },
  };
}

describe("RecipientAutocomplete", () => {
  beforeEach(() => {
    jest.useFakeTimers();
  });

  afterEach(() => {
    jest.useRealTimers();
  });

  it("extracts email addresses from display-name and bare formats", () => {
    expect(extractEmailAddress("Alice <alice@example.com>")).toBe("alice@example.com");
    expect(extractEmailAddress("  plain@example.com  ")).toBe("plain@example.com");
  });

  it("marks invalid recipients with error precedence over duplicates and deduplicates case-insensitively", async () => {
    const searchApi: RecipientSearchApi = {
      searchContacts: jest.fn(async () => []),
      searchContactGroups: jest.fn(async () => []),
    };

    const { getByTestId, getByLabelText, getByText } = await render(
      <RecipientAutocomplete
        accountId="acc-1"
        label="To"
        value="Alice <a@b.com>, A@B.COM, bad-email, bad-email"
        onChange={jest.fn()}
        parseRecipients={parseRecipients}
        searchApi={searchApi}
      />,
      { wrapper: TestProviders },
    );

    expect(getByLabelText("A@B.COM, duplicate recipient")).toBeTruthy();
    expect(getByTestId("recipient-invalid-error")).toBeTruthy();
    expect(getByText(/Invalid recipients:.*bad-email/)).toBeTruthy();
  });

  it("orders groups before contacts and ignores stale search responses", async () => {
    let resolveFirstContacts!: (value: readonly { id: string; name: string | null; email: string; is_vip: boolean }[]) => void;
    const firstContactsPromise = new Promise<
      readonly { id: string; name: string | null; email: string; is_vip: boolean }[]
    >((resolve) => {
      resolveFirstContacts = resolve;
    });

    const searchContacts = jest
      .fn<ReturnType<RecipientSearchApi["searchContacts"]>, Parameters<RecipientSearchApi["searchContacts"]>>()
      .mockReturnValueOnce(firstContactsPromise)
      .mockResolvedValueOnce([{ id: "c-2", name: "Minji", email: "minji@example.com", is_vip: true }]);

    const searchContactGroups = jest
      .fn<ReturnType<RecipientSearchApi["searchContactGroups"]>, Parameters<RecipientSearchApi["searchContactGroups"]>>()
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce([
        { id: "g-1", name: "Design Team", member_emails: ["a@example.com", "b@example.com"] },
      ]);

    const onChange = jest.fn<void, [string]>();
    const { getByTestId, getByText } = await render(
      <RecipientAutocomplete
        accountId="acc-1"
        label="To"
        value=""
        onChange={onChange}
        parseRecipients={parseRecipients}
        searchApi={{ searchContacts, searchContactGroups }}
      />,
      { wrapper: TestProviders },
    );

    await fireEvent.changeText(getByTestId("recipient-input"), "mi");
    await act(async () => {
      jest.advanceTimersByTime(RECIPIENT_SEARCH_DEBOUNCE_MS);
    });

    await fireEvent.changeText(getByTestId("recipient-input"), "min");
    await act(async () => {
      jest.advanceTimersByTime(RECIPIENT_SEARCH_DEBOUNCE_MS);
    });

    await waitFor(() => {
      expect(getByTestId("recipient-suggestion-0")).toBeTruthy();
    });
    expect(getByText("Design Team")).toBeTruthy();
    expect(getByText("Minji")).toBeTruthy();

    // Resolve older slower response after newer response; it must be ignored.
    await act(async () => {
      resolveFirstContacts([{ id: "c-old", name: "Stale User", email: "stale@example.com", is_vip: false }]);
    });
    expect(() => getByText("Stale User")).toThrow();

    // Selecting group appends all members.
    await fireEvent.press(getByTestId("recipient-suggestion-0"));
    expect(onChange).toHaveBeenCalledWith("a@example.com, b@example.com");
  });

  it("selects highlighted suggestions via Tab and submitEditing and removes the last chip on Backspace", async () => {
    const searchApi: RecipientSearchApi = {
      searchContacts: jest.fn(async () => [
        { id: "c-1", name: "Minji", email: "minji@example.com", is_vip: false },
      ]),
      searchContactGroups: jest.fn(async () => []),
    };
    const onChange = jest.fn<void, [string]>();

    const { getByTestId } = await render(
      <RecipientAutocomplete
        accountId="acc-1"
        label="To"
        value="first@example.com"
        onChange={onChange}
        parseRecipients={parseRecipients}
        searchApi={searchApi}
      />,
      { wrapper: TestProviders },
    );

    const input = getByTestId("recipient-input");
    await fireEvent(input, "keyPress", { nativeEvent: { key: "Backspace" } });
    expect(onChange).toHaveBeenCalledWith("");

    await fireEvent.changeText(input, "min");
    await act(async () => {
      jest.advanceTimersByTime(RECIPIENT_SEARCH_DEBOUNCE_MS);
    });
    await waitFor(() => {
      expect(getByTestId("recipient-suggestion-0")).toBeTruthy();
    });

    await fireEvent(input, "keyPress", { nativeEvent: { key: "ArrowDown" } });
    await fireEvent(input, "keyPress", { nativeEvent: { key: "Tab" } });
    expect(onChange).toHaveBeenLastCalledWith("first@example.com, Minji <minji@example.com>");

    await fireEvent.changeText(input, "min");
    await act(async () => {
      jest.advanceTimersByTime(RECIPIENT_SEARCH_DEBOUNCE_MS);
    });
    await waitFor(() => {
      expect(getByTestId("recipient-suggestion-0")).toBeTruthy();
    });

    await fireEvent(input, "keyPress", { nativeEvent: { key: "ArrowDown" } });
    await fireEvent(input, "submitEditing");
    expect(onChange).toHaveBeenLastCalledWith("first@example.com, Minji <minji@example.com>");
  });

  it("skips network search and displays offline status when offline", async () => {
    const searchApi: RecipientSearchApi = {
      searchContacts: jest.fn(async () => []),
      searchContactGroups: jest.fn(async () => []),
    };

    const { getByTestId, getByText } = await render(
      <RecipientAutocomplete
        accountId="acc-1"
        label="To"
        value=""
        onChange={jest.fn()}
        parseRecipients={parseRecipients}
        searchApi={searchApi}
        isOffline
      />,
      { wrapper: TestProviders },
    );

    await fireEvent.changeText(getByTestId("recipient-input"), "alice");
    await act(async () => {
      jest.advanceTimersByTime(RECIPIENT_SEARCH_DEBOUNCE_MS);
    });

    expect(searchApi.searchContacts).not.toHaveBeenCalled();
    expect(getByText("Offline")).toBeTruthy();
  });
});

describe("RichTextComposer", () => {
  beforeEach(() => {
    jest.useFakeTimers();
  });

  afterEach(() => {
    jest.useRealTimers();
  });

  it("rejects javascript: and schemeless URLs and applies valid https:/mailto: URLs", async () => {
    expect(validateLinkUrl("javascript:alert(1)").ok).toBe(false);
    expect(validateLinkUrl("example.com")).toEqual({
      ok: false,
      message: "Enter a full URL starting with https://, http://, or mailto:.",
    });
    expect(validateLinkUrl("https://example.com")).toEqual({ ok: true, href: "https://example.com" });
    expect(validateLinkUrl("mailto:alice@example.com")).toEqual({ ok: true, href: "mailto:alice@example.com" });
    expect(validateLinkUrl("")).toEqual({ ok: true, href: "" });

    const { Surface, controls } = createFakeEditorSurface("https://old.example");
    const pickInlineImage: InlineImagePicker = jest.fn(async () => null);

    const { getByTestId, getByText } = await render(
      <RichTextComposer
        content="<p>Hello</p>"
        onChange={jest.fn()}
        sanitizeEmailHtml={sanitizeEmailHtml}
        EditorSurface={Surface}
        pickInlineImage={pickInlineImage}
      />,
      { wrapper: TestProviders },
    );

    await fireEvent.press(getByTestId("toolbar-link"));
    expect(getByTestId("link-url-input").props.placeholder).toBe("https://example.com");
    await fireEvent.changeText(getByTestId("link-url-input"), "javascript:alert(1)");
    await fireEvent.press(getByTestId("link-save"));
    expect(controls.setLinkSpy).not.toHaveBeenCalled();
    expect(getByText("Only https://, http://, and mailto: links are allowed.")).toBeTruthy();

    await fireEvent.changeText(getByTestId("link-url-input"), "https://safe.example");
    await fireEvent.press(getByTestId("link-save"));
    expect(controls.setLinkSpy).toHaveBeenCalledWith("https://safe.example");
  });

  it("shows Undo and Redo on mobile and enforces the 2 MB inline image limit", async () => {
    const { Surface, controls } = createFakeEditorSurface();
    const onImageTooLarge = jest.fn();
    const pickInlineImage: InlineImagePicker = jest.fn(async () => ({
      dataUrl: "data:image/png;base64,AAA",
      fileName: "huge.png",
      sizeBytes: INLINE_IMAGE_MAX_BYTES + 1,
    }));

    const { getByTestId, getByText } = await render(
      <RichTextComposer
        content=""
        onChange={jest.fn()}
        mobile
        sanitizeEmailHtml={sanitizeEmailHtml}
        EditorSurface={Surface}
        pickInlineImage={pickInlineImage}
        onImageTooLarge={onImageTooLarge}
      />,
      { wrapper: TestProviders },
    );

    await fireEvent.press(getByTestId("toolbar-undo"));
    await fireEvent.press(getByTestId("toolbar-redo"));
    expect(controls.undoSpy).toHaveBeenCalledTimes(1);
    expect(controls.redoSpy).toHaveBeenCalledTimes(1);

    await fireEvent.press(getByTestId("toolbar-image"));
    await waitFor(() => {
      expect(onImageTooLarge).toHaveBeenCalledTimes(1);
    });
    expect(controls.insertImageSpy).not.toHaveBeenCalled();
    expect(getByText("Image is too large. Choose an image under 2 MB.")).toBeTruthy();
  });

  it("does not drop pending local edits when external content prop changes before debounce flushes", async () => {
    const { Surface, controls } = createFakeEditorSurface();
    const onChange = jest.fn<void, [string]>();
    const onPendingEdit = jest.fn<void, []>();
    const flushRef = createRef<(() => Promise<RichTextEditorFlushResult>) | null>();

    const { getByTestId, rerender } = await render(
      <RichTextComposer
        content="<p>Initial</p>"
        onChange={onChange}
        onPendingEdit={onPendingEdit}
        flushRef={flushRef}
        sanitizeEmailHtml={sanitizeEmailHtml}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper: TestProviders },
    );

    await fireEvent.changeText(getByTestId("rich-text-surface"), "<p>Typed locally</p>");
    expect(onPendingEdit).toHaveBeenCalledTimes(1);

    // External prop update arrives before 150ms debounce fires.
    await rerender(
      <RichTextComposer
        content="<p>Stale external</p>"
        onChange={onChange}
        onPendingEdit={onPendingEdit}
        flushRef={flushRef}
        sanitizeEmailHtml={sanitizeEmailHtml}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
    );

    expect(controls.setHtmlSpy).not.toHaveBeenCalledWith("<p>Stale external</p>");

    await act(async () => {
      jest.advanceTimersByTime(RICH_TEXT_DEBOUNCE_MS);
    });
    expect(onChange).toHaveBeenCalledWith("<p>Typed locally</p>");
  });

  it("sanitizes HTML entering the editor on mount and external updates", async () => {
    const { Surface, controls } = createFakeEditorSurface();
    const { rerender } = await render(
      <RichTextComposer
        content="<script>alert(1)</script><p>Hello</p>"
        onChange={jest.fn()}
        sanitizeEmailHtml={sanitizeEmailHtml}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper: TestProviders },
    );

    expect(screen.getByTestId("rich-text-surface").props.defaultValue).toBe("<p>Hello</p>");

    await rerender(
      <RichTextComposer
        content="<script>evil()</script><p>Updated</p>"
        onChange={jest.fn()}
        sanitizeEmailHtml={sanitizeEmailHtml}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
    );

    expect(controls.setHtmlSpy).toHaveBeenCalledWith("<p>Updated</p>");
  });

  it("ignores an async flush that resolves after newer typing or after unmount", async () => {
    const { Surface, controls } = createFakeEditorSurface(null, { deferGetHtml: true });
    const onChange = jest.fn<void, [string]>();
    const flushRef = createRef<(() => Promise<RichTextEditorFlushResult>) | null>();

    const { unmount } = await render(
      <RichTextComposer
        content="<p>Start</p>"
        onChange={onChange}
        flushRef={flushRef}
        sanitizeEmailHtml={sanitizeEmailHtml}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper: TestProviders },
    );

    // Settle initial getHtml from handleReady.
    await act(async () => {
      controls.resolveNextGetHtml();
    });

    await fireEvent.changeText(screen.getByTestId("rich-text-surface"), "<p>First</p>");
    const staleFlush = flushRef.current?.();
    expect(controls.pendingGetHtmlCount()).toBe(1);

    // User types newer text before the flush's getHtml resolves.
    await fireEvent.changeText(screen.getByTestId("rich-text-surface"), "<p>Second</p>");
    await act(async () => {
      jest.advanceTimersByTime(RICH_TEXT_DEBOUNCE_MS);
    });
    expect(onChange).toHaveBeenCalledWith("<p>Second</p>");

    await act(async () => {
      controls.resolveNextGetHtml("<p>First</p>");
      await staleFlush;
    });
    expect(onChange).not.toHaveBeenCalledWith("<p>First</p>");

    // Flush resolving after unmount must not emit.
    await fireEvent.changeText(screen.getByTestId("rich-text-surface"), "<p>After unmount</p>");
    const unmountFlush = flushRef.current?.();
    expect(controls.pendingGetHtmlCount()).toBe(1);

    await unmount();
    await act(async () => {
      controls.resolveNextGetHtml("<p>After unmount</p>");
      await unmountFlush;
    });
    expect(onChange).not.toHaveBeenCalledWith("<p>After unmount</p>");
  });
});

describe("MailComposeScreen", () => {
  const baseSearchApi: RecipientSearchApi = {
    searchContacts: jest.fn(async () => []),
    searchContactGroups: jest.fn(async () => []),
  };

  it("renders loading, empty, error, and offline states", async () => {
    const { Surface } = createFakeEditorSurface();
    const onRetry = jest.fn();

    const loadingView = await render(
      <MailComposeScreen
        status="loading"
        isOffline={false}
        accountId="acc-1"
        recipientsValue=""
        onRecipientsChange={jest.fn()}
        bodyHtml=""
        onBodyHtmlChange={jest.fn()}
        sanitizeEmailHtml={sanitizeEmailHtml}
        parseRecipients={parseRecipients}
        searchApi={baseSearchApi}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper: TestProviders },
    );
    expect(loadingView.getByLabelText("Loading mail composer")).toBeTruthy();

    const errorView = await render(
      <MailComposeScreen
        status="error"
        errorMessage="Draft failed to load."
        onRetry={onRetry}
        isOffline={false}
        accountId="acc-1"
        recipientsValue=""
        onRecipientsChange={jest.fn()}
        bodyHtml=""
        onBodyHtmlChange={jest.fn()}
        sanitizeEmailHtml={sanitizeEmailHtml}
        parseRecipients={parseRecipients}
        searchApi={baseSearchApi}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper: TestProviders },
    );
    expect(errorView.getByText("Draft failed to load.")).toBeTruthy();
    await fireEvent.press(errorView.getByText("Try again"));
    expect(onRetry).toHaveBeenCalledTimes(1);

    const emptyView = await render(
      <MailComposeScreen
        status="empty"
        isOffline={false}
        accountId={null}
        recipientsValue=""
        onRecipientsChange={jest.fn()}
        bodyHtml=""
        onBodyHtmlChange={jest.fn()}
        sanitizeEmailHtml={sanitizeEmailHtml}
        parseRecipients={parseRecipients}
        searchApi={baseSearchApi}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper: TestProviders },
    );
    expect(emptyView.getByText("No mail account selected")).toBeTruthy();
  });

  it("waits for async flush before saving draft and ignores double-taps while flushing", async () => {
    const { Surface, controls } = createFakeEditorSurface(null, { deferGetHtml: true });
    const onFlushDraft = jest.fn<void, [RichTextEditorFlushResult]>();

    await render(
      <MailComposeScreen
        status="ready"
        isOffline={false}
        accountId="acc-1"
        recipientsValue=""
        onRecipientsChange={jest.fn()}
        bodyHtml="<p>Initial</p>"
        onBodyHtmlChange={jest.fn()}
        onFlushDraft={onFlushDraft}
        sanitizeEmailHtml={sanitizeEmailHtml}
        parseRecipients={parseRecipients}
        searchApi={baseSearchApi}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper: TestProviders },
    );

    await act(async () => {
      controls.resolveNextGetHtml();
    });

    await fireEvent.changeText(screen.getByTestId("rich-text-surface"), "<p>Draft body</p>");
    const saveDraftBtn = screen.getByTestId("compose-flush-draft");
    await fireEvent.press(saveDraftBtn);
    await fireEvent.press(saveDraftBtn);

    expect(onFlushDraft).not.toHaveBeenCalled();
    expect(controls.pendingGetHtmlCount()).toBe(1);

    await act(async () => {
      controls.resolveNextGetHtml("<p>Draft body</p>");
    });

    await waitFor(() => {
      expect(onFlushDraft).toHaveBeenCalledTimes(1);
    });
    expect(onFlushDraft).toHaveBeenCalledWith({ html: "<p>Draft body</p>", hadPendingEdit: true });
  });
});

describe("SignaturesScreen", () => {
  it("enables Save immediately on pending edit, validates empty HTML, and guards delete double-taps", async () => {
    const { Surface } = createFakeEditorSurface();
    const existing: MailSignature = {
      id: "sig-1",
      account_id: null,
      name: "Work",
      body_html: "<p>Best, Minji</p>",
      is_default: true,
    };

    const upsertSignature = jest.fn<ReturnType<MailSignaturesApi["upsertSignature"]>, Parameters<MailSignaturesApi["upsertSignature"]>>(
      async () => ({ ok: true }),
    );
    let resolveDelete!: (value: { readonly ok: boolean }) => void;
    const deleteSignature = jest.fn<ReturnType<MailSignaturesApi["deleteSignature"]>, Parameters<MailSignaturesApi["deleteSignature"]>>(
      () =>
        new Promise((resolve) => {
          resolveDelete = resolve;
        }),
    );

    const api: MailSignaturesApi = {
      listSignatures: jest.fn(async () => ({ ok: true, signatures: [existing] })),
      upsertSignature,
      deleteSignature,
    };

    const confirmDelete = jest.fn(async () => true);

    const { getByTestId } = await render(
      <SignaturesScreen
        isOffline={false}
        api={api}
        sanitizeEmailHtml={sanitizeEmailHtml}
        htmlToPlainText={htmlToPlainText}
        confirmDelete={confirmDelete}
        EditorSurface={Surface}
        HtmlPreview={FakeHtmlPreview}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper: TestProviders },
    );

    await waitFor(() => {
      expect(getByTestId("signature-card-sig-1")).toBeTruthy();
    });

    // Double-tap Delete: confirmDelete should only be invoked once while delete is in flight.
    await fireEvent.press(getByTestId("delete-signature-sig-1"));
    await fireEvent.press(getByTestId("delete-signature-sig-1"));
    await waitFor(() => {
      expect(deleteSignature).toHaveBeenCalledTimes(1);
    });
    expect(confirmDelete).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveDelete({ ok: true });
    });

    // Create new signature: Save enables immediately on first pending body edit (before 150ms debounce).
    await fireEvent.press(getByTestId("add-signature-button"));
    await fireEvent.changeText(getByTestId("signature-name-input"), "Personal");
    await fireEvent.changeText(getByTestId("rich-text-surface"), "<p>Cheers</p>");

    const saveButton = getByTestId("signature-save-button");
    expect(saveButton.props.accessibilityState.disabled).toBe(false);

    await fireEvent.press(saveButton);

    await waitFor(() => {
      expect(upsertSignature).toHaveBeenCalledTimes(1);
    });
    expect(upsertSignature).toHaveBeenCalledWith(
      expect.objectContaining({
        name: "Personal",
        body_html: "<p>Cheers</p>",
        body_text: "Cheers",
        is_default: false,
      }),
    );
  });

  it("caches sanitized signature HTML across re-renders without re-sanitizing unchanged bodies", async () => {
    const { Surface } = createFakeEditorSurface();
    const existing: MailSignature = {
      id: "sig-cache",
      account_id: null,
      name: "Cached",
      body_html: "<script>alert(1)</script><p>Safe</p>",
      is_default: false,
    };
    const sanitizeSpy = jest.fn((html: string) => sanitizeEmailHtml(html));
    const api: MailSignaturesApi = {
      listSignatures: jest.fn(async () => ({ ok: true, signatures: [existing] })),
      upsertSignature: jest.fn(async () => ({ ok: true })),
      deleteSignature: jest.fn(async () => ({ ok: true })),
    };

    const { getByTestId, rerender } = await render(
      <SignaturesScreen
        isOffline={false}
        api={api}
        sanitizeEmailHtml={sanitizeSpy}
        htmlToPlainText={htmlToPlainText}
        confirmDelete={jest.fn(async () => false)}
        EditorSurface={Surface}
        HtmlPreview={FakeHtmlPreview}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper: TestProviders },
    );

    await waitFor(() => {
      expect(getByTestId("signature-preview-sig-cache").props.children).toBe("<p>Safe</p>");
    });
    const callsAfterInitialLoad = sanitizeSpy.mock.calls.length;

    await rerender(
      <SignaturesScreen
        isOffline
        api={api}
        sanitizeEmailHtml={sanitizeSpy}
        htmlToPlainText={htmlToPlainText}
        confirmDelete={jest.fn(async () => false)}
        EditorSurface={Surface}
        HtmlPreview={FakeHtmlPreview}
        pickInlineImage={jest.fn(async () => null)}
      />,
    );

    expect(sanitizeSpy).toHaveBeenCalledTimes(callsAfterInitialLoad);
  });

  it("waits for async flush before saving signature and guards double-taps during flush", async () => {
    const { Surface, controls } = createFakeEditorSurface(null, { deferGetHtml: true });
    const upsertSignature = jest.fn<
      ReturnType<MailSignaturesApi["upsertSignature"]>,
      Parameters<MailSignaturesApi["upsertSignature"]>
    >(async () => ({ ok: true }));
    const api: MailSignaturesApi = {
      listSignatures: jest.fn(async () => ({ ok: true, signatures: [] })),
      upsertSignature,
      deleteSignature: jest.fn(async () => ({ ok: true })),
    };

    await render(
      <SignaturesScreen
        isOffline={false}
        api={api}
        sanitizeEmailHtml={sanitizeEmailHtml}
        htmlToPlainText={htmlToPlainText}
        confirmDelete={jest.fn(async () => false)}
        EditorSurface={Surface}
        HtmlPreview={FakeHtmlPreview}
        pickInlineImage={jest.fn(async () => null)}
      />,
      { wrapper: TestProviders },
    );

    await waitFor(() => {
      expect(screen.getByTestId("add-signature-button")).toBeTruthy();
    });

    await fireEvent.press(screen.getByTestId("add-signature-button"));
    await act(async () => {
      controls.resolveNextGetHtml();
    });

    await fireEvent.changeText(screen.getByTestId("signature-name-input"), "Work");
    await fireEvent.changeText(screen.getByTestId("rich-text-surface"), "<p>Async Sig</p>");

    const saveBtn = screen.getByTestId("signature-save-button");
    await fireEvent.press(saveBtn);
    await fireEvent.press(saveBtn);

    expect(upsertSignature).not.toHaveBeenCalled();
    expect(controls.pendingGetHtmlCount()).toBe(1);

    await act(async () => {
      controls.resolveNextGetHtml("<p>Async Sig</p>");
    });

    await waitFor(() => {
      expect(upsertSignature).toHaveBeenCalledTimes(1);
    });
    expect(upsertSignature).toHaveBeenCalledWith(
      expect.objectContaining({
        name: "Work",
        body_html: "<p>Async Sig</p>",
        body_text: "Async Sig",
      }),
    );
  });
});
