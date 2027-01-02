import type { UpgradeStorage } from "./storage";
import { storeErrorName } from "./store";

// The stored state of the phone as the rest of the app uses it, in the records of the previous app,
// so that going back to it finds everything. The types are those of src/connection/types.ts:
// `PhoneData` is its `PhoneAccess` and its `HostMemory`.

export type AccountSession = { origin: string; token: string; deviceName: string; installationId: string };
/** An emailed sign-in link that waits to be confirmed. Its handle fetches the session, so it is a credential. */
export type PendingSignIn = { origin: string; handle: string; email: string; sentAt: number };
export type TransportPreference = "auto" | "relay" | "direct";
export type RouteHint = { type: "lan" | "tailscale" | "relay"; url: string; priority: number };
export type ProvenAddress = { kind: "lan" | "tailscale"; url: string; rttMs: number; at: number };
export type HomeRelay = { homeOrigin: string; routeEpoch: number };

export type PairedComputer = {
  hostId: string;
  machineId: string;
  deviceToken: string;
  relayOrigin?: string;
  homeOrigin?: string;
  routeEpoch?: number;
  attachPublicKey?: string;
  enrollmentEpoch?: string;
  hints: readonly RouteHint[];
  lastRoute?: ProvenAddress;
};

export type SavedHost = {
  hostId: string;
  name: string;
  /** The one that was open last. */
  active: boolean;
  /** Null when the phone holds no token for it: it has to be paired again. */
  computer: PairedComputer | null;
};

/** What a draft is for: a session, or a supervisor, on one computer. */
export type DraftTarget = { hostId: string; threadId?: string } & ({ sessionId: string } | { supervisorId: string });
/** Attachments stay as the composer wrote them. */
export type Draft = { text: string; attachments: readonly unknown[] };

/** The session that was open last on this phone. */
export type LastTarget = {
  readonly machineId: string;
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly worktreeLabel: string | null;
  readonly sessionId: string | null;
};

const TOKEN_KEY = "ferryx_remote_token_account";
const TOKEN_ORIGIN_KEY = "ferryx.account.tokenOrigin";
const IDENTITY_KEY = "ferryx.account.identity";
const EMAIL_KEY = "ferryx.account.email";
const ORIGIN_KEY = "ferryx.account.origin";
/** Names with this start stay in the sealed store: a return to the previous app does not copy them (`NATIVE_PREFIX` in Rust). */
const PENDING_SIGN_IN_KEY = "ferryx.native.pendingSignIn";
const DEFAULT_ORIGIN = "https://relay.ferryx.dev";
/** What goes with the account when its session ends. The store has the same rule; a test compares them. */
export const SESSION_KEYS = [TOKEN_KEY, TOKEN_ORIGIN_KEY, IDENTITY_KEY, EMAIL_KEY] as const;
export const ACCOUNT_PREFIXES = ["ferryx.account.preferred_session.", "ferryx.account.last_target.", "ferryx.account.cache_migration."] as const;
/** Unsent texts. They outlive a session the server ended, and wait for the same account. */
const DRAFT_PREFIXES = [
  "ferryx.chatDraft.",
  "ferryx.referenceChat.draft:",
  "ferryx.referenceChat.queue:",
  "ferryx.referenceChat.followUp:",
  "ferryx.native.chatOutbox:",
  "ferryx.supervisorPane.outbox.",
  "ferryx.supervisorPane.servedBy.",
];
const STASH_KEY = "ferryx.chat.composerStash:v1";
const DRAFT_OWNER_KEY = "ferryx.chatDrafts.account";
/** Opens the chats kept on this phone. Without it nobody can read them, so it goes with the session. */
const CHAT_KEY = "ferryx.native.chatKey.v1";

/** What the account and its computers listed last, for a start without a network. */
const SEEN_PREFIX = "ferryx.native.seen.v1.";

const LAST_TARGET_PREFIX = "ferryx.account.last_target.";

const HOSTS_KEY = "ferryx_remote_hosts";
const HOST_TOKEN_PREFIX = "ferryx_remote_token_";
const ROUTE_PREFIX = "ferryx.remote.directCandidates.";
const OLD_ROUTE_PREFIX = "ferryx_remote_direct_candidates_";
const DIRECT_PATH_KEY = "ferryx.remote.directPath";
const ALERTS_PREFIX = "ferryx.remote.phoneAlerts.";
const ALERT_GRANT_PREFIX = "ferryx.remote.pushGrant.";
const ALERT_CHOICES_PREFIX = "ferryx.remote.phoneAlertPrefs.";
/** The token a computer sends to. The previous app did not keep it. */
const ALERT_TOKEN_PREFIX = "ferryx.remote.pushToken.";
const ALERT_PREFIXES = [ALERTS_PREFIX, ALERT_GRANT_PREFIX, ALERT_CHOICES_PREFIX, ALERT_TOKEN_PREFIX] as const;
const NOTIFICATIONS_KEY = "ferryx.settings.notifications:v1";
const INSTALLATION_KEYS = ["ferryx.remote.installation-id", "rorca.remote.installation-id", "orca.remote.installation-id"] as const;
const ATTACH_KEY = "idb:ferryx.account/ferryx.account.attachKey";
const PRIORITY = { lan: 30, tailscale: 20 } as const;


/** How the previous app writes a setting. */
type Codec<T> = { key: string; read(stored: string | null): T; write(value: T): string | null };
const text = (key: string): Codec<string | null> => ({ key, read: (stored) => stored, write: (value) => value });
/** One of `values`; anything else reads as the first. */
const choice = <Value extends string>(key: string, values: readonly [Value, ...Value[]]): Codec<Value> => ({
  key,
  read: (stored) => values.find((value) => value === stored) ?? values[0],
  write: (value) => value,
});
const PREFERENCES = {
  terminalInputMode: {
    key: "ferryx.remote.terminalInputMode",
    read: (stored) => (stored === "line" ? "line" : "direct"),
    write: (value) => value,
  } as Codec<"line" | "direct">,
  /** Null is the size the app chooses. */
  terminalFontSize: {
    key: "ferryx.remote.terminalFontSize",
    read: (stored) => (Number.isFinite(Number.parseFloat(stored ?? "")) ? Number.parseFloat(stored!) : null),
    write: (value) => (value === null ? null : String(value)),
  } as Codec<number | null>,
  /** As ui/src/components/mobileKeyDockConfig.ts writes it. */
  keyDock: text("ferryx.mobile.keyDockConfig:v1"),
  keepScreenOn: {
    key: "ferryx.remote.keepScreenOn",
    read: (stored) => stored === "true",
    write: String,
  } as Codec<boolean>,
  favoriteModels: {
    key: "ferryx.mobile.favoriteModels.v1",
    read: (stored) => listOf(parse(stored)).filter((id): id is string => typeof id === "string"),
    write: JSON.stringify,
  } as Codec<string[]>,
  /** Filters, order and closed projects of the worktree list, as features/home writes them. */
  homeView: text("ferryx.native.homeView.v1"),
  /** The models each agent offered last, and the one chosen for its next chat, as features/chat/controls writes them. */
  knownModels: text("ferryx.native.knownModels.v1"),
  preferredModels: text("ferryx.native.preferredModels.v1"),
  /** How a chat shows what the agent does between its answers. */
  toolCallVisibility: choice("ferryx.paneChat.toolCallVisibility", ["all", "hide-successful", "hide-all", "zen"]),
  /** What a screen reader says by itself while an agent works. */
  announceLevel: choice("ferryx.paneChat.announceLevel", ["status-and-messages", "status-only", "everything"]),
  renderMath: { key: "ferryx.paneChat.renderMath", read: (stored) => stored !== "false", write: String } as Codec<boolean>,
  preferredHarness: text("ferryx.mobile.preferredHarness.v1"),
  preferredEffort: text("ferryx.mobile.preferredEffort.v1"),
  preferredPermissionMode: text("ferryx.mobile.preferredPermissionMode.v1"),
  /** The introduction of mail was seen or skipped. */
  mailTourDone: {
    key: "ferryx.mail.onboardingCompleted",
    read: (stored) => stored === "true",
    write: (value) => (value ? "true" : null),
  } as Codec<boolean>,
  /** The inbox as one list, or sorted into sections. */
  mailInboxMode: choice("ferryx.mail.inboxMode", ["classic", "smart"]),
  /** The last searches, as ui/src/mail/app/components/layout/EmailList.tsx writes them. */
  mailSearches: text("ferryx.mail.searchHistory"),
  /** How mail is translated, or null before the person chose. */
  mailTranslation: {
    key: "ferryx.mail.translationConfig",
    read(stored) {
      const { provider, defaultTargetLang, alwaysTranslateFrom } = recordOf(parse(stored)) ?? {};
      if (provider !== "local" && provider !== "byok" && provider !== "skip") return null;
      return {
        provider,
        defaultTargetLang: typeof defaultTargetLang === "string" ? defaultTargetLang : "en",
        alwaysTranslateFrom: listOf(alwaysTranslateFrom).filter((language): language is string => typeof language === "string"),
      };
    },
    write: (value) => (value === null ? null : JSON.stringify(value)),
  } as Codec<{ provider: "local" | "byok" | "skip"; defaultTargetLang: string; alwaysTranslateFrom: string[] } | null>,
  /** The public half of the key this phone approves vault requests with. The key itself is in the secret store. */
  vaultApprover: {
    key: "ferryx.vaultApprover",
    read(stored) {
      const { id, publicKey } = recordOf(parse(stored)) ?? {};
      return textOf(id) && textOf(publicKey) ? { id, publicKey } : null;
    },
    write: (value) => value && JSON.stringify(value),
  } as Codec<{ id: string; publicKey: string } | null>,
};
export type Preferences = { [Name in keyof typeof PREFERENCES]: ReturnType<(typeof PREFERENCES)[Name]["read"]> };

/** The unsent texts of chats as they are stored: drafts, held and outgoing messages, and stashes. */
export type ChatTexts = {
  get(key: string): string | null;
  keys(prefix: string): string[];
  /** All of them or none. Durable once the promise resolves; when it rejects, nothing changed. */
  set(changes: Readonly<Record<string, string | null>>): Promise<void>;
};

type Row = Record<string, unknown>;
type Inventory = { activeHostId: string | null; rows: Map<string, Row> };

export type AlertKind = "decision" | "finished" | "error";
export type Loudness = "passive" | "active" | "timeSensitive";
/** What a computer alerts this phone about, in the words of its API. */
export type AlertChoices = {
  phoneNeedsInput: boolean;
  phoneFinishedMode: "off" | "longTurns" | "everyTurn";
  phoneErrorEnabled: boolean;
  /** Null is the loudness the computer chooses. */
  phoneLoudness: Record<AlertKind, Loudness | null>;
};
/** `grant` is the computer's name for this phone as a receiver; `token` is where it sends to. */
export type AlertRegistration = { on: boolean; grant: string | null; token: string | null };

export type PhoneDataOptions = {
  deviceName: string;
  randomUUID(): string;
  sha256Hex(text: string): Promise<string>;
  /** The key the Rust core opens tunnels with. */
  attachPublicKey(): Promise<string>;
  /** Gives the core the stored key again, if it holds another one or none. Only while no tunnel is open. */
  repairKey(): Promise<void>;
  /** Forgets what CarPlay, Android Auto and Live Voice sign in with while the app is not running. */
  clearCar(): Promise<void>;
};

/** Reads and writes over the one store; nothing else in the app writes these records. */
export class PhoneData {
  private readonly listeners = new Set<() => void>();
  private identity: "importing" | "ready" = "importing";
  /** The token of the session that the service ended in this run, also when it could not be removed from the store. */
  private ended: string | null = null;

  private constructor(
    private readonly storage: UpgradeStorage,
    private readonly options: PhoneDataOptions,
  ) {}

  /** Call it with the storage of a migration that is ready. */
  static async open(storage: UpgradeStorage, options: PhoneDataOptions): Promise<PhoneData> {
    const data = new PhoneData(storage, options);
    if (!data.installationId()) await storage.set({ [INSTALLATION_KEYS[0]]: options.randomUUID() });
    data.identity = (await data.coreHasImportedKey()) ? "ready" : "importing";
    return data;
  }

  // The account.

  session(): AccountSession | null {
    const token = this.storage.get(TOKEN_KEY);
    const origin = this.storage.get(TOKEN_ORIGIN_KEY);
    // A token goes to the service that gave it out, never to another one the user chose since.
    if (!token || token === this.ended || !origin || origin !== (this.storage.get(ORIGIN_KEY) ?? DEFAULT_ORIGIN)) return null;
    return { origin, token, deviceName: this.options.deviceName, installationId: this.installationId()! };
  }

  /** The account of the session, or null when the service has to be asked. */
  async accountId(): Promise<string | null> {
    const session = this.session();
    const stored = recordOf(parse(this.storage.get(IDENTITY_KEY)));
    if (!session || typeof stored?.accountId !== "string" || stored.origin !== session.origin) return null;
    return stored.tokenHash === (await this.options.sha256Hex(session.token)) ? stored.accountId : null;
  }

  /** The address of the signed-in account, as the service named it. */
  accountEmail(): string | null {
    return this.session() && this.storage.get(EMAIL_KEY);
  }

  /** The account service to sign in to. */
  accountOrigin(): string {
    return this.storage.get(ORIGIN_KEY) ?? DEFAULT_ORIGIN;
  }

  /** The link that was asked for before the app ended, if one was. Its reader decides whether it still counts. */
  pendingSignIn(): PendingSignIn | null {
    const { origin, handle, email, sentAt } = recordOf(parse(this.storage.get(PENDING_SIGN_IN_KEY))) ?? {};
    const known = textOf(origin) && textOf(handle) && textOf(email) && typeof sentAt === "number";
    return known ? ({ origin, handle, email, sentAt } as PendingSignIn) : null;
  }

  /** Keeps the link for the next start of the app, or forgets it. The sign-in itself forgets it too. */
  keepPendingSignIn(link: PendingSignIn | null): void {
    if (link === null && this.storage.get(PENDING_SIGN_IN_KEY) === null) return;
    this.keep("The sign-in link", { [PENDING_SIGN_IN_KEY]: link && JSON.stringify(link) });
  }

  /** Unsent texts of another account are removed; those without an owner become this account's. */
  async signIn({ origin, token, accountId, email = null }: { origin: string; token: string; accountId: string; email?: string | null }): Promise<void> {
    const [tokenHash, owner] = await Promise.all([this.options.sha256Hex(token), this.options.sha256Hex(accountId)]);
    const known = this.storage.get(DRAFT_OWNER_KEY);
    // Before the new session is there: what the car gets for that one must stay.
    await this.signOutCar();
    await this.change({
      ...(known !== null && known !== owner ? this.withoutDrafts() : {}),
      ...this.withoutSession(),
      [TOKEN_KEY]: token,
      [TOKEN_ORIGIN_KEY]: origin,
      [IDENTITY_KEY]: JSON.stringify({ tokenHash, origin, accountId }),
      [ORIGIN_KEY]: origin === DEFAULT_ORIGIN ? null : origin,
      [EMAIL_KEY]: email,
      [DRAFT_OWNER_KEY]: owner,
      [PENDING_SIGN_IN_KEY]: null,
    }, () => (this.ended = null));
  }

  /** The user signs out: unsent texts go too. */
  async signOut(): Promise<void> {
    await Promise.all([this.change({ ...this.withoutSession(), ...this.withoutDrafts(), ...this.withoutAccountAlerts() }), this.signOutCar()]);
  }

  /** The service ended the session. Unsent texts stay, which the user did not ask to lose. */
  sessionEnded(session: Pick<AccountSession, "token">): void {
    // The answer can be about a token that was replaced meanwhile.
    if (this.storage.get(TOKEN_KEY) !== session.token) return;
    this.ended = session.token;
    void this.storage.set(this.withoutSession()).catch(warn("The ended session")).then(() => this.tell());
    void this.signOutCar();
  }

  /** Whether the service ended the session in this run, and nobody signed in since. */
  sessionExpired(): boolean {
    return this.ended !== null;
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => void this.listeners.delete(listener);
  }

  // This phone's key. The keys of the computers are in the pin file of the Rust core, which alone decides.

  /** Ready once the core was seen to hold the key that paired computers know. */
  attachIdentity(): "importing" | "ready" {
    return this.identity;
  }

  /** Looks again for a key that could not be used so far. Connections wait for it, so no tunnel is open. */
  async retryIdentity(): Promise<void> {
    if (this.identity === "ready") return;
    await this.options.repairKey().catch((error: unknown) => console.warn("The key of this phone could not be repaired", storeErrorName(error)));
    // Another call can have been first.
    if (!(await this.coreHasImportedKey()) || this.attachIdentity() === "ready") return;
    this.identity = "ready";
    this.tell();
  }

  // Paired computers.

  hosts(): SavedHost[] {
    const { rows, activeHostId } = this.inventory();
    return [...rows].map(([hostId, row]) => ({
      hostId,
      name: textOf(row.displayName) ?? textOf(row.name) ?? hostId,
      active: hostId === activeHostId,
      computer: this.computerOf(hostId, row),
    }));
  }

  /** Adds a computer, or what a new pairing of it changed. */
  savePaired(name: string, computer: PairedComputer): Promise<void> {
    const { hostId, machineId, deviceToken, relayOrigin, homeOrigin, routeEpoch, attachPublicKey, enrollmentEpoch, hints } = computer;
    return this.changeHosts(
      ({ rows }) => {
        const before = rows.get(hostId);
        rows.set(hostId, {
          transport: "relay", online: false, lastSeenAt: null, ...before,
          hostId, machineId, name, displayName: name, address: relayOrigin ?? before?.address ?? hints[0]?.url ?? "",
          relayOrigin, homeOrigin, routeEpoch, attachPublicKey, enrollmentEpoch, deviceToken,
          authStatus: "paired", directHints: direct(hints),
        });
      },
      { [HOST_TOKEN_PREFIX + hostId]: deviceToken, ...this.routeRecord(hostId, { candidates: direct(hints) }) },
    );
  }

  forgetHost(hostId: string): Promise<void> {
    return this.changeHosts((inventory) => {
      inventory.rows.delete(hostId);
      if (inventory.activeHostId === hostId) inventory.activeHostId = null;
    }, gone([HOST_TOKEN_PREFIX, ROUTE_PREFIX, OLD_ROUTE_PREFIX, ...ALERT_PREFIXES].map((prefix) => prefix + hostId)));
  }

  setActiveHost(hostId: string | null): Promise<void> {
    return this.changeHosts((inventory) => void (inventory.activeHostId = hostId));
  }

  replaceHints(hostId: string, hints: RouteHint[]): void {
    const candidates = direct(hints);
    const last = recordOf(this.route(hostId).cachedDirectRoute);
    // An address the computer no longer names is not its own any more.
    const known = last && candidates.some(({ url }) => url === last.origin);
    const record = this.routeRecord(hostId, { candidates, ...(known ? {} : { cachedDirectRoute: undefined }) });
    const change = this.changeHosts(({ rows }) => {
      const row = rows.get(hostId);
      if (row) rows.set(hostId, { ...row, directHints: candidates, ...(known ? {} : { cachedDirectRoute: undefined }) });
    }, record);
    change.catch(warn("The addresses of a computer"));
  }

  rememberRoute(hostId: string, { kind, url, rttMs, at }: ProvenAddress): void {
    this.keep("The last route", this.routeRecord(hostId, { cachedDirectRoute: { origin: url, kind, rttMs, observedAtMs: at } }));
  }

  rememberHome(hostId: string, home: HomeRelay | null): void {
    this.changeHosts(({ rows }) => {
      const row = rows.get(hostId);
      if (row) rows.set(hostId, { ...row, homeOrigin: home?.homeOrigin, routeEpoch: home?.routeEpoch });
    }).catch(warn("The home relay of a computer"));
  }

  async replaceToken(hostId: string, previous: string, fresh: string): Promise<void> {
    const row = this.inventory().rows.get(hostId);
    // Another pairing meanwhile has a newer token than this one.
    if (!row || this.tokenOf(hostId, row) !== previous) throw new Error("The pairing was changed meanwhile");
    await this.changeHosts(({ rows }) => void rows.set(hostId, { ...row, deviceToken: fresh }), { [HOST_TOKEN_PREFIX + hostId]: fresh });
  }

  transport(hostId: string): TransportPreference {
    const { transportPreference } = this.route(hostId);
    return transportPreference === "relay" || transportPreference === "direct" ? transportPreference : "auto";
  }

  setTransport(hostId: string, next: TransportPreference): void {
    this.keep("The route choice", this.routeRecord(hostId, { transportPreference: next }));
  }

  directPath(): boolean {
    return this.storage.get(DIRECT_PATH_KEY) !== "0";
  }

  setDirectPath(next: boolean): void {
    this.keep("The direct connection setting", { [DIRECT_PATH_KEY]: next ? "1" : "0" });
  }

  // Settings and unsent texts.

  preference<Name extends keyof Preferences>(name: Name): Preferences[Name] {
    const codec = PREFERENCES[name] as unknown as Codec<Preferences[Name]>;
    return codec.read(this.storage.get(codec.key));
  }

  setPreference<Name extends keyof Preferences>(name: Name, value: Preferences[Name]): Promise<void> {
    const codec = PREFERENCES[name] as unknown as Codec<Preferences[Name]>;
    return this.change({ [codec.key]: codec.write(value) });
  }

  /** The computers this phone was registered with for alerts. Those of the account go by their machine id. */
  alertHosts(): string[] {
    return [...new Set([ALERTS_PREFIX, ALERT_GRANT_PREFIX].flatMap((prefix) => this.storage.keys(prefix).map((key) => key.slice(prefix.length))))];
  }

  alerts(hostId: string): AlertRegistration {
    return {
      on: this.storage.get(ALERTS_PREFIX + hostId) !== null,
      grant: this.storage.get(ALERT_GRANT_PREFIX + hostId)?.trim() || null,
      token: this.storage.get(ALERT_TOKEN_PREFIX + hostId),
    };
  }

  setAlerts(hostId: string, { on, grant, token }: AlertRegistration): Promise<void> {
    return this.change({ [ALERTS_PREFIX + hostId]: on ? "1" : null, [ALERT_GRANT_PREFIX + hostId]: grant, [ALERT_TOKEN_PREFIX + hostId]: token });
  }

  alertChoices(hostId: string): AlertChoices {
    const stored = recordOf(parse(this.storage.get(ALERT_CHOICES_PREFIX + hostId)));
    const loudness = recordOf(stored?.phoneLoudness);
    const mode = stored?.phoneFinishedMode;
    return {
      phoneNeedsInput: stored?.phoneNeedsInput !== false,
      phoneFinishedMode: mode === "off" || mode === "everyTurn" ? mode : "longTurns",
      phoneErrorEnabled: stored?.phoneErrorEnabled !== false,
      phoneLoudness: { decision: loudnessOf(loudness?.decision), finished: loudnessOf(loudness?.finished), error: loudnessOf(loudness?.error) },
    };
  }

  setAlertChoices(hostId: string, choices: AlertChoices): Promise<void> {
    return this.change({ [ALERT_CHOICES_PREFIX + hostId]: JSON.stringify(choices) });
  }

  /** No computer puts words into alerts while this is on. */
  privacySilence(): boolean {
    return recordOf(parse(this.storage.get(NOTIFICATIONS_KEY)))?.privacySilence === true;
  }

  setPrivacySilence(on: boolean): Promise<void> {
    return this.change({ [NOTIFICATIONS_KEY]: JSON.stringify({ ...recordOf(parse(this.storage.get(NOTIFICATIONS_KEY))), privacySilence: on }) });
  }

  draft(target: DraftTarget): Draft {
    const stored = recordOf(parse(this.storage.get(draftKey(target))));
    return { text: textOf(stored?.text) ?? "", attachments: listOf(stored?.attachments) };
  }

  setDraft(target: DraftTarget, { text, attachments }: Draft): Promise<void> {
    const empty = text === "" && attachments.length === 0;
    return this.change({ [draftKey(target)]: empty ? null : JSON.stringify({ text, attachments }) });
  }

  /** For features/chat/composer. Signing out removes what it stores. */
  readonly chatTexts: ChatTexts = {
    get: (key) => this.storage.get(unsent(key)),
    keys: (prefix) => this.storage.keys(unsent(prefix)),
    set: async (changes) => this.storage.set(Object.fromEntries(Object.entries(changes).map(([key, value]) => [unsent(key), value]))),
  };

  /** The key of the chats kept on this phone, in base64. */
  chatKey(): string | null {
    return this.storage.get(CHAT_KEY);
  }

  setChatKey(key: string): Promise<void> {
    return this.change({ [CHAT_KEY]: key });
  }

  /** What was seen last under this name, until the person signs out. */
  seen(name: string): string | null {
    return this.storage.get(SEEN_PREFIX + name);
  }

  /** Tells nobody: who keeps it knows it already. */
  keepSeen(name: string, text: string | null): void {
    if (this.seen(name) === text) return;
    this.storage.set({ [SEEN_PREFIX + name]: text }).catch(warn("What was seen last"));
  }

  /** Of the account service in use. The previous app kept one for the account and one for its session. */
  lastTarget(): LastTarget | null {
    const suffixes = this.storage.keys(LAST_TARGET_PREFIX).filter((key) => key.includes(`.${encodeURIComponent(this.accountOrigin())}.`));
    const own = this.lastTargetKey();
    for (const key of [own, ...suffixes.filter((other) => other !== own)]) {
      const target = targetOf(this.storage.get(key));
      if (target) return target;
    }
    return null;
  }

  setLastTarget(target: LastTarget): void {
    const own = this.lastTargetKey();
    const old = this.storage.keys(LAST_TARGET_PREFIX).filter((key) => key !== own);
    this.keep("The last session", { ...gone(old), [own]: JSON.stringify(target) });
  }

  private lastTargetKey(): string {
    return `${LAST_TARGET_PREFIX}v3.${encodeURIComponent(this.accountOrigin())}.phone`;
  }

  private installationId(): string | null {
    for (const key of INSTALLATION_KEYS) {
      const id = this.storage.get(key)?.trim();
      if (id) return id;
    }
    return null;
  }

  private async coreHasImportedKey(): Promise<boolean> {
    const imported = textOf(recordOf(parse(this.storage.get(ATTACH_KEY)))?.publicKey);
    try {
      const used = await this.options.attachPublicKey();
      if (imported === null || used === imported) return true;
      console.warn("The core does not use the key of the previous app");
    } catch (error) {
      console.warn("The key of this phone could not be read", storeErrorName(error));
    }
    return false;
  }

  /** A failure is no reason to stay signed in. */
  private async signOutCar(): Promise<void> {
    await this.options.clearCar().catch(warn("The car's sign-out"));
  }

  private withoutSession(): Record<string, null> {
    return gone([...SESSION_KEYS, CHAT_KEY, ...[SEEN_PREFIX, ...ACCOUNT_PREFIXES].flatMap((prefix) => this.storage.keys(prefix))]);
  }

  private withoutDrafts(): Record<string, null> {
    return gone([STASH_KEY, DRAFT_OWNER_KEY, ...DRAFT_PREFIXES.flatMap((prefix) => this.storage.keys(prefix))]);
  }

  /** A computer that was paired without the account keeps alerting this phone. */
  private withoutAccountAlerts(): Record<string, null> {
    const paired = this.inventory().rows;
    return gone(ALERT_PREFIXES.flatMap((prefix) => this.storage.keys(prefix).filter((key) => !paired.has(key.slice(prefix.length)))));
  }

  private async change(changes: Record<string, string | null>, stored?: () => void): Promise<void> {
    await this.storage.set(changes);
    stored?.();
    this.tell();
  }

  private tell(): void {
    for (const listener of [...this.listeners]) listener();
  }

  private keep(what: string, changes: Record<string, string | null>): void {
    this.change(changes).catch(warn(what));
  }

  private inventory(): Inventory {
    const stored = recordOf(parse(this.storage.get(HOSTS_KEY)));
    const rows = new Map<string, Row>();
    let activeHostId: string | null = null;
    // One pairing used to be stored alone.
    const list = stored ? (recordOf(stored.hosts) ? Object.values(stored.hosts as Row) : [stored]) : [];
    for (const row of list.map(recordOf)) {
      const hostId = row && hostIdOf(row);
      if (!row || !hostId) continue;
      rows.set(hostId, row);
      if (!stored?.hosts || stored.activeHostId === hostId || stored.activeHostId === row.hostId) activeHostId = hostId;
    }
    return { activeHostId, rows };
  }

  private changeHosts(edit: (inventory: Inventory) => void, others: Record<string, string | null> = {}): Promise<void> {
    const inventory = this.inventory();
    // Under its new name a row can no longer find the token stored under the old one.
    for (const [hostId, row] of inventory.rows) {
      if (row.hostId !== hostId) inventory.rows.set(hostId, { ...row, hostId, deviceToken: this.tokenOf(hostId, row) });
    }
    edit(inventory);
    const { rows, activeHostId } = inventory;
    return this.change({ ...others, [HOSTS_KEY]: JSON.stringify({ hosts: Object.fromEntries(rows), activeHostId, discovering: false }) });
  }

  private tokenOf(hostId: string, row: Row): string | null {
    if (row.deviceToken !== undefined) return textOf(row.deviceToken);
    return this.storage.get(HOST_TOKEN_PREFIX + (textOf(row.hostId) ?? hostId));
  }

  private computerOf(hostId: string, row: Row): PairedComputer | null {
    const deviceToken = this.tokenOf(hostId, row);
    if (!deviceToken) return null;
    const route = this.route(hostId);
    const hints = direct(listOf(route.candidates ?? row.directHints));
    const address = textOf(row.address);
    // Without a relay, the address it was paired at can be the only one.
    if (!textOf(row.relayOrigin) && address && !hints.some(({ url }) => url === address)) {
      const type = row.transport === "tailscale" ? "tailscale" : "lan";
      hints.push({ type, url: address, priority: PRIORITY[type] });
    }
    return {
      hostId,
      machineId: textOf(row.machineId) ?? hostId,
      deviceToken,
      hints,
      ...texts(row, ["relayOrigin", "homeOrigin", "attachPublicKey", "enrollmentEpoch"]),
      ...(typeof row.routeEpoch === "number" ? { routeEpoch: row.routeEpoch } : {}),
      ...lastRoute(route.cachedDirectRoute),
    };
  }

  private route(hostId: string): Row {
    const stored = parse(this.storage.get(ROUTE_PREFIX + hostId) ?? this.storage.get(OLD_ROUTE_PREFIX + hostId));
    return Array.isArray(stored) ? { candidates: stored } : (recordOf(stored) ?? {});
  }

  private routeRecord(hostId: string, changes: Row): Record<string, string> {
    return { [ROUTE_PREFIX + hostId]: JSON.stringify({ v: 1, candidates: [], ...this.route(hostId), ...changes }) };
  }
}

/** Only a name that signing out removes may hold what a person wrote. */
function unsent(key: string): string {
  if (key !== STASH_KEY && !DRAFT_PREFIXES.some((prefix) => key.startsWith(prefix))) throw new Error(`not a name of an unsent text: ${key}`);
  return key;
}

function draftKey(target: DraftTarget): string {
  const about = "supervisorId" in target ? `supervisor:${target.supervisorId}` : `session:${target.sessionId}`;
  return `ferryx.chatDraft.${encodeURIComponent(JSON.stringify([target.hostId, about, target.threadId ?? ""]))}`;
}

/** The previous app names a relay's computer by both, and repairs rows that are older than that. */
function hostIdOf(row: Row): string | null {
  const [relayOrigin, machineId] = [textOf(row.relayOrigin), textOf(row.machineId)];
  if (relayOrigin && machineId) {
    try {
      return `${new URL(relayOrigin).origin}/host/${encodeURIComponent(machineId)}`;
    } catch {
      return null;
    }
  }
  return textOf(row.hostId);
}

function direct(hints: readonly unknown[]): RouteHint[] {
  return hints.flatMap((hint) => {
    const { type, url } = recordOf(hint) ?? {};
    return (type === "lan" || type === "tailscale") && typeof url === "string" ? [{ type, url, priority: PRIORITY[type] }] : [];
  });
}

function lastRoute(stored: unknown): { lastRoute?: ProvenAddress } {
  const { origin, kind, rttMs, observedAtMs } = recordOf(stored) ?? {};
  if (typeof origin !== "string" || (kind !== "lan" && kind !== "tailscale")) return {};
  if (typeof rttMs !== "number" || typeof observedAtMs !== "number") return {};
  return { lastRoute: { kind, url: origin, rttMs, at: observedAtMs } };
}

function texts<Name extends string>(row: Row, names: Name[]): { [Key in Name]?: string } {
  return Object.fromEntries(names.flatMap((name) => (textOf(row[name]) ? [[name, row[name]]] : []))) as { [Key in Name]?: string };
}

const gone = (keys: readonly string[]) => Object.fromEntries(keys.map((key) => [key, null])) as Record<string, null>;
const warn = (what: string) => (error: unknown) => console.warn(`${what} could not be saved`, storeErrorName(error));
const textOf = (value: unknown): string | null => (typeof value === "string" && value !== "" ? value : null);
/** The previous app may have written the value with a mark of its own around it. */
function targetOf(stored: string | null): LastTarget | null {
  const outer = recordOf(parse(stored));
  const target = outer?.accountCacheIntent === 1 ? recordOf(parse(textOf(outer.value))) : outer;
  const [machineId, workspaceId] = [textOf(target?.machineId), textOf(target?.workspaceId)];
  if (!target || !machineId || !workspaceId) return null;
  return { machineId, workspaceId, worktreeSlug: textOf(target.worktreeSlug), worktreeLabel: textOf(target.worktreeLabel), sessionId: textOf(target.sessionId) };
}
const listOf = (value: unknown): unknown[] => (Array.isArray(value) ? value : []);
const recordOf = (value: unknown): Row | null => (value && typeof value === "object" && !Array.isArray(value) ? (value as Row) : null);

const loudnessOf = (value: unknown): Loudness | null => (value === "passive" || value === "active" || value === "timeSensitive" ? value : null);

function parse(stored: string | null): unknown {
  try {
    return JSON.parse(stored ?? "null");
  } catch {
    return null;
  }
}
