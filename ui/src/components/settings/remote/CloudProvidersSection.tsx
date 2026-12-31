import { useCallback, useEffect, useState } from "react";
import { AlertCircle, Cloud, KeyRound } from "lucide-react";
import { Button } from "../../ui/button";
import { ErrorNote } from "../../ui/ErrorNote";
import { Input } from "../../ui/input";
import { MicroButton } from "../primitives";
import {
  listCloudProviders,
  migrateCloudSecrets,
  setCloudProviderSecret,
  type CloudProviderStatus,
} from "../../../lib/cloudHost";
import { plainError, type PlainError } from "../../../lib/userFacingError";
import { tr } from "../../../mail/app/i18n/language";

const PLAIN_TEXT_KEYS = new Set(["BL_WORKSPACE", "FERRYX_CODESPACE_REPO", "FERRYX_CODESPACE_MACHINE"]);

export interface CloudProvidersSectionProps {
  providers?: CloudProviderStatus[];
  onUpdated?: (providers: CloudProviderStatus[]) => void;
  /** Render the loading, error and empty cards when shown as its own tab. */
  showEmpty?: boolean;
}

export function CloudProvidersSection({ providers: initialProviders, onUpdated, showEmpty = false }: CloudProvidersSectionProps) {
  const [providers, setProviders] = useState<CloudProviderStatus[]>(initialProviders ?? []);
  const [loading, setLoading] = useState(!initialProviders);
  const [loadError, setLoadError] = useState<PlainError | string | null>(null);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [savingKey, setSavingKey] = useState<string | null>(null);
  const [migrating, setMigrating] = useState(false);
  const [error, setError] = useState<PlainError | string | null>(null);

  const load = useCallback(async () => {
    if (initialProviders) return;
    setLoading(true);
    setLoadError(null);
    try {
      setProviders(await listCloudProviders());
    } catch (cause) {
      setLoadError(plainError(cause, tr("Couldn't load cloud providers.", "클라우드 제공자를 불러오지 못했습니다.")));
    } finally {
      setLoading(false);
    }
  }, [initialProviders]);

  useEffect(() => {
    if (initialProviders) {
      setProviders(initialProviders);
      return;
    }
    void load();
  }, [initialProviders, load]);

  if (providers.length === 0) {
    if (!showEmpty) return null;
    return (
      <section aria-labelledby="remote-cloud-providers" className="space-y-2.5">
        <header className="px-1">
          <h2 id="remote-cloud-providers" className="flex items-center gap-1.5 text-[13px] font-semibold text-foreground">
            <Cloud className="size-3.5 text-muted-foreground" />
            Cloud providers
          </h2>
          <p className="mt-0.5 text-[12px] text-muted-foreground">
            Configure once. Cloud tasks pick a ready provider automatically and remove disposable boxes when done.
          </p>
        </header>
        {loadError ? (
          <div className="flex items-start gap-2 rounded-md border border-destructive/50 bg-destructive/10 p-2.5 text-[12px] text-destructive">
            <AlertCircle className="mt-0.5 size-4 shrink-0" />
            <ErrorNote error={loadError} className="min-w-0 flex-1" />
            <MicroButton type="button" variant="outline" onClick={() => void load()}>
              Retry
            </MicroButton>
          </div>
        ) : (
          <div
            role="status"
            className="rounded-[10px] border border-border bg-panel px-4 py-8 text-center text-[13px] text-muted-foreground"
          >
            {loading ? "Loading cloud providers..." : "No cloud providers available in this environment."}
          </div>
        )}
      </section>
    );
  }
  const readyCount = providers.filter((p) => p.configured).length;

  const handleSave = async (provider: CloudProviderStatus) => {
    setError(null);
    setSavingKey(provider.id);
    try {
      let latest = providers;
      for (const key of provider.secretKeys) {
        const val = drafts[key]?.trim();
        if (val) {
          latest = await setCloudProviderSecret(key, val);
        }
      }
      setProviders(latest);
      onUpdated?.(latest);
      setEditingId(null);
      setDrafts((prev) => {
        const next = { ...prev };
        for (const key of provider.secretKeys) delete next[key];
        return next;
      });
    } catch (cause) {
      setError(plainError(cause, tr("Couldn't save the provider key.", "제공자 키를 저장하지 못했습니다.")));
    } finally {
      setSavingKey(null);
    }
  };

  const handleClear = async (provider: CloudProviderStatus) => {
    setError(null);
    setSavingKey(provider.id);
    try {
      let latest = providers;
      for (const key of provider.secretKeys) {
        latest = await setCloudProviderSecret(key, null);
      }
      setProviders(latest);
      onUpdated?.(latest);
      setEditingId(null);
    } catch (cause) {
      setError(plainError(cause, tr("Couldn't clear the provider key.", "제공자 키를 삭제하지 못했습니다.")));
    } finally {
      setSavingKey(null);
    }
  };

  const handleMigrate = async () => {
    setError(null);
    setMigrating(true);
    try {
      const report = await migrateCloudSecrets();
      const rows = await listCloudProviders();
      setProviders(rows);
      onUpdated?.(rows);
      setEditingId(null);
      setDrafts({});
      if (report.migrated === 0) {
        setError(
          report.skipped > 0
            ? tr("Every cloud key was already in the vault.", "모든 클라우드 키가 이미 보관함에 있습니다.")
            : tr("No cloud provider keys were found in the plaintext file.", "일반 텍스트 파일에서 클라우드 제공자 키를 찾지 못했습니다."),
        );
      }
    } catch (cause) {
      setError(plainError(cause, tr("Couldn't move cloud keys into the vault.", "클라우드 키를 보관함으로 옮기지 못했습니다.")));
    } finally {
      setMigrating(false);
    }
  };

  return (
    <section aria-labelledby="remote-cloud-providers" className="space-y-2.5">
      <header className="flex flex-wrap items-end justify-between gap-2 px-1">
        <div>
          <h2 id="remote-cloud-providers" className="flex items-center gap-1.5 text-[13px] font-semibold text-foreground">
            <Cloud className="size-3.5 text-muted-foreground" />
            Cloud providers
            <span className="ml-1 font-normal tabular-nums text-muted-foreground">
              {readyCount} of {providers.length} ready
            </span>
          </h2>
          <p className="mt-0.5 text-[12px] text-muted-foreground">
            Configure once. Cloud tasks pick a ready provider automatically and remove disposable boxes when done.
          </p>
        </div>
        <MicroButton
          type="button"
          variant="ghost"
          disabled={migrating}
          className="text-muted-foreground hover:text-foreground"
          onClick={() => void handleMigrate()}
        >
          {migrating ? "Moving..." : "Move cloud keys into the vault"}
        </MicroButton>
      </header>

      {error ? (
        <div className="flex items-start gap-2 rounded-md border border-destructive/50 bg-destructive/10 p-2.5 text-[12px] text-destructive">
          <AlertCircle className="mt-0.5 size-4 shrink-0" />
          <ErrorNote error={error} className="min-w-0 flex-1" />
        </div>
      ) : null}

      <div
        role="list"
        aria-label="Cloud providers"
        className="divide-y divide-border/50 rounded-[10px] border border-border bg-panel"
      >
        {providers.map((provider) => {
          const isEditing = editingId === provider.id;
          const isSaving = savingKey === provider.id;
          const hasKeys = provider.secretKeys.length > 0;
          const canSave = provider.secretKeys.some((k) => Boolean(drafts[k]?.trim()));
          return (
            <div
              key={provider.id}
              role="listitem"
              data-cloud-provider-config={provider.id}
              className="first:rounded-t-[9px] last:rounded-b-[9px]"
            >
              <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
                <div className="min-w-0 space-y-0.5">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="text-[13px] font-medium text-foreground">{provider.label}</span>
                    <span className="inline-flex items-center gap-1.5 text-[12px] font-medium">
                      <span
                        aria-hidden="true"
                        className={`size-2 rounded-full ${provider.configured ? "bg-status-success" : "bg-muted-foreground/45"}`}
                      />
                      <span className={provider.configured ? "text-status-success" : "text-muted-foreground"}>
                        {provider.configured ? "Ready" : "Not configured"}
                      </span>
                    </span>
                  </div>
                  <p className="text-[12px] text-muted-foreground">
                    {provider.transport}
                    {provider.freeQuota ? ` · ${provider.freeQuota}` : ""}
                    {provider.note ? ` · ${provider.note}` : ""}
                  </p>
                </div>

                {hasKeys ? (
                  <MicroButton
                    type="button"
                    variant="outline"
                    disabled={isSaving}
                    onClick={() => {
                      setError(null);
                      setEditingId(isEditing ? null : provider.id);
                    }}
                  >
                    <KeyRound className="mr-1 size-3" />
                    {isEditing ? "Cancel" : provider.configured ? "Update" : "Set key"}
                  </MicroButton>
                ) : null}
              </div>

              {isEditing ? (
                <div className="space-y-3 border-t border-border/60 bg-card/40 px-4 py-3.5">
                  {provider.secretKeys.map((keyName) => (
                    <label key={keyName} className="block space-y-1 text-[12px] text-muted-foreground">
                      <span className="font-mono">{keyName}</span>
                      <Input
                        type={PLAIN_TEXT_KEYS.has(keyName) ? "text" : "password"}
                        aria-label={keyName}
                        placeholder={
                          provider.missingKeys.includes(keyName)
                            ? `Enter ${keyName}`
                            : "Configured (enter to replace)"
                        }
                        value={drafts[keyName] ?? ""}
                        onChange={(e) =>
                          setDrafts((prev) => ({ ...prev, [keyName]: e.target.value }))
                        }
                        className="h-8 text-[13px]"
                        autoComplete="off"
                      />
                    </label>
                  ))}
                  <div className="flex items-center justify-end gap-2">
                    {provider.configured ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        disabled={isSaving}
                        className="text-destructive hover:text-destructive"
                        onClick={() => void handleClear(provider)}
                      >
                        Clear key
                      </Button>
                    ) : null}
                    <Button
                      type="button"
                      size="sm"
                      disabled={isSaving || !canSave}
                      onClick={() => void handleSave(provider)}
                    >
                      {isSaving ? "Saving..." : "Save"}
                    </Button>
                  </div>
                </div>
              ) : null}
            </div>
          );
        })}
      </div>
    </section>
  );
}
