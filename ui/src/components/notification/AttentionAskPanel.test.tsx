import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { AgentHistoryEntry, AgentHistoryMessage, AgentHistoryPage } from "../../lib/agentHistory";
import { AGENT_HISTORY_PROVIDERS } from "../../lib/agentHistory";
import {
  AttentionAskPanel,
  PromptActionControls,
  collectAskEvidence,
  isWithinRange,
  type AttentionAskServices,
} from "./AttentionAskPanel";

afterEach(cleanup);

const NOW = 1_800_000_000_000;

function entry(overrides: Partial<AgentHistoryEntry> & Pick<AgentHistoryEntry, "entryKey">): AgentHistoryEntry {
  return {
    provider: "claude",
    providerSession: { key: "session_id", id: `session-${overrides.entryKey}`, transcriptPath: null },
    cwd: "/repo",
    version: null,
    parentId: null,
    modifiedMs: NOW - 60_000,
    ...overrides,
  };
}

function message(text: string): AgentHistoryMessage {
  return { ordinal: 1, role: "user", text, id: "m-1", parentId: null };
}

function services(overrides: Partial<AttentionAskServices> = {}): AttentionAskServices {
  return {
    search: vi.fn(async () => ({ items: [], nextCursor: null, partial: false, warnings: [] })),
    read: vi.fn(async () => ({ items: [], nextCursor: null, partial: false, warnings: [] })),
    ...overrides,
  };
}

describe("isWithinRange", () => {
  it("keeps everything for the all range", () => {
    expect(isWithinRange(entry({ entryKey: "a", modifiedMs: 1 }), { id: "all", label: "All", ms: null }, NOW)).toBe(true);
  });

  it("drops entries older than the range", () => {
    const threeHours = { id: "3h", label: "3h", ms: 3 * 60 * 60 * 1000 };
    expect(isWithinRange(entry({ entryKey: "a", modifiedMs: NOW - 60_000 }), threeHours, NOW)).toBe(true);
    expect(isWithinRange(entry({ entryKey: "b", modifiedMs: NOW - 4 * 60 * 60 * 1000 }), threeHours, NOW)).toBe(false);
  });

  it("keeps an entry whose age is unknown rather than hiding it", () => {
    expect(isWithinRange(entry({ entryKey: "a", modifiedMs: null }), { id: "15m", label: "15m", ms: 900_000 }, NOW)).toBe(true);
  });
});

describe("collectAskEvidence", () => {
  const threeHours = { id: "3h", label: "3h", ms: 3 * 60 * 60 * 1000 };

  it("queries every provider with a readable store and keeps only in-range entries", async () => {
    const search = vi.fn(async (request: { provider: string }) => ({
      items: [
        entry({ entryKey: `${request.provider}-recent`, provider: request.provider as "claude", modifiedMs: NOW - 1000 }),
        entry({ entryKey: `${request.provider}-stale`, provider: request.provider as "claude", modifiedMs: NOW - 9 * 60 * 60 * 1000 }),
      ],
      nextCursor: null,
      partial: false,
      warnings: [],
    }));
    const read = vi.fn(async (request: { entryKey: string }) => ({
      items: [message(`about ${request.entryKey}`)],
      nextCursor: null,
      partial: false,
      warnings: [],
    }));

    const result = await collectAskEvidence("about", threeHours, services({ search, read }), NOW);

    expect(search).toHaveBeenCalledTimes(AGENT_HISTORY_PROVIDERS.length);
    expect(search.mock.calls.map(([request]) => request.provider)).toEqual([...AGENT_HISTORY_PROVIDERS]);
    expect(result.scanned).toBe(AGENT_HISTORY_PROVIDERS.length);
    expect(result.evidence.every((item) => item.entry.entryKey.endsWith("-recent"))).toBe(true);
  });

  it("keeps scanning when one provider store cannot be searched", async () => {
    const search = vi.fn(async (request: { provider: string }) => {
      if (request.provider === "cursor") throw new Error("store unreadable");
      return {
        items: request.provider === "claude" ? [entry({ entryKey: "survivor" })] : [],
        nextCursor: null,
        partial: false,
        warnings: [],
      };
    });
    const read = vi.fn(async () => ({ items: [message("we discussed the router")], nextCursor: null, partial: false, warnings: [] }));

    const result = await collectAskEvidence("router", threeHours, services({ search, read }), NOW);

    expect(result.evidence.map((item) => item.entry.entryKey)).toEqual(["survivor"]);
    expect(result.warnings).toContain("SEARCH_FAILED:cursor");
    expect(result.partial).toBe(true);
  });

  it("reports a repeated warning only once", async () => {
    const search = vi.fn(async () => ({ items: [], nextCursor: null, partial: true, warnings: ["ROOT_UNAVAILABLE"] }));
    const result = await collectAskEvidence("anything", threeHours, services({ search }), NOW);

    expect(result.warnings).toEqual(["ROOT_UNAVAILABLE"]);
  });

  it("keeps an entry only when a message actually matches the question", async () => {
    const search = vi.fn(async (request: { provider: string }) => ({
      items:
        request.provider === "claude"
          ? [entry({ entryKey: "match" }), entry({ entryKey: "nomatch" })]
          : [],
      nextCursor: null,
      partial: false,
      warnings: [],
    }));
    const read = vi.fn(async (request: { entryKey: string }) => ({
      items: [message(request.entryKey === "match" ? "we discussed the router" : "unrelated chatter")],
      nextCursor: null,
      partial: false,
      warnings: [],
    }));

    const result = await collectAskEvidence("router", threeHours, services({ search, read }), NOW);

    expect(result.evidence).toHaveLength(1);
    expect(result.evidence[0].entry.entryKey).toBe("match");
    expect(result.evidence[0].snippets).toEqual(["we discussed the router"]);
  });

  it("reports partial coverage instead of claiming a complete scan", async () => {
    const search = vi.fn(async () => ({ items: [], nextCursor: null, partial: true, warnings: ["SCAN_LIMIT"] }));
    const result = await collectAskEvidence("anything", threeHours, services({ search }), NOW);

    expect(result.partial).toBe(true);
    expect(result.warnings).toContain("SCAN_LIMIT");
  });
});

describe("AttentionAskPanel", () => {
  it("defaults to the three hour range with English labels", () => {
    render(<AttentionAskPanel services={services()} />);

    expect(screen.getByTestId("ask-range-3h").getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByTestId("ask-range-3h").textContent).toBe("3h");
    expect(screen.getByTestId("ask-range-15m").getAttribute("aria-pressed")).toBe("false");
    expect(screen.getByTestId("ask-range-all").textContent).toBe("All");
    expect(screen.getByPlaceholderText("What are you looking for?")).toBeTruthy();
    expect(screen.getByText(/Pick a time range and ask a question/)).toBeTruthy();
  });

  it("says there is no evidence when nothing matches in range", async () => {
    render(<AttentionAskPanel services={services()} />);

    await act(async () => {
      fireEvent.change(screen.getByLabelText("Ask past conversations"), { target: { value: "router config" } });
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Ask" }));
    });

    expect(screen.getByRole("status").textContent).toContain("nothing to base an answer on");
    expect(screen.getByRole("status").textContent).toContain("in the last 3h");
    expect(screen.getByRole("status").textContent).toContain("router config");

    await act(async () => {
      fireEvent.click(screen.getByTestId("ask-range-all"));
    });
    expect(screen.getByRole("status").textContent).toContain("across all conversations");
  });

  it("renders matched snippets, summary metadata, and warnings in English", async () => {
    const search = vi.fn(async (request: { provider: string }) => ({
      items: request.provider === "claude" ? [entry({ entryKey: "hit", modifiedMs: null })] : [],
      nextCursor: null,
      partial: request.provider === "claude",
      warnings: request.provider === "claude" ? ["SCAN_LIMIT"] : [],
    }));
    const read = vi.fn(async () => ({
      items: [message("router settings were updated here")],
      nextCursor: null,
      partial: false,
      warnings: [],
    }));

    render(<AttentionAskPanel services={services({ search, read })} />);

    await act(async () => {
      fireEvent.change(screen.getByLabelText("Ask past conversations"), { target: { value: "router" } });
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Ask" }));
    });

    expect(screen.getByTestId("ask-evidence-hit")).toBeTruthy();
    expect(screen.getByText("router settings were updated here")).toBeTruthy();
    expect(screen.getByText("Last 3h · 1 match from 1 conversation · Partial search")).toBeTruthy();
    expect(screen.getByText("No time information")).toBeTruthy();
    expect(screen.getByText("1 warning")).toBeTruthy();
  });

  it("surfaces a search failure instead of showing an empty answer", async () => {
    const search = vi.fn(async () => {
      throw new Error("history unavailable");
    });

    render(<AttentionAskPanel services={services({ search })} />);

    await act(async () => {
      fireEvent.change(screen.getByLabelText("Ask past conversations"), { target: { value: "anything" } });
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Ask" }));
    });

    expect(screen.getByRole("alert").textContent).toContain("history unavailable");
  });

  it("does not query for an empty question", async () => {
    const search = vi.fn(async (): Promise<AgentHistoryPage<AgentHistoryEntry>> => ({ items: [], nextCursor: null, partial: false, warnings: [] }));

    render(<AttentionAskPanel services={services({ search })} />);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Ask" }));
    });

    expect(search).not.toHaveBeenCalled();
  });
});

describe("PromptActionControls", () => {
  it("dispatches approve and deny for ToolApproval and PermissionOverlay", async () => {
    const onRespond = vi.fn(async () => ({ ok: true as const }));
    render(
      <PromptActionControls
        action={{ type: "toolApproval", toolName: "bash", summary: "run suite" }}
        episodeId="ep-1"
        sessionId="s-1"
        onRespond={onRespond}
      />,
    );

    expect(screen.getByText("bash")).toBeTruthy();
    expect(screen.getByText("run suite")).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Approve" }));
    });
    expect(onRespond).toHaveBeenCalledWith(
      { episodeId: "ep-1", actionChoice: "approve" },
      { sessionId: "s-1" },
    );
    expect(screen.getByTestId("prompt-action-resolved").textContent).toContain("approve");
  });

  it("renders inline choice chips for AskOverlay", async () => {
    const onRespond = vi.fn(async () => ({ ok: true as const }));
    render(
      <PromptActionControls
        action={{ type: "askOverlay", question: "Pick target?", options: ["staging", "prod"] }}
        episodeId="ep-2"
        sessionId="s-2"
        onRespond={onRespond}
      />,
    );

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "staging" }));
    });
    expect(onRespond).toHaveBeenCalledWith(
      { episodeId: "ep-2", actionChoice: "staging" },
      { sessionId: "s-2" },
    );
  });

  it("triggers review jump callback for PlanReview", async () => {
    const onRespond = vi.fn(async () => ({ ok: true as const }));
    const onReviewPlan = vi.fn();
    render(
      <PromptActionControls
        action={{ type: "planReview", planTitle: "Tern Upgrades" }}
        episodeId="ep-3"
        sessionId="s-3"
        onRespond={onRespond}
        onReviewPlan={onReviewPlan}
      />,
    );

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Review plan" }));
    });
    expect(onReviewPlan).toHaveBeenCalledWith("Tern Upgrades");
    expect(onRespond).toHaveBeenCalledWith(
      { episodeId: "ep-3", actionChoice: "review" },
      { sessionId: "s-3" },
    );
  });

  it("shows non-crashing inline feedback and calls onSettled when episode is already settled", async () => {
    const onRespond = vi.fn(async () => ({
      ok: false as const,
      error: { reason: "episodeSettled" as const },
    }));
    const onSettled = vi.fn();
    render(
      <PromptActionControls
        action={{ type: "permissionOverlay", scope: "fs:write" }}
        episodeId="ep-settled"
        sessionId="s-4"
        onRespond={onRespond}
        onSettled={onSettled}
      />,
    );

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Deny" }));
    });
    expect(screen.getByTestId("prompt-action-settled").textContent).toContain("already settled");
    expect(onSettled).toHaveBeenCalledWith("ep-settled", "s-4");
  });
});
