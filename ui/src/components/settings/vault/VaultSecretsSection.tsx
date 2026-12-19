import { useEffect, useState } from "react";
import { Plus, Trash2 } from "lucide-react";

import { Button } from "../../ui/button";
import { Input } from "../../ui/input";
import { AlertText, MicroButton } from "../primitives";
import {
  addVaultSecret,
  deleteVaultSecret,
  extractVaultError,
  listVaultSecrets,
  type VaultItemKind,
  type VaultSecretSummary,
} from "../../../lib/vault";

const KINDS: readonly VaultItemKind[] = ["login", "api_key", "note", "ssh_key"];

const KIND_LABEL: Record<VaultItemKind, string> = {
  login: "Login",
  api_key: "API key",
  note: "Note",
  ssh_key: "SSH key",
};

/**
 * Adds and removes agent-visible items.
 *
 * The typed value lives in one state field for as long as it is being typed and is cleared in
 * `finally` once the broker has answered, and on unmount — never kept for a retry.
 */
export function VaultSecretsSection() {
  const [secrets, setSecrets] = useState<VaultSecretSummary[]>([]);
  const [kind, setKind] = useState<VaultItemKind>("api_key");
  const [title, setTitle] = useState("");
  const [origin, setOrigin] = useState("");
  const [tags, setTags] = useState("");
  const [draftSecret, setDraftSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [listed, setListed] = useState<boolean | null>(null);

  useEffect(() => {
    let cancelled = false;
    void listVaultSecrets().then(
      (next) => {
        if (cancelled) return;
        setSecrets(next);
        setListed(true);
      },
      (failure: unknown) => {
        if (cancelled) return;
        setListed(false);
        setError(describe(failure));
      },
    );
    return () => {
      cancelled = true;
      setDraftSecret("");
    };
  }, []);

  const submit = () => {
    if (busy) return;
    const trimmedTitle = title.trim();
    setBusy(true);
    setError(null);
    void addVaultSecret({
      kind,
      title: trimmedTitle,
      origin: origin.trim() || undefined,
      tags: tags.split(",").map((tag) => tag.trim()).filter(Boolean),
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
      () => setSecrets((prev) => prev.filter((item) => item.id !== id)),
      (failure: unknown) => setError(describe(failure)),
    );
  };

  return (
    <div className="space-y-3">
      <div className="grid gap-2 sm:grid-cols-2">
        <label className="space-y-1 text-[11.5px]">
          <span className="text-muted-foreground">Kind</span>
          <select
            value={kind}
            onChange={(event) => setKind(event.target.value as VaultItemKind)}
            data-testid="vault-secret-kind"
            aria-label="Secret kind"
            className="h-8 w-full rounded-md border border-input bg-background px-2 text-[11.5px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            {KINDS.map((item) => (
              <option key={item} value={item}>
                {KIND_LABEL[item]}
              </option>
            ))}
          </select>
        </label>
        <label className="space-y-1 text-[11.5px]">
          <span className="text-muted-foreground">Title</span>
          <Input
            value={title}
            onChange={(event) => setTitle(event.target.value)}
            data-testid="vault-secret-title"
            aria-label="Secret title"
            className="h-8 text-[11.5px]"
          />
        </label>
        <label className="space-y-1 text-[11.5px]">
          <span className="text-muted-foreground">Origin</span>
          <Input
            value={origin}
            onChange={(event) => setOrigin(event.target.value)}
            data-testid="vault-secret-origin"
            aria-label="Secret origin"
            placeholder="https://example.com"
            className="h-8 text-[11.5px]"
          />
        </label>
        <label className="space-y-1 text-[11.5px]">
          <span className="text-muted-foreground">Tags</span>
          <Input
            value={tags}
            onChange={(event) => setTags(event.target.value)}
            data-testid="vault-secret-tags"
            aria-label="Secret tags"
            placeholder="cloud-host, billing"
            className="h-8 text-[11.5px]"
          />
        </label>
        <label className="space-y-1 text-[11.5px] sm:col-span-2">
          <span className="text-muted-foreground">Secret value</span>
          <Input
            type="password"
            value={draftSecret}
            onChange={(event) => setDraftSecret(event.target.value)}
            data-testid="vault-secret-value"
            aria-label="Secret value"
            autoComplete="off"
            spellCheck={false}
            className="h-8 text-[11.5px]"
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
          <p data-testid="vault-secrets-empty" className="py-3 text-center text-[11.5px] text-muted-foreground">
            {listed === false ? "The vault cannot list items yet." : "No agent secrets saved."}
          </p>
        ) : (
          secrets.map((secret) => (
            <div key={secret.id} data-testid="vault-secret-row" className="flex items-center gap-2 py-2 text-[11.5px]">
              <div className="min-w-0 flex-1">
                <div className="truncate font-medium">{secret.title}</div>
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
                className="size-7 p-0"
              >
                <Trash2 className="size-3" />
              </Button>
            </div>
          ))
        )}
      </div>

      {error ? (
        <AlertText>
          {error}
        </AlertText>
      ) : null}
    </div>
  );
}

function describe(failure: unknown): string {
  const { code, message } = extractVaultError(failure);
  return message === code ? code : `${code}: ${message}`;
}
