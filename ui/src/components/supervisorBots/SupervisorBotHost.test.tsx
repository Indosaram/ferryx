import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { createSupervisorStore } from "../../lib/supervisor";
import { resetSelectedBotForTest, selectBot } from "../../lib/supervisorBots";
import type { DesktopBotSources } from "../../lib/supervisorDesktopBot";
import type { PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { fakeDirectory, twoBots } from "./botFixtures";
import { SupervisorBotHost } from "./SupervisorBotHost";

afterEach(() => {
  cleanup();
  resetSelectedBotForTest();
  localStorage.clear();
});

const quiet: PanelSnapshot = { ...panelSnapshotFixture, decisions: [], handling: [] };

function sources(load: (botId: string) => Promise<PanelSnapshot>) {
  const built: string[] = [];
  const sourcesFor = (botId: string): DesktopBotSources => {
    built.push(botId);
    return {
      store: createSupervisorStore(botId),
      load: () => load(botId),
      subscribe: async () => () => undefined,
      actionsFor: (input: Parameters<DesktopBotSources["actionsFor"]>[0]) => ({
        answer: vi.fn(async () => ({ ok: true }) as const),
        setPaused: vi.fn(async () => ({ ok: true }) as const),
        setLanePaused: vi.fn(async () => ({ ok: true }) as const),
        converse: vi.fn(async () => ({ ok: true }) as const),
        stop: vi.fn(async () => ({ ok: true }) as const),
        undo: vi.fn(async () => ({ ok: true }) as const),
        turnOn: vi.fn(async () => ({ ok: true }) as const),
        openSession: input.openSession,
      }),
    } as unknown as DesktopBotSources;
  };
  return { sourcesFor, built };
}

// The default bot's read is still under way when the owner switches: its decisions must not
// appear under "work".
it("drops a read of the previous bot that lands after switching", async () => {
  let answerDefault!: (snapshot: PanelSnapshot) => void;
  const slow = new Promise<PanelSnapshot>((resolve) => {
    answerDefault = resolve;
  });
  const { sourcesFor, built } = sources((botId) => (botId === "default" ? slow : Promise.resolve(quiet)));
  const { directory } = fakeDirectory(twoBots());
  await act(async () => {
    render(<SupervisorBotHost onFocusSession={vi.fn()} directory={directory} sourcesFor={sourcesFor} />);
  });
  await act(async () => selectBot("work"));
  await act(async () => {
    answerDefault(panelSnapshotFixture);
    await slow;
  });
  expect(built).toEqual(["default", "work"]);
  expect(screen.queryAllByTestId("decision-card")).toHaveLength(0);
});

// The voice call reaches only this computer's hub, so on another machine's bot it would be dead.
it("offers no voice call for a bot another machine holds", async () => {
  const { sourcesFor } = sources(() => Promise.resolve(quiet));
  const { directory } = fakeDirectory(twoBots());
  await act(async () => {
    render(<SupervisorBotHost layout="workspace" onFocusSession={vi.fn()} directory={directory} sourcesFor={sourcesFor} />);
  });
  const call = () => screen.queryByRole("button", { name: "Start a voice call with the supervisor" });
  expect(call()).not.toBeNull();
  await act(async () => selectBot("work"));
  expect(call()).toBeNull();
});

// A bot on another machine has no holder view here: without its own refused read the panel would
// stay writable with no reason shown.
it("says why a bot on an unreachable machine is read-only", async () => {
  const { sourcesFor } = sources((botId) =>
    botId === "default" ? Promise.resolve(quiet) : Promise.reject({ code: "SUPERVISOR_HOLDER_UNREACHABLE", message: "omarchy did not answer" }),
  );
  const { directory } = fakeDirectory(twoBots());
  await act(async () => {
    render(<SupervisorBotHost layout="workspace" onFocusSession={vi.fn()} directory={directory} sourcesFor={sourcesFor} />);
  });
  await act(async () => selectBot("work"));
  expect(screen.getByTestId("supervisor-holder-banner").getAttribute("data-code")).toBe("SUPERVISOR_HOLDER_UNREACHABLE");
  // Nothing was read from it, so whether its supervisor is on is not known.
  expect(screen.queryByRole("button", { name: "Turn on" })).toBeNull();
});

// What was typed for one bot would otherwise be sent to the next one.
it("does not carry a draft from one bot to another", async () => {
  const { sourcesFor } = sources(() => Promise.resolve(quiet));
  const { directory } = fakeDirectory(twoBots());
  await act(async () => {
    render(<SupervisorBotHost onFocusSession={vi.fn()} directory={directory} sourcesFor={sourcesFor} />);
  });
  const box = () => screen.getByRole("textbox", { name: "Tell the supervisor anything" }) as HTMLTextAreaElement;
  fireEvent.change(box(), { target: { value: "only for the default bot" } });
  await act(async () => selectBot("work"));
  expect(box().value).toBe("");
});
