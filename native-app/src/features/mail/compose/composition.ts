// One message being written. It lives above the screens: an undone send opens with everything it had.
import { parseMailtoUrl } from "../../../../../ui/src/mail/mailto";
import type { Clock } from "../../../connection/types";
import { mailError, type MailSource, type MailStore, type Wire } from "../data";
import type { Inbound } from "../data/phone";
import { replyRecipients, replySubject, replyThreading } from "../reader/message";
import type { ComposeStart } from "../reader/ports";
import { getMimeType, MIB, providerAttachmentLimit, safeAttachmentName, sizeOf } from "./files";
import type { EditorContent, EditorStart } from "./protocol";
import { isValidEmail, parseAddressList, splitRecipients } from "./recipients";
import { composeWords as say } from "./words";

export type Opening = ComposeStart | { kind: "draft"; emailId: string } | { kind: "shared"; inbound: Inbound };
export type Security = { pgp: boolean; smimeSign: boolean; smimeEncrypt: boolean };
type Fields = {
  accountId: string | null;
  to: readonly string[];
  cc: readonly string[];
  bcc: readonly string[];
  subject: string;
  files: readonly Wire.ComposeAttachment[];
  receipt: boolean;
  plain: boolean;
  security: Security;
};
export type Compose = Fields & {
  title: string;
  /** What the editor opens with; the text it holds later comes as `body`. */
  start: EditorStart;
  body: EditorContent | null;
  signatureId: string | null;
  busy: "sending" | "saving" | null;
  problem: string | null;
  /** The files of the forwarded message are still on their way, or did not come. */
  forwarded: "loading" | "failed" | null;
};
/** `asks`: the phone asks the person to send it when it is due. */
export type Queued = { id: string; at: Date; later: boolean; asks: boolean; undoMs: number };

export interface Composition {
  get(): Compose;
  subscribe(listener: () => void): () => void;
  edit(change: Partial<Fields>): void;
  setSignature(id: string | null): void;
  /** From the editor. The first text after it opened is what it made of the start. */
  setBody(content: EditorContent, first: boolean): void;
  /** How to get the newest text of the editor while there is one. */
  setEditor(read: (() => Promise<EditorContent>) | null): void;
  explain(problem: string | null): void;
  loadForwarded(): Promise<void>;
  touched(): boolean;
  /** Changes of this time went into the draft. */
  kept(): boolean;
  encrypting(): boolean;
  /** Writes the draft when something changed. Rejects when it could not. */
  save(): Promise<boolean>;
  /** Null with a `problem` when it was not queued. Repeating it never sends twice. */
  send(at?: Date): Promise<Queued | null>;
  /** False when it is too late. */
  undo(queued: Queued): Promise<boolean>;
  discard(): Promise<void>;
  dispose(): void;
}

const SAVE_AFTER_MS = 1_500;
const OFF: Security = { pgp: false, smimeSign: false, smimeEncrypt: false };

type Behavior = { undoSeconds: number; autoSave: boolean };
async function behaviorOf(source: MailSource): Promise<Behavior> {
  try {
    const stored = JSON.parse((await source.call("GetAppSetting", "mail_behavior_prefs")) ?? "null") as Record<string, unknown> | null;
    const seconds = Number(stored?.undo_send_delay ?? 5);
    return { undoSeconds: Number.isFinite(seconds) && seconds >= 0 ? Math.min(seconds, 60) : 5, autoSave: stored?.auto_save_drafts !== false };
  } catch {
    return { undoSeconds: 5, autoSave: true };
  }
}

async function throwAway(source: MailSource, draftId: string): Promise<void> {
  try {
    await source.call("DeleteEmail", draftId);
  } catch (error) {
    if (mailError(error).code !== "MAIL_NO_TRASH") throw error;
    await source.call("PermanentDeleteEmail", draftId);
  }
}

type Beginning = Partial<Omit<Compose, "start">> & { start: EditorStart; draftId?: string; threading?: Pick<Wire.ComposeEmailRequest, "in_reply_to" | "references">; forwardOf?: Wire.Email; unsaved?: boolean };

async function begin(source: MailSource, accounts: readonly Wire.AccountSummary[], opening: Opening): Promise<Beginning> {
  const own = (id: string) => accounts.find((account) => account.id === id)?.email;
  const signatureOf = async (accountId: string | null) => {
    if (!accountId) return null;
    try {
      return (await source.call("ListSignatures", accountId)).find((signature) => signature.is_default) ?? null;
    } catch (error) {
      console.warn("[mail] the signatures were not read", mailError(error).code);
      return null;
    }
  };
  switch (opening.kind) {
    case "new": {
      const signature = await signatureOf(opening.accountId);
      return { title: say.title.new, accountId: opening.accountId, to: splitRecipients(opening.to), signatureId: signature?.id ?? null, start: { text: "", signature, quote: null } };
    }
    case "reply": {
      const { email, all, body = "" } = opening;
      const [context, signature] = await Promise.all([source.call("GetReplyContext", email.id), signatureOf(email.account_id)]);
      return {
        title: say.title.reply,
        accountId: email.account_id,
        ...replyRecipients(email, own(email.account_id), all),
        subject: replySubject(email.subject),
        threading: replyThreading(context, email.message_id),
        signatureId: signature?.id ?? null,
        start: { text: body, signature, quote: context },
        unsaved: body !== "",
      };
    }
    case "forward": {
      const { email } = opening;
      const [context, signature] = await Promise.all([source.call("GetReplyContext", email.id), signatureOf(email.account_id)]);
      return {
        title: say.title.forward,
        accountId: email.account_id,
        subject: /^fwd?:/i.test(email.subject) ? email.subject : `Fwd: ${email.subject}`,
        signatureId: signature?.id ?? null,
        start: { text: "", signature, quote: context },
        ...(email.has_attachments ? { forwardOf: email } : {}),
      };
    }
    case "draft": {
      const { email } = await source.call("GetEmail", opening.emailId);
      const stored = email.draft_attachments_json;
      return {
        title: say.title.draft,
        draftId: email.id,
        accountId: email.account_id,
        to: parseAddressList(email.to_addresses),
        cc: parseAddressList(email.cc_addresses),
        bcc: parseAddressList(email.bcc_addresses),
        subject: email.subject,
        receipt: email.read_receipt === true,
        threading: { in_reply_to: email.in_reply_to ?? undefined, references: email.email_references ?? undefined },
        files: stored ? (JSON.parse(stored) as Wire.ComposeAttachment[]) : [],
        start: email.body_html ? { html: email.body_html } : { text: email.body_text ?? "", signature: null, quote: null },
        ...(!stored && email.has_attachments ? { forwardOf: email } : {}),
      };
    }
    case "shared": {
      const { mailto, text, files, refused } = opening.inbound;
      const link = mailto ? parseMailtoUrl(mailto) : null;
      const accountId = accounts.length === 1 ? accounts[0]!.id : null;
      const signature = await signatureOf(accountId);
      return {
        title: say.title.new,
        accountId,
        to: link?.to ?? [],
        cc: link?.cc ?? [],
        bcc: link?.bcc ?? [],
        subject: link?.subject ?? "",
        files: files.map(({ filename, data }) => ({ filename: safeAttachmentName(filename), mime_type: getMimeType(filename), data })),
        signatureId: signature?.id ?? null,
        start: { text: link?.body || text || "", signature, quote: null },
        problem: refused.length > 0 ? say.errors.refusedFiles(refused.join(", ")) : null,
        // What was shared is nowhere else any more.
        unsaved: true,
      };
    }
  }
}

/** The request with the chosen protection. */
async function secured(source: MailSource, request: Wire.ComposeEmailRequest, { pgp, smimeSign, smimeEncrypt }: Security): Promise<Wire.ComposeEmailRequest> {
  const account_id = request.account_id;
  const recipient_emails = [...request.to, ...(request.cc ?? []), ...(request.bcc ?? [])];
  let next = request;
  const inPlainBlock = (text: string) => ({ body_text: text, body_html: `<pre>${text}</pre>` });
  if (pgp) {
    const { armored } = await source.call("EncryptEmailPgp", { account_id, recipient_emails, plaintext: request.body_text ?? "" });
    const attachments: Wire.ComposeAttachment[] = [];
    for (const file of request.attachments ?? []) {
      const { encrypted_data } = await source.call("EncryptAttachmentPgp", { account_id, recipient_emails, plaintext: file.data });
      attachments.push({ filename: `${file.filename}.pgp`, mime_type: "application/octet-stream", data: encrypted_data });
    }
    next = { ...next, ...inPlainBlock(armored), attachments: attachments.length > 0 ? attachments : undefined };
  }
  if (smimeSign && !smimeEncrypt) next = { ...next, ...inPlainBlock((await source.call("SignEmailSmime", { account_id, body: next.body_text ?? "" })).smime) };
  if (smimeEncrypt) {
    const { smime } = await source.call("EncryptEmailSmime", { account_id, recipient_emails, recipient_certs_pem: [], body: next.body_text ?? "", body_html: next.body_html, attachments: next.attachments, sign: smimeSign });
    next = { ...next, body_text: smime, body_html: undefined, attachments: undefined };
  }
  return next;
}

export type CompositionPorts = { clock: Clock; newId: () => string };

/** Reads what the message begins with. Rejects when that cannot be read. */
export async function openComposition(store: MailStore, opening: Opening, { clock, newId }: CompositionPorts): Promise<Composition> {
  const { source } = store;
  const accounts = store.accounts.get().value ?? (await source.call("ListAccounts"));
  const [{ draftId: openedDraft, threading, forwardOf, unsaved, ...first }, behavior] = await Promise.all([begin(source, accounts, opening), behaviorOf(source)]);

  const listeners = new Set<() => void>();
  let now: Compose = { accountId: null, to: [], cc: [], bcc: [], subject: "", files: [], receipt: false, plain: false, security: OFF, title: "", body: null, signatureId: null, busy: null, problem: null, forwarded: null, ...first };
  let draft = openedDraft ? { id: openedDraft, accountId: now.accountId, files: now.files } : null;
  let version = unsaved ? 1 : 0;
  let saved = 0;
  let readEditor: (() => Promise<EditorContent>) | null = null;
  let cancelSave: () => void = () => {};
  let saving: Promise<unknown> = Promise.resolve();
  let closed = false;
  /** Handed to the engine without an answer that says what became of it. */
  let unclear: Queued | null = null;

  const show = (change: Partial<Compose>) => {
    now = { ...now, ...change };
    for (const listener of [...listeners]) listener();
  };
  const encrypting = () => now.security.pgp || now.security.smimeEncrypt;
  const changed = () => {
    version += 1;
    cancelSave();
    if (behavior.autoSave && !closed) cancelSave = clock.after(SAVE_AFTER_MS, () => void save().catch((error: unknown) => console.warn("[mail] the draft was not saved", mailError(error).code)));
  };

  function request(accountId: string, body: EditorContent | null): Wire.ComposeEmailRequest {
    const some = <T>(list: readonly T[]) => (list.length > 0 ? [...list] : undefined);
    return {
      account_id: accountId,
      to: [...now.to],
      cc: some(now.cc),
      bcc: some(now.bcc),
      subject: now.subject,
      body_text: body?.text ?? "",
      body_html: body?.html ?? "",
      attachments: some(now.files),
      read_receipt: now.receipt || undefined,
      ...threading,
    };
  }

  async function write(): Promise<boolean> {
    const accountId = now.accountId;
    // A draft is stored without encryption; an encrypted message never gets one.
    if (closed || version === saved || !accountId || encrypting()) return false;
    const writing = version;
    const { files } = now;
    // The engine updates a draft only within its account.
    const old = draft && draft.accountId !== accountId ? draft : null;
    if (draft && !old) {
      const same = draft.files === files;
      await source.call("UpdateDraft", draft.id, { ...request(accountId, now.body), ...(same ? { attachments: undefined, preserve_attachments: true } : {}) });
      draft.files = files;
    } else draft = { id: await source.call("SaveDraft", request(accountId, now.body)), accountId, files };
    saved = writing;
    if (old) await throwAway(source, old.id);
    return true;
  }
  /** One after the other, so that one message never makes two drafts. */
  function save(): Promise<boolean> {
    cancelSave();
    const next = saving.then(write);
    saving = next.catch(() => undefined);
    return next;
  }
  async function dropDraft(): Promise<void> {
    await saving;
    const old = draft;
    draft = null;
    if (old) await throwAway(source, old.id);
  }
  const latest = async () => {
    if (readEditor) now = { ...now, body: await readEditor() };
  };

  function refusal(at: Date | undefined): string | null {
    const all = [...now.to, ...now.cc, ...now.bcc];
    const bad = all.filter((recipient) => !isValidEmail(recipient));
    if (now.to.length === 0) return say.errors.noRecipient;
    if (bad.length > 0) return say.errors.badRecipient(bad.join(", "));
    if (!now.accountId) return say.errors.noAccount;
    if (now.forwarded === "failed") return say.errors.forwarded;
    const limit = providerAttachmentLimit(accounts.find(({ id }) => id === now.accountId)?.email);
    if (now.files.reduce((sum, file) => sum + sizeOf(file), 0) > limit) return say.errors.tooLarge(limit / MIB);
    if (at && at.getTime() <= clock.now()) return say.errors.past;
    return null;
  }

  async function send(at?: Date): Promise<Queued | null> {
    if (now.busy || now.forwarded === "loading") return null;
    const problem = refusal(at);
    if (problem) {
      show({ problem });
      return null;
    }
    show({ busy: "sending", problem: null });
    cancelSave();
    try {
      await latest();
      // A draft that is still being made would outlive the message.
      await saving;
      if (unclear) {
        // Only "cancelled" means that the earlier try will not go out.
        const { state } = await source.call("CancelScheduleHandoff", unclear.id);
        if (state !== "cancelled") return finish(unclear);
        unclear = null;
      }
      let message: Wire.ComposeEmailRequest;
      try {
        message = await secured(source, request(now.accountId!, now.body), now.security);
      } catch (error) {
        console.warn("[mail] the message was not protected", mailError(error).code);
        show({ problem: now.security.pgp ? say.errors.pgp : say.errors.smime });
        return null;
      }
      const undoMs = Math.max(1, behavior.undoSeconds) * 1_000;
      const due = at ?? new Date(clock.now() + undoMs);
      const asks = at !== undefined && source.kind === "phone" && due.getTime() - clock.now() > undoMs;
      const queued: Queued = { id: newId(), at: due, later: at !== undefined, asks, undoMs: behavior.undoSeconds > 0 ? undoMs : 0 };
      unclear = queued;
      await source.call("ScheduleSend", { ...message, scheduled_at: due.toISOString(), schedule_id: queued.id, ...(asks ? { mode: "confirm" as const } : {}) });
      unclear = null;
      return finish(queued);
    } catch (error) {
      console.warn("[mail] the message was not queued", mailError(error).code);
      show({ problem: unclear ? say.errors.sendUnknown : say.errors.send });
      return null;
    } finally {
      show({ busy: null });
    }
  }
  function finish(queued: Queued): Queued {
    unclear = null;
    closed = true;
    dropDraft().catch((error: unknown) => console.warn("[mail] the draft of a sent message stays", mailError(error).code));
    return queued;
  }

  async function loadForwarded(): Promise<void> {
    if (!forwardOf) return;
    show({ forwarded: "loading", problem: null });
    try {
      const files = await source.backend("GetForwardedAttachments", { account_id: forwardOf.account_id, email_uid: forwardOf.uid, folder_id: forwardOf.folder_id });
      const before = now.files;
      show({ files: [...now.files, ...files], forwarded: null });
      if (draft && draft.files === before) draft.files = now.files;
    } catch (error) {
      console.warn("[mail] the forwarded files did not come", mailError(error).code);
      show({ forwarded: "failed", problem: say.errors.forwarded });
    }
  }
  if (forwardOf) void loadForwarded();

  return {
    get: () => now,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    edit(change) {
      show({ ...change, problem: null });
      // What was saved before it was to be encrypted may not stay.
      if (change.security && encrypting()) dropDraft().catch((error: unknown) => console.warn("[mail] an unencrypted draft stays", mailError(error).code));
      changed();
    },
    setSignature(signatureId) {
      show({ signatureId });
    },
    setBody(body, opened) {
      const differs = now.body?.html !== body.html;
      now = { ...now, body };
      if (differs && !opened) changed();
    },
    setEditor(read) {
      readEditor = read;
    },
    explain: (problem) => show({ problem }),
    loadForwarded,
    touched: () => version !== saved,
    kept: () => saved > 0,
    encrypting,
    async save() {
      if (now.busy) return false;
      await latest();
      return save();
    },
    send,
    async undo(queued) {
      const { state } = await source.call("CancelScheduleHandoff", queued.id);
      if (state !== "cancelled") return false;
      closed = false;
      // Its draft went with the send.
      changed();
      return true;
    },
    async discard() {
      closed = true;
      cancelSave();
      await dropDraft();
    },
    dispose() {
      cancelSave();
      listeners.clear();
    },
  };
}

/** Queues a message that was not written on the compose screen, such as a quick reply. */
export async function queueMessage(source: MailSource, message: Wire.ComposeEmailRequest, { clock, newId }: CompositionPorts): Promise<Queued> {
  const { undoSeconds } = await behaviorOf(source);
  const undoMs = Math.max(1, undoSeconds) * 1_000;
  const at = new Date(clock.now() + undoMs);
  const id = newId();
  await source.call("ScheduleSend", { ...message, scheduled_at: at.toISOString(), schedule_id: id });
  return { id, at, later: false, asks: false, undoMs: undoSeconds > 0 ? undoMs : 0 };
}
