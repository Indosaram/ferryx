import { useEffect, useState } from "react";
import { AlertTriangle, Eye, EyeOff } from "lucide-react";

import { AlertText, MicroButton } from "../primitives";
import {
  extractVaultError,
  resolveVaultItem,
  revealVaultSecret,
  type VaultItemKind,
  type VaultItemVersionSummary,
  type VaultResolveMode,
  type VaultResolveOutcome,
  type VaultSecretSummary,
} from "../../../lib/vault";

const KIND_LABEL: Record<VaultItemKind, string> = {
  login: "Login",
  api_key: "API key",
  note: "Note",
  ssh_key: "SSH key",
};

export type VaultItemConflictPanelProps = {
  item: VaultSecretSummary;
  versions: VaultItemVersionSummary[];
  deviceNames?: Record<string, string>;
  onResolved: (outcome: VaultResolveOutcome, mode: VaultResolveMode) => void;
  onError?: (error: string) => void;
};

/**
 * Displays concurrent versions ("Two versions" / "N versions") of one vault item and lets the
 * owner resolve them with Keep this, Keep other, or Keep both.
 *
 * Security invariant: secret values are NEVER rendered in the comparison by default. Only an
 * explicit owner click on Reveal — after the broker's OS presence confirmation succeeds — reveals
 * the current secret, and the value is cleared on Hide, resolution, or unmount.
 */
const REVEAL_MS = 20_000;

export function VaultItemConflictPanel({
  item,
  versions,
  deviceNames,
  onResolved,
  onError,
}: VaultItemConflictPanelProps) {
  const [busyMode, setBusyMode] = useState<string | null>(null);
  const [revealing, setRevealing] = useState(false);
  const [revealedSecret, setRevealedSecret] = useState<string | null>(null);
  const [localError, setLocalError] = useState<string | null>(null);

  useEffect(() => {
    if (revealedSecret === null) return;
    const timer = window.setTimeout(() => setRevealedSecret(null), REVEAL_MS);
    return () => window.clearTimeout(timer);
  }, [revealedSecret]);

  useEffect(() => {
    return () => {
      setRevealedSecret(null);
    };
  }, []);

  if (versions.length < 2) return null;

  const heading = versions.length === 2 ? "Two versions" : `${versions.length} versions`;
  const [thisVersion, otherVersion] = versions;

  const resolve = (rev: string, mode: VaultResolveMode, key: string) => {
    if (busyMode) return;
    setBusyMode(key);
    setLocalError(null);
    void resolveVaultItem(item.id, rev, mode)
      .then(
        (outcome) => {
          setRevealedSecret(null);
          onResolved(outcome, mode);
        },
        (failure: unknown) => {
          const text = describe(failure);
          setLocalError(text);
          onError?.(text);
        },
      )
      .finally(() => setBusyMode(null));
  };

  const reveal = () => {
    if (revealing) return;
    setRevealing(true);
    setLocalError(null);
    void revealVaultSecret(item.id)
      .then(
        (secret) => setRevealedSecret(secret),
        (failure: unknown) => {
          setRevealedSecret(null);
          setLocalError(describe(failure));
        },
      )
      .finally(() => setRevealing(false));
  };

  return (
    <div
      data-testid="vault-conflict-panel"
      className="mt-2 space-y-3 rounded-md border border-border bg-panel/60 p-3 text-[13px]"
    >
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="flex min-w-0 items-start gap-2">
          <AlertTriangle
            className="mt-0.5 size-4 shrink-0 text-status-warning-on"
            aria-hidden
          />
          <div className="min-w-0">
            <div data-testid="vault-conflict-heading" className="font-semibold text-foreground">
              {heading}
            </div>
            <p className="text-[12px] text-muted-foreground">
              Edited on more than one device before syncing. Compare metadata below and choose what to keep.
            </p>
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-1.5">
          {revealedSecret === null ? (
            <MicroButton
              type="button"
              variant="outline"
              disabled={revealing}
              onClick={reveal}
              data-testid="vault-conflict-reveal"
              className="gap-1"
            >
              <Eye className="size-3" aria-hidden />
              {revealing ? "Confirming..." : "Reveal secret"}
            </MicroButton>
          ) : (
            <MicroButton
              type="button"
              variant="outline"
              onClick={() => setRevealedSecret(null)}
              data-testid="vault-conflict-hide-secret"
              className="gap-1"
            >
              <EyeOff className="size-3" aria-hidden />
              Hide secret
            </MicroButton>
          )}
        </div>
      </div>

      {revealedSecret !== null ? (
        <div
          data-testid="vault-conflict-revealed-secret"
          className="rounded border border-border bg-background px-2.5 py-2 font-mono text-[12px] break-all text-foreground"
        >
          {revealedSecret}
        </div>
      ) : null}

      <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
        {versions.map((version, index) => {
          const label =
            index === 0 ? "This version" : index === 1 ? "Other version" : `Version ${index + 1}`;
          const writerLabel = deviceNames?.[version.writer] ?? version.writer;
          return (
            <div
              key={version.rev}
              data-testid="vault-conflict-version"
              data-rev={version.rev}
              className="min-w-0 space-y-1.5 rounded-md border border-border/70 bg-background p-2.5"
            >
              <div className="flex flex-wrap items-center justify-between gap-1">
                <span className="font-medium text-foreground">{label}</span>
                <span className="text-[12px] text-muted-foreground">
                  {formatEditedAt(version.editedAt)}
                </span>
              </div>
              <dl className="grid grid-cols-[auto_1fr] gap-x-2 gap-y-1 text-[12px]">
                <dt className="text-muted-foreground">Title</dt>
                <dd className="min-w-0 truncate font-medium text-foreground">
                  {version.title ?? "(untitled)"}
                </dd>
                <dt className="text-muted-foreground">Kind</dt>
                <dd className="min-w-0 truncate text-foreground">
                  {version.kind ? KIND_LABEL[version.kind] : "Unknown"}
                </dd>
                <dt className="text-muted-foreground">Origin</dt>
                <dd className="min-w-0 truncate text-foreground">{version.origin ?? "—"}</dd>
                <dt className="text-muted-foreground">Tags</dt>
                <dd className="min-w-0 break-words text-foreground">
                  {version.tags.length > 0 ? version.tags.join(", ") : "None"}
                </dd>
                <dt className="text-muted-foreground">Device</dt>
                <dd className="min-w-0 truncate font-mono text-foreground">{writerLabel}</dd>
                <dt className="text-muted-foreground">Secret</dt>
                <dd
                  data-testid="vault-conflict-secret-masked"
                  className="min-w-0 text-muted-foreground italic"
                >
                  Hidden — confirmation required
                </dd>
              </dl>
              {versions.length > 2 ? (
                <div className="pt-1">
                  <MicroButton
                    type="button"
                    variant="outline"
                    disabled={busyMode !== null}
                    onClick={() => resolve(version.rev, "one", `keep-${version.rev}`)}
                    data-testid={`vault-conflict-keep-${index}`}
                  >
                    Keep this version
                  </MicroButton>
                </div>
              ) : null}
            </div>
          );
        })}
      </div>

      <div className="flex flex-wrap items-center justify-end gap-2">
        {versions.length === 2 ? (
          <>
            <MicroButton
              type="button"
              variant="outline"
              disabled={busyMode !== null}
              onClick={() => resolve(thisVersion.rev, "one", "keep-this")}
              data-testid="vault-conflict-keep-this"
            >
              {busyMode === "keep-this" ? "Keeping..." : "Keep this"}
            </MicroButton>
            <MicroButton
              type="button"
              variant="outline"
              disabled={busyMode !== null}
              onClick={() => resolve(otherVersion.rev, "one", "keep-other")}
              data-testid="vault-conflict-keep-other"
            >
              {busyMode === "keep-other" ? "Keeping..." : "Keep other"}
            </MicroButton>
            <MicroButton
              type="button"
              disabled={busyMode !== null}
              onClick={() => resolve(thisVersion.rev, "both", "keep-both")}
              data-testid="vault-conflict-keep-both"
            >
              {busyMode === "keep-both" ? "Saving..." : "Keep both"}
            </MicroButton>
          </>
        ) : (
          <MicroButton
            type="button"
            disabled={busyMode !== null}
            onClick={() => resolve(thisVersion.rev, "both", "keep-both")}
            data-testid="vault-conflict-keep-both"
          >
            {busyMode === "keep-both" ? "Saving..." : "Keep both"}
          </MicroButton>
        )}
      </div>

      {localError ? <AlertText>{localError}</AlertText> : null}
    </div>
  );
}

function formatEditedAt(epochSeconds: number): string {
  if (!Number.isFinite(epochSeconds) || epochSeconds <= 0) return "Unknown time";
  const date = new Date(epochSeconds * 1000);
  if (Number.isNaN(date.getTime())) return "Unknown time";
  return date.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function describe(failure: unknown): string {
  const { code, message } = extractVaultError(failure);
  return message === code ? code : `${code}: ${message}`;
}
