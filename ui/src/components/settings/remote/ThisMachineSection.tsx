import { RemoteAccessSection } from "../RemoteAccessSection";
import { RemoteDesktopHostSection } from "./RemoteDesktopHostSection";

export interface ThisMachineSectionProps {
  onOpenAdvanced?: () => void;
}

/** Inbound sharing controls for this computer: terminals, remote desktop, and authorized devices. */
export function ThisMachineSection({ onOpenAdvanced }: ThisMachineSectionProps = {}) {
  return (
    <section aria-labelledby="remote-this-machine" className="space-y-7">
      <h2 id="remote-this-machine" className="sr-only">
        This machine
      </h2>
      <RemoteAccessSection
        hideTitle
        view="this-machine"
        onOpenAdvanced={onOpenAdvanced}
        desktopHostSlot={<RemoteDesktopHostSection hideTrustedDevices />}
      />
    </section>
  );
}
