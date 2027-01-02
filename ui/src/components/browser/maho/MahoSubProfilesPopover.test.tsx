import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tauriMocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  isTauri: vi.fn(() => false),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: tauriMocks.invoke,
  isTauri: tauriMocks.isTauri,
}));

vi.mock("../../../lib/browserTauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/browserTauri")>()),
  focusAppWebview: vi.fn(async () => {}),
}));

import {
  BROWSER_PARITY_COMMANDS,
  createBrowserSubProfile,
  listBrowserSubProfiles,
  openBrowserSubProfileTab,
  removeBrowserSubProfile,
  updateBrowserSubProfileNote,
  type BrowserSubProfile,
} from "../../../lib/browserParityIpc";
import { formatSubProfileTtl, MahoSubProfilesPopover } from "./MahoSubProfilesPopover";

const sampleSubProfile: BrowserSubProfile = {
  id: "subprofile:default:staging-admin",
  profileId: "default",
  name: "staging-admin",
  note: "QA test tenant",
  createdAtMs: 1_700_000_000_000,
  expiresAtMs: 1_700_007_200_000,
  ttlRemainingMs: 95 * 60_000,
  activeTabCount: 2,
};

beforeEach(() => {
  window.localStorage.clear();
  tauriMocks.invoke.mockReset();
  tauriMocks.isTauri.mockReturnValue(false);
});

afterEach(() => {
  cleanup();
});

describe("MahoSubProfilesPopover", () => {
  it("formats remaining TTL readably", () => {
    expect(formatSubProfileTtl(0)).toBe("Expired");
    expect(formatSubProfileTtl(45 * 60_000)).toBe("45m left");
    expect(formatSubProfileTtl(95 * 60_000)).toBe("1h 35m left");
    expect(formatSubProfileTtl(120 * 60_000)).toBe("2h left");
  });

  it("portals role=dialog popover to document.body, lists sub-profiles, creates & opens current URL, edits note, removes, and dismisses on click-outside & Escape", async () => {
    const listSubProfiles = vi.fn(async () => [sampleSubProfile]);
    const createSubProfile = vi.fn(async (profileId: string, name: string, note?: string) => ({
      id: `subprofile:${profileId}:${name}`,
      profileId,
      name,
      note: note ?? null,
      createdAtMs: Date.now(),
      expiresAtMs: Date.now() + 7_200_000,
      ttlRemainingMs: 7_200_000,
      activeTabCount: 0,
    }));
    const updateSubProfileNote = vi.fn(async (profileId: string, name: string, note: string) => ({
      ...sampleSubProfile,
      profileId,
      name,
      note,
    }));
    const removeSubProfile = vi.fn(async () => {});
    const onOpenInSubProfile = vi.fn();

    render(
      <div data-testid="clipped-sidebar" style={{ overflow: "hidden", width: 220 }}>
        <MahoSubProfilesPopover
          profileId="default"
          currentUrl="https://app.example.com/dashboard"
          onOpenInSubProfile={onOpenInSubProfile}
          listSubProfiles={listSubProfiles}
          createSubProfile={createSubProfile}
          updateSubProfileNote={updateSubProfileNote}
          removeSubProfile={removeSubProfile}
        />
      </div>,
    );

    expect(await screen.findByTestId("maho-subprofiles-badge")).toHaveTextContent("1");

    const trigger = screen.getByTestId("maho-subprofiles-trigger");
    trigger.getBoundingClientRect = () =>
      ({ left: 20, top: 48, right: 52, bottom: 72, width: 32, height: 24, x: 20, y: 48, toJSON: () => ({}) }) as DOMRect;

    fireEvent.click(trigger);
    const dialog = screen.getByRole("dialog", { name: "Sub-profiles" });
    expect(dialog.parentElement).toBe(document.body);
    expect(screen.getByTestId("clipped-sidebar").contains(dialog)).toBe(false);
    expect(dialog).toHaveAttribute("data-native-terminal-occlusion", "rect");
    expect(dialog.style.position).toBe("fixed");
    expect(screen.getByText("staging-admin")).toBeInTheDocument();
    expect(screen.getByText("1h 35m left")).toBeInTheDocument();
    expect(screen.getByTestId("maho-subprofile-note-staging-admin")).toHaveTextContent("QA test tenant");

    // Edit note inline.
    fireEvent.click(screen.getByRole("button", { name: "Edit note for staging-admin" }));
    fireEvent.change(screen.getByRole("textbox", { name: "Note for staging-admin" }), {
      target: { value: "Updated QA note" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save note for staging-admin" }));
    await waitFor(() =>
      expect(updateSubProfileNote).toHaveBeenCalledWith("default", "staging-admin", "Updated QA note"),
    );
    expect(screen.getByTestId("maho-subprofile-note-staging-admin")).toHaveTextContent("Updated QA note");

    // Create new sub-profile and automatically open current URL in it.
    fireEvent.change(screen.getByRole("textbox", { name: "Sub-profile name" }), {
      target: { value: "billing-reviewer" },
    });
    fireEvent.change(screen.getByRole("textbox", { name: "Sub-profile note" }), {
      target: { value: "Invoice audit" },
    });
    fireEvent.click(screen.getByTestId("maho-subprofiles-create-submit"));

    await waitFor(() =>
      expect(createSubProfile).toHaveBeenCalledWith("default", "billing-reviewer", "Invoice audit"),
    );
    expect(onOpenInSubProfile).toHaveBeenCalledWith(
      expect.objectContaining({
        id: "subprofile:default:billing-reviewer",
        name: "billing-reviewer",
      }),
      "https://app.example.com/dashboard",
    );

    // Remove existing sub-profile.
    fireEvent.click(screen.getByRole("button", { name: "Remove staging-admin" }));
    await waitFor(() =>
      expect(removeSubProfile).toHaveBeenCalledWith("default", "staging-admin"),
    );
    expect(screen.queryByTestId("maho-subprofile-row-staging-admin")).toBeNull();

    // Clicking outside closes the portaled dialog cleanly.
    fireEvent.pointerDown(document.body);
    expect(screen.queryByRole("dialog", { name: "Sub-profiles" })).toBeNull();

    // Reopen and verify Escape closes dialog cleanly.
    fireEvent.click(trigger);
    expect(screen.getByRole("dialog", { name: "Sub-profiles" })).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "Sub-profiles" })).toBeNull();
  });
});

describe("browserParityIpc sub-profiles", () => {
  it("supports full local CRUD lifecycle outside Tauri and preserves partition token id", async () => {
    const created = await createBrowserSubProfile("default", "sandbox-1", "Temp account");
    expect(created.id).toBe("subprofile:default:sandbox-1");
    expect(created.name).toBe("sandbox-1");
    expect(created.note).toBe("Temp account");

    await expect(createBrowserSubProfile("default", "sandbox-1")).rejects.toMatchObject({
      code: "ALREADY_EXISTS",
    });

    const updated = await updateBrowserSubProfileNote("default", "sandbox-1", "Updated note");
    expect(updated.note).toBe("Updated note");

    const listed = await listBrowserSubProfiles("default");
    expect(listed).toHaveLength(1);
    expect(listed[0]?.id).toBe("subprofile:default:sandbox-1");
    expect(listed[0]?.note).toBe("Updated note");

    await removeBrowserSubProfile("default", "sandbox-1");
    expect(await listBrowserSubProfiles("default")).toHaveLength(0);

    // Private profile is strictly rejected in fallback mode too.
    await expect(createBrowserSubProfile("private", "bad-sub")).rejects.toMatchObject({
      code: "INVALID_ARGUMENT",
    });
    await expect(
      openBrowserSubProfileTab("private", "bad-sub", "https://example.com"),
    ).rejects.toMatchObject({
      code: "INVALID_ARGUMENT",
    });
  });

  it("invokes exact Tauri sub-profile commands including cmd_browser_open_sub_profile_tab inside Tauri", async () => {
    tauriMocks.isTauri.mockReturnValue(true);
    tauriMocks.invoke.mockResolvedValueOnce([sampleSubProfile]);

    const listed = await listBrowserSubProfiles("work");
    expect(tauriMocks.invoke).toHaveBeenCalledWith(BROWSER_PARITY_COMMANDS.subProfilesList, {
      profileId: "work",
    });
    expect(listed).toHaveLength(1);
    expect(listed[0]?.id).toBe("subprofile:default:staging-admin");

    tauriMocks.invoke.mockResolvedValueOnce(sampleSubProfile);
    const created = await createBrowserSubProfile("work", "staging-admin", "QA");
    expect(tauriMocks.invoke).toHaveBeenCalledWith(BROWSER_PARITY_COMMANDS.subProfilesCreate, {
      profileId: "work",
      name: "staging-admin",
      note: "QA",
    });
    expect(created.id).toBe("subprofile:default:staging-admin");

    tauriMocks.invoke.mockResolvedValueOnce({
      browserId: "sub-tab-1",
      profileId: "work",
      url: "https://app.example.com/",
      title: "App",
      sessionSequence: 1,
    });
    const opened = await openBrowserSubProfileTab(
      "work",
      "subprofile:work:staging-admin",
      "https://app.example.com/",
      { browserId: "sub-tab-1", visible: false },
    );
    expect(tauriMocks.invoke).toHaveBeenCalledWith(BROWSER_PARITY_COMMANDS.subProfileOpenTab, {
      profileId: "work",
      subProfileName: "subprofile:work:staging-admin",
      url: "https://app.example.com/",
      browserId: "sub-tab-1",
      visible: false,
    });
    expect(opened.browserId).toBe("sub-tab-1");
  });
});
