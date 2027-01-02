import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { readSelectedBot, resetSelectedBotForTest } from "../../lib/supervisorBots";
import { botFixture, fakeDirectory, twoBots } from "./botFixtures";
import { BotSwitcher } from "./BotSwitcher";

afterEach(() => {
  cleanup();
  resetSelectedBotForTest();
  localStorage.clear();
});

async function open(view = twoBots(), answer?: Parameters<typeof fakeDirectory>[1]) {
  const fake = fakeDirectory(view, answer);
  const onChanged = vi.fn();
  render(<BotSwitcher view={view} shownId="default" directory={fake.directory} onChanged={onChanged} here="This computer" />);
  await act(async () => {
    fireEvent.click(screen.getByTestId("supervisor-bot-switcher"));
  });
  const row = (id: string) => screen.getAllByTestId("bot-row").find((item) => item.getAttribute("data-bot") === id)!;
  return { ...fake, onChanged, row };
}

// Choosing only changes what is shown: a run() here would move or host a bot by browsing.
it("shows the chosen bot without any action on it, and remembers the choice", async () => {
  const { runs, row } = await open();
  expect(within(row("work")).getByTestId("bot-place").textContent).toContain("omarchy");
  fireEvent.click(within(row("work")).getByText("Work"));
  expect(readSelectedBot()).toBe("work");
  expect(runs).toEqual([]);
});

// Hosting stops another bot here: nothing runs before the owner has read that and continued.
it("says what hosting stops before it runs it", async () => {
  const { runs, row } = await open();
  fireEvent.click(within(row("work")).getByRole("button", { name: "Host Work on This computer" }));
  expect(within(row("work")).getByTestId("bot-consequence").textContent).toContain("Default");
  expect(runs).toEqual([]);
  await act(async () => {
    fireEvent.click(within(row("work")).getByRole("button", { name: "Continue" }));
  });
  expect(runs).toEqual([{ action: "host", supervisorId: "work" }]);
});

it("shows a refusal as a plain error with details behind Details and reads the list again", async () => {
  const { row, onChanged } = await open(twoBots(), () => ({ ok: false, error: { code: "OPERATION_OUTCOME_UNKNOWN", message: "list the bots again" } }));
  const before = onChanged.mock.calls.length;
  fireEvent.click(within(row("default")).getByRole("button", { name: "Stop hosting Default" }));
  await act(async () => {
    fireEvent.click(within(row("default")).getByRole("button", { name: "Continue" }));
  });
  const report = screen.getByTestId("bot-report");
  expect(report.querySelector('[data-code="OPERATION_OUTCOME_UNKNOWN"]')).not.toBeNull();
  expect(within(report).getByRole("alert").textContent).toContain("Couldn't complete that bot action.");
  expect(within(report).getByTestId("error-detail").textContent).toContain("list the bots again");
  expect(onChanged.mock.calls.length).toBeGreaterThan(before);
});

it("is an unnamed icon for an owner who only has the default bot", () => {
  const view = twoBots({ bots: [botFixture({ id: "default", name: "Default", hostedHere: true })] });
  render(<BotSwitcher view={view} shownId="default" directory={fakeDirectory(view).directory} onChanged={() => undefined} here="This computer" />);
  expect(screen.getByRole("button", { name: "Supervisor bots" }).textContent).toBe("");
});

// Hosting or stopping the shown bot remounts the whole panel, the switcher included.
it("still shows an action's outcome after the switcher is remounted", async () => {
  const { row } = await open(twoBots(), () => ({ ok: true, notes: [{ code: "HANDOVER_PENDING", message: "keep Ferryx running" }], botId: null }));
  fireEvent.click(within(row("default")).getByRole("button", { name: "Stop hosting Default" }));
  await act(async () => {
    fireEvent.click(within(row("default")).getByRole("button", { name: "Continue" }));
  });
  cleanup();
  const view = twoBots();
  render(<BotSwitcher view={view} shownId="default" directory={fakeDirectory(view).directory} onChanged={() => undefined} here="This computer" />);
  const report = screen.getByTestId("bot-report");
  expect(report.querySelector('[data-code="HANDOVER_PENDING"]')).not.toBeNull();
  expect(within(report).getByRole("alert").textContent).toContain("This bot is still moving from the other computer.");
  expect(within(report).getByTestId("error-detail").textContent).toContain("keep Ferryx running");
});

it("shows a bot warning as plain text with the backend detail behind Details", async () => {
  const view = twoBots({
    bots: [
      botFixture({ id: "default", name: "Default", hostedHere: true, warning: { code: "BACKEND_WARN", message: "raw backend warning text" } }),
    ],
  });
  const { row } = await open(view);
  const warning = within(row("default")).getByTestId("bot-warning");
  expect(warning).toHaveAttribute("data-code", "BACKEND_WARN");
  expect(within(warning).getByRole("alert").textContent).toContain("This bot needs attention.");
  expect(within(warning).getByTestId("error-detail").textContent).toContain("raw backend warning text");
});

// A count nobody read would say "nothing waits" about a bot whose machine is out of reach.
it("shows each bot's own counts, and none for a bot that could not be read or runs nowhere", async () => {
  const idle = botFixture({ id: "idle", name: "Idle" });
  const view = twoBots({ bots: [...twoBots().bots, botFixture({ id: "away", name: "Away", holder: { machineId: "gone", label: "Gone" } }), idle] });
  const asked: string[] = [];
  const work = async (bot: { id: string }) => {
    asked.push(bot.id);
    if (bot.id === "away") throw new Error("unreachable");
    return bot.id === "work" ? { running: 2, waiting: 1 } : { running: 0, waiting: 3 };
  };
  render(<BotSwitcher view={view} shownId="default" directory={fakeDirectory(view, undefined, work).directory} onChanged={() => undefined} here="This computer" />);
  expect(asked).toEqual([]);
  await act(async () => {
    fireEvent.click(screen.getByTestId("supervisor-bot-switcher"));
  });
  const row = (id: string) => within(screen.getAllByTestId("bot-row").find((item) => item.getAttribute("data-bot") === id)!);
  expect(row("work").getByTestId("bot-running-count")).toHaveTextContent("2 running");
  expect(row("work").getByTestId("bot-waiting-count")).toHaveTextContent("1 waiting");
  expect(row("default").queryByTestId("bot-running-count")).toBeNull();
  expect(row("default").getByTestId("bot-waiting-count")).toHaveTextContent("3 waiting");
  for (const id of ["away", "idle"]) {
    expect(row(id).queryByTestId("bot-running-count")).toBeNull();
    expect(row(id).queryByTestId("bot-waiting-count")).toBeNull();
  }
  expect(asked).not.toContain("idle");
});

// A create answering late must not take the view away from the bot chosen since.
it("keeps the bot chosen while a create was still running", async () => {
  let finish: (value: { ok: true; notes: []; botId: string }) => void = () => undefined;
  const view = twoBots();
  const fake = fakeDirectory(view);
  const directory = { ...fake.directory, run: () => new Promise<{ ok: true; notes: []; botId: string }>((resolve) => (finish = resolve)) };
  render(<BotSwitcher view={view} shownId="default" directory={directory} onChanged={() => undefined} here="This computer" />);
  await act(async () => {
    fireEvent.click(screen.getByTestId("supervisor-bot-switcher"));
  });
  fireEvent.change(screen.getByPlaceholderText("New bot name"), { target: { value: "Ops" } });
  fireEvent.click(screen.getByRole("button", { name: "Create" }));
  fireEvent.click(within(screen.getAllByTestId("bot-row").find((item) => item.getAttribute("data-bot") === "work")!).getByText("Work"));
  await act(async () => finish({ ok: true, notes: [], botId: "ops" }));
  expect(readSelectedBot()).toBe("work");
});

it("names the bot it confirmed when it stops hosting", async () => {
  const { runs, row } = await open();
  fireEvent.click(within(row("default")).getByRole("button", { name: "Stop hosting Default" }));
  await act(async () => {
    fireEvent.click(within(row("default")).getByRole("button", { name: "Continue" }));
  });
  expect(runs).toEqual([{ action: "unhost", supervisorId: "default" }]);
});
