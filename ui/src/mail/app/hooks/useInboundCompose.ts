import { useEffect, useRef } from "react";
import { getMailTransport, type InboundCompose } from "../../shellTransport";
import { parseMailtoUrl } from "../../mailto";
import type { ComposeAttachment } from "../types";
import { safeAttachmentName } from "../utils/attachmentPolicy";
import { getMimeType } from "./useComposeAttachments";

export interface InboundDraft {
  to: string;
  cc: string;
  bcc: string;
  subject: string;
  body: string | undefined;
  attachments: ComposeAttachment[];
  refused: readonly string[];
}

export function toInboundDraft(inbound: InboundCompose): InboundDraft {
  const link = inbound.mailto ? parseMailtoUrl(inbound.mailto) : null;
  return {
    to: link?.to.join(", ") ?? "",
    cc: link?.cc.join(", ") ?? "",
    bcc: link?.bcc.join(", ") ?? "",
    subject: link?.subject ?? "",
    body: link?.body || inbound.text || undefined,
    attachments: inbound.files.map((file) => ({
      filename: safeAttachmentName(file.filename),
      mime_type: getMimeType(file.filename),
      data: file.data,
    })),
    refused: inbound.refused,
  };
}

/**
 * Turns one waiting share or mail link into a draft while `ready` (an account exists and no draft
 * is open). Later ones stay queued until this draft closes.
 */
export function useInboundCompose(ready: boolean, open: (draft: InboundDraft) => void): void {
  const openRef = useRef(open);
  openRef.current = open;
  const takingRef = useRef(false);
  const readyRef = useRef(ready);
  readyRef.current = ready;
  /** Taken while a draft was opened by hand: it is already off disk, so it waits here. */
  const heldRef = useRef<InboundCompose | null>(null);

  useEffect(() => {
    const transport = getMailTransport();
    if (!ready || !transport.takeInbound) return;
    const deliver = (inbound: InboundCompose) => {
      if (readyRef.current) openRef.current(toInboundDraft(inbound));
      else heldRef.current = inbound;
    };
    const take = () => {
      if (!readyRef.current || takingRef.current) return;
      const held = heldRef.current;
      if (held) {
        heldRef.current = null;
        deliver(held);
        return;
      }
      takingRef.current = true;
      void transport.takeInbound!()
        .then((inbound) => {
          if (inbound) deliver(inbound);
        })
        .catch((error: unknown) => console.warn("[mail] shared content could not be read", error))
        .finally(() => {
          takingRef.current = false;
        });
    };
    const unwatch = transport.watchInbound?.(take);
    take();
    return unwatch;
  }, [ready]);
}
