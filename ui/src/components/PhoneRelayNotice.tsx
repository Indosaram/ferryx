import { DEFAULT_RELAY_ORIGIN } from "../lib/pairedHostInventory";
import { Button } from "./ui/button";

/** The relay a phone connection goes through: the saved one, else the Ferryx relay. */
export function phoneRelay(savedRelayUrl: string | null | undefined): { url: string; name: string } {
  const saved = savedRelayUrl?.trim();
  return saved && saved !== DEFAULT_RELAY_ORIGIN
    ? { url: saved, name: `your relay (${saved})` }
    : { url: DEFAULT_RELAY_ORIGIN, name: "the Ferryx relay" };
}

/** Shown while remote access is on without the relay, where a phone cannot reach this computer. */
export function PhoneRelayNotice({ relayUrl, disabled, onSwitch }: {
  relayUrl: string | null | undefined;
  disabled: boolean;
  onSwitch: () => void;
}): JSX.Element {
  const { name } = phoneRelay(relayUrl);
  return (
    <div data-testid="phone-relay-notice" className="space-y-2">
      <p className="text-[12px] text-foreground">
        Phones reach this computer only through a relay, and it is not using one now. Switch to {name} to add a phone. After you switch, this computer accepts no new direct connections at its local network or Tailscale address; open ones may stay until they are closed.
      </p>
      <Button type="button" size="sm" disabled={disabled} onClick={onSwitch}>
        Switch to {name}
      </Button>
    </div>
  );
}
