import { useEffect, useState, type ReactNode } from "react";
import { ChevronDown, ChevronRight, Radio, Trash2 } from "lucide-react";

import {
  getAgentControlSettings,
  setAgentControlSettings,
  type AgentControlSettings,
  type DeviceInfo,
  type DevicePermission,
  type RemoteGatewayStatus,
} from "../../lib/tauri";

import { AlertText, MicroButton, SettingField, SettingRow, SettingsGroup, SettingsHeading } from "./primitives";
import { MobileAppInstallCard } from "./remote/MobileAppInstallCard";
import {
  applyRelayUrl, refreshStatus, revokeDevice, setAutoTrustDisabled,
  setDevicePermission, switchToLocalNetwork, toggleRemoteAccess,
  useRemoteAccessState,
} from "./remote/useRemoteAccessState";
import { DEFAULT_RELAY_ORIGIN } from "../../lib/pairedHostInventory";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { DeviceGrantsCard } from "./remote/DeviceGrantsCard";
import { PhoneRelayNotice, phoneRelay } from "../PhoneRelayNotice";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { Switch } from "../ui/switch";
import { SegmentedControl } from "../ui/SegmentedControl";

const DEFAULT_RELAY_PLACEHOLDER = DEFAULT_RELAY_ORIGIN;

const ACCESS_DESCRIPTION = "Let your phone or other signed-in devices reach terminals on this computer.";

function agentControlWarning(): string {
  return "Lets paired devices with control access type into your terminals";
}

const ROLE_OPTIONS = [
  { value: "view", label: "Watch only" },
  { value: "control", label: "Can type" },
] as const;

const ROUTE_OPTIONS = [
  { value: "relay", label: "Relay" },
  { value: "localNetwork", label: "Local network" },
] as const;

const REACH_LABELS = {
  loopback: "this computer only",
  lan: "devices on your local network",
  relay: "anywhere, through the relay",
} as const;

function exposureLabel(status: RemoteGatewayStatus): string {
  if (!status.publicExposure) return "none";
  if (status.relayConnected) return "via relay";
  return `insecure transport (${(status.insecureModes ?? []).join(", ")})`;
}

/** Plain-language facts about who can reach this machine right now. Shown once under Advanced. */
function AccessFactsCard({ status, statusError }: {
  status: RemoteGatewayStatus | null;
  statusError: boolean;
}) {
  const scope = status?.enabled ? status.bindScope ?? "loopback" : null;
  return (
    <SettingsGroup
      title="Access"
      description="Current reachability and listener state reported by the local background service."
    >
      {statusError || !status ? (
        <p className="px-4 py-3 text-[13px] text-muted-foreground">Access facts unavailable.</p>
      ) : (
        <dl className="grid grid-cols-1 gap-x-6 gap-y-3 px-4 py-3.5 sm:grid-cols-2">
          <div data-testid="access-fact-reach" data-scope={scope ?? "off"}>
            <dt className="text-[12px] font-medium text-muted-foreground">Reachable from</dt>
            <dd className="mt-0.5 text-[13px] text-foreground">
              {scope ? REACH_LABELS[scope] : "nobody, remote access is off"}
            </dd>
          </div>
          <div data-testid="access-fact-listen">
            <dt className="text-[12px] font-medium text-muted-foreground">Listens on</dt>
            <dd className="mt-0.5 font-mono text-[13px] text-foreground">
              {status.enabled && status.boundAddress ? status.boundAddress : "not listening"}
            </dd>
          </div>
          <div data-testid="access-fact-exposure" data-exposed={String(Boolean(status.publicExposure))}>
            <dt className="text-[12px] font-medium text-muted-foreground">Public exposure</dt>
            <dd className="mt-0.5 text-[13px] text-foreground">{exposureLabel(status)}</dd>
          </div>
          <div data-testid="access-fact-token" data-configured={String(Boolean(status.tokenConfigured))}>
            <dt className="text-[12px] font-medium text-muted-foreground">Machine token</dt>
            <dd className="mt-0.5 text-[13px] text-foreground">
              {status.tokenConfigured ? "set on this computer" : "not set"}
            </dd>
          </div>
        </dl>
      )}
    </SettingsGroup>
  );
}

/** The agent-control switch, per-device exclusions and a collapsible audit log. */
function AgentControlCard({ devices }: { devices: DeviceInfo[] }) {
  const [settings, setSettings] = useState<AgentControlSettings | null>(null);
  const [loadError, setLoadError] = useState(false);
  const [saveError, setSaveError] = useState<PlainError | string | null>(null);
  const [saving, setSaving] = useState(false);
  const [auditOpen, setAuditOpen] = useState(false);

  useEffect(() => {
    let live = true;
    getAgentControlSettings()
      .then((loaded) => { if (live) { setSettings(loaded); setLoadError(false); } })
      .catch(() => { if (live) setLoadError(true); });
    return () => { live = false; };
  }, []);

  const save = async (enabled: boolean, excludedDeviceIds: string[]) => {
    setSaving(true);
    setSaveError(null);
    try {
      setSettings(await setAgentControlSettings({ enabled, excludedDeviceIds }));
    } catch (error: unknown) {
      setSaveError(plainError(error, "Couldn't update agent control."));
    } finally {
      setSaving(false);
    }
  };

  if (loadError) {
    return (
      <AlertText className="mt-6">
        Agent control setting unavailable. Reopen this section to retry.
      </AlertText>
    );
  }
  if (!settings) return null;

  const excluded = new Set(settings.excludedDeviceIds);
  const controlDevices = devices.filter((dev) => dev.permission === "control");
  const toggleExcluded = (deviceId: string) => {
    const next = new Set(excluded);
    if (next.has(deviceId)) next.delete(deviceId); else next.add(deviceId);
    void save(settings.enabled, [...next].sort());
  };
  const auditCount = Math.min(settings.audit.length, 50);

  return (
    <section aria-label="Agent control">
      <SettingsGroup title="Agent control">
        <SettingRow label="Allow agent control" description={agentControlWarning()}>
          <Switch
            id="agent-control-enable"
            aria-label="Agent control"
            checked={settings.enabled}
            disabled={saving}
            onCheckedChange={(checked) => void save(checked, settings.excludedDeviceIds)}
          />
        </SettingRow>
        {saveError ? <ErrorNote error={saveError} className="px-4 py-2" /> : null}
        {settings.enabled || controlDevices.length > 0 ? (
          <div className="space-y-1.5 border-b border-border/50 px-4 py-3">
            <div className="text-[13px] font-medium text-foreground">Excluded devices</div>
            {controlDevices.length === 0 ? (
              <p className="text-[12px] text-muted-foreground">
                No paired devices with control access.
              </p>
            ) : (
              <ul aria-label="Agent control devices" className="space-y-1.5">
                {controlDevices.map((dev) => {
                  const isExcluded = excluded.has(dev.id);
                  const name = dev.name || dev.id;
                  return (
                    <li key={dev.id} className="flex items-center justify-between gap-4 text-[13px]">
                      <span className="truncate">{name}{isExcluded ? " (excluded)" : ""}</span>
                      <MicroButton
                        type="button"
                        variant="outline"
                        aria-pressed={isExcluded}
                        aria-label={`${isExcluded ? "Allow" : "Exclude"} agent control for ${name}`}
                        disabled={saving}
                        onClick={() => toggleExcluded(dev.id)}
                      >
                        {isExcluded ? "Allow" : "Exclude"}
                      </MicroButton>
                    </li>
                  );
                })}
              </ul>
            )}
          </div>
        ) : null}
        <div className="bg-card/30 px-4 py-2.5">
          <button
            type="button"
            aria-expanded={auditOpen}
            aria-controls="agent-control-audit-list"
            className="flex w-full items-center gap-1.5 text-left text-[12px] font-medium text-muted-foreground hover:text-foreground"
            onClick={() => setAuditOpen((open) => !open)}
          >
            {auditOpen ? <ChevronDown className="size-3.5" aria-hidden="true" /> : <ChevronRight className="size-3.5" aria-hidden="true" />}
            <span>Recent activity{auditCount > 0 ? ` (${auditCount})` : ""}</span>
          </button>
          {auditOpen ? (
            <div id="agent-control-audit-list" className="mt-2">
              {settings.audit.length === 0 ? (
                <p className="text-[12px] text-muted-foreground">No agent control activity yet.</p>
              ) : (
                <ol aria-label="Agent control audit" className="max-h-64 space-y-1 overflow-y-auto">
                  {settings.audit.slice(0, 50).map((record, index) => (
                    <li key={`${record.atMs}-${index}`} className="font-mono text-[12px] text-muted-foreground">
                      {new Date(record.atMs).toLocaleString("en-US")} {record.deviceId} {record.op}
                      {record.sessionId ? ` ${record.sessionId}` : ""} {record.code}
                      {record.text ? ` "${record.text}"` : ""}
                    </li>
                  ))}
                </ol>
              )}
            </div>
          ) : null}
        </div>
      </SettingsGroup>
    </section>
  );
}

function GatewayReadiness({ status }: { readonly status: RemoteGatewayStatus }) {
  let ready: boolean;
  let label: string;
  switch (status.mode) {
    case "relay":
      ready = Boolean(status.relayConnected && status.controlChannelConnected);
      label = ready ? "Relay Ready" : "Connecting to Relay";
      break;
    case "localNetwork":
    case "tailscale":
      ready = Boolean(status.localIp || status.boundAddress);
      label = ready ? "Local Ready" : "Starting";
      break;
    case "off":
      return null;
    default: {
      const unreachable: never = status.mode;
      return unreachable;
    }
  }
  return (
    <Badge
      variant="outline"
      role="status"
      className={`gap-1.5 rounded-full px-2 py-0.5 text-[12px] font-medium ${
        ready
          ? "border-status-success-border/40 bg-status-success-container text-status-success"
          : "border-status-warning-border/40 bg-status-warning-container text-status-warning"}`}
    >
      <span aria-hidden="true" className={`size-1.5 rounded-full ${ready ? "bg-status-success" : "bg-status-warning"}`} />
      {label}
    </Badge>
  );
}

export interface RemoteAccessSectionProps {
  /** Legacy diagnostics-only mode; renders AccessFactsCard and gateway warnings only. */
  detailsOnly?: boolean;
  /** Which slice of incoming access settings to render. */
  view?: "this-machine" | "advanced";
  /** Omit the page-level SettingsHeading when embedded inside Remote > This machine. */
  hideTitle?: boolean;
  /** Navigates to the Advanced tab when the user clicks "Change in Advanced". */
  onOpenAdvanced?: () => void;
  /** Optional slot rendered between Terminal access and Authorized Devices (e.g. Remote Desktop host). */
  desktopHostSlot?: ReactNode;
}

export function RemoteAccessSection({
  detailsOnly = false,
  view = "this-machine",
  hideTitle = false,
  onOpenAdvanced,
  desktopHostSlot,
}: RemoteAccessSectionProps = {}) {
  const { status, devices, loading, appliedRelayUrl, statusError, devicesError, autoTrust, autoTrustBusy } = useRemoteAccessState();
  const [confirmRevokeId, setConfirmRevokeId] = useState<string | null>(null);
  const [roleBusyId, setRoleBusyId] = useState<string | null>(null);
  const [actionError, setActionError] = useState<PlainError | string | null>(null);
  const [relayUrl, setRelayUrl] = useState(appliedRelayUrl);
  const [relayUrlDirty, setRelayUrlDirty] = useState(false);

  useEffect(() => {
    if (!relayUrlDirty) setRelayUrl(appliedRelayUrl);
  }, [appliedRelayUrl, relayUrlDirty]);

  const handleAutoTrustToggle = async (enabled: boolean) => {
    setActionError(null);
    try {
      await setAutoTrustDisabled(!enabled);
    } catch (error: unknown) {
      setActionError(plainError(error, "Couldn't update automatic trust."));
    }
  };

  const handleToggle = async (enabled: boolean) => {
    setActionError(null);
    try {
      await toggleRemoteAccess(enabled, relayUrl);
    } catch (error: unknown) {
      setActionError(plainError(error, "Couldn't update remote access."));
    }
  };

  const handleApplyRelay = async (url: string) => {
    setActionError(null);
    try {
      await applyRelayUrl(url);
      setRelayUrlDirty(false);
    } catch (error: unknown) {
      setActionError(plainError(error, "Couldn't apply the relay URL."));
    }
  };

  const handleSwitchToLocal = async () => {
    setActionError(null);
    try {
      await switchToLocalNetwork();
    } catch (error: unknown) {
      setActionError(plainError(error, "Couldn't switch to the local network."));
    }
  };

  const handleRouteChange = (route: "relay" | "localNetwork") => {
    if (route === "relay") {
      void handleApplyRelay(phoneRelay(appliedRelayUrl).url);
    } else {
      void handleSwitchToLocal();
    }
  };

  const handleRoleChange = async (dev: DeviceInfo, permission: DevicePermission) => {
    if (dev.permission === permission) return;
    setActionError(null);
    setRoleBusyId(dev.id);
    try {
      await setDevicePermission(dev.id, permission);
    } catch (error: unknown) {
      setActionError(plainError(error, "Couldn't change the device role."));
    } finally {
      setRoleBusyId(null);
    }
  };

  const handleRevoke = async (deviceId: string) => {
    setActionError(null);
    try {
      if (!await revokeDevice(deviceId)) {
        setActionError("Couldn't revoke the device. Refresh and try again.");
        return;
      }
      setConfirmRevokeId(null);
    } catch (error: unknown) {
      setActionError(plainError(error, "Couldn't revoke the device."));
    }
  };

  const diagnosticsBlock = (
    <section aria-label="Gateway diagnostics" className="space-y-3">
      {statusError ? (
        <p role="alert" className="text-[13px] text-destructive">
          Gateway status unavailable.{" "}
          <Button variant="outline" size="sm" onClick={() => void refreshStatus()}>Retry</Button>
        </p>
      ) : null}
      <AccessFactsCard status={status} statusError={statusError} />
      {status?.gateStatus && typeof status.gateStatus === "object" && "insecureLanGated" in status.gateStatus ? (
        <p data-testid="gateway-gate-warning" role="note" className="px-1 text-[12px] text-muted-foreground">
          Direct LAN access is gated: {status.gateStatus.insecureLanGated.reason}. Only loopback and trusted-overlay connections are accepted.
        </p>
      ) : null}
      {status && (status.relayUrl ? status.relayUrl !== DEFAULT_RELAY_ORIGIN : status.mode !== "off") ? (
        <p data-testid="legacy-gateway" className="px-1 text-[12px] text-muted-foreground">
          Legacy configuration. The existing connection is preserved; no automatic migration is performed.
        </p>
      ) : null}
    </section>
  );

  if (detailsOnly) return diagnosticsBlock;

  if (view === "advanced") {
    return (
      <section aria-label="Relay and trust settings" className="space-y-7">
        {actionError ? (
          <ErrorNote
            error={actionError}
            className="rounded-md border border-destructive/20 bg-destructive/10 p-2.5 text-[12px] leading-normal"
          />
        ) : null}

        <SettingsGroup
          title="Relay & trust"
          description="Only change these if you run your own relay or restrict automatic direct peer trust."
        >
          <SettingField
            label="Relay / Signaling Server URL"
            htmlFor="remote-relay-url"
            description="Use an HTTPS URL for your own relay. Account server settings live under Account."
          >
            <div className="flex min-w-0 flex-wrap items-center gap-2">
              <Input
                id="remote-relay-url"
                type="url"
                aria-label="Relay / Signaling Server URL"
                placeholder={DEFAULT_RELAY_PLACEHOLDER}
                value={relayUrl}
                onChange={(e) => { setRelayUrlDirty(true); setRelayUrl(e.target.value); }}
                className="h-8 w-full max-w-80 font-mono text-[13px]"
              />
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={loading || statusError || !status || !relayUrl.trim() || (status.mode === "relay" && relayUrl.trim() === appliedRelayUrl)}
                onClick={() => void handleApplyRelay(relayUrl)}
              >
                Apply relay URL
              </Button>
              {status?.mode === "relay" ? (
                <Button type="button" variant="outline" size="sm" disabled={loading || statusError} onClick={() => void handleSwitchToLocal()}>
                  Use local network
                </Button>
              ) : null}
            </div>
          </SettingField>

          {autoTrust ? (
            <SettingRow
              label="Automatic direct trust"
              description={
                <>
                  <span data-testid="auto-trust-state">
                    {autoTrust.enabled
                      ? "On: machines attested by your account are trusted for direct connections automatically."
                      : autoTrust.disabledByEnv
                        ? "Off: disabled by FERRYX_DIRECT_AUTO_TRUST on this machine."
                        : "Off: only manually trusted machines may connect directly."}
                  </span>
                  <span className="mt-1 block break-all font-mono" data-testid="pinned-account-key">
                    Pinned account key: {autoTrust.pinnedAccountKey ?? "None"}
                  </span>
                  <span className="mt-1 block text-muted-foreground" data-testid="pinned-account-key-guidance">
                    This key is this computer's identity for paired devices. It changes when the machine is reinstalled or its identity is reset. When it does, each paired device is asked to approve the new key once before reconnecting; make sure the key shown there matches this one, and if you did not expect a change, revoke the device below and pair it again.
                  </span>
                </>
              }
            >
              <Switch
                id="remote-auto-trust"
                aria-label="Automatic direct trust"
                checked={!autoTrust.disabledByEnv && !autoTrust.disabledBySetting}
                disabled={autoTrust.disabledByEnv || autoTrustBusy}
                onCheckedChange={(checked) => void handleAutoTrustToggle(checked)}
              />
            </SettingRow>
          ) : null}
        </SettingsGroup>

        {diagnosticsBlock}
      </section>
    );
  }

  const customRelayActive = Boolean(
    status?.enabled && status.mode === "relay" && appliedRelayUrl && appliedRelayUrl !== DEFAULT_RELAY_ORIGIN,
  );
  const currentRoute: "relay" | "localNetwork" = status?.mode === "relay" ? "relay" : "localNetwork";

  return (
    <section aria-labelledby="settings-remote-heading" aria-label="Access to This Machine">
      {!hideTitle ? (
        <SettingsHeading icon={<Radio />} title="Access to This Machine" description={ACCESS_DESCRIPTION} />
      ) : null}
      <h2 id="settings-remote-heading" className="sr-only">
        Remote Access
      </h2>

      {statusError ? (
        <p role="alert" className="mb-4 text-[13px] text-destructive">
          Gateway status unavailable.{" "}
          <Button variant="outline" size="sm" onClick={() => void refreshStatus()}>Retry</Button>
        </p>
      ) : null}

      {actionError ? (
        <ErrorNote
          error={actionError}
          className="mb-4 rounded-md border border-destructive/20 bg-destructive/10 p-2.5 text-[12px] leading-normal"
        />
      ) : null}

      <SettingsGroup
        title="Terminal & mobile access"
        description={ACCESS_DESCRIPTION}
        action={status?.enabled ? <GatewayReadiness status={status} /> : null}
      >
        <SettingRow
          label="Allow remote access"
          description={
            status && !status.enabled
              ? "Off. Turn this on to pair a phone or another device with this computer, then sign in on it with the same email as here. While off, this computer is reachable only from itself."
              : "On. This computer serves live terminal sessions to paired devices, and authorized devices reconnect automatically while this stays on."
          }
        >
          <Switch
            id="remote-access-enable"
            aria-label="Remote Access"
            checked={Boolean(status?.enabled)}
            disabled={loading || !status || statusError}
            onCheckedChange={(checked) => void handleToggle(checked)}
          />
        </SettingRow>

        {status?.enabled ? (
          <SettingRow
            label="Connection route"
            description={
              currentRoute === "relay"
                ? "Reachable from anywhere through the encrypted relay."
                : "Only devices on your local network or Tailscale can connect."
            }
          >
            <SegmentedControl<"relay" | "localNetwork">
              label="Connection route"
              value={currentRoute}
              options={ROUTE_OPTIONS}
              disabled={loading || statusError}
              onChange={handleRouteChange}
              className="w-52"
            />
          </SettingRow>
        ) : null}

        {customRelayActive ? (
          <div className="flex flex-wrap items-center justify-between gap-2 border-t border-border/50 bg-card/30 px-4 py-2.5 text-[12px] text-muted-foreground">
            <span>
              Using custom relay <span className="font-mono text-foreground">{appliedRelayUrl}</span>
            </span>
            {onOpenAdvanced ? (
              <MicroButton type="button" variant="ghost" onClick={onOpenAdvanced}>
                Change in Advanced
              </MicroButton>
            ) : null}
          </div>
        ) : null}
      </SettingsGroup>

      {desktopHostSlot ? <div className="mb-7">{desktopHostSlot}</div> : null}

      <SettingsGroup title="Authorized Devices" bare>
        <div className="space-y-3">
          {status?.enabled && status.mode !== "relay" ? (
            <PhoneRelayNotice
              relayUrl={appliedRelayUrl}
              disabled={loading || statusError}
              onSwitch={() => void handleApplyRelay(phoneRelay(appliedRelayUrl).url)}
            />
          ) : status ? (
            <p data-testid="phone-sign-in-hint" className="px-1 text-[12px] text-muted-foreground">
              To add a phone, {status.enabled ? "" : "turn on remote access, then "}open the Ferryx app on it and sign in with the same email as on this computer.
            </p>
          ) : null}
          {devicesError ? (
            <p role="alert" className="text-[13px] text-destructive">
              Authorized devices unavailable.{" "}
              <Button variant="outline" size="sm" onClick={() => void refreshStatus()}>Retry</Button>
            </p>
          ) : null}
          <div className="divide-y divide-border/50 rounded-[10px] border border-border bg-panel">
            {devices.length === 0 ? (
              <div className="p-4 text-center text-[13px] text-muted-foreground">No paired devices.</div>
            ) : (
              devices.map((dev) => (
                <div key={dev.id} className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
                  <div className="min-w-0 space-y-0.5">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-[13px] font-medium text-foreground">{dev.name || dev.id}</span>
                      <Badge
                        variant="secondary"
                        data-testid="device-access-scope"
                        data-scope={dev.accessScope ?? "mirror"}
                        className="rounded bg-muted px-1.5 py-0.5 text-[12px] text-muted-foreground shadow-none"
                      >
                        {dev.accessScope === "machine" ? "Paired machine" : "Mirror"}
                      </Badge>
                    </div>
                    <div className="text-[12px] text-muted-foreground">
                      {dev.lastSeenAt ? `Last active ${new Date(dev.lastSeenAt).toLocaleString("en-US")}` : `Device ID: ${dev.id}`}
                    </div>
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <SegmentedControl<DevicePermission>
                      label={`Role for ${dev.name || dev.id}`}
                      value={dev.permission}
                      options={ROLE_OPTIONS.map((option) => ({ ...option, ariaLabel: `${option.label} for ${dev.name || dev.id}` }))}
                      onChange={(permission) => void handleRoleChange(dev, permission)}
                      disabled={roleBusyId === dev.id || dev.accessScope === "machine"}
                      className="w-44"
                    />
                    {confirmRevokeId === dev.id ? (
                      <div className="flex items-center gap-1.5">
                        <MicroButton
                          type="button"
                          variant="destructive"
                          aria-label={`Confirm revoke ${dev.name || dev.id}`}
                          onClick={() => void handleRevoke(dev.id)}
                          className="font-medium"
                        >
                          Confirm Revoke
                        </MicroButton>
                        <MicroButton
                          type="button"
                          variant="outline"
                          onClick={() => setConfirmRevokeId(null)}
                          className="text-muted-foreground hover:bg-accent"
                        >
                          Cancel
                        </MicroButton>
                      </div>
                    ) : (
                      <MicroButton
                        type="button"
                        variant="ghost"
                        aria-label={`Revoke device ${dev.name || dev.id}`}
                        onClick={() => setConfirmRevokeId(dev.id)}
                        className="gap-1 text-muted-foreground hover:bg-destructive/10 hover:text-destructive"
                      >
                        <Trash2 className="size-3" />
                        Revoke
                      </MicroButton>
                    )}
                  </div>
                </div>
              ))
            )}
          </div>
        </div>
      </SettingsGroup>

      <MobileAppInstallCard />

      <DeviceGrantsCard devices={devices} />
      <AgentControlCard devices={devices} />
    </section>
  );
}

export { RemoteAccessSection as RemoteAccessSettings };
export default RemoteAccessSection;
