import { useEffect, useState, useRef, useCallback } from "react";
import {
  Reply,
  Forward,
  Trash2,
  Star,
  Loader2,
  Send,
} from "lucide-react";
import * as api from "../../api";
import { deleteOrConfirmPermanent } from "../../delete_flow";
import type { EmailDetail, ComposeEmailRequest } from "../../types";
import { errorToastMessage, useToast } from "../ui/Toast";
import { ErrorNote } from "../../../../components/ui/ErrorNote";
import type { PlainError } from "../../../../lib/userFacingError";
import { useConfirm } from "../ui/ConfirmDialog";
import { Avatar } from "../ui/Avatar";
import { EmailDetailSkeleton } from "../ui/Skeleton";
import { formatRelativeDate } from "../ui/utils";
import {
  useMailUpdatedListener,
  mailUpdatedIncludes,
  usePopoutWindow,
  emitMailUpdated,
  closeSelf,
} from "../../hooks/usePopoutWindow";
import type { ComposeInitPayload } from "../../events";
import { useSettings } from "../../hooks/useSettings";
import { EmailBodyView } from "../layout/EmailBodyView";
import { UndoSendToast } from "../common/UndoSendToast";
import { queueUndoableSend, undoQueuedSend } from "../../undo_send";
import { mailPlainError } from "../../mail_errors";
import { useTranslation } from "react-i18next";
import { fetchReplyThreading } from "../../hooks/useQuickReply";
import { AddressPopover } from "../email/AddressPopover";
import { parseAddressList } from "../../utils/addresses";

/** A quick reply held as a backend ScheduleSend row during the undo window. */
interface PendingQuickReply {
  id: string;
  accountId: string;
  text: string;
}

interface ReaderWindowProps {
  emailId: string;
}

export function ReaderWindow({ emailId }: ReaderWindowProps) {
  const { toast } = useToast();
  const { t } = useTranslation();
  const confirm = useConfirm();
  const { openCompose } = usePopoutWindow();
  const { undoSendDelay } = useSettings();
  const [emailDetail, setEmailDetail] = useState<EmailDetail | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<PlainError | string | null>(null);

  const [quickReplyText, setQuickReplyText] = useState("");
  const [quickReplySending, setQuickReplySending] = useState(false);
  const [pendingSend, setPendingSend] = useState<PendingQuickReply | null>(null);
  const quickReplyRef = useRef<HTMLTextAreaElement>(null);

  const autoResizeTextarea = useCallback(() => {
    const el = quickReplyRef.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${Math.min(el.scrollHeight, 200)}px`;
  }, []);

  useEffect(() => {
    autoResizeTextarea();
  }, [quickReplyText, autoResizeTextarea]);

  /** A background refresh (another window changed this email) keeps the shown message instead of flashing the skeleton. */
  const fetchEmail = useCallback(async (background = false) => {
    try {
      if (!background) setLoading(true);
      setError(null);
      const detail = await api.getEmail(emailId);
      setEmailDetail(detail);
      if (detail.email.subject) {
        document.title = detail.email.subject;
      }
      if (!detail.email.is_read) {
        await api.markRead(emailId);
        void emitMailUpdated(emailId, "markRead");
      }
    } catch (err) {
      if (background) {
        toast("error", errorToastMessage(err, t("reader.loadFailed")));
      } else {
        setError(mailPlainError(err, t("reader.loadFailed")));
      }
    } finally {
      setLoading(false);
    }
  }, [emailId, t, toast]);

  useEffect(() => {
    void fetchEmail();
  }, [fetchEmail]);

  useMailUpdatedListener((payload) => {
    if (mailUpdatedIncludes(payload, emailId)) {
      void fetchEmail(true);
    }
  });

  const handleReply = async () => {
    if (!emailDetail) return;
    const { email } = emailDetail;
    try {
      const ctx = await api.getReplyContext(email.id);
      const payload: ComposeInitPayload = {
        to: ctx.original_from,
        cc: "",
        bcc: "",
        subject: ctx.original_subject.startsWith("Re:")
          ? ctx.original_subject
          : `Re: ${ctx.original_subject}`,
        body: "",
        bodyHtml: "",
        accountId: email.account_id,
        replyTo: ctx,
      };
      void openCompose(payload);
    } catch (err) {
      toast("error", errorToastMessage(err, t("reader.replyFailed")));
    }
  };

  const handleForward = async () => {
    if (!emailDetail) return;
    const { email } = emailDetail;
    try {
      const ctx = await api.getReplyContext(email.id);
      const payload: ComposeInitPayload = {
        to: "",
        cc: "",
        bcc: "",
        subject: ctx.original_subject.startsWith("Fwd:")
          ? ctx.original_subject
          : `Fwd: ${ctx.original_subject}`,
        body: ctx.original_body_text ?? "",
        bodyHtml: ctx.original_body_html ?? "",
        accountId: email.account_id,
        forwardFrom: ctx,
        forwardEmailUid: email.uid,
        forwardFolderId: email.folder_id,
      };
      void openCompose(payload);
    } catch (err) {
      toast("error", errorToastMessage(err, t("reader.forwardFailed")));
    }
  };

  const handleDelete = async () => {
    if (!emailDetail) return;
    const ok = await confirm({
      title: t("app.deleteEmailTitle"),
      message: t("app.deleteEmailConfirm"),
      confirmLabel: t("common.delete"),
      danger: true,
    });
    if (!ok) return;
    try {
      await deleteOrConfirmPermanent(api, [emailDetail.email.id], (count) =>
        confirm({
          title: t("app.deleteEmailTitle"),
          message: t("app.noTrashDeleteConfirm", { count }),
          confirmLabel: t("app.deletePermanently"),
          danger: true,
        }),
      );
      void emitMailUpdated(emailDetail.email.id, "delete");
      closeSelf();
    } catch (err) {
      toast("error", errorToastMessage(err, t("reader.deleteFailed")));
    }
  };

  const handleToggleStar = async () => {
    if (!emailDetail) return;
    try {
      await api.toggleStar(emailDetail.email.id);
      setEmailDetail((prev) =>
        prev
          ? { ...prev, email: { ...prev.email, is_starred: !prev.email.is_starred } }
          : null,
      );
      void emitMailUpdated(emailDetail.email.id, "toggleStar");
    } catch (err) {
      toast("error", errorToastMessage(err, t("reader.starFailed")));
    }
  };

  const handleQuickReply = async () => {
    if (!quickReplyText.trim() || !emailDetail) return;
    const { email } = emailDetail;
    // The undo window starts at the click, not after the threading lookup below.
    const sentAtMs = Date.now();
    try {
      setQuickReplySending(true);
      const request: ComposeEmailRequest = {
        account_id: email.account_id,
        to: [email.from_address],
        subject: email.subject.startsWith("Re:") ? email.subject : `Re: ${email.subject}`,
        body_text: quickReplyText,
        // Without these headers the recipient's client shows the reply as a new conversation.
        ...(await fetchReplyThreading(email)),
      };
      if (undoSendDelay && undoSendDelay > 0) {
        // The backend scheduler owns the delayed send (contract C5): closing the reader during
        // the undo window still delivers it, and Undo cancels the scheduled row.
        const id = await queueUndoableSend(api, request, undoSendDelay, sentAtMs);
        setPendingSend({ id, accountId: email.account_id, text: quickReplyText });
        setQuickReplyText("");
        return;
      }
      await api.sendEmail(request);
      setQuickReplyText("");
      toast("success", t("reader.replySent"));
      void emitMailUpdated(email.id, "send");
    } catch (err) {
      toast("error", errorToastMessage(err, t("reader.sendReplyFailed")));
    } finally {
      setQuickReplySending(false);
    }
  };

  /** The undo window closed: the daemon delivers the scheduled row. */
  function handleUndoSendComplete() {
    if (!pendingSend) return;
    setPendingSend(null);
    void emitMailUpdated(emailId, "send");
  }

  async function handleUndoQuickReply() {
    const pending = pendingSend;
    if (!pending) return;
    setPendingSend(null);
    try {
      const outcome = await undoQueuedSend(api, pending.id, pending.accountId);
      if (outcome === "tooLate") {
        toast("warning", t("app.undoTooLate"));
        return;
      }
      setQuickReplyText(pending.text);
      toast("success", t("reader.sendCancelled"));
    } catch (err) {
      toast("error", errorToastMessage(err, t("reader.undoFailed")));
    }
  }


  if (loading) {
    return (
      <div className="flex h-screen flex-col bg-background text-foreground">
        <div className="h-8 flex-shrink-0" data-tauri-drag-region />
        <EmailDetailSkeleton />
      </div>
    );
  }

  if (error || !emailDetail) {
    return (
      <div className="flex h-screen flex-col items-center justify-center bg-background text-foreground">
        <div className="absolute inset-x-0 top-0 h-8" data-tauri-drag-region />
        <ErrorNote
          error={error ?? t("reader.notFound")}
          className="max-w-sm px-6 text-center text-sm"
        />
        <div className="mt-4 flex items-center gap-2">
          <button
            type="button"
            onClick={() => void fetchEmail()}
            className="mail-pressable flex h-9 items-center rounded-lg bg-primary px-4 text-sm font-medium text-primary-foreground hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            {t("common.retry")}
          </button>
          <button
            type="button"
            onClick={closeSelf}
            className="mail-pressable flex h-9 items-center rounded-lg px-4 text-sm text-foreground hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            {t("common.close")}
          </button>
        </div>
      </div>
    );
  }

  const { email } = emailDetail;

  const composeTo = (to: string) => {
    void openCompose({ to, accountId: email.account_id });
  };

  const renderRecipients = (addresses: string[], kind: "to" | "cc") =>
    addresses.map((addr, idx) => (
      <span key={`${kind}-${addr}`} className="inline-flex min-w-0 items-center">
        <AddressPopover address={addr} accountId={email.account_id} onCompose={composeTo}>
          <button
            type="button"
            className="min-w-0 break-all rounded-md -mx-1 px-1 text-left transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            {addr}
          </button>
        </AddressPopover>
        {idx < addresses.length - 1 ? <span>,</span> : null}
      </span>
    ));

  return (
    <div className="flex h-screen flex-col bg-background text-foreground">
      <div className="h-8 flex-shrink-0" data-tauri-drag-region />

      <div className="border-b border-border px-6 py-5">
        <div className="flex items-start gap-4">
          <Avatar
            name={email.from_name ?? email.from_address}
            email={email.from_address}
            size="lg"
            className="mt-0.5 shrink-0"
          />
          <div className="min-w-0 flex-1">
            <div className="flex items-start gap-3">
              <div className="min-w-0 flex-1">
                <h2 className="break-words text-lg font-semibold leading-snug text-foreground [text-wrap:balance]">
                  {email.subject}
                </h2>
                <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1">
                  <span className="font-medium text-foreground">
                    {email.from_name ?? email.from_address}
                  </span>
                  <span className="text-sm text-muted-foreground">
                    &lt;{email.from_address}&gt;
                  </span>
                  <span className="text-xs text-muted-foreground">
                    {formatRelativeDate(email.date)}
                  </span>
                </div>
                <p className="mt-2 flex flex-wrap items-center gap-x-1 gap-y-1 text-sm text-muted-foreground">
                  <span>{t("email.toLabel")}</span>
                  {renderRecipients(parseAddressList(email.to_addresses), "to")}
                  {parseAddressList(email.cc_addresses).length > 0 && (
                    <>
                      <span>·</span>
                      <span>{t("email.ccLabel")}</span>
                      {renderRecipients(parseAddressList(email.cc_addresses), "cc")}
                    </>
                  )}
                </p>
              </div>
              <button
                type="button"
                onClick={() => void handleToggleStar()}
                className="mail-pressable flex h-9 w-9 items-center justify-center rounded-lg border border-border bg-background/70 text-muted-foreground hover:border-foreground/20 hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                aria-label={email.is_starred ? t("email.actions.star.active") : t("email.actions.star")}
                title={email.is_starred ? t("email.actions.star.active") : t("email.actions.star")}
              >
                <Star
                  size={18}
                  className={
                    email.is_starred
                      ? "fill-amber-400 text-amber-400"
                      : "text-muted-foreground"
                  }
                />
              </button>
            </div>
          </div>
        </div>
      </div>
      <EmailBodyView emailDetail={emailDetail} />

      <div className="border-t border-border px-4 py-3">
        <div className="flex items-end gap-2">
          <textarea
            ref={quickReplyRef}
            value={quickReplyText}
            onChange={(e) => setQuickReplyText(e.target.value)}
            placeholder={t("reader.quickReplyPlaceholder")}
            aria-label={t("a11y.quickReply")}
            rows={2}
            className="flex-1 resize-none rounded-lg border border-border bg-background px-3 py-2 text-sm text-foreground placeholder:text-muted-foreground focus:border-ring focus:outline-none"
            onKeyDown={(e) => {
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                e.preventDefault();
                void handleQuickReply();
              }
            }}
          />
           <button
            type="button"
            onClick={() => void handleQuickReply()}
            disabled={quickReplySending || !quickReplyText.trim()}
            className="flex h-9 w-9 shrink-0 items-center justify-center mail-pressable rounded-lg bg-primary text-primary-foreground hover:bg-primary/90 disabled:opacity-50"
            aria-label={t("reader.sendReply")}
          >
            {quickReplySending ? (
              <Loader2 size={16} className="animate-spin" />
            ) : (
              <Send size={16} />
            )}
          </button>
        </div>
      </div>

      <div className="sticky bottom-0 z-10 flex items-center gap-2 border-t border-border bg-background p-4">
        <button
          type="button"
          onClick={() => void handleReply()}
          className="mail-pressable flex h-9 items-center gap-2 rounded-lg px-4 text-sm text-foreground hover:bg-surface-hover"
        >
          <Reply size={16} />
          {t("email.actions.reply")}
        </button>
        <button
          type="button"
          onClick={() => void handleForward()}
          className="mail-pressable flex h-9 items-center gap-2 rounded-lg px-4 text-sm text-foreground hover:bg-surface-hover"
        >
          <Forward size={16} />
          {t("email.actions.forward")}
        </button>
        <div className="flex-1" />
        <button
          type="button"
          onClick={() => void handleDelete()}
          className="mail-pressable flex h-9 items-center gap-2 rounded-lg px-4 text-sm text-muted-foreground hover:bg-destructive/10 hover:text-destructive"
        >
          <Trash2 size={16} />
          {t("common.delete")}
        </button>
      </div>

      {pendingSend && (
        <UndoSendToast
          delaySeconds={undoSendDelay}
          onUndo={() => void handleUndoQuickReply()}
          onComplete={handleUndoSendComplete}
        />
      )}
    </div>
  );
}
