import { useCallback, useEffect, useState } from "react";

import { Input } from "../../ui/input";
import { AlertText, MicroButton } from "../primitives";
import {
  connectVaultProvider,
  describeVaultError,
  disconnectVaultProvider,
  listVaultProviders,
  lockBitwarden,
  unlockBitwarden,
  type VaultProvider,
} from "../../../lib/vault";
import { VAULT_PROVIDER_LABEL } from "./VaultItemFields";

const PROGRAM = { onepassword: "op", bitwarden: "bw" } as const;

/** Password managers whose items agents may use through this vault. */
export function VaultProvidersSection() {
  const [providers, setProviders] = useState<VaultProvider[]>([]);
  const [loading, setLoading] = useState(true);
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(
    () => listVaultProviders().then(setProviders, (failure: unknown) => setError(describeVaultError(failure))),
    [],
  );

  useEffect(() => {
    void load().finally(() => setLoading(false));
    return () => setPassword("");
  }, [load]);

  const run = (action: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    void action()
      .then(load, (failure: unknown) => setError(describeVaultError(failure)))
      .finally(() => {
        setPassword("");
        setBusy(false);
      });
  };

  return (
    <div className="space-y-3">
      <p className="text-[13px] text-muted-foreground">
        Connected managers keep the values. Ferryx reads one only after you approve its use.
      </p>
      <div className="divide-y divide-border/40 border-t border-border">
        {loading ? (
          <p className="py-3 text-center text-[13px] text-muted-foreground">Loading password managers...</p>
        ) : !providers.length && !error ? (
          <p className="py-3 text-center text-[13px] text-muted-foreground">No password managers available.</p>
        ) : null}
        {providers.map((provider) => (
          <div key={provider.kind} data-testid={`vault-provider-${provider.kind}`} className="space-y-2 py-3 text-[13px]">
            <div className="flex flex-wrap items-center gap-2">
              <div className="min-w-0 flex-1">
                <div className="font-medium">{VAULT_PROVIDER_LABEL[provider.kind]}</div>
                <div className="break-all text-muted-foreground">{describeState(provider)}</div>
              </div>
              {provider.connected ? (
                <MicroButton
                  type="button"
                  variant="outline"
                  disabled={busy}
                  onClick={() => run(() => disconnectVaultProvider(provider.kind))}
                >
                  Disconnect
                </MicroButton>
              ) : (
                <MicroButton
                  type="button"
                  disabled={busy || !provider.availablePath}
                  onClick={() => run(() => connectVaultProvider(provider.kind))}
                >
                  Connect
                </MicroButton>
              )}
            </div>
            {provider.connected && provider.unlocked === true ? (
              <MicroButton type="button" variant="outline" disabled={busy} onClick={() => run(lockBitwarden)}>
                Lock
              </MicroButton>
            ) : null}
            {provider.connected && provider.unlocked === false ? (
              <form
                className="flex flex-wrap gap-2"
                onSubmit={(event) => {
                  event.preventDefault();
                  run(() => unlockBitwarden(password));
                }}
              >
                <Input
                  type="password"
                  value={password}
                  onChange={(event) => setPassword(event.target.value)}
                  aria-label="Bitwarden master password"
                  placeholder="Master password"
                  autoComplete="off"
                  className="h-8 text-[13px]"
                />
                <MicroButton type="submit" disabled={busy || !password} className="h-8">
                  Unlock
                </MicroButton>
              </form>
            ) : null}
          </div>
        ))}
      </div>
      {error ? <AlertText>{error}</AlertText> : null}
    </div>
  );
}

function describeState(provider: VaultProvider): string {
  if (!provider.connected) {
    return provider.availablePath
      ? `Found at ${provider.availablePath}`
      : `Install its command-line program (${PROGRAM[provider.kind]}) to connect.`;
  }
  const lock = provider.unlocked === null ? "" : provider.unlocked ? " · unlocked" : " · locked";
  return `Connected through ${provider.path}${lock}`;
}
