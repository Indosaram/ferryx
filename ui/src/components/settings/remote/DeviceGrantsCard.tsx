import { useCallback, useEffect, useState } from "react";

import {
  approveRemoteGrant,
  listRemoteGrants,
  revokeRemoteGrant,
  type DeviceInfo,
  type RemoteGrantInfo,
} from "../../../lib/tauri";
import { plainError, type PlainError } from "../../../lib/userFacingError";
import { ErrorNote } from "../../ui/ErrorNote";
import { Input } from "../../ui/input";
import { MicroButton, SettingsGroup } from "../primitives";

const DESCRIPTION = "Which terminals each paired device may open. Machine pairings can open everything until you limit them.";

function accessSummary(grant: RemoteGrantInfo): string {
  if (grant.machine && !grant.restricted) return "Full access";
  if (!grant.granted) return grant.machine ? "No access" : "Not approved";
  if (grant.allowedWorkspaces.includes("*")) return "All local terminals";
  const sessions = [...(grant.allowedSessions ?? []), ...(grant.extraSessions ?? [])];
  const parts = [
    grant.allowedWorkspaces.length > 0 ? `Workspaces: ${grant.allowedWorkspaces.join(", ")}` : null,
    sessions.length > 0 ? `Terminals: ${sessions.join(", ")}` : null,
  ].filter(Boolean);
  return parts.join(" · ") || "No access";
}

function GrantRow({ grant, onChange }: { grant: RemoteGrantInfo; onChange: (change: () => Promise<void>) => void }) {
  const [workspaces, setWorkspaces] = useState("");
  const name = grant.deviceName || grant.deviceId;
  const limit = workspaces.split(",").map((id) => id.trim()).filter(Boolean);
  const requested = grant.requestedWorkspaceId ?? grant.requestedSessionId;
  // Approval replaces the grant, so what it already covers is sent along with the request.
  const approveRequest = () =>
    approveRemoteGrant(
      grant.deviceId,
      [...new Set([...grant.allowedWorkspaces, ...(grant.requestedWorkspaceId ? [grant.requestedWorkspaceId] : [])])],
      [
        ...new Set([
          ...(grant.allowedSessions ?? []),
          ...(grant.requestedSessionId && !grant.requestedWorkspaceId ? [grant.requestedSessionId] : []),
        ]),
      ],
    );

  return (
    <li aria-label={name} className="space-y-2 border-b border-border/50 px-4 py-3 last:border-b-0">
      <div className="flex items-center justify-between gap-4">
        <div className="min-w-0">
          <div className="truncate text-[13px] font-medium text-foreground">{name}</div>
          <div className="text-[12px] text-muted-foreground">{accessSummary(grant)}</div>
          {requested ? <div className="text-[12px] text-foreground">Asked to open {requested}</div> : null}
        </div>
        <div className="flex shrink-0 items-center gap-1.5">
          {requested ? (
            <MicroButton type="button" variant="outline" aria-label={`Approve request from ${name}`} onClick={() => onChange(approveRequest)}>
              Approve
            </MicroButton>
          ) : null}
          <MicroButton
            type="button"
            variant="ghost"
            aria-label={`Allow all terminals for ${name}`}
            onClick={() => onChange(() => approveRemoteGrant(grant.deviceId, [], []))}
          >
            Allow all
          </MicroButton>
          <MicroButton
            type="button"
            variant="ghost"
            aria-label={`Remove terminal access for ${name}`}
            onClick={() => onChange(() => revokeRemoteGrant(grant.deviceId))}
          >
            Remove access
          </MicroButton>
        </div>
      </div>
      <form
        className="flex items-center gap-1.5"
        onSubmit={(event) => {
          event.preventDefault();
          if (limit.length > 0) onChange(() => approveRemoteGrant(grant.deviceId, limit, []));
        }}
      >
        <Input
          aria-label={`Workspaces for ${name}`}
          placeholder="Workspace ids, comma separated"
          value={workspaces}
          onChange={(event) => setWorkspaces(event.target.value)}
        />
        <MicroButton type="submit" variant="outline" disabled={limit.length === 0}>
          Limit
        </MicroButton>
      </form>
    </li>
  );
}

export function DeviceGrantsCard({ devices }: { devices: DeviceInfo[] }) {
  const [grants, setGrants] = useState<RemoteGrantInfo[]>([]);
  const [error, setError] = useState<PlainError | null>(null);

  const reload = useCallback(async () => {
    setGrants(await listRemoteGrants());
  }, []);

  useEffect(() => {
    reload().catch((cause: unknown) => setError(plainError(cause, "Couldn't load device access.")));
  }, [reload, devices]);

  const change = (apply: () => Promise<void>) => {
    setError(null);
    apply()
      .then(reload)
      .catch((cause: unknown) => setError(plainError(cause, "Couldn't change device access.")));
  };

  if (grants.length === 0 && !error) return null;
  return (
    <section aria-label="Device access">
      <SettingsGroup title="Device access" description={DESCRIPTION}>
        {error ? <ErrorNote error={error} className="px-4 py-2" /> : null}
        <ul>
          {grants.map((grant) => (
            <GrantRow key={grant.deviceId} grant={grant} onChange={change} />
          ))}
        </ul>
      </SettingsGroup>
    </section>
  );
}
