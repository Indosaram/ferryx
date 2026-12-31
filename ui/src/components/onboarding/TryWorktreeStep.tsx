import { useRef, useState } from "react";
import { GitBranch } from "lucide-react";

import type { ResolvedAgent } from "../../lib/agentsSettings";
import { getHostPlatform } from "../../lib/platform";
import { createWorktree, toIpcError, type RegisteredProject } from "../../lib/tauri";
import { toastError } from "../../lib/toastError";
import type { Worktree } from "../../lib/types";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import type { WorktreeAgentLaunch } from "../ProjectDialogs";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { getAgentInstallCommand } from "./agentInstallCommands";

/** Slug of the worktree the first-run step creates; the backend derives its branch and path. */
export const TRY_WORKTREE_SLUG = "try-ferryx";
/** Slugs tried when an earlier run already left try-ferryx behind: try-ferryx-2 ... try-ferryx-9. */
const MAX_TRY_SLUG_ATTEMPTS = 9;

/**
 * The agent a new agent tab starts with, mirroring the TabBar new-tab menu
 * (TabBar.tsx, the `launchable` list): enabled and available agents, the default
 * first when set (and not "none"), otherwise the first in detection order.
 */
export function firstRunAgent(
  agents: ReadonlyArray<ResolvedAgent>,
  defaultAgentId: string | null,
): ResolvedAgent | null {
  const launchable = agents.filter((agent) => agent.enabled !== false && agent.available !== false);
  const preferred =
    defaultAgentId && defaultAgentId !== "none"
      ? launchable.find((agent) => agent.name === defaultAgentId)
      : undefined;
  return preferred ?? launchable[0] ?? null;
}

export type TryWorktreeStepProps = {
  /** Null when setup has no local project yet; the step then only explains how to get one. */
  project: RegisteredProject | null;
  agents: ReadonlyArray<ResolvedAgent>;
  defaultAgentId: string | null;
  /** The Add Worktree dialog's post-create path: open the tab, then start the agent. */
  onCreated: (worktree: Worktree, launch?: WorktreeAgentLaunch) => void | Promise<void>;
  onFinish: () => void;
  /** Reports an in-flight create so the wizard footer (whose Continue is this step's Skip) waits. */
  onBusyChange?: (busy: boolean) => void;
};

function agentLabel(name: string): string {
  return name.charAt(0).toUpperCase() + name.slice(1);
}

export function TryWorktreeStep(props: TryWorktreeStepProps): JSX.Element {
  const { project, agents, defaultAgentId, onCreated, onFinish, onBusyChange } = props;
  const [creating, setCreatingState] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  const [notGit, setNotGit] = useState(project?.gitRoot === null);
  const setCreating = (busy: boolean) => {
    setCreatingState(busy);
    onBusyChange?.(busy);
  };
  const inFlight = useRef(false);

  const agent = firstRunAgent(agents, defaultAgentId);
  const hostPlatform = getHostPlatform();
  const installHelp = agent
    ? []
    : agents.flatMap((candidate) => {
        if (candidate.custom) return [];
        const command = getAgentInstallCommand(candidate.name, hostPlatform);
        return command ? [{ name: candidate.name, command }] : [];
      });

  if (!project) {
    return (
      <p data-testid="onboarding-try-no-project" className="text-[12px] leading-relaxed text-muted-foreground">
        {tr(
          "Add a local Git project in the First project step to try a worktree here, or skip this step. You can create worktrees any time from the sidebar.",
          "여기서 워크트리를 사용해 보려면 첫 번째 프로젝트 단계에서 로컬 Git 프로젝트를 추가하거나 이 단계를 건너뛰세요. 사이드바에서 언제든 워크트리를 만들 수 있습니다.",
        )}
      </p>
    );
  }

  const handleTry = async () => {
    if (inFlight.current) return;
    inFlight.current = true;
    setCreating(true);
    setError(null);
    let worktree: Worktree | null = null;
    try {
      // A re-run of setup (or an earlier try) may have left try-ferryx behind; the backend
      // reports a taken path or a leftover branch as WORKTREE_ALREADY_EXISTS, so take the next free slug.
      for (let attempt = 1; worktree === null; attempt += 1) {
        const slug = attempt === 1 ? TRY_WORKTREE_SLUG : `${TRY_WORKTREE_SLUG}-${attempt}`;
        try {
          worktree = await createWorktree({
            workspaceId: project.workspaceId,
            worktree: { wsId: project.workspaceId, slug },
            baseRef: "HEAD",
          });
        } catch (cause) {
          if (toIpcError(cause).code !== "WORKTREE_ALREADY_EXISTS" || attempt >= MAX_TRY_SLUG_ATTEMPTS) throw cause;
        }
      }
    } catch (cause) {
      // WorktreeError::NotAGitRepository reaches the UI as INVALID_REPO_ROOT (ipc/error.rs).
      if (toIpcError(cause).code === "INVALID_REPO_ROOT") setNotGit(true);
      else setError(plainError(cause, tr("Could not create the worktree.", "워크트리를 만들지 못했습니다.")));
      inFlight.current = false;
      setCreating(false);
      return;
    }
    // The worktree exists now: a failure to open its tab or start the agent is reported,
    // but setup still finishes so a retry cannot trip over the worktree just created.
    try {
      await onCreated(worktree, agent ? { agentId: agent.name } : undefined);
    } catch (cause) {
      toastError(
        cause,
        tr("The worktree was created, but the agent did not start.", "워크트리는 만들었지만 에이전트를 시작하지 못했습니다."),
      );
    }
    inFlight.current = false;
    onBusyChange?.(false);
    onFinish();
  };

  return (
    <div className="grid gap-3">
      <div className="flex items-center gap-3 rounded-md border border-border px-4 py-3">
        <div className="size-8 rounded-md bg-accent/60 grid place-items-center shrink-0">
          <GitBranch className="size-4 text-foreground" />
        </div>
        <div className="min-w-0 flex-1">
          <div className="truncate text-[13px] font-medium text-foreground">{project.workspaceId}</div>
          <div className="mt-0.5 truncate text-[12px] text-muted-foreground">{project.repoRoot}</div>
        </div>
      </div>

      {notGit ? (
        <p data-testid="onboarding-try-not-git" className="text-[12px] leading-relaxed text-muted-foreground">
          {tr(
            "This folder is not a Git repository, so Ferryx cannot create a worktree in it. Skip this step; terminals still work in the folder.",
            "이 폴더는 Git 저장소가 아니므로 Ferryx가 워크트리를 만들 수 없습니다. 이 단계를 건너뛰세요. 이 폴더에서도 터미널은 정상적으로 작동합니다.",
          )}
        </p>
      ) : (
        <>
          <p className="text-[12px] leading-relaxed text-muted-foreground">
            {agent
              ? tr(
                  `Creates a worktree named ${TRY_WORKTREE_SLUG} (or the next free name) from HEAD and starts ${agentLabel(agent.name)} in a new tab.`,
                  `HEAD에서 ${TRY_WORKTREE_SLUG}(또는 사용 가능한 다음 이름) 워크트리를 만들고 새 탭에서 ${agentLabel(agent.name)}를 시작합니다.`,
                )
              : tr(
                  `Creates a worktree named ${TRY_WORKTREE_SLUG} (or the next free name) from HEAD with a shell. No coding agent is installed yet.`,
                  `HEAD에서 ${TRY_WORKTREE_SLUG}(또는 사용 가능한 다음 이름) 워크트리를 셸과 함께 만듭니다. 아직 설치된 코딩 에이전트가 없습니다.`,
                )}
          </p>
          {installHelp.length > 0 ? (
            <div data-testid="onboarding-try-install-help" className="grid gap-1.5 rounded-md border border-border bg-background/40 p-3">
              {installHelp.map((entry) => (
                <div key={entry.name} className="flex items-center gap-2">
                  <span className="w-20 shrink-0 truncate text-[12px] font-medium text-foreground">{entry.name}</span>
                  <code className="selectable min-w-0 flex-1 truncate rounded bg-muted px-1.5 py-0.5 font-mono text-[11px] text-muted-foreground" title={entry.command}>
                    {entry.command}
                  </code>
                </div>
              ))}
            </div>
          ) : null}
        </>
      )}

      {error ? (
        <ErrorNote error={error} data-testid="onboarding-try-error" />
      ) : null}

      {notGit ? null : (
        <div className="flex items-center gap-2">
          <Button size="sm" data-testid="onboarding-try-create" disabled={creating} onClick={() => void handleTry()}>
            {agent
              ? tr(`Create a worktree and start ${agentLabel(agent.name)}`, `워크트리를 만들고 ${agentLabel(agent.name)} 시작`)
              : tr("Create a worktree", "워크트리 만들기")}
          </Button>
        </div>
      )}
    </div>
  );
}
