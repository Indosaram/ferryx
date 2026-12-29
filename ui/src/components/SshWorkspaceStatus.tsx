import { Loader2 } from "lucide-react";
import { Button } from "./ui/button";

type SshWorkspaceStatusProps = {
  readonly hostLabel: string;
  readonly message: string;
  readonly error?: string;
  /** Said while still connecting, once that takes long; it brings the actions with it. */
  readonly slowNotice?: string;
  readonly onRetry: () => void;
  /** Opens Settings > Remote so a broken host can be fixed without hunting for the page. */
  readonly onOpenSettings?: () => void;
  readonly testId?: string;
  readonly errorTitle?: string;
  readonly retryLabel?: string;
  readonly settingsLabel?: string;
};

export function SshWorkspaceStatus({
  hostLabel,
  message,
  error,
  slowNotice,
  onRetry,
  onOpenSettings,
  testId = "ssh-workspace-status",
  errorTitle = "SSH connection failed",
  retryLabel = "Retry connection",
  settingsLabel = "Open SSH Settings",
}: SshWorkspaceStatusProps) {
  const detail = error ?? slowNotice;
  return (
    <div
      data-testid={testId}
      role="status"
      aria-live="polite"
      aria-busy={!error}
      className="flex h-full min-w-0 flex-1 flex-col items-center justify-center gap-3 overflow-auto bg-background p-6 text-center text-muted-foreground"
    >
      {!error && <Loader2 aria-hidden="true" className="size-5 shrink-0 animate-spin motion-reduce:animate-none" />}
      <p className="max-w-full break-words text-sm font-medium">{error ? errorTitle : message}</p>
      <p className="max-w-full break-words text-xs">{hostLabel}</p>
      {detail && (
        <>
          <p className="max-w-full select-text break-words text-xs">{detail}</p>
          <div className="flex flex-wrap items-center justify-center gap-2">
            <Button size="sm" variant="secondary" onClick={onRetry}>{retryLabel}</Button>
            {onOpenSettings ? (
              <Button size="sm" variant="outline" onClick={onOpenSettings}>{settingsLabel}</Button>
            ) : null}
          </div>
        </>
      )}
    </div>
  );
}
