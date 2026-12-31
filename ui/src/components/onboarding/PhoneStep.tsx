import { useEffect, useRef, useState } from "react";

import {
  enableRemoteGateway,
  getRemoteStatus,
  listRemoteDevices,
  type RemoteGatewayStatus,
} from "../../lib/tauri";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { PhoneRelayNotice, phoneRelay } from "../PhoneRelayNotice";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { WizardStatus } from "./WizardPrimitives";

/** How often the open step re-reads the device list to notice a freshly paired phone. */
export const PHONE_DEVICE_POLL_MS = 2000;

export type PhoneStepProps = {
  paired: boolean;
  onPaired: () => void;
};

/**
 * Optional setup step: pair the Ferryx mobile app with this computer.
 * Never turns the gateway on by itself; the user has to press the button.
 */
export function PhoneStep({ paired, onPaired }: PhoneStepProps): JSX.Element {
  const [status, setStatus] = useState<RemoteGatewayStatus | null>(null);
  const [statusError, setStatusError] = useState(false);
  const [enabling, setEnabling] = useState(false);
  const [enableError, setEnableError] = useState<PlainError | null>(null);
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
      setEnableError(plainError(error, tr("Couldn't turn on remote access.", "원격 액세스를 켜지 못했습니다.")));
    } finally {
      setEnabling(false);
    }
  };

  if (paired) {
    return (
      <div data-testid="onboarding-phone-connected" className="space-y-2">
        <WizardStatus tone="success" label={tr("Phone connected", "휴대폰 연결됨")} />
        <p className="text-[12px] text-muted-foreground">
          {tr("Manage paired devices any time in Settings > Remote.", "페어링된 기기는 언제든 설정 > 원격에서 관리할 수 있습니다.")}
        </p>
      </div>
    );
  }

  return (
    <div className="space-y-4">
      {statusError ? (
        <p role="alert" className="text-[12px] text-status-warning">
          {tr("Remote access status is unavailable.", "원격 액세스 상태를 확인할 수 없습니다.")}
        </p>
      ) : null}
      {status && !status.enabled ? (
        <div className="space-y-2">
          <p className="text-[12px] text-muted-foreground">
            {tr(
              `Remote access is off. Turn it on so your phone can reach this computer. The connection goes through ${phoneRelay(status.relayUrl).name}.`,
              `원격 액세스가 꺼져 있습니다. 휴대폰에서 이 컴퓨터에 연결할 수 있도록 켜세요. 연결은 ${phoneRelay(status.relayUrl).name}를 통해 이루어집니다.`,
            )}
          </p>
          <Button
            type="button"
            size="sm"
            data-testid="onboarding-phone-enable"
            disabled={enabling}
            onClick={() => void turnOnRelay()}
          >
            {tr("Turn on remote access", "원격 액세스 켜기")}
          </Button>
        </div>
      ) : null}
      {status?.enabled && status.mode !== "relay" ? (
        <PhoneRelayNotice relayUrl={status.relayUrl} disabled={enabling} onSwitch={() => void turnOnRelay()} />
      ) : null}
      {enableError ? <ErrorNote error={enableError} /> : null}
      {status?.enabled && status.mode === "relay" ? (
        <p data-testid="onboarding-phone-sign-in" className="text-[12px] text-foreground">
          {tr(
            "Open the Ferryx app on your phone and sign in with the same email as on this computer. No code is needed.",
            "휴대폰에서 Ferryx 앱을 열고 이 컴퓨터와 같은 이메일로 로그인하세요. 코드는 필요하지 않습니다.",
          )}
        </p>
      ) : null}
      {status?.enabled && status.mode === "relay" && !statusError ? (
        <p data-testid="onboarding-phone-waiting" className="text-[11px] text-muted-foreground">
          {tr(
            "This step finishes when the phone appears in your device list.",
            "휴대폰이 기기 목록에 나타나면 이 단계가 완료됩니다.",
          )}
        </p>
      ) : null}
    </div>
  );
}
