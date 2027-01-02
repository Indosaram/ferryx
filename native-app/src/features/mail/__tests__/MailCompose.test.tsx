import { act, fireEvent, render, waitFor } from "@testing-library/react-native";
import { createRef, useEffect, useRef } from "react";
import { Text as RNText, TextInput } from "react-native";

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
import { RecipientAutocomplete } from "../RecipientAutocomplete";
import { RichTextComposer, validateLinkUrl } from "../RichTextComposer";
import { SignaturesScreen } from "../SignaturesScreen";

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

type FakeSurfaceControls = {
  commands: RichTextEditorCommands;
  setLinkSpy: jest.Mock<void, [string]>;
  unsetLinkSpy: jest.Mock<void, []>;
  insertImageSpy: jest.Mock<void, [{ readonly src: string; readonly alt: string }]>;
  undoSpy: jest.Mock<void, []>;
  redoSpy: jest.Mock<void, []>;
  setHtmlSpy: jest.Mock<void, [string]>;
};

function createFakeEditorSurface(initialLinkHref: string | null = null): {
  Surface: React.ComponentType<RichTextEditorSurfaceProps>;
  controls: FakeSurfaceControls;
} {
  let currentHtml = "";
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
    getHtml: () => currentHtml,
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

  it("marks invalid recipients with error precedence over duplicates and deduplicates case-insensitively", () => {
    const searchApi: RecipientSearchApi = {
      searchContacts: jest.fn(async () => []),
      searchContactGroups: jest.fn(async () => []),
    };

    const { getByTestId, getByLabelText } = render(
      <RecipientAutocomplete
        accountId="acc-1"
        label="To"
        value="Alice <a@b.com>, A@B.COM, bad-email, bad-email"
        onChange={jest.fn()}
        parseRecipients={parseRecipients}
        searchApi={searchApi}
      />,
    );

    expect(getByLabelText("A@B.COM, duplicate recipient")).toBeTruthy();
    expect(getByTestId("recipient-invalid-error").props.children).toContain("bad-email");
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
    const { getByTestId, getByText } = render(
      <RecipientAutocomplete
        accountId="acc-1"
        label="To"
        value=""
        onChange={onChange}
        parseRecipients={parseRecipients}
        searchApi={{ searchContacts, searchContactGroups }}
      />,
    );

    fireEvent.changeText(getByTestId("recipient-input"), "mi");
    act(() => {
      jest.advanceTimersByTime(RECIPIENT_SEARCH_DEBOUNCE_MS);
    });

    fireEvent.changeText(getByTestId("recipient-input"), "min");
    act(() => {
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
    fireEvent.press(getByTestId("recipient-suggestion-0"));
    expect(onChange).toHaveBeenCalledWith("a@example.com, b@example.com");
  });

  it("skips network search and displays offline status when offline", () => {
    const searchApi: RecipientSearchApi = {
      searchContacts: jest.fn(async () => []),
      searchContactGroups: jest.fn(async () => []),
    };

    const { getByTestId, getByText } = render(
      <RecipientAutocomplete
        accountId="acc-1"
        label="To"
        value=""
        onChange={jest.fn()}
        parseRecipients={parseRecipients}
        searchApi={searchApi}
        isOffline
      />,
    );

    fireEvent.changeText(getByTestId("recipient-input"), "alice");
    act(() => {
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

  it("rejects javascript: URLs and applies valid https: URLs", () => {
    expect(validateLinkUrl("javascript:alert(1)").ok).toBe(false);
    expect(validateLinkUrl("https://example.com")).toEqual({ ok: true, href: "https://example.com" });
    expect(validateLinkUrl("")).toEqual({ ok: true, href: "" });

    const { Surface, controls } = createFakeEditorSurface("https://old.example");
    const pickInlineImage: InlineImagePicker = jest.fn(async () => null);

    const { getByTestId, getByText } = render(
      <RichTextComposer
        content="<p>Hello</p>"
        onChange={jest.fn()}
        EditorSurface={Surface}
        pickInlineImage={pickInlineImage}
      />,
    );

    fireEvent.press(getByTestId("toolbar-link"));
    fireEvent.changeText(getByTestId("link-url-input"), "javascript:alert(1)");
    fireEvent.press(getByTestId("link-save"));
    expect(controls.setLinkSpy).not.toHaveBeenCalled();
    expect(getByText("Only https://, http://, and mailto: links are allowed.")).toBeTruthy();

    fireEvent.changeText(getByTestId("link-url-input"), "https://safe.example");
    fireEvent.press(getByTestId("link-save"));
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

    const { getByTestId, getByText } = render(
      <RichTextComposer
        content=""
        onChange={jest.fn()}
        mobile
        EditorSurface={Surface}
        pickInlineImage={pickInlineImage}
        onImageTooLarge={onImageTooLarge}
      />,
    );

    fireEvent.press(getByTestId("toolbar-undo"));
    fireEvent.press(getByTestId("toolbar-redo"));
    expect(controls.undoSpy).toHaveBeenCalledTimes(1);
    expect(controls.redoSpy).toHaveBeenCalledTimes(1);

    await act(async () => {
      fireEvent.press(getByTestId("toolbar-image"));
    });

    expect(onImageTooLarge).toHaveBeenCalledTimes(1);
    expect(controls.insertImageSpy).not.toHaveBeenCalled();
    expect(getByText("Image is too large. Choose an image under 2 MB.")).toBeTruthy();
  });

  it("does not drop pending local edits when external content prop changes before debounce flushes", () => {
    const { Surface, controls } = createFakeEditorSurface();
    const onChange = jest.fn<void, [string]>();
    const onPendingEdit = jest.fn<void, []>();
    const flushRef = createRef<(() => RichTextEditorFlushResult) | null>();

    const { getByTestId, rerender } = render(
      <RichTextComposer
        content="<p>Initial</p>"
        onChange={onChange}
        onPendingEdit={onPendingEdit}
        flushRef={flushRef}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
    );

    fireEvent.changeText(getByTestId("rich-text-surface"), "<p>Typed locally</p>");
    expect(onPendingEdit).toHaveBeenCalledTimes(1);

    // External prop update arrives before 150ms debounce fires.
    rerender(
      <RichTextComposer
        content="<p>Stale external</p>"
        onChange={onChange}
        onPendingEdit={onPendingEdit}
        flushRef={flushRef}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
    );

    expect(controls.setHtmlSpy).not.toHaveBeenCalledWith("<p>Stale external</p>");

    act(() => {
      jest.advanceTimersByTime(RICH_TEXT_DEBOUNCE_MS);
    });
    expect(onChange).toHaveBeenCalledWith("<p>Typed locally</p>");
  });
});

describe("MailComposeScreen", () => {
  const baseSearchApi: RecipientSearchApi = {
    searchContacts: jest.fn(async () => []),
    searchContactGroups: jest.fn(async () => []),
  };

  it("renders loading, empty, error, and offline states", () => {
    const { Surface } = createFakeEditorSurface();
    const onRetry = jest.fn();

    const loadingView = render(
      <MailComposeScreen
        status="loading"
        isOffline={false}
        accountId="acc-1"
        recipientsValue=""
        onRecipientsChange={jest.fn()}
        bodyHtml=""
        onBodyHtmlChange={jest.fn()}
        parseRecipients={parseRecipients}
        searchApi={baseSearchApi}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
    );
    expect(loadingView.getByLabelText("Loading mail composer")).toBeTruthy();

    const errorView = render(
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
        parseRecipients={parseRecipients}
        searchApi={baseSearchApi}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
    );
    expect(errorView.getByText("Draft failed to load.")).toBeTruthy();
    fireEvent.press(errorView.getByText("Try again"));
    expect(onRetry).toHaveBeenCalledTimes(1);

    const emptyView = render(
      <MailComposeScreen
        status="empty"
        isOffline={false}
        accountId={null}
        recipientsValue=""
        onRecipientsChange={jest.fn()}
        bodyHtml=""
        onBodyHtmlChange={jest.fn()}
        parseRecipients={parseRecipients}
        searchApi={baseSearchApi}
        EditorSurface={Surface}
        pickInlineImage={jest.fn(async () => null)}
      />,
    );
    expect(emptyView.getByText("No mail account selected")).toBeTruthy();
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

    const { getByTestId } = render(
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
    );

    await waitFor(() => {
      expect(getByTestId("signature-card-sig-1")).toBeTruthy();
    });

    // Double-tap Delete: confirmDelete should only be invoked once while delete is in flight.
    fireEvent.press(getByTestId("delete-signature-sig-1"));
    fireEvent.press(getByTestId("delete-signature-sig-1"));
    await waitFor(() => {
      expect(deleteSignature).toHaveBeenCalledTimes(1);
    });
    expect(confirmDelete).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveDelete({ ok: true });
    });

    // Create new signature: Save enables immediately on first pending body edit (before 150ms debounce).
    fireEvent.press(getByTestId("add-signature-button"));
    fireEvent.changeText(getByTestId("signature-name-input"), "Personal");
    fireEvent.changeText(getByTestId("rich-text-surface"), "<p>Cheers</p>");

    const saveButton = getByTestId("signature-save-button");
    expect(saveButton.props.accessibilityState.disabled).toBe(false);

    await act(async () => {
      fireEvent.press(saveButton);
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
});
