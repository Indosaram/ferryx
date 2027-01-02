import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async () => null),
  isTauri: vi.fn(() => false),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
  emit: vi.fn(async () => {}),
}));
vi.mock("../../../lib/browserTauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/browserTauri")>()),
  focusAppWebview: vi.fn(async () => {}),
  onBrowserStateChanged: vi.fn(async () => () => {}),
}));
vi.mock("./BrowserModeCanvas", () => ({ BrowserModeCanvas: () => null }));
vi.mock("../../BrowserPane", () => ({ BrowserPane: () => null, dispatchBrowserPaneTool: vi.fn() }));
vi.mock("./MahoBrowserSidebar", () => ({ MahoBrowserSidebar: () => null }));
vi.mock("./mahoAutoArchive", () => ({ useBrowserAutoArchive: () => {} }));
vi.mock("sonner", () => ({ toast: { info: vi.fn(), success: vi.fn(), error: vi.fn() }, Toaster: () => null }));

import { createBrowserStore, type BrowserStore } from "../../../state/browserStore";
import type { BrowserAgentActivity } from "./MahoAgentControl";
import { useMahoBrowserShell } from "./MahoBrowserShell";

import {
  buildInlineAutocompletePrompt,
  canAutocompleteField,
  evaluateAutocompleteField,
  readFocusedDomFieldContext,
  type InlineAutocompleteFieldContext,
} from "../../../lib/browserInlineAutocomplete";
import { MahoInlineAutocomplete } from "./MahoInlineAutocomplete";

afterEach(() => {
  cleanup();
});

describe("browserInlineAutocomplete security guard & prompt builder", () => {
  it("strictly refuses password inputs, sensitive autocomplete tokens, and private profile tabs", () => {
    expect(canAutocompleteField({ tagName: "input", inputType: "password" })).toBe(false);
    expect(evaluateAutocompleteField({ tagName: "input", inputType: "PASSWORD" })).toMatchObject({
      allowed: false,
      reason: "password-field",
    });

    for (const token of [
      "current-password",
      "new-password",
      "one-time-code",
      "cc-number",
      "cc-csc",
      "section-billing cc-exp",
      "shipping cc-name",
    ]) {
      expect(
        evaluateAutocompleteField({ tagName: "input", inputType: "text", autocomplete: token }),
        `expected refusal for autocomplete="${token}"`,
      ).toMatchObject({
        allowed: false,
        reason: "sensitive-autocomplete",
      });
    }

    expect(
      evaluateAutocompleteField({ tagName: "textarea", isPrivateTab: true }),
    ).toMatchObject({ allowed: false, reason: "private-profile" });
    expect(
      evaluateAutocompleteField({ tagName: "textarea", profileId: "private" }),
    ).toMatchObject({ allowed: false, reason: "private-profile" });

    expect(
      evaluateAutocompleteField({ tagName: "input", inputType: "text", readOnly: true }),
    ).toMatchObject({ allowed: false, reason: "readonly-or-disabled" });
    expect(
      evaluateAutocompleteField({ tagName: "input", inputType: "checkbox" }),
    ).toMatchObject({ allowed: false, reason: "unsupported-field" });

    // Refused field throws structured AUTOCOMPLETE_FIELD_REFUSED when building a prompt.
    expect(() =>
      buildInlineAutocompletePrompt({
        mode: "draft",
        field: { tagName: "input", inputType: "password", value: "s3cr3t" },
      }),
    ).toThrowError(expect.objectContaining({ code: "AUTOCOMPLETE_FIELD_REFUSED" }));
  });

  it("permits standard editable text fields and builds bounded fenced prompts for every mode", () => {
    const field: InlineAutocompleteFieldContext = {
      tagName: "textarea",
      ariaLabel: "Reply body",
      value: "thanks for sending this over i will review tomorrow",
      pageUrl: "https://mail.example.com/thread/1",
      pageTitle: "Project sync",
      profileId: "default",
    };
    expect(canAutocompleteField(field)).toBe(true);

    for (const mode of ["draft", "rewrite", "shorter", "professional", "fix-grammar"] as const) {
      const prompt = buildInlineAutocompletePrompt({
        mode,
        field,
        instruction: "keep it warm",
      });
      expect(prompt).toContain("<field_context>");
      expect(prompt).toContain("thanks for sending this over i will review tomorrow");
      expect(prompt).toContain("keep it warm");
      expect(prompt).toContain("</field_context>");
    }
  });

  it("readFocusedDomFieldContext never fabricates textarea for body, buttons, or non-editable elements and fails closed", () => {
    // Focus on document.body (default in jsdom).
    (document.activeElement as HTMLElement | null)?.blur?.();
    const bodyCtx = readFocusedDomFieldContext({ profileId: "default", pageUrl: "https://example.com/" });
    expect(bodyCtx).toMatchObject({
      tagName: null,
      inputType: null,
      autocomplete: null,
      isContentEditable: false,
      readOnly: false,
      disabled: false,
    });
    expect(evaluateAutocompleteField(bodyCtx)).toMatchObject({
      allowed: false,
      reason: "unsupported-field",
    });

    // Sensitive OTP / credit-card fields never copy raw value into React state.
    const otpInput = document.createElement("input");
    otpInput.type = "text";
    otpInput.setAttribute("autocomplete", "one-time-code");
    otpInput.value = "654321";
    document.body.appendChild(otpInput);
    try {
      otpInput.focus();
      const otpCtx = readFocusedDomFieldContext({ profileId: "default" });
      expect(otpCtx.value).toBeNull();
      expect(evaluateAutocompleteField(otpCtx)).toMatchObject({
        allowed: false,
        reason: "sensitive-autocomplete",
      });
    } finally {
      otpInput.remove();
    }

    // Focus on a non-editable button element.
    const button = document.createElement("button");
    button.textContent = "Click";
    document.body.appendChild(button);
    try {
      button.focus();
      expect(document.activeElement).toBe(button);
      const buttonCtx = readFocusedDomFieldContext({ profileId: "default" });
      expect(buttonCtx).toMatchObject({
        tagName: null,
        inputType: null,
        autocomplete: null,
        isContentEditable: false,
        readOnly: false,
        disabled: false,
      });
      expect(canAutocompleteField(buttonCtx)).toBe(false);
    } finally {
      button.remove();
    }

    // Focus on a real editable textarea still succeeds.
    const textarea = document.createElement("textarea");
    textarea.value = "Draft reply";
    document.body.appendChild(textarea);
    try {
      textarea.focus();
      const textareaCtx = readFocusedDomFieldContext({ profileId: "default" });
      expect(textareaCtx).toMatchObject({
        tagName: "textarea",
        value: "Draft reply",
      });
      expect(canAutocompleteField(textareaCtx)).toBe(true);
    } finally {
      textarea.remove();
    }
  });
});

describe("MahoInlineAutocomplete", () => {
  it("blocks password / private / cc-* fields without invoking onGenerate or showing Accept", () => {
    const onGenerate = vi.fn(async () => "should never run");
    const onClose = vi.fn();

    render(
      <MahoInlineAutocomplete
        open
        field={{ tagName: "input", inputType: "text", autocomplete: "one-time-code" }}
        onClose={onClose}
        onAccept={vi.fn()}
        onGenerate={onGenerate}
      />,
    );

    const dialog = screen.getByRole("dialog", { name: "Inline autocomplete" });
    expect(dialog).toHaveAttribute("data-native-terminal-occlusion", "rect");
    expect(screen.getByTestId("maho-inline-autocomplete-blocked")).toHaveAttribute(
      "data-refusal-reason",
      "sensitive-autocomplete",
    );
    expect(screen.queryByTestId("maho-inline-autocomplete-accept")).toBeNull();
    expect(onGenerate).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("switches modes, regenerates, accepts into field callback, and dismisses cleanly", async () => {
    const onAccept = vi.fn();
    const onClose = vi.fn();
    const onGenerate = vi.fn(async ({ mode, instruction }) => {
      return `[${mode}] Ready to ship${instruction ? ` — ${instruction}` : ""}`;
    });

    const field: InlineAutocompleteFieldContext = {
      tagName: "textarea",
      value: "ready to ship soon",
      profileId: "default",
    };

    render(
      <MahoInlineAutocomplete
        open
        field={field}
        onClose={onClose}
        onAccept={onAccept}
        onGenerate={onGenerate}
      />,
    );

    await waitFor(() =>
      expect(screen.getByTestId("maho-inline-autocomplete-preview")).toHaveTextContent(
        "[draft] Ready to ship",
      ),
    );

    fireEvent.click(screen.getByTestId("maho-autocomplete-mode-professional"));
    await waitFor(() =>
      expect(screen.getByTestId("maho-inline-autocomplete-preview")).toHaveTextContent(
        "[professional] Ready to ship",
      ),
    );

    fireEvent.change(screen.getByRole("textbox", { name: "Optional instruction" }), {
      target: { value: "mention Q1" },
    });
    await waitFor(() =>
      expect(screen.getByTestId("maho-inline-autocomplete-preview")).toHaveTextContent(
        "[professional] Ready to ship — mention Q1",
      ),
    );

    const callsBeforeRegen = onGenerate.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: "Regenerate" }));
    await waitFor(() => expect(onGenerate.mock.calls.length).toBeGreaterThan(callsBeforeRegen));

    fireEvent.click(screen.getByTestId("maho-inline-autocomplete-accept"));
    await waitFor(() =>
      expect(onAccept).toHaveBeenCalledWith(
        "[professional] Ready to ship — mention Q1",
        "professional",
      ),
    );
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("opens Lasso (Cmd+Shift+Y, not conflicting Cmd+Shift+L) and Inline Autocomplete (Cmd+J) from MahoBrowserShell shortcuts and refuses private tabs", async () => {
    const store = createBrowserStore({ storage: null, now: () => 1 });
    store.upsertTab({
      browserId: "priv-1",
      title: "Private Tab",
      url: "https://private.example.com/",
      private: true,
      profileId: "private",
    });
    store.touch("priv-1");

    const activity: BrowserAgentActivity = {
      activeTasks: [],
      pendingApprovals: [],
      controlledBrowserIds: [],
      handoffRequests: [],
      badgeCount: 0,
      errorCode: null,
      busy: false,
      controllers: [],
      controllerLabelFor: () => null,
      controllerIdFor: () => null,
      taskStatusFor: () => "running",
      planeFor: () => "cli",
      receiptFor: () => null,
      stateFor: () => "disconnected",
      takeOver: async () => {},
      doneHandoff: async () => {},
      respondToHelp: async () => {},
      revokeController: async () => {},
      resolveApproval: async () => {},
    };

    function ShellHarness({ testStore }: { testStore: BrowserStore }) {
      const elements = useMahoBrowserShell({
        active: true,
        drawerOpen: false,
        activity,
        store: testStore,
      });
      return <>{elements.overlays}</>;
    }

    render(<ShellHarness testStore={store} />);
    await act(async () => {});

    // Cmd+Shift+L belongs to browser.searchSuggestions and must NOT trigger Lasso.
    fireEvent.keyDown(window, { key: "L", metaKey: true, shiftKey: true });
    expect(screen.queryByRole("dialog", { name: "Lasso selection" })).toBeNull();

    // Cmd+Shift+Y opens Lasso overlay as role="dialog".
    fireEvent.keyDown(window, { key: "Y", metaKey: true, shiftKey: true });
    expect(await screen.findByRole("dialog", { name: "Lasso selection" })).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "Lasso selection" })).toBeNull();

    // Cmd+J opens Inline Autocomplete as role="dialog" and refuses because active tab is Private.
    fireEvent.keyDown(window, { key: "j", metaKey: true });
    expect(await screen.findByRole("dialog", { name: "Inline autocomplete" })).toBeInTheDocument();
    expect(screen.getByTestId("maho-inline-autocomplete-blocked")).toHaveAttribute(
      "data-refusal-reason",
      "private-profile",
    );
  });
});
