import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useState } from "react";

import type { SupervisorBotSummary } from "../../components/supervisorChat/BotRosterRail";
import { SupervisorChatSurface } from "../../components/supervisorChat/SupervisorChatSurface";
import { createSupervisorChatClient, encodeTurnAttachment } from "../../lib/supervisorChat";
import { createFakeChatTransport } from "../../lib/supervisorChatFake";
import { CHAT_ATTACHMENTS_NOT_QUEUEABLE } from "../../lib/supervisorChatTypes";
import { DRAFT_KEY_PREFIX, loadDraft } from "../chat/composer/draftStorage";
import type { DecisionShelfItem } from "../chat/DockedDecisionShelf";
import { PhoneChatPanel } from "./PhoneChatPanel";

const BOTS: readonly SupervisorBotSummary[] = [
  {
    supervisorId: "bot-alpha",
    name: "Alpha",
    hostLabel: "Mac Studio",
    holder: { machineId: "mach-1", label: "Mac Studio" },
    runningCount: 2,
    waitingCount: 1,
    reachable: true,
  },
  {
    supervisorId: "bot-beta",
    name: "Beta",
    hostLabel: "Linux Box",
    holder: { machineId: "mach-2", label: "Linux Box" },
    runningCount: 0,
    waitingCount: 3,
    reachable: true,
  },
];

function seedTransport(kind: "desktop" | "phone") {
  const transport = createFakeChatTransport({ kind, machineId: "mach-1" });
  transport.state.harnesses = [
    {
      id: "mhc",
      name: "MHC",
      kind: "claude",
      enabled: true,
      available: true,
      defaultModel: "claude-sonnet-4",
      permissionMode: "supervised",
      byok: { envVar: null, configured: false },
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
      stamp: null,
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

  it("executes the 7-step lifecycle on fake transport", async () => {
    const transport = seedTransport(surface === "desktop" ? "desktop" : "phone");
    const client = createSupervisorChatClient(transport);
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

    function Harness({ offline = false, revoked = false }: { offline?: boolean; revoked?: boolean }) {
      const [activeBotId, setActiveBotId] = useState("bot-alpha");
      if (surface === "desktop") {
        return (
          <SupervisorChatSurface
            client={client}
            variant="desktop"
            threadId="thr-1"
            hostId="mach-1"
            offline={offline}
            revoked={revoked}
            bots={BOTS}
            activeBotId={activeBotId}
            onSelectBot={setActiveBotId}
            decisionItems={decisions}
            onStageAttachment={async (file) => {
              const encoded = await encodeTurnAttachment(file);
              const res = await client.stageAttachment({
                name: encoded.name,
                mediaType: file.type || encoded.mime,
                data: encoded.data,
              });
              if (!res.ok) throw new Error(res.error.message);
              return res.value;
            }}
          />
        );
      }
      return (
        <PhoneChatPanel
          chat={{ direct: { client, holderLabel: "Mac Studio" } }}
          variant="phone"
          threadId="thr-1"
          revoked={revoked}
          bots={BOTS}
          activeBotId={activeBotId}
          onSelectBot={setActiveBotId}
          decisionItems={decisions}
        />
      );
    }

    const { rerender } = render(<Harness />);

    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-input")).toBeInTheDocument();
    });

    // 1. Switch bot via roster/switcher (verifying hosting machine + split running vs waiting counts).
    if (surface === "mobile") {
      fireEvent.click(screen.getByTestId("chat-back-to-threads"));
      await waitFor(() => {
        expect(screen.getByTestId("bot-roster-rail")).toBeInTheDocument();
      });
    }
    const items = screen.getAllByTestId("bot-roster-item");
    const alphaRow = items.find((el) => el.getAttribute("data-bot-id") === "bot-alpha")!;
    const betaRow = items.find((el) => el.getAttribute("data-bot-id") === "bot-beta")!;
    expect(alphaRow).toHaveTextContent("Mac Studio");
    expect(alphaRow).toHaveTextContent("2 running");
    expect(alphaRow).toHaveTextContent("1 waiting");
    expect(betaRow).toHaveTextContent("Linux Box");
    expect(betaRow).toHaveTextContent("3 waiting");

    if (surface === "mobile") {
      fireEvent.click(screen.getByTestId("chat-thread-row"));
      await waitFor(() => {
        expect(screen.getByTestId("chat-composer-input")).toBeInTheDocument();
      });
    }

    // 2. Type draft -> switch away & back (draft preserved).
    const input = screen.getByTestId("chat-composer-input") as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: "keep this alpha draft" } });
    expect(input.value).toBe("keep this alpha draft");

    if (surface === "mobile") {
      fireEvent.click(screen.getByTestId("chat-back-to-threads"));
      await waitFor(() => {
        expect(screen.getByTestId("bot-roster-rail")).toBeInTheDocument();
      });
      const mobileItems = screen.getAllByTestId("bot-roster-item");
      fireEvent.click(mobileItems.find((el) => el.getAttribute("data-bot-id") === "bot-beta")!);
      fireEvent.click(mobileItems.find((el) => el.getAttribute("data-bot-id") === "bot-alpha")!);
      fireEvent.click(screen.getByTestId("chat-thread-row"));
      await waitFor(() => {
        expect((screen.getByTestId("chat-composer-input") as HTMLTextAreaElement).value).toBe("keep this alpha draft");
      });
    } else {
      fireEvent.click(betaRow);
      await waitFor(() => {
        expect((screen.getByTestId("chat-composer-input") as HTMLTextAreaElement).value).toBe("");
      });
      fireEvent.click(alphaRow);
      await waitFor(() => {
        expect((screen.getByTestId("chat-composer-input") as HTMLTextAreaElement).value).toBe("keep this alpha draft");
      });
    }

    // 3. Stage attachment (PNG preview chip + offline CHAT_ATTACHMENTS_NOT_QUEUEABLE preserves draft).
    const fileInput = screen.getByTestId("chat-composer-file-input") as HTMLInputElement;
    const pngFile = new File(["PNG"], "shot.png", { type: "image/png" });
    fireEvent.change(fileInput, { target: { files: [pngFile] } });

    await waitFor(() => {
      expect(screen.getByTestId("chat-composer-attachments")).toBeInTheDocument();
    });

    if (surface === "desktop") {
      rerender(<Harness offline />);
      await waitFor(() => {
        expect(screen.getByTestId("chat-send")).not.toBeDisabled();
      });
      fireEvent.click(screen.getByTestId("chat-send"));
      await waitFor(() => {
        expect(screen.getByTestId("chat-attachments-not-queueable")).toHaveTextContent(CHAT_ATTACHMENTS_NOT_QUEUEABLE);
      });
      expect((screen.getByTestId("chat-composer-input") as HTMLTextAreaElement).value).toBe("keep this alpha draft");
      rerender(<Harness offline={false} />);
    }

    // 4. Stream TurnDelta + ActivityState live.
    act(() => {
      transport.emit({
        kind: "activityState",
        threadId: "thr-1",
        turnId: "turn-stream-1",
        state: "working",
        label: "Running tests",
      } as Parameters<typeof transport.emit>[0]);
      transport.emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-stream-1",
        requestId: "req-stream-1",
        seq: 1,
        delta: "Hello live ",
      } as Parameters<typeof transport.emit>[0]);
      transport.emit({
        kind: "turnDelta",
        threadId: "thr-1",
        turnId: "turn-stream-1",
        requestId: "req-stream-1",
        seq: 2,
        delta: "world!",
      } as Parameters<typeof transport.emit>[0]);
    });

    await waitFor(() => {
      expect(screen.getByTestId("chat-streaming-turn")).toBeInTheDocument();
      expect(screen.getByTestId("chat-streaming-markdown")).toHaveTextContent("Hello live world!");
    });

    // 5. Answer sticky DockedDecisionShelf approval / Goal Contract while scrolled.
    expect(screen.getByTestId("chat-decision-dock")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("goal-approve-btn"));
    expect(onApprove).toHaveBeenCalledTimes(1);

    // 6. Trigger Stop -> idempotent cancelTurn.
    const stopBtn = screen.getByTestId("chat-stop");
    fireEvent.click(stopBtn);
    await waitFor(() => {
      const cancelCalls = transport.calls.filter((call) => call.op === "cancelTurn");
      expect(cancelCalls).toHaveLength(1);
    });

    // 7. Revoke access (revokeDrafts) -> drafts wiped immediately.
    const beforeRevokeKeys = Object.keys(window.localStorage).filter((k) => k.startsWith(DRAFT_KEY_PREFIX));
    expect(beforeRevokeKeys.length).toBeGreaterThan(0);

    rerender(<Harness revoked />);

    await waitFor(() => {
      const afterRevokeKeys = Object.keys(window.localStorage).filter((k) => k.startsWith(DRAFT_KEY_PREFIX));
      expect(afterRevokeKeys).toHaveLength(0);
      expect((screen.getByTestId("chat-composer-input") as HTMLTextAreaElement).value).toBe("");
      expect(loadDraft(window.localStorage, { hostId: "mach-1", supervisorId: "bot-alpha", threadId: "thr-1" }).text).toBe("");
    });
  });
});
