import { useState, useEffect, useRef, useId, useContext } from "react";
import { MailSourceContext } from "../../pane_scope";
import { clearStashedDraft, returnDraft, stashDraft } from "../../source_drafts";
import { pinMailApi, pinMailTransport } from "../../../shellTransport";
import { X, ChevronDown, ChevronUp, Loader2, Clock, FileText, Code, Paperclip, Lock, Shield, Maximize2, Minimize2, Trash2, Image as ImageIcon } from "lucide-react";
import { useTranslation } from "react-i18next";
import i18next from "i18next";
import { ToneAdjustButton } from "./ToneAdjustButton";
import * as api from "../../api";
import type { ReplyContext, AccountSummary, ComposeEmailRequest, Signature, ComposeAttachment, EmailTemplate, SendRequestedOptions } from "../../types";
import { errorToastMessage, useToast } from "../ui/Toast";
import { ErrorNote } from "../../../../components/ui/ErrorNote";
import type { PlainError } from "../../../../lib/userFacingError";
import { useConfirm } from "../ui/ConfirmDialog";
import { Tooltip, TooltipContent, TooltipTrigger } from "../ui/Tooltip";
import { formatFileSize } from "../ui/utils";
import { RichTextEditor, type RichTextEditorFlushResult, type RichTextEditorHandle } from "./RichTextEditor";
import { SchedulePicker } from "../common/SchedulePicker";
import { announceScheduleChanged, phoneScheduleNotice, scheduleMode } from "../../scheduled_confirm";
import { ContactAutocomplete } from "./ContactAutocomplete";
import { useSettings } from "../../hooks/useSettings";
import { useComposeDraft, type DraftSnapshot } from "../../hooks/useComposeDraft";
import { useComposeAttachments } from "../../hooks/useComposeAttachments";
import { providerAttachmentLimit } from "../../utils/attachmentPolicy";
import { useComposeRecipients } from "../../hooks/useComposeRecipients";
import { useComposeSecurity } from "../../hooks/useComposeSecurity";
import { useVirtualKeyboard } from "../../hooks/useVirtualKeyboard";
import { cn } from "../../lib/utils";
import { isMobile } from "../../utils/platform";
import { isValidEmail } from "../../utils/email";
import { base64ToUint8Array, uint8ArrayToBase64 } from "../../utils/base64";
import { sanitizeEmailHtml } from "../../utils/sanitizeHtml";
import { blockExternalResources } from "../../utils/trackerBlocker";
import { queueUndoableSend, undoQueuedSend } from "../../undo_send";
import { discardDraft } from "../../delete_flow";
import { mailPlainError } from "../../mail_errors";
import { UndoSendToast } from "../common/UndoSendToast";
import { emitMailUpdated } from "../../hooks/usePopoutWindow";
import { isMacShortcutPlatform } from "../../../../lib/shortcuts";

export interface BodySplit {
  userText: string;
  userHtml: string;
  signatureText: string;
  signatureHtml: string;
  quoteText: string;
  quoteHtml: string;
}

/** The attribution line above a quoted reply/forward, in the current UI language. */
function quoteHeaderLine(date: string, from: string): string {
  return i18next.t("compose.quoteHeader", { date, from, interpolation: { escapeValue: false } });
}

const QUOTE_DATE_SLOT = "\u0001";
const QUOTE_FROM_SLOT = "\u0002";

/**
 * Regex source matching a plain-text attribution line: the English "On ..., X wrote:" every
 * build wrote before the header was localized (already-sent mail and saved drafts keep it),
 * plus the current language's header.
 */
function quoteHeaderPattern(): string {
  const localized = quoteHeaderLine(QUOTE_DATE_SLOT, QUOTE_FROM_SLOT)
    .replace(/[.*+?^${}()|[\]\\]/g, "\\$&")
    .replace(QUOTE_DATE_SLOT, "[^\\n]+?")
    .replace(QUOTE_FROM_SLOT, "[^\\n]+?");
  return `(?:On [^\\n]+ wrote:|${localized})`;
}

export function splitBodyForTone(body: string, bodyHtml: string): BodySplit {
  const header = quoteHeaderPattern();
  const sigRegexText = new RegExp(`\\n\\n--\\n[\\s\\S]*?(?=\\n\\n${header}\\n|\\n\\n---------- Forwarded|$)`);
  const sigRegexHtml = /<br><br><div data-maho-signature="true"[\s\S]*?<\/div>/;
  const quoteRegexText = new RegExp(`\\n\\n${header}\\n[\\s\\S]*$|\\n\\n---------- Forwarded[\\s\\S]*$`);
  // The HTML header is found by its data-maho-quote marker in any language; the English
  // text rule stays for quotes written before the marker existed.
  const quoteRegexHtml = /<br><br><p data-maho-quote="true">[\s\S]*$|<br><br><p>On [^\n<]+ wrote:[\s\S]*$|<br><br><p>---------- Forwarded[\s\S]*$/;

  let userText = body;
  let userHtml = bodyHtml;

  const sigTextMatch = userText.match(sigRegexText);
  const signatureText = sigTextMatch ? sigTextMatch[0] : "";
  if (sigTextMatch) {
    userText = userText.slice(0, sigTextMatch.index ?? 0);
  }

  const sigHtmlMatch = userHtml.match(sigRegexHtml);
  const signatureHtml = sigHtmlMatch ? sigHtmlMatch[0] : "";
  if (sigHtmlMatch) {
    userHtml = userHtml.slice(0, sigHtmlMatch.index ?? 0);
  }

  const quoteTextMatch = userText.match(quoteRegexText);
  let quoteText = "";
  if (quoteTextMatch) {
    quoteText = quoteTextMatch[0];
    userText = userText.slice(0, quoteTextMatch.index ?? 0);
  } else if (signatureText) {
    const afterSig = body.slice((sigTextMatch?.index ?? 0) + signatureText.length);
    const tailQuoteMatch = afterSig.match(quoteRegexText);
    if (tailQuoteMatch) {
      quoteText = tailQuoteMatch[0];
    }
  }

  const quoteHtmlMatch = userHtml.match(quoteRegexHtml);
  let quoteHtml = "";
  if (quoteHtmlMatch) {
    quoteHtml = quoteHtmlMatch[0];
    userHtml = userHtml.slice(0, quoteHtmlMatch.index ?? 0);
  } else if (signatureHtml) {
    const afterSig = bodyHtml.slice((sigHtmlMatch?.index ?? 0) + signatureHtml.length);
    const tailQuoteMatch = afterSig.match(quoteRegexHtml);
    if (tailQuoteMatch) {
      quoteHtml = tailQuoteMatch[0];
    }
  }

  return {
    userText: userText.trimEnd(),
    userHtml: userHtml.trimEnd(),
    signatureText,
    signatureHtml,
    quoteText,
    quoteHtml,
  };
}

function buildInitialSubject(
  replyTo?: ReplyContext,
  forwardFrom?: ReplyContext,
): string {
  if (replyTo) {
    const subj = replyTo.original_subject;
    return subj.startsWith("Re:") ? subj : `Re: ${subj}`;
  }
  if (forwardFrom) {
    const subj = forwardFrom.original_subject;
    return subj.startsWith("Fwd:") ? subj : `Fwd: ${subj}`;
  }
  return "";
}

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/\"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function plainTextToHtml(text: string): string {
  return escapeHtml(text).replace(/\n/g, "<br>");
}

function buildQuoteText(
  replyTo?: ReplyContext,
  forwardFrom?: ReplyContext,
): string {
  const ctx = replyTo ?? forwardFrom;
  if (!ctx) return "";

  const dateStr = new Date(ctx.original_date).toLocaleString();
  const header = `\n\n${quoteHeaderLine(dateStr, ctx.original_from)}\n> `;
  const quoted = (ctx.original_body_text ?? "").replace(/\n/g, "\n> ");
  return header + quoted;
}

function buildQuoteHtml(
  replyTo?: ReplyContext,
  forwardFrom?: ReplyContext,
): string {
  const ctx = replyTo ?? forwardFrom;
  if (!ctx) return "";

  const dateStr = new Date(ctx.original_date).toLocaleString();
  // data-maho-quote marks the quote so signature edits can find it after the
  // rich-text editor re-serializes the body.
  const header = `<br><br><p data-maho-quote="true">${escapeHtml(quoteHeaderLine(dateStr, ctx.original_from))}</p>`;
  const rawBody = ctx.original_body_html ?? plainTextToHtml(ctx.original_body_text ?? "");
  // The quote renders in the editor (TipTap Image) the moment compose opens: remote images and
  // tracking pixels would load there even when the reader blocked them (F5).
  const body = blockExternalResources(sanitizeEmailHtml(rawBody), { blockImages: true, blockTrackers: true }).html;
  return header + `<blockquote data-maho-quote="true">${body}</blockquote>`;
}

function buildSignatureHtml(sig: Signature): string {
  const safeBody = sanitizeEmailHtml(sig.body_html);
  return `<br><br><div data-maho-signature="true" class="email-signature">--<br>${safeBody}</div>`;
}

/**
 * The nodes of the blank-line separator that buildSignatureHtml/buildQuoteHtml
 * emit directly before a marked block: raw `<br><br>`, or the `<p><br><br></p>`
 * the editor normalizes it into. Returns [] when `node` is not preceded by one.
 */
function separatorBefore(node: Element): ChildNode[] {
  const nodes: ChildNode[] = [];
  let prev = node.previousSibling;
  while (prev && prev.nodeType === Node.TEXT_NODE && !prev.textContent?.trim()) {
    nodes.push(prev);
    prev = prev.previousSibling;
  }
  if (
    prev instanceof HTMLParagraphElement &&
    !prev.textContent?.trim() &&
    prev.children.length === 2 &&
    [...prev.children].every((child) => child.tagName === "BR")
  ) {
    return [...nodes, prev];
  }
  const second = prev;
  const first = second?.previousSibling ?? null;
  if (second instanceof HTMLBRElement && first instanceof HTMLBRElement) {
    return [...nodes, second, first];
  }
  return [];
}

/**
 * Swaps the signature in editor HTML by its structural markers instead of
 * exact string matching: once the rich-text editor normalizes the markup, the
 * originally inserted signature/quote strings no longer match verbatim.
 */
export function replaceSignatureHtml(html: string, signatureHtml: string, fallbackQuoteHtml: string): string {
  const doc = new DOMParser().parseFromString(`<body>${html}</body>`, "text/html");
  // Each marked block owns the separator emitted in front of it, so it is
  // removed (signature) or moved (quote) together with the block; otherwise
  // every swap leaves one more blank gap behind.
  doc.body.querySelectorAll("[data-maho-signature]").forEach((node) => {
    // A signature inside the quote belongs to the quoted sender (any mail
    // sent from Maho carries the marker) and must be quoted verbatim.
    if (node.closest("[data-maho-quote]")) return;
    // Drafts saved before the quote header became an isolating editor node
    // can hold the header inside the signature; it outlives the signature.
    node.after(...[...node.querySelectorAll("[data-maho-quote]")].filter((quote) => !quote.parentElement?.closest("[data-maho-quote]")));
    separatorBefore(node).forEach((sep) => sep.remove());
    node.remove();
  });
  const quoteStart = doc.body.querySelector("[data-maho-quote]");
  let userHtml: string;
  let quoteHtml: string;
  if (quoteStart) {
    const tail = doc.createElement("div");
    const quoteSeparator = separatorBefore(quoteStart).reverse();
    let node: ChildNode | null = quoteSeparator[0] ?? quoteStart;
    while (node) {
      const next: ChildNode | null = node.nextSibling;
      tail.appendChild(node);
      node = next;
    }
    userHtml = doc.body.innerHTML;
    quoteHtml = tail.innerHTML;
  } else {
    userHtml = fallbackQuoteHtml ? doc.body.innerHTML.replace(fallbackQuoteHtml, "") : doc.body.innerHTML;
    quoteHtml = fallbackQuoteHtml;
  }
  return userHtml + signatureHtml + quoteHtml;
}

function buildSignatureText(sig: Signature): string {
  return `\n\n--\n${sig.body_text}`;
}

/** Decoded size of a base64 attachment payload. */
function base64ByteLength(data: string): number {
  const padding = data.endsWith("==") ? 2 : data.endsWith("=") ? 1 : 0;
  return Math.max(0, Math.floor((data.length * 3) / 4) - padding);
}

export interface ComposeFormProps {
  onClose: () => void;
  replyTo?: ReplyContext;
  forwardFrom?: ReplyContext;
  accountId: string;
  accountEmail?: string;
  initialBody?: string;
  initialBodyHtml?: string;
  initialBodyIsComplete?: boolean;
  /** Reopened from a composition that was never sent; it stays unsaved work until a draft holds it. */
  initialRestored?: boolean;
  initialAttachments?: ComposeAttachment[];
  forwardEmailUid?: number;
  forwardFolderId?: string;
  initialTo?: string;
  initialDraftId?: string;
  initialSubject?: string;
  initialCc?: string;
  initialBcc?: string;
  initialReadReceipt?: boolean;
  initialPgpEncrypt?: boolean;
  initialSmimeSign?: boolean;
  initialSmimeEncrypt?: boolean;
  initialInReplyTo?: string;
  initialReferences?: string;
  accounts: AccountSummary[];
  sourceAccountId?: string;
  onSendRequested?: (request: ComposeEmailRequest, options?: SendRequestedOptions) => void | Promise<void>;
  fullscreen?: boolean;
  onToggleFullscreen?: () => void;
  isPopout?: boolean;
  /** Id for the heading, so a surrounding dialog can name itself with aria-labelledby. */
  titleId?: string;
}

export function ComposeForm({
  onClose,
  replyTo,
  forwardFrom,
  accountId,
  accountEmail,
  initialBody,
  initialBodyHtml,
  initialBodyIsComplete = false,
  initialRestored = false,
  initialAttachments,
  forwardEmailUid,
  forwardFolderId,
  initialTo,
  initialDraftId,
  initialSubject,
  initialCc,
  initialBcc,
  initialReadReceipt,
  initialPgpEncrypt,
  initialSmimeSign,
  initialSmimeEncrypt,
  initialInReplyTo,
  initialReferences,
  accounts,
  sourceAccountId,
  onSendRequested,
  fullscreen = false,
  onToggleFullscreen,
  isPopout = false,
  titleId,
}: ComposeFormProps) {
  const { toast } = useToast();
  const confirm = useConfirm();
  const { t } = useTranslation();
  const { autoSaveDrafts, undoSendDelay } = useSettings();
  const toInputId = useId();
  const ccInputId = useId();
  const bccInputId = useId();
  const subjectInputId = useId();
  const fromInputId = useId();
  const messageInputId = useId();
  const sendErrorId = useId();
  const attachmentsHeadingId = useId();
  const composeStatusId = useId();
  const templateMenuId = useId();
  
  const [subject, setSubject] = useState("");
  const [pendingTo, setPendingTo] = useState("");
  const [pendingCc, setPendingCc] = useState("");
  const [pendingBcc, setPendingBcc] = useState("");
  const [body, setBody] = useState("");
  const [bodyHtml, setBodyHtml] = useState("");
  const bodyRef = useRef(body);
  bodyRef.current = body;
  const bodyHtmlRef = useRef(bodyHtml);
  bodyHtmlRef.current = bodyHtml;
  const editorFlushRef = useRef<(() => RichTextEditorFlushResult) | null>(null);
  const flushEditorContent = () => {
    const flushed = richTextRef.current?.flush() ?? editorFlushRef.current?.() ?? null;
    if (flushed) {
      userHasTypedRef.current = true;
      bodyRef.current = flushed.text;
      bodyHtmlRef.current = flushed.html;
      return { body: flushed.text, bodyHtml: flushed.html, flushed: true };
    }
    return { body: bodyRef.current, bodyHtml: bodyHtmlRef.current, flushed: false };
  };
  const [sending, setSending] = useState(false);
  const submitRef = useRef(false);
  const [sendError, setSendError] = useState<PlainError | string | null>(null);
  const [selectedAccountId, setSelectedAccountId] = useState<string>("");
  const [showSchedule, setShowSchedule] = useState(false);
  // A composition restored from a saved snapshot (Undo Send, a recovered
  // pending send, a draft) already holds the user's final attachment list,
  // forwarded files included and removed ones excluded; fetching the forward
  // source again would duplicate or resurrect them.
  const attachmentsAreRestored = initialBodyIsComplete && initialAttachments !== undefined;
  const fetchesForwardedAttachments = forwardEmailUid !== undefined && !attachmentsAreRestored;
  const [loadingAttachments, setLoadingAttachments] = useState(fetchesForwardedAttachments);
  const [attachmentLoadError, setAttachmentLoadError] = useState<PlainError | string | null>(null);
  const [lastSavedSnapshot, setLastSavedSnapshot] = useState<DraftSnapshot | null>(null);

  const [signatures, setSignatures] = useState<Signature[]>([]);
  const [selectedSignatureId, setSelectedSignatureId] = useState<string>("");
  const userHasTypedRef = useRef(false);
  const prevIsOpenRef = useRef(false);
  const security = useComposeSecurity({ isOpen: true, prevIsOpenRef, initialReadReceipt, initialPgpEncrypt, initialSmimeSign, initialSmimeEncrypt });
  // The phone enforces the provider's limit; the desktop keeps its own.
  const phoneLimit = isMobile()
    ? providerAttachmentLimit(accounts.find((a) => a.id === (sourceAccountId || accountId))?.email ?? accountEmail)
    : undefined;
  const attach = useComposeAttachments({ isOpen: true, prevIsOpenRef, sizeLimit: phoneLimit, t: (key, params) => String(t(key, params ?? {})), toast: toast as (type: string, message: string) => void });
  const [editorMode, setEditorMode] = useState<"rich" | "plain">("rich");
  const fileInputRef = useRef<HTMLInputElement>(null);
  const photoInputRef = useRef<HTMLInputElement>(null);
  const [showTemplatePicker, setShowTemplatePicker] = useState(false);
  const [templates, setTemplates] = useState<EmailTemplate[]>([]);
  const templatePickerRef = useRef<HTMLDivElement>(null);
  const templateTriggerRef = useRef<HTMLButtonElement>(null);
  const { keyboardVisible, keyboardHeight } = useVirtualKeyboard();
  const mobile = isMobile();

  const isInitializedRef = useRef(false);
  const [pendingSend, setPendingSend] = useState<{ id: string; request: ComposeEmailRequest } | null>(null);

  // Resolve the effective account ID for sending
  const effectiveAccountId = sourceAccountId || accountId || selectedAccountId;

  // Resolve the effective account email for reply-all filtering
  const effectiveAccountEmail =
    accounts.find((a) => a.id === effectiveAccountId)?.email ?? accountEmail;

  const recipients = useComposeRecipients({
    initialTo,
    initialCc,
    initialBcc,
    replyTo,
    forwardFrom,
    effectiveAccountEmail,
    isOpen: true,
    prevIsOpenRef,
  });

  const { to, setTo, cc, setCc, bcc, setBcc, showCcBcc, setShowCcBcc } = recipients;

  const draft = useComposeDraft({
    isOpen: true,
    autoSaveDrafts,
    effectiveAccountId: effectiveAccountId || null,
    subject,
    body,
    bodyHtml,
    to,
    cc,
    bcc,
    attachments: attach.attachments,
    requestReadReceipt: security.requestReadReceipt,
    initialDraftId,
    inReplyTo: initialInReplyTo ?? replyTo?.original_message_id ?? undefined,
    references: initialReferences ?? replyTo?.original_references ?? replyTo?.original_message_id ?? undefined,
    isReadingAttachments: attach.isReading,
    encrypting: Boolean(security.pgpEncrypt || security.smimeEncrypt),
    onDraftSaved: (snapshot) => {
      setLastSavedSnapshot(snapshot);
    },
  });
  const composeRootRef = useRef<HTMLDivElement>(null);
  const richTextRef = useRef<RichTextEditorHandle>(null);
  const handleEscapeCloseRef = useRef(handleEscapeClose);
  handleEscapeCloseRef.current = handleEscapeClose;
  const handleSendRef = useRef(handleSend);
  handleSendRef.current = handleSend;

  // Escape saves the draft and closes (never deletes it); Mod+Enter (Cmd on macOS, Ctrl
  // elsewhere) sends. Both act only on keys from inside this compose form, so another pane or
  // the mail list behind it never triggers them.
  useEffect(() => {
    const isMac = isMacShortcutPlatform();
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.isComposing || e.keyCode === 229) return;
      const root = composeRootRef.current;
      const target = e.target instanceof Node ? e.target : null;
      // A popout window is only this form, so a key aimed at its body still belongs to it.
      const inForm = !!root && !!target && (root.contains(target) || (isPopout && (target === document || target === document.body || target === document.documentElement)));
      if (!inForm) return;
      if (e.key === "Escape") {
        e.preventDefault();
        if (showSchedule) { setShowSchedule(false); return; }
        if (showTemplatePicker) { setShowTemplatePicker(false); templateTriggerRef.current?.focus(); return; }
        void handleEscapeCloseRef.current();
        return;
      }
      const modDown = isMac ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey;
      if (e.key === "Enter" && modDown && !e.altKey && !e.shiftKey) {
        e.preventDefault();
        void handleSendRef.current();
      }
    };
    document.addEventListener("keydown", handleKeyDown);
    return () => document.removeEventListener("keydown", handleKeyDown);
  }, [showSchedule, showTemplatePicker]);

  useEffect(() => {
    const guard = (event: BeforeUnloadEvent) => {
      if (draft.isDirtyRef.current || attach.readingRef.current || submitRef.current) {
        event.preventDefault();
        event.returnValue = "";
      }
    };
    window.addEventListener("beforeunload", guard);
    return () => window.removeEventListener("beforeunload", guard);
  }, []);

  // Reset form fields and resolve account when component mounts
  useEffect(() => {
    if (isInitializedRef.current) return;
    isInitializedRef.current = true;

    setSubject(initialSubject ?? buildInitialSubject(replyTo, forwardFrom));

    const quoteText = buildQuoteText(replyTo, forwardFrom);
    const quoteHtml = buildQuoteHtml(replyTo, forwardFrom);

    const baseText = initialBody ?? "";
    const baseHtml = initialBodyHtml ?? (initialBody ? plainTextToHtml(initialBody) : "");

    setBody(baseText + (initialBodyIsComplete ? '' : quoteText));
    setBodyHtml(baseHtml + (initialBodyIsComplete ? '' : quoteHtml));

    setSending(false);
    setSendError(null);
    setShowSchedule(false);

    if (sourceAccountId) {
      setSelectedAccountId(sourceAccountId);
    } else if (accountId) {
      setSelectedAccountId(accountId);
    } else if (accounts.length > 0) {
      setSelectedAccountId(accounts.length === 1 ? accounts[0].id : "");
    }
  }, [
    initialSubject,
    replyTo,
    forwardFrom,
    initialBody,
    initialBodyHtml,
    initialBodyIsComplete,
    accountId,
    sourceAccountId,
    accounts,
  ]);

  const [attachmentLoadAttempt, setAttachmentLoadAttempt] = useState(0);
  // The exact attachment objects the last forwarded-attachment load added.
  // ComposeAttachment carries no source id, so object identity is what tells
  // a forwarded entry apart from a user's own file with the same filename.
  const forwardedAttachmentsRef = useRef<ReadonlySet<ComposeAttachment>>(new Set());
  useEffect(() => {
    if (initialAttachments) attach.setAttachments(initialAttachments);
  }, [initialAttachments]);
  useEffect(() => {
    if (!fetchesForwardedAttachments || forwardEmailUid === undefined || !forwardFolderId || !effectiveAccountId) return;
    let cancelled = false;
    setLoadingAttachments(true);
    setAttachmentLoadError(null);
    void api.getForwardedAttachments(effectiveAccountId, forwardEmailUid, forwardFolderId)
      .then((files) => {
        if (cancelled) return;
        // Merge instead of replacing: on Retry the user may already have
        // attached files of their own while the error was showing. Only the
        // entries a previous load added are replaced, never by filename.
        const previousForwarded = forwardedAttachmentsRef.current;
        forwardedAttachmentsRef.current = new Set(files);
        attach.setAttachments((current) => [
          ...current.filter((existing) => !previousForwarded.has(existing)),
          ...files,
        ]);
      })
      .catch((error) => {
        if (!cancelled) {
          setAttachmentLoadError(mailPlainError(error, t("compose.failedToLoadAttachments")));
        }
      })
      .finally(() => { if (!cancelled) setLoadingAttachments(false); });
    return () => { cancelled = true; };
  }, [effectiveAccountId, forwardEmailUid, forwardFolderId, fetchesForwardedAttachments, attachmentLoadAttempt]);

  // Derived dirty tracking: compare actual user text (excluding signatures/quotes) with saved baseline
  const baselineTo = lastSavedSnapshot ? lastSavedSnapshot.to : (initialTo ?? "");
  const baselineCc = lastSavedSnapshot ? lastSavedSnapshot.cc : (initialCc ?? "");
  const baselineBcc = lastSavedSnapshot ? lastSavedSnapshot.bcc : (initialBcc ?? "");
  const baselineSubject = lastSavedSnapshot ? lastSavedSnapshot.subject : (initialSubject ?? "");
  const baselineBody = lastSavedSnapshot ? lastSavedSnapshot.body : (initialBody ?? "");
  const baselineHtml = lastSavedSnapshot ? lastSavedSnapshot.bodyHtml : (initialBodyHtml ?? (initialBody ? plainTextToHtml(initialBody) : ""));
  const baselineAttachments = lastSavedSnapshot ? lastSavedSnapshot.attachments : (initialAttachments ?? []);
  const baselineReadReceipt = lastSavedSnapshot ? lastSavedSnapshot.requestReadReceipt : (initialReadReceipt ?? false);

  const currentUserText = splitBodyForTone(body, bodyHtml).userText;
  const isFormDirty =
    (initialRestored && lastSavedSnapshot === null) ||
    to.trim() !== baselineTo.trim() ||
    cc.trim() !== baselineCc.trim() ||
    bcc.trim() !== baselineBcc.trim() ||
    subject.trim() !== baselineSubject.trim() ||
    currentUserText !== splitBodyForTone(baselineBody, baselineHtml).userText ||
    bodyHtml !== baselineHtml ||
    JSON.stringify(attach.attachments) !== JSON.stringify(baselineAttachments) || attach.isReading ||
    security.requestReadReceipt !== baselineReadReceipt || security.pgpEncrypt || security.smimeSign || security.smimeEncrypt ||
    !!pendingTo || !!pendingCc || !!pendingBcc;

  draft.isDirtyRef.current = isFormDirty;
  userHasTypedRef.current = isFormDirty;

  const mailSource = useContext(MailSourceContext);
  const mountedRef = useRef(true);
  /** Set while a send or save owns the composition, so a remounted view cannot send it again. */
  const handedOffRef = useRef(false);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const compositionSnapshot = () => ({
    accountId: effectiveAccountId,
    to,
    cc,
    bcc,
    subject,
    body: bodyRef.current,
    bodyHtml: bodyHtmlRef.current,
    attachments: attach.attachments,
    draftId: draft.draftIdRef.current,
    replyTo,
    forwardFrom,
    forwardEmailUid,
    forwardFolderId,
    readReceipt: security.requestReadReceipt,
    pgpEncrypt: security.pgpEncrypt,
    smimeSign: security.smimeSign,
    smimeEncrypt: security.smimeEncrypt,
    inReplyTo: initialInReplyTo ?? replyTo?.original_message_id ?? undefined,
    references: initialReferences ?? replyTo?.original_references ?? replyTo?.original_message_id ?? undefined,
  });

  /** Takes the composition out of the stash; the returned function puts it back after a failure. */
  const handOff = () => {
    if (mailSource === null) return () => {};
    const composition = compositionSnapshot();
    handedOffRef.current = true;
    clearStashedDraft(mailSource);
    return () => {
      handedOffRef.current = false;
      if (mountedRef.current) stashDraft(mailSource, composition);
      else returnDraft(mailSource, { ...composition, draftId: draft.draftIdRef.current });
    };
  };

  useEffect(() => {
    if (mailSource === null || handedOffRef.current) return;
    stashDraft(mailSource, compositionSnapshot());
  }, [mailSource, effectiveAccountId, to, cc, bcc, subject, body, bodyHtml, attach.attachments, draft.draftId, security.requestReadReceipt, security.pgpEncrypt, security.smimeSign, security.smimeEncrypt]);

  useEffect(() => {
    if (!effectiveAccountId) {
      setSignatures([]);
      return;
    }
    let cancelled = false;
    void api
      .listSignatures(effectiveAccountId)
      .then((sigs) => {
        if (cancelled) return;
        setSignatures(sigs);
        const active = sigs.find((s) => s.is_default);
        if (active) {
          setSelectedSignatureId(active.id);
          if (initialBodyIsComplete || userHasTypedRef.current) return;
          const sigText = buildSignatureText(active);
          const sigHtml = buildSignatureHtml(active);
          const quoteText = buildQuoteText(replyTo, forwardFrom);
          const quoteHtml = buildQuoteHtml(replyTo, forwardFrom);
          const userText = bodyRef.current.replace(quoteText, "");
          const userHtml = bodyHtmlRef.current.replace(quoteHtml, "");

          setBody(userText + sigText + quoteText);
          setBodyHtml(userHtml + sigHtml + quoteHtml);
        } else {
          setSelectedSignatureId("");
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [effectiveAccountId]);

  useEffect(() => {
    if (!effectiveAccountId) {
      setTemplates([]);
      return;
    }
    let cancelled = false;
    void api
      .listTemplates()
      .then((res) => {
        if (!cancelled) setTemplates(res);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [effectiveAccountId]);

  async function handleEditorModeToggle() {
    if (editorMode === "rich") {
      const latest = flushEditorContent();
      const hasFormatting = /<(?!p>|\/p>|br>)[a-z]/i.test(latest.bodyHtml);
      if (hasFormatting) {
        const confirmed = await confirm({
          title: t("compose.switchToPlainTitle"),
          message: t("compose.switchToPlainWarning"),
          confirmLabel: t("compose.switch"),
          danger: true,
        });
        if (!confirmed) return;
      }
      setBodyHtml(plainTextToHtml(latest.body));
      setEditorMode("plain");
    } else {
      setEditorMode("rich");
      setBodyHtml(plainTextToHtml(body));
    }
  }

  // Handle template picker click outside
  useEffect(() => {
    function handleClickOutside(event: MouseEvent) {
      if (
        templatePickerRef.current &&
        !templatePickerRef.current.contains(event.target as Node)
      ) {
        setShowTemplatePicker(false);
      }
    }
    document.addEventListener("mousedown", handleClickOutside);
    return () => document.removeEventListener("mousedown", handleClickOutside);
  }, []);

  // An opened template menu takes focus on its first item so arrow keys work at once.
  useEffect(() => {
    if (!showTemplatePicker) return;
    templatePickerRef.current?.querySelector<HTMLButtonElement>('[role="menuitem"]')?.focus();
  }, [showTemplatePicker]);

  function handleTemplateMenuKeyDown(e: React.KeyboardEvent<HTMLDivElement>) {
    const items = Array.from(e.currentTarget.querySelectorAll<HTMLButtonElement>('[role="menuitem"]'));
    if (items.length === 0) return;
    const current = items.indexOf(document.activeElement as HTMLButtonElement);
    let next: number;
    switch (e.key) {
      case "ArrowDown": next = (current + 1) % items.length; break;
      case "ArrowUp": next = (current - 1 + items.length) % items.length; break;
      case "Home": next = 0; break;
      case "End": next = items.length - 1; break;
      case "Tab": setShowTemplatePicker(false); return;
      default: return;
    }
    e.preventDefault();
    items[next]?.focus();
  }

  const handleSignatureChange = (sigId: string) => {
    const latest = flushEditorContent();
    const prevSig = signatures.find((s) => s.id === selectedSignatureId);
    const newSig = signatures.find((s) => s.id === sigId);
    setSelectedSignatureId(sigId);

    const quoteText = buildQuoteText(replyTo, forwardFrom);
    const quoteHtml = buildQuoteHtml(replyTo, forwardFrom);

    let cleanText = latest.body.replace(quoteText, "");

    if (prevSig) {
      cleanText = cleanText.replace(buildSignatureText(prevSig), "");
    }

    const addedText = newSig ? buildSignatureText(newSig) : "";

    setBody(cleanText + addedText + quoteText);
    setBodyHtml(replaceSignatureHtml(latest.bodyHtml, newSig ? buildSignatureHtml(newSig) : "", quoteHtml));
  };

  const handleApplyTemplate = async (tpl: EmailTemplate) => {
    const latest = flushEditorContent();
    // Only what the user wrote counts: the reply prefix, the quote, the signature and
    // forwarded files are not content a template would destroy.
    const defaultSubject = initialSubject ?? buildInitialSubject(replyTo, forwardFrom);
    const hasUserContent =
      subject.trim() !== defaultSubject.trim() ||
      splitBodyForTone(latest.body, latest.bodyHtml).userText.trim() !== "" ||
      attach.attachments.some((file) => !forwardedAttachmentsRef.current.has(file));
    if (hasUserContent) {
      const confirmed = await confirm({
        title: t("compose.templateReplaceTitle"),
        message: t("compose.templateReplaceMessage"),
        confirmLabel: t("compose.templateReplaceConfirm"),
        danger: true,
      });
      if (!confirmed) return;
    }

    const quoteText = buildQuoteText(replyTo, forwardFrom);
    const quoteHtml = buildQuoteHtml(replyTo, forwardFrom);

    const prevSig = signatures.find((s) => s.id === selectedSignatureId);
    const sigText = prevSig ? buildSignatureText(prevSig) : "";
    const sigHtml = prevSig ? buildSignatureHtml(prevSig) : "";

    setBody((tpl.body_text ?? "") + sigText + quoteText);
    setBodyHtml((tpl.body_html ?? "") + sigHtml + quoteHtml);

    const newSubject =
      replyTo || forwardFrom
        ? subject.startsWith("Re: ")
          ? "Re: " + (tpl.subject ?? "")
          : subject.startsWith("Fwd: ")
          ? "Fwd: " + (tpl.subject ?? "")
          : (tpl.subject ?? "")
        : (tpl.subject ?? "");
    setSubject(newSubject);

    setShowTemplatePicker(false);
    toast("success", t("compose.templateApplied"));
  };

  async function handleSend(scheduledAt?: string) {
    if (submitRef.current || pendingSend || attach.readingRef.current || loadingAttachments || attachmentLoadError) return;
    // Only this form's recipient inputs: the browser address bar is a combobox too, and it keeps its value on blur.
    const autocompleteInputs = composeRootRef.current?.querySelectorAll('input[role="combobox"]') ?? [];
    let blurredAny = false;
    autocompleteInputs.forEach((el) => {
      if (el instanceof HTMLInputElement && el.value.trim()) {
        el.blur();
        blurredAny = true;
      }
    });

    if (blurredAny) {
      setTimeout(() => void handleSend(scheduledAt), 0);
      return;
    }
    const toAddresses = recipients.parseRecipients(to);
    if (toAddresses.length === 0) {
      setSendError(t("compose.recipientRequired"));
      return;
    }
    const allAddresses = [
      ...toAddresses,
      ...recipients.parseRecipients(cc),
      ...recipients.parseRecipients(bcc),
    ];
    const invalid = allAddresses.filter((addr) => !isValidEmail(addr));
    if (invalid.length > 0) {
      setSendError(t("compose.invalidRecipients", { addresses: invalid.join(", ") }));
      return;
    }
    if (!effectiveAccountId) {
      setSendError(t("compose.selectAccountRequired"));
      return;
    }
    // Shared and restored files did not pass the picker, and the account may have changed.
    if (isMobile()) {
      const limit = providerAttachmentLimit(effectiveAccountEmail);
      const total = attach.attachments.reduce((sum, file) => sum + base64ByteLength(file.data), 0);
      if (total > limit) {
        setSendError(t("compose.attachmentTotalTooLarge", { max: limit / (1024 * 1024) }));
        return;
      }
    }

    submitRef.current = true;
    setSending(true);
    const latest = flushEditorContent();
    // The send stays with the source on screen now, whatever is shown when its later steps run.
    const pin = pinMailTransport();
    const source = pinMailApi(api, pin);
    const giveBack = handOff();
    let handled = false;
    try {
    // An autosave still creating the draft must finish first, or its id is missed and the
    // draft outlives the send (F10).
    await draft.whenSaved();
    const request: ComposeEmailRequest = {
      account_id: effectiveAccountId,
      to: toAddresses,
      cc: cc ? recipients.parseRecipients(cc) : undefined,
      bcc: bcc ? recipients.parseRecipients(bcc) : undefined,
      subject,
      body_text: latest.body,
      body_html: latest.bodyHtml,
      attachments: attach.attachments.length > 0 ? attach.attachments : undefined,
      read_receipt: security.requestReadReceipt ? true : undefined,
      in_reply_to: initialInReplyTo ?? replyTo?.original_message_id ?? undefined,
      references: initialReferences ?? replyTo?.original_references ?? replyTo?.original_message_id ?? undefined,
    };

    let currentBody = latest.body;

    if (security.pgpEncrypt) {
      try {
        const allRecipients = [
          ...toAddresses,
          ...(cc ? recipients.parseRecipients(cc) : []),
          ...(bcc ? recipients.parseRecipients(bcc) : []),
        ];
        const encrypted = await source.encryptEmailPgp(effectiveAccountId, allRecipients, currentBody);
        currentBody = encrypted;
        request.body_text = currentBody;
        request.body_html = `<pre>${currentBody}</pre>`;

        if (attach.attachments.length > 0) {
          const encryptedAttachments: ComposeAttachment[] = [];
          for (const att of attach.attachments) {
            const plaintextBytes = base64ToUint8Array(att.data);
            const ciphertextBytes = await source.encryptAttachmentPgp(
              effectiveAccountId,
              allRecipients,
              Array.from(plaintextBytes),
            );
            encryptedAttachments.push({
              filename: `${att.filename}.pgp`,
              mime_type: "application/octet-stream",
              data: uint8ArrayToBase64(new Uint8Array(ciphertextBytes)),
            });
          }
          request.attachments = encryptedAttachments;
        }
      } catch (err) {
        const lead = t("compose.pgpEncryptionFailed");
        setSendError(mailPlainError(err, lead));
        toast("error", errorToastMessage(err, lead));
        return;
      }
    }

    if (security.smimeSign && !security.smimeEncrypt) {
      try {
        const signed = await source.signEmailSmime(effectiveAccountId, currentBody);
        currentBody = signed;
        request.body_text = currentBody;
        request.body_html = `<pre>${currentBody}</pre>`;
      } catch (err) {
        const lead = t("compose.smimeSigningFailed");
        setSendError(mailPlainError(err, lead));
        toast("error", errorToastMessage(err, lead));
        return;
      }
    }

    if (security.smimeEncrypt) {
      try {
        const encrypted = await source.encryptEmailSmime({
          account_id: effectiveAccountId,
          recipient_emails: [...request.to, ...(request.cc ?? []), ...(request.bcc ?? [])],
          recipient_certs_pem: [],
          body: currentBody,
          body_html: request.body_html,
          attachments: request.attachments,
          sign: security.smimeSign,
        });
        currentBody = encrypted;
        request.body_text = currentBody;
        request.body_html = undefined;
        request.attachments = undefined;
      } catch (err) {
        const lead = t("compose.smimeEncryptionFailed");
        setSendError(mailPlainError(err, lead));
        toast("error", errorToastMessage(err, lead));
        return;
      }
    }

    if (scheduledAt) {
      await source.scheduleSend({ ...request, scheduled_at: scheduledAt, ...pin(() => scheduleMode(scheduledAt, undoSendDelay ?? 0)) });
      handled = true;
      announceScheduleChanged();
      // The scheduled copy is now the source of truth; leaving the autosaved
      // draft behind lets it be sent a second time from Drafts.
      const scheduledDraftId = draft.draftIdRef.current;
      if (scheduledDraftId) {
        void discardDraft(source, scheduledDraftId).catch(() => {});
      }
      toast("success", t("compose.scheduled"));
      onClose();
      return;
    }

    if (onSendRequested) {
      const options = {
        draftId: draft.draftIdRef.current,
        composition: {
          accountId: effectiveAccountId,
          to,
          cc,
          bcc,
          subject,
          body: latest.body,
          bodyHtml: latest.bodyHtml,
          attachments: attach.attachments,
          draftId: draft.draftIdRef.current,
          replyTo,
          forwardFrom,
          forwardEmailUid,
          forwardFolderId,
          readReceipt: security.requestReadReceipt,
          pgpEncrypt: security.pgpEncrypt,
          smimeSign: security.smimeSign,
          smimeEncrypt: security.smimeEncrypt,
          inReplyTo: initialInReplyTo ?? replyTo?.original_message_id ?? undefined,
          references: initialReferences ?? replyTo?.original_references ?? replyTo?.original_message_id ?? undefined,
        },
      };
      await pin(() => onSendRequested(request, options));
      handled = true;
      // The shell owns delayed delivery; retain the draft until it can acknowledge success.
      onClose();
      return;
    }

    // Support undo send delay for popout
    if (isPopout && undoSendDelay && undoSendDelay > 0) {
      // The backend scheduler owns the delayed send (contract C5): closing the popout during
      // the undo window still delivers it, and Undo cancels the scheduled row.
      const scheduledId = await queueUndoableSend(source, request, undoSendDelay);
      handled = true;
      const sentDraftId = draft.draftIdRef.current;
      if (sentDraftId) {
        void discardDraft(source, sentDraftId).catch(() => {});
      }
      draft.draftIdRef.current = null;
      draft.setDraftId(null);
      // The queued message is frozen until Undo: nothing typed now would be in it.
      if (document.activeElement instanceof HTMLElement && composeRootRef.current?.contains(document.activeElement)) {
        document.activeElement.blur();
      }
      setPendingSend({ id: scheduledId, request });
      return;
    }

    handled = await performSend(request, source);
    } catch (error) {
      const lead = t("compose.failedToSchedule");
      setSendError(mailPlainError(error, lead));
      toast("error", errorToastMessage(error, lead));
    } finally {
      if (!handled) giveBack();
      submitRef.current = false;
      setSending(false);
    }
  }

  /** True once the message is sent or queued. */
  async function performSend(request: ComposeEmailRequest, source: typeof api): Promise<boolean> {
    try {
      setSending(true);
      setSendError(null);
      const receipt = await source.sendEmail(request);
      await draft.whenSaved();
      const sentDraftId = draft.draftIdRef.current;
      if (sentDraftId) {
        void discardDraft(source, sentDraftId).catch(() => {});
      }
      switch (receipt.status) {
        case "sent":
          toast("success", t("app.emailSent"));
          break;
        case "queued":
          toast("info", t("compose.queuedOffline"));
          break;
        case "uncertain":
          toast("warning", t("compose.deliveryUnconfirmed"));
          break;
      }
      void emitMailUpdated("", "send");
      onClose();
      return true;
    } catch (err) {
      if (isMobile() && !navigator.onLine) {
        try {
          await source.queueEmail({
            account_id: request.account_id,
            to: request.to,
            cc: request.cc,
            bcc: request.bcc,
            subject: request.subject,
            body_text: request.body_text,
            body_html: request.body_html,
            attachments: request.attachments,
          });
          toast("info", t("compose.queuedOffline"));
          await draft.whenSaved();
          const queuedDraftId = draft.draftIdRef.current;
          if (queuedDraftId) {
            void discardDraft(source, queuedDraftId).catch(() => {});
          }
          onClose();
          return true;
        } catch {
          // Fall through to normal error
        }
      }
      const lead = t("compose.failedToSend");
      setSendError(mailPlainError(err, lead));
      toast("error", errorToastMessage(err, lead));
      return false;
    } finally {
      setSending(false);
    }
  }

  /** The undo window closed: the daemon delivers the scheduled row. */
  function handleUndoSendComplete() {
    if (!pendingSend) return;
    setPendingSend(null);
    void emitMailUpdated("", "send");
    onClose();
  }

  async function handleUndoPendingSend() {
    const pending = pendingSend;
    if (!pending) return;
    setPendingSend(null);
    try {
      const outcome = await undoQueuedSend(api, pending.id, pending.request.account_id);
      if (outcome === "tooLate") {
        toast("warning", t("app.undoTooLate"));
        onClose();
        return;
      }
      // The composition is still on screen; the next autosave writes a fresh draft.
      draft.isDirtyRef.current = true;
      toast("success", t("app.sendCancelled"));
    } catch (error) {
      toast("error", errorToastMessage(error, t("compose.failedToSend")));
    }
  }

  async function handleSaveDraft() {
    if (attach.readingRef.current || submitRef.current || loadingAttachments || attachmentLoadError) return;
    if (!effectiveAccountId) {
      setSendError(t("compose.selectAccountDraft"));
      return;
    }
    if (security.pgpEncrypt || security.smimeEncrypt) {
      // A server draft is stored in plaintext; an encrypted message never gets one (F4).
      setSendError(t("compose.encryptedDraftNotSaved"));
      return;
    }
    const latest = flushEditorContent();
    const source = pinMailApi(api);
    const giveBack = handOff();
    try {
      setSending(true);
      setSendError(null);
      const request: ComposeEmailRequest = {
        account_id: effectiveAccountId,
        to: recipients.parseRecipients(to),
        cc: cc ? recipients.parseRecipients(cc) : undefined,
        bcc: bcc ? recipients.parseRecipients(bcc) : undefined,
        subject,
        body_text: latest.body,
        body_html: latest.bodyHtml,
        attachments: attach.attachments.length > 0 ? attach.attachments : undefined,
        read_receipt: security.requestReadReceipt ? true : undefined,
        in_reply_to: initialInReplyTo ?? replyTo?.original_message_id ?? undefined,
        references: initialReferences ?? replyTo?.original_references ?? replyTo?.original_message_id ?? undefined,
      };
      await draft.whenSaved();
      const existingDraftId = draft.draftIdRef.current;
      if (existingDraftId) {
        await source.updateDraft(existingDraftId, request);
      } else {
        await source.saveDraft(request);
      }
      toast("success", t("compose.savedToDrafts"));
      onClose();
    } catch (err) {
      const lead = t("compose.failedToSaveDraft");
      giveBack();
      setSendError(mailPlainError(err, lead));
      toast("error", errorToastMessage(err, lead));
    } finally {
      setSending(false);
    }
  }

  async function handleDiscard() {
    if (submitRef.current) return;
    if (!draft.isDirtyRef.current) {
      onClose();
      return;
    }
    const source = pinMailApi(api);
    const confirmed = await confirm({
      title: t("compose.discardDraft"),
      // Discarding also deletes the copy autosave already put in Drafts.
      message: draft.draftIdRef.current ? t("compose.discardSavedWarning") : t("compose.discardWarning"),
      confirmLabel: t("compose.discard"),
      danger: true,
    });
    if (confirmed) {
      await draft.whenSaved();
      const discardedDraftId = draft.draftIdRef.current;
      if (discardedDraftId) {
        void discardDraft(source, discardedDraftId).catch(() => {});
      }
      onClose();
    }
  }

  /**
   * Escape is "put this away", not "throw it away": an untouched form just closes, an edited one
   * is saved as a draft and closes. Discarding stays an explicit action with its confirmation.
   */
  async function handleEscapeClose() {
    if (submitRef.current || sending) return;
    const latest = flushEditorContent();
    if (latest.flushed) {
      draft.isDirtyRef.current = true;
    }
    // During the undo window the backend owns the queued send; closing leaves it to deliver.
    if (pendingSend || !draft.isDirtyRef.current) {
      onClose();
      return;
    }
    // An encrypted message is never stored as a draft, so closing it means discarding it.
    if (encrypting) {
      await handleDiscard();
      return;
    }
    await handleSaveDraft();
  }

  async function handleScheduleSend(scheduledAt: string) {
    await handleSend(scheduledAt);
  }

  const CcBccIcon = showCcBcc ? ChevronUp : ChevronDown;
  const encrypting = Boolean(security.pgpEncrypt || security.smimeEncrypt);
  const sendBlockedReason = !effectiveAccountId
    ? t("compose.selectAccountRequired")
    : attach.isReading || loadingAttachments
      ? t("compose.loadingAttachments")
      : null;
  const frozen = !!pendingSend;
  const blockFrozenInput = (e: React.SyntheticEvent) => {
    if (frozen) e.preventDefault();
  };
  const dragHandlers = frozen || sending
    ? {}
    : {
        onDragEnter: attach.handleDragEnter,
        onDragOver: attach.handleDragOver,
        onDragLeave: attach.handleDragLeave,
        onDrop: attach.handleDrop,
      };

  function handleFileSelected(e: React.ChangeEvent<HTMLInputElement>) {
    const files = e.target.files;
    if (!files || files.length === 0) return;
    void attach.handleFileSelected(files);
  }

  return (
    <div
      ref={composeRootRef}
      {...dragHandlers}
      className={cn(
        "relative flex flex-1 flex-col overflow-hidden bg-background text-foreground",
        fullscreen && !isPopout && "h-full w-full",
        isPopout && "h-full w-full"
      )}
    >
      {attach.isDragActive && (
        <div className="pointer-events-none absolute inset-2 z-40 flex items-center justify-center gap-2 rounded-xl border-2 border-dashed border-primary/60 bg-background/90 text-sm font-medium text-primary">
          <Paperclip size={16} aria-hidden="true" />
          {t("compose.dropFilesHere")}
        </div>
      )}

      {/* Header */}
      <div className="flex shrink-0 items-center justify-between border-b border-border/60 px-5 py-3">
        <h2 id={titleId} className="text-base font-semibold text-foreground">
          {replyTo
            ? replyTo.reply_all
              ? t("compose.replyAll")
              : t("compose.reply")
            : forwardFrom
            ? t("compose.forward")
            : t("compose.newMessage")}
        </h2>
        <div className="flex items-center gap-1">
          {!isPopout && onToggleFullscreen && (
            <button
              onClick={onToggleFullscreen}
              className="mail-pressable flex h-8 w-8 items-center justify-center rounded-lg text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11 pointer-coarse:w-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              title={fullscreen ? t("compose.exitFullscreen") : t("compose.fullscreen")}
              aria-label={fullscreen ? t("compose.exitFullscreen") : t("compose.fullscreen")}
              aria-pressed={fullscreen}
              type="button"
            >
              {fullscreen ? <Minimize2 size={16} /> : <Maximize2 size={16} />}
            </button>
          )}
          <button
            type="button"
            onClick={() => void handleEscapeClose()}
            disabled={sending}
            className={cn(
              "mail-pressable flex h-8 w-8 items-center justify-center rounded-lg text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11 pointer-coarse:w-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
              mobile && "h-11 w-11",
            )}
            aria-label={t("common.close")}
            title={t("common.close")}
          >
            <X size={18} />
          </button>
        </div>
      </div>

      {/* Main Compose Area */}
      <div
        className={cn("flex-1 overflow-y-auto px-5 py-3 space-y-3", frozen && "pointer-events-none select-none opacity-60")}
        aria-disabled={frozen || undefined}
        onKeyDownCapture={(e) => { if (frozen && e.key !== "Tab" && e.key !== "Escape") e.preventDefault(); }}
        onPasteCapture={blockFrozenInput}
        onDropCapture={blockFrozenInput}
        style={{
          paddingBottom: mobile && keyboardVisible ? `${keyboardHeight + 16}px` : "16px",
        }}
      >
        {attachmentLoadError && (
          <div className="flex flex-wrap items-center gap-2 rounded-xl border border-destructive/30 bg-destructive/10 px-3.5 py-3 text-xs leading-5 text-destructive animate-fade-in">
            <ErrorNote error={attachmentLoadError} className="min-w-0 flex-1 text-xs leading-5" />
            <button
              type="button"
              onClick={() => setAttachmentLoadAttempt((n) => n + 1)}
              className="rounded-md px-2 py-1 font-medium hover:bg-destructive/10 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              {t("common.retry")}
            </button>
            <button
              type="button"
              onClick={() => setAttachmentLoadError(null)}
              className="rounded-md px-2 py-1 font-medium hover:bg-destructive/10 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              {t("compose.sendWithoutAttachments")}
            </button>
          </div>
        )}
        {loadingAttachments && <div role="status" className="text-xs text-muted-foreground">{t("compose.loadingAttachments")}</div>}
        {sendError && (
          <div
            id={sendErrorId}
            className="rounded-xl border border-destructive/30 bg-destructive/10 px-3.5 py-3 text-xs leading-5 text-destructive animate-fade-in"
          >
            <ErrorNote error={sendError} className="text-xs leading-5" />
          </div>
        )}



        {/* Sender Account Selector */}
        {(!accountId && !sourceAccountId && accounts.length > 1) ? (
          <div className="flex min-h-10 items-center gap-2 border-b border-border/60 pb-2 transition-colors focus-within:border-primary/50">
            <label htmlFor={fromInputId} className="w-[4.5rem] shrink-0 whitespace-nowrap text-xs font-medium text-muted-foreground">
              {t("compose.from")}
            </label>
            <select
              id={fromInputId}
              value={selectedAccountId}
              onChange={(e) => setSelectedAccountId(e.target.value)}
              className="h-8 flex-1 cursor-pointer bg-transparent text-sm text-foreground focus:outline-none"
            >
              <option value="" disabled>
                {t("compose.selectAccount")}
              </option>
              {accounts.map((acc) => (
                <option key={acc.id} value={acc.id} className="bg-background text-foreground">
                  {acc.display_name ? `${acc.display_name} (${acc.email})` : acc.email}
                </option>
              ))}
            </select>
          </div>
        ) : (
          accounts.length > 0 && (
            <div className="flex min-h-10 items-center gap-2 border-b border-border/60 pb-2 text-sm text-muted-foreground">
              <span className="w-[4.5rem] shrink-0 whitespace-nowrap text-xs font-medium">{t("compose.from")}</span>
              <span className="flex-1 truncate">
                {(() => {
                  const acc = accounts.find((a) => a.id === effectiveAccountId);
                  return acc
                    ? acc.display_name
                      ? `${acc.display_name} (${acc.email})`
                      : acc.email
                    : accountEmail || "";
                })()}
              </span>
            </div>
          )
        )}

        {/* Recipients (To) */}
        <div className="flex items-start gap-2 border-b border-border/60 pb-2 transition-colors focus-within:border-primary/50">
          <label htmlFor={toInputId} className="w-[4.5rem] shrink-0 whitespace-nowrap pt-2 text-xs font-medium text-muted-foreground">
            {t("compose.to")}
          </label>
          <div className="flex-1 min-w-0">
            <ContactAutocomplete
              id={toInputId}
              value={to}
              onChange={setTo}
              onPendingChange={setPendingTo}
              placeholder={t("compose.toPlaceholder")}
              accountId={effectiveAccountId}
              autoFocus={!replyTo}
            />
          </div>
          <button
            onClick={() => setShowCcBcc(!showCcBcc)}
            className="mail-pressable flex h-8 w-8 items-center justify-center rounded-lg text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11 pointer-coarse:w-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring mt-1 shrink-0"
            aria-label={t("compose.toggleCcBcc")}
            aria-expanded={showCcBcc}
          >
            <CcBccIcon size={16} />
          </button>
        </div>

        {/* CC / BCC fields */}
        {showCcBcc && (
          <div className="space-y-3 border-b border-border/60 pb-3 animate-slide-down">
            <div className="flex items-start gap-2">
              <label htmlFor={ccInputId} className="w-[4.5rem] shrink-0 whitespace-nowrap pt-2 text-xs font-medium text-muted-foreground">
                {t("compose.cc")}
              </label>
              <div className="flex-1 min-w-0">
                <ContactAutocomplete
                  id={ccInputId}
                  value={cc}
                  onChange={setCc}
                  onPendingChange={setPendingCc}
                  placeholder={t("compose.ccPlaceholder")}
                  accountId={effectiveAccountId}
                />
              </div>
            </div>
            <div className="flex items-start gap-2">
              <label htmlFor={bccInputId} className="w-[4.5rem] shrink-0 whitespace-nowrap pt-2 text-xs font-medium text-muted-foreground">
                {t("compose.bcc")}
              </label>
              <div className="flex-1 min-w-0">
                <ContactAutocomplete
                  id={bccInputId}
                  value={bcc}
                  onChange={setBcc}
                  onPendingChange={setPendingBcc}
                  placeholder={t("compose.bccPlaceholder")}
                  accountId={effectiveAccountId}
                />
              </div>
            </div>
          </div>
        )}

        {/* Subject */}
        <div className="flex min-h-10 items-center gap-2 border-b border-border/60 pb-2 transition-colors focus-within:border-primary/50">
          <label htmlFor={subjectInputId} className="w-[4.5rem] shrink-0 whitespace-nowrap text-xs font-medium text-muted-foreground">
            {t("compose.subjectLabel")}
          </label>
          <input
            id={subjectInputId}
            type="text"
            value={subject}
            onChange={(e) => {
              userHasTypedRef.current = true;
              setSubject(e.target.value);
            }}
            placeholder={t("compose.subject")}
            className="h-8 flex-1 bg-transparent text-[15px] font-medium text-foreground placeholder:font-normal placeholder:text-muted-foreground focus:outline-none"
          />
        </div>

        {/* Rich/Plain Text Editor */}
        <div className="flex-1 min-h-[250px] flex flex-col">
          {editorMode === "rich" ? (
            <RichTextEditor
              ref={richTextRef}
              content={bodyHtml}
              onChange={(html, text) => {
                userHasTypedRef.current = true;
                setBody(text);
                setBodyHtml(html);
              }}
              flushRef={editorFlushRef}
              onPendingEdit={() => {
                userHasTypedRef.current = true;
                draft.isDirtyRef.current = true;
              }}
              placeholder={t("compose.writeMessage")}
              ariaLabel={t("compose.richTextEditor")}
              autoFocus={!!replyTo}
            />
          ) : (
            <textarea
              id={messageInputId}
              value={body}
              onChange={(e) => {
                userHasTypedRef.current = true;
                setBody(e.target.value);
                setBodyHtml(plainTextToHtml(e.target.value));
              }}
              placeholder={t("compose.writeMessage")}
              aria-label={t("compose.messageBody")}
              autoFocus={!!replyTo}
              className="w-full flex-1 resize-none bg-transparent px-1 py-4 text-[15px] leading-7 text-foreground focus:outline-none placeholder:text-muted-foreground"
            />
          )}
        </div>

        {/* Attachments Section */}
        {attach.attachments.length > 0 && (
          <div className="border-t border-border/60 pt-3">
            <h3 id={attachmentsHeadingId} className="text-xs font-semibold text-muted-foreground mb-2">
              {t("compose.attachments")} ({attach.attachments.length})
            </h3>
            <div className="flex flex-wrap gap-2" role="list" aria-labelledby={attachmentsHeadingId}>
              {attach.attachments.map((file, idx) => (
                <div
                  key={idx}
                  role="listitem"
                  title={file.filename}
                  className={cn(
                    "flex h-8 max-w-full min-w-0 pointer-coarse:h-11 pointer-coarse:pr-0 items-center gap-2 rounded-lg border border-border bg-card/50 pl-3 pr-1 text-xs text-foreground animate-scale-in",
                    mobile && "h-11 pr-0",
                  )}
                >
                  <Paperclip size={12} className="shrink-0 text-muted-foreground" aria-hidden="true" />
                  <span className="min-w-0 max-w-[200px] truncate">{file.filename}</span>
                  <span className="shrink-0 tabular-nums text-muted-foreground">{formatFileSize(base64ByteLength(file.data))}</span>
                  <button
                    type="button"
                    onClick={() => attach.removeAttachment(idx)}
                    className={cn(
                      "mail-pressable flex h-6 w-6 shrink-0 pointer-coarse:h-11 pointer-coarse:w-11 items-center justify-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
                      mobile && "h-11 w-11",
                    )}
                    title={t("compose.removeAttachment", { filename: file.filename })}
                    aria-label={t("compose.removeAttachment", { filename: file.filename })}
                  >
                    <X size={12} />
                  </button>
                </div>
              ))}
            </div>
          </div>
        )}
      </div>

      {/* Footer / Controls */}
      <div className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-t border-border/60 bg-card/65 px-5 py-3 backdrop-blur-xl">
        <div className="flex flex-wrap items-center gap-1">
          {/* Send Buttons */}
          <button
            onClick={() => void handleSend()}
            disabled={sending || frozen || attach.isReading || !effectiveAccountId || loadingAttachments || !!attachmentLoadError}
            title={sendBlockedReason ?? undefined}
            aria-describedby={sendBlockedReason ? composeStatusId : undefined}
            className="mail-pressable flex h-10 items-center gap-1.5 rounded-lg bg-primary px-5 pointer-coarse:h-11 text-sm font-semibold text-primary-foreground shadow-sm hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary focus-visible:ring-offset-2 disabled:opacity-50"
          >
            {sending ? <Loader2 size={14} className="animate-spin" /> : null}
            {t("compose.send")}
          </button>

          <div
            id={composeStatusId}
            className="ml-1 flex min-w-[7rem] items-center gap-1.5 text-xs tabular-nums text-muted-foreground"
            aria-live="polite"
            title={!sendBlockedReason && encrypting ? t("compose.encryptedDraftNotSaved") : undefined}
          >
            {(attach.isReading || loadingAttachments) && <Loader2 size={12} className="animate-spin" aria-hidden="true" />}
            {sendBlockedReason
              ?? (encrypting
                ? t("compose.encryptedNoDraft")
                : draft.draftSavedAt
                  ? t("compose.savedAt", { time: draft.draftSavedAt })
                  : autoSaveDrafts
                    ? t("compose.draftAutosaves")
                    : t("compose.notSaved"))}
          </div>

          <button
            onClick={() => void handleSaveDraft()}
            disabled={sending || frozen || encrypting || attach.isReading || !effectiveAccountId}
            title={encrypting ? t("compose.encryptedDraftNotSaved") : undefined}
            className="mail-pressable flex h-10 items-center rounded-lg px-3 text-sm font-medium text-muted-foreground pointer-coarse:h-11 hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary disabled:opacity-50"
          >
            {t("compose.saveDraft")}
          </button>

          <button
            onClick={() => setShowSchedule(!showSchedule)}
            disabled={sending || frozen || attach.isReading || !effectiveAccountId || loadingAttachments || !!attachmentLoadError}
            className="mail-pressable flex h-10 items-center gap-1.5 rounded-lg px-3 text-muted-foreground pointer-coarse:h-11 pointer-coarse:min-w-11 hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-50"
            aria-label={t("compose.schedule")}
            title={t("compose.schedule")}
          >
            <Clock size={16} />
            <span className="hidden text-xs sm:inline">{t("compose.schedule")}</span>
          </button>

          {/* Attach Button */}
          <button
            onClick={() => fileInputRef.current?.click()}
            disabled={sending || frozen}
            className="mail-pressable flex h-10 w-10 items-center justify-center rounded-lg text-muted-foreground pointer-coarse:h-11 pointer-coarse:w-11 hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            title={t("compose.attachFiles")}
            aria-label={t("compose.attachFiles")}
          >
            <Paperclip size={16} />
          </button>
          <input
            ref={fileInputRef}
            type="file"
            multiple
            onChange={handleFileSelected}
            className="hidden"
          />

          {/* An image-only input opens the phone's photo picker instead of the file browser. */}
          {mobile && (
            <>
              <button
                type="button"
                onClick={() => photoInputRef.current?.click()}
                disabled={sending || frozen}
                className="mail-pressable flex h-10 w-10 items-center justify-center rounded-lg text-muted-foreground pointer-coarse:h-11 pointer-coarse:w-11 hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                title={t("compose.attachPhotos")}
                aria-label={t("compose.attachPhotos")}
              >
                <ImageIcon size={16} />
              </button>
              <input
                ref={photoInputRef}
                type="file"
                accept="image/*,video/*"
                multiple
                onChange={handleFileSelected}
                className="hidden"
                data-testid="compose-photo-input"
              />
            </>
          )}

          {/* Template Picker */}
          {templates.length > 0 && (
            <div className="relative" ref={templatePickerRef}>
              <button
                ref={templateTriggerRef}
                type="button"
                onClick={() => setShowTemplatePicker(!showTemplatePicker)}
                disabled={sending || frozen}
                className={cn(
                  "mail-pressable flex h-10 w-10 items-center justify-center rounded-lg text-muted-foreground pointer-coarse:h-11 pointer-coarse:w-11 hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
                  mobile && "h-11 w-11",
                )}
                title={t("compose.insertTemplate")}
                aria-label={t("compose.insertTemplate")}
                aria-haspopup="menu"
                aria-expanded={showTemplatePicker}
                aria-controls={showTemplatePicker ? templateMenuId : undefined}
              >
                <FileText size={16} />
              </button>
              {showTemplatePicker && (
                <div
                  id={templateMenuId}
                  role="menu"
                  aria-label={t("compose.insertTemplate")}
                  onKeyDown={handleTemplateMenuKeyDown}
                  className="absolute bottom-full left-0 z-50 mb-2 w-56 max-h-56 overflow-y-auto rounded-xl border border-border bg-popover p-1 shadow-xl animate-scale-in"
                >
                  {templates.map((tpl) => (
                    <button
                      key={tpl.id}
                      type="button"
                      role="menuitem"
                      tabIndex={-1}
                      onClick={() => void handleApplyTemplate(tpl)}
                      className={cn(
                        "flex h-8 w-full items-center truncate rounded-md px-2.5 text-left text-xs text-foreground transition-colors hover:bg-surface-hover focus:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring pointer-coarse:h-11 pointer-coarse:text-sm",
                        mobile && "h-11 text-sm",
                      )}
                    >
                      {tpl.name}
                    </button>
                  ))}
                </div>
              )}
            </div>
          )}

          {/* Tone Adjuster */}
          <ToneAdjustButton
            body={body}
            bodyHtml={bodyHtml}
            splitBody={splitBodyForTone}
            setBody={setBody}
            setBodyHtml={setBodyHtml}
            plainTextToHtml={plainTextToHtml}
          />

          {/* Signatures Selector */}
          {signatures.length > 0 && (
            <select
              value={selectedSignatureId}
              onChange={(e) => handleSignatureChange(e.target.value)}
              disabled={frozen}
              className={cn(
                "h-8 cursor-pointer rounded-lg border border-border/40 bg-transparent px-2 text-xs text-muted-foreground transition-colors hover:border-border hover:text-foreground focus:outline-none focus-visible:ring-2 focus-visible:ring-ring pointer-coarse:h-11",
                mobile && "h-11",
              )}
              title={t("compose.selectSignature")}
              aria-label={t("compose.selectSignature")}
            >
              <option value="" className="bg-background text-foreground">
                {t("compose.noSignature")}
              </option>
              {signatures.map((sig) => (
                <option key={sig.id} value={sig.id} className="bg-background text-foreground">
                  {sig.name}
                </option>
              ))}
            </select>
          )}

          {/* HTML Toggle */}
          <Tooltip>
            <TooltipTrigger asChild>
              <button
                type="button"
                onClick={() => void handleEditorModeToggle()}
                className="mail-pressable flex h-10 items-center gap-1.5 rounded-lg px-3 text-sm text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              >
                {editorMode === "rich" ? <FileText size={14} /> : <Code size={14} />}
                {editorMode === "rich" ? t("compose.plainText") : t("compose.richText")}
              </button>
            </TooltipTrigger>
            <TooltipContent>
              {editorMode === "rich" ? t("compose.switchToPlainText") : t("compose.switchToRichText")}
            </TooltipContent>
          </Tooltip>
        </div>

        {/* Security Controls: a narrow pane wraps them onto their own lines instead of clipping. */}
        <div className="flex min-w-0 flex-wrap items-center gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
          <Tooltip>
            <TooltipTrigger asChild>
              <label className="flex min-h-8 items-center gap-1.5 text-xs text-muted-foreground cursor-pointer select-none pointer-coarse:min-h-11">
                <input
                  type="checkbox"
                  checked={security.requestReadReceipt}
                  onChange={(e) => security.setRequestReadReceipt(e.target.checked)}
                  className="rounded border-border bg-card text-primary focus:ring-primary h-3.5 w-3.5"
                />
                {t("compose.readReceipt")}
              </label>
            </TooltipTrigger>
            <TooltipContent>{t("compose.readReceiptTooltip")}</TooltipContent>
          </Tooltip>

          <Tooltip>
            <TooltipTrigger asChild>
              <button
                type="button"
                onClick={() => security.togglePgpEncrypt(!security.pgpEncrypt)}
                aria-pressed={security.pgpEncrypt}
                className={cn(
                  "mail-pressable flex h-8 items-center gap-1.5 rounded-lg px-3 text-xs pointer-coarse:h-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary",
                  security.pgpEncrypt
                    ? "bg-primary/10 text-primary"
                    : "text-muted-foreground hover:bg-surface-hover hover:text-foreground"
                )}
              >
                <Lock size={14} />
                {t("compose.pgp")}
              </button>
            </TooltipTrigger>
            <TooltipContent>{t("compose.pgpTooltip")}</TooltipContent>
          </Tooltip>

          <Tooltip>
            <TooltipTrigger asChild>
              <button
                type="button"
                onClick={() => security.toggleSmimeSign(!security.smimeSign)}
                aria-pressed={security.smimeSign}
                className={cn(
                  "mail-pressable flex h-8 items-center gap-1.5 rounded-lg px-3 text-xs pointer-coarse:h-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary",
                  security.smimeSign
                    ? "bg-primary/10 text-primary"
                    : "text-muted-foreground hover:bg-surface-hover hover:text-foreground"
                )}
              >
                <Shield size={14} />
                {t("compose.smimeSign")}
              </button>
            </TooltipTrigger>
            <TooltipContent>{t("compose.smimeSignTooltip")}</TooltipContent>
          </Tooltip>

          <Tooltip>
            <TooltipTrigger asChild>
              <button
                type="button"
                onClick={() => security.toggleSmimeEncrypt(!security.smimeEncrypt)}
                aria-pressed={security.smimeEncrypt}
                className={cn(
                  "mail-pressable flex h-8 items-center gap-1.5 rounded-lg px-3 text-xs pointer-coarse:h-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary",
                  security.smimeEncrypt
                    ? "bg-primary/10 text-primary"
                    : "text-muted-foreground hover:bg-surface-hover hover:text-foreground"
                )}
              >
                <Lock size={14} />
                {t("compose.smimeEncrypt")}
              </button>
            </TooltipTrigger>
            <TooltipContent>{t("compose.smimeEncryptTooltip")}</TooltipContent>
          </Tooltip>

        </div>

          {/* Discard is destructive, so it stands apart from the security toggles. */}
          <span aria-hidden="true" className="mx-1 h-6 w-px bg-border/60" />
          <button
            type="button"
            onClick={() => void handleDiscard()}
            disabled={sending || frozen}
            className={cn(
              "mail-pressable flex h-10 items-center gap-1.5 rounded-lg px-3 text-sm text-muted-foreground hover:bg-destructive/10 hover:text-destructive pointer-coarse:h-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary disabled:opacity-50",
              mobile && "h-11",
            )}
          >
            <Trash2 size={14} aria-hidden="true" />
            {t("compose.discard")}
          </button>
        </div>
      </div>

      {showSchedule && (
        <SchedulePicker
          isOpen={showSchedule}
          onSchedule={handleScheduleSend}
          notice={phoneScheduleNotice(t)}
          onClose={() => setShowSchedule(false)}
        />
      )}

      {pendingSend && (
        <UndoSendToast
          delaySeconds={undoSendDelay ?? 5}
          onUndo={() => void handleUndoPendingSend()}
          onComplete={handleUndoSendComplete}
        />
      )}
    </div>
  );
}
