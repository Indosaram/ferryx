// The phone app's own mail: whether an account exists on this phone, its unread count, and
// whether the store has to be reset before anyone can sign in again.
import { useCallback, useEffect, useRef, useState } from "react";
import { parseMailAccounts } from "../mail/common/mail/mail_onboarding_api";
import { createInboundRelay, type RelayedMailTransport } from "../mail/inboundRelay";
import { createMobileMailTransport } from "../mail/mobileMailTransport";
import { watchAccountSession } from "../mail/mailSync";
import { SCHEDULED_TAP_EVENT, takeMailOpenRequest } from "../mail/app/scheduled_link";
import { isMobileCompanion } from "../lib/clientRuntime";

/** `reset`: a store exists whose key is gone, so the accounts in it cannot be read. */
export type LocalMailState = "checking" | "none" | "ready" | "reset";

export interface LocalMail {
  /** Null everywhere but in the phone app. */
  readonly transport: RelayedMailTransport | null;
  readonly state: LocalMailState;
  /** An account exists on this phone, readable or not. */
  readonly hasAccounts: boolean;
  readonly unread: number;
  /** Deletes the unreadable store; only call after the user confirmed it. */
  readonly reset: () => Promise<void>;
}

/** `onOpenRequest` shows this phone's mail: something was shared to it or a mail notice tapped. */
export function useLocalMail(onOpenRequest: () => void): LocalMail {
  const [transport] = useState(() => (isMobileCompanion() ? createInboundRelay(createMobileMailTransport()) : null));
  const [state, setState] = useState<LocalMailState>(transport ? "checking" : "none");
  const [unread, setUnread] = useState(0);
  const sequenceRef = useRef(0);
  const onOpenRef = useRef(onOpenRequest);
  onOpenRef.current = onOpenRequest;

  const refresh = useCallback(async () => {
    if (!transport) return;
    const sequence = ++sequenceRef.current;
    // Never opens a store that does not exist, so a phone without mail gets no key.
    const status = await transport.status();
    if (sequence !== sequenceRef.current) return;
    if (!status.configured) {
      setState("none");
      setUnread(0);
      return;
    }
    const listed = await transport.call("ListAccounts", []);
    if (sequence !== sequenceRef.current) return;
    if (!listed.ok) {
      // A locked or failing store still holds accounts: keep Mail reachable so it can say why.
      setState(listed.error?.details?.needsReset === true ? "reset" : "ready");
      return;
    }
    const count = parseMailAccounts(listed.resultJson)?.length ?? 0;
    setState(count > 0 ? "ready" : "none");
    if (count === 0) {
      setUnread(0);
      return;
    }
    const summary = await transport.call("GetUnreadSummary", []);
    if (sequence !== sequenceRef.current || !summary.ok) return;
    const total = (JSON.parse(summary.resultJson) as { total_unread?: unknown } | null)?.total_unread;
    if (typeof total === "number") setUnread(Math.max(0, total));
  }, [transport]);

  useEffect(() => {
    if (!transport) return;
    const unsubscribe = transport.subscribe(
      (event) => {
        if (event.kind === "accountsChanged" || event.kind === "unreadChanged" || event.kind === "newMail") {
          void refresh();
        }
      },
      { passive: true },
    );
    void refresh();
    return () => {
      sequenceRef.current += 1;
      unsubscribe();
    };
  }, [transport, refresh]);

  // Decision sync runs with Mail closed, so a sign-out or account switch has to reach it here.
  useEffect(() => {
    if (!transport || state !== "ready") return;
    return watchAccountSession(transport);
  }, [transport, state]);

  // Without an account a share or link stays on disk until one is added.
  useEffect(() => {
    if (!transport || state !== "ready") return;
    return transport.startInbound(() => onOpenRef.current());
  }, [transport, state]);

  // A tapped mail notice: bring mail up (a due notice's prompt shows there). A tap that started the app waits
  // until the account is known.
  useEffect(() => {
    if (!transport || state !== "ready") return;
    const open = () => {
      if (takeMailOpenRequest()) onOpenRef.current();
    };
    window.addEventListener(SCHEDULED_TAP_EVENT, open);
    open();
    return () => window.removeEventListener(SCHEDULED_TAP_EVENT, open);
  }, [transport, state]);

  const reset = useCallback(async () => {
    if (!transport) return;
    await transport.resetStore(true);
    await refresh();
  }, [transport, refresh]);

  return { transport, state, hasAccounts: state === "ready" || state === "reset", unread, reset };
}
