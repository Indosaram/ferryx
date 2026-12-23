import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";
import { AGENT_FAILURE_SOURCE, collapseAgentFailures, collapseAgentFailureTurns } from "./agentFailure";
import { MobileChatMessage } from "./MobileChatMessage";
import type { ReferencePart } from "./referenceTypes";

const TRANSPORT =
  "Error: transport error: error sending request for url (http://100.91.254.71:18801/v1/chat/completions): client client error (Connect): tcp connect error: Connection refused (os error 61)";

describe("agent failure notices", () => {
  afterEach(cleanup);

  it("collapses 12 consecutive transport failures into one notice with an attempt count", () => {
    const parts: ReferencePart[] = Array.from({ length: 12 }, () => ({ kind: "text", text: TRANSPORT }));
    const collapsed = collapseAgentFailures(parts);
    expect(collapsed).toEqual([{ kind: "notice", text: TRANSPORT, source: AGENT_FAILURE_SOURCE, attempts: 12 }]);

    const { container } = render(<MobileChatMessage id="fail" role="assistant" content="" referenceParts={collapsed} />);
    const notice = screen.getByTestId("reference-agent-failure");
    expect(notice.querySelector("summary")?.textContent).toContain("The agent couldn't reach its model provider · 12 times");
    expect(notice.querySelector("summary")?.textContent).toContain("Details");
    expect(notice.querySelector("pre")?.textContent).toBe(TRANSPORT);
    expect(container.querySelectorAll("a")).toHaveLength(0);
    expect(container.textContent?.split("tcp connect error")).toHaveLength(2);
  });

  it("keeps an assistant reply that merely mentions errors as a reply", () => {
    const parts: ReferencePart[] = [{ kind: "text", text: "Error handling is fine here." }];
    expect(collapseAgentFailures(parts)).toBe(parts);
    expect(collapseAgentFailures([{ kind: "text", text: "Error: the build failed because a test is red." }])).toEqual([
      { kind: "text", text: "Error: the build failed because a test is red." },
    ]);

    render(<MobileChatMessage id="reply" role="assistant" content="Error handling is fine here." referenceParts={parts} />);
    expect(screen.getByText("Error handling is fine here.")).toBeInTheDocument();
    expect(screen.queryByTestId("reference-agent-failure")).toBeNull();
  });

  it("counts failures separated only by folded work as one run, where the last one was", () => {
    const error: ReferencePart = { kind: "text", text: "Error: 429: slow down" };
    const work: ReferencePart = { kind: "thinking", text: "Trying again" };
    const collapsed = collapseAgentFailures([error, work, error, work, { kind: "text", text: "Done." }, error]);
    expect(collapsed).toEqual([
      work,
      { kind: "notice", text: "Error: 429: slow down", source: AGENT_FAILURE_SOURCE, attempts: 2 },
      work,
      { kind: "text", text: "Done." },
      { kind: "notice", text: "Error: 429: slow down", source: AGENT_FAILURE_SOURCE, attempts: 1 },
    ]);
  });

  it("labels a single non-transport failure without a count and keeps the reply after it", () => {
    const failure = 'Error: 529 {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}';
    const collapsed = collapseAgentFailures([
      { kind: "text", text: failure },
      { kind: "text", text: "Recovered and finished.", phase: "finalAnswer" },
    ]);
    expect(collapsed).toEqual([
      { kind: "notice", text: failure, source: AGENT_FAILURE_SOURCE, attempts: 1 },
      { kind: "text", text: "Recovered and finished.", phase: "finalAnswer" },
    ]);

    render(<MobileChatMessage id="one" role="assistant" content="" referenceParts={collapsed} />);
    const summary = screen.getByTestId("reference-agent-failure").querySelector("summary")?.textContent ?? "";
    expect(summary).toContain("The agent hit an error");
    expect(summary).not.toContain("times");
    expect(screen.getByText("Recovered and finished.")).toBeInTheDocument();
  });
});

describe("collapseAgentFailureTurns", () => {
  it("draws retries recorded as separate turns as one notice and leaves other turns alone", () => {
    const failed = (id: string, text: string) => ({ id, role: "assistant", referenceParts: collapseAgentFailures([{ kind: "text" as const, text }]) });
    const reply = { id: "r", role: "assistant", referenceParts: [{ kind: "text" as const, text: "Done." }] };
    const out = collapseAgentFailureTurns([failed("a", "Error: 429: slow down"), failed("b", "Error: 429: slow down"), failed("c", "Error: 529 busy"), reply, failed("d", "Error: 429: slow down")]);
    expect(out.map((turn) => turn.id)).toEqual(["a", "r", "d"]);
    expect(out[0].referenceParts).toEqual([expect.objectContaining({ source: AGENT_FAILURE_SOURCE, attempts: 3, text: "Error: 429: slow down\n\nError: 529 busy" })]);
    expect(out[1]).toBe(reply);
  });

  it("keeps the work of failed turns above their one notice", () => {
    const failed = (id: string) => ({
      id,
      role: "assistant",
      referenceParts: collapseAgentFailures([
        { kind: "thinking" as const, text: `plan ${id}` },
        { kind: "text" as const, text: "Error: 429: slow down" },
      ]),
    });
    const out = collapseAgentFailureTurns([failed("a"), failed("b")]);
    expect(out.map((turn) => turn.id)).toEqual(["a"]);
    expect(out[0].referenceParts).toEqual([
      { kind: "thinking", text: "plan a" },
      { kind: "thinking", text: "plan b" },
      expect.objectContaining({ source: AGENT_FAILURE_SOURCE, attempts: 2, text: "Error: 429: slow down" }),
    ]);
  });
});
