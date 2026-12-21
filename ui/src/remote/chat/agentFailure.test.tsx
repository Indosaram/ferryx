import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";
import { AGENT_FAILURE_SOURCE, collapseAgentFailures } from "./agentFailure";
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
    expect(notice.querySelector("summary")?.textContent).toContain("The agent couldn't reach its model provider · 12 attempts");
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
    expect(summary).not.toContain("attempts");
    expect(screen.getByText("Recovered and finished.")).toBeInTheDocument();
  });
});
