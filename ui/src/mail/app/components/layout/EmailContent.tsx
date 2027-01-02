import { useEffect, useMemo, useRef, useState } from "react";
import { getMailItem, MAIL_HTML_TRANSLATION_HINT_STORAGE_KEY, MAIL_TRANSLATION_CONFIG_STORAGE_KEY } from "@/lib/storageKeys";
import {
  Reply,
  ReplyAll,
  Sparkles,
  Tag,
  Loader2,
  ChevronDown,
  ChevronUp,
  ArrowLeft,
  Shield,
  ShieldCheck,
  ShieldAlert,
  Lock,
  Unlock,
  FileText,
  Image as ImageIcon,
  Maximize2,
  LogIn,
  X,
} from "lucide-react";
import { EmptyState } from "../common/EmptyState";
import { DelegateEmailDialog } from "../common/DelegateEmailDialog";
import { CalendarInviteCard, hasCalendarInviteContent } from "../calendar/CalendarInviteCard";
import { EmailBodyView } from "./EmailBodyView";
import { EmailNote } from "../email/EmailNote";
import { ConversationThread } from "./ConversationThread";
import { AIActionsMenu } from "../email/AIActionsMenu";
import { TranslationStatusBar } from "../email/TranslationStatusBar";
import { EmailActionsToolbar } from "../email/EmailActionsToolbar";
import * as api from "../../api";
import { MAIL_ERROR_CODES, mailPlainError } from "../../mail_errors";
import type { EmailDetail, EmailSummary, Label, ComposeEmailRequest, Attachment, Email, SendRequestedOptions } from "../../types";
import { errorToastMessage, useToast } from "../ui/Toast";
import { ErrorNote } from "../../../../components/ui/ErrorNote";
import type { PlainError } from "../../../../lib/userFacingError";
import { Avatar } from "../ui/Avatar";
import { EmailDetailSkeleton } from "../ui/Skeleton";
import { formatRelativeDate } from "../ui/utils";
import {
  useTranslation,
  SUPPORTED_LANGUAGES,
  SUPPORTED_LANGUAGE_CODES,
  getTranslationTargetLang,
  saveTranslationTargetLang,
  type LanguageCode,
} from "../../hooks/useTranslation";
import { useClipboard } from "../../hooks/useClipboard";
import { AddressPopover } from "../email/AddressPopover";
import { Popover, PopoverContent, PopoverTrigger } from "../ui/popover";
import { formatHotkeyLabel } from "../../hooks/useHotkeys";
import { useIsMobile } from "../../utils/platform";
import { cn } from "../../lib/utils";
import { parseAddressList } from "../../utils/addresses";
import { useTranslation as useI18nTranslation } from "react-i18next";
import i18next from "i18next";
import { usePopoutWindow } from "../../hooks/usePopoutWindow";
import { isMobileCompanion } from "../../../../lib/clientRuntime";
import { useEmailSecurity } from "../../hooks/useEmailSecurity";
import { useQuickReply } from "../../hooks/useQuickReply";
import { UNDO_WINDOW_MS } from "../../hooks/useDeferredCommits";
import { detectLanguage, isPotentialIdnHomograph } from "../../utils/languageDetect";
import { sanitizeEmailHtml } from "../../utils/sanitizeHtml";
import { blockExternalResources } from "../../utils/trackerBlocker";
import { mailIntlLocale } from "../ui/utils";
import { getMailTransport } from "../../../shellTransport";

interface AttachmentPreviewProps {
  attachment: Attachment;
  email: Email;
}

export function AttachmentPreview({ attachment, email }: AttachmentPreviewProps) {
  const { t } = useI18nTranslation();
  const isImage = attachment.mime_type.startsWith("image/");
  const isPdf = attachment.mime_type === "application/pdf";
  const [previewSrc, setPreviewSrc] = useState<string | null>(null);
  const [loadingPreview, setLoadingPreview] = useState(false);
  const [previewFailed, setPreviewFailed] = useState(false);

  useEffect(() => {
    setPreviewSrc(null);
    setLoadingPreview(false);
    setPreviewFailed(false);
  }, [attachment.id, email.id]);

  useEffect(() => {
    return () => {
      if (previewSrc && previewSrc.startsWith("blob:")) {
        URL.revokeObjectURL(previewSrc);
      }
    };
  }, [previewSrc]);

  if (isPdf) {
    return (
      <div className="mb-2 flex items-center justify-center rounded-lg bg-muted/30 p-4">
        <FileText size={32} className="text-destructive" />
      </div>
    );
  }

  if (!isImage) return null;

  const handleLoadPreview = async () => {
    if (loadingPreview || previewSrc) return;
    setLoadingPreview(true);
    setPreviewFailed(false);
    try {
      const transport = getMailTransport();
      if (transport.downloadAttachmentBlob) {
        const token = await api.downloadAttachment(
          email.account_id,
          email.uid,
          email.folder_id,
          attachment.part_id,
          attachment.filename ?? "image",
        );
        const blob = await transport.downloadAttachmentBlob(token);
        setPreviewSrc(URL.createObjectURL(blob));
        return;
      }
      const forwarded = await api.getForwardedAttachments(
        email.account_id,
        email.uid,
        email.folder_id,
      );
      const match = forwarded.find(
        (item) =>
          (attachment.filename && item.filename === attachment.filename) ||
          item.mime_type === attachment.mime_type,
      );
      if (match?.data) {
        const safeMime = /^image\/(png|jpe?g|gif|webp|avif|bmp)$/i.test(attachment.mime_type)
          ? attachment.mime_type
          : "image/png";
        setPreviewSrc(`data:${safeMime};base64,${match.data}`);
      } else {
        setPreviewFailed(true);
      }
    } catch {
      setPreviewFailed(true);
    } finally {
      setLoadingPreview(false);
    }
  };

  if (previewSrc) {
    return (
      <div className="mb-2 flex max-h-44 items-center justify-center overflow-hidden bg-muted/20 p-2">
        <img
          src={previewSrc}
          alt={attachment.filename ?? t("email.attachmentImageAlt")}
          className="max-h-40 max-w-full rounded object-contain"
        />
      </div>
    );
  }

  return (
    <div className="mb-2 flex h-[84px] items-center justify-center bg-muted/30 px-3">
      {previewFailed ? (
        <span className="text-xs text-muted-foreground">{t("email.inlinePreviewUnavailable")}</span>
      ) : (
        <button
          type="button"
          disabled={loadingPreview}
          onClick={() => void handleLoadPreview()}
          className="mail-pressable inline-flex items-center gap-1.5 rounded-md border border-border bg-background/80 px-2.5 py-1 text-xs font-medium text-foreground transition-colors hover:bg-surface-hover disabled:opacity-50"
        >
          {loadingPreview ? (
            <Loader2 size={13} className="animate-spin" />
          ) : (
            <ImageIcon size={13} className="text-primary" />
          )}
          <span>{t("email.loadImagePreview")}</span>
        </button>
      )}
    </div>
  );
}

const QWEN_HTML_HINT_KEY = MAIL_HTML_TRANSLATION_HINT_STORAGE_KEY;

function showQwenHtmlHintOnce(toast: (type: "info", message: string) => void): void {
  if (getMailItem(QWEN_HTML_HINT_KEY) === "true") return;
  toast("info", i18next.t("email.localTranslationHtmlHint"));
  localStorage.setItem(QWEN_HTML_HINT_KEY, "true");
}

export function generatePrintHtml(email: Email, bodyHtml: string | null): string {
  const safeHtml = (s: string | null) =>
    (s ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");

  const dateStr = new Date(email.date).toLocaleString(mailIntlLocale());
  const bodyContent = bodyHtml
    ? blockExternalResources(sanitizeEmailHtml(bodyHtml), {
        blockImages: true,
        blockTrackers: true,
      }).html
    : `<pre style="white-space:pre-wrap;font-family:inherit;">${safeHtml(email.body_text ?? email.snippet)}</pre>`;

  return `<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8" />
  <meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data: blob: cid:; style-src 'unsafe-inline'">
  <title>${safeHtml(email.subject)}</title>
  <style>
    * { box-sizing: border-box; }
    body {
      margin: 0; padding: 24px 32px;
      font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;
      font-size: 14px; line-height: 1.6; color: #1a1a1a;
      background: #fff;
    }
    .email-header { margin-bottom: 24px; border-bottom: 2px solid #e5e7eb; padding-bottom: 16px; }
    .email-subject { font-size: 20px; font-weight: 600; margin: 0 0 12px 0; color: #111; }
    .header-table { width: 100%; border-collapse: collapse; }
    .header-table td { padding: 3px 0; vertical-align: top; }
    .header-label { font-weight: 600; color: #555; width: 60px; padding-right: 12px; }
    .header-value { color: #333; }
    .email-body { margin-top: 16px; }
    .email-body img { max-width: 100%; height: auto; }
    .email-body a { color: #2563eb; }
    @media print {
      body { padding: 0; }
      @page { margin: 1.5cm; }
      .email-body { page-break-inside: auto; }
      p, li, tr { page-break-inside: avoid; }
    }
  </style>
</head>
<body>
  <div class="email-header">
    <h1 class="email-subject">${safeHtml(email.subject)}</h1>
    <table class="header-table">
      <tr><td class="header-label">${safeHtml(i18next.t("email.printFrom"))}</td><td class="header-value">${safeHtml(email.from_name ? `${email.from_name} <${email.from_address}>` : email.from_address)}</td></tr>
      <tr><td class="header-label">${safeHtml(i18next.t("email.printTo"))}</td><td class="header-value">${safeHtml(email.to_addresses)}</td></tr>
      ${email.cc_addresses ? `<tr><td class="header-label">${safeHtml(i18next.t("email.printCc"))}</td><td class="header-value">${safeHtml(email.cc_addresses)}</td></tr>` : ""}
      <tr><td class="header-label">${safeHtml(i18next.t("email.printDate"))}</td><td class="header-value">${safeHtml(dateStr)}</td></tr>
    </table>
  </div>
  <div class="email-body">${bodyContent}</div>
<!--maho-tt-pipeline-->
</html>`;
}

interface EmailContentProps {
  emailDetail: EmailDetail | null;
  loading?: boolean;
  onArchive?: (emailId: string) => void;
  onReply: (emailId: string) => void;
  onForward: (emailId: string) => void;
  onDelete: (emailId: string) => void;
  onToggleStar: (emailId: string) => void;
  onBack?: () => void;
  onDraftReply?: (emailId: string, draft: string) => void;
  onSelectEmail?: (emailId: string) => void;
  onPin?: (emailId: string) => void;
  onSnooze?: (emailId: string) => void;
  onReminder?: (emailId: string) => void;
  onSendRequested?: (request: ComposeEmailRequest, options?: SendRequestedOptions) => void | Promise<void>;
  onOpenAiSettings?: () => void;
  onComposeToRecipient?: (email: string) => void;
  accountEmail?: string;
  authRecoveryError?: {
    emailId: string;
    accountEmail?: string;
    message: string;
  } | null;
  onReconnectAccount?: () => void;
}

export function EmailContent({
  emailDetail,
  loading = false,
  onArchive,
  onReply,
  onForward,
  onDelete,
  onToggleStar,
  onBack,
  onDraftReply,
  onPin,
  onSnooze,
  onReminder,
  onSendRequested,
  onOpenAiSettings,
  onComposeToRecipient,
  accountEmail,
  authRecoveryError,
  onReconnectAccount,
}: EmailContentProps) {
  const { toast, toastAction } = useToast();
  const { t } = useI18nTranslation();
  const { copy } = useClipboard();
  const isMobile = useIsMobile();
  const { openReader, openCompose } = usePopoutWindow();
  const [summary, setSummary] = useState<string | null>(null);
  const [summaryOpen, setSummaryOpen] = useState(false);
  const [summaryLoading, setSummaryLoading] = useState(false);
  const [showOriginalBody, setShowOriginalBody] = useState(false);
  const [draftLoading, setDraftLoading] = useState(false);
  const [classifyLoading, setClassifyLoading] = useState(false);
  const [category, setCategory] = useState<string | null>(null);
  const [aiError, setAiError] = useState<PlainError | string | null>(null);
  const [threadEmails, setThreadEmails] = useState<EmailSummary[]>([]);
  const [emailLabels, setEmailLabels] = useState<Label[]>([]);
  const [allLabels, setAllLabels] = useState<Label[]>([]);
  const [showLabelPicker, setShowLabelPicker] = useState(false);
  const [labelSearch, setLabelSearch] = useState("");
  const filteredAvailableLabels = useMemo(() => {
    const attachedIds = new Set(emailLabels.map((el) => el.id));
    const needle = labelSearch.toLowerCase();
    return allLabels.filter(
      (l) => !attachedIds.has(l.id) && (!needle || l.name.toLowerCase().includes(needle)),
    );
  }, [allLabels, emailLabels, labelSearch]);
  const [isThreadMuted, setIsThreadMuted] = useState(false);
  // AI requests resolve after the user may have opened another email; only
  // apply results (and clear spinners) for the email that is still shown.
  const currentEmailIdRef = useRef<string | null>(emailDetail?.email?.id ?? null);
  currentEmailIdRef.current = emailDetail?.email?.id ?? null;
  const [showDelegateDialog, setShowDelegateDialog] = useState(false);
  const [mdnSending, setMdnSending] = useState(false);
  const [mdnDismissed, setMdnDismissed] = useState(false);

  const {
    isPgpEncrypted, isPgpSigned,
    pgpDecryptedText, pgpDecrypting, pgpDecryptError, pgpVerifyResult, pgpPassphrasePrompt,
    handlePgpDecrypt, handlePgpVerify,
    isSmimeEncrypted, isSmimeSigned,
    smimeDecryptedText, smimeDecrypting, smimeDecryptError, smimeVerifyResult,
    handleSmimeDecrypt, handleSmimeVerify,
    resetSecurity,
  } = useEmailSecurity({ emailDetail });

  const {
    quickReplyText, setQuickReplyText,
    quickReplyExpanded, setQuickReplyExpanded,
    quickReplyAll,
    quickReplySending,
    quickReplyRef,
    handleQuickReply,
    resetQuickReply,
  } = useQuickReply({ email: emailDetail?.email ?? null, emailDetail, accountEmail, onSendRequested, toast, t });

  const {
    translatedText,
    translatedHtml,
    isTranslating,
    isModelLoading,
    error: translateError,
    errorCode: translateErrorCode,
    fromLang,
    toLang,
    translate: doTranslate,
    translateHtml: doTranslateHtml,
    setFromLang,
    setToLang,
    clearTranslation,
    cleanup: cleanupTranslator,
    partialFailureCount,
  } = useTranslation();

  useEffect(() => {
    if (!translateError) return;
    // The status bar shows this one inline with a link to the AI settings.
    if (translateErrorCode === MAIL_ERROR_CODES.aiNotConfigured) return;
    toast("error", translateError);
    clearTranslation();
  }, [translateError, translateErrorCode, toast, clearTranslation]);

  useEffect(() => {
    let cancelled = false;

    if (emailDetail?.email?.message_id) {
      api
        .listThreadEmails(emailDetail.email.account_id, emailDetail.email.message_id)
        .then((emails) => {
          if (!cancelled) {
            setThreadEmails(emails);
          }
        })
        .catch((err) => {
          if (!cancelled) {
            setThreadEmails([]);
            toast("error", errorToastMessage(err, t("email.failedToLoadThread")));
          }
        });
    } else {
      setThreadEmails([]);
    }

    return () => {
      cancelled = true;
    };
  }, [emailDetail?.email?.id, emailDetail?.email?.account_id, emailDetail?.email?.message_id]);

  useEffect(() => {
    clearTranslation();
    setSummary(null);
    setSummaryOpen(false);
    setCategory(null);
    setAiError(null);
    setSummaryLoading(false);
    setDraftLoading(false);
    setClassifyLoading(false);
    setEmailLabels([]);
    setShowLabelPicker(false);
    resetQuickReply();
    setMdnDismissed(false);
    resetSecurity();
    setIsThreadMuted(false);
  }, [emailDetail?.email?.id, clearTranslation, resetQuickReply, resetSecurity]);

  useEffect(() => {
    if (!emailDetail) return;
    const text = emailDetail.email.body_text ?? emailDetail.email.snippet ?? "";
    const detected = detectLanguage(text, SUPPORTED_LANGUAGE_CODES);

    if (!detected) return;

    const configRaw = getMailItem(MAIL_TRANSLATION_CONFIG_STORAGE_KEY);
    if (!configRaw) return;
    try {
      const config = JSON.parse(configRaw) as { provider?: string; defaultTargetLang?: string; alwaysTranslateFrom?: string[] };
      if (config.provider === "skip") return;
      const target = getTranslationTargetLang();
      if (detected === target) return;
      if (config.alwaysTranslateFrom?.includes(detected)) {
        const bodyHtml = emailDetail.email.body_html;
        const htmlSize = bodyHtml ? bodyHtml.length : 0;

        if (bodyHtml && config.provider === "byok") {
          if (htmlSize <= 8 * 1024) {
            setFromLang(detected as Parameters<typeof setFromLang>[0]);
            setToLang(target);
            void doTranslateHtml(bodyHtml, detected, target);
          }
        } else {
          if (bodyHtml && config.provider === "local") {
            showQwenHtmlHintOnce(toast);
          }
          setFromLang(detected as Parameters<typeof setFromLang>[0]);
          setToLang(target);
          void doTranslate(text, detected, target);
        }
      }
    } catch { /* invalid config, ignore */ }
  }, [
    emailDetail?.email?.id,
    emailDetail?.email?.body_text,
    emailDetail?.email?.body_html,
    emailDetail?.email?.snippet,
    doTranslate,
    doTranslateHtml,
    setFromLang,
    setToLang,
    toast,
  ]);

  useEffect(() => {
    if (partialFailureCount > 0) {
      toast("info", t("email.partialTranslationFailure", { count: partialFailureCount }));
    }
  }, [partialFailureCount]);

  useEffect(() => {
    if (!emailDetail?.email?.id || !emailDetail?.email?.message_id) return;
    let cancelled = false;
    api.isThreadMuted(emailDetail.email.account_id, emailDetail.email.message_id).then((muted) => {
      if (!cancelled) setIsThreadMuted(muted);
    }).catch(() => undefined);
    return () => { cancelled = true; };
  }, [emailDetail?.email?.id, emailDetail?.email?.account_id, emailDetail?.email?.message_id]);

  const currentEmailId = emailDetail?.email?.id;
  const currentAccountId = emailDetail?.email?.account_id;

  useEffect(() => {
    if (!currentEmailId) return;
    let cancelled = false;

    api.listEmailLabels(currentEmailId).then((labels) => {
      if (!cancelled) setEmailLabels(labels);
    }).catch(() => undefined);

    return () => { cancelled = true; };
  }, [currentEmailId]);

  useEffect(() => {
    if (!currentAccountId) return;
    let cancelled = false;

    api.listLabels(currentAccountId).then((labels) => {
      if (!cancelled) setAllLabels(labels);
    }).catch(() => undefined);

    return () => { cancelled = true; };
  }, [currentAccountId]);

  useEffect(() => {
    return () => cleanupTranslator();
  }, [cleanupTranslator]);

  if (loading) {
    return (
      <div className="flex flex-1 flex-col bg-background animate-fade-in">
        <EmailDetailSkeleton />
      </div>
    );
  }

  if (!emailDetail) {
    if (authRecoveryError) {
      return (
        <div className="flex flex-1 items-center justify-center bg-background/95 px-8 animate-fade-in">
          <div role="alert" className="max-w-md rounded-3xl border border-status-warning-border/30 bg-status-warning-container px-10 py-9 text-center shadow-sm">
            <div className="mx-auto flex h-12 w-12 items-center justify-center rounded-2xl bg-status-warning-container text-status-warning-on">
              <LogIn size={22} />
            </div>
            <h2 className="mt-5 text-lg font-semibold text-foreground">{t("email.signInToContinue")}</h2>
            <p className="mt-2 text-sm leading-6 text-muted-foreground">
              {authRecoveryError.accountEmail
                ? t("email.reconnectToLoadAccount", { email: authRecoveryError.accountEmail })
                : t("email.reconnectToLoad")}
            </p>
            <button
              type="button"
              onClick={onReconnectAccount}
              className="mt-6 inline-flex items-center justify-center gap-2 rounded-xl bg-primary px-4 py-2 text-sm font-semibold text-primary-foreground shadow-sm transition-colors hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <LogIn size={16} />
              {t("email.signInAgain")}
            </button>
          </div>
        </div>
      );
    }

    return (
      <div className="flex flex-1 items-center justify-center bg-background/95 px-8 animate-fade-in">
        <div className="max-w-md rounded-3xl border border-border/50 bg-card/35 px-10 py-9 shadow-sm backdrop-blur-xl">
          <EmptyState
            title={t("email.selectToReadTitle")}
            description={t("email.selectToReadBody")}
          />
          <div className="mt-6 flex flex-wrap justify-center gap-2 text-xs text-muted-foreground">
            <span className="rounded-lg border border-border/60 bg-background/70 px-2.5 py-1.5"><kbd className="font-semibold text-foreground">J/K</kbd> {t("email.hintMove")}</span>
            <span className="rounded-lg border border-border/60 bg-background/70 px-2.5 py-1.5"><kbd className="font-semibold text-foreground">Enter</kbd> {t("email.hintOpen")}</span>
            <span className="rounded-lg border border-border/60 bg-background/70 px-2.5 py-1.5"><kbd className="font-semibold text-foreground">C</kbd> {t("email.hintCompose")}</span>
          </div>
        </div>
      </div>
    );
  }

  const { email } = emailDetail;
  const showMdnBanner = !!email.mdn_requested && !mdnDismissed;

  async function handleSendMdnReceipt() {
    try {
      setMdnSending(true);
      await api.sendMdnReceipt({ emailId: email.id, accountId: email.account_id });
      setMdnDismissed(true);
      toast("success", t("email.readReceiptSent"));
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.readReceiptFailed")));
    } finally {
      setMdnSending(false);
    }
  }

  async function handleSummarize() {
    if (!emailDetail) return;
    const emailId = emailDetail.email.id;
    const isCurrent = () => currentEmailIdRef.current === emailId;
    try {
      setSummaryLoading(true);
      setAiError(null);
      const result = await api.getEmailSummary(emailDetail.email.account_id, {
        email_ids: [emailId],
      });
      if (!isCurrent()) return;
      setSummary(result.summary);
      setSummaryOpen(true);
    } catch (err) {
      if (!isCurrent()) return;
      setAiError(mailPlainError(err, t("email.failedToSummarize")));
    } finally {
      if (isCurrent()) setSummaryLoading(false);
    }
  }

  async function handleDraftReply() {
    if (!emailDetail) return;
    const emailId = emailDetail.email.id;
    const isCurrent = () => currentEmailIdRef.current === emailId;
    try {
      setDraftLoading(true);
      setAiError(null);
      const response = await api.getReplyDraft(emailDetail.email.account_id, { email_id: emailId });
      if (!isCurrent()) return;
      if (onDraftReply) {
        onDraftReply(emailId, response.draft);
      } else {
        onReply(emailId);
      }
    } catch (err) {
      if (!isCurrent()) return;
      setAiError(mailPlainError(err, t("email.failedToDraftReply")));
    } finally {
      if (isCurrent()) setDraftLoading(false);
    }
  }

  async function handleClassify() {
    if (!emailDetail) return;
    const emailId = emailDetail.email.id;
    const isCurrent = () => currentEmailIdRef.current === emailId;

    try {
      setClassifyLoading(true);
      setAiError(null);
      const result = await api.classifyEmail(emailDetail.email.account_id, { email_id: emailId });
      if (!isCurrent()) return;
      setCategory(result.category);
    } catch (err) {
      if (!isCurrent()) return;
      setAiError(mailPlainError(err, t("email.failedToClassify")));
    } finally {
      if (isCurrent()) setClassifyLoading(false);
    }
  }

  function handleTranslate(target: LanguageCode = getTranslationTargetLang()) {
    const configRaw = getMailItem(MAIL_TRANSLATION_CONFIG_STORAGE_KEY);
    let provider = "byok";
    try {
      if (configRaw) {
        const config = JSON.parse(configRaw);
        provider = config.provider || "byok";
      }
    } catch { /* ignore */ }

    if (provider === "skip") {
      toast("error", t("email.translationDisabled"));
      return;
    }

    if (email.body_html) {
      if (provider === "local") {
        const text = email.body_text ?? email.snippet ?? "";
        if (!text.trim()) {
          toast("error", t("email.noTextToTranslate"));
          return;
        }
        setToLang(target);
        void doTranslate(text, undefined, target);

        showQwenHtmlHintOnce(toast);
      } else {
        setToLang(target);
        void doTranslateHtml(email.body_html, undefined, target);
      }
    } else {
      const text = email.body_text ?? email.snippet ?? "";
      if (!text.trim()) {
        toast("error", t("email.noTextToTranslate"));
        return;
      }
      setToLang(target);
      void doTranslate(text, undefined, target);
    }
  }

  function handleChangeTranslateTarget(code: string) {
    const target = code as LanguageCode;
    saveTranslationTargetLang(target);
    handleTranslate(target);
  }

  async function handleToggleLabel(labelId: string) {
    const attached = emailLabels.find((l) => l.id === labelId);
    try {
      if (attached) {
        await api.removeLabelFromEmail(email.id, labelId);
        setEmailLabels((prev) => prev.filter((l) => l.id !== labelId));
        const emailId = email.id;
        toastAction("success", t("email.labelRemoved", { name: attached.name }), {
          label: t("common.undo"),
          onClick: () => {
            api.addLabelToEmail(emailId, labelId).then(() => {
              if (currentEmailIdRef.current === emailId) {
                setEmailLabels((prev) => (prev.some((l) => l.id === labelId) ? prev : [...prev, attached]));
              }
            }).catch((err: unknown) => {
              toast("error", errorToastMessage(err, t("email.failedToUpdateLabel")));
            });
          },
        }, UNDO_WINDOW_MS);
      } else {
        await api.addLabelToEmail(email.id, labelId);
        const label = allLabels.find((l) => l.id === labelId);
        if (label) setEmailLabels((prev) => [...prev, label]);
      }
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.failedToUpdateLabel")));
    }
  }

  const categoryStyles: Record<string, string> = {
    important: "border-destructive/40 bg-destructive/10 text-destructive",
    general: "border-primary/40 bg-primary/10 text-primary",
    promotion: "border-status-warning-border/30 bg-status-warning-container text-status-warning-on",
    spam: "border-border/40 bg-muted-foreground/10 text-muted-foreground",
  };

  async function handleDelegate(toEmail: string, note: string) {
    try {
      await api.delegateEmail({
        emailId: email.id,
        accountId: email.account_id,
        delegateTo: toEmail,
        note,
      });
      setShowDelegateDialog(false);
      toast("success", t("email.delegateSuccess", { email: toEmail }));
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.delegateFailed")));
      // Let the dialog keep the typed recipient and note for a retry.
      throw err;
    }
  }

  async function handleToggleMute() {
    if (!email.message_id) return;
    try {
      if (isThreadMuted) {
        await api.unmuteThread(email.account_id, email.message_id);
        setIsThreadMuted(false);
        toast("success", t("mute.unmuted"));
      } else {
        await api.muteThread(email.account_id, email.message_id);
        setIsThreadMuted(true);
        toast("success", t("mute.muted"));
      }
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.failedToToggleMute")));
    }
  }

  return (
    <article aria-label={`${t("a11y.emailContent")}: ${email.subject}`} className="flex min-w-0 flex-1 flex-col bg-background animate-fade-in select-text">
      {onBack && (
        <button type="button" onClick={onBack} aria-label={t("email.backToList")} className="mail-narrow-only min-h-11 items-center gap-1 px-3 text-muted-foreground hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary">
          <ArrowLeft size={18} /> {t("email.back")}
        </button>
      )}
      <EmailActionsToolbar
        placement="top"
        onArchive={onArchive ? () => onArchive(email.id) : undefined}
        onReply={() => onReply(email.id)}
        onReplyWithAI={() => void handleDraftReply()}
        onForward={() => onForward(email.id)}
        onPrint={() => {
          const html = generatePrintHtml(email, email.body_html);
          const printWindow = window.open("", "_blank");
          if (printWindow) {
            printWindow.document.write(html);
            printWindow.document.close();
            printWindow.focus();
            printWindow.print();
          } else {
            toast("error", t("email.printBlocked"));
          }
        }}
        onDelete={() => onDelete(email.id)}
        onPin={onPin ? () => onPin(email.id) : undefined}
        onSnooze={onSnooze ? () => onSnooze(email.id) : undefined}
        onReminder={onReminder ? () => onReminder(email.id) : undefined}
        onDelegate={() => setShowDelegateDialog(true)}
        onToggleMute={() => void handleToggleMute()}
        onPopOut={isMobileCompanion() ? undefined : () => void openReader(email.id, email.subject)}
        onToggleStar={() => onToggleStar(email.id)}
        draftLoading={draftLoading}
        isThreadMuted={isThreadMuted}
        isStarred={email.is_starred}
      />
      {/* Header */}
      <div className="border-b border-border/60 px-6 pb-5 pt-6">
        <div className="flex items-start gap-4">
          <Avatar
            name={email.from_name ?? email.from_address}
            email={email.from_address}
            size="lg"
            className="mt-0.5 shrink-0"
          />
          <div className="min-w-0 flex-1">
            {/* The subject keeps at least 12rem; the translation bar and AI menu wrap below it when narrow. */}
            <div className="flex flex-wrap items-start gap-3">
              <div className="min-w-[min(12rem,100%)] flex-1">
                <h2 className="text-xl font-semibold leading-snug tracking-tight text-foreground [text-wrap:balance]">
                  <button
                    type="button"
                    onClick={() => {
                      const selection = window.getSelection();
                      if (selection && selection.toString().length > 0) {
                        return;
                      }
                      void copy(email.subject);
                    }}
                    className="block w-full text-left rounded-md -mx-1.5 px-1.5 py-0.5 pointer-coarse:min-h-11 transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary cursor-pointer"
                    aria-label={t("email.copySubject")}
                    title={t("email.copySubject")}
                  >
                    {email.subject}
                  </button>
                </h2>
                <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1">
                  <AddressPopover
                    address={email.from_address}
                    name={email.from_name}
                    accountId={email.account_id}
                    onCompose={onComposeToRecipient}
                  >
                    <button
                      type="button"
                      className="inline-flex items-center gap-2 rounded-md -mx-1.5 px-1.5 py-0.5 pointer-coarse:min-h-11 transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary cursor-pointer"
                      aria-label={t("email.senderOptionsFor", { name: email.from_name ?? email.from_address })}
                    >
                      <span className="font-medium text-foreground">
                        {email.from_name ?? email.from_address}
                      </span>
                      <span className="text-sm text-muted-foreground">
                        &lt;{email.from_address}&gt;
                      </span>
                    </button>
                  </AddressPopover>
                  {isPotentialIdnHomograph(email.from_address) && (
                    // A button with a popover, not a hover title, so touch and keyboard users can read why.
                    <Popover>
                      <PopoverTrigger asChild>
                        <button
                          type="button"
                          className={cn(
                            "inline-flex items-center gap-1 rounded-md border border-destructive/20 bg-destructive/10 px-2 text-xs font-medium text-destructive transition-colors hover:bg-destructive/15 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-destructive",
                            isMobile ? "min-h-11" : "h-6 pointer-coarse:min-h-11",
                          )}
                        >
                          <ShieldAlert className="h-3.5 w-3.5" />
                          {t("email.lookalikeSender")}
                        </button>
                      </PopoverTrigger>
                      <PopoverContent align="start" sideOffset={6} collisionPadding={8} className="w-72 max-w-[calc(100vw-1rem)] p-3 text-sm leading-relaxed text-foreground">
                        {t("email.lookalikeSenderDetail")}
                      </PopoverContent>
                    </Popover>
                  )}
                  <span className="text-xs text-muted-foreground">
                    {formatRelativeDate(email.date)}
                  </span>
                </div>
                <p className="mt-2 flex flex-wrap items-center gap-x-1 gap-y-1 pointer-coarse:gap-y-0 text-sm text-muted-foreground">
                  <span>{t("email.toLabel")}</span>
                  {parseAddressList(email.to_addresses).map((addr, idx, arr) => (
                    <span key={`to-${addr}`} className="inline-flex items-center">
                      <AddressPopover
                        address={addr}
                        accountId={email.account_id}
                        onCompose={onComposeToRecipient}
                      >
                        <button
                          type="button"
                          className="rounded-md -mx-1 px-1 pointer-coarse:min-h-11 transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary cursor-pointer"
                        >
                          {addr}
                        </button>
                      </AddressPopover>
                      {idx < arr.length - 1 ? <span>,</span> : null}
                    </span>
                  ))}
                  {parseAddressList(email.cc_addresses).length > 0 && (
                    <>
                      <span>·</span>
                      <span>{t("email.ccLabel")}</span>
                      {parseAddressList(email.cc_addresses).map((addr, idx, arr) => (
                        <span key={`cc-${addr}`} className="inline-flex items-center">
                          <AddressPopover
                            address={addr}
                            accountId={email.account_id}
                            onCompose={onComposeToRecipient}
                          >
                            <button
                              type="button"
                              className="rounded-md -mx-1 px-1 pointer-coarse:min-h-11 transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary cursor-pointer"
                            >
                              {addr}
                            </button>
                          </AddressPopover>
                          {idx < arr.length - 1 ? <span>,</span> : null}
                        </span>
                      ))}
                    </>
                  )}
                </p>
              </div>
              <div className="flex max-w-full flex-wrap items-center gap-2">
                {(translatedText || translatedHtml || translateError) && (
                  <TranslationStatusBar
                    fromLang={fromLang}
                    toLang={toLang}
                    onClose={() => {
                      clearTranslation();
                      setShowOriginalBody(false);
                    }}
                    error={translateError}
                    errorCode={translateErrorCode}
                    onOpenAiSettings={onOpenAiSettings}
                    languages={SUPPORTED_LANGUAGES}
                    onChangeToLang={handleChangeTranslateTarget}
                  />
                )}
                <AIActionsMenu
                  onSummarize={() => void handleSummarize()}
                  onDraftReply={() => void handleDraftReply()}
                  onClassify={() => void handleClassify()}
                  onTranslate={() => handleTranslate()}
                  summaryLoading={summaryLoading}
                  draftLoading={draftLoading}
                  classifyLoading={classifyLoading}
                  isTranslating={isTranslating}
                  isModelLoading={isModelLoading}
                  aiError={typeof aiError === "string" ? aiError : aiError?.text ?? null}
                />
              </div>
            </div>
          </div>
        </div>
      </div>

      {(emailLabels.length > 0 || allLabels.length > 0) && (
        <div className="flex flex-wrap items-center gap-2 border-b border-border px-6 py-2">
          {emailLabels.map((label) => (
            <span
              key={label.id}
              className={cn(
                "flex items-center gap-1.5 rounded-full border border-border pl-2.5 text-xs text-foreground",
                isMobile ? "min-h-11" : "h-7 pointer-coarse:min-h-11",
              )}
            >
              <span className="h-2 w-2 shrink-0 rounded-full" style={{ backgroundColor: label.color }} />
              {label.name}
              <button
                type="button"
                onClick={() => void handleToggleLabel(label.id)}
                className={cn(
                  "mail-pressable -ml-0.5 flex shrink-0 items-center justify-center rounded-full text-muted-foreground transition-colors hover:bg-destructive/10 hover:text-destructive focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
                  isMobile ? "h-11 w-11" : "mr-0.5 h-6 w-6 pointer-coarse:h-11 pointer-coarse:w-11",
                )}
                title={t("email.removeLabel")}
                aria-label={t("email.removeLabelNamed", { name: label.name })}
              >
                <X size={12} />
              </button>
            </span>
          ))}
          <div className="relative">
            <button
              type="button"
              onClick={() => {
                setShowLabelPicker(!showLabelPicker);
                if (!showLabelPicker) setLabelSearch("");
              }}
              className="mail-pressable pointer-coarse:min-h-11 flex h-7 items-center gap-1 rounded-full border border-dashed border-border px-2.5 text-xs text-muted-foreground hover:border-foreground/30 hover:bg-surface-hover hover:text-foreground"
            >
              <Tag size={10} />
              {t("email.addLabel")}
            </button>
            {showLabelPicker && (
              <>
                <button
                  type="button"
                  className="fixed inset-0 z-40 cursor-default"
                  aria-label={t("email.closeLabelPicker")}
                  onClick={() => { setShowLabelPicker(false); setLabelSearch(""); }}
                />
                <div
                  className="absolute left-0 top-full z-50 mt-1 min-w-[180px] rounded-xl border border-border bg-popover p-1 shadow-xl animate-scale-in"
                  onKeyDown={(e) => {
                    if (e.key === "Escape") {
                      e.stopPropagation();
                      setShowLabelPicker(false);
                      setLabelSearch("");
                    }
                  }}
                >
                  <div className="px-2 py-1.5">
                    <input
                      type="text"
                      autoFocus
                      aria-label={t("email.filterLabels")}
                      value={labelSearch}
                      onChange={(e) => setLabelSearch(e.target.value)}
                      placeholder={t("email.filterLabels")}
                      className="w-full rounded border border-border bg-background px-2 py-1 text-xs text-foreground placeholder:text-muted-foreground focus:border-ring focus:outline-none"
                    />
                  </div>
                  {filteredAvailableLabels.map((label) => (
                      <button
                        key={label.id}
                        type="button"
                        onClick={() => {
                          void handleToggleLabel(label.id);
                          setShowLabelPicker(false);
                          setLabelSearch("");
                        }}
                        className="flex pointer-coarse:min-h-11 h-8 w-full items-center gap-2 rounded-md px-2.5 text-left text-xs text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground"
                      >
                        <span className="h-2 w-2 rounded-full" style={{ backgroundColor: label.color }} />
                        {label.name}
                      </button>
                    ))}
                  {filteredAvailableLabels.length === 0 && (
                    <p className="px-3 py-1.5 text-xs text-muted-foreground">
                      {labelSearch ? t("email.noMatchingLabels") : t("email.noMoreLabels")}
                    </p>
                  )}
              </div>
              </>
            )}
          </div>
        </div>
      )}

      {(isPgpEncrypted || isPgpSigned) && (
        <div className="flex flex-wrap items-center gap-2 border-b border-border px-6 py-2">
          {isPgpEncrypted && (
            <>
              <span className="flex items-center gap-1.5 rounded-full border border-primary/30 bg-primary/5 px-2.5 py-1 text-xs font-medium text-primary">
                <Lock size={12} />
                {t("email.pgpEncrypted")}
              </span>
              {!pgpDecryptedText && pgpPassphrasePrompt && (
                <form
                  className="flex flex-wrap items-center gap-1.5"
                  onSubmit={(event) => {
                    event.preventDefault();
                    const passphrase = new FormData(event.currentTarget).get("pgp-passphrase");
                    void handlePgpDecrypt(typeof passphrase === "string" ? passphrase : "");
                  }}
                >
                  <input
                    name="pgp-passphrase"
                    type="password"
                    autoComplete="off"
                    autoFocus
                    aria-label={t("email.pgpPassphrase")}
                    placeholder={t("email.pgpPassphrase")}
                    className="pointer-coarse:min-h-11 h-8 w-44 rounded-lg border border-border bg-card/50 px-2.5 text-xs text-foreground placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  />
                  <button
                    type="submit"
                    disabled={pgpDecrypting}
                    className="mail-pressable pointer-coarse:min-h-11 flex h-8 items-center gap-1.5 rounded-lg border border-border bg-card/50 px-3 text-xs text-muted-foreground hover:bg-surface-hover hover:text-foreground disabled:opacity-50"
                  >
                    {pgpDecrypting ? <Loader2 size={12} className="animate-spin" /> : <Unlock size={12} />}
                    {t("email.decrypt")}
                  </button>
                  <span
                    role={pgpPassphrasePrompt === "incorrect" ? "alert" : undefined}
                    className={pgpPassphrasePrompt === "incorrect" ? "text-xs text-destructive" : "text-xs text-muted-foreground"}
                  >
                    {t(pgpPassphrasePrompt === "incorrect" ? "email.pgpPassphraseIncorrect" : "email.pgpPassphraseRequired")}
                  </span>
                </form>
              )}
              {!pgpDecryptedText && !pgpPassphrasePrompt && (
                <button
                  type="button"
                  onClick={() => void handlePgpDecrypt()}
                  disabled={pgpDecrypting}
                  className="mail-pressable pointer-coarse:min-h-11 flex h-8 items-center gap-1.5 rounded-lg border border-border bg-card/50 px-3 text-xs text-muted-foreground hover:bg-surface-hover hover:text-foreground disabled:opacity-50"
                >
                  {pgpDecrypting ? <Loader2 size={12} className="animate-spin" /> : <Unlock size={12} />}
                  {pgpDecryptError ? t("email.retryDecrypt") : t("email.decrypt")}
                </button>
              )}
              {pgpDecryptedText && (
                <span className="flex items-center gap-1.5 rounded-full border border-status-success-border/30 bg-status-success-container px-2.5 py-1 text-xs font-medium text-status-success-on dark:text-status-success-on">
                  <ShieldCheck size={12} />
                  {t("email.decrypted")}
                </span>
              )}
              {pgpDecryptError && (
                <div className="flex items-start gap-1.5 rounded-xl border border-destructive/30 bg-destructive/5 px-2.5 py-1 text-xs font-medium text-destructive">
                  <ShieldAlert size={12} className="mt-0.5 shrink-0" />
                  <ErrorNote error={pgpDecryptError} className="text-xs font-medium" />
                </div>
              )}
            </>
          )}
          {isPgpSigned && (
            <>
              {!pgpVerifyResult ? (
                <button
                  type="button"
                  onClick={() => void handlePgpVerify()}
                  className="flex pointer-coarse:min-h-11 items-center gap-1.5 rounded-full border border-status-warning-border/30 bg-status-warning-container px-2.5 py-1 text-xs font-medium text-status-warning-on dark:text-status-warning-on transition-colors hover:bg-status-warning-container"
                >
                  <Shield size={12} />
                  {t("email.verifySignature")}
                </button>
              ) : pgpVerifyResult.is_valid ? (
                <span className="flex items-center gap-1.5 rounded-full border border-status-success-border/30 bg-status-success-container px-2.5 py-1 text-xs font-medium text-status-success-on dark:text-status-success-on">
                  <ShieldCheck size={12} />
                  {t("email.signedBy", { signer: pgpVerifyResult.signer_email })}
                </span>
              ) : (
                <span className="flex items-center gap-1.5 rounded-full border border-destructive/30 bg-destructive/5 px-2.5 py-1 text-xs font-medium text-destructive">
                  <ShieldAlert size={12} />
                  {pgpVerifyResult.error ?? t("email.invalidSignature")}
                </span>
              )}
            </>
          )}
        </div>
      )}

      {(isSmimeEncrypted || isSmimeSigned) && (
        <div className="flex flex-wrap items-center gap-2 border-b border-border px-6 py-2">
          {isSmimeEncrypted && (
            <>
              <span className="flex items-center gap-1.5 rounded-full border border-primary/30 bg-primary/5 px-2.5 py-1 text-xs font-medium text-primary">
                <Lock size={12} />
                {t("email.smimeEncrypted")}
              </span>
              {!smimeDecryptedText && (
                <button
                  type="button"
                  onClick={() => void handleSmimeDecrypt()}
                  disabled={smimeDecrypting}
                  className="mail-pressable pointer-coarse:min-h-11 flex h-8 items-center gap-1.5 rounded-lg border border-border bg-card/50 px-3 text-xs text-muted-foreground hover:bg-surface-hover hover:text-foreground disabled:opacity-50"
                >
                  {smimeDecrypting ? <Loader2 size={12} className="animate-spin" /> : <Unlock size={12} />}
                  {smimeDecryptError ? t("email.retryDecrypt") : t("email.decrypt")}
                </button>
              )}
              {smimeDecryptedText && (
                <span className="flex items-center gap-1.5 rounded-full border border-status-success-border/30 bg-status-success-container px-2.5 py-1 text-xs font-medium text-status-success-on dark:text-status-success-on">
                  <ShieldCheck size={12} />
                  {t("email.decrypted")}
                </span>
              )}
              {smimeDecryptError && (
                <div className="flex items-start gap-1.5 rounded-xl border border-destructive/30 bg-destructive/5 px-2.5 py-1 text-xs font-medium text-destructive">
                  <ShieldAlert size={12} className="mt-0.5 shrink-0" />
                  <ErrorNote error={smimeDecryptError} className="text-xs font-medium" />
                </div>
              )}
            </>
          )}
          {isSmimeSigned && (
            <>
              {!smimeVerifyResult ? (
                <button
                  type="button"
                  onClick={() => void handleSmimeVerify()}
                  className="flex pointer-coarse:min-h-11 items-center gap-1.5 rounded-full border border-status-warning-border/30 bg-status-warning-container px-2.5 py-1 text-xs font-medium text-status-warning-on dark:text-status-warning-on transition-colors hover:bg-status-warning-container"
                >
                  <Shield size={12} />
                  {t("email.verifySmime")}
                </button>
              ) : smimeVerifyResult.valid && smimeVerifyResult.trusted && smimeVerifyResult.signer_matches_from === true ? (
                // Green only when the trusted signer is the sender (B11): a valid certificate
                // of someone else must not vouch for this From.
                <span className="flex items-center gap-1.5 rounded-full border border-status-success-border/30 bg-status-success-container px-2.5 py-1 text-xs font-medium text-status-success-on dark:text-status-success-on">
                  <ShieldCheck size={12} />
                  {t("email.smimeSignedBy", { signer: smimeVerifyResult.signer_email ?? smimeVerifyResult.signer_subject })}
                </span>
              ) : smimeVerifyResult.valid && smimeVerifyResult.trusted ? (
                <span className="flex items-center gap-1.5 rounded-full border border-status-warning-border/30 bg-status-warning-container px-2.5 py-1 text-xs font-medium text-status-warning-on dark:text-status-warning-on">
                  <ShieldAlert size={12} />
                  {t("email.smimeSignerMismatch", { signer: smimeVerifyResult.signer_email ?? smimeVerifyResult.signer_subject ?? "" })}
                </span>
              ) : smimeVerifyResult.valid && !smimeVerifyResult.trusted ? (
                <span className="flex items-center gap-1.5 rounded-full border border-status-warning-border/30 bg-status-warning-container px-2.5 py-1 text-xs font-medium text-status-warning-on dark:text-status-warning-on">
                  <ShieldAlert size={12} />
                  {t("email.signatureUntrusted")}
                </span>
              ) : (
                <span className="flex items-center gap-1.5 rounded-full border border-destructive/30 bg-destructive/5 px-2.5 py-1 text-xs font-medium text-destructive">
                  <ShieldAlert size={12} />
                  {smimeVerifyResult.signer_subject ?? t("email.invalidSmimeSignature")}
                </span>
              )}
            </>
          )}
        </div>
      )}

      {(category || aiError) && (
        <div className="border-b border-border/60 bg-card/35 px-6 py-3">
          <div className="flex flex-wrap items-center gap-2 rounded-xl border border-border/50 bg-background/65 px-3 py-2.5 shadow-sm">
            <Sparkles size={14} className={aiError ? "text-destructive" : "text-primary"} />
            <span className="text-xs font-semibold text-foreground">{t("email.mailIntelligence")}</span>
            {category && (
          <span
            className={`inline-flex items-center rounded-full border px-2.5 py-1 text-xs font-medium ${categoryStyles[category] ?? "border-border bg-card text-muted-foreground"}`}
          >
            <Tag size={12} className="mr-1" />
            {t(`email.aiCategory.${category}`, { defaultValue: category })}
          </span>
            )}
            {aiError && <ErrorNote error={aiError} className="min-w-0 flex-1 text-xs" />}
            {aiError && onOpenAiSettings && (
              <button type="button" onClick={onOpenAiSettings} className="rounded-sm text-xs font-semibold text-primary hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring">
                {t("email.openSettings")}
              </button>
            )}
            <button type="button" onClick={() => { setAiError(null); setCategory(null); }} className="ml-auto rounded-sm text-xs text-muted-foreground hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring">
              {t("app.dismiss")}
            </button>
          </div>
        </div>
      )}

      {/* AI Summary collapsible */}
      {summary && (
        <div className="border-b border-border/60 bg-card/35 px-6 py-3">
          <div className="rounded-2xl border border-primary/20 bg-primary/5 shadow-sm">
          <button
            type="button"
            onClick={() => setSummaryOpen(!summaryOpen)}
            aria-expanded={summaryOpen}
            className="flex w-full items-center gap-2 rounded-2xl px-4 py-3 pointer-coarse:min-h-11 text-left text-xs font-semibold text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            <Sparkles size={12} />
            {t("email.aiSummary")}
            {summaryOpen ? <ChevronUp size={12} /> : <ChevronDown size={12} />}
          </button>
          {summaryOpen && (
            <div className="px-4 pb-4 text-sm leading-relaxed text-muted-foreground">
              {summary}
            </div>
          )}
          </div>
        </div>
      )}

      {showMdnBanner && (
        <div className="flex items-center gap-3 border-b border-border bg-primary/10 px-6 py-3">
          <span className="text-sm text-primary">
            {t("email.readReceiptRequested")}
          </span>
          <button
            type="button"
            onClick={() => void handleSendMdnReceipt()}
            disabled={mdnSending}
            className="rounded-lg pointer-coarse:min-h-11 border border-primary/40 bg-primary/20 px-3 py-1 text-xs font-medium text-primary transition-colors hover:bg-primary/30 disabled:opacity-50"
          >
            {mdnSending ? <Loader2 size={12} className="inline animate-spin" /> : t("email.sendReceipt")}
          </button>
          <button
            type="button"
            onClick={() => setMdnDismissed(true)}
            className="mail-pressable ml-auto flex h-7 w-7 shrink-0 pointer-coarse:h-11 pointer-coarse:w-11 items-center justify-center rounded-md text-xs text-muted-foreground hover:bg-surface-hover hover:text-foreground"
            aria-label={t("app.dismiss")}
            title={t("app.dismiss")}
          >
            ✕
          </button>
        </div>
      )}

      {/* Email body & Attachments */}
      <div className="flex-1 overflow-y-auto select-text flex flex-col min-h-0">
        {hasCalendarInviteContent(email.body_text, email.body_html) && (
          <div className="px-6 pt-4">
            <CalendarInviteCard
              emailId={email.id}
              accountId={email.account_id}
              bodyText={email.body_text}
              bodyHtml={email.body_html}
            />
          </div>
        )}
        <EmailNote emailId={email.id} />
        {threadEmails.length > 1 ? (
          <ConversationThread
            threadEmails={threadEmails}
            selectedEmailId={email.id}
            selectedDetail={emailDetail}
            pgpDecryptedText={pgpDecryptedText}
            smimeDecryptedText={smimeDecryptedText}
            translatedText={translatedText}
            translatedHtml={translatedHtml}
            showOriginalBody={showOriginalBody}
            onToggleShowOriginal={() => setShowOriginalBody((v) => !v)}
            onEmailAddressClick={onComposeToRecipient}
            onReply={onReply}
            onForward={onForward}
            onToggleStar={onToggleStar}
          />
        ) : (
          <EmailBodyView
            emailDetail={emailDetail}
            pgpDecryptedText={pgpDecryptedText}
            smimeDecryptedText={smimeDecryptedText}
            translatedText={translatedText}
            translatedHtml={translatedHtml}
            showOriginalBody={showOriginalBody}
            onToggleShowOriginal={() => setShowOriginalBody((v) => !v)}
            onEmailAddressClick={onComposeToRecipient}
          />
        )}
      </div>

      <div className="border-t border-border px-4 py-3">
        {!quickReplyExpanded ? (
          <button
            type="button"
            onClick={() => {
              setQuickReplyExpanded(true);
              requestAnimationFrame(() => quickReplyRef.current?.focus());
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                setQuickReplyExpanded(true);
                requestAnimationFrame(() => quickReplyRef.current?.focus());
              }
            }}
            className={cn(
              "w-full truncate rounded-xl border border-border bg-card/40 px-4 py-2.5 pointer-coarse:min-h-11 text-left text-sm transition-colors hover:border-foreground/20 hover:bg-surface-hover",
              isMobile && "min-h-11",
              quickReplyText.trim() ? "text-foreground" : "text-muted-foreground",
            )}
          >
            {/* Esc folds the box but keeps the typed reply; show it so the draft is not lost from view. */}
            {quickReplyText.trim() ? quickReplyText : t("email.quickReplyPlaceholder")}
          </button>
        ) : (
          <div className="space-y-2">
            <textarea
              ref={quickReplyRef}
              value={quickReplyText}
              onChange={(e) => setQuickReplyText(e.target.value)}
              placeholder={t("email.quickReplyPlaceholder")}
              aria-label={t("a11y.quickReply")}
              rows={3}
              className="w-full resize-none rounded-xl border border-border bg-background px-4 py-3 text-sm leading-relaxed text-foreground placeholder:text-muted-foreground transition-colors focus:border-primary/50 focus:outline-none animate-fade-in"
              onKeyDown={(e) => {
                if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                  e.preventDefault();
                  void handleQuickReply(quickReplyAll);
                }
                if (e.key === "Escape") {
                  e.preventDefault();
                  setQuickReplyExpanded(false);
                }
              }}
            />
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => void handleQuickReply(false)}
                disabled={quickReplySending || !quickReplyText.trim()}
                className="mail-pressable pointer-coarse:min-h-11 flex h-8 items-center gap-1.5 rounded-lg bg-primary px-3.5 text-xs font-medium text-primary-foreground shadow-sm hover:bg-primary/90 disabled:opacity-50"
              >
                {quickReplySending ? <Loader2 size={14} className="animate-spin" /> : <Reply size={14} />}
                {t("email.reply")}
              </button>
              <button
                type="button"
                onClick={() => void handleQuickReply(true)}
                disabled={quickReplySending || !quickReplyText.trim()}
                className="mail-pressable pointer-coarse:min-h-11 flex h-8 items-center gap-1.5 rounded-lg px-3 text-xs font-medium text-foreground hover:bg-surface-hover disabled:opacity-50"
              >
                {quickReplySending ? <Loader2 size={14} className="animate-spin" /> : <ReplyAll size={14} />}
                {t("email.replyAll")}
              </button>
              <button
                type="button"
                onClick={() => {
                  const body = quickReplyText;
                  // A phone has no second window, so even an empty reply opens in place.
                  if (onDraftReply && (body.trim() || isMobileCompanion())) {
                    onDraftReply(email.id, body);
                    setQuickReplyText("");
                    setQuickReplyExpanded(false);
                    return;
                  }
                  void openCompose({
                    accountId: email.account_id,
                    to: email.from_address,
                    subject: /^re:/i.test(email.subject) ? email.subject : `Re: ${email.subject}`,
                    body,
                  });
                }}
                className="mail-pressable pointer-coarse:min-h-11 flex h-8 items-center gap-1.5 rounded-lg px-2.5 text-xs font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground"
                title={t("email.openInCompose")}
                aria-label={t("email.openInCompose")}
              >
                <Maximize2 size={13} />
                <span className="hidden sm:inline">{t("email.openInCompose")}</span>
              </button>
              {!isMobile && (
                <span className="ml-auto text-xs text-muted-foreground pointer-coarse:hidden">
                  {t("email.quickReplySendHintKeys", { keys: formatHotkeyLabel({ key: "Enter", mod: true }) })}
                </span>
              )}
            </div>
          </div>
        )}
      </div>

      <DelegateEmailDialog
        isOpen={showDelegateDialog}
        onClose={() => setShowDelegateDialog(false)}
        onDelegate={handleDelegate}
      />
    </article>
  );
}
