import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

type WindowConfig = Record<string, unknown> & { label: string };
type TauriConfig = { app: { windows: WindowConfig[] } };

const PLATFORM_OVERRIDES = {
  hiddenTitle: false,
  titleBarStyle: "Visible",
  transparent: false,
} as const;

async function readMainWindow(fileName: string): Promise<WindowConfig | undefined> {
  const path = resolve(import.meta.dirname, "../../src-tauri", fileName);
  const config = JSON.parse(await readFile(path, "utf8")) as TauriConfig;
  return config.app.windows.find(({ label }) => label === "main");
}

describe("Linux Tauri window configuration", () => {
  it("overrides only the macOS chrome contract and keeps every base window setting", async () => {
    // Given: the base window contract and the Linux platform override.
    const [base, linux] = await Promise.all([
      readMainWindow("tauri.conf.json"),
      readMainWindow("tauri.linux.conf.json"),
    ]);

    // When: Tauri replaces `app.windows` wholesale with the Linux override array.
    // Then: the Linux window must still carry the base identity and geometry.
    expect(linux).toEqual({ ...base, ...PLATFORM_OVERRIDES });
  });

  it("starts the main window hidden on every platform so first paint or the deadline reveals it", async () => {
    // Given: each config that defines the main window (a platform override replaces the array).
    const windows = await Promise.all(
      ["tauri.conf.json", "tauri.linux.conf.json", "tauri.windows.conf.json"].map(readMainWindow),
    );

    // Then: none of them shows the window before `reveal_main_window` runs.
    for (const window of windows) {
      expect(window?.visible).toBe(false);
    }
  });
});
