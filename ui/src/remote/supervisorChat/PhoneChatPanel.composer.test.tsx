// The real chat surface inside the phone panel: a pending card plus queued messages must leave the
// composer and its buttons reachable (S2-01). PhoneChatPanel.test.tsx mocks the surface; this does not.
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";

import { resetSupervisorChatPlacesForTest } from "../../components/supervisorChat/SupervisorChatSurface";
import { paneSession } from "../../lib/supervisorPaneFake";
import { PhoneChatPanel } from "./PhoneChatPanel";
import { chatInputs, fakeMachine, json } from "./phoneChatTestUtils";

afterEach(() => {
  cleanup();
  resetSupervisorChatPlacesForTest();
  window.localStorage.clear();
});

const PANE = "POST /api/v1/supervisor/chat/pane";

const PROMPT = {
  promptId: "p1",
  agent: "claude",
  kind: "question",
  title: "Pick a branch",
  question: "Which branch should the release use?",
  options: [{ label: "main" }, { label: "release" }, { label: "hotfix" }],
};

const QUEUED = Array.from({ length: 6 }, (_, index) => ({ id: `q${index}`, text: `follow-up ${index}`, state: "queued" }));

function holderRoutes() {
  return {
    [PANE]: (body: unknown) => {
      const op = body as { readonly op: string; readonly request?: { readonly kind: string } };
      if (op.op === "supervisorSessions") return json(200, { sessions: [paneSession()] });
      if (op.op !== "supervisorPane") return json(200, { ok: true, data: null });
      switch (op.request?.kind) {
        case "prompt":
          return json(200, { ok: true, data: { prompt: PROMPT, screenRevision: 1 } });
        case "queue":
          return json(200, { ok: true, data: { rows: QUEUED } });
        case "history":
          return json(200, { ok: true, data: { source: "claude-transcript", availability: "native", generation: "g", turns: [], hasMore: false } });
        default:
          return json(200, { ok: true, data: null });
      }
    },
  };
}

/** True when no ancestor takes the element out of reach (hidden, inert, aria-hidden). */
function reachable(element: HTMLElement): boolean {
  for (let node: HTMLElement | null = element; node; node = node.parentElement) {
    if (node.hidden || node.hasAttribute("inert") || node.getAttribute("aria-hidden") === "true") return false;
  }
  return true;
}

it("keeps the composer and its buttons reachable under a pending card and a queue", async () => {
  const holder = fakeMachine("mach-holder", "Studio", holderRoutes());
  render(<PhoneChatPanel chat={chatInputs([holder], "mach-holder")} variant="phone" />);

  const card = await screen.findByTestId("reference-prompt-card");
  await waitFor(() => expect(screen.getByTestId("queued-follow-up-list").children.length).toBeGreaterThan(0));

  const textarea = await screen.findByTestId("chat-composer-textarea");
  const send = screen.getByTestId("send-button");
  for (const control of [textarea, send]) {
    expect(reachable(control)).toBe(true);
    // The card and the queue scroll inside their own bounded areas; the composer is in neither.
    expect(card.contains(control)).toBe(false);
    expect(screen.getByTestId("chat-composer-extras").contains(control)).toBe(false);
  }
  expect(textarea).not.toBeDisabled();
  expect(screen.getByTestId("chat-composer-extras")).toHaveClass("max-h-[20dvh]", "overflow-y-auto");
  const dock = screen.getByTestId("chat-decision-dock");
  expect(dock.contains(card)).toBe(true);
  expect(dock).toHaveClass("max-h-[30dvh]", "overflow-y-auto");
  expect(dock.contains(textarea)).toBe(false);
  expect(dock.contains(send)).toBe(false);
});
