import type { ComponentType, MutableRefObject } from "react";

export const RICH_TEXT_DEBOUNCE_MS = 150;
export const INLINE_IMAGE_MAX_BYTES = 2 * 1024 * 1024;
export const RECIPIENT_MIN_QUERY_LENGTH = 2;
export const RECIPIENT_SEARCH_DEBOUNCE_MS = 200;
export const RECIPIENT_CONTACT_SEARCH_LIMIT = 5;

export const EMAIL_RE = /^[^\s@]+@(?:[^\s@.]+\.)+[^\s@.]{2,}$/;

export function isAllowedLinkHref(href: string): boolean {
  const trimmed = href.trim();
  if (trimmed.length === 0 || /[\u0000-\u001F\u007F]/.test(trimmed)) {
    return false;
  }
  return /^(?:https?:\/\/\S+|mailto:[^\s@]+@[^\s@]+)$/i.test(trimmed);
}

export function isAllowedInlineImageSrc(src: string): boolean {
  const trimmed = src.trim();
  return /^data:image\/(?:png|jpe?g|gif|webp|bmp|avif);base64,[A-Za-z0-9+/]+={0,2}$/i.test(
    trimmed,
  );
}

export type RichTextFormatKey =
  | "bold"
  | "italic"
  | "strike"
  | "link"
  | "bulletList"
  | "orderedList"
  | "blockquote";

export type RichTextActiveFormats = Readonly<Record<RichTextFormatKey, boolean>>;

export type RichTextEditorFlushResult = {
  readonly html: string;
  readonly hadPendingEdit: boolean;
};

/**
 * Imperative bridge exposed by the platform rich-text editor surface.
 * CHECK: Section 1 `mahoComposeMarkers.ts` invariants (I1 immutable quote header,
 * I2 caret relocation, I3 no header inside own signature, paste/drop header stripping,
 * and Enter/Backspace rules—fixing Defects #7 and #8) must be enforced inside the
 * underlying editor implementation behind this interface.
 */
export type RichTextEditorCommands = {
  readonly toggleBold: () => void;
  readonly toggleItalic: () => void;
  readonly toggleStrike: () => void;
  readonly toggleBulletList: () => void;
  readonly toggleOrderedList: () => void;
  readonly toggleBlockquote: () => void;
  readonly undo: () => void;
  readonly redo: () => void;
  readonly getLinkHref: () => string | null;
  readonly setLink: (href: string) => void;
  readonly unsetLink: () => void;
  readonly insertImage: (params: { readonly src: string; readonly alt: string }) => void;
  readonly focusEnd: () => void;
  readonly getHtml: () => Promise<string>;
  readonly setHtml: (html: string) => void;
};

export type RichTextEditorSurfaceProps = {
  readonly initialHtml: string;
  readonly placeholder?: string;
  readonly autoFocus?: boolean;
  readonly editable?: boolean;
  readonly accessibilityLabel: string;
  readonly onHtmlChange: (html: string) => void;
  readonly onActiveFormatsChange: (formats: RichTextActiveFormats) => void;
  readonly onBlur: () => void;
  readonly onReady: (commands: RichTextEditorCommands) => void;
  readonly testID?: string;
};

export type InlineImageAsset = {
  readonly dataUrl: string;
  readonly fileName: string;
  readonly sizeBytes: number;
};

/**
 * Native image picker adapter.
 * CHECK: Contract specifies web `<input type="file" accept="image/*" />` + `FileReader`;
 * on Expo this must be backed by a native image picker returning base64 data URL and byte size.
 */
export type InlineImagePicker = () => Promise<InlineImageAsset | null>;

export type ContactResult = {
  readonly id: string;
  readonly name: string | null;
  readonly email: string;
  readonly is_vip: boolean;
};

export type ContactGroupResult = {
  readonly id: string;
  readonly name: string;
  readonly member_emails: readonly string[];
};

export type SuggestionItem =
  | { readonly kind: "group"; readonly data: ContactGroupResult }
  | { readonly kind: "contact"; readonly data: ContactResult };

export type RecipientSearchApi = {
  readonly searchContacts: (
    accountId: string,
    query: string,
    limit: number,
  ) => Promise<readonly ContactResult[]>;
  readonly searchContactGroups: (
    accountId: string,
    query: string,
  ) => Promise<readonly ContactGroupResult[]>;
};

export type ParseRecipientsFn = (raw: string) => readonly string[];
export type SanitizeEmailHtmlFn = (rawHtml: string) => string;

/**
 * Plain-text extractor for signature HTML.
 * CHECK: Contract uses browser `DOMParser` in `signatureBodyText`; on React Native
 * provide a pure or native implementation matching the `<br>` / block-newline / collapse rules.
 */
export type HtmlToPlainTextFn = (sanitizedHtml: string) => string;

export type HtmlPreviewProps = {
  readonly html: string;
  readonly accessibilityLabel?: string;
  readonly testID?: string;
};

export type ConfirmDeleteFn = (params: {
  readonly title: string;
  readonly message: string;
  readonly confirmLabel: string;
  readonly cancelLabel: string;
  readonly destructive: boolean;
}) => Promise<boolean>;

export type MailSignature = {
  readonly id: string;
  readonly account_id: string | null;
  readonly name: string;
  readonly body_html: string;
  readonly body_text?: string;
  readonly is_default: boolean;
};

export type MailSignatureUpsertRequest = {
  readonly id?: string;
  readonly account_id: string | null;
  readonly name: string;
  readonly body_html: string;
  readonly body_text: string;
  readonly is_default: boolean;
};

export type MailSignaturesApi = {
  readonly listSignatures: (accountId: string | null) => Promise<{
    readonly ok: boolean;
    readonly signatures?: readonly MailSignature[];
    readonly error?: string;
    readonly unavailable?: boolean;
  }>;
  readonly upsertSignature: (request: MailSignatureUpsertRequest) => Promise<{
    readonly ok: boolean;
    readonly error?: string;
  }>;
  readonly deleteSignature: (id: string) => Promise<{
    readonly ok: boolean;
    readonly error?: string;
  }>;
  readonly subscribeSignaturesChanged?: (listener: () => void) => () => void;
};

export type RecipientAutocompleteProps = {
  readonly accountId: string | null;
  readonly label: string;
  readonly placeholder?: string;
  readonly value: string;
  readonly onChange: (nextValue: string) => void;
  readonly onPendingChange?: (pendingText: string) => void;
  readonly parseRecipients: ParseRecipientsFn;
  readonly searchApi: RecipientSearchApi;
  readonly isOffline?: boolean;
  readonly disabled?: boolean;
  readonly testID?: string;
};

export type RichTextComposerProps = {
  readonly content: string;
  readonly onChange: (html: string) => void;
  readonly onPendingEdit?: () => void;
  readonly flushRef?: MutableRefObject<(() => Promise<RichTextEditorFlushResult>) | null>;
  readonly debounceMs?: number;
  readonly autoFocus?: boolean;
  readonly mobile?: boolean;
  readonly placeholder?: string;
  readonly editable?: boolean;
  readonly isOffline?: boolean;
  readonly sanitizeEmailHtml: SanitizeEmailHtmlFn;
  readonly EditorSurface: ComponentType<RichTextEditorSurfaceProps>;
  readonly pickInlineImage: InlineImagePicker;
  readonly onImageTooLarge?: () => void;
  readonly testID?: string;
};

export type MailComposeScreenProps = {
  readonly status: "loading" | "empty" | "error" | "ready";
  readonly errorMessage?: string;
  readonly onRetry?: () => void;
  readonly emptyAction?: { readonly label: string; readonly onPress: () => void };
  readonly isOffline: boolean;
  readonly accountId: string | null;
  readonly recipientsValue: string;
  readonly onRecipientsChange: (next: string) => void;
  readonly onRecipientsPendingChange?: (pendingText: string) => void;
  readonly bodyHtml: string;
  readonly onBodyHtmlChange: (html: string) => void;
  readonly onPendingEdit?: () => void;
  readonly flushRef?: MutableRefObject<(() => Promise<RichTextEditorFlushResult>) | null>;
  /**
   * Optional boundary callback to let a parent persist a draft after flushing.
   * CHECK: Section 2 (Drafts) and Section 1 compose shell (subject, from, send, attachments)
   * are marked NOT SHOWN in the contract; only flush/pending-edit boundaries are wired here.
   */
  readonly onFlushDraft?: (result: RichTextEditorFlushResult) => void;
  readonly hasUnsavedEdits?: boolean;
  readonly autoFocusBody?: boolean;
  readonly mobile?: boolean;
  readonly sanitizeEmailHtml: SanitizeEmailHtmlFn;
  readonly parseRecipients: ParseRecipientsFn;
  readonly searchApi: RecipientSearchApi;
  readonly EditorSurface: ComponentType<RichTextEditorSurfaceProps>;
  readonly pickInlineImage: InlineImagePicker;
  readonly testID?: string;
};

export type SignaturesScreenProps = {
  /**
   * CHECK: Contract Section 5 Defect #6 notes `mailListSignatures(null)` and `account_id: null`
   * are hardcoded despite `Signature.account_id` existing. Defaulting to `null` preserves
   * current backend behavior while allowing callers to pass an explicit account ID.
   */
  readonly accountId?: string | null;
  readonly isOffline: boolean;
  readonly api: MailSignaturesApi;
  readonly sanitizeEmailHtml: SanitizeEmailHtmlFn;
  readonly htmlToPlainText: HtmlToPlainTextFn;
  readonly confirmDelete: ConfirmDeleteFn;
  readonly EditorSurface: ComponentType<RichTextEditorSurfaceProps>;
  readonly HtmlPreview: ComponentType<HtmlPreviewProps>;
  readonly pickInlineImage: InlineImagePicker;
  readonly testID?: string;
};
