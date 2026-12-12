import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelEvent, PanelSnapshot, PrLane } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import type { SessionTriagePort } from "../../lib/supervisorPanel/usePanelAttention";
import { BroadcastBanner } from "../BroadcastBanner";
import type { BroadcastReceipt } from "../../state/paneBroadcast";
import { PHONE_APPROVAL_HINT } from "./DesktopSecretRequest";
import { SupervisorPanelHost } from "./SupervisorPanelHost";

vi.mock("sonner", async (importOriginal) => ({
  ...(await importOriginal<typeof import("sonner")>()),
  toast: Object.assign(vi.fn(), { info: vi.fn(), error: vi.fn() }),
}));

afterEach(cleanup);

const NOW = Date.UTC(2026, 10, 2, 14, 17, 0);

function actionsMock(): PanelActions {
  return {
    answer: vi.fn(async () => ({ ok: true }) as const),
    setPaused: vi.fn(async () => ({ ok: true }) as const),
    setLanePaused: vi.fn(async () => ({ ok: true }) as const),
    converse: vi.fn(async () => ({ ok: true }) as const),
    stop: vi.fn(async () => ({ ok: true }) as const),
    undo: vi.fn(async () => ({ ok: true }) as const),
    turnOn: vi.fn(async () => ({ ok: true }) as const),
    openSession: vi.fn(),
  };
}

function renderHost(snapshot: PanelSnapshot, port: SessionTriagePort, prLane: PrLane = { prs: [], outage: null, refreshedAtMs: NOW }) {
  const actions = actionsMock();
  render(
    <SupervisorPanelHost
      onFocusSession={vi.fn()}
      load={() => Promise.resolve(snapshot)}
      subscribe={(_handler: (event: PanelEvent) => void) => Promise.resolve(() => undefined)}
      actionsFor={() => actions}
      triagePortFor={() => port}
      loadPrs={() => Promise.resolve(prLane)}
      now={() => NOW}
    />,
  );
  return actions;
}

function portWith(send: SessionTriagePort["send"]): SessionTriagePort {
  return { send, newRequestId: () => "req-1", now: () => new Date(NOW) };
}

describe("desktop session triage", () => {
  it("marks a panel session done through the desktop triage port", async () => {
    const send = vi.fn<SessionTriagePort["send"]>().mockResolvedValue({ ok: true });
    renderHost(panelSnapshotFixture, portWith(send));

    const sessions = await screen.findByRole("region", { name: "Sessions" });
    fireEvent.click(within(sessions).getByRole("button", { name: "Actions for Release notes for 11.2" }));
    await act(async () => {
      fireEvent.click(screen.getByTestId("session-triage-done"));
    });

    expect(send).toHaveBeenCalledTimes(1);
    const request = send.mock.calls[0][0];
    expect(request.op).toBe("triage");
    expect(request.body).toMatchObject({ requestId: "req-1", sessionId: "notes", state: "done" });
  });
});

describe("desktop secret request", () => {
  const secretSnapshot: PanelSnapshot = {
    ...panelSnapshotFixture,
    decisions: panelSnapshotFixture.decisions.map((decision, index) =>
      index === 0
        ? {
            ...decision,
            prompt: {
              ...decision.prompt,
              origin: "inboxSecret" as const,
              secretMeta: { name: "GITHUB_TOKEN", ephemeralPubkeyB64: "ZXBo", machineAttachPubkeyB64: "bWFj" },
            },
          }
        : decision,
    ),
  };

  it("draws the secret request card with the phone approval path and Deny", async () => {
    renderHost(secretSnapshot, portWith(vi.fn<SessionTriagePort["send"]>().mockResolvedValue({ ok: true })));

    expect(await screen.findByTestId("desktop-secret-request")).toBeInTheDocument();
    expect(screen.getByTestId("secret-request-name")).toHaveTextContent("GITHUB_TOKEN");
    expect(screen.getByText("Requested by This Mac")).toBeInTheDocument();
    expect(screen.getByTestId("secret-request-phone-hint")).toHaveTextContent(PHONE_APPROVAL_HINT);

    fireEvent.click(screen.getByRole("button", { name: "Deny / Cancel" }));
    expect(screen.getByTestId("secret-request-denied")).toHaveTextContent("Denied. Nothing was shared.");
  });
});

describe("desktop PR checks", () => {
  it("passes each PR's individual checks from the lane feed to the PR section", async () => {
    const lane: PrLane = {
      prs: [
        {
          url: "https://github.com/o/r/pull/7",
          title: "Fix relay",
          number: 7,
          repo: "o/r",
          headRefName: "fix-relay",
          isDraft: false,
          reviewDecision: null,
          checks: "failure",
          reviewRequested: true,
          updatedAt: "2026-11-02T14:00:00Z",
          lane: "failing",
          prChecks: [{ name: "unit tests", state: "failing", detailsUrl: "https://ci.example/7", truncatedHint: false }],
        },
      ],
      outage: null,
      refreshedAtMs: NOW,
      status: { kind: "ok" },
    };
    renderHost(panelSnapshotFixture, portWith(vi.fn<SessionTriagePort["send"]>()), lane);

    expect(await screen.findByTestId("pr-check-7-0")).toHaveTextContent("unit tests · failing");
  });
});

describe("broadcast banner", () => {
  const selected = new Set(["leaf-a", "leaf-b"]);
  const receipt: BroadcastReceipt = {
    targets: [
      { leafId: "leaf-a", backendSessionId: "pty-a", route: "terminal", status: "sent" },
      { leafId: "leaf-b", backendSessionId: "pty-b", route: "terminal", status: "failed", reason: "QUEUE_FULL", preWrite: true },
    ],
    uniqueSessionCount: 2,
    counts: { sent: 1, queued: 0, failed: 1, unknown: 0, deduplicated: 0 },
    retryableLeafIds: ["leaf-b"],
  };

  it("sends a typed line and retries only the failed leaves of the live receipt", () => {
    const onSend = vi.fn();
    const onRetryFailed = vi.fn();
    render(
      <BroadcastBanner
        selectedLeafIds={selected}
        targetSessionCount={2}
        receipt={receipt}
        onRetryFailed={onRetryFailed}
        onExit={vi.fn()}
        onSend={onSend}
      />,
    );

    expect(screen.getByTestId("broadcast-banner-summary")).toHaveTextContent("1 sent · 1 failed");
    fireEvent.change(screen.getByTestId("broadcast-banner-input"), { target: { value: "git status" } });
    fireEvent.click(screen.getByTestId("broadcast-banner-send"));
    expect(onSend).toHaveBeenCalledWith("git status");
    expect(screen.getByTestId("broadcast-banner-input")).toHaveValue("");

    fireEvent.click(screen.getByTestId("broadcast-banner-retry"));
    expect(onRetryFailed).toHaveBeenCalledWith(["leaf-b"]);
  });
});
