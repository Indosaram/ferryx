// QA-only: a fake supervisor chat seeded with the conversations a real owner would have, timed
// around the panel fixture so turns and supervisor events interleave in the feed.
import { createSupervisorChatClient, type SupervisorChatClient } from "../lib/supervisorChat";
import { createFakeChatTransport } from "../lib/supervisorChatFake";
import type { ChatAnswer, ChatOp, ChatResult, CoreHarnessView, HarnessModelView, HarnessView, RuntimeStamp, SupervisorChatTransport, SupervisorThread, SupervisorTurn } from "../lib/supervisorChatTypes";

const MIN = 60_000;

function iso(ms: number): string {
  return new Date(ms).toISOString();
}

/** The holder's pane sessions, which the fake itself does not run. */
function withPaneSessions(fake: SupervisorChatTransport, nowMs: number): SupervisorChatTransport {
  const choice = { agent: "claude", model: "claude-opus-5-5", effort: "medium" };
  const row = { current: choice, wanted: choice, address: null, lastError: null, terminalSession: null, state: "live" as const };
  const answers: Partial<Record<ChatOp["op"], (op: ChatOp) => unknown>> = {
    supervisorSessions: () => ({
      sessions: [
        { ...row, session: "default", kind: "owner", title: "Supervisor", activity: "working", waitingOnOwner: false },
        { ...row, session: "release", kind: "owner", title: "Release notes", activity: "idle", waitingOnOwner: true },
        { ...row, session: "slack-eng", kind: "channel", title: "#eng", activity: "idle", waitingOnOwner: false },
      ],
      files: { maxFiles: 8, maxFileBytes: 10 * 1024 * 1024, maxMessageBytes: 80 * 1024 * 1024 },
    }),
    supervisorMessages: () => ({
      messages: [
        { requestId: "m1", text: "Are the release checks green?", origin: { surface: "slack" }, state: "finished", detail: null },
        { requestId: "m2", text: "Then write the notes.", origin: { surface: "phone" }, state: "typed", detail: null },
      ],
    }),
    supervisorPane: (op) => {
      const kind = (op as Extract<ChatOp, { op: "supervisorPane" }>).request as { readonly kind: string };
      const data =
        kind.kind === "history"
          ? {
              source: "claude-transcript",
              availability: "native",
              generation: "qa",
              hasMore: false,
              turns: [
                { id: "u1", role: "user", timestamp: new Date(nowMs - 6 * MIN).toISOString(), parts: [{ kind: "text", text: "Are the release checks green?" }] },
                { id: "a1", role: "assistant", timestamp: new Date(nowMs - 5 * MIN).toISOString(), parts: [{ kind: "text", text: "All three platforms passed. The Windows run needed one retry." }] },
                { id: "u2", role: "user", timestamp: new Date(nowMs - 2 * MIN).toISOString(), parts: [{ kind: "text", text: "Then write the notes." }] },
              ],
            }
          : kind.kind === "queue"
            ? { rows: [] }
            : { prompt: null, screenRevision: null };
      return { status: 200, body: { ok: true, data } };
    },
  };
  return {
    ...fake,
    async run<O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> {
      const answer = answers[op.op];
      return answer ? ({ ok: true, value: answer(op) } as ChatResult<ChatAnswer<O>>) : fake.run(op);
    },
  };
}

export function seededSupervisorChat(nowMs: number, options: { readonly empty?: boolean } = {}): SupervisorChatClient {
  const fake = createFakeChatTransport({ machineId: "mac-pro" });
  const harness = (
    id: string,
    name: string,
    kind: HarnessView["kind"],
    model: string | null,
    models: readonly HarnessModelView[] = [],
    available = true,
  ): HarnessView => ({
    id,
    name,
    kind,
    command: kind === "claude_code" ? "claude" : kind,
    args: [],
    defaultModel: model,
    models,
    byok: { provider: null, envVar: null, configured: false },
    permissionMode: "supervised",
    enabled: true,
    available,
    createdAt: iso(nowMs - 30 * 24 * 60 * MIN),
    updatedAt: iso(nowMs - 30 * 24 * 60 * MIN),
  });
  const claudeEfforts = ["low", "medium", "high", "xhigh", "max"];
  const codexEfforts = ["low", "medium", "high", "xhigh", "max"];
  const claudeModels = [
    { id: "claude-opus-5-5", name: "Opus 5.5", contextTokens: 1_000_000, images: true, efforts: claudeEfforts, defaultEffort: "medium" },
    { id: "claude-fable-5-2", name: "Fable 5.2", contextTokens: 1_000_000, images: true, efforts: claudeEfforts, defaultEffort: "high" },
    { id: "claude-sonnet-5-5", name: "Sonnet 5.5", contextTokens: 1_000_000, images: true, efforts: claudeEfforts, defaultEffort: "high" },
    { id: "claude-haiku-5-5", name: "Haiku 5.5", contextTokens: 1_000_000, images: true, efforts: claudeEfforts, defaultEffort: "medium" },
  ];
  const codexModels = [
    { id: "gpt-6-luna", name: "GPT-6-Luna", contextTokens: 272_000, images: true, efforts: codexEfforts, defaultEffort: "medium" },
    { id: "gpt-5.6-terra", name: "GPT-5.6-Terra", contextTokens: 272_000, images: true, efforts: [...codexEfforts, "ultra"], defaultEffort: "medium" },
    { id: "gpt-5.6-luna", name: "GPT-5.6-Luna", contextTokens: 272_000, images: true, efforts: codexEfforts, defaultEffort: "medium" },
  ];
  // As the harness host lists a harness that serves several providers: no context size, no default effort.
  const routed = ["anthropic/claude-opus-5-5", "anthropic/claude-sonnet-5-5", "openai/gpt-6-luna", "openai/gpt-5.6-terra", "google/gemini-4-pro", "google/gemini-4-flash"].map(
    (id) => ({ id, name: id, images: true, efforts: ["low", "medium", "high"] }),
  );
  const core = (id: string, label: string, models: readonly HarnessModelView[], unavailableReason: string | null = null): CoreHarnessView => ({
    id,
    label,
    available: unavailableReason === null,
    unavailableReason,
    defaultModel: models[0]?.id ?? null,
    models,
    permissionModes: ["supervised", "full_access"],
    images: true,
  });
  fake.state.harnesses = [
    {
      ...harness("mhc", "Supervisor core", "mhc", null),
      core: true,
      coreHarnesses: [
        core("claude", "Claude Code", claudeModels),
        core("codex", "Codex", codexModels),
        core("opencode", "OpenCode", routed),
        core("mhc", "maho code", routed.slice(0, 3)),
        core("grok", "Grok", []),
        core("cursor", "Cursor", [], "Not signed in: run cursor-agent login."),
      ],
    },
    harness("claude", "Claude Code", "claude_code", "claude-opus-5-5", claudeModels),
    harness("codex", "Codex", "codex", "gpt-6-luna", codexModels),
    harness("cursor", "Cursor", "cursor", null, [], false),
  ];
  if (options.empty) return createSupervisorChatClient(withPaneSessions(fake, nowMs));

  const thread = (threadId: string, title: string, updatedMin: number, childCount = 0): SupervisorThread => ({
    threadId,
    parentThreadId: null,
    title,
    projectBinding: null,
    workspacePath: null,
    hostId: "mac-pro",
    harnessId: "mhc",
    modelOverride: null,
    permissionMode: "supervised",
    status: "idle",
    childCount,
    createdAt: iso(nowMs - (updatedMin + 30) * MIN),
    updatedAt: iso(nowMs - updatedMin * MIN),
  });
  fake.state.threads = [
    thread("thr-release", "Release 11.2", 3, 1),
    thread("thr-wintests", "Windows installer tests keep failing", 95),
    thread("thr-relay", "Relay migration plan", 26 * 60),
    thread("thr-notes", "Weekly summary for the team", 3 * 24 * 60),
  ];
  const stamp = (turnId: string, threadId: string, atMs: number): RuntimeStamp => ({
    stampId: `stamp-${turnId}`,
    threadId,
    turnId,
    harnessId: "claude",
    harnessKind: "claude_code",
    cliBinary: "claude",
    cliVersion: "2.4.1",
    model: "claude-opus-5-5",
    hostId: "MacBook Pro",
    byok: { provider: null, envVar: null, configured: false },
    permissionMode: "supervised",
    workspacePath: null,
    createdAt: iso(atMs),
  });
  const turn = (turnId: string, threadId: string, role: SupervisorTurn["role"], minAgo: number, content: string, durationMs: number | null = null): SupervisorTurn => {
    const atMs = nowMs - minAgo * MIN;
    return {
      turnId,
      threadId,
      role,
      content,
      status: "completed",
      stampId: role === "assistant" ? `stamp-${turnId}` : null,
      stamp: role === "assistant" ? stamp(turnId, threadId, atMs) : null,
      recalledMemoryIds: [],
      durationMs,
      error: null,
      createdAt: iso(atMs),
    };
  };
  fake.state.turns = [
    turn("t1", "thr-release", "user", 40, "Ship the 11.2 release notes once the Windows installer tests pass. Don't publish before that."),
    turn(
      "t2",
      "thr-release",
      "assistant",
      40,
      "Got it. I'll watch the Windows installer tests on maho-win and publish the release notes from omarchy as soon as they finish green. If they fail I'll ask you before doing anything.",
      4_200,
    ),
    turn("t3", "thr-release", "user", 8, "How is it going? Anything stuck?"),
    turn(
      "t4",
      "thr-release",
      "assistant",
      8,
      "The Windows installer tests hit a proxy 502 and I'm retrying them on backoff. Release notes are drafted and tagged v2026.1102.1. Two sessions need a decision from you; I put them below.",
      3_100,
    ),
    turn("w1", "thr-wintests", "user", 100, "Why do the Windows installer tests keep failing?"),
    turn("w2", "thr-wintests", "assistant", 95, "The last three failures were proxy 502s from the package mirror, not test failures. I'm retrying on backoff and every 10 minutes after that.", 2_800),
  ];
  return createSupervisorChatClient(withPaneSessions(fake, nowMs));
}
