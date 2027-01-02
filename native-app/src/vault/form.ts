// What the person types about the secret an agent needs.
import type { ItemDraft, ItemKind, Need } from "./wire";

export type Source = "builtin" | "onepassword" | "bitwarden";

export type ItemForm = {
  kind: ItemKind;
  title: string;
  username: string;
  origin: string;
  tags: string;
  /** Where the value lives: in the vault, or in a password manager that the computer asks. */
  source: Source;
  secret: string;
  reference: string;
  referenceField: string;
  hosts: string;
  header: string;
  prefix: string;
};

export function formFromNeed({ itemKind, title, origin, hosts, header, prefix }: Need): ItemForm {
  return {
    kind: itemKind,
    title,
    username: "",
    origin: origin ?? "",
    tags: "",
    source: "builtin",
    secret: "",
    reference: "",
    referenceField: "",
    hosts: hosts.join(", "),
    header: header ?? "",
    prefix: prefix ?? "",
  };
}

/** The hosts and the header only mean something together. */
export const sendingIsHalf = ({ hosts, header }: ItemForm): boolean => Boolean(hosts.trim()) !== Boolean(header.trim());

export function isComplete(form: ItemForm): boolean {
  if (!form.title.trim() || sendingIsHalf(form)) return false;
  return Boolean(form.source === "builtin" ? form.secret : form.reference.trim());
}

export function draftFromForm(form: ItemForm): ItemDraft {
  const linked = form.source !== "builtin";
  const settings = Object.fromEntries(
    Object.entries({
      "kfx.provider": linked ? form.source : "",
      "kfx.ref": linked ? form.reference.trim() : "",
      "kfx.ref.field": form.source === "bitwarden" ? form.referenceField.trim() : "",
      "kfx.http.hosts": form.hosts.split(/[\s,]+/).filter(Boolean).join("\n"),
      "kfx.http.header": form.header.trim(),
      // Literal text such as "Bearer ", so its last space matters.
      "kfx.http.prefix": form.prefix,
    }).filter(([, value]) => value !== ""),
  );
  return {
    kind: form.kind,
    title: form.title.trim(),
    username: form.username.trim() || undefined,
    origin: form.origin.trim() || undefined,
    tags: form.tags.split(",").map((tag) => tag.trim()).filter(Boolean),
    secret: linked ? "" : form.secret,
    ...(Object.keys(settings).length > 0 ? { settings } : {}),
  };
}
