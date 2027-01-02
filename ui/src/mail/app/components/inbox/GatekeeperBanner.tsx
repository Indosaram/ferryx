import { useCallback, useEffect, useRef, useState } from "react";
import { observeElementRect, useVirtualizer } from "@tanstack/react-virtual";
import { Check, ChevronDown, ChevronRight, ShieldCheck, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import * as api from "../../api";
import type { ScreenedSender } from "../../types";
import { Avatar } from "../ui/Avatar";
import { errorToastMessage, useToast } from "../ui/Toast";
import { cn } from "../../lib/utils";
import { listen } from "../../events";
import { tr } from "../../i18n/language";

export interface GatekeeperBannerProps {
  accountId?: string;
  onDecision?: (decision: "approved" | "blocked", sender: ScreenedSender) => void;
  onPreviewEmail?: (emailId: string) => void;
}

const VIRTUALIZE_THRESHOLD = 50;

export function GatekeeperBanner({
  accountId,
  onDecision,
  onPreviewEmail,
}: GatekeeperBannerProps) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [pending, setPending] = useState<ScreenedSender[]>([]);
  const [expanded, setExpanded] = useState(false);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const listRef = useRef<HTMLUListElement>(null);

  const shouldVirtualize = expanded && pending.length > VIRTUALIZE_THRESHOLD;
  const rowVirtualizer = useVirtualizer({
    count: shouldVirtualize ? pending.length : 0,
    getScrollElement: () => listRef.current,
    estimateSize: () => 56,
    overscan: 5,
    initialRect: { width: 400, height: 240 },
    observeElementRect: (instance, cb) =>
      observeElementRect(instance, (rect) => {
        if (rect.height > 0 || rect.width > 0) {
          cb(rect);
        }
      }),
  });

  const loadPending = useCallback(async () => {
    try {
      const items = await api.listGatekeeperPending(accountId);
      setPending(Array.isArray(items) ? items : []);
    } catch {
      // Backend might be initializing or mocked without Gatekeeper in older unit tests.
    }
  }, [accountId]);

  useEffect(() => {
    void loadPending();
  }, [loadPending]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void listen("gatekeeper-pending", () => {
      if (!disposed) {
        void loadPending();
      }
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {
        // Ignore event subscription errors in partial test mocks.
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [loadPending]);

  if (pending.length === 0) {
    return null;
  }

  const handleApprove = async (sender: ScreenedSender) => {
    const key = `${sender.account_id}:${sender.sender_email}`;
    setBusyKey(key);
    try {
      await api.approveSender(sender.account_id, sender.sender_email);
      setPending((prev) =>
        prev.filter(
          (item) =>
            !(item.account_id === sender.account_id && item.sender_email === sender.sender_email),
        ),
      );
      toast("success", t("gatekeeper.approved", "Sender approved"), sender.sender_email);
      onDecision?.("approved", sender);
    } catch (err) {
      toast(
        "error",
        errorToastMessage(
          err,
          t("gatekeeper.approveFailed", tr("Couldn't approve the sender.", "보낸 사람을 승인하지 못했습니다.")),
        ),
      );
    } finally {
      setBusyKey(null);
    }
  };

  const handleBlock = async (sender: ScreenedSender) => {
    const key = `${sender.account_id}:${sender.sender_email}`;
    setBusyKey(key);
    try {
      await api.blockSender(sender.account_id, sender.sender_email, true);
      setPending((prev) =>
        prev.filter(
          (item) =>
            !(item.account_id === sender.account_id && item.sender_email === sender.sender_email),
        ),
      );
      toast("success", t("gatekeeper.blocked", "Sender blocked"), sender.sender_email);
      onDecision?.("blocked", sender);
    } catch (err) {
      toast(
        "error",
        errorToastMessage(
          err,
          t("gatekeeper.blockFailed", tr("Couldn't block the sender.", "보낸 사람을 차단하지 못했습니다.")),
        ),
      );
    } finally {
      setBusyKey(null);
    }
  };

  return (
    <section
      data-testid="gatekeeper-banner"
      aria-label={t("gatekeeper.title", "Gatekeeper")}
      className="border-b border-border bg-card/70"
    >
      <button
        type="button"
        onClick={() => setExpanded((prev) => !prev)}
        aria-expanded={expanded}
        className="flex w-full items-center gap-2.5 px-3 py-2 text-left text-xs transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
      >
        <ShieldCheck className="h-4 w-4 shrink-0 text-primary" aria-hidden="true" />
        <span className="font-medium text-foreground">
          {t("gatekeeper.title", "Gatekeeper")}
        </span>
        <span className="inline-flex h-5 min-w-5 items-center justify-center rounded-full bg-secondary px-1.5 text-[11px] font-medium tabular-nums text-foreground">
          {pending.length}
        </span>
        <span className="min-w-0 flex-1 truncate text-muted-foreground">
          {pending.length === 1
            ? pending[0].sender_name || pending[0].sender_email
            : t("gatekeeper.pendingCount", {
                count: pending.length,
                defaultValue: "{{count}} new senders to screen",
              })}
        </span>
        {expanded ? (
          <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
        ) : (
          <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
        )}
      </button>

      {expanded && (
        <ul
          ref={listRef}
          className={cn(
            "max-h-60 overflow-y-auto border-t border-border",
            !shouldVirtualize && "divide-y divide-border",
          )}
        >
          {shouldVirtualize ? (
            <div
              style={{
                height: `${rowVirtualizer.getTotalSize()}px`,
                width: "100%",
                position: "relative",
              }}
            >
              {rowVirtualizer.getVirtualItems().map((virtualRow) => {
                const sender = pending[virtualRow.index];
                if (!sender) return null;
                const key = `${sender.account_id}:${sender.sender_email}`;
                const busy = busyKey === key;
                const previewId = sender.latest_email_id || sender.first_email_id;
                return (
                  <li
                    key={key}
                    style={{
                      position: "absolute",
                      top: 0,
                      left: 0,
                      width: "100%",
                      transform: `translateY(${virtualRow.start}px)`,
                    }}
                    className="flex items-center gap-2.5 border-b border-border px-3 py-2 text-xs hover:bg-surface-hover/60"
                  >
                    <Avatar
                      name={sender.sender_name ?? sender.sender_email}
                      email={sender.sender_email}
                      size="sm"
                      className="shrink-0"
                    />
                    <button
                      type="button"
                      disabled={!previewId || !onPreviewEmail}
                      onClick={() => previewId && onPreviewEmail?.(previewId)}
                      className={cn(
                        "min-w-0 flex-1 text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring rounded",
                        previewId && onPreviewEmail ? "cursor-pointer" : "cursor-default",
                      )}
                    >
                      <div className="flex items-center gap-1.5">
                        <span className="truncate font-medium text-foreground">
                          {sender.sender_name || sender.sender_email}
                        </span>
                        {sender.email_count > 1 && (
                          <span className="shrink-0 rounded bg-secondary px-1 text-[10px] tabular-nums text-muted-foreground">
                            {sender.email_count}
                          </span>
                        )}
                      </div>
                      <div className="truncate text-[11px] text-muted-foreground">
                        {sender.latest_subject || sender.sender_email}
                      </div>
                    </button>
                    <div className="flex shrink-0 items-center gap-1">
                      <button
                        type="button"
                        disabled={busy}
                        onClick={() => void handleApprove(sender)}
                        aria-label={t("gatekeeper.approveSender", {
                          sender: sender.sender_email,
                          defaultValue: "Approve {{sender}}",
                        })}
                        className="mail-pressable inline-flex h-7 items-center gap-1 rounded-md border border-border bg-background px-2 text-[11px] font-medium text-foreground transition-colors hover:bg-accent disabled:opacity-50"
                      >
                        <Check className="h-3.5 w-3.5 text-primary" aria-hidden="true" />
                        <span>{t("gatekeeper.approve", "Accept")}</span>
                      </button>
                      <button
                        type="button"
                        disabled={busy}
                        onClick={() => void handleBlock(sender)}
                        aria-label={t("gatekeeper.blockSender", {
                          sender: sender.sender_email,
                          defaultValue: "Block {{sender}}",
                        })}
                        className="mail-pressable inline-flex h-7 items-center gap-1 rounded-md border border-border bg-background px-2 text-[11px] font-medium text-muted-foreground transition-colors hover:border-destructive/40 hover:bg-destructive/10 hover:text-destructive disabled:opacity-50"
                      >
                        <X className="h-3.5 w-3.5" aria-hidden="true" />
                        <span>{t("gatekeeper.block", "Block")}</span>
                      </button>
                    </div>
                  </li>
                );
              })}
            </div>
          ) : (
            pending.map((sender) => {
              const key = `${sender.account_id}:${sender.sender_email}`;
              const busy = busyKey === key;
              const previewId = sender.latest_email_id || sender.first_email_id;
              return (
                <li
                  key={key}
                  className="flex items-center gap-2.5 px-3 py-2 text-xs hover:bg-surface-hover/60"
                >
                  <Avatar
                    name={sender.sender_name ?? sender.sender_email}
                    email={sender.sender_email}
                    size="sm"
                    className="shrink-0"
                  />
                  <button
                    type="button"
                    disabled={!previewId || !onPreviewEmail}
                    onClick={() => previewId && onPreviewEmail?.(previewId)}
                    className={cn(
                      "min-w-0 flex-1 text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring rounded",
                      previewId && onPreviewEmail ? "cursor-pointer" : "cursor-default",
                    )}
                  >
                    <div className="flex items-center gap-1.5">
                      <span className="truncate font-medium text-foreground">
                        {sender.sender_name || sender.sender_email}
                      </span>
                      {sender.email_count > 1 && (
                        <span className="shrink-0 rounded bg-secondary px-1 text-[10px] tabular-nums text-muted-foreground">
                          {sender.email_count}
                        </span>
                      )}
                    </div>
                    <div className="truncate text-[11px] text-muted-foreground">
                      {sender.latest_subject || sender.sender_email}
                    </div>
                  </button>
                  <div className="flex shrink-0 items-center gap-1">
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => void handleApprove(sender)}
                      aria-label={t("gatekeeper.approveSender", {
                        sender: sender.sender_email,
                        defaultValue: "Approve {{sender}}",
                      })}
                      className="mail-pressable inline-flex h-7 items-center gap-1 rounded-md border border-border bg-background px-2 text-[11px] font-medium text-foreground transition-colors hover:bg-accent disabled:opacity-50"
                    >
                      <Check className="h-3.5 w-3.5 text-primary" aria-hidden="true" />
                      <span>{t("gatekeeper.approve", "Accept")}</span>
                    </button>
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => void handleBlock(sender)}
                      aria-label={t("gatekeeper.blockSender", {
                        sender: sender.sender_email,
                        defaultValue: "Block {{sender}}",
                      })}
                      className="mail-pressable inline-flex h-7 items-center gap-1 rounded-md border border-border bg-background px-2 text-[11px] font-medium text-muted-foreground transition-colors hover:border-destructive/40 hover:bg-destructive/10 hover:text-destructive disabled:opacity-50"
                    >
                      <X className="h-3.5 w-3.5" aria-hidden="true" />
                      <span>{t("gatekeeper.block", "Block")}</span>
                    </button>
                  </div>
                </li>
              );
            })
          )}
        </ul>
      )}
    </section>
  );
}
