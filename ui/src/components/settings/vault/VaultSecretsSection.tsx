import { useCallback, useEffect, useRef, useState } from "react";
import { Eye, Pencil, Plus, Trash2 } from "lucide-react";

import { Button } from "../../ui/button";
import { AlertText, MicroButton } from "../primitives";
import {
  addVaultSecret,
  deleteVaultSecret,
  describeVaultError,
  getVaultItem,
  listVaultSecrets,
  patchVaultItem,
  revealVaultSecret,
  type VaultSecretSummary,
} from "../../../lib/vault";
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

/**
 * Adds, shows, edits and removes agent-visible items.
 *
 * The typed value lives in one state field for as long as it is being typed and is cleared in
 * `finally` once the broker has answered, and on unmount — never kept for a retry.
 */
export function VaultSecretsSection() {
  const [secrets, setSecrets] = useState<VaultSecretSummary[]>([]);
  const [form, setForm] = useState<VaultItemForm>(EMPTY_VAULT_ITEM);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [listed, setListed] = useState<boolean | null>(null);

  const load = useCallback(
    () =>
      listVaultSecrets().then(
        (next) => {
          setSecrets(next);
          setListed(true);
        },
        (failure: unknown) => {
          setListed(false);
          setError(describeVaultError(failure));
        },
      ),
    [],
  );

  useEffect(() => {
    void load();
    return () => setForm(EMPTY_VAULT_ITEM);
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
        (failure: unknown) => setError(describeVaultError(failure)),
      )
      .finally(() => {
        setForm((current) => ({ ...current, secret: "" }));
        setBusy(false);
      });
  };

  const remove = (id: string) => {
    setError(null);
    void deleteVaultSecret(id).then(
      () => setSecrets((prev) => prev.filter((item) => item.id !== id)),
      (failure: unknown) => setError(describeVaultError(failure)),
    );
  };

  return (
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
          secrets.map((secret) => (
            <div key={secret.id} data-testid="vault-secret-row" className="space-y-2 py-2 text-[13px]">
              <div className="flex items-center gap-2">
                <div className="min-w-0 flex-1">
                  <div className="truncate font-medium">{secret.title}</div>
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
                    setEditingId(editingId === secret.id ? null : secret.id);
                  }}
                  data-testid="vault-secret-edit"
                  aria-label={`Edit ${secret.title}`}
                  aria-expanded={editingId === secret.id}
                  className="size-7 p-0"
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
                  className="size-7 p-0"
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
                    void load();
                  }}
                />
              ) : null}
            </div>
          ))
        )}
      </div>

      {error ? <AlertText>{error}</AlertText> : null}
    </div>
  );
}

function ItemEditor({ id, onClose, onSaved }: { id: string; onClose: () => void; onSaved: () => void }) {
  const [form, setForm] = useState<VaultItemForm | null>(null);
  const [stored, setStored] = useState<VaultItemForm["source"]>("builtin");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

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
        if (!cancelled) setError(describeVaultError(failure));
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
      .then(onSaved, (failure: unknown) => setError(describeVaultError(failure)))
      .finally(() => {
        setForm((current) => current && { ...current, secret: "" });
        setBusy(false);
      });
  };

  return (
    <div data-testid="vault-secret-editor" className="space-y-3 rounded-md bg-panel p-3">
      {form ? <VaultItemFields form={form} onChange={setForm} editing /> : null}
      {error ? <AlertText>{error}</AlertText> : null}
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
function RevealButton({ id, title, onError }: { id: string; title: string; onError: (error: string | null) => void }) {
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
      (failure: unknown) => onError(describeVaultError(failure)),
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
