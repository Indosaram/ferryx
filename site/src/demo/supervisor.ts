// What the app's Supervisor screen reads on this page: the scripted sessions, one question from
// another computer, and a chat that answers from the same state.
import { createSupervisorChatClient } from "@ui/lib/supervisorChat";
import { createFakeChatTransport } from "@ui/lib/supervisorChatFake";
import type { SendTurnResult, SupervisorTurn } from "@ui/lib/supervisorChatTypes";
import type { PanelActions } from "@ui/lib/supervisorPanel/actions";
import type { FleetSession, PanelSnapshot } from "@ui/lib/supervisorPanel/contract";
import { defaultRulesFixture } from "@ui/lib/supervisorPanel/fixtures";
import { sessionFor } from "./script";

const MIN = 60_000;
const START = Date.now();
export const DEMO_LANES = [
  { path: ".", title: "Pricing page", cwd: "~/code/website" },
  { path: "../website-login", title: "Fix login", cwd: "~/code/website-login" },
  { path: "../website-dark", title: "Dark theme", cwd: "~/code/website-dark" },
] as const;

const INSTALLER = "windows-pc:installer";
const installerPrompt = {
  promptId: "installer-1", kind: "approval" as const, question: "Run the installer test on this PC?", command: "bun run test:installer",
  options: ["Allow", "Deny"], screenRevision: "1",
};
let installer: "asking" | "working" | "done" | "denied" = "asking";
let paused = false;

function session(hostId: string, hostLabel: string, id: string, title: string, cwd: string, state: FleetSession["state"], line: string | null, prompt: FleetSession["pendingPrompt"] = null): FleetSession {
  const now = Date.now();
  return {
    sessionRef: `${hostId}:${id}`, hostId, hostLabel, title, cwd, agent: "claude", state, stateSource: "provider", stateSinceMs: START - 3 * MIN,
    screenChangedAtMs: now, pendingPrompt: prompt, lastAssistantLine: line, updatedAtMs: now, stale: false,
  };
}

function snapshot(): PanelSnapshot {
  const lanes = DEMO_LANES.map(({ path, title, cwd }) => {
    const demo = sessionFor(path);
    const said = demo.turns.flatMap((turn) => (turn.role === "assistant" ? turn.parts : [])).flatMap((part) => (part.kind === "text" ? [part.text] : [])).at(-1);
    const line = said?.split("\n")[0].replace(/[*`]/g, "") ?? null;
    return session("local", "This computer", path, title, cwd, demo.prompt ? "blocked" : demo.working ? "working" : "idle", line);
  });
  const installerLine = { asking: "The installer is built. I need to run it once.", working: "bun run test:installer", done: "The installer test passed.", denied: "Okay, I left the installer alone." }[installer];
  return {
    decisions: installer === "asking"
      ? [{ sessionRef: INSTALLER, prompt: installerPrompt, recommendedIndex: 0, reason: "It installs into a temporary folder and removes it afterwards.", createdAtMs: START - 2 * MIN }]
      : [],
    handling: [],
    sessions: [
      session("windows-pc", "Windows PC", "installer", "Installer check", "C:\\code\\website", installer === "asking" ? "blocked" : installer === "working" ? "working" : "idle", installerLine, installer === "asking" ? installerPrompt : null),
      ...lanes,
    ],
    log: [],
    rules: defaultRulesFixture,
    paused,
    setupRequired: false,
  };
}

const chat = createFakeChatTransport({ machineId: "local" });
const at = new Date(START - 12 * MIN).toISOString();
chat.state.harnesses = [{
  id: "claude", name: "Claude Code", kind: "claude_code", command: "claude", args: [], defaultModel: null, models: [], byok: { provider: null, envVar: null, configured: false },
  permissionMode: "supervised", enabled: true, available: true, createdAt: at, updatedAt: at,
}];
chat.state.threads = [{
  threadId: "website", parentThreadId: null, title: "Website", projectBinding: null, workspacePath: null, hostId: "local", harnessId: "claude", modelOverride: null,
  permissionMode: "supervised", status: "idle", childCount: 0, createdAt: at, updatedAt: at,
}];
let turnNumber = 0;
const turn = (threadId: string, role: "user" | "assistant", content: string, requestId: string | null, createdAt = new Date().toISOString()): SupervisorTurn => ({
  turnId: `t${++turnNumber}`, threadId, role, content, status: "completed", stampId: null, stamp: null, recalledMemoryIds: [], durationMs: role === "assistant" ? 900 : null,
  error: null, createdAt, requestId: requestId ?? `seed${turnNumber}`,
});
chat.state.turns = [
  turn("website", "user", "Keep an eye on the website work. Ask me before anything gets installed.", null, at),
  turn("website", "assistant", "Will do. I'm watching three sessions here and one on the Windows PC. I'll bring you anything that needs an answer.", null, at),
];

function reply(prompt: string): string {
  const { sessions, decisions } = snapshot();
  if (/\b(status|doing|going|progress|what|who|how)\b/i.test(prompt)) {
    const label = { blocked: "needs an answer", working: "is working" } as Record<string, string>;
    const lines = sessions.map((item) => `- **${item.title}** (${item.hostLabel}) ${label[item.state] ?? "is done"}. ${item.lastAssistantLine ?? ""}`);
    return `${lines.join("\n")}\n\n${decisions.length ? "One question is waiting for you." : "Nothing is waiting for you."}`;
  }
  return "This page only has scripted answers. Ask me what everyone is doing, or answer the question from the Windows PC.\n\nIn the installed app I run on your own agent and can start, answer and stop sessions.";
}

const run: typeof chat.run = async (op) => {
  if (op.op !== "sendTurn") return chat.run(op);
  const requestId = op.input.requestId ?? crypto.randomUUID();
  const userTurn = turn(op.threadId, "user", op.input.prompt, requestId);
  chat.state.turns.push(userTurn);
  chat.emit({ kind: "turnUser", threadId: op.threadId, turnId: userTurn.turnId, requestId, content: userTurn.content, originMachineId: "local", createdAt: userTurn.createdAt });
  await new Promise((resolve) => setTimeout(resolve, 900));
  const assistantTurn = turn(op.threadId, "assistant", reply(op.input.prompt), requestId);
  chat.state.turns.push(assistantTurn);
  chat.emit({ kind: "turnAssistant", threadId: op.threadId, turnId: assistantTurn.turnId, requestId, content: assistantTurn.content, createdAt: assistantTurn.createdAt });
  const value: SendTurnResult = { threadId: op.threadId, requestId, status: "completed", replayed: false, userTurn, assistantTurn, stamp: null, error: null, recalledMemories: [], sessionEventId: null };
  return { ok: true, value } as Awaited<ReturnType<typeof chat.run<typeof op>>>;
};

export const supervisorSources = {
  load: async () => snapshot(),
  subscribe: async () => () => undefined,
  loadTranscript: async (cursor: number) => ({ messages: [], nextCursor: cursor, hasMore: false }),
  loadPrs: async () => ({ prs: [], outage: null, refreshedAtMs: Date.now() }),
  refreshHub: async () => undefined,
  projectMemory: { list: async () => [], set: async () => [] },
  triagePortFor: () => null,
  chatClient: createSupervisorChatClient({ ...chat, run }),
  actionsFor: ({ openSession, onChanged }: { openSession: (ref: string) => void; onChanged: () => void }): PanelActions => {
    const done = async () => { onChanged(); return { ok: true as const }; };
    return {
      answer: async (_decision, optionIndex) => {
        installer = optionIndex === 0 ? "working" : "denied";
        if (installer === "working") setTimeout(() => { installer = "done"; onChanged(); }, 2500);
        return done();
      },
      setPaused: async (next) => { paused = next; return done(); },
      setLanePaused: done,
      converse: async (text) => ({ ok: true, reply: { text: reply(text), evidence: [] } }),
      stop: async (ref) => {
        const lane = DEMO_LANES.find(({ path }) => ref === `local:${path}`);
        if (lane) sessionFor(lane.path).stop(); else installer = "denied";
        return done();
      },
      undo: done,
      turnOn: done,
      openSession,
    };
  },
};
