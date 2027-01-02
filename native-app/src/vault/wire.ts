// The vault requests of a computer as it sends them, and the answers it takes. The same contract as
// ui/src/lib/vault.ts, which wire.test.ts compares it with: that file needs the desktop's own bridge
// and cannot be part of this app.
import { recordOf } from "../features/machines/agents";

export const ITEM_KINDS = ["login", "api_key", "note", "ssh_key"] as const;
export type ItemKind = (typeof ITEM_KINDS)[number];

export type Purpose =
  | { kind: "exec"; programPath: string; interpreter: boolean; programSha256?: string; argv?: string[] }
  | { kind: "http"; hostAllow: string[]; headerName: string }
  | { kind: "browser_fill"; origin: string }
  | { kind: "ssh_askpass"; host: string };

/** A secret an agent asks for that the vault does not have. Where it goes is only its suggestion. */
export type Need = { kind: "need"; title: string; itemKind: ItemKind; reason: string; hosts: string[]; header?: string; prefix?: string; origin?: string };

export type ApprovalKind =
  | { kind: "register_agent"; name: string }
  | { kind: "list_items" }
  | { kind: "lease"; itemId: string; purpose: Purpose; reason: string }
  | Need;

export type Approval = { id: string; principal: string; kind: ApprovalKind; text: string };
export type NamedItem = { id: string; title: string };

export type Listing = {
  approvals: readonly Approval[];
  /** Each request as the exact text that is signed. */
  texts: ReadonlyMap<string, string>;
  items: readonly NamedItem[];
  /** Names of the paired machines that may ask, by the id their requests carry. */
  machines: Readonly<Record<string, string>>;
  /** The ids of the phones the computer accepts answers from. */
  approvers: readonly string[];
};

export type ItemDraft = {
  kind: ItemKind;
  title: string;
  username?: string;
  origin?: string;
  tags: string[];
  secret: string;
  settings?: Record<string, string>;
};

type Json = Record<string, unknown>;
const textOf = (value: unknown): string | undefined => (typeof value === "string" ? value : undefined);
const optionalTextOf = (value: unknown): string | null => (value === undefined || value === null ? "" : typeof value === "string" ? value : null);
const wordsOf = (value: unknown): string[] => (Array.isArray(value) ? value.filter((word) => typeof word === "string") : []);
const strictWordsOf = (value: unknown): string[] | null =>
  Array.isArray(value) && value.every((word): word is string => typeof word === "string") ? value : null;

function hasDuplicateJsonKeys(text: string): boolean {
  let i = 0;
  const skipWs = () => {
    while (i < text.length && (text[i] === " " || text[i] === "\t" || text[i] === "\n" || text[i] === "\r")) i++;
  };
  const readString = (): string => {
    const start = i++;
    while (i < text.length) {
      if (text[i] === "\\") i += 2;
      else if (text[i] === '"') return JSON.parse(text.slice(start, ++i)) as string;
      else i++;
    }
    return "";
  };
  const scan = (): boolean => {
    skipWs();
    const ch = text[i];
    if (ch === '"') {
      readString();
      return false;
    }
    if (ch === "{") {
      i++;
      const keys = new Set<string>();
      skipWs();
      if (text[i] === "}") {
        i++;
        return false;
      }
      while (i < text.length) {
        skipWs();
        const key = readString();
        if (keys.has(key)) return true;
        keys.add(key);
        skipWs();
        i++;
        if (scan()) return true;
        skipWs();
        if (text[i] === ",") i++;
        else {
          i++;
          return false;
        }
      }
      return false;
    }
    if (ch === "[") {
      i++;
      skipWs();
      if (text[i] === "]") {
        i++;
        return false;
      }
      while (i < text.length) {
        if (scan()) return true;
        skipWs();
        if (text[i] === ",") i++;
        else {
          i++;
          return false;
        }
      }
      return false;
    }
    while (i < text.length && text[i] !== "," && text[i] !== "]" && text[i] !== "}" && text[i] !== " " && text[i] !== "\t" && text[i] !== "\n" && text[i] !== "\r") i++;
    return false;
  };
  return scan();
}

function argvOf(slots: unknown): { ok: true; value: string[] | undefined } | { ok: false } {
  if (slots === undefined || slots === null) return { ok: true, value: undefined };
  if (!Array.isArray(slots)) return { ok: false };
  const parsed: string[] = [];
  for (const slot of slots) {
    const record = recordOf(slot);
    if (!record) return { ok: false };
    const literal = textOf(record.Literal);
    if (literal !== undefined && record.Param === undefined) {
      parsed.push(literal);
      continue;
    }
    const name = textOf(recordOf(record.Param)?.name);
    if (record.Literal === undefined && name) {
      parsed.push(`{${name}}`);
      continue;
    }
    return { ok: false };
  }
  return { ok: true, value: parsed };
}

function purposeOf(wire: Json | null, exec: Json | null): Purpose | null {
  switch (wire?.kind) {
    case "exec": {
      const programPath = textOf(wire.program_path);
      if (!programPath) return null;
      if (exec?.program_path !== undefined && exec.program_path !== programPath) return null;
      const wireArgv = argvOf(wire.argv_template);
      const execArgv = argvOf(exec?.argv_template);
      if (!wireArgv.ok || !execArgv.ok) return null;
      const [a, b] = [wireArgv.value, execArgv.value];
      if (a && b && (a.length !== b.length || a.some((arg, idx) => arg !== b[idx]))) return null;
      return {
        kind: "exec",
        programPath,
        // What the agent says about its program, or what the computer itself found out about it.
        interpreter: wire.interpreter === true || exec?.interpreter_warning === true,
        programSha256: textOf(exec?.program_sha256),
        argv: b ?? a,
      };
    }
    case "http": {
      const hostAllow = strictWordsOf(wire.host_allow);
      const headerName = textOf(wire.header_name);
      return hostAllow && headerName ? { kind: "http", hostAllow, headerName } : null;
    }
    case "browser_fill": {
      const origin = textOf(wire.origin);
      return origin ? { kind: "browser_fill", origin } : null;
    }
    case "ssh_askpass": {
      const host = textOf(wire.host);
      return host ? { kind: "ssh_askpass", host } : null;
    }
    default:
      return null;
  }
}

function kindOf(wire: Json | null, exec: Json | null): ApprovalKind | null {
  switch (wire?.kind) {
    case "register_agent": {
      const name = textOf(wire.name);
      return name ? { kind: "register_agent", name } : null;
    }
    case "list_items":
      return { kind: "list_items" };
    case "lease": {
      const itemId = textOf(wire.item_id);
      const reason = optionalTextOf(wire.reason);
      const purpose = purposeOf(recordOf(wire.purpose), exec);
      return itemId && reason !== null && purpose ? { kind: "lease", itemId, purpose, reason } : null;
    }
    case "need": {
      const itemKind = ITEM_KINDS.find((known) => known === wire.item_kind);
      const title = textOf(wire.title);
      const reason = optionalTextOf(wire.reason);
      const hosts = strictWordsOf(wire.hosts);
      if (!itemKind || !title || reason === null || !hosts) return null;
      return {
        kind: "need",
        title,
        itemKind,
        reason,
        hosts,
        header: textOf(wire.header),
        prefix: textOf(wire.prefix),
        origin: textOf(wire.origin),
      };
    }
    default:
      return null;
  }
}

/** Null for a request this app cannot describe, and so must not offer to approve. */
export function approvalOf(text: string): Approval | null {
  let wire: Json | null;
  try {
    wire = recordOf(JSON.parse(text));
  } catch {
    return null;
  }
  if (!wire || hasDuplicateJsonKeys(text)) return null;
  const [id, principal, kind] = [textOf(wire.id), textOf(wire.principal), kindOf(recordOf(wire.kind), recordOf(wire.exec_details))];
  return id && principal && kind ? { id, principal, kind, text } : null;
}

export function listingOf(body: Json | null): Listing | null {
  if (!body || !Array.isArray(body.approvals)) return null;
  const texts = new Map<string, string>();
  const approvals = wordsOf(body.approvals).flatMap((text) => {
    const approval = approvalOf(text);
    if (!approval || texts.has(approval.id)) return [];
    texts.set(approval.id, text);
    return [approval];
  });
  const named = (rows: unknown, name: "title" | "name") =>
    (Array.isArray(rows) ? rows : []).flatMap((row: unknown) => {
      const record = recordOf(row);
      const [id, title] = [textOf(record?.id), textOf(record?.[name])];
      return id && title !== undefined ? [{ id, title }] : [];
    });
  return {
    approvals,
    texts,
    items: named(body.items, "title"),
    machines: Object.fromEntries(named(body.machines, "name").map(({ id, title }) => [id, title])),
    approvers: wordsOf(body.approvers),
  };
}

/** The text that answers a needed secret. It is signed and sent as it is here. */
export function itemText(provided: { itemId: string } | { item: ItemDraft }): string {
  if ("itemId" in provided) return JSON.stringify({ item_id: provided.itemId });
  const { kind, title, secret, username, origin, tags, settings } = provided.item;
  return JSON.stringify({
    item: {
      kind,
      title,
      secret,
      ...(username ? { username } : {}),
      ...(origin ? { origin } : {}),
      ...(tags.length > 0 ? { tags } : {}),
      ...(settings ? { settings } : {}),
    },
  });
}
