import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { BotRosterRail, type SupervisorBotSummary } from "./BotRosterRail";

afterEach(cleanup);

const BOTS: readonly SupervisorBotSummary[] = [
  {
    supervisorId: "default",
    name: "Primary",
    holder: { machineId: "mach-studio", label: "Mac Studio" },
    runningCount: 3,
    waitingCount: 2,
    reachable: true,
  },
  {
    supervisorId: "work",
    name: "Work Bot",
    holder: { machineId: "mach-mbp", label: "MacBook Pro" },
    runningCount: 0,
    waitingCount: 1,
    reachable: true,
  },
  {
    supervisorId: "lab",
    name: "Lab Bot",
    hostedBy: ["linux-box"],
    runningCount: 0,
    waitingCount: 0,
    reachable: false,
  },
];

describe("BotRosterRail", () => {
  it("renders separate running and waiting counts and host labels without collapsing them", () => {
    const onSelectBot = vi.fn();
    render(<BotRosterRail bots={BOTS} activeBotId="default" onSelectBot={onSelectBot} variant="desktop" />);

    const items = screen.getAllByTestId("bot-roster-item");
    expect(items).toHaveLength(3);

    expect(items[0]).toHaveAttribute("aria-current", "true");
    expect(within(items[0]!).getByTestId("bot-host-label")).toHaveTextContent("Mac Studio");
    expect(within(items[0]!).getByTestId("bot-running-count")).toHaveTextContent("3 running");
    expect(within(items[0]!).getByTestId("bot-waiting-count")).toHaveTextContent("2 waiting");

    expect(items[1]).not.toHaveAttribute("aria-current");
    expect(within(items[1]!).getByTestId("bot-host-label")).toHaveTextContent("MacBook Pro");
    expect(within(items[1]!).queryByTestId("bot-running-count")).toBeNull();
    expect(within(items[1]!).getByTestId("bot-waiting-count")).toHaveTextContent("1 waiting");

    expect(within(items[2]!).getByTestId("bot-host-label")).toHaveTextContent("linux-box");
    expect(within(items[2]!).getByTestId("bot-unreachable-label")).toHaveTextContent("offline");
    expect(within(items[2]!).queryByTestId("bot-running-count")).toBeNull();
    expect(within(items[2]!).queryByTestId("bot-waiting-count")).toBeNull();
  });

  it("switches bots on click and supports mobile layout", () => {
    const onSelectBot = vi.fn();
    render(<BotRosterRail bots={BOTS} activeBotId="default" onSelectBot={onSelectBot} variant="mobile" />);

    const rail = screen.getByTestId("bot-roster-rail");
    expect(rail).toHaveAttribute("data-variant", "mobile");

    fireEvent.click(screen.getAllByTestId("bot-roster-item")[1]!);
    expect(onSelectBot).toHaveBeenCalledWith("work");
  });

  it("renders nothing when the roster is empty", () => {
    const { container } = render(<BotRosterRail bots={[]} activeBotId={null} onSelectBot={vi.fn()} />);
    expect(container).toBeEmptyDOMElement();
  });
});
