import { describe, expect, it, beforeEach } from "vitest";
import { render, screen } from "@testing-library/react";
import { resetSelectedBotForTest, selectBot, settledView, setBotDialog, useBotDialog, type BotsView } from "../../lib/supervisorBots";
import { MemorySyncStatus } from "../supervisorChat/MemorySyncStatus";

const bot = (id: string, holder: string | null, hostedHere = false) => ({
  id, name: id, hostedHere, hostedBy: [], deleted: false, warning: null,
  holder: holder ? { machineId: holder, label: holder } : null,
});
const full = { machineId: "mac", hostedBot: "default", registryError: null, settingsError: null, bots: [bot("default", "mac", true), bot("work", "omarchy")] } as BotsView;
const partial: BotsView = { ...full, registryError: { code: "RELAY", message: "no answer" }, bots: [bot("default", "mac", true)] };

beforeEach(() => {
  localStorage.clear();
  resetSelectedBotForTest();
  selectBot("work");
});

describe("a bot list that could not be read", () => {
  it("keeps the remembered bot and its holder, at app start too", () => {
    settledView(full, null, "work");
    for (const view of [settledView(partial, null, "work"), settledView(null, "offline", "work")]) {
      expect(view?.bots.find((b) => b.id === "work")?.holder?.label).toBe("omarchy");
    }
  });
  it("keeps an unknown entry when nothing was remembered", () => {
    expect(settledView(partial, null, "work")?.bots.map((b) => b.id)).toContain("work");
  });
  it("drops a deleted bot only from a complete list, and says which", () => {
    settledView(full, null, "work");
    expect(settledView({ ...full, bots: [full.bots[0]] }, null, "work")?.deletedBot).toBe("work");
  });
});

it("keeps an action's outcome when the view that started it is remounted", () => {
  function Probe() {
    return <p data-testid="probe">{useBotDialog().report?.notes[0]?.message ?? ""}</p>;
  }
  const first = render(<Probe key="a" />);
  setBotDialog({ report: { failed: false, notes: [{ code: "HANDOVER_PENDING", message: "pending" }] } });
  first.unmount();
  render(<Probe key="b" />);
  expect(screen.getByTestId("probe").textContent).toBe("pending");
});

it("names the holder in a memory status", () => {
  const sync = { status: { harnesses: [], identities: [], storeError: "x", holderUnsupported: [] } } as never;
  render(<MemorySyncStatus sync={sync} mobile={false} computer="omarchy" />);
  expect(screen.getByTestId("memory-sync-problem").textContent).toContain("on omarchy");
});
