/**
 * `StructuredChatPane` renders the structured lane through the existing workspace.
 *
 * The assertions stay on what the user can see and press: the messages the stream produced, the
 * approval card the lane mounts, the composer's own controls, and the queue/steer routing the
 * workspace already offers. Nothing here reaches into the hook's internals.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom/vitest";
import { StructuredChatPane } from "./StructuredChatPane";
import {
  STRUCTURED_CHAT_REVERT_FILES_UNSUPPORTED,
  STRUCTURED_CHAT_SESSION_ENDED,
} from "../../../lib/structuredChat";
import type {
  StructuredCapabilities,
  StructuredPart,
  StructuredSessionSummary,
} from "../../../lib/structuredChatTypes";
import type { StructuredChatOp, StructuredChatTransport } from "../../../lib/structuredChatTransport";

window.HTMLElement.prototype.scrollIntoView = vi.fn();

function at(seq: number, extra: Record<string, unknown>): StructuredPart {
  return { seq, tsMs: 1000 + seq, ...extra } as StructuredPart;
}

const CAPABILITIES: StructuredCapabilities = {
  steer: true,
  rollback: true,
  permissionModes: ["supervised", "full-access"],
  models: [{ id: "gpt-5", label: "GPT-5", efforts: ["low", "high"] }],
  slashCommands: ["/compact"],
};

const SUMMARY: StructuredSessionSummary = {
  sessionId: "s1",
  provider: "codex",
  cwd: "/repo",
  state: "running",
  settings: { model: "gpt-5", permissionMode: "supervised" },
};

function transportFor(parts: StructuredPart[], approved: { requestId: string; decision: string }[] = []) {
  const transport = (async (request: { op: StructuredChatOp; sessionId?: string; body: unknown }) => {
    switch (request.op) {
      case "listSessions":
        return { ok: true, data: [SUMMARY] };
      case "capabilities":
        return { ok: true, data: CAPABILITIES };
      case "history":
      case "events":
        return { ok: true, data: { parts, nextSeq: parts.length } };
      case "approve": {
        approved.push(request.body as { requestId: string; decision: string });
        return { ok: true, data: undefined };
      }
      case "turn":
      case "steer":
        return { ok: true, data: 99 };
      // The lane reads these three per session; a fake that answered `undefined` would hand the
      // hook a shape the real transport's decoders never produce.
      case "commands":
        return { ok: true, data: [] };
      case "tree":
        return { ok: true, data: { nodes: [] } };
      case "stats":
        return { ok: true, data: { turns: 0, totalTokens: 0, inputTokens: 0, outputTokens: 0 } };
      default:
        return { ok: true, data: undefined };
    }
  }) as unknown as StructuredChatTransport;
  return transport;
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("StructuredChatPane", () => {
  it("draws the structured stream and lights up the model and permission controls", async () => {
    const transport = transportFor([
      at(1, { turnId: "t1", type: "userMessage", text: "STRUCTURED_USER_MARKER" }),
      at(2, { turnId: "t1", type: "assistantMessage", text: "STRUCTURED_ASSISTANT_MARKER" }),
    ]);
    render(<StructuredChatPane transport={transport} sessionId="s1" pollMs={0} />);

    await waitFor(() => expect(screen.getByText("STRUCTURED_ASSISTANT_MARKER")).toBeInTheDocument());
    expect(screen.getByText("STRUCTURED_USER_MARKER")).toBeInTheDocument();
    // the composer's model and permission controls are armed from the session's settings
    await waitFor(() => expect(screen.getByTestId("composer-model-control")).toHaveAttribute("data-value", "gpt-5"));
    expect(screen.getByTestId("composer-permission-control")).toHaveAttribute("data-value", "supervised");
    // one permission picker: the composer's own, not a second generic option row
    expect(screen.queryByTestId("composer-option-permissionMode")).toBeNull();
    fireEvent.click(screen.getByTestId("composer-mode-pill"));
    expect(screen.getAllByRole("option", { name: "Full access" })).toHaveLength(1);
  });

  it("mounts the approval card for a pending request and answers it with the picked decision", async () => {
    const approved: { requestId: string; decision: string }[] = [];
    const transport = transportFor(
      [
        at(1, { turnId: "t1", type: "userMessage", text: "clean up" }),
        at(2, {
          turnId: "t1",
          type: "approvalRequest",
          requestId: "req-1",
          kind: "command",
          summary: "APPROVAL_SUMMARY_MARKER",
          answered: false,
        }),
      ],
      approved,
    );
    render(<StructuredChatPane transport={transport} sessionId="s1" pollMs={0} />);

    await waitFor(() => expect(screen.getByText("APPROVAL_SUMMARY_MARKER")).toBeInTheDocument());
    // the card is the reference prompt card: pick the decision, then send it
    fireEvent.click(screen.getByTestId("reference-prompt-option-0"));
    fireEvent.click(screen.getByTestId("reference-prompt-submit"));
    await waitFor(() => expect(approved).toEqual([{ requestId: "req-1", decision: "accept" }]));
  });

  it("routes a composer send through the lane and clears the box", async () => {
    const calls: string[] = [];
    const transport = (async (request: { op: StructuredChatOp; body: unknown }) => {
      calls.push(request.op);
      if (request.op === "listSessions") return { ok: true, data: [SUMMARY] };
      if (request.op === "capabilities") return { ok: true, data: CAPABILITIES };
      if (request.op === "history" || request.op === "events") {
        return { ok: true, data: { parts: [], nextSeq: 0 } };
      }
      return { ok: true, data: 1 };
    }) as unknown as StructuredChatTransport;
    render(<StructuredChatPane transport={transport} sessionId="s1" pollMs={0} />);

    await waitFor(() => expect(screen.getByTestId("chat-composer-textarea")).toBeInTheDocument());
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "SEND_MARKER" } });
    fireEvent.keyDown(screen.getByTestId("chat-composer-textarea"), { key: "Enter" });
    await waitFor(() => expect(calls).toContain("turn"));
    await waitFor(() => expect(screen.getByTestId("chat-composer-textarea")).toHaveValue(""));
  });

  it("shows the lane's warning instead of a silent empty composer when the host refuses", async () => {
    const transport = (async (request: { op: StructuredChatOp }) => {
      if (request.op === "createSession") {
        return { ok: false, code: "INVALID_REQUEST", message: "no such cwd" };
      }
      return { ok: true, data: { parts: [], nextSeq: 0 } };
    }) as unknown as StructuredChatTransport;
    render(
      <StructuredChatPane
        transport={transport}
        create={{ provider: "codex", cwd: "/nope" }}
        pollMs={0}
      />,
    );
    await waitFor(() => expect(screen.getByText(/no such cwd/)).toBeInTheDocument());
    expect(screen.getByTestId("chat-composer-textarea")).toBeDisabled();
  });

  it("says a session ended, and does not keep a banner the lane can never clear", async () => {
    const ended = { ...SUMMARY, state: "ended" as const };
    const transport = (async (request: { op: StructuredChatOp }) => {
      if (request.op === "listSessions") return { ok: true, data: [ended] };
      if (request.op === "capabilities") return { ok: true, data: CAPABILITIES };
      if (request.op === "history" || request.op === "events") {
        return { ok: true, data: { parts: [], nextSeq: 0 } };
      }
      return { ok: true, data: 1 };
    }) as unknown as StructuredChatTransport;
    render(<StructuredChatPane transport={transport} sessionId="s1" pollMs={0} />);

    await waitFor(() => expect(screen.getByText(STRUCTURED_CHAT_SESSION_ENDED)).toBeInTheDocument());
    // The unsupported file-revert notice is a lane field, not a warning: it never clears.
    expect(screen.queryByText(STRUCTURED_CHAT_REVERT_FILES_UNSUPPORTED)).toBeNull();
  });

  it.each([
    ["ownerTooOld", "Update Ferryx on studio to use chat there."],
    ["unreachable", "studio is not reachable right now."],
    ["repairRequired", "Pair studio again to use chat."],
    ["expired", "This pane's session on studio has ended."],
  ])("names the owning host when it refuses this session for %s", async (cause, sentence) => {
    const transport = (async (request: { op: StructuredChatOp; sessionId?: string }) => {
      if (request.sessionId === undefined) return { ok: true, data: [SUMMARY] };
      return {
        ok: false,
        code: "UNSUPPORTED",
        message: "wire text the pane never shows",
        details: { hostId: "host-9", hostLabel: "studio", cause },
      };
    }) as unknown as StructuredChatTransport;
    const onShowTerminal = vi.fn();
    render(<StructuredChatPane transport={transport} sessionId="s1" pollMs={0} onShowTerminal={onShowTerminal} />);

    const banner = await screen.findByTestId("chat-host-refusal");
    expect(banner).toHaveTextContent(sentence);
    expect(banner).not.toHaveTextContent("wire text");
    if (cause === "ownerTooOld") expect(screen.queryByTestId("chat-host-refusal-retry")).toBeNull();
    else expect(screen.getByTestId("chat-host-refusal-retry")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("chat-host-refusal-terminal"));
    expect(onShowTerminal).toHaveBeenCalledTimes(1);
  });

  it("reads the session again on Retry and drops the refusal once the host answers", async () => {
    let reachable = false;
    const online = transportFor([at(1, { turnId: "t1", type: "assistantMessage", text: "BACK_ONLINE" })]);
    const transport = (async (request: { op: StructuredChatOp; sessionId?: string; body: unknown }, signal: AbortSignal) => {
      if (request.sessionId === undefined) return { ok: true, data: [SUMMARY] };
      if (!reachable) {
        return {
          ok: false,
          code: "HOST_UNAVAILABLE",
          message: "no route",
          details: { hostId: "host-9", hostLabel: "studio", cause: "unreachable" },
        };
      }
      return online(request as Parameters<StructuredChatTransport>[0], signal);
    }) as unknown as StructuredChatTransport;
    render(<StructuredChatPane transport={transport} sessionId="s1" pollMs={0} />);

    const retry = await screen.findByTestId("chat-host-refusal-retry");
    reachable = true;
    fireEvent.click(retry);
    await waitFor(() => expect(screen.getByText("BACK_ONLINE")).toBeInTheDocument());
    expect(screen.queryByTestId("chat-host-refusal")).toBeNull();
  });

  it("keeps today's rendering for a refusal that names no cause", async () => {
    const transport = (async (request: { op: StructuredChatOp }) => {
      if (request.op === "createSession") {
        return { ok: false, code: "INVALID_REQUEST", message: "no such cwd", details: { hostId: "host-9" } };
      }
      return { ok: true, data: { parts: [], nextSeq: 0 } };
    }) as unknown as StructuredChatTransport;
    render(<StructuredChatPane transport={transport} create={{ provider: "codex", cwd: "/nope" }} pollMs={0} />);
    await waitFor(() => expect(screen.getByText(/no such cwd/)).toBeInTheDocument());
    expect(screen.queryByTestId("chat-host-refusal")).toBeNull();
  });
});
