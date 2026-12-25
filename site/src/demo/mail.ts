// The mail backend behind the app's mail client: one account, kept in memory for the visit.
type FolderType = "Inbox" | "Sent" | "Drafts" | "Archive" | "Spam" | "Trash";
interface Row {
  id: string; account_id: string; folder_id: string; uid: number; message_id: string; subject: string;
  from_address: string; from_name: string | null; date: string; snippet: string; is_read: boolean;
  is_starred: boolean; is_draft: boolean; has_attachments: boolean; body: string;
}

const ACCOUNT = { id: "work", email: "sam@tidemark.example", display_name: "Sam", auth_type: "password", provider: "imap" };
const FOLDERS: readonly FolderType[] = ["Inbox", "Sent", "Drafts", "Archive", "Spam", "Trash"];
const ago = (minutes: number) => new Date(Date.now() - minutes * 60_000).toISOString();

let nextUid = 1;
function mail(folder: FolderType, name: string, address: string, minutes: number, subject: string, body: string, read = true): Row {
  const uid = nextUid++;
  return {
    id: `m${uid}`, account_id: ACCOUNT.id, folder_id: `work-${folder.toLowerCase()}`, uid, message_id: `<m${uid}@tidemark.example>`,
    subject, from_address: address, from_name: name, date: ago(minutes), snippet: body.replace(/\s+/g, " ").slice(0, 110),
    is_read: read, is_starred: false, is_draft: false, has_attachments: false, body,
  };
}

const rows: Row[] = [
  mail("Inbox", "Dana Reyes", "dana@tidemark.example", 6, "Can we offer yearly billing?", "Hi Sam,\n\nThree customers asked this week if they can pay yearly. Could the pricing page show both, with 20% off for the year?\n\nDana", false),
  mail("Inbox", "Leo Park", "leo@northpine.example", 48, "Logged out every time I refresh", "Hello,\n\nSince yesterday I have to sign in again whenever I refresh the page. I'm on Chrome, Windows 11.\n\nThanks,\nLeo", false),
  mail("Inbox", "Tidemark CI", "ci@tidemark.example", 95, "main: 48 tests passed", "All 48 tests passed on main.\n\nCommit 6794d53, 41 seconds."),
  mail("Inbox", "Mina Cho", "mina@tidemark.example", 60 * 22, "Dark settings page looks great", "I tried the dark-theme branch. The settings page looks great. The save button could use a bit more contrast.\n\nMina"),
  mail("Inbox", "Harbor Hosting", "billing@harbor.example", 60 * 50, "Your December invoice", "Your December invoice is ready. Total: $18.00."),
  mail("Sent", "Sam", ACCOUNT.email, 60 * 21, "Re: Dark settings page looks great", "Thanks Mina, I'll raise the contrast before we merge."),
];
const settings = new Map<string, string>();
const notes = new Map<string, { body: string; updated_at: string }>();

const summary = ({ body: _body, ...row }: Row) => row;
const folders = () => FOLDERS.map((folder_type) => {
  const id = `work-${folder_type.toLowerCase()}`;
  const inside = rows.filter((row) => row.folder_id === id);
  const name = folder_type === "Inbox" ? "INBOX" : folder_type;
  return { id, account_id: ACCOUNT.id, name, path: name, folder_type, unread_count: inside.filter((row) => !row.is_read).length, total_count: inside.length };
});
const detail = (row: Row) => ({
  email: { ...summary(row), in_reply_to: null, to_addresses: JSON.stringify([ACCOUNT.email]), cc_addresses: null, bcc_addresses: null, body_text: row.body, body_html: null, raw_size: 2048, created_at: row.date, mdn_requested: null },
  attachments: [],
});

interface Outgoing { subject: string; to: string[]; body_text?: string; body_html?: string }
const plain = ({ body_text, body_html }: Outgoing) => body_text ?? new DOMParser().parseFromString(body_html ?? "", "text/html").body.textContent ?? "";
/** Nothing leaves this page: a sent message is filed in the account's own Sent folder. */
function file(folder: "Sent" | "Drafts", request: Outgoing) {
  const row = mail(folder, ACCOUNT.display_name, ACCOUNT.email, 0, request.subject || "(no subject)", plain(request));
  rows.push(row);
  return row;
}
const scheduled = new Map<string, { item: object; timer: ReturnType<typeof setTimeout> }>();

export function mailCall(method: string, args: readonly unknown[]): unknown {
  const [a0, a1, a2, a3] = args as string[];
  const row = rows.find((candidate) => candidate.id === a0);
  switch (method) {
    case "ListAccounts": return [ACCOUNT];
    case "ListFolders": case "SyncFolders": return folders();
    case "GetFolderCounts": return folders().map(({ id, unread_count, total_count }) => ({ folder_id: id, unread_count, total_count }));
    case "ListEmails": case "SyncFolder": {
      const offset = Number(a3 ?? 0);
      return rows.filter((candidate) => candidate.folder_id === a1).sort((a, b) => b.date.localeCompare(a.date)).slice(offset, offset + Number(a2 ?? 50)).map(summary);
    }
    case "GetEmail": if (!row) throw { code: "MAIL_FAILED", message: "not found" }; return detail(row);
    case "ListThread": case "ListThreadEmails": return rows.filter((candidate) => candidate.message_id === a1 || candidate.id === a1).map(summary);
    case "MarkRead": case "MarkUnread": if (row) row.is_read = method === "MarkRead"; return null;
    case "ToggleStar": if (row) row.is_starred = !row.is_starred; return row?.is_starred ?? false;
    case "MoveEmail": if (row) row.folder_id = a1; return null;
    case "DeleteEmail": if (row) row.folder_id = "work-trash"; return null;
    case "GetEmailNote": return notes.get(a0) ?? null;
    case "SetEmailNote": {
      if (!a1.trim()) { notes.delete(a0); return null; }
      const note = { body: a1, updated_at: ago(0) };
      notes.set(a0, note);
      return note;
    }
    case "GetAppSetting": return settings.get(a0) ?? null;
    case "SetAppSetting": settings.set(a0, a1); return null;
    case "SearchEmails": {
      const query = ((JSON.parse(a0) as { query?: string }).query ?? "").toLowerCase();
      const hits = rows.filter((candidate) => `${candidate.subject} ${candidate.body} ${candidate.from_name}`.toLowerCase().includes(query)).map(summary);
      return { emails: hits, total_count: hits.length, query };
    }
    case "GetReplyContext":
      if (!row) throw { code: "MAIL_FAILED", message: "not found" };
      return {
        original_subject: row.subject, original_from: `${row.from_name} <${row.from_address}>`, original_date: row.date, original_body_text: row.body, original_body_html: null,
        original_to_addresses: JSON.stringify([ACCOUNT.email]), original_message_id: row.message_id,
      };
    case "SendEmail": file("Sent", JSON.parse(a0) as Outgoing); return { status: "sent" };
    case "SaveDraft": return file("Drafts", JSON.parse(a0) as Outgoing).id;
    case "UpdateDraft": if (row) row.body = plain(JSON.parse(a1) as Outgoing); return null;
    case "DeleteDraft": if (row) rows.splice(rows.indexOf(row), 1); return null;
    case "ScheduleSend": {
      const request = JSON.parse(a0) as Outgoing & { scheduled_at: string };
      const id = `send${nextUid++}`;
      const item = { id, account_id: ACCOUNT.id, to_addresses: JSON.stringify(request.to), cc_addresses: null, bcc_addresses: null, subject: request.subject, body_html: request.body_html ?? null, body_text: plain(request), scheduled_at: request.scheduled_at, status: "pending", created_at: ago(0) };
      const timer = setTimeout(() => { scheduled.delete(id); file("Sent", request); }, Math.max(0, Date.parse(request.scheduled_at) - Date.now()));
      scheduled.set(id, { item, timer });
      return item;
    }
    case "CancelScheduledSend": {
      const pending = scheduled.get(a0);
      if (pending) clearTimeout(pending.timer);
      return { changed: scheduled.delete(a0), cancelled: Boolean(pending) };
    }
    case "ListScheduledSends": return [...scheduled.values()].map(({ item }) => item);
    case "GetPendingMutationCount": return 0;
    case "IsThreadMuted": return false;
    case "FilterMutedMessageIds": return JSON.parse(a1 ?? "[]");
    case "Md5Hash": return "d41d8cd98f00b204e9800998ecf8427e";
    case "CallBackend": return [];
    default: return /^(List|Filter)/.test(method) ? [] : null;
  }
}
