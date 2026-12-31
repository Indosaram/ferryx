import type { RunTarget } from "../../../lib/scopedContracts";
import { plainError, type PlainError } from "../../../lib/userFacingError";
import { tr } from "../../../mail/app/i18n/language";
import { useId, useState } from "react";
import { validateHost, type HostConfig } from "./model";
import { Button } from "../../../components/ui/button";
import { ErrorNote } from "../../../components/ui/ErrorNote";
import { Input } from "../../../components/ui/input";
import { Label } from "../../../components/ui/label";
import { Select, SelectTrigger, SelectValue, SelectContent, SelectItem } from "../../../components/ui/select";

export function RunOn({ value = { kind: "local" }, hosts, immutable, onChange }: { value?: RunTarget; hosts: readonly HostConfig[]; immutable?: boolean; onChange: (target: RunTarget) => void }) {
  let hostId: string | undefined;
  switch (value.kind) {
    case "pairedDaemon":
      return <div className="space-y-1 text-sm">
        <Button disabled aria-label="Run on" data-testid="run-on" data-host-id={value.hostId} data-target-kind={value.kind}>
          {tr(`Paired computer: ${value.hostId} (unavailable here)`, `연결된 컴퓨터: ${value.hostId} (여기서는 사용할 수 없음)`)}
        </Button>
      </div>;
    case "local": hostId = undefined; break;
    case "ssh": hostId = value.hostId; break;
    default: {
      const exhaustive: never = value;
      return exhaustive;
    }
  }
  const missing = hostId !== undefined && !hosts.some(host => host.id === hostId);
  return <div className="space-y-1 text-sm">
    <Select value={hostId ? `ssh:${hostId}` : "local"} disabled={immutable || missing} onValueChange={value => onChange(value === "local" ? { kind: "local" } : { kind: "ssh", hostId: value.slice(4) })}>
      <SelectTrigger aria-label="Run on" data-testid="run-on" data-host-id={hostId}><SelectValue /></SelectTrigger>
      <SelectContent><SelectItem value="local">Local</SelectItem>{hosts.map(host => <SelectItem key={host.id} value={`ssh:${host.id}`}>{host.name}</SelectItem>)}{missing && <SelectItem value={`ssh:${hostId}`}>Unavailable host</SelectItem>}</SelectContent>
    </Select>
    {missing && <p role="alert" className="text-muted-foreground">This host was removed. Restore its configuration to reconnect; this worktree will not run locally.</p>}
    {immutable && !missing && <p className="text-muted-foreground">Worktrees keep the target chosen at creation.</p>}
  </div>;
}

export interface HostSettingsProps {
  initial: HostConfig;
  save: (host: HostConfig) => Promise<void>;
  test: (host: HostConfig) => Promise<{ hostId: string; protocol: number }>;
  remove?: (hostId: string) => Promise<void>;
}
/** Desktop settings only: key/trust paths are not rendered in mobile host inventories. */
export function HostSettings({ initial, save, test, remove }: HostSettingsProps) {
  const id = useId();
  const [host, setHost] = useState(initial);
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState("");
  const [error, setError] = useState<PlainError | string | null>(null);
  const act = async (action: "save" | "test" | "remove") => {
    const invalid = action !== "remove" && validateHost(host);
    if (invalid) { setError(invalid); return; }
    setBusy(true); setError(null); setStatus("");
    try {
      if (action === "test") {
        const result = await test(host);
        if (result.protocol !== 1 || result.hostId !== host.id) {
          setError(tr("That computer's identity didn't match this host.", "그 컴퓨터의 신원이 이 호스트와 일치하지 않습니다."));
          return;
        }
        setStatus("Connected to the configured host.");
      }
      else if (action === "save") { await save(host); setStatus("Host saved."); }
      else { await remove?.(host.id); setStatus("Host removed. Remote processes remain running."); }
    } catch (caught) {
      const lead = action === "test"
        ? tr("Couldn't connect to this SSH host.", "이 SSH 호스트에 연결하지 못했습니다.")
        : action === "save"
          ? tr("Couldn't save this SSH host.", "이 SSH 호스트를 저장하지 못했습니다.")
          : tr("Couldn't remove this SSH host.", "이 SSH 호스트를 삭제하지 못했습니다.");
      setError(plainError(caught, lead));
    }
    finally { setBusy(false); }
  };
  const fields = [["name", "Name"], ["hostname", "Hostname"], ["user", "User"], ["identityFile", "Identity file"], ["proxyJump", "Proxy jump (optional)"], ["knownHostsFile", "Verified known-hosts file"]] as const;
  return <section data-testid="ssh-host" aria-labelledby={`${id}-heading`} className="space-y-4 text-foreground">
    <h3 id={`${id}-heading`} className="text-sm font-medium">SSH host</h3>
    <p className="text-sm text-muted-foreground">Host keys are never accepted automatically.</p>
    <form className="space-y-3" onSubmit={event => { event.preventDefault(); void act("save"); }}>
      <fieldset disabled={busy} className="grid gap-3 sm:grid-cols-2">
        {fields.map(([field, label]) => <div key={field} className="space-y-1"><Label htmlFor={`${id}-${field}`}>{label}</Label><Input id={`${id}-${field}`} value={host[field] ?? ""} onChange={event => setHost({ ...host, [field]: event.target.value || (field === "identityFile" || field === "proxyJump" ? null : "") })} autoComplete="off" spellCheck={false} /></div>)}
        <div className="space-y-1"><Label htmlFor={`${id}-port`}>Port</Label><Input id={`${id}-port`} type="number" min={1} max={65535} step={1} value={host.port} onChange={event => setHost({ ...host, port: Number(event.target.value) })} /></div>
      </fieldset>
      {error && <ErrorNote error={error} className="text-sm" />}
      <p role="status" className="text-sm text-muted-foreground">{busy ? "Connecting..." : status}</p>
      <div className="flex flex-wrap gap-2"><Button type="submit" size="sm" disabled={busy}>Save host</Button><Button type="button" variant="outline" size="sm" data-testid="ssh-test" disabled={busy} onClick={() => void act("test")}>Test connection</Button>{remove && <Button type="button" variant="ghost" size="sm" disabled={busy} onClick={() => void act("remove")}>Remove host</Button>}</div>
    </form>
  </section>;
}

export function RemoteReconnect({ reconnect }: { reconnect: () => Promise<void> }) {
  const [busy, setBusy] = useState(false); const [error, setError] = useState<PlainError | null>(null);
  return <div><Button data-testid="remote-reconnect" disabled={busy} onClick={async () => { setBusy(true); setError(null); try { await reconnect(); } catch (e) { setError(plainError(e, tr("Couldn't reconnect to that computer.", "그 컴퓨터에 다시 연결하지 못했습니다."))); } finally { setBusy(false); } }}>{busy ? tr("Reconnecting…", "다시 연결하는 중…") : tr("Reconnect", "다시 연결")}</Button>{error && <ErrorNote error={error} />}</div>;
}
