import { useEffect, useRef } from "react";

import type { ActivityMode } from "./sidebarPersistence";
import type { AttentionKey, NavigationTarget } from "./attentionTypes";
import {
  dispatchAttentionAction,
  isTauriRuntime,
  markAttentionNavigationReady,
  onAttentionNavigate,
} from "./tauri";
import { requestOpenMailEmail, type MailOpenTarget } from "../mail/shellTransport";

export interface AttentionNavigationHandlers {
  readonly onSelectActivityMode: (mode: ActivityMode) => void;
  readonly onNavigateSession: (target: Extract<NavigationTarget, { type: "session" }>) => void;
  readonly onNavigateMail?: (target: MailOpenTarget) => void;
  readonly onNavigateBrowserApproval?: (target: Extract<NavigationTarget, { type: "browserApproval" }>) => void;
  readonly onNavigateSupervisorChat?: (target: Extract<NavigationTarget, { type: "supervisorChat" }>) => void;
  readonly onNavigateSupervisorDecision?: (target: Extract<NavigationTarget, { type: "supervisorDecision" }>) => void;
  readonly onError?: (error: unknown) => void;
}

function keyForNavigationTarget(target: NavigationTarget): AttentionKey | null {
  switch (target.type) {
    case "session":
      return {
        type: "session",
        hostId: target.hostId,
        backendSessionId: target.backendSessionId,
      };
    case "mail":
      return {
        type: "mail",
        accountId: target.accountId,
        emailId: target.emailId,
      };
    case "browserApproval":
      return {
        type: "browserApproval",
        approvalId: target.approvalId,
      };
    case "supervisorChat":
      return {
        type: "supervisorChat",
        threadId: target.threadId,
      };
    case "supervisorDecision":
      return null;
  }
}

export function routeAttentionNavigation(
  target: NavigationTarget,
  handlers: AttentionNavigationHandlers,
): void {
  const key = keyForNavigationTarget(target);
  if (key) {
    void dispatchAttentionAction({ type: "acknowledge", key }).catch((err) => handlers.onError?.(err));
  }

  switch (target.type) {
    case "session":
      handlers.onSelectActivityMode("worktrees");
      handlers.onNavigateSession(target);
      break;
    case "mail":
      handlers.onSelectActivityMode("mail");
      if (handlers.onNavigateMail) {
        handlers.onNavigateMail({ accountId: target.accountId, emailId: target.emailId });
      } else {
        requestOpenMailEmail({ accountId: target.accountId, emailId: target.emailId });
      }
      break;
    case "browserApproval":
      handlers.onSelectActivityMode("browser");
      handlers.onNavigateBrowserApproval?.(target);
      break;
    case "supervisorChat":
      handlers.onSelectActivityMode("supervisor");
      handlers.onNavigateSupervisorChat?.(target);
      break;
    case "supervisorDecision":
      handlers.onSelectActivityMode("supervisor");
      handlers.onNavigateSupervisorDecision?.(target);
      break;
  }
}

/**
 * Registers `attention_navigate` on EVERY app window (not `isPrimary`-only),
 * signals cold-boot readiness once the listener is attached, and routes OS
 * notification clicks to the target activity mode, workspace, tab, and pane.
 */
export function useAttentionNavigation(
  handlers: AttentionNavigationHandlers,
  enabled: boolean = isTauriRuntime(),
): void {
  const handlersRef = useRef(handlers);
  handlersRef.current = handlers;

  useEffect(() => {
    if (!enabled) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;

    void onAttentionNavigate((target) => {
      if (disposed) return;
      routeAttentionNavigation(target, handlersRef.current);
    }).then(
      (stop) => {
        if (disposed) {
          stop();
          return;
        }
        unlisten = stop;
        void markAttentionNavigationReady().catch((err) => handlersRef.current.onError?.(err));
      },
      (err) => {
        handlersRef.current.onError?.(err);
      },
    );

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [enabled]);
}
