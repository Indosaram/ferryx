import { useCallback, useEffect, useState } from "react";
import { ShieldCheck } from "lucide-react";

import { Input } from "../../ui/input";
import { AlertText, FieldLabel, MicroButton } from "../primitives";
import {
  describePin,
  extractVaultError,
  listRemotePins,
  remotePinDigest,
  removeRemotePin,
  upsertRemotePin,
  vaultErrorCode,
  type VaultRemotePin,
  type VaultRemotePinParam,
} from "../../../lib/vault";

type Draft = {
  name: string;
  programPath: string;
  argv: string;
  params: string;
  envName: string;
  items: string;
  machine: string;
};

const EMPTY_DRAFT: Draft = {
  name: "",
  programPath: "",
  argv: "",
  params: "",
  envName: "VAULT_SECRET",
  items: "",
  machine: "",
};

function splitList(value: string): string[] {
  return value
    .split(/[\n,]/)
    .map((entry) => entry.trim())
    .filter(Boolean);
}

function parseParams(value: string): VaultRemotePinParam[] | null {
  const lines = value
    .split(/\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  if (lines.length === 0) return [];
  const params: VaultRemotePinParam[] = [];
  for (const line of lines) {
    const match = /^([A-Za-z0-9_]+)(?::(.+))?$/.exec(line);
    if (!match) return null;
    const [, name, pattern] = match;
    params.push(pattern ? { name, pattern } : { name });
  }
  return params;
}

function describeError(failure: unknown): string {
  const { code, message } = extractVaultError(failure);
  return message === code ? code : `${code}: ${message}`;
}

export function VaultRemotePinsSection() {
  const [pins, setPins] = useState<VaultRemotePin[]>([]);
  const [draft, setDraft] = useState<Draft>(EMPTY_DRAFT);
  const [digest, setDigest] = useState<string | null>(null);
  const [review, setReview] = useState<VaultRemotePin | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      setPins(await listRemotePins());
      setError(null);
    } catch (failure) {
      setError(describeError(failure));
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const hashPath = async () => {
    if (!draft.programPath.trim()) return;
    try {
      setDigest(await remotePinDigest(draft.programPath.trim()));
      setError(null);
    } catch (failure) {
      setDigest(null);
      setError(describeError(failure));
    }
  };

  const prepare = () => {
    const items = splitList(draft.items);
    const params = parseParams(draft.params);
    if (params === null) {
      setError("params must be one per line: name or name:^[regex]$");
      return;
    }
    if (!draft.name.trim() || !draft.programPath.trim() || !digest || items.length === 0) {
      setError("a pin needs a name, a program, its digest and at least one item id");
      return;
    }
    setReview({
      name: draft.name.trim(),
      programPath: draft.programPath.trim(),
      programSha256: digest,
      argv: splitList(draft.argv),
      params,
      items,
      machine: draft.machine.trim() || null,
      envName: draft.envName.trim() || "VAULT_SECRET",
    });
    setError(null);
  };

  const approve = async () => {
    if (!review) return;
    setBusy(true);
    try {
      await upsertRemotePin(review);
      setReview(null);
      setDraft(EMPTY_DRAFT);
      setDigest(null);
      await refresh();
    } catch (failure) {
      const code = vaultErrorCode(failure);
      setError(
        code === "REMOTE_PIN_REJECTED"
          ? "the vault machine did not confirm this pin"
          : describeError(failure),
      );
    } finally {
      setBusy(false);
    }
  };

  const remove = async (name: string) => {
    setBusy(true);
    try {
      await removeRemotePin(name);
      await refresh();
    } catch (failure) {
      setError(describeError(failure));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="space-y-4" data-testid="vault-remote-pins-section">
      <p className="flex items-center gap-2 text-[11.5px] text-muted-foreground">
        <ShieldCheck className="size-3.5" aria-hidden />
        A remote machine may only run programs pinned here, and only against the listed items.
      </p>

      {pins.length === 0 ? (
        <p className="text-[11.5px] text-muted-foreground">No pins yet.</p>
      ) : (
        <ul className="space-y-2">
          {pins.map((pin) => (
            <li key={pin.name} className="rounded-md border p-3">
              <div className="flex items-start justify-between gap-3">
                <pre className="overflow-x-auto whitespace-pre-wrap text-[11.5px]">{describePin(pin)}</pre>
                <MicroButton variant="outline" disabled={busy} onClick={() => void remove(pin.name)}>
                  Remove
                </MicroButton>
              </div>
            </li>
          ))}
        </ul>
      )}

      <div className="grid gap-3 sm:grid-cols-2">
        <div className="space-y-1">
          <FieldLabel htmlFor="pin-name">Name</FieldLabel>
          <Input id="pin-name" value={draft.name} onChange={(event) => setDraft({ ...draft, name: event.target.value })} />
        </div>
        <div className="space-y-1">
          <FieldLabel htmlFor="pin-env">Secret env var</FieldLabel>
          <Input id="pin-env" value={draft.envName} onChange={(event) => setDraft({ ...draft, envName: event.target.value })} />
        </div>
        <div className="space-y-1 sm:col-span-2">
          <FieldLabel htmlFor="pin-program">Program path</FieldLabel>
          <div className="flex gap-2">
            <Input
              id="pin-program"
              value={draft.programPath}
              onChange={(event) => {
                setDraft({ ...draft, programPath: event.target.value });
                setDigest(null);
              }}
            />
            <MicroButton variant="outline" onClick={() => void hashPath()}>Hash</MicroButton>
          </div>
          {digest ? <p className="text-[11.5px] text-muted-foreground">sha256: {digest}</p> : null}
        </div>
        <div className="space-y-1 sm:col-span-2">
          <FieldLabel htmlFor="pin-argv">Arguments (one per line; use {"{param}"} for params)</FieldLabel>
          <textarea id="pin-argv" className="min-h-20 w-full rounded-md border bg-transparent p-2 text-[11.5px]" value={draft.argv} onChange={(event) => setDraft({ ...draft, argv: event.target.value })} />
        </div>
        <div className="space-y-1 sm:col-span-2">
          <FieldLabel htmlFor="pin-params">Params (one per line: name or name:^[regex]$)</FieldLabel>
          <textarea id="pin-params" className="min-h-16 w-full rounded-md border bg-transparent p-2 text-[11.5px]" value={draft.params} onChange={(event) => setDraft({ ...draft, params: event.target.value })} />
        </div>
        <div className="space-y-1">
          <FieldLabel htmlFor="pin-items">Item ids</FieldLabel>
          <textarea id="pin-items" className="min-h-16 w-full rounded-md border bg-transparent p-2 text-[11.5px]" value={draft.items} onChange={(event) => setDraft({ ...draft, items: event.target.value })} />
        </div>
        <div className="space-y-1">
          <FieldLabel htmlFor="pin-machine">Machine id (blank for any)</FieldLabel>
          <Input id="pin-machine" value={draft.machine} onChange={(event) => setDraft({ ...draft, machine: event.target.value })} />
        </div>
      </div>

      {review ? (
        <div className="space-y-2 rounded-md border border-status-warning-border p-3">
          <p className="text-[11.5px] font-medium">The vault machine will ask you to confirm exactly this:</p>
          <pre className="overflow-x-auto whitespace-pre-wrap text-[11.5px]">{describePin(review)}</pre>
          <div className="flex gap-2">
            <MicroButton disabled={busy} onClick={() => void approve()}>Approve and confirm</MicroButton>
            <MicroButton variant="outline" disabled={busy} onClick={() => setReview(null)}>Cancel</MicroButton>
          </div>
        </div>
      ) : (
        <MicroButton disabled={busy} onClick={prepare}>Review pin</MicroButton>
      )}

      {error ? <AlertText>{error}</AlertText> : null}
    </div>
  );
}
