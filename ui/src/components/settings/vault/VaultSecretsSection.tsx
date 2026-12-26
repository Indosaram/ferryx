import { useCallback, useEffect, useState } from "react";
import { Plus, RotateCcw, Trash2 } from "lucide-react";

import { Badge } from "../../ui/badge";
import { Button } from "../../ui/button";
import { Input } from "../../ui/input";
import { AlertText, MicroButton, SubsectionHeading } from "../primitives";
import {
  addVaultSecret,
  deleteVaultSecret,
  extractVaultError,
  listRestorableVaultItems,
  listVaultDevices,
  listVaultItemVersions,
  listVaultSecrets,
  restoreVaultItem,
  type VaultItemKind,
  type VaultItemVersionSummary,
  type VaultRestorableItem,
  type VaultSecretSummary,
} from "../../../lib/vault";
import { VaultItemConflictPanel } from "./VaultItemConflictPanel";

const KINDS: readonly VaultItemKind[] = ["login", "api_key", "note", "ssh_key"];

const KIND_LABEL: Record<VaultItemKind, string> = {
  login: "Login",
  api_key: "API key",
  note: "Note",
  ssh_key: "SSH key",
};

/**
 * Adds, inspects, resolves conflicts on, restores, and removes agent-visible items.
 *
 * The typed value lives in one state field for as long as it is being typed and is cleared in
 * `finally` once the broker has answered, and on unmount — never kept for a retry.
 */
export function VaultSecretsSection() {
  const [secrets, setSecrets] = useState<VaultSecretSummary[]>([]);
  const [versionsById, setVersionsById] = useState<Record<string, VaultItemVersionSummary[]>>({});
  const [restorable, setRestorable] = useState<VaultRestorableItem[]>([]);
  const [deviceNames, setDeviceNames] = useState<Record<string, string>>({});
  const [restoringKey, setRestoringKey] = useState<string | null>(null);
  const [kind, setKind] = useState<VaultItemKind>("api_key");
  const [title, setTitle] = useState("");
  const [origin, setOrigin] = useState("");
  const [tags, setTags] = useState("");
  const [draftSecret, setDraftSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [listed, setListed] = useState<boolean | null>(null);

  const loadVersionsFor = useCallback((items: VaultSecretSummary[]) => {
    if (items.length === 0) {
      setVersionsById({});
      return;
    }
    void Promise.all(
      items.map((item) =>
        listVaultItemVersions(item.id)
          .then((versions) => [item.id, versions] as const)
          .catch(() => null),
      ),
    ).then((entries) => {
      const next: Record<string, VaultItemVersionSummary[]> = {};
      for (const entry of entries) {
        if (entry) next[entry[0]] = entry[1];
      }
      setVersionsById(next);
    });
  }, []);

  const loadRestorable = useCallback(() => {
    void listRestorableVaultItems()
      .then((items) => setRestorable(items))
      .catch(() => undefined);
  }, []);

  const reloadAll = useCallback(() => {
    void listVaultSecrets().then(
      (next) => {
        setSecrets(next);
        setListed(true);
        loadVersionsFor(next);
      },
      (failure: unknown) => {
        setListed(false);
        setError(describe(failure));
      },
    );
    loadRestorable();
  }, [loadRestorable, loadVersionsFor]);

  useEffect(() => {
    let cancelled = false;
    void listVaultSecrets().then(
      (next) => {
        if (cancelled) return;
        setSecrets(next);
        setListed(true);
        loadVersionsFor(next);
      },
      (failure: unknown) => {
        if (cancelled) return;
        setListed(false);
        setError(describe(failure));
      },
    );
    void listRestorableVaultItems()
      .then((items) => {
        if (!cancelled) setRestorable(items);
      })
      .catch(() => undefined);
    void listVaultDevices()
      .then((devices) => {
        if (cancelled) return;
        const map: Record<string, string> = {};
        for (const device of devices) {
          if (device.name) map[device.deviceId] = device.name;
        }
        setDeviceNames(map);
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
      setDraftSecret("");
    };
  }, [loadVersionsFor]);

  const submit = () => {
    if (busy) return;
    const trimmedTitle = title.trim();
    setBusy(true);
    setError(null);
    void addVaultSecret({
      kind,
      title: trimmedTitle,
      origin: origin.trim() || undefined,
      tags: tags
        .split(",")
        .map((tag) => tag.trim())
        .filter(Boolean),
      secret: draftSecret,
    })
      .then(
        (id) => {
          if (!id) return;
          setSecrets((prev) => [
            ...prev,
            { id, kind, title: trimmedTitle, tags: [], origin: origin.trim() || undefined, version: 1 },
          ]);
          setTitle("");
          setOrigin("");
          setTags("");
        },
        (failure: unknown) => setError(describe(failure)),
      )
      .finally(() => {
        setDraftSecret("");
        setBusy(false);
      });
  };

  const remove = (id: string) => {
    setError(null);
    void deleteVaultSecret(id).then(
      () => {
        setSecrets((prev) => prev.filter((item) => item.id !== id));
        setVersionsById((prev) => {
          const next = { ...prev };
          delete next[id];
          return next;
        });
      },
      (failure: unknown) => setError(describe(failure)),
    );
  };

  const restore = (id: string, rev: string) => {
    const key = `${id}:${rev}`;
    if (restoringKey) return;
    setRestoringKey(key);
    setError(null);
    void restoreVaultItem(id, rev)
      .then(
        () => reloadAll(),
        (failure: unknown) => setError(describe(failure)),
      )
      .finally(() => setRestoringKey(null));
  };

  return (
    <div className="space-y-4">
      <div className="space-y-3">
        <div className="grid gap-2 sm:grid-cols-2">
          <label className="space-y-1 text-[13px]">
            <span className="text-muted-foreground">Kind</span>
            <select
              value={kind}
              onChange={(event) => setKind(event.target.value as VaultItemKind)}
              data-testid="vault-secret-kind"
              aria-label="Secret kind"
              className="h-8 w-full rounded-md border border-input bg-background px-2 text-[13px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              {KINDS.map((item) => (
                <option key={item} value={item}>
                  {KIND_LABEL[item]}
                </option>
              ))}
            </select>
          </label>
          <label className="space-y-1 text-[13px]">
            <span className="text-muted-foreground">Title</span>
            <Input
              value={title}
              onChange={(event) => setTitle(event.target.value)}
              data-testid="vault-secret-title"
              aria-label="Secret title"
              className="h-8 text-[13px]"
            />
          </label>
          <label className="space-y-1 text-[13px]">
            <span className="text-muted-foreground">Origin</span>
            <Input
              value={origin}
              onChange={(event) => setOrigin(event.target.value)}
              data-testid="vault-secret-origin"
              aria-label="Secret origin"
              placeholder="https://example.com"
              className="h-8 text-[13px]"
            />
          </label>
          <label className="space-y-1 text-[13px]">
            <span className="text-muted-foreground">Tags</span>
            <Input
              value={tags}
              onChange={(event) => setTags(event.target.value)}
              data-testid="vault-secret-tags"
              aria-label="Secret tags"
              placeholder="cloud-host, billing"
              className="h-8 text-[13px]"
            />
          </label>
          <label className="space-y-1 text-[13px] sm:col-span-2">
            <span className="text-muted-foreground">Secret value</span>
            <Input
              type="password"
              value={draftSecret}
              onChange={(event) => setDraftSecret(event.target.value)}
              data-testid="vault-secret-value"
              aria-label="Secret value"
              autoComplete="off"
              spellCheck={false}
              className="h-8 text-[13px]"
            />
          </label>
        </div>
        <div className="flex justify-end">
          <MicroButton
            type="button"
            onClick={submit}
            disabled={busy || !title.trim() || !draftSecret}
            data-testid="vault-secret-add"
            className="px-3"
          >
            <Plus className="size-3" /> {busy ? "Saving..." : "Add secret"}
          </MicroButton>
        </div>

        <div className="divide-y divide-border/40 border-t border-border">
          {secrets.length === 0 ? (
            <p data-testid="vault-secrets-empty" className="py-3 text-center text-[13px] text-muted-foreground">
              {listed === false ? "The vault cannot list items yet." : "No agent secrets saved."}
            </p>
          ) : (
            secrets.map((secret) => {
              const versions = versionsById[secret.id] ?? [];
              const liveVersions = versions.filter((entry) => !entry.deleted);
              const hasConflict = liveVersions.length > 1;
              return (
                <div key={secret.id} className="py-2 text-[13px]">
                  <div data-testid="vault-secret-row" className="flex items-center gap-2">
                    <div className="min-w-0 flex-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="truncate font-medium">{secret.title}</span>
                        {hasConflict ? (
                          <Badge
                            variant="outline"
                            data-testid="vault-secret-conflict-badge"
                            className="border-status-warning-on/40 bg-status-warning-container text-status-warning-on"
                          >
                            {liveVersions.length === 2 ? "Two versions" : `${liveVersions.length} versions`}
                          </Badge>
                        ) : null}
                      </div>
                      <div className="truncate text-muted-foreground">
                        {KIND_LABEL[secret.kind]}
                        {secret.origin ? ` · ${secret.origin}` : ""}
                      </div>
                    </div>
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => remove(secret.id)}
                      data-testid="vault-secret-delete"
                      aria-label={`Delete ${secret.title}`}
                      className="size-7 shrink-0 p-0"
                    >
                      <Trash2 className="size-3" />
                    </Button>
                  </div>
                  {hasConflict ? (
                    <VaultItemConflictPanel
                      item={secret}
                      versions={liveVersions}
                      deviceNames={deviceNames}
                      onResolved={() => reloadAll()}
                      onError={setError}
                    />
                  ) : null}
                </div>
              );
            })
          )}
        </div>
      </div>

      {restorable.length > 0 ? (
        <div data-testid="vault-restorable-section" className="space-y-2 border-t border-border pt-3">
          <SubsectionHeading>Recently deleted (restorable)</SubsectionHeading>
          <div className="divide-y divide-border/40 border-t border-border/60">
            {restorable.flatMap((entry) =>
              entry.versions
                .filter((version) => version.restorable)
                .map((version) => {
                  const key = `${entry.id}:${version.rev}`;
                  const writerLabel = deviceNames[version.writer] ?? version.writer;
                  return (
                    <div
                      key={key}
                      data-testid="vault-restorable-row"
                      className="flex flex-wrap items-center justify-between gap-2 py-2 text-[13px]"
                    >
                      <div className="min-w-0 flex-1">
                        <div className="truncate font-medium">{version.title ?? entry.id}</div>
                        <div className="truncate text-[12px] text-muted-foreground">
                          {version.kind ? KIND_LABEL[version.kind] : "Item"}
                          {version.origin ? ` · ${version.origin}` : ""}
                          {writerLabel ? ` · ${writerLabel}` : ""}
                        </div>
                      </div>
                      <MicroButton
                        type="button"
                        variant="outline"
                        disabled={restoringKey !== null}
                        onClick={() => restore(entry.id, version.rev)}
                        data-testid="vault-item-restore"
                        className="gap-1"
                      >
                        <RotateCcw className="size-3" aria-hidden />
                        {restoringKey === key ? "Restoring..." : "Restore"}
                      </MicroButton>
                    </div>
                  );
                }),
            )}
          </div>
        </div>
      ) : null}

      {error ? <AlertText>{error}</AlertText> : null}
    </div>
  );
}

function describe(failure: unknown): string {
  const { code, message } = extractVaultError(failure);
  return message === code ? code : `${code}: ${message}`;
}
