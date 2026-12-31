import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { TERMINAL_SETTINGS_STORAGE_KEY } from "../../lib/storageKeys";
import { SettingsTransferCard } from "./SettingsTransferCard";

const download = vi.hoisted(() => ({
  downloadText: vi.fn<(name: string, text: string, type: string) => Promise<string | undefined>>(),
}));
vi.mock("../../lib/downloadText", () => download);

function choose(text: string) {
  const file = new File([text], "ferryx-settings.json", { type: "application/json" });
  Object.defineProperty(file, "text", { value: async () => text });
  fireEvent.change(screen.getByLabelText("Choose a settings file"), { target: { files: [file] } });
}

beforeEach(() => {
  localStorage.clear();
  download.downloadText.mockReset().mockResolvedValue("/Users/test/Downloads/ferryx-settings.json");
});
afterEach(cleanup);

describe("SettingsTransferCard", () => {
  it("imports the file it exported", async () => {
    const stored = JSON.stringify({ fontSize: 17, version: 2 });
    localStorage.setItem(TERMINAL_SETTINGS_STORAGE_KEY, stored);
    const onImported = vi.fn();
    render(<SettingsTransferCard onImported={onImported} />);

    fireEvent.click(screen.getByRole("button", { name: "Export settings" }));
    expect(await screen.findByRole("status")).toHaveTextContent("/Users/test/Downloads/ferryx-settings.json");
    const text = download.downloadText.mock.calls[0][1];

    localStorage.clear();
    choose(text);
    await waitFor(() => expect(onImported).toHaveBeenCalledTimes(1));
    expect(localStorage.getItem(TERMINAL_SETTINGS_STORAGE_KEY)).toBe(stored);
  });

  it("reports a damaged file and keeps the current settings", async () => {
    localStorage.setItem(TERMINAL_SETTINGS_STORAGE_KEY, "{}");
    const onImported = vi.fn();
    render(<SettingsTransferCard onImported={onImported} />);

    choose('{"kind":"ferryx-settings","version":1,"settings":{');
    expect(await screen.findByRole("alert")).toBeInTheDocument();
    expect(screen.queryByRole("status")).toBeNull();
    expect(onImported).not.toHaveBeenCalled();
    expect(localStorage.getItem(TERMINAL_SETTINGS_STORAGE_KEY)).toBe("{}");
  });
});
