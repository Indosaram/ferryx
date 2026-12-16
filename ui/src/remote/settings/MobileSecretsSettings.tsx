import { KeyRound, Trash2 } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";

import { isMobileCompanion } from "../../lib/clientRuntime";
import { nativeSecretStore, NativeSecretError } from "../secretSeal";

type Status = { kind: "idle" } | { kind: "busy" } | { kind: "error"; code: string; message: string };

const NAME_PATTERN = /^[A-Za-z0-9_.-]{1,200}$/;

function failure(error: unknown): Status {
  const code = error instanceof NativeSecretError ? error.code : "SECRET_STORE_FAILED";
  const messages: Record<string, string> = {
    USER_CANCELLED: "Cancelled.",
    BIOMETRIC_UNAVAILABLE: "Set up Face ID or fingerprint unlock on this device first.",
    BIOMETRY_LOCKED: "Biometrics are locked. Unlock the device with its passcode, then try again.",
    INVALID_SECRET_NAME: "Use letters, digits, '_', '.' or '-' for the name.",
    INVALID_SECRET_VALUE: "The value is empty or too long.",
    SECRET_NOT_FOUND: "That secret is no longer saved.",
  };
  return { kind: "error", code, message: messages[code] ?? "The secret store failed." };
}

/**
 * Secrets saved on this phone for agents that ask for them by name. Only names are ever listed:
 * values stay in the iOS Keychain / Android Keystore behind biometrics and are never shown again.
 * A browser has no biometric store, so the PWA only explains where to save them.
 */
export function MobileSecretsSettings() {
  const native = isMobileCompanion();
  const [names, setNames] = useState<string[]>([]);
  const [status, setStatus] = useState<Status>({ kind: "idle" });
  const [draftName, setDraftName] = useState("");
  const [hasValue, setHasValue] = useState(false);
  const valueRef = useRef<HTMLInputElement>(null);

  const refresh = useCallback(async () => {
    try {
      setNames(await nativeSecretStore.listNames());
    } catch (error) {
      setStatus(failure(error));
    }
  }, []);

  useEffect(() => {
    if (native) void refresh();
  }, [native, refresh]);

  if (!native) {
    return (
      <section data-testid="mobile-secrets-settings" aria-label="Saved secrets" className="flex flex-col gap-2 text-sm">
        <h3 className="font-medium text-foreground">Saved secrets</h3>
        <p data-testid="mobile-secrets-capability" className="rounded-md bg-muted px-3 py-2 text-muted-foreground">
          Saving secrets behind Face ID or fingerprint needs the Ferryx mobile app (com.ferryx.mobile). In this browser
          you can still answer a secret request once by hand; it is never stored here.
        </p>
      </section>
    );
  }

  const wipeValue = () => {
    if (valueRef.current) valueRef.current.value = "";
    setHasValue(false);
  };

  const add = async (event: FormEvent) => {
    event.preventDefault();
    const name = draftName.trim();
    const value = valueRef.current?.value ?? "";
    wipeValue();
    if (!NAME_PATTERN.test(name)) {
      setStatus(failure(new NativeSecretError("INVALID_SECRET_NAME", "invalid name")));
      return;
    }
    setStatus({ kind: "busy" });
    try {
      await nativeSecretStore.save(name, value);
      setDraftName("");
      setStatus({ kind: "idle" });
      await refresh();
    } catch (error) {
      setStatus(failure(error));
    }
  };

  const remove = async (name: string) => {
    setStatus({ kind: "busy" });
    try {
      await nativeSecretStore.remove(name);
      setStatus({ kind: "idle" });
      await refresh();
    } catch (error) {
      setStatus(failure(error));
    }
  };

  const busy = status.kind === "busy";

  return (
    <section data-testid="mobile-secrets-settings" aria-label="Saved secrets" className="flex flex-col gap-3 text-phone-body">
      <div>
        <h3 className="font-medium text-foreground">Saved secrets</h3>
        <p className="text-muted-foreground">
          Agents can ask for these by name. Each share needs Face ID or your fingerprint and is sealed to the asking
          machine. Values are never shown again.
        </p>
      </div>

      {names.length === 0 ? (
        <p data-testid="mobile-secrets-empty" className="text-muted-foreground">No secrets saved on this device.</p>
      ) : (
        <ul className="flex flex-col divide-y divide-border rounded-lg border border-border bg-card">
          {names.map((name) => (
            <li key={name} className="flex min-h-11 items-center gap-2 px-3">
              <KeyRound aria-hidden className="size-4 shrink-0 text-muted-foreground" />
              <span className="min-w-0 flex-1 truncate font-mono text-foreground">{name}</span>
              <button
                type="button"
                aria-label={`Delete ${name}`}
                disabled={busy}
                onClick={() => void remove(name)}
                className="grid size-11 place-items-center rounded-md text-muted-foreground hover:text-destructive focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
              >
                <Trash2 aria-hidden className="size-4" />
              </button>
            </li>
          ))}
        </ul>
      )}

      <form onSubmit={(event) => void add(event)} className="flex flex-col gap-2">
        <input
          type="text"
          value={draftName}
          onChange={(event) => setDraftName(event.currentTarget.value)}
          placeholder="Name, e.g. GITHUB_TOKEN"
          aria-label="Secret name"
          autoCapitalize="none"
          autoCorrect="off"
          spellCheck={false}
          className="min-h-11 rounded-md border border-input bg-background px-2.5 font-mono text-phone-input text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        />
        <input
          ref={valueRef}
          type="password"
          autoComplete="off"
          spellCheck={false}
          aria-label="Secret value"
          placeholder="Value"
          onChange={(event) => setHasValue(event.currentTarget.value.length > 0)}
          className="min-h-11 rounded-md border border-input bg-background px-2.5 font-mono text-phone-input text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        />
        <button
          type="submit"
          disabled={busy || draftName.trim() === "" || !hasValue}
          className="min-h-11 rounded-md bg-primary px-3 font-medium text-primary-foreground hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-50"
        >
          Save with Face ID / Biometrics
        </button>
      </form>

      {status.kind === "error" && (
        <p role="alert" data-testid="mobile-secrets-error" data-code={status.code} className="text-destructive">
          {status.message}
        </p>
      )}
    </section>
  );
}
