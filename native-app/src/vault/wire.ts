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

export type Approval = { id: string; principal: string; kind: ApprovalKind };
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
const wordsOf = (value: unknown): string[] => (Array.isArray(value) ? value.filter((word) => typeof word === "string") : []);

function argvOf(slots: unknown): string[] | undefined {
  if (!Array.isArray(slots)) return undefined;
  return slots.map((slot: unknown) => {
    const { Literal, Param } = recordOf(slot) ?? {};
    return textOf(Literal) ?? `{${textOf(recordOf(Param)?.name) ?? "?"}}`;
  });
}

function purposeOf(wire: Json | null, exec: Json | null): Purpose | null {
  switch (wire?.kind) {
    case "exec":
      return {
        kind: "exec",
        programPath: textOf(wire.program_path) ?? "",
        // What the agent says about its program, or what the computer itself found out about it.
        interpreter: wire.interpreter === true || exec?.interpreter_warning === true,
        programSha256: textOf(exec?.program_sha256),
        argv: argvOf(exec?.argv_template ?? wire.argv_template),
      };
    case "http":
      return { kind: "http", hostAllow: wordsOf(wire.host_allow), headerName: textOf(wire.header_name) ?? "" };
    case "browser_fill":
      return { kind: "browser_fill", origin: textOf(wire.origin) ?? "" };
    case "ssh_askpass":
      return { kind: "ssh_askpass", host: textOf(wire.host) ?? "" };
    default:
      return null;
  }
}

function kindOf(wire: Json | null, exec: Json | null): ApprovalKind | null {
  switch (wire?.kind) {
    case "register_agent":
      return { kind: "register_agent", name: textOf(wire.name) ?? "" };
    case "list_items":
      return { kind: "list_items" };
    case "lease": {
      const purpose = purposeOf(recordOf(wire.purpose), exec);
      return purpose && { kind: "lease", itemId: textOf(wire.item_id) ?? "", purpose, reason: textOf(wire.reason) ?? "" };
    }
    case "need": {
      const itemKind = ITEM_KINDS.find((known) => known === wire.item_kind);
      if (!itemKind) return null;
      return {
        kind: "need",
        title: textOf(wire.title) ?? "",
        itemKind,
        reason: textOf(wire.reason) ?? "",
        hosts: wordsOf(wire.hosts),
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
  const [id, principal, kind] = [textOf(wire?.id), textOf(wire?.principal), kindOf(recordOf(wire?.kind), recordOf(wire?.exec_details))];
  return id && principal !== undefined && kind ? { id, principal, kind } : null;
}

export function listingOf(body: Json | null): Listing | null {
  if (!body || !Array.isArray(body.approvals)) return null;
  const texts = new Map<string, string>();
  const approvals = wordsOf(body.approvals).flatMap((text) => {
    const approval = approvalOf(text);
    if (!approval) return [];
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
