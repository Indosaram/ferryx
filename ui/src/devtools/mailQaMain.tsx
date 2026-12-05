// Browser-rendered harness for the Mail pane: the real `MailPane` (client + settings overlay)
// over mocked IPC. `cmd_mail_call` is answered by an in-memory mail backend seeded with two
// accounts, so every list, reader, menu and settings surface renders real component trees.
// URL params: `?theme=light|dark`, `?state=populated|empty|error|error-populated|offline|error-offline`.
import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import React, { useEffect } from "react";
import ReactDOM from "react-dom/client";

import "../index.css";
import "../settings-runtime.css";
import { applyAppearanceSettings, loadAppearanceSettings } from "../lib/appearanceSettings";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "../lib/storageKeys";
import { MailPane } from "../components/MailPane";

const params = new URLSearchParams(window.location.search);
const theme = params.get("theme") === "light" ? "light" : "dark";
const state = params.get("state") ?? "populated";
document.documentElement.dataset.theme = theme;
window.localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ theme }));
applyAppearanceSettings(loadAppearanceSettings());

const now = Date.now();
const ago = (minutes: number) => new Date(now - minutes * 60_000).toISOString();

if (state === "offline" || state === "error-offline") Object.defineProperty(navigator, "onLine", { configurable: true, get: () => false });
// `error-populated`: once the first list has been served, every folder sync fails (the Sync button).
let listServed = false;

const accounts = state === "empty" ? [] : [
  { id: "work", email: "indo@ferryx.dev", display_name: "Indo", auth_type: "password", provider: "imap" },
  { id: "home", email: "indo.home@example.com", display_name: "Indo", auth_type: "password", provider: "imap" },
];

type FolderType = "Inbox" | "Sent" | "Drafts" | "Trash" | "Spam" | "Archive" | "Custom";
const folderTypes: FolderType[] = ["Inbox", "Sent", "Drafts", "Archive", "Spam", "Trash"];
const customFolders = accounts.length ? [{ id: "work-projects", account_id: "work", name: "Projects", path: "Projects", folder_type: "Custom" as FolderType, unread_count: 2, total_count: 9 }, { id: "work-projects-q4", account_id: "work", name: "Q4", path: "Projects/Q4", folder_type: "Custom" as FolderType, unread_count: 0, total_count: 3 }] : [];
const folders = accounts.flatMap((account) => folderTypes.map((folder_type) => ({
  id: `${account.id}-${folder_type.toLowerCase()}`,
  account_id: account.id,
  name: folder_type === "Spam" ? "Junk" : folder_type === "Inbox" ? "INBOX" : folder_type,
  path: folder_type === "Inbox" ? "INBOX" : folder_type,
  folder_type,
  unread_count: 0,
  total_count: 0,
}))).concat(customFolders);

interface Row {
  id: string; account_id: string; folder_id: string; uid: number; message_id: string; subject: string;
  from_address: string; from_name: string | null; date: string; snippet: string; is_read: boolean;
  is_starred: boolean; is_draft: boolean; has_attachments: boolean; body: string;
}
const seed: Array<Omit<Row, "uid" | "message_id" | "folder_id" | "is_draft"> & { folder?: string }> = state === "empty" ? [] : [
  { id: "m1", account_id: "work", subject: "Release v2026.1203.1 is ready for notarization", from_address: "ci@ferryx.dev", from_name: "Ferryx CI", date: ago(4), snippet: "All three platform builds passed. The macOS bundle is waiting for the notary.", is_read: false, is_starred: true, has_attachments: true, body: "All three platform builds passed.\n\nThe macOS bundle is waiting for the notary service. Linux and Windows artifacts are uploaded." },
  { id: "m2", account_id: "home", subject: "주말 일정 확인 부탁드려요", from_address: "minji@example.com", from_name: "김민지", date: ago(38), snippet: "토요일 오후 세 시에 성수동에서 보기로 한 약속, 장소를 조금 바꿔도 괜찮을까요?", is_read: false, is_starred: false, has_attachments: false, body: "안녕하세요,\n\n토요일 오후 세 시에 성수동에서 보기로 한 약속, 장소를 조금 바꿔도 괜찮을까요? 근처 카페로 옮기면 주차가 더 편할 것 같아요.\n\n민지 드림" },
  { id: "m3", account_id: "work", subject: "Review requested: hub inbox reads the built-in mail store", from_address: "notifications@github.com", from_name: "GitHub", date: ago(95), snippet: "Indosaram requested your review on #4821.", is_read: true, is_starred: false, has_attachments: false, body: "Indosaram requested your review on #4821: Feed the hub inbox from the built-in mail backend instead of zele." },
  { id: "m4", account_id: "home", subject: "50% off everything this weekend only", from_address: "deals@shop.example", from_name: "Shop Deals", date: ago(240), snippet: "Our biggest sale of the season starts now.", is_read: true, is_starred: false, has_attachments: false, body: "Our biggest sale of the season starts now." },
  { id: "m5", account_id: "work", subject: "Invoice 2026-11 for build minutes", from_address: "billing@xenoci.example", from_name: "XenoCI Billing", date: ago(60 * 26), snippet: "Your November invoice is attached. Total: $41.20.", is_read: true, is_starred: false, has_attachments: true, body: "Your November invoice is attached. Total: $41.20." },
  { id: "m7", account_id: "work", subject: "Signed: deploy key rotation", from_address: "security@ferryx.dev", from_name: "Ferryx Security", date: ago(8), snippet: "The deploy key was rotated. This message is signed.", is_read: false, is_starred: false, has_attachments: false, body: "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nThe deploy key was rotated at 09:00 UTC.\n-----BEGIN PGP SIGNATURE-----\niQEzBAEBCAAdFiEE\n-----END PGP SIGNATURE-----" },
  { id: "m8", account_id: "work", subject: "Your weekly usage report", from_address: "reports@xenoci.example", from_name: "XenoCI Reports", date: ago(12), snippet: "Build minutes this week: 412.", is_read: true, is_starred: false, has_attachments: false, body: "Build minutes this week: 412." },
  { id: "m6", account_id: "home", subject: "A very long subject line that keeps going to check that truncation in the list row is designed and never clips glyphs or pushes the date out of view", from_address: "long.sender.name.for.wrapping@a-very-long-domain-name.example", from_name: null, date: ago(60 * 50), snippet: "Unbroken: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", is_read: false, is_starred: false, has_attachments: false, body: "Long content check." },
];
const emails: Row[] = seed.map((row, index) => ({
  ...row,
  uid: index + 1,
  message_id: `<${row.id}@qa.example>`,
  folder_id: `${row.account_id}-inbox`,
  is_draft: false,
}));
const notes = new Map<string, { body: string; updated_at: string }>([["m1", { body: "Ping Apple if the notary queue is still stuck at 6pm.", updated_at: ago(30) }]]);
const settings = new Map<string, string>();
const labels = [{ id: "l1", account_id: "work", name: "Releases", color: "#3b82f6" }, { id: "l2", account_id: "work", name: "Security", color: "#ef4444" }];
const emailLabels = new Map<string, string[]>([["m7", ["l2"]], ["m1", ["l1"]]]);
const savedSearches = state === "empty" ? [] : [{ id: "s1", name: "Invoices", query: "invoice", account_id: null, created_at: ago(600) }];
const rules: unknown[] = [];

const summary = ({ body: _body, ...row }: Row) => row;
const recount = () => {
  for (const folder of folders) {
    const inFolder = emails.filter((email) => email.folder_id === folder.id);
    folder.total_count = inFolder.length;
    folder.unread_count = inFolder.filter((email) => !email.is_read).length;
  }
};
const byDate = (list: Row[]) => [...list].sort((a, b) => b.date.localeCompare(a.date));
const detail = (row: Row) => ({
  email: { ...summary(row), in_reply_to: null, to_addresses: JSON.stringify([accounts.find((a) => a.id === row.account_id)?.email]), cc_addresses: row.id === "m7" ? JSON.stringify(["ops@ferryx.dev"]) : null, bcc_addresses: null, body_text: row.body, body_html: row.id === "m8" ? '<table width="100%"><tr><td style="font-family:sans-serif"><h2>Weekly usage</h2><p>Build minutes this week: <b>412</b>.</p><p><img src="https://example.com/chart.png" alt="Usage chart" width="320" height="120"></p></td></tr></table>' : null, raw_size: 2048, created_at: row.date, mdn_requested: row.id === "m7" ? "security@ferryx.dev" : null },
  attachments: row.has_attachments ? [{ id: `${row.id}-a1`, part_id: "2", email_id: row.id, filename: row.id === "m5" ? "invoice-2026-11.pdf" : "release-notes.md", mime_type: "application/pdf", size: 48_213, content_id: null }] : [],
});

function backend(method: string, args: unknown[]): unknown {
  if (state === "error" && method === "ListEmails") throw { code: "MAIL_FAILED", message: "IMAP server closed the connection (imap.ferryx.dev:993)" };
  if (method === "ListEmails") listServed = true;
  if ((state === "error-populated" || state === "error-offline") && method === "SyncFolders" && listServed) {
    throw { code: "MAIL_FAILED", message: "IMAP server closed the connection (imap.ferryx.dev:993)" };
  }
  const [a0, a1, a2, a3] = args as string[];
  switch (method) {
    case "ListAccounts": return accounts;
    case "ListFolders": case "SyncFolders": recount(); return folders.filter((folder) => folder.account_id === a0);
    case "GetFolderCounts": recount(); return folders.filter((folder) => folder.account_id === a0).map((folder) => ({ folder_id: folder.id, unread_count: folder.unread_count, total_count: folder.total_count }));
    case "ListEmails": case "SyncFolder": {
      const limit = Number(a2 ?? 50); const offset = Number(a3 ?? 0);
      return byDate(emails.filter((email) => email.account_id === a0 && email.folder_id === a1)).slice(offset, offset + limit).map(summary);
    }
    case "GetEmail": { const row = emails.find((email) => email.id === a0); if (!row) throw { code: "MAIL_FAILED", message: "not found" }; return detail(row); }
    case "ListThread": case "ListThreadEmails": return emails.filter((email) => email.message_id === a1 || email.id === a1).map(summary);
    case "MarkRead": case "MarkUnread": { const row = emails.find((email) => email.id === a0); if (row) row.is_read = method === "MarkRead"; return null; }
    case "ToggleStar": { const row = emails.find((email) => email.id === a0); if (row) row.is_starred = !row.is_starred; return row?.is_starred ?? false; }
    case "MoveEmail": { const row = emails.find((email) => email.id === a0); if (row) row.folder_id = a1; return null; }
    case "DeleteEmail": { const index = emails.findIndex((email) => email.id === a0); if (index >= 0) emails[index].folder_id = `${emails[index].account_id}-trash`; return null; }
    case "GetEmailNote": return notes.get(a0) ?? null;
    case "SetEmailNote": { if (!a1.trim()) { notes.delete(a0); return null; } const note = { body: a1, updated_at: new Date().toISOString() }; notes.set(a0, note); return note; }
    case "GetAppSetting": return settings.get(a0) ?? null;
    case "SetAppSetting": settings.set(a0, a1); return null;
    case "ListLabels": return labels.filter((label) => label.account_id === a0);
    case "ListEmailLabels": return (emailLabels.get(a0) ?? []).map((id) => labels.find((label) => label.id === id));
    case "ListSavedSearches": return savedSearches;
    case "ListMailRules": return rules.filter((rule) => (rule as { account_id: string }).account_id === a0);
    case "CreateMailRule": { const rule = { id: `r${rules.length + 1}`, priority: rules.length, is_enabled: true, created_at: "", updated_at: "", ...JSON.parse(a0) }; rules.push(rule); return rule; }
    case "SearchEmails": { const query = (JSON.parse(a0) as { query?: string }).query?.toLowerCase() ?? ""; const hits = emails.filter((email) => `${email.subject} ${email.snippet} ${email.from_name ?? ""}`.toLowerCase().includes(query)).map(summary); return { emails: hits, total_count: hits.length, query }; }
    case "GetPendingMutationCount": return 0;
    case "TranslateText": return { translated_text: "주간 사용량 보고서. 이번 주 빌드 시간: 412분.", detected_language: "en" };
    case "GetAiConfig": return { provider: "qa", model: "qa", has_api_key: true };
    case "CallBackend": {
      if (a0 === "ListBySmartCategory") return [];
      return [];
    }
    case "Md5Hash": return "d41d8cd98f00b204e9800998ecf8427e";
    case "IsThreadMuted": return false;
    case "FilterMutedMessageIds": return JSON.parse(a1 ?? "[]");
    default:
      if (/^(List|Get|Filter)/.test(method)) return method.startsWith("Get") ? null : [];
      return null;
  }
}

(window as unknown as { __mailQaCalls: string[] }).__mailQaCalls = [];
// Headless Chrome has no on-device Translator; a fixed one lets the translation bar render.
Object.assign(globalThis, {
  Translator: {
    availability: async () => "available",
    create: async () => ({ translate: async (text: string) => `[ko] ${text}` }),
  },
  LanguageDetector: {
    create: async () => ({ detect: async () => [{ detectedLanguage: "en", confidence: 0.99 }] }),
  },
});
mockWindows("main");
mockIPC((command, payload) => {
  if (command === "cmd_mail_call") {
    const { method, args } = payload as { method: string; args: unknown[] };
    (window as unknown as { __mailQaCalls: string[] }).__mailQaCalls.push(method);
    return backend(method, args ?? []);
  }
  if (command === "cmd_mail_watch") return true;
  if (command.startsWith("plugin:event|")) return 1;
  return null;
});

function Harness() {
  useEffect(() => {
    document.documentElement.dataset.qaReady = "true";
  }, []);
  return (
    <div style={{ height: "100vh", width: "100vw", display: "flex", flexDirection: "column" }}>
      {/* `?pane=short` puts the pane under a title bar, as a split pane in Ferryx sits below the app chrome. */}
      {params.get("pane") === "short" ? <div style={{ height: 120, flexShrink: 0 }} className="border-b border-border bg-card" /> : null}
      {/* `?pane=split` puts the mail pane beside another pane, narrower than the window. */}
      <div style={{ minHeight: 0, flex: 1, display: "flex" }}>
      {params.get("pane") === "split" ? <div style={{ flex: "1 1 0", borderRight: "1px solid var(--border)" }} className="bg-card" /> : null}
      <div style={{ minHeight: 0, minWidth: 0, flex: params.get("pane") === "split" ? `0 0 ${Number(params.get("paneWidth") ?? 520)}px` : 1 }}>
      <MailPane visible />
      </div>
      </div>
    </div>
  );
}

const root = document.getElementById("root");
if (root) ReactDOM.createRoot(root).render(<React.StrictMode><Harness /></React.StrictMode>);
