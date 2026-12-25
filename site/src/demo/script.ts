import { desktopChatTransportFrom, type DesktopChatPromptRead, type DesktopChatResult } from "@ui/lib/desktopChat";
import type { ReferencePart, ReferencePrompt, ReferenceTurn } from "@ui/remote/chat/referenceTypes";

/** What the page in the browser pane shows; the scripted agent changes it. */
export interface PricingState { readonly toggle: boolean; readonly pro: number }

type Tool = Extract<ReferencePart, { kind: "tool" }>;
type Step = { readonly after: number; readonly parts?: readonly ReferencePart[]; readonly page?: Partial<PricingState>; readonly prompt?: ReferencePrompt };

const text = (value: string): ReferencePart => ({ kind: "text", text: value });
const tool = (name: string, summary: string, input: string, output: string): Tool => ({ kind: "tool", name, summary, input, output, status: "completed" });
const ok = <T,>(data: T): DesktopChatResult<T> => ({ ok: true, data });

const TESTS = tool("Bash", "bun test", '{"command":"bun test"}', "48 pass\n0 fail\nRan 48 tests across 6 files.");
const APPROVAL: ReferencePrompt = {
  id: "run-tests", agent: "claude", kind: "approval", title: "Bash command", question: "Do you want to proceed?", body: "bun test",
  options: [{ label: "Yes" }, { label: "No, and tell Claude what to do differently" }], multiSelect: false,
};

/** Yearly billing is 20% off twelve months, on the preview page and in what the agent says. */
const yearly = (monthly: number) => Math.round(monthly * 9.6);

const toggleScript = (): readonly Step[] => [
  { after: 900, parts: [text("I'll look at how the pricing page gets its prices first."), tool("Read", "src/pages/Pricing.tsx", '{"file_path":"src/pages/Pricing.tsx"}', `const plans = [\n  { name: 'Starter', monthly: 0 },\n  { name: 'Pro', monthly: ${page.pro} },\n  { name: 'Team', monthly: 25 },\n];`)] },
  { after: 1400, parts: [tool("Edit", "src/pages/Pricing.tsx", '{"file_path":"src/pages/Pricing.tsx","old_string":"<Plans plans={plans} />","new_string":"<PeriodToggle value={period} onChange={setPeriod} />\\n<Plans plans={plans} period={period} />"}', "Updated src/pages/Pricing.tsx")], page: { toggle: true } },
  { after: 1100, parts: [text(`The toggle is in. Yearly is 20% off, so Pro is **$${yearly(page.pro)}** and Team is **$${yearly(25)}** a year. You can click it in the preview.\n\nShall I run the tests?`)], prompt: APPROVAL },
];
const priceScript = (pro: number): readonly Step[] => [
  { after: 900, parts: [tool("Edit", "src/pages/Pricing.tsx", `{"file_path":"src/pages/Pricing.tsx","old_string":"monthly: ${page.pro}","new_string":"monthly: ${pro}"}`, "Updated src/pages/Pricing.tsx")], page: { pro } },
  { after: 900, parts: [text(`Pro is now **$${pro}** a month. The preview has reloaded.`)] },
];
const SCRIPTS = {
  tests: [{ after: 1500, parts: [TESTS] }, { after: 700, parts: [text("All 48 tests pass.")] }],
  declined: [{ after: 700, parts: [text("Okay, I won't run them. What should I do instead?")] }],
  unknown: [{ after: 800, parts: [text("This demo is scripted, so I only know a few requests:\n\n- Add a monthly / yearly toggle\n- Change the Pro price to $12\n- Run the tests\n\nIn the installed app this is the real Claude Code.")] }],
} satisfies Record<string, readonly Step[]>;

function scriptFor(request: string): readonly Step[] {
  if (/year|toggle/i.test(request)) return toggleScript();
  if (/\btests?\b/i.test(request)) return SCRIPTS.tests;
  const price = /\bpro\b/i.test(request) && /\$?(\d{1,4})\b/.exec(request);
  return price ? priceScript(Number(price[1])) : SCRIPTS.unknown;
}

const HISTORY: Record<string, readonly ReferenceTurn[]> = {
  ".": [
    { id: "h1", role: "user", startedAt: "2026-12-24T10:01:00Z", source: "typed", parts: [text("What does the pricing page show right now?")] },
    { id: "h2", role: "assistant", endedAt: "2026-12-24T10:02:00Z", parts: [tool("Read", "src/pages/Pricing.tsx", '{"file_path":"src/pages/Pricing.tsx"}', "Read 64 lines"), text("Three plans, monthly only:\n\n| Plan | Price |\n| --- | --- |\n| Starter | $0 |\n| Pro | $10 |\n| Team | $25 |\n\nThere is no way to pay yearly yet. Ask me to **add a monthly / yearly toggle** and I'll build it.")] },
  ],
  "../website-login": [
    { id: "l1", role: "user", startedAt: "2026-12-24T10:01:00Z", source: "typed", parts: [text("People get logged out when they refresh. Can you fix it?")] },
    { id: "l2", role: "assistant", endedAt: "2026-12-24T10:02:00Z", parts: [tool("Grep", "sessionToken", '{"pattern":"sessionToken"}', "src/auth/session.ts:18"), tool("Edit", "src/auth/session.ts", '{"file_path":"src/auth/session.ts","old_string":"sessionStorage","new_string":"localStorage"}', "Updated src/auth/session.ts"), text("The token was kept in `sessionStorage` under a key that changed on every load. It now survives a refresh.")] },
  ],
  "../website-dark": [
    { id: "d1", role: "user", startedAt: "2026-12-24T10:01:00Z", source: "typed", parts: [text("Add a dark theme to the settings page.")] },
    { id: "d2", role: "assistant", endedAt: "2026-12-24T10:02:00Z", parts: [tool("Edit", "src/pages/Settings.tsx", '{"file_path":"src/pages/Settings.tsx","old_string":"bg-white","new_string":"bg-white dark:bg-neutral-950"}', "Updated src/pages/Settings.tsx"), TESTS, text("Done. The settings page follows the system theme.")] },
  ],
};

let page: PricingState = { toggle: false, pro: 10 };
const pageListeners = new Set<() => void>();
export const pricingPage = {
  get: () => page,
  subscribe(listener: () => void) { pageListeners.add(listener); return () => { pageListeners.delete(listener); }; },
};

/** Changes in any session, for the status dots in the sidebar. */
let activityRevision = 0;
const activityListeners = new Set<() => void>();
export const demoActivity = {
  version: () => activityRevision,
  subscribe(listener: () => void) { activityListeners.add(listener); return () => { activityListeners.delete(listener); }; },
};

/** One scripted Claude Code session, read by both the chat pane and the terminal view. */
export class DemoSession {
  turns: ReferenceTurn[];
  prompt: ReferencePrompt | null = null;
  working = false;
  private revision = 0;
  private run = 0;
  private listeners = new Set<() => void>();

  constructor(cwd: string) { this.turns = [...(HISTORY[cwd] ?? [])]; }

  subscribe = (listener: () => void) => { this.listeners.add(listener); return () => { this.listeners.delete(listener); }; };
  version = () => this.revision;
  private changed() { this.revision += 1; this.listeners.forEach((listener) => listener()); activityRevision += 1; activityListeners.forEach((listener) => listener()); }

  submit(request: string) {
    this.turns.push({ id: `u${this.revision}`, role: "user", source: "typed", startedAt: new Date().toISOString(), parts: [text(request)] });
    void this.play(scriptFor(request));
  }
  answer(optionIndex: number | null | undefined) {
    this.prompt = null;
    void this.play(optionIndex === 0 ? SCRIPTS.tests : SCRIPTS.declined);
  }
  stop() {
    this.run += 1;
    this.working = false;
    this.prompt = null;
    const last = this.turns.at(-1);
    if (last?.role === "assistant" && !last.endedAt) this.turns = [...this.turns.slice(0, -1), { ...last, endedAt: new Date().toISOString() }];
    this.changed();
  }

  private async play(steps: readonly Step[]) {
    const run = ++this.run;
    const turn = { id: `a${this.revision}`, role: "assistant" as const, startedAt: new Date().toISOString() };
    let parts: readonly ReferencePart[] = [];
    this.prompt = null;
    this.working = true;
    this.changed();
    for (const step of steps) {
      await new Promise((resolve) => setTimeout(resolve, step.after));
      if (run !== this.run) return;
      parts = [...parts, ...(step.parts ?? [])];
      this.turns = [...this.turns.filter((other) => other.id !== turn.id), { ...turn, parts }];
      if (step.page) { page = { ...page, ...step.page }; pageListeners.forEach((listener) => listener()); }
      this.prompt = step.prompt ?? null;
      this.changed();
    }
    this.turns = [...this.turns.filter((other) => other.id !== turn.id), { ...turn, endedAt: new Date().toISOString(), parts }];
    this.working = false;
    this.changed();
  }

  transport = desktopChatTransportFrom({
    history: async () => ok({ source: "claude-transcript" as const, availability: "native" as const, turns: [...this.turns], hasMore: false, generation: String(this.revision) }),
    prompt: async () => ok<DesktopChatPromptRead>({ prompt: this.prompt, screenRevision: this.prompt ? String(this.revision) : null }),
    submit: async (request) => { this.submit(request.params.text); return ok(null); },
    stop: async () => { this.stop(); return ok(null); },
    answer: async (request) => { this.answer(request.params.answer.optionIndex); return ok(null); },
    resolvePrompt: async () => ok(null),
  });
}

const sessions = new Map<string, DemoSession>();
export function sessionFor(cwd: string) {
  let session = sessions.get(cwd);
  if (!session) sessions.set(cwd, (session = new DemoSession(cwd)));
  return session;
}
