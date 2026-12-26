import type { ReactNode } from "react";

import { Input } from "../../ui/input";
import type {
  VaultItemDetails,
  VaultItemKind,
  VaultItemPatch,
  VaultItemSettingValues,
  VaultNeed,
  VaultProviderKind,
  VaultSecretDraft,
} from "../../../lib/vault";

export const VAULT_KIND_LABEL: Record<VaultItemKind, string> = {
  login: "Login",
  api_key: "API key",
  note: "Note",
  ssh_key: "SSH key",
};

export const VAULT_PROVIDER_LABEL: Record<VaultProviderKind, string> = {
  onepassword: "1Password",
  bitwarden: "Bitwarden",
};

const SELECT_CLASS =
  "h-8 w-full rounded-md border border-input bg-background px-2 text-[13px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";

/** What the owner is typing about one item. The caller clears `secret` once the broker answers. */
export type VaultItemForm = {
  kind: VaultItemKind;
  title: string;
  username: string;
  origin: string;
  tags: string;
  source: "builtin" | VaultProviderKind;
  secret: string;
  reference: string;
  referenceField: string;
  hosts: string;
  header: string;
  prefix: string;
};

export const EMPTY_VAULT_ITEM: VaultItemForm = {
  kind: "api_key",
  title: "",
  username: "",
  origin: "",
  tags: "",
  source: "builtin",
  secret: "",
  reference: "",
  referenceField: "",
  hosts: "",
  header: "",
  prefix: "",
};

export function formFromNeed(need: VaultNeed): VaultItemForm {
  return {
    ...EMPTY_VAULT_ITEM,
    kind: need.itemKind,
    title: need.title,
    origin: need.origin ?? "",
    hosts: need.hosts.join("\n"),
    header: need.header ?? "",
    prefix: need.prefix ?? "",
  };
}

export function formFromItem(item: VaultItemDetails): VaultItemForm {
  const provider = item.settings["kfx.provider"];
  return {
    ...EMPTY_VAULT_ITEM,
    kind: item.kind,
    title: item.title,
    origin: item.origin ?? "",
    tags: item.tags.join(", "),
    source: provider === "onepassword" || provider === "bitwarden" ? provider : "builtin",
    reference: item.settings["kfx.ref"] ?? "",
    referenceField: item.settings["kfx.ref.field"] ?? "",
    hosts: item.settings["kfx.http.hosts"] ?? "",
    header: item.settings["kfx.http.header"] ?? "",
    prefix: item.settings["kfx.http.prefix"] ?? "",
  };
}

function settingsOf(form: VaultItemForm): Required<VaultItemSettingValues> {
  const linked = form.source !== "builtin";
  const hosts = form.hosts.split(/[\s,]+/).filter(Boolean).join("\n");
  return {
    "kfx.provider": linked ? form.source : null,
    "kfx.ref": linked ? form.reference.trim() : null,
    "kfx.ref.field": (form.source === "bitwarden" && form.referenceField.trim()) || null,
    "kfx.http.hosts": hosts || null,
    "kfx.http.header": form.header.trim() || null,
    // The prefix is literal text such as "Bearer ", so its trailing space matters.
    "kfx.http.prefix": form.prefix || null,
  };
}

const tagsOf = (form: VaultItemForm) => form.tags.split(",").map((tag) => tag.trim()).filter(Boolean);

export function draftFromForm(form: VaultItemForm): VaultSecretDraft {
  const settings = Object.fromEntries(Object.entries(settingsOf(form)).filter(([, value]) => value !== null));
  return {
    kind: form.kind,
    title: form.title.trim(),
    username: form.username.trim() || undefined,
    origin: form.origin.trim() || undefined,
    tags: tagsOf(form),
    secret: form.source === "builtin" ? form.secret : "",
    ...(Object.keys(settings).length ? { settings } : {}),
  };
}

export function patchFromForm(form: VaultItemForm): VaultItemPatch {
  return {
    title: form.title.trim(),
    username: form.username.trim() || undefined,
    origin: form.origin.trim(),
    tags: tagsOf(form),
    secret: (form.source === "builtin" && form.secret) || undefined,
    settings: settingsOf(form),
  };
}

/** Whether the form can be sent. `stored` is where an edited item's value lives now. */
export function isVaultItemComplete(form: VaultItemForm, stored?: VaultItemForm["source"]): boolean {
  if (!form.title.trim()) return false;
  if (Boolean(form.hosts.trim()) !== Boolean(form.header.trim())) return false;
  return form.source === "builtin" ? Boolean(form.secret) || stored === "builtin" : Boolean(form.reference.trim());
}

/** The fields shared by adding, editing and answering an agent's request for a secret. */
export function VaultItemFields({
  form,
  onChange,
  editing = false,
}: {
  form: VaultItemForm;
  onChange: (next: VaultItemForm) => void;
  editing?: boolean;
}) {
  const set = (change: Partial<VaultItemForm>) => onChange({ ...form, ...change });
  return (
    <div className="grid gap-2 sm:grid-cols-2">
      {editing ? null : (
        <Field label="Kind">
          <select
            value={form.kind}
            onChange={(event) => set({ kind: event.target.value as VaultItemKind })}
            data-testid="vault-secret-kind"
            aria-label="Secret kind"
            className={SELECT_CLASS}
          >
            {Object.entries(VAULT_KIND_LABEL).map(([value, label]) => (
              <option key={value} value={value}>
                {label}
              </option>
            ))}
          </select>
        </Field>
      )}
      <Field label="Title">
        <Input
          value={form.title}
          onChange={(event) => set({ title: event.target.value })}
          data-testid="vault-secret-title"
          aria-label="Secret title"
          className="h-8 text-[13px]"
        />
      </Field>
      {form.kind === "login" ? (
        <Field label="Username">
          <Input
            value={form.username}
            onChange={(event) => set({ username: event.target.value })}
            data-testid="vault-secret-username"
            aria-label="Username"
            autoComplete="off"
            placeholder={editing ? "Leave empty to keep the saved one" : undefined}
            className="h-8 text-[13px]"
          />
        </Field>
      ) : null}
      <Field label="Site">
        <Input
          value={form.origin}
          onChange={(event) => set({ origin: event.target.value })}
          data-testid="vault-secret-origin"
          aria-label="Secret origin"
          placeholder="https://example.com"
          className="h-8 text-[13px]"
        />
      </Field>
      <Field label="Tags">
        <Input
          value={form.tags}
          onChange={(event) => set({ tags: event.target.value })}
          data-testid="vault-secret-tags"
          aria-label="Secret tags"
          placeholder="cloud-host, billing"
          className="h-8 text-[13px]"
        />
      </Field>
      <Field label="Stored in">
        <select
          value={form.source}
          onChange={(event) => set({ source: event.target.value as VaultItemForm["source"], secret: "" })}
          data-testid="vault-secret-source"
          aria-label="Stored in"
          className={SELECT_CLASS}
        >
          <option value="builtin">Ferryx vault</option>
          {Object.entries(VAULT_PROVIDER_LABEL).map(([value, label]) => (
            <option key={value} value={value}>
              {label}
            </option>
          ))}
        </select>
      </Field>
      {form.source === "builtin" ? (
        <Field label="Secret value" wide>
          <Input
            type="password"
            value={form.secret}
            onChange={(event) => set({ secret: event.target.value })}
            data-testid="vault-secret-value"
            aria-label="Secret value"
            autoComplete="off"
            spellCheck={false}
            placeholder={editing ? "Leave empty to keep the saved value" : undefined}
            className="h-8 text-[13px]"
          />
        </Field>
      ) : (
        <Field label={form.source === "onepassword" ? "1Password reference" : "Bitwarden item id"} wide>
          <Input
            value={form.reference}
            onChange={(event) => set({ reference: event.target.value })}
            data-testid="vault-secret-reference"
            aria-label="Reference"
            spellCheck={false}
            placeholder={
              form.source === "onepassword" ? "op://Private/Stripe/credential" : "00000000-0000-0000-0000-000000000000"
            }
            className="h-8 font-mono text-[13px]"
          />
        </Field>
      )}
      {form.source === "bitwarden" ? (
        <Field label="Bitwarden field" wide>
          <Input
            value={form.referenceField}
            onChange={(event) => set({ referenceField: event.target.value })}
            data-testid="vault-secret-reference-field"
            aria-label="Bitwarden field"
            placeholder="password, username, notes or field:Name"
            className="h-8 text-[13px]"
          />
        </Field>
      ) : null}
      <Field label="Hosts that may receive it" wide>
        <Input
          value={form.hosts.replace(/\n/g, ", ")}
          onChange={(event) => set({ hosts: event.target.value })}
          data-testid="vault-secret-hosts"
          aria-label="Hosts that may receive it"
          placeholder="api.stripe.com"
          spellCheck={false}
          className="h-8 text-[13px]"
        />
      </Field>
      <Field label="Request header">
        <Input
          value={form.header}
          onChange={(event) => set({ header: event.target.value })}
          data-testid="vault-secret-header"
          aria-label="Request header"
          placeholder="Authorization"
          spellCheck={false}
          className="h-8 text-[13px]"
        />
      </Field>
      <Field label="Text before the value">
        <Input
          value={form.prefix}
          onChange={(event) => set({ prefix: event.target.value })}
          data-testid="vault-secret-prefix"
          aria-label="Text before the value"
          placeholder="Bearer "
          spellCheck={false}
          className="h-8 text-[13px]"
        />
      </Field>
    </div>
  );
}

function Field({ label, wide = false, children }: { label: string; wide?: boolean; children: ReactNode }) {
  return (
    <label className={`space-y-1 text-[13px] ${wide ? "sm:col-span-2" : ""}`}>
      <span className="text-muted-foreground">{label}</span>
      {children}
    </label>
  );
}
