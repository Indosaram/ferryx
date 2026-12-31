import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { TERMINAL_PROFILES_STORAGE_KEY } from "./storageKeys";
import {
  createTerminalProfile,
  deleteTerminalProfile,
  formatProfileEnv,
  getActiveTerminalProfile,
  loadTerminalProfiles,
  normalizeProfileFolder,
  parseProfileEnv,
  profileStartFolder,
  setActiveTerminalProfile,
  updateTerminalProfile,
} from "./terminalProfiles";

const WORK = {
  name: "Work",
  fontFamily: "Fira Code",
  fontSize: 15,
  shell: "fish",
  colors: { background: "#101418", foreground: "#e6e6e6", cursor: null, selectionBackground: null },
  cwd: "packages/app",
  env: { NODE_ENV: "development", GREETING: "a=b c" },
};

beforeEach(() => localStorage.clear());
afterEach(() => vi.resetModules());

describe("terminal profiles", () => {
  it("saves a new profile, puts it in use, and loads it back in a fresh app", async () => {
    const created = createTerminalProfile(WORK);
    expect(created).toEqual({ id: created.id, ...WORK });

    // A fresh module has no parsed copy, so this reads what was really stored.
    vi.resetModules();
    const restarted = await import("./terminalProfiles");
    expect(restarted.loadTerminalProfiles()).toEqual({
      version: 1,
      activeProfileId: created.id,
      profiles: [created],
    });
    expect(restarted.getActiveTerminalProfile()).toEqual(created);
  });

  it("switches between profiles and back to Default", () => {
    const work = createTerminalProfile(WORK);
    const demo = createTerminalProfile({ name: "Demo", fontSize: 20 });
    expect(getActiveTerminalProfile()?.id).toBe(demo.id);

    setActiveTerminalProfile(work.id);
    expect(getActiveTerminalProfile()?.id).toBe(work.id);

    setActiveTerminalProfile(null);
    expect(getActiveTerminalProfile()).toBeNull();
    expect(loadTerminalProfiles().profiles).toEqual([work, demo]);
  });

  it("falls back to Default only when the profile in use is deleted", () => {
    const work = createTerminalProfile(WORK);
    const demo = createTerminalProfile({ name: "Demo" });

    deleteTerminalProfile(work.id);
    expect(getActiveTerminalProfile()?.id).toBe(demo.id);
    deleteTerminalProfile(demo.id);
    expect(loadTerminalProfiles()).toEqual({ version: 1, activeProfileId: null, profiles: [] });
  });

  it("changes only the edited fields and keeps names distinct", () => {
    const work = createTerminalProfile(WORK);
    const other = createTerminalProfile({ name: "Work" });
    expect(other.name).toBe("Work 2");

    updateTerminalProfile(work.id, { shell: null });
    updateTerminalProfile(other.id, { name: "  " });
    expect(loadTerminalProfiles().profiles).toEqual([{ ...work, shell: null }, other]);
  });

  it("drops damaged entries and values instead of failing", () => {
    localStorage.setItem(TERMINAL_PROFILES_STORAGE_KEY, JSON.stringify({
      version: 1,
      activeProfileId: "gone",
      profiles: [null, { name: "no id" }, { id: "a", name: "A", fontSize: "big", cwd: "../out", env: { "BAD NAME": "x", OK: "1", N: 2 } }],
    }));
    expect(loadTerminalProfiles()).toEqual({
      version: 1,
      activeProfileId: null,
      profiles: [{
        id: "a",
        name: "A",
        fontFamily: null,
        fontSize: null,
        shell: null,
        colors: { background: null, foreground: null, cursor: null, selectionBackground: null },
        cwd: null,
        env: { OK: "1" },
      }],
    });

    localStorage.setItem(TERMINAL_PROFILES_STORAGE_KEY, "{broken");
    expect(loadTerminalProfiles().profiles).toEqual([]);
  });

  it.each(["/etc", "~/code", "C:\\code", "..", "a/../../b", "", "  ", "."])("refuses %j as a start folder", (folder) => {
    expect(normalizeProfileFolder(folder)).toBeNull();
  });

  it("joins the start folder the way the worktree path is spelled", () => {
    const folder = normalizeProfileFolder("packages\\app/")!;
    expect(profileStartFolder("/repo/main/", folder)).toBe("/repo/main/packages/app");
    expect(profileStartFolder("C:\\repo\\main", folder)).toBe("C:\\repo\\main\\packages\\app");
  });

  it("reads back the variables it shows and points at the first bad line", () => {
    expect(parseProfileEnv(formatProfileEnv(WORK.env))).toEqual({ ok: true, env: WORK.env });
    expect(parseProfileEnv("A=1\n\nnot a variable")).toEqual({ ok: false, badLine: 3 });
  });
});
