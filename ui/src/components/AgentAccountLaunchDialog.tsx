// The new-tab menu's "choose account" launch: the owner picks which account profile this one
// launch is for, then the agent starts through the normal launch path.
import { useEffect, useRef, useState } from "react";

import { agentAccountsApi, PROVIDER_LABEL, type AccountProvider, type AgentAccountProfile } from "../lib/agentAccounts";
import { AgentAccountPicker } from "./AgentAccountPicker";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "./ui/dialog";

export type LaunchableAgent = { name: string; command: string; args: string };

/** The account provider an agent launches with, or null when accounts do not apply to it. */
export function accountProviderOf(agentName: string): AccountProvider | null {
  const name = agentName.trim().toLowerCase();
  return name === "claude" || name === "codex" ? name : null;
}

export function AgentAccountLaunchDialog({
  agent,
  provider,
  onLaunch,
  onClose,
  loadProfiles = () => agentAccountsApi.list().then((view) => view.profiles),
}: {
  agent: LaunchableAgent;
  provider: AccountProvider;
  onLaunch: (agent: LaunchableAgent, accountId: string | null) => void;
  onClose: () => void;
  loadProfiles?: () => Promise<readonly AgentAccountProfile[]>;
}) {
  const [profiles, setProfiles] = useState<readonly AgentAccountProfile[]>([]);
  const [error, setError] = useState<string | null>(null);
  const loadRef = useRef(loadProfiles);
  useEffect(() => {
    let live = true;
    loadRef.current().then(
      (next) => {
        if (live) setProfiles(next);
      },
      () => {
        if (live) setError("Saved accounts could not be read; the default account is used.");
      },
    );
    return () => {
      live = false;
    };
  }, []);

  return (
    <Dialog open onOpenChange={(open) => (!open ? onClose() : undefined)}>
      <DialogContent data-testid="agent-account-launch-dialog">
        <DialogTitle>{`Launch ${PROVIDER_LABEL[provider]}`}</DialogTitle>
        <DialogDescription>Choose the account for this launch.</DialogDescription>
        {error ? (
          <p role="alert" className="text-xs text-status-warning">
            {error}
          </p>
        ) : null}
        <AgentAccountPicker
          provider={provider}
          profiles={profiles}
          onLaunch={(accountId) => {
            onClose();
            onLaunch(agent, accountId);
          }}
        />
      </DialogContent>
    </Dialog>
  );
}
