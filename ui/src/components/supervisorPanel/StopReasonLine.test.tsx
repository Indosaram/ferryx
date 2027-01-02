import { act, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import type {
  GoalBlock,
  UnifiedGoal,
  UnifiedSupervisorClient,
} from "../../lib/unifiedSupervisor";
import { StopReasonLine, useStopReasonActions } from "./StopReasonLine";

const question: GoalBlock = {
  kind: "worker_question",
  releaser: "owner",
  sinceMs: 1,
  detail: "RUN_NEEDS_ANSWER: command:0a1b2c3d4e5f: May this command run?",
  actions: ["answer", "correct"],
};

describe("StopReasonLine", () => {
  it("renders nothing when blocks is missing, empty, or unknown", () => {
    const { container, rerender } = render(<StopReasonLine />);
    expect(container.firstChild).toBeNull();

    rerender(<StopReasonLine blocks={[]} />);
    expect(container.firstChild).toBeNull();

    rerender(
      <StopReasonLine
        blocks={[{ kind: "unrecognized", releaser: "owner", sinceMs: 1, actions: ["approve"] }]}
      />,
    );
    expect(container.firstChild).toBeNull();
  });

  it("renders the stop reason line and only actions with wired handlers", () => {
    const onMapHost = vi.fn();
    const blocks: GoalBlock[] = [
      {
        kind: "host_unreachable",
        releaser: "host",
        sinceMs: 1700000000000,
        actions: ["map_host", "cancel", "not_a_known_action"],
      },
    ];

    render(<StopReasonLine blocks={blocks} handlers={{ map_host: onMapHost }} />);

    expect(screen.getByTestId("stop-reason-line")).toHaveTextContent(
      "stopped because the host is unreachable, waiting for the host",
    );
    const mapButton = screen.getByTestId("stop-reason-action-map_host");
    expect(mapButton).toHaveTextContent("Map host");
    expect(screen.queryByTestId("stop-reason-action-cancel")).toBeNull();

    fireEvent.click(mapButton);
    expect(onMapHost).toHaveBeenCalledTimes(1);
  });

  it("shows the block's detail and cancels only after a confirmation", () => {
    const onCancel = vi.fn();
    render(
      <StopReasonLine
        blocks={[{ kind: "capacity", releaser: "capacity", sinceMs: 1, detail: "USAGE_LIMIT", actions: ["cancel"] }]}
        handlers={{ cancel: onCancel }}
      />,
    );

    expect(screen.getByTestId("stop-reason-line")).toHaveTextContent("USAGE_LIMIT");
    fireEvent.click(screen.getByTestId("stop-reason-action-cancel"));
    expect(onCancel).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Cancel goal" }));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("leaves the typed codes out of the detail", () => {
    render(<StopReasonLine blocks={[question]} />);
    expect(screen.getByText("May this command run?")).toBeInTheDocument();
  });

  it("sends the typed answer with the question's code, and the typed correction", () => {
    const answer = vi.fn();
    const correct = vi.fn();
    render(<StopReasonLine blocks={[question]} handlers={{ answer, correct }} />);

    fireEvent.click(screen.getByTestId("stop-reason-action-answer"));
    fireEvent.change(screen.getByRole("textbox", { name: "Answer" }), { target: { value: " 1 " } });
    fireEvent.click(screen.getByRole("button", { name: "Send answer" }));
    expect(answer).toHaveBeenCalledWith("0a1b2c", "1");
    expect(screen.queryByRole("textbox")).toBeNull();

    fireEvent.click(screen.getByTestId("stop-reason-action-correct"));
    fireEvent.change(screen.getByRole("textbox", { name: "Correct" }), { target: { value: "Use B" } });
    fireEvent.click(screen.getByRole("button", { name: "Send correct" }));
    expect(correct).toHaveBeenCalledWith("Use B");
  });

  it("says where to do what it has no button for", () => {
    const { rerender } = render(<StopReasonLine blocks={[question]} handlers={{}} />);
    expect(screen.getByTestId("stop-reason-line")).toHaveTextContent("answer 0a1b2c 1");
    expect(screen.queryByTestId("stop-reason-action-answer")).toBeNull();

    rerender(
      <StopReasonLine
        blocks={[{ kind: "owner_decision", releaser: "owner", sinceMs: 1, actions: ["map_host"] }]}
        handlers={{}}
      />,
    );
    expect(screen.getByTestId("stop-reason-line")).toHaveTextContent("pair that computer");
    expect(screen.queryByTestId("stop-reason-action-map_host")).toBeNull();
  });

  it("corrects through the goal command and answers through the supervisor chat", async () => {
    const request = vi.fn(async () => ({ kind: "ok", value: {} }));
    const client = { request, refresh: vi.fn() } as unknown as UnifiedSupervisorClient;
    const converse = vi.fn(async () => ({
      ok: true as const,
      reply: { text: "Passed on.", evidence: [] },
    }));
    const goals = [{ goalId: "g1", projectId: "p1", revision: 4 } as UnifiedGoal];
    const { result } = renderHook(() => useStopReasonActions(client, "phone", goals, converse));

    await act(async () => result.current.handlersFor("g1")?.correct?.("Use B"));
    expect(request).toHaveBeenCalledWith(
      expect.objectContaining({
        action: "correct",
        goalId: "g1",
        expectedRevision: 4,
        payload: { text: "Use B" },
      }),
    );

    await act(async () => result.current.handlersFor("g1")?.answer?.("0a1b2c", "1"));
    expect(converse).toHaveBeenCalledWith("answer 0a1b2c 1", []);
    expect(result.current.reply).toBe("Passed on.");
  });
});
