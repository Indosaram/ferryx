import { useCallback, useEffect, useState } from "react";

import { ErrorNote } from "../../ui/ErrorNote";
import { Input } from "../../ui/input";
import { MicroButton } from "../primitives";
import { errorDetail, plainError, type PlainError } from "../../../lib/userFacingError";
import {
  connectVaultProvider,
  disconnectVaultProvider,
  extractVaultError,
  listVaultProviders,
  lockBitwarden,
  unlockBitwarden,
  type VaultProvider,
} from "../../../lib/vault";
import { tr } from "../../../mail/app/i18n/language";
import { VAULT_PROVIDER_LABEL } from "./VaultItemFields";

const PROGRAM = { onepassword: "op", bitwarden: "bw" } as const;

/** Password managers whose items agents may use through this vault. */
export function VaultProvidersSection() {
  const [providers, setProviders] = useState<VaultProvider[]>([]);
  const [loading, setLoading] = useState(true);
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  const load = useCallback(
    () =>
      listVaultProviders().then(setProviders, (failure: unknown) =>
        setError(providerError(failure, tr("Couldn't load password managers.", "비밀번호 관리자 목록을 불러오지 못했습니다."))),
      ),
    [],
  );

  useEffect(() => {
    void load().finally(() => setLoading(false));
    return () => setPassword("");
  }, [load]);

  const run = (action: () => Promise<void>, lead: string) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    void action()
      .then(load, (failure: unknown) => setError(providerError(failure, lead)))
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
                  onClick={() =>
                    run(
                      () => disconnectVaultProvider(provider.kind),
                      tr("Couldn't disconnect the password manager.", "비밀번호 관리자 연결을 해제하지 못했습니다."),
                    )
                  }
                >
                  Disconnect
                </MicroButton>
              ) : (
                <MicroButton
                  type="button"
                  disabled={busy || !provider.availablePath}
                  onClick={() =>
                    run(
                      () => connectVaultProvider(provider.kind),
                      tr("Couldn't connect the password manager.", "비밀번호 관리자를 연결하지 못했습니다."),
                    )
                  }
                >
                  Connect
                </MicroButton>
              )}
            </div>
            {provider.connected && provider.unlocked === true ? (
              <MicroButton
                type="button"
                variant="outline"
                disabled={busy}
                onClick={() =>
                  run(lockBitwarden, tr("Couldn't lock Bitwarden.", "Bitwarden을 잠그지 못했습니다."))
                }
              >
                Lock
              </MicroButton>
            ) : null}
            {provider.connected && provider.unlocked === false ? (
              <form
                className="flex flex-wrap gap-2"
                onSubmit={(event) => {
                  event.preventDefault();
                  run(
                    () => unlockBitwarden(password),
                    tr("Couldn't unlock Bitwarden.", "Bitwarden 잠금을 해제하지 못했습니다."),
                  );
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
      {error ? <ErrorNote error={error} className="text-[13px]" /> : null}
    </div>
  );
}

function providerError(failure: unknown, lead: string): PlainError {
  switch (extractVaultError(failure).code) {
    case "PROVIDER_LOCKED":
      return {
        text: tr("Unlock the password manager first.", "먼저 비밀번호 관리자의 잠금을 해제하세요."),
        detail: errorDetail(failure),
      };
    case "NOT_CONNECTED":
      return {
        text: tr("Connect the password manager first.", "먼저 비밀번호 관리자를 연결하세요."),
        detail: errorDetail(failure),
      };
    case "BROKER_UNAVAILABLE":
      return {
        text: tr("The vault service is not available right now.", "지금은 보관함 서비스를 사용할 수 없습니다."),
        detail: errorDetail(failure),
      };
    case "VAULT_UNAVAILABLE":
      return {
        text: tr("The vault needs the desktop app.", "보관함을 사용하려면 데스크톱 앱이 필요합니다."),
        detail: errorDetail(failure),
      };
    default:
      return plainError(failure, lead);
  }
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
