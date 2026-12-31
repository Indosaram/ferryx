import type { MachineStatus } from "../../../lib/machineStatus";
import type { SshHost, SshTargetSummary } from "../../../lib/sshHosts";
import { plainError } from "../../../lib/userFacingError";
import { tr } from "../../../mail/app/i18n/language";
import { ErrorNote } from "../../ui/ErrorNote";
import { MicroButton } from "../primitives";
import { MachineStatusLabel } from "./MachineRow";

export interface DiscoveryBanner {
  tone: "status" | "alert";
  message: string;
  detail?: string | null;
}

export interface DiscoveredListProps {
  hosts: { host: SshHost; target?: SshTargetSummary; status: MachineStatus }[];
  banner: DiscoveryBanner | null;
  refreshing: boolean;
  /** Opens this host's own setup drawer; setup needs the machine, not a global re-scan. */
  onSetUp: (host: SshHost) => void;
  onRetryDiscovery: () => void;
  /** Opens the machine drawer for a saved host, so a host stuck in setup can still be edited, disabled or deleted. */
  onDetails: (hostId: string) => void;
  detailsRef: (hostId: string) => (node: HTMLButtonElement | null) => void;
}

/** Tailscale peers that are not provisioned yet. Hidden when empty with no discovery notice. */
export function DiscoveredList({ hosts, banner, refreshing, onSetUp, onRetryDiscovery, onDetails, detailsRef }: DiscoveredListProps) {
  if (hosts.length === 0 && !banner) return null;

  return (
    <section aria-labelledby="remote-discovered" className="space-y-2.5">
      <header className="flex flex-wrap items-end justify-between gap-2 px-1">
        <div>
          <h2 id="remote-discovered" className="text-[13px] font-semibold text-foreground">
            Discovered
          </h2>
          <p className="mt-0.5 text-[12px] text-muted-foreground">
            Tailscale peers on your tailnet that are not set up yet.
          </p>
        </div>
        {banner && !refreshing ? (
          <MicroButton type="button" variant="ghost" onClick={onRetryDiscovery}>
            Retry discovery
          </MicroButton>
        ) : null}
      </header>
      {banner ? (
        banner.tone === "alert" ? (
          <ErrorNote
            error={banner.detail ? { text: banner.message, detail: banner.detail } : banner.message}
            className="px-1 text-[12px] text-status-warning"
          />
        ) : (
          <p role="status" className="px-1 text-[12px] text-muted-foreground">
            {banner.message}
          </p>
        )
      ) : null}
      {hosts.length > 0 ? (
        <ul
          aria-label="Discovered machines"
          className="divide-y divide-border/50 rounded-[10px] border border-border bg-panel"
        >
          {hosts.map(({ host, target, status }) => (
            <li key={host.id} data-discovered-id={host.id} className="flex flex-wrap items-center justify-between gap-2 px-4 py-3">
              <div className="min-w-0 space-y-0.5">
                <div className="flex min-w-0 flex-wrap items-center gap-2">
                  <span className="truncate text-[13px] font-medium text-foreground">{host.label}</span>
                  <MachineStatusLabel status={status} title={status.label} />
                </div>
                <div className="truncate font-mono text-[12px] text-muted-foreground">{host.hostname}</div>
                {target?.diagnostic ? (
                  <ErrorNote
                    error={plainError(
                      target.diagnostic,
                      tr("Couldn't reach this machine.", "이 컴퓨터에 연결하지 못했습니다."),
                    )}
                    className="text-[12px] text-muted-foreground"
                  />
                ) : target && !target.reachable ? (
                  <p className="text-[12px] text-muted-foreground">{tr("Offline", "오프라인")}</p>
                ) : null}
              </div>
              {/* Every row here is a saved SSH host, so each one also gets Details for Edit, Disable and Delete. */}
              <div className="flex shrink-0 items-center gap-1.5">
                <MicroButton
                  type="button"
                  variant="outline"
                  aria-label={`Set up ${host.label}`}
                  disabled={refreshing}
                  onClick={() => onSetUp(host)}
                >
                  Set up
                </MicroButton>
                <MicroButton
                  type="button"
                  variant="ghost"
                  ref={detailsRef(host.id)}
                  aria-label={`Details for ${host.label}`}
                  aria-haspopup="dialog"
                  className="text-muted-foreground hover:text-foreground"
                  onClick={() => onDetails(host.id)}
                >
                  Details
                </MicroButton>
              </div>
            </li>
          ))}
        </ul>
      ) : null}
    </section>
  );
}
