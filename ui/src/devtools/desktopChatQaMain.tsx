import { StrictMode, useState } from "react";
import { createRoot } from "react-dom/client";
import { DesktopChatPane } from "../components/DesktopChatPane";
import { ChatDensityProvider } from "../remote/chat/ChatDensityContext";
import { desktopChatTransportFrom } from "../lib/desktopChat";
import { DESKTOP_CHAT_FILE_CAPABILITY, type DesktopChatFileStaging } from "../lib/desktopChatLane";
import type { ReferenceComposerCapabilities, ReferenceTurn } from "../remote/chat/referenceTypes";
import type { TerminalSession } from "../lib/types";
import type { VoiceCallPort } from "../lib/voiceCall";
import "../index.css";
import "../settings-runtime.css";

const voicePort: VoiceCallPort = {
  status: async () => ({ available: true, reason: null, sttSource: "key", speakAvailable: true, speakReason: null, sttModel: null, ttsModel: null, ttsVoice: "qa", sampleRate: 16_000, channels: 1, maxUtteranceMs: 30_000, minSpeechMs: 300, silenceMs: 800 }),
  record: async () => "",
  transcribe: async () => "",
  speak: async () => { throw new Error("This fixture has no speech."); },
  play: async () => undefined,
  stopRecording: () => undefined,
  stopPlayback: () => undefined,
};
const params = new URLSearchParams(window.location.search);
const session: TerminalSession = {
  id: "qa-chat", backendSessionId: "qa-backend", ownerId: "qa-owner", daemonEpoch: "1",
  workspaceId: "qa", cwd: "/workspace/example", worktree: null, lifecycle: "running", agentType: "maho",
};
function samplePng(): string {
  const canvas = document.createElement("canvas");
  canvas.width = 320;
  canvas.height = 180;
  const paint = canvas.getContext("2d");
  if (paint) {
    paint.fillStyle = "#e07a5f";
    paint.fillRect(0, 0, 320, 180);
    paint.fillStyle = "#f2cc8f";
    paint.fillRect(110, 40, 100, 100);
  }
  return canvas.toDataURL("image/png").split(",")[1] ?? "";
}
const composer: ReferenceComposerCapabilities = {
  models: {
    current: "mahoquot/claude-opus-5-6",
    choices: ["alibaba-token-plan/glm-5.2", "alibaba-token-plan/glm-5.3", "mahoquot/claude-opus-5-6", "mahoquot/claude-sonnet-5-6", "mahoquot/gpt-6-luna"].map((id) => ({ id, label: id, efforts: [], contextTokens: 200_000 })),
    apply: "command",
  },
  options: [{ id: "effort", label: "Thinking", values: ["off", "low", "medium", "high"], current: "low", apply: "command" },
    { id: "permission", label: "Permission", values: ["supervised", "auto-accept-edits", "auto", "full-access"], current: "full-access", apply: "command" }],
  slashCommands: [],
  followUp: { queue: false, steer: false },
};
const turns: ReferenceTurn[] = [
  { id: "qa-user", role: "user", startedAt: "2026-12-29T13:43:59Z", parts: [{ kind: "text", text: "Check the tests and explain the changes." }] },
  { id: "qa-assistant", role: "assistant", startedAt: "2026-12-29T13:44:00Z", endedAt: "2026-12-29T13:45:06Z", meta: { provider: "omo", model: "claude-opus-5-6", usage: { inputTokens: 60_000, outputTokens: 2_000 } }, parts: [{ kind: "tool", name: "read", summary: "Read the screenshot", input: "shot.png", output: "ok", images: [{ mediaType: "image/png", ref: "shot" }] }, { kind: "text", text: "The pane keeps its terminal session when switching views.\n\n- Chat displays the conversation.\n- Terminal shows the original program.\n- Drafts survive switching views." }] },
];
const transport = desktopChatTransportFrom({
  history: async () => ({ ok: true, data: { source: "claude-transcript", availability: "native", generation: "qa", turns: params.has("empty") ? [] : [...turns], hasMore: false, composer } }),
  image: async () => {
    const contentBase64 = samplePng();
    return { ok: true, data: { mediaType: "image/png", contentBase64, byteLength: atob(contentBase64).length } };
  },
  prompt: async () => ({ ok: true, data: { prompt: null, screenRevision: null } }),
  submit: async ({ params }) => {
    turns.push({ id: `qa-${turns.length}`, role: "user", parts: [{ kind: "text", text: params.text }] });
    return { ok: true, data: null };
  },
  stop: async () => ({ ok: false, code: "NOT_SUPPORTED", message: "This fixture has no running agent." }),
  answer: async () => ({ ok: false, code: "REQUEST_CONFLICT", message: "This fixture has no active prompt." }),
  resolvePrompt: async () => ({ ok: false, code: "REQUEST_CONFLICT", message: "This fixture shows no prompt to dismiss." }),
});

const fileStaging: DesktopChatFileStaging = {
  capabilities: [DESKTOP_CHAT_FILE_CAPABILITY],
  transport: {
    stage: async () => { throw new Error("This fixture stages no files."); },
    cancel: async () => true,
    remove: async () => true,
  },
};

function Harness() {
  const [chat, setChat] = useState(true);
  return <main className="h-screen bg-background text-foreground">
    {chat ? <DesktopChatPane session={session} visible identity={{ hostId: "qa-host" }} activityState={params.has("running") ? "working" : null}
      transport={transport} fileStaging={fileStaging} onViewTerminal={() => setChat(false)} pollMs={0} voicePort={voicePort} workspaceLabel="ferryx" branchName="main"
      harnessChoices={{ others: [{ id: "claude", label: "Claude" }, { id: "codex", label: "Codex" }], onOpen: () => undefined }} />
      : <section className="p-6"><p>Terminal view fixture (no live PTY).</p>
        <button onClick={() => setChat(true)}>Return to chat</button></section>}
  </main>;
}

const density = params.get("density") === "mobile" ? "mobile" : "desktop";
const root = document.getElementById("root");
if (root) createRoot(root).render(<StrictMode><ChatDensityProvider value={density}><Harness /></ChatDensityProvider></StrictMode>);
