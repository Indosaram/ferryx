import { useCallback, useEffect, useRef, useState } from "react";
import { Eye, Pencil, Plus, RotateCcw, Trash2 } from "lucide-react";

import { Badge } from "../../ui/badge";
import { Button } from "../../ui/button";
import { ErrorNote } from "../../ui/ErrorNote";
import { MicroButton, SubsectionHeading } from "../primitives";
import { errorDetail, plainError, type PlainError } from "../../../lib/userFacingError";
import {
  addVaultSecret,
  deleteVaultSecret,
  extractVaultError,
  getVaultItem,
  listRestorableVaultItems,
  listVaultDevices,
  listVaultItemVersions,
  listVaultSecrets,
  patchVaultItem,
  restoreVaultItem,
  revealVaultSecret,
  type VaultItemVersionSummary,
  type VaultRestorableItem,
  type VaultSecretSummary,
} from "../../../lib/vault";
import { tr } from "../../../mail/app/i18n/language";
import { VaultItemConflictPanel } from "./VaultItemConflictPanel";
import {
  draftFromForm,
  EMPTY_VAULT_ITEM,
  formFromItem,
  isVaultItemComplete,
  patchFromForm,
  VAULT_KIND_LABEL,
  VaultItemFields,
  type VaultItemForm,
} from "./VaultItemFields";

/** How long a revealed value stays on screen. */
export const REVEAL_MS = 20_000;

/** Maximum concurrent `listVaultItemVersions` IPCs so large vaults never storm the broker. */
const MAX_CONCURRENT_VERSION_FETCHES = 4;

/** Cap initial eager conflict-version probes on mount to the first visible page; remaining items load on demand. */
const INITIAL_VERSION_CHECK_LIMIT = 25;

/**
 * Adds, shows, edits, resolves conflicts on, restores, and removes agent-visible items.
 *
 * The typed value lives in one state field for as long as it is being typed and is cleared in
 * `finally` once the broker has answered, and on unmount — never kept for a retry.
 */
export function VaultSecretsSection() {
  const [secrets, setSecrets] = useState<VaultSecretSummary[]>([]);
  const [form, setForm] = useState<VaultItemForm>(EMPTY_VAULT_ITEM);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [versionsById, setVersionsById] = useState<Record<string, VaultItemVersionSummary[]>>({});
  const [restorable, setRestorable] = useState<VaultRestorableItem[]>([]);
  const [deviceNames, setDeviceNames] = useState<Record<string, string>>({});
  const [restoringKey, setRestoringKey] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | string | null>(null);
  const [listed, setListed] = useState<boolean | null>(null);
  const loadedVersionByIdRef = useRef<Map<string, number>>(new Map());
  const versionLoadSeqRef = useRef(0);

  const loadVersionsFor = useCallback((items: VaultSecretSummary[], forceIds?: ReadonlySet<string>) => {
    const seq = ++versionLoadSeqRef.current;
    if (items.length === 0) {
      loadedVersionByIdRef.current.clear();
      setVersionsById({});
      return;
    }

    const activeIds = new Set(items.map((item) => item.id));
    for (const cachedId of loadedVersionByIdRef.current.keys()) {
      if (!activeIds.has(cachedId)) loadedVersionByIdRef.current.delete(cachedId);
    }

    const candidates: VaultSecretSummary[] = [];
    const seen = new Set<string>();
    const consider = (item: VaultSecretSummary, force: boolean) => {
      if (seen.has(item.id)) return;
      if (!force && loadedVersionByIdRef.current.get(item.id) === item.version) return;
      seen.add(item.id);
      candidates.push(item);
    };

    if (forceIds && forceIds.size > 0) {
      for (const item of items) {
        if (forceIds.has(item.id)) consider(item, true);
      }
    }
    const eagerLimit = Math.min(items.length, INITIAL_VERSION_CHECK_LIMIT);
    for (let i = 0; i < eagerLimit; i += 1) {
      consider(items[i], false);
    }

    if (candidates.length === 0) {
      setVersionsById((prev) => {
        let changed = false;
        const pruned: Record<string, VaultItemVersionSummary[]> = {};
        for (const [id, versions] of Object.entries(prev)) {
          if (activeIds.has(id)) pruned[id] = versions;
          else changed = true;
        }
        return changed ? pruned : prev;
      });
      return;
    }

    let cursor = 0;
    const fetched: Array<readonly [string, number, VaultItemVersionSummary[]]> = [];
    const workerCount = Math.min(MAX_CONCURRENT_VERSION_FETCHES, candidates.length);
    const runWorker = async () => {
      while (cursor < candidates.length) {
        if (seq !== versionLoadSeqRef.current) return;
        const item = candidates[cursor];
        cursor += 1;
        try {
          const versions = await listVaultItemVersions(item.id);
          if (seq !== versionLoadSeqRef.current) return;
          fetched.push([item.id, item.version, versions] as const);
        } catch {
          // Ignore per-item version fetch failures; the row still renders.
        }
      }
    };

    void Promise.all(Array.from({ length: workerCount }, () => runWorker())).then(() => {
      if (seq !== versionLoadSeqRef.current) return;
      setVersionsById((prev) => {
        const next: Record<string, VaultItemVersionSummary[]> = {};
        for (const [id, versions] of Object.entries(prev)) {
          if (activeIds.has(id)) next[id] = versions;
        }
        for (const [id, version, versions] of fetched) {
          loadedVersionByIdRef.current.set(id, version);
          next[id] = versions;
        }
        return next;
      });
    });
  }, []);

  const loadRestorable = useCallback(() => {
    void listRestorableVaultItems()
      .then((items) => setRestorable(items))
      .catch(() => undefined);
  }, []);

  const load = useCallback(
    (forceIds?: ReadonlySet<string>) =>
      listVaultSecrets().then(
        (next) => {
          setSecrets(next);
          setListed(true);
          loadVersionsFor(next, forceIds);
        },
        (failure: unknown) => {
          setListed(false);
          setError(secretError(failure, tr("Couldn't load saved secrets.", "저장된 비밀 목록을 불러오지 못했습니다.")));
        },
      ),
    [loadVersionsFor],
  );

  const reloadAll = useCallback((forceIds?: ReadonlySet<string>) => {
    void load(forceIds);
    loadRestorable();
  }, [load, loadRestorable]);

  useEffect(() => {
    let cancelled = false;
    const loadedVersionCache = loadedVersionByIdRef.current;
    void load();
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
      versionLoadSeqRef.current += 1;
      loadedVersionCache.clear();
      setForm(EMPTY_VAULT_ITEM);
    };
  }, [load]);

  const submit = () => {
    if (busy) return;
    setBusy(true);
    setError(null);
    void addVaultSecret(draftFromForm(form))
      .then(
        () => {
          setForm({ ...EMPTY_VAULT_ITEM, kind: form.kind });
          return load();
        },
        (failure: unknown) =>
          setError(secretError(failure, tr("Couldn't save that secret.", "비밀을 저장하지 못했습니다."))),
      )
      .finally(() => {
        setForm((current) => ({ ...current, secret: "" }));
        setBusy(false);
      });
  };

  const remove = (id: string) => {
    setError(null);
    void deleteVaultSecret(id).then(
      () => {
        loadedVersionByIdRef.current.delete(id);
        setSecrets((prev) => prev.filter((item) => item.id !== id));
        setVersionsById((prev) => {
          const next = { ...prev };
          delete next[id];
          return next;
        });
      },
      (failure: unknown) =>
        setError(secretError(failure, tr("Couldn't delete that secret.", "비밀을 삭제하지 못했습니다."))),
    );
  };

  const restore = (id: string, rev: string) => {
    const key = `${id}:${rev}`;
    if (restoringKey) return;
    setRestoringKey(key);
    setError(null);
    void restoreVaultItem(id, rev)
      .then(
        () => reloadAll(new Set([id])),
        (failure: unknown) =>
          setError(secretError(failure, tr("Couldn't restore that item.", "항목을 복원하지 못했습니다."))),
      )
      .finally(() => setRestoringKey(null));
  };

  return (
    <div className="space-y-4">
      <div className="space-y-3">
        {editingId === null ? (
          <>
            <VaultItemFields form={form} onChange={setForm} />
            <div className="flex justify-end">
              <MicroButton
                type="button"
                onClick={submit}
                disabled={busy || !isVaultItemComplete(form)}
                data-testid="vault-secret-add"
                className="px-3"
              >
                <Plus className="size-3" /> {busy ? "Saving..." : "Add secret"}
              </MicroButton>
            </div>
          </>
        ) : null}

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
                <div key={secret.id} data-testid="vault-secret-row" className="space-y-2 py-2 text-[13px]">
                  <div className="flex items-center gap-2">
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
                        {VAULT_KIND_LABEL[secret.kind]}
                        {secret.origin ? ` · ${secret.origin}` : ""}
                      </div>
                    </div>
                    <RevealButton id={secret.id} title={secret.title} onError={setError} />
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => {
                        setForm(EMPTY_VAULT_ITEM);
                        const nextEditingId = editingId === secret.id ? null : secret.id;
                        setEditingId(nextEditingId);
                        if (nextEditingId && loadedVersionByIdRef.current.get(secret.id) !== secret.version) {
                          loadVersionsFor([secret], new Set([secret.id]));
                        }
                      }}
                      data-testid="vault-secret-edit"
                      aria-label={`Edit ${secret.title}`}
                      aria-expanded={editingId === secret.id}
                      className="size-7 shrink-0 p-0"
                    >
                      <Pencil className="size-3" />
                    </Button>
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
                  {editingId === secret.id ? (
                    <ItemEditor
                      id={secret.id}
                      onClose={() => setEditingId(null)}
                      onSaved={() => {
                        setEditingId(null);
                        void load(new Set([secret.id]));
                      }}
                    />
                  ) : null}
                  {hasConflict ? (
                    <VaultItemConflictPanel
                      item={secret}
                      versions={liveVersions}
                      deviceNames={deviceNames}
                      onResolved={() => reloadAll(new Set([secret.id]))}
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
                          {version.kind ? VAULT_KIND_LABEL[version.kind] : "Item"}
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
      {error ? <ErrorNote error={error} className="text-[13px]" /> : null}
    </div>
  );
}

function ItemEditor({ id, onClose, onSaved }: { id: string; onClose: () => void; onSaved: () => void }) {
  const [form, setForm] = useState<VaultItemForm | null>(null);
  const [stored, setStored] = useState<VaultItemForm["source"]>("builtin");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  useEffect(() => {
    let cancelled = false;
    void getVaultItem(id).then(
      (item) => {
        if (cancelled) return;
        const next = formFromItem(item);
        setForm(next);
        setStored(next.source);
      },
      (failure: unknown) => {
        if (!cancelled) {
          setError(secretError(failure, tr("Couldn't load that item.", "항목을 불러오지 못했습니다.")));
        }
      },
    );
    return () => {
      cancelled = true;
      setForm(null);
    };
  }, [id]);

  const save = () => {
    if (!form || busy) return;
    setBusy(true);
    setError(null);
    void patchVaultItem(id, patchFromForm(form))
      .then(onSaved, (failure: unknown) =>
        setError(secretError(failure, tr("Couldn't save your changes.", "변경 사항을 저장하지 못했습니다."))),
      )
      .finally(() => {
        setForm((current) => current && { ...current, secret: "" });
        setBusy(false);
      });
  };

  return (
    <div data-testid="vault-secret-editor" className="space-y-3 rounded-md bg-panel p-3">
      {form ? <VaultItemFields form={form} onChange={setForm} editing /> : null}
      {error ? <ErrorNote error={error} className="text-[13px]" /> : null}
      <div className="flex justify-end gap-2">
        <MicroButton type="button" variant="outline" onClick={onClose}>
          Cancel
        </MicroButton>
        <MicroButton
          type="button"
          onClick={save}
          disabled={busy || !form || !isVaultItemComplete(form, stored)}
          data-testid="vault-secret-save"
        >
          {busy ? "Saving..." : "Save"}
        </MicroButton>
      </div>
    </div>
  );
}

/** Shows a value after the OS confirms the owner. It is written to the element only, never to state. */
function RevealButton({
  id,
  title,
  onError,
}: {
  id: string;
  title: string;
  onError: (error: PlainError | null) => void;
}) {
  const output = useRef<HTMLElement>(null);
  const timer = useRef<number>();

  const clear = () => {
    window.clearTimeout(timer.current);
    if (output.current) output.current.textContent = "";
  };
  useEffect(() => () => window.clearTimeout(timer.current), []);

  const reveal = () => {
    if (output.current?.textContent) {
      clear();
      return;
    }
    onError(null);
    void revealVaultSecret(id).then(
      (value) => {
        if (!output.current) return;
        output.current.textContent = value;
        timer.current = window.setTimeout(clear, REVEAL_MS);
      },
      (failure: unknown) =>
        onError(secretError(failure, tr("Couldn't show that secret.", "비밀 값을 표시하지 못했습니다."))),
    );
  };

  return (
    <>
      <code ref={output} data-testid="vault-secret-revealed" className="max-w-[45%] select-text break-all text-[12px]" />
      <Button
        type="button"
        variant="outline"
        size="sm"
        onClick={reveal}
        data-testid="vault-secret-reveal"
        aria-label={`Show or hide ${title}`}
        className="size-7 p-0"
      >
        <Eye className="size-3" />
      </Button>
    </>
  );
}

function secretError(failure: unknown, lead: string): PlainError {
  switch (extractVaultError(failure).code) {
    case "USER_CANCELLED":
    case "PRESENCE_DENIED":
    case "APPROVAL_PRESENCE_DENIED":
      return {
        text: tr("Confirmation was cancelled.", "확인이 취소되었습니다."),
        detail: errorDetail(failure),
      };
    case "POLICY_DENIED":
      return {
        text: tr("This action isn't allowed by your vault policy.", "보관함 정책에 따라 이 작업을 수행할 수 없습니다."),
        detail: errorDetail(failure),
      };
    case "ITEM_NOT_FOUND":
      return {
        text: tr("That item no longer exists.", "그 항목은 더 이상 없습니다."),
        detail: errorDetail(failure),
      };
    case "METHOD_NOT_AVAILABLE":
    case "DAEMON_UPGRADE_REQUIRED":
      return {
        text: tr(
          "This version of Ferryx doesn't support this yet. Update Ferryx and try again.",
          "현재 Ferryx 버전에서는 이 기능을 지원하지 않습니다. Ferryx를 업데이트한 뒤 다시 시도하세요.",
        ),
        detail: errorDetail(failure),
      };
    case "BROKER_UNAVAILABLE":
      return {
        text: tr("The vault service is not available right now.", "지금은 보관함 서비스를 사용할 수 없습니다."),
        detail: errorDetail(failure),
      };
    case "VAULT_UNAVAILABLE":
      return {
        text: tr("The vault needs the desktop app.", "보관함을 사용하려면 데스크톱 앱이 필요합니다."),
        detail: errorDetail(failure),
      };
    default:
      return plainError(failure, lead);
  }
}
