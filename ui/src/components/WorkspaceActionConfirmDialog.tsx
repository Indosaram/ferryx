import { useEffect, useState } from "react";
import { Play, ShieldAlert, TerminalSquare } from "lucide-react";

import type { WorkspaceAction, WorkspaceActionsManifest } from "../lib/tauri";
import {
  actionCategoryLabel,
  formatWorkspaceActionCommand,
  resolveWorkspaceActionCwd,
} from "../lib/workspaceActions";

export type WorkspaceActionConfirmDialogProps = {
  action: WorkspaceAction;
  manifest: WorkspaceActionsManifest;
  projectLabel: string;
  repoTrusted: boolean;
  onCancel: () => void;
  /** Runs the action explicitly in a terminal pane; `trustManifest` records trust for this digest. */
  onConfirm: (options: { trustManifest: boolean }) => void;
};

/**
 * Explicit pre-execution confirmation dialog for a declarative `.ferryx/actions.json` action.
 * Shows the exact executable, explicit arguments, working directory, and manifest source so
 * repository-defined commands never execute silently or via hidden shell interpolation.
 */
export function WorkspaceActionConfirmDialog({
  action,
  manifest,
  projectLabel,
  repoTrusted,
  onCancel,
  onConfirm,
}: WorkspaceActionConfirmDialogProps) {
  const [trustManifest, setTrustManifest] = useState(false);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      onCancel();
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [onCancel]);

  const commandPreview = formatWorkspaceActionCommand(action.command, action.args);
  let resolvedCwd = manifest.rootPath;
  try {
    resolvedCwd = resolveWorkspaceActionCwd(manifest.rootPath, action.cwdRelative);
  } catch {
    resolvedCwd = manifest.rootPath;
  }

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4 backdrop-blur-sm"
      onMouseDown={onCancel}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label={`Run workspace action ${action.label}`}
        data-testid="workspace-action-confirm-dialog"
        className="w-full max-w-lg animate-enter overflow-hidden rounded-xl border border-border bg-popover shadow-elevation-4"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <header className="flex items-center justify-between gap-2 border-b border-border px-4 py-3">
          <div className="flex min-w-0 items-center gap-2">
            <TerminalSquare aria-hidden="true" className="size-4 shrink-0 text-primary" />
            <h2 className="truncate text-sm font-semibold text-foreground">{action.label}</h2>
          </div>
          <span className="shrink-0 rounded-full border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-muted-foreground">
            {actionCategoryLabel(action.category)}
          </span>
        </header>

        <div className="selectable space-y-3 p-4 text-xs">
          {action.description ? (
            <p className="text-muted-foreground" data-testid="workspace-action-description">
              {action.description}
            </p>
          ) : null}

          {!repoTrusted ? (
            <div
              data-testid="workspace-action-untrusted-notice"
              className="flex items-start gap-2 rounded-md border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-amber-700 dark:text-amber-300"
            >
              <ShieldAlert aria-hidden="true" className="mt-0.5 size-4 shrink-0" />
              <div>
                Declared by <span className="font-mono">.ferryx/actions.json</span> in{" "}
                <span className="font-medium">{projectLabel}</span>. Review the exact command before
                running it in a terminal pane.
              </div>
            </div>
          ) : null}

          <div className="space-y-1.5">
            <div className="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
              Command (explicit argv, no shell interpolation)
            </div>
            <pre
              data-testid="workspace-action-command-preview"
              className="overflow-x-auto rounded-md border border-border bg-muted/60 px-3 py-2 font-mono text-[12px] text-foreground whitespace-pre-wrap break-all"
            >
              {commandPreview}
            </pre>
            {action.args.length > 0 ? (
              <div className="flex flex-wrap items-center gap-1 text-[11px] text-muted-foreground">
                <span>Executable:</span>
                <code className="rounded bg-muted px-1.5 py-0.5 font-mono text-foreground">
                  {action.command}
                </code>
                <span>Args:</span>
                {action.args.map((arg, index) => (
                  <code
                    key={`${index}-${arg}`}
                    data-testid={`workspace-action-arg-${index}`}
                    className="rounded bg-muted px-1.5 py-0.5 font-mono text-foreground"
                  >
                    {arg}
                  </code>
                ))}
              </div>
            ) : null}
          </div>

          <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 rounded-md border border-border/60 bg-background/40 px-3 py-2">
            <dt className="font-medium text-muted-foreground">Working dir</dt>
            <dd
              data-testid="workspace-action-cwd"
              className="truncate font-mono text-foreground"
              title={resolvedCwd}
            >
              {resolvedCwd}
              {action.cwdRelative ? (
                <span className="ml-1.5 text-muted-foreground">({action.cwdRelative})</span>
              ) : null}
            </dd>
            {manifest.sourcePath ? (
              <>
                <dt className="font-medium text-muted-foreground">Manifest</dt>
                <dd className="truncate font-mono text-muted-foreground" title={manifest.sourcePath}>
                  {manifest.sourcePath}
                </dd>
              </>
            ) : null}
          </dl>

          {!repoTrusted && manifest.digest ? (
            <label className="flex cursor-pointer items-start gap-2 rounded-md border border-border/60 px-3 py-2 text-muted-foreground hover:bg-accent/40">
              <input
                type="checkbox"
                data-testid="workspace-action-trust-checkbox"
                checked={trustManifest}
                onChange={(event) => setTrustManifest(event.target.checked)}
                className="mt-0.5"
              />
              <span>
                Trust this exact <span className="font-mono">.ferryx/actions.json</span> for actions
                that set <span className="font-mono">confirm: false</span> (edits reset trust).
              </span>
            </label>
          ) : null}

          <div className="flex items-center justify-end gap-2 pt-1">
            <button
              type="button"
              data-testid="workspace-action-confirm-cancel"
              onClick={onCancel}
              className="rounded-md px-3 py-2 text-muted-foreground hover:bg-accent hover:text-foreground"
            >
              Cancel
            </button>
            <button
              type="button"
              data-testid="workspace-action-confirm-run"
              onClick={() => onConfirm({ trustManifest })}
              className="inline-flex items-center gap-1.5 rounded-md bg-primary px-3 py-2 font-semibold text-primary-foreground hover:bg-primary/90"
            >
              <Play aria-hidden="true" className="size-3.5" />
              Run in terminal
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
