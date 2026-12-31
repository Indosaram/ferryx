import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { ONBOARDING_STEP_ORDER } from "../../lib/onboarding";
import { EMPTY_SNAPSHOT, setSupervisorSnapshotForTest } from "../../lib/supervisor";
import { WelcomeWizard, type WelcomeWizardProps } from "./WelcomeWizard";

vi.mock("./FeaturesStep", () => ({
  FeaturesStep: () => <div data-testid="mock-features-step" />,
}));

vi.mock("./AgentsCliStep", () => ({
  AgentsCliStep: () => <div data-testid="mock-agents-step" />,
}));

vi.mock("./CliStep", () => ({
  CliStep: () => <div data-testid="mock-cli-step" />,
}));

vi.mock("./AccountStep", () => ({
  AccountStep: () => <div data-testid="mock-account-step" />,
}));

const remoteCalls = vi.hoisted(() => ({
  getRemoteStatus: vi.fn(async () => ({
    enabled: true,
    mode: "relay" as const,
    port: 43821,
    boundAddress: null,
    localIp: null,
    relayUrl: null,
  })),
  listRemoteDevices: vi.fn(async () => []),
  enableRemoteGateway: vi.fn(),
  createWorktree: vi.fn(),
}));

vi.mock("../../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/tauri")>()),
  ...remoteCalls,
}));

function createProps(overrides?: Partial<WelcomeWizardProps>): WelcomeWizardProps {
  return {
    steps: ONBOARDING_STEP_ORDER,
    agents: [{ name: "claude", available: true, enabled: true, command: "claude", args: "", custom: false }],
    isMac: true,
    onAddProject: vi.fn(),
    onStepCompleted: vi.fn(),
    onFinish: vi.fn(),
    onSkip: vi.fn(),
    onRemindLater: vi.fn(),
    ...overrides,
  };
}

afterEach(() => {
  cleanup();
});

describe("wizard order and progress", () => {
  it("puts sign-in right after the welcome, ahead of every setup step", async () => {
    setSupervisorSnapshotForTest(EMPTY_SNAPSHOT);
    await act(async () => {
      render(<WelcomeWizard {...createProps()} />);
    });

    const railIds = screen
      .getAllByTestId(/^onboarding-rail-/)
      .map((row) => row.getAttribute("data-testid"));
    expect(railIds).toEqual([
      "onboarding-rail-intro",
      "onboarding-rail-account",
      "onboarding-rail-project",
      "onboarding-rail-agents",
      "onboarding-rail-cli",
      "onboarding-rail-supervisor",
      "onboarding-rail-try",
      "onboarding-rail-phone",
      "onboarding-rail-features",
    ]);
    expect(screen.getByTestId("onboarding-step-indicator").textContent).toBe("Step 1 of 9");
  });

  it("renders setup progress and fills it as steps complete", async () => {
    setSupervisorSnapshotForTest(EMPTY_SNAPSHOT);
    await act(async () => {
      render(<WelcomeWizard {...createProps()} />);
    });

    const progress = screen.getByTestId("onboarding-progress");
    expect(progress.getAttribute("data-done")).toBe("0");
    expect(progress.getAttribute("data-total")).toBe("9");
    const bar = progress.firstElementChild as HTMLElement;
    expect(bar.style.width).toBe("0%");

    fireEvent.click(screen.getByTestId("onboarding-next"));
    expect(screen.getByTestId("mock-account-step")).toBeDefined();
    expect(screen.getByTestId("onboarding-progress").getAttribute("data-done")).toBe("1");

    fireEvent.click(screen.getByTestId("onboarding-next"));
    expect(screen.getByTestId("onboarding-add-project")).toBeDefined();
    expect(screen.getByTestId("onboarding-progress").getAttribute("data-done")).toBe("1");

    const doneBar = screen.getByTestId("onboarding-progress").firstElementChild as HTMLElement;
    expect(doneBar.style.width).toBe(`${(1 / 9) * 100}%`);
  });
});
