import { useEffect, useRef, useState } from "react";

import {
  enableRemoteGateway,
  getRemoteStatus,
  listRemoteDevices,
  type RemoteGatewayStatus,
} from "../../lib/tauri";
import { PhoneRelayNotice, phoneRelay } from "../PhoneRelayNotice";
import { Button } from "../ui/button";
import { WizardStatus } from "./WizardPrimitives";

/** How often the open step re-reads the device list to notice a freshly paired phone. */
export const PHONE_DEVICE_POLL_MS = 2000;

export type PhoneStepProps = {
  paired: boolean;
  onPaired: () => void;
};

function errorMessage(error: unknown, fallback: string): string {
  if (error instanceof Error) return error.message;
  if (error && typeof error === "object" && "message" in error && typeof error.message === "string") return error.message;
  return fallback;
}

/**
 * Optional setup step: pair the Ferryx mobile app with this computer.
 * Never turns the gateway on by itself; the user has to press the button.
 */
export function PhoneStep({ paired, onPaired }: PhoneStepProps): JSX.Element {
  const [status, setStatus] = useState<RemoteGatewayStatus | null>(null);
  const [statusError, setStatusError] = useState(false);
  const [enabling, setEnabling] = useState(false);
  const [enableError, setEnableError] = useState<string | null>(null);
  const baselineRef = useRef<Set<string> | null>(null);
  const onPairedRef = useRef(onPaired);
  onPairedRef.current = onPaired;

  useEffect(() => {
    let live = true;
    getRemoteStatus()
      .then((next) => { if (live) { setStatus(next); setStatusError(false); } })
      .catch(() => { if (live) setStatusError(true); });
    return () => { live = false; };
  }, []);

  useEffect(() => {
    if (paired) return;
    let live = true;
    const poll = async () => {
      const devices = await listRemoteDevices().catch(() => null);
      if (!live || !devices) return;
      const ids = devices.filter((device) => !device.revoked).map((device) => device.id);
      const baseline = baselineRef.current;
      if (!baseline) {
        baselineRef.current = new Set(ids);
        return;
      }
      if (ids.some((id) => !baseline.has(id))) onPairedRef.current();
    };
    void poll();
    const timer = window.setInterval(() => void poll(), PHONE_DEVICE_POLL_MS);
    return () => {
      live = false;
      window.clearInterval(timer);
    };
  }, [paired]);

  const turnOnRelay = async () => {
    setEnabling(true);
    setEnableError(null);
    try {
      // The phone finds this computer through the account's relay; the local network alone never reaches it.
      setStatus(await enableRemoteGateway({
        mode: "relay",
        relayUrl: phoneRelay(status?.relayUrl).url,
      }));
    } catch (error: unknown) {
      setEnableError(errorMessage(error, "Failed to turn on remote access"));
    } finally {
      setEnabling(false);
    }
  };

  if (paired) {
    return (
      <div data-testid="onboarding-phone-connected" className="space-y-2">
        <WizardStatus tone="success" label="Phone connected" />
        <p className="text-[12px] text-muted-foreground">
          Manage paired devices any time in Settings &gt; Remote.
        </p>
      </div>
    );
  }

  return (
    <div className="space-y-4">
      {statusError ? (
        <p role="alert" className="text-[12px] text-status-warning">Remote access status is unavailable.</p>
      ) : null}
      {status && !status.enabled ? (
        <div className="space-y-2">
          <p className="text-[12px] text-muted-foreground">
            Remote access is off. Turn it on so your phone can reach this computer. The connection goes through {phoneRelay(status.relayUrl).name}.
          </p>
          <Button
            type="button"
            size="sm"
            data-testid="onboarding-phone-enable"
            disabled={enabling}
            onClick={() => void turnOnRelay()}
          >
            Turn on remote access
          </Button>
        </div>
      ) : null}
      {status?.enabled && status.mode !== "relay" ? (
        <PhoneRelayNotice relayUrl={status.relayUrl} disabled={enabling} onSwitch={() => void turnOnRelay()} />
      ) : null}
      {enableError ? <p role="alert" className="text-[12px] text-destructive">{enableError}</p> : null}
      {status?.enabled && status.mode === "relay" ? (
        <p data-testid="onboarding-phone-sign-in" className="text-[12px] text-foreground">
          Open the Ferryx app on your phone and sign in with the same email as on this computer. No code is needed.
        </p>
      ) : null}
      {status?.enabled && status.mode === "relay" && !statusError ? (
        <p data-testid="onboarding-phone-waiting" className="text-[11px] text-muted-foreground">
          This step finishes when the phone appears in your device list.
        </p>
      ) : null}
    </div>
  );
}
