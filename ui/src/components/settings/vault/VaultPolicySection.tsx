import { useEffect, useState } from "react";
import { AlertTriangle } from "lucide-react";

import { Button } from "../../ui/button";
import { applyVaultPolicy, extractVaultError, getVaultPolicy } from "../../../lib/vault";

/** Edits the signed TOML policy. A tampered store is reported before the editor. */
export function VaultPolicySection() {
  const [toml, setToml] = useState("");
  const [integrity, setIntegrity] = useState<string | undefined>(undefined);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);

  useEffect(() => {
    let cancelled = false;
    void getVaultPolicy().then(
      (policy) => {
        if (cancelled) return;
        setToml(policy.toml);
        setIntegrity(policy.integrity);
      },
      (failure: unknown) => {
        if (!cancelled) setError(describe(failure));
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);

  const save = () => {
    if (busy) return;
    setBusy(true);
    setError(null);
    setSaved(false);
    void applyVaultPolicy(toml)
      .then((policy) => {
        setIntegrity(policy.integrity);
        setSaved(true);
      })
      .catch((failure: unknown) => setError(describe(failure)))
      .finally(() => setBusy(false));
  };

  return (
    <div className="space-y-3">
      {integrity ? (
        <div
          role="alert"
          data-testid="vault-policy-integrity"
          className="flex items-start gap-2 rounded-md bg-status-warning-container p-2 text-[11px] text-status-warning-on"
        >
          <AlertTriangle className="mt-0.5 size-3.5 shrink-0" aria-hidden />
          <div>
            <p className="font-medium">The stored policy failed its signature check ({integrity}).</p>
            <p className="mt-0.5">Until a valid policy is saved, every request stays on ask.</p>
          </div>
        </div>
      ) : null}
      <label className="block space-y-1 text-[11px]">
        <span className="text-muted-foreground">Policy TOML</span>
        <textarea
          value={toml}
          onChange={(event) => setToml(event.target.value)}
          data-testid="vault-policy-editor"
          aria-label="Policy TOML"
          rows={10}
          spellCheck={false}
          className="w-full rounded-md border border-input bg-background p-2 font-mono text-[11px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        />
      </label>
      <div className="flex items-center justify-end gap-2">
        {saved ? (
          <span role="status" data-testid="vault-policy-saved" className="text-[11px] text-muted-foreground">
            Policy saved.
          </span>
        ) : null}
        <Button
          type="button"
          size="sm"
          onClick={save}
          disabled={busy}
          data-testid="vault-policy-save"
          className="h-7 px-3 text-[11px]"
        >
          {busy ? "Saving..." : "Save policy"}
        </Button>
      </div>
      {error ? (
        <p role="alert" className="text-[11px] text-destructive">
          {error}
        </p>
      ) : null}
    </div>
  );
}

function describe(failure: unknown): string {
  const { code, message } = extractVaultError(failure);
  return message === code ? code : `${code}: ${message}`;
}
