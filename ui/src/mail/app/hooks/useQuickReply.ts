import { useState, useRef, useCallback, useEffect, useMemo } from "react";
import * as api from "../api";
import { errorToastMessage, type StructuredMessage } from "../components/ui/Toast";
import type { Email, EmailDetail, ComposeEmailRequest, SendRequestedOptions } from "../types";
import { parseStoredRecipients } from "./useComposeRecipients";

/**
 * The In-Reply-To / References headers of a reply to `email`, so the recipient's client threads
 * it under the original. Shared by every quick-reply surface (reader pane and pop-out window).
 */
export async function fetchReplyThreading(
  email: Pick<Email, "id" | "message_id">,
): Promise<Pick<ComposeEmailRequest, "in_reply_to" | "references">> {
  const context = await api.getReplyContext(email.id);
  const messageId = context.original_message_id ?? email.message_id;
  const references = [...new Set([...(context.original_references?.split(/\s+/).filter(Boolean) ?? []), ...(messageId ? [messageId] : [])])].join(" ");
  return { in_reply_to: messageId || undefined, references: references || undefined };
}

type ToastFn = (type: "success" | "error", message: string | StructuredMessage) => void;

interface UseQuickReplyOptions {
  email: Email | null;
  emailDetail: EmailDetail | null;
  accountEmail?: string;
  onSendRequested?: (request: ComposeEmailRequest, options?: SendRequestedOptions) => void | Promise<void>;
  toast: ToastFn;
  t: (key: string) => string;
}

interface UseQuickReplyResult {
  quickReplyText: string;
  setQuickReplyText: (text: string) => void;
  quickReplyExpanded: boolean;
  setQuickReplyExpanded: (expanded: boolean) => void;
  quickReplyAll: boolean;
  setQuickReplyAll: (all: boolean) => void;
  quickReplySending: boolean;
  quickReplyRef: React.RefObject<HTMLTextAreaElement>;
  handleQuickReply: (replyAll: boolean) => Promise<void>;
  resetQuickReply: () => void;
}

export function useQuickReply({
  email,
  accountEmail,
  onSendRequested,
  toast,
  t,
}: UseQuickReplyOptions): UseQuickReplyResult {
  const [quickReplyText, setQuickReplyText] = useState("");
  const [quickReplySending, setQuickReplySending] = useState(false);
  const [quickReplyExpanded, setQuickReplyExpanded] = useState(false);
  const [quickReplyAll, setQuickReplyAll] = useState(false);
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

  const handleQuickReply = useCallback(
    async (replyAll: boolean) => {
      if (!email || !quickReplyText.trim()) return;

      const toAddresses = [email.from_address];
      const ccAddresses: string[] = [];

      if (replyAll) {
        const allTo = parseStoredRecipients(email.to_addresses);
        for (const addr of allTo) {
          if (!toAddresses.includes(addr)) toAddresses.push(addr);
        }
        if (email.cc_addresses) {
          const allCc = parseStoredRecipients(email.cc_addresses);
          for (const addr of allCc) {
            if (!toAddresses.includes(addr)) ccAddresses.push(addr);
          }
        }
      }

      const isSelf = (address: string) => (address.match(/<([^>]+)>/)?.[1] ?? address).trim().toLowerCase() === accountEmail?.toLowerCase();
      let threading;
      try {
        threading = await fetchReplyThreading(email);
      } catch (error) {
        toast("error", errorToastMessage(error, t("email.quickReplyFailed")));
        return;
      }
      const request: ComposeEmailRequest = {
        account_id: email.account_id,
        to: (() => { const filtered = toAddresses.filter(address => !isSelf(address)); return filtered.length > 0 ? filtered : toAddresses; })(),
        cc: ccAddresses.length > 0 ? ccAddresses.filter(address => !isSelf(address)) : undefined,
        subject: email.subject.startsWith("Re:") ? email.subject : `Re: ${email.subject}`,
        body_text: quickReplyText,
        ...threading,
      };

      if (onSendRequested) {
        // Keep the typed reply until the send request is accepted so a failed
        // draft save never discards it.
        try {
          setQuickReplySending(true);
          await onSendRequested(request, {
            composition: {
              accountId: email.account_id,
              to: request.to.join(", "),
              cc: request.cc?.join(", "),
              subject: request.subject,
              body: quickReplyText,
              inReplyTo: request.in_reply_to,
              references: request.references,
            },
          });
          setQuickReplyText("");
          setQuickReplyExpanded(false);
        } catch (err) {
          toast("error", errorToastMessage(err, t("email.quickReplyFailed")));
        } finally {
          setQuickReplySending(false);
        }
        return;
      }

      try {
        setQuickReplySending(true);
        await api.sendEmail(request);
        setQuickReplyText("");
        setQuickReplyExpanded(false);
        toast("success", t("email.quickReplySent"));
      } catch (err) {
        toast("error", errorToastMessage(err, t("email.quickReplyFailed")));
      } finally {
        setQuickReplySending(false);
      }
    },
    [email, accountEmail, quickReplyText, onSendRequested, toast, t],
  );

  const resetQuickReply = useCallback(() => {
    setQuickReplyText("");
    setQuickReplyExpanded(false);
    setQuickReplyAll(false);
  }, []);

  return useMemo(
    () => ({
      quickReplyText,
      setQuickReplyText,
      quickReplyExpanded,
      setQuickReplyExpanded,
      quickReplyAll,
      setQuickReplyAll,
      quickReplySending,
      quickReplyRef,
      handleQuickReply,
      resetQuickReply,
    }),
    [
      quickReplyText,
      quickReplyExpanded,
      quickReplyAll,
      quickReplySending,
      handleQuickReply,
      resetQuickReply,
    ],
  );
}
