import React, { useEffect, useRef, useState } from "react";
import { Loader2 } from "lucide-react";
import { DEFAULT_RELAY_ORIGIN } from "../lib/pairedHostInventory";
import { getOrCreateInstallationId } from "../lib/storageKeys";
import { normalizeAccountOrigin } from "./accountSession";
import { suggestDeviceName } from "./deviceIdentity";
import { CrossfadeSlot, SUCCESS_CHECK_DRAW_MS, SuccessCheck } from "./motionPrimitives";
import { userFacingError } from "./userFacingError";

/** Path of the phone pairing entry; the desktop's QR code opens it. */
export const PAIR_ROUTE_PATH = "/pair";

/** The account API's health route; the same path `resolveAccountOrigin` probes. */
export const ACCOUNT_ORIGIN_HEALTH_PATH = "/api/account/v1/health";

export function isPairRoute(pathname: string): boolean {
  return pathname.replace(/\/+$/, "") === PAIR_ROUTE_PATH;
}

/** `?relay=1` marks a link the desktop generated for a relay; a direct gateway never adds it. */
export function relayEntryRequested(search: string): boolean {
  return new URLSearchParams(search).get("relay") === "1";
}

/** True only for the product relay origin: a desktop's own gateway origin is never the relay. */
export function isDefaultRelayOrigin(origin: string): boolean {
  return normalizeAccountOrigin(origin) === DEFAULT_RELAY_ORIGIN;
}

/**
 * Positive relay classification of a page origin: a relay serves the account API and answers its
 * health route with JSON. A 404 (the desktop gateway's SPA fallback), an HTML answer, or a network
 * failure all mean "not a relay" - a transient probe failure must never reclassify the page.
 */
export async function servesAccountApi(origin: string): Promise<boolean> {
  try {
    const res = await fetch(`${origin}${ACCOUNT_ORIGIN_HEALTH_PATH}`, { headers: { Accept: "application/json" } });
    if (!res.ok) return false;
    const contentType = (res.headers.get("content-type") ?? "").split(";")[0] ?? "";
    return contentType.trim().toLowerCase() === "application/json";
  } catch {
    return false;
  }
}

/** A 2xx exchange that answered without the host identity this origin needs to store a host. */
export class PairingCompletionError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "PairingCompletionError";
  }
}

export const RELAY_CODE_UNKNOWN =
  "That code didn't work. Check that Remote access is on in Ferryx on your computer, then get a new code.";

export const RELAY_PAIRING_INCOMPLETE =
  "That code paired, but the relay didn't say which computer it belongs to. Get a new code from Ferryx on your computer and try again.";

/** The structured fields of a refused pair exchange: the machine `code` and `details.remainingAttempts`. */
async function pairingFailure(res: Response): Promise<{ code: string | null; remainingAttempts: number | null }> {
  try {
    const body: unknown = await res.json();
    const row = body && typeof body === "object" ? (body as { code?: unknown; details?: unknown }) : {};
    const details = row.details;
    const value = details && typeof details === "object" ? (details as { remainingAttempts?: unknown }).remainingAttempts : undefined;
    return {
      code: typeof row.code === "string" ? row.code : null,
      remainingAttempts: typeof value === "number" && Number.isFinite(value) ? value : null,
    };
  } catch {
    return { code: null, remainingAttempts: null };
  }
}

/** The one sentence a refused exchange shows; the status and machine code stay out of the copy. */
function pairingRefusalMessage(status: number, code: string | null, remaining: number | null): string {
  if (status === 429 || code === "pairing_rate_limited") {
    return "Too many attempts. Wait a minute, then get a new code from Ferryx on your computer.";
  }
  if (code === "PIN_EXPIRED") return "This code expired. Get a new code from Ferryx on your computer.";
  // Only the relay answers 404: no computer registered this code with it, which is also what a
  // computer with Remote access off (a code that only works on its own network) looks like.
  if (status === 404) return RELAY_CODE_UNKNOWN;
  if (code === "INVALID_PIN" && remaining !== null) {
    return `Wrong code. ${remaining} ${remaining === 1 ? "attempt" : "attempts"} left.`;
  }
  return "That code didn't work. Get a new code from Ferryx on your computer and try again.";
}

type PairingPageProps = {
  /** Stores the paired host; throwing PairingCompletionError reports the answer as an error. */
  onPaired: (
    token: string,
    metadata?: { machineId?: unknown; displayName?: unknown; homeOrigin?: unknown; routeEpoch?: unknown },
  ) => void | Promise<void>;
  /** Leaves the pairing page once the stored pairing has shown its success tick. */
  onContinue: () => void;
  transportUrl?: string;
  /** Leaves the pairing entry for account sign-in. */
  onUseAccount?: () => void;
};

/** The success tick draws, then holds briefly so it reads before the page leaves. */
export const PAIRED_HOLD_MS = SUCCESS_CHECK_DRAW_MS + 150;

const FIELD_CLASS =
  "h-11 w-full rounded-lg border border-input bg-background px-3.5 text-base text-foreground placeholder:text-muted-foreground focus:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";

export const PairingPage: React.FC<PairingPageProps> = ({ onPaired, onContinue, transportUrl = window.location.origin, onUseAccount }) => {
  const [code, setCode] = useState("");
  const [deviceName, setDeviceName] = useState(() => suggestDeviceName());
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [paired, setPaired] = useState(false);
  const busy = loading || paired;
  // The desktop issues exactly 6 digits; only a complete code may leave this page.
  const codeComplete = /^\d{6}$/.test(code);
  const onContinueRef = useRef(onContinue);
  onContinueRef.current = onContinue;

  useEffect(() => {
    if (!paired) return;
    const timer = setTimeout(() => onContinueRef.current(), PAIRED_HOLD_MS);
    return () => clearTimeout(timer);
  }, [paired]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!codeComplete) return;

    setLoading(true);
    setError(null);

    const installationId = getOrCreateInstallationId();
    try {
      const res = await fetch(transportUrl === window.location.origin ? "/api/v1/pair/exchange" : `${transportUrl}/api/v1/pair/exchange`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          code: code.trim(),
          deviceName: deviceName.trim() || suggestDeviceName(),
          installationId,
        }),
      });

      if (!res.ok) {
        const failure = await pairingFailure(res);
        setError(pairingRefusalMessage(res.status, failure.code, failure.remainingAttempts));
        return;
      }

      const data = await res.json();
      await onPaired(data.token, {
        machineId: data.machineId,
        displayName: data.displayName,
        homeOrigin: data.homeOrigin,
        routeEpoch: data.routeEpoch,
      });
      setPaired(true);
    } catch (err: unknown) {
      if (err instanceof PairingCompletionError) {
        // The exchange itself succeeded; the answer just cannot become a stored host here.
        setError(err.message);
        return;
      }
      console.warn("Pair exchange failed", err);
      setError(userFacingError(err, { action: "pair this phone" }));
    } finally {
      setLoading(false);
    }
  };

  return (
    <main className="remote-app-root flex min-h-dvh w-full flex-col items-center justify-center bg-background px-4 pt-[max(env(safe-area-inset-top),1rem)] pb-[max(env(safe-area-inset-bottom),1rem)] text-foreground">
      <div className="w-full max-w-sm space-y-6">
        <div className="space-y-2">
          <h1 className="text-xl font-semibold tracking-tight text-foreground">Pair this phone</h1>
          <p className="text-sm text-muted-foreground">
            Enter the 6-digit pairing code shown in Ferryx Desktop settings.
          </p>
        </div>

        {error && (
          <div role="alert" data-testid="pairing-error" className="rounded-lg bg-destructive/10 p-3.5 text-sm leading-relaxed text-foreground">
            {error}
          </div>
        )}

        <form onSubmit={handleSubmit} className="space-y-4">
          <div className="space-y-2">
            <label htmlFor="pairing-device-name" className="block text-sm font-medium text-foreground">
              Phone name
            </label>
            <input
              id="pairing-device-name"
              type="text"
              value={deviceName}
              onChange={(e) => setDeviceName(e.target.value)}
              placeholder="Phone name"
              autoComplete="off"
              className={FIELD_CLASS}
              disabled={busy}
            />
          </div>

          <div className="space-y-2">
            <label htmlFor="pairing-code" className="block text-sm font-medium text-foreground">
              Pairing code
            </label>
            <input
              id="pairing-code"
              type="text"
              value={code}
              onChange={(e) => setCode(e.target.value.replace(/\D/g, "").slice(0, 6))}
              placeholder="6-digit code"
              maxLength={6}
              inputMode="numeric"
              pattern="[0-9]*"
              autoComplete="one-time-code"
              className={`${FIELD_CLASS} font-mono tracking-widest`}
              disabled={busy}
            />
          </div>

          <button
            type="submit"
            disabled={busy || !codeComplete}
            className="flex h-11 w-full items-center justify-center rounded-lg bg-primary px-4 text-sm font-medium text-primary-foreground transition-colors hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-50"
          >
            <CrossfadeSlot swapKey={paired ? "paired" : loading ? "connecting" : "connect"}>
              {paired ? (
                <span className="inline-flex items-center gap-2">
                  <SuccessCheck className="size-4" />
                  Paired
                </span>
              ) : loading ? (
                <span className="inline-flex items-center gap-2">
                  <Loader2 aria-hidden="true" className="size-4 animate-spin motion-reduce:animate-none" />
                  Connecting...
                </span>
              ) : (
                "Connect"
              )}
            </CrossfadeSlot>
          </button>
        </form>

        {onUseAccount ? (
          <button
            type="button"
            onClick={onUseAccount}
            className="flex h-11 w-full items-center justify-center rounded-lg text-sm font-medium text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            Sign in with email instead
          </button>
        ) : null}
      </div>
    </main>
  );
};
