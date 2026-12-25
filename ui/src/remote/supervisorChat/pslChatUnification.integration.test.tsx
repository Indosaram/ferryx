import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { SupervisorChatSurface } from "../../components/supervisorChat/SupervisorChatSurface";
import { createSupervisorChatClient } from "../../lib/supervisorChat";
import { createFakeChatTransport } from "../../lib/supervisorChatFake";
import { CHAT_ATTACHMENTS_NOT_QUEUEABLE } from "../../lib/supervisorChatTypes";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { DecisionShelfItem } from "../chat/DockedDecisionShelf";
import { WidePanel } from "../supervisorPanel/WidePanel";
import { chatInputs, fakeMachine } from "./phoneChatTestUtils";
import { PhoneChatPanel } from "./PhoneChatPanel";

function seedTransport(kind: "desktop" | "phone") {
  const transport = createFakeChatTransport({ kind, machineId: "mach-1" });
  transport.state.harnesses = [
    {
      id: "mhc",
      name: "MHC",
      kind: "claude_code",
      command: "claude",
      args: [],
      createdAt: "2026-12-23T00:00:00Z",
      updatedAt: "2026-12-23T00:00:00Z",
      enabled: true,
      available: true,
      defaultModel: "claude-sonnet-4",
      permissionMode: "supervised",
      byok: { provider: null, envVar: null, configured: false },
      models: [{ id: "claude-sonnet-4", name: "Sonnet 4", images: true, efforts: ["low", "medium", "high"] }],
    },
  ];
  transport.state.threads = [
    {
      threadId: "thr-1",
      parentThreadId: null,
      title: "Alpha Thread",
      projectBinding: null,
      workspacePath: null,
      hostId: "mach-1",
      harnessId: "mhc",
      modelOverride: null,
      permissionMode: "supervised",
      status: "active",
      childCount: 0,
      createdAt: "2026-12-23T00:00:00Z",
      updatedAt: "2026-12-23T00:01:00Z",
    },
  ];
  transport.state.turns = [
    {
      turnId: "turn-1",
      threadId: "thr-1",
      role: "user",
      content: "Hello",
      status: "completed",
      error: null,
      stampId: null,
      stamp: null,
      recalledMemoryIds: [],
      durationMs: null,
      createdAt: "2026-12-23T00:00:10Z",
    },
  ];
  return transport;
}

describe.each(["desktop", "mobile"] as const)("PSL chat unification integration (%s)", (surface) => {
  beforeEach(() => {
    window.localStorage.clear();
    if (!URL.createObjectURL) {
      URL.createObjectURL = vi.fn(() => "blob:mock-preview");
    }
    if (!URL.revokeObjectURL) {
      URL.revokeObjectURL = vi.fn();
    }
  });

  it("executes the lifecycle on fake transport", async () => {
    const transport = seedTransport(surface === "desktop" ? "desktop" : "phone");
    const clients = {
      alpha: { ...createSupervisorChatClient(transport), botId: "bot-alpha" },
      beta: { ...createSupervisorChatClient(transport), botId: "bot-beta" },
    };
    const onApprove = vi.fn();

    const decisions: readonly DecisionShelfItem[] = [
      {
        id: "dec-goal-1",
        label: "Goal Contract Approval",
        kind: "goal_contract",
        content: (
          <div data-testid="goal-contract-card">
            <span>Goal Contract Approval</span>
            <button type="button" data-testid="goal-approve-btn" onClick={onApprove}>
              Approve
            </button>
          </div>
        ),
      },
    ];

    // As the hosts do: the surface is keyed by the chosen bot, whose client it is given.
    function Harness({ bot = "alpha", offline = false }: { bot?: "alpha" | "beta"; offline?: boolean }) {
      const client = clients[bot];
      if (surface === "desktop") {
        return (
          <SupervisorChatSurface
            key={bot}
            client={client}
            variant="desktop"
            threadId="thr-1"
            hostId="mach-1"
            offline={offline}
            decisionItems={decisions}
          />
        );
      }
      return (
        <PhoneChatPanel
          key={bot}
          chat={{ direct: { client, holderLabel: "Mac Studio" } }}
          variant="phone"
          threadId="thr-1"
          decisionItems={decisions}
        />
      );
    }

    const { rerender } = render(<Harness />);

    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-input")).toBeInTheDocument();
    });

    // 1. A draft stays with the bot it was typed for.
    const input = screen.getByTestId("chat-composer-input") as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: "keep this alpha draft" } });
    expect(input.value).toBe("keep this alpha draft");
    rerender(<Harness bot="beta" />);
    await waitFor(() => {
      expect((screen.getByTestId("chat-composer-input") as HTMLTextAreaElement).value).toBe("");
    });
    rerender(<Harness bot="alpha" />);
    await waitFor(() => {
      expect((screen.getByTestId("chat-composer-input") as HTMLTextAreaElement).value).toBe("keep this alpha draft");
    });

    // 2. An image goes with the send; offline it is refused and nothing is lost.
    await waitFor(() => expect(screen.getByTestId("chat-attach")).toBeEnabled());
    fireEvent.change(screen.getByTestId("chat-composer-file-input"), {
      target: { files: [new File(["PNG"], "shot.png", { type: "image/png" })] },
    });
    await screen.findByTestId("chat-composer-attachment");
    if (surface === "desktop") {
      rerender(<Harness offline />);
      fireEvent.click(screen.getByTestId("chat-send"));
      expect(await screen.findByTestId("chat-send-error")).toHaveTextContent(CHAT_ATTACHMENTS_NOT_QUEUEABLE);
      expect((screen.getByTestId("chat-composer-input") as HTMLTextAreaElement).value).toBe("keep this alpha draft");
      rerender(<Harness offline={false} />);
    }
    fireEvent.click(screen.getByTestId("chat-send"));
    await waitFor(() => {
      const sent = transport.calls.filter((call) => call.op === "sendTurn");
      expect(sent).toHaveLength(1);
      expect(sent[0]).toMatchObject({ input: { attachments: [{ name: "shot.png", mime: "image/png", data: btoa("PNG") }] } });
    });
    await waitFor(() => expect(screen.queryByTestId("chat-composer-attachment")).toBeNull());

    // 3. Stream TurnDelta + activityChanged live.
    act(() => {
      transport.emit({
        kind: "activityChanged",
        threadId: "thr-1",
        turnId: "turn-stream-1",
        state: "running_tool",
        label: "Running tests",
      });
      transport.emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-stream-1",
        requestId: "req-stream-1",
        seq: 1,
        delta: "Hello live ",
      });
      transport.emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-stream-1",
        requestId: "req-stream-1",
        seq: 2,
        delta: "world!",
      });
    });

    await waitFor(() => {
      const streaming = screen.getByTestId("chat-streaming-turn");
      expect(streaming).toHaveAttribute("data-message-role", "assistant");
      expect(streaming).toHaveAttribute("data-status", "running");
      expect(within(streaming).getByTestId("assistant-message-body")).toHaveTextContent("Hello live world!");
    });

    // 4. Answer sticky DockedDecisionShelf approval / Goal Contract while scrolled.
    expect(screen.getByTestId("chat-decision-dock")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("goal-approve-btn"));
    expect(onApprove).toHaveBeenCalledTimes(1);

    // 5. Trigger Stop -> idempotent cancelTurn.
    const stopBtn = screen.getByTestId("chat-stop");
    fireEvent.click(stopBtn);
    await waitFor(() => {
      const cancelCalls = transport.calls.filter((call) => call.op === "cancelTurn");
      expect(cancelCalls).toHaveLength(1);
    });
  });
});

// RemoteApp keys the panel by the bot and the computer that serves it.
it("keeps the message being written when a routed bot moves to another computer", async () => {
  window.localStorage.clear();
  const machines = [fakeMachine("mach-a", "Studio", {}), fakeMachine("mach-b", "Laptop", {})];
  const panel = (holder: string) => (
    <WidePanel
      key={"work@" + holder}
      state={{ kind: "ready", snapshot: { ...panelSnapshotFixture, decisions: [], handling: [] } }}
      now={0}
      actions={{} as PanelActions}
      chat={{ ...chatInputs(machines, holder), botId: "work" }}
    />
  );
  const view = render(panel("mach-a"));
  const input = await screen.findByTestId("chat-composer-input");
  fireEvent.change(input, { target: { value: "half a message" } });
  fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [new File(["png"], "shot.png", { type: "image/png" })] } });
  await screen.findByTestId("chat-composer-attachment");

  view.rerender(panel("mach-b"));

  expect(screen.getByTestId("chat-composer-input")).not.toBe(input);
  expect(screen.getByTestId("chat-composer-input")).toHaveValue("half a message");
  expect(screen.getByTestId("chat-composer-attachment")).toHaveTextContent("shot.png");
});
