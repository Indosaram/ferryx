import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { ChatDensityProvider } from "./ChatDensityContext";
import { ReferencePartList } from "./MobileChatComponents";
import { MobileChatMessage } from "./MobileChatMessage";
import {
  latestReferenceTokenUsage,
  referencePartKey,
  referenceWorkGroupKey,
  type ReferenceWorkMember,
} from "./referenceWorkGroup";
import type { ReferencePart, ReferencePayloadRef, ReferenceTaskResult } from "./referenceTypes";

afterEach(cleanup);

function tool(overrides: Partial<Extract<ReferencePart, { kind: "tool" }>> = {}): Extract<ReferencePart, { kind: "tool" }> {
  return {
    kind: "tool",
    name: "read",
    summary: "Read src/app.ts",
    input: "src/app.ts",
    output: "file body",
    ...overrides,
  };
}

function task(overrides: Partial<ReferenceTaskResult> = {}): ReferenceTaskResult {
  return {
    id: "t1",
    title: "Explore the repository",
    status: "completed",
    result: "The parser lives in src-tauri.",
    ...overrides,
  };
}

function payload(overrides: Partial<ReferencePayloadRef> = {}): ReferencePayloadRef {
  return { ref: "payload-1", byteLength: 12, digest: "abc", truncated: false, ...overrides };
}

describe("work group keys", () => {
  it("keys a group by the first part id and falls back to index only when that id is absent", () => {
    const withIds: ReferenceWorkMember[] = [
      { part: tool({ id: "tool-a" }), index: 4 },
      { part: tool({ id: "tool-b" }), index: 5 },
    ];
    expect(referenceWorkGroupKey(withIds)).toBe("group:tool-a");
    expect(referencePartKey(withIds[1].part, 9)).toBe("part:tool-b");

    const rev2: ReferenceWorkMember[] = [
      { part: tool(), index: 2 },
      { part: tool(), index: 3 },
    ];
    expect(referenceWorkGroupKey(rev2)).toBe("group-index:2");
    expect(referencePartKey(rev2[0].part, 2)).toBe("index:2");
  });

  it("keeps group and part keys across append, replacement, and a window slide", () => {
    const first = tool({ id: "tool-a", status: "completed", output: "one" });
    const second = tool({ id: "tool-b", status: "completed", summary: "Read src/b.ts", output: "two" });
    const { rerender } = render(<ReferencePartList parts={[first, second]} />);

    expect(screen.getByTestId("reference-work-group")).toHaveAttribute("data-group-key", "group:tool-a");
    fireEvent.click(screen.getByTestId("reference-work-group-toggle"));
    expect(screen.getByTestId("reference-work-group-toggle")).toHaveAttribute("aria-expanded", "true");
    const rows = screen.getAllByTestId("work-row");
    fireEvent.click(rows[0]);
    expect(screen.getByTestId("reference-tool-output")).toHaveTextContent("one");

    rerender(
      <ReferencePartList
        parts={[
          { kind: "text", text: "slid in", id: "text-0" },
          tool({ id: "tool-a", status: "completed", output: "replaced" }),
          second,
          tool({ id: "tool-c", status: "completed", summary: "Read src/c.ts" }),
        ]}
      />,
    );

    expect(screen.getByTestId("reference-work-group")).toHaveAttribute("data-group-key", "group:tool-a");
    expect(screen.getByTestId("reference-work-group-toggle")).toHaveAttribute("aria-expanded", "true");
    expect(screen.getAllByTestId("reference-tool-part")[0]).toHaveAttribute("data-part-key", "part:tool-a");
    expect(screen.getAllByTestId("reference-tool-part")[1]).toHaveAttribute("data-part-key", "part:tool-b");
    expect(screen.getByTestId("reference-tool-output")).toHaveTextContent("replaced");
    expect(screen.getAllByTestId("reference-tool-part")).toHaveLength(3);
  });

  it("keeps a collapsed group collapsed, and its header height class, when a completed tool is appended", () => {
    const { rerender } = render(
      <ReferencePartList parts={[tool({ id: "tool-a", status: "completed" })]} />,
    );
    const toggle = screen.getByTestId("reference-work-group-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle.className).toContain("min-h-11");
    expect(screen.getByTestId("reference-work-group-body")).toHaveAttribute("hidden");

    rerender(
      <ReferencePartList
        parts={[
          tool({ id: "tool-a", status: "completed" }),
          tool({ id: "tool-b", status: "completed", summary: "Read src/b.ts" }),
        ]}
      />,
    );

    expect(screen.getByTestId("reference-work-group")).toHaveAttribute("data-group-key", "group:tool-a");
    expect(screen.getByTestId("reference-work-group-toggle")).toHaveAttribute("aria-expanded", "false");
    expect(screen.getByTestId("reference-work-group-body")).toHaveAttribute("hidden");
    expect(screen.getByTestId("reference-work-group-toggle")).toHaveTextContent("2 tools");
  });
});

describe("work group expand state", () => {
  it("starts running groups expanded and completed groups collapsed", () => {
    const { rerender } = render(
      <ReferencePartList parts={[tool({ id: "run", status: "running", summary: "Reading" })]} />,
    );
    expect(screen.getByTestId("reference-work-group-toggle")).toHaveAttribute("aria-expanded", "true");

    rerender(<ReferencePartList parts={[tool({ id: "done", status: "completed" })]} />);
    expect(screen.getByTestId("reference-work-group-toggle")).toHaveAttribute("aria-expanded", "false");
  });

  it("expands a completed group when a later part is running, and does not collapse it when that part completes", () => {
    const { rerender } = render(
      <ReferencePartList parts={[tool({ id: "tool-a", status: "completed" })]} />,
    );
    expect(screen.getByTestId("reference-work-group-toggle")).toHaveAttribute("aria-expanded", "false");

    rerender(
      <ReferencePartList
        parts={[
          tool({ id: "tool-a", status: "completed" }),
          tool({ id: "tool-b", status: "running", summary: "Still reading" }),
        ]}
      />,
    );
    expect(screen.getByTestId("reference-work-group-toggle")).toHaveAttribute("aria-expanded", "true");

    rerender(
      <ReferencePartList
        parts={[
          tool({ id: "tool-a", status: "completed" }),
          tool({ id: "tool-b", status: "completed", summary: "Still reading" }),
        ]}
      />,
    );
    expect(screen.getByTestId("reference-work-group-toggle")).toHaveAttribute("aria-expanded", "true");
  });
});

describe("work status badges", () => {
  it("shows a badge only for a status the part recorded", () => {
    render(
      <ReferencePartList
        parts={[
          tool({ id: "a", status: "running", summary: "running tool" }),
          tool({ id: "b", status: "failed", summary: "failed tool", error: true }),
          tool({ id: "c", status: "unverifiable", summary: "unverifiable tool" }),
          tool({ id: "d", summary: "no status", error: true }),
        ]}
      />,
    );

    const badges = screen.getAllByTestId("reference-status-badge");
    expect(badges.map((badge) => badge.getAttribute("data-status"))).toEqual([
      "running",
      "failed",
      "unverifiable",
    ]);
    const plain = screen.getByText("no status").closest("[data-testid='reference-tool-part']");
    expect(plain?.querySelector("[data-testid='reference-status-badge']")).toBeNull();
    expect(plain).toHaveTextContent("failed");
  });

  it("shows cancelled and completed from the task record, not from a guess", () => {
    render(
      <ReferencePartList
        parts={[
          {
            kind: "taskResult",
            id: "tasks",
            tasks: [
              task({ id: "c", status: "cancelled", title: "stopped" }),
              task({ id: "u", status: "unverifiable", title: "unknown" }),
            ],
          },
        ]}
      />,
    );
    const badges = screen.getAllByTestId("reference-status-badge");
    expect(badges.map((badge) => badge.getAttribute("data-status"))).toEqual(["cancelled", "unverifiable"]);
    expect(screen.getByText("stopped").parentElement).toHaveTextContent("cancelled");
  });
});

describe("turn usage", () => {
  it("shows model and recorded token counts, and nothing when they are absent", () => {
    const { rerender } = render(
      <MobileChatMessage
        id="usage"
        role="assistant"
        content=""
        referenceMeta={{ provider: "claude", model: "opus", usage: { inputTokens: 3, cacheReadTokens: 1 } }}
        referenceParts={[{ kind: "text", text: "Answer." }]}
      />,
    );
    expect(screen.getByTestId("reference-turn-usage")).toHaveTextContent("opus · 3 in · 1 cache read");
    expect(screen.getByTestId("reference-turn-usage")).not.toHaveTextContent("out");

    rerender(
      <MobileChatMessage
        id="usage"
        role="assistant"
        content=""
        referenceMeta={{ provider: "claude" }}
        referenceParts={[{ kind: "text", text: "Answer." }]}
      />,
    );
    expect(screen.queryByTestId("reference-turn-usage")).not.toBeInTheDocument();

    rerender(
      <MobileChatMessage id="usage" role="assistant" content="" referenceParts={[{ kind: "text", text: "Answer." }]} />,
    );
    expect(screen.queryByTestId("reference-turn-usage")).not.toBeInTheDocument();
  });

  it("shows nothing for a CLI-written turn with a placeholder model and zero usage", () => {
    render(
      <MobileChatMessage
        id="synthetic"
        role="assistant"
        content=""
        referenceMeta={{
          provider: "claude",
          model: "<synthetic>",
          usage: { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0 },
        }}
        referenceParts={[{ kind: "text", text: "You've hit your weekly limit" }]}
      />,
    );
    expect(screen.queryByTestId("reference-turn-usage")).not.toBeInTheDocument();
  });
});

describe("payload details", () => {
  it("offers load details for a tool output payload and leaves the rev2 whole-output control alone", () => {
    const onLoadPayload = vi.fn();
    const onRequestWholeOutput = vi.fn();
    render(
      <ReferencePartList
        parts={[
          tool({
            id: "out",
            status: "completed",
            output: "head",
            outputRef: "rev2-ref",
            outputSize: 40,
            outputPayload: payload({ ref: "out-9", byteLength: 40 }),
          }),
        ]}
        context={{ onLoadPayload, onRequestWholeOutput }}
      />,
    );
    fireEvent.click(screen.getByTestId("reference-work-group-toggle"));
    fireEvent.click(screen.getByTestId("work-row"));
    fireEvent.click(screen.getByTestId("reference-load-payload"));
    expect(onLoadPayload).toHaveBeenCalledWith(payload({ ref: "out-9", byteLength: 40 }));
    fireEvent.click(screen.getByTestId("reference-tool-whole-output"));
    expect(onRequestWholeOutput).toHaveBeenCalledWith("rev2-ref");
  });
});

describe("subagent nesting", () => {
  it("nests a task under its parent call id and leaves an unknown parent in the task block", () => {
    render(
      <ReferencePartList
        parts={[
          tool({ id: "parent", name: "task", summary: "Explore", callId: "call-1", status: "completed", output: "" }),
          {
            kind: "taskResult",
            id: "results",
            tasks: [
              task({ id: "child", title: "child agent", result: "found it", parentCallId: "call-1" }),
              task({ id: "orphan", title: "orphan agent", status: "failed", result: "no parent", parentCallId: "missing" }),
            ],
          },
        ]}
      />,
    );

    const nested = screen.getByTestId("reference-nested-tasks");
    expect(nested).toHaveTextContent("found it");
    expect(nested.compareDocumentPosition(screen.getByTestId("reference-tool-part")) & Node.DOCUMENT_POSITION_PRECEDING).toBeTruthy();
    expect(screen.getByTestId("reference-task-results")).toHaveTextContent("no parent");
    expect(screen.getByTestId("reference-task-results")).not.toHaveTextContent("found it");
  });

  it("does not nest a task that has no parent call id under a neighboring tool", () => {
    render(
      <ReferencePartList
        parts={[
          tool({ id: "tool-a", callId: "call-1", status: "completed" }),
          { kind: "taskResult", id: "results", tasks: [task({ title: "standalone" })] },
        ]}
      />,
    );
    expect(screen.queryByTestId("reference-nested-tasks")).not.toBeInTheDocument();
    expect(screen.getByTestId("reference-task-results")).toHaveTextContent("standalone");
  });
});

describe("rev2 reference page", () => {
  it("renders a page with no ids or meta as today", () => {
    render(
      <MobileChatMessage
        id="rev2"
        role="assistant"
        content=""
        referenceParts={[
          { kind: "text", text: "Here is the answer." },
          tool(),
          { kind: "taskResult", tasks: [task()] },
        ]}
      />,
    );

    expect(screen.queryByTestId("reference-work-group")).not.toBeInTheDocument();
    expect(screen.queryByTestId("reference-turn-usage")).not.toBeInTheDocument();
    expect(screen.queryByTestId("reference-load-payload")).not.toBeInTheDocument();
    const row = screen.getByTestId("reference-tool-part");
    expect(row.querySelector("[data-testid='reference-status-badge']")).toBeNull();
    expect(row).toHaveTextContent("Read src/app.ts");
    expect(screen.getByTestId("reference-task-results")).toHaveTextContent("Background task ended");
    expect(screen.getByText("Here is the answer.")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("work-row"));
    expect(screen.getByTestId("reference-tool-output")).toHaveTextContent("file body");
  });
});

describe("desktop flat work log and token summary", () => {
  it("renders a flat indented work log on desktop and keeps bordered cards and 44px rows on mobile", () => {
    const parts: ReferencePart[] = [
      tool({ id: "tool-1", status: "completed" }),
      { kind: "taskResult", id: "tasks-1", tasks: [task({ id: "task-1", status: "completed" })] },
    ];

    render(
      <ChatDensityProvider value="desktop">
        <ReferencePartList parts={parts} />
      </ChatDensityProvider>,
    );

    const toggle = screen.getByTestId("reference-work-group-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).toHaveClass("min-h-6", "text-sm", "leading-relaxed");
    expect(screen.getByTestId("reference-work-group-body")).toHaveClass("pl-4", "gap-0.5");
    fireEvent.click(toggle);
    const taskDetails = screen.getByTestId("reference-task-result");
    expect(taskDetails).not.toHaveClass("border");
    expect(taskDetails).not.toHaveClass("bg-chat-surface");
    cleanup();

    render(<ReferencePartList parts={parts} />);
    const mobileToggle = screen.getByTestId("reference-work-group-toggle");
    expect(mobileToggle).toHaveClass("min-h-11", "text-sm");
    expect(screen.getByTestId("reference-work-group-body")).toHaveClass("gap-1");
    expect(screen.getByTestId("reference-work-group-body")).not.toHaveClass("pl-4");
    fireEvent.click(mobileToggle);
    expect(screen.getByTestId("reference-task-result")).toHaveClass("border", "bg-chat-surface");
  });

  it("summarizes recorded token usage without guessing a context window", () => {
    expect(
      latestReferenceTokenUsage([
        { referenceMeta: { provider: "claude", model: "opus", usage: { inputTokens: 0, outputTokens: 0 } } },
        { referenceMeta: { provider: "claude", model: "opus" } },
      ]),
    ).toBeNull();

    expect(
      latestReferenceTokenUsage([
        { referenceMeta: { provider: "claude", model: "opus", usage: { inputTokens: 500, outputTokens: 100 } } },
        {
          referenceMeta: {
            provider: "claude",
            model: "opus",
            usage: { inputTokens: 1000, outputTokens: 250, cacheReadTokens: 2000 },
          },
        },
        { referenceMeta: null },
      ]),
    ).toEqual({
      totalTokens: 3250,
      compactLabel: "3.3k tok",
      detailLabel: "opus · 1000 in · 250 out · 2000 cache read",
    });
  });

  it("does not count Codex cached input twice", () => {
    expect(
      latestReferenceTokenUsage([
        {
          referenceMeta: {
            provider: "codex",
            model: "gpt",
            usage: { inputTokens: 100_000, outputTokens: 1_000, cacheReadTokens: 90_000 },
          },
        },
      ]),
    ).toEqual({
      totalTokens: 101_000,
      compactLabel: "101k tok",
      detailLabel: "gpt · 100000 in · 1000 out · 90000 cache read",
    });
  });
});

