// The supervisor lease on the remote panel: the archived goals to adopt of each computer
// that does not hold the lease, and the connector warnings of every other computer. Rendered above the shared PanelSurface on the phone home and the wide
// sidebar; a standby never offers "Turn on", and no surface moves the supervisor.
import type { ReactNode } from "react";

import { AdoptableGoalsCard, LeaseNotices } from "../../components/supervisorPanel/LeaseStatus";
import { isStandbyRole, leaseNotices } from "../../lib/supervisorModel";
import type { PhoneSupervisor } from "../home/usePhoneSupervisor";

export function supervisorLeaseCards(
  supervisor: Pick<PhoneSupervisor, "machines" | "adoptArchived">,
  touch: boolean,
): ReactNode {
  const cards = supervisor.machines.flatMap((machine) => {
    const snapshot = machine.snapshot;
    if (!snapshot) return [];
    if (isStandbyRole(snapshot.hub.role)) {
      if ((snapshot.hub.adoptable ?? []).length === 0) return [];
      return [
        <AdoptableGoalsCard
          key={machine.machineId}
          machineId={machine.machineId}
          hub={snapshot.hub}
          here={machine.label}
          touch={touch}
          adoptArchived={(goalIds) => supervisor.adoptArchived(machine.machineId, goalIds)}
        />,
      ];
    }
    if (leaseNotices(snapshot.hub, machine.label).length === 0) return [];
    return [<LeaseNotices key={machine.machineId} hub={snapshot.hub} here={machine.label} touch={touch} />];
  });
  return cards.length > 0 ? <div data-testid="supervisor-lease" className="flex flex-col gap-2">{cards}</div> : null;
}
