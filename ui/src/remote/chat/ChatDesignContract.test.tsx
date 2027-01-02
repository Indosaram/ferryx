import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { ChatDensityProvider, chatDensityClasses, type ChatDensity } from "./ChatDensityContext";
import { ChatHostRefusalBanner } from "./ChatHostRefusalBanner";
import { DockedDecisionShelf, type DecisionShelfItem } from "./DockedDecisionShelf";
import { ReferencePartList, ToolCallCard } from "./MobileChatComponents";
import { MobileChatComposer } from "./MobileChatComposer";
import { MobileChatWorkspace } from "./MobileChatWorkspace";
import { ComposerPrimaryControls } from "./composer/ComposerPrimaryControls";
import { assertChatThemeHooks } from "./chatThemeHookAudit";
import type { ReferenceComposerCapabilities } from "./referenceTypes";

afterEach(cleanup);

const CAPABILITIES: ReferenceComposerCapabilities = {
  models: { current: "opus", choices: [{ id: "opus", label: "Opus 5.5", efforts: ["low", "high"] }], apply: "command" },
  options: [{ id: "sandbox", label: "Sandbox", values: ["on", "off"], current: "on", apply: "command" }],
  slashCommands: [],
  followUp: { queue: false, steer: false },
};

function everyControl(density: ChatDensity) {
  return render(
    <ChatDensityProvider value={density}>
      <MobileChatComposer
        onSend={vi.fn()}
        composerCapabilities={CAPABILITIES}
        permissionControl={{ modes: ["supervised", "full-access"], current: "supervised", onChange: vi.fn() }}
        executionModeControl={{ modes: ["plan", "act"], current: "act", onChange: vi.fn() }}
        thinkingControl={{ levels: ["low", "high"], current: "low", onChange: vi.fn() }}
      />
    </ChatDensityProvider>,
  );
}

describe("chat design contract", () => {
  it.each(["desktop", "mobile"] as const)("draws every composer setting without a native select (%s)", (density) => {
    everyControl(density);
    expect(document.querySelectorAll("select")).toHaveLength(0);
    for (const pill of ["composer-model-pill", "composer-mode-pill", "composer-tune-pill"]) {
      fireEvent.click(screen.getByTestId(pill));
      expect(document.querySelectorAll("select")).toHaveLength(0);
      fireEvent.click(screen.getByTestId(pill));
    }
  });

  it("opens desktop pill popovers from their own side that leave the native terminal drawing", () => {
    everyControl("desktop");
    for (const pill of ["composer-model-pill", "composer-mode-pill", "composer-tune-pill"]) {
      fireEvent.click(screen.getByTestId(pill));
      const popover = screen.getByTestId(`${pill}-popover`);
      expect(popover).toHaveAttribute("data-native-terminal-yield", "off");
      // Access opens from the left of the toolbar, the model and its level from the right.
      expect(popover).toHaveAttribute("data-align", pill === "composer-mode-pill" ? "start" : "end");
      // The composer footer scrolls: a menu drawn inside it is cut off.
      expect(screen.getByTestId("mobile-chat-composer")).not.toContainElement(popover);
      fireEvent.click(screen.getByTestId(pill));
    }
  });

  it.each(["composer-model-pill", "composer-mode-pill", "composer-tune-pill"])(
    "opens the mobile %s sheet outside the control row that clips its contents",
    (pill) => {
      const { container } = everyControl("mobile");
      container.classList.add("remote-app-root");
      fireEvent.click(screen.getByTestId(pill));
      const sheet = screen.getByTestId(`${pill}-sheet`);
      expect(screen.getByTestId("composer-session-options").parentElement).not.toContainElement(sheet);
      expect(sheet.parentElement).toBe(container);
    },
  );

  /** Both densities share one row: attach and access on the left, the model beside send on the right. */
  function expectGroups() {
    const attach = screen.getByTestId("attach-file-button");
    const model = screen.getByTestId("composer-session-options").parentElement;
    expect(screen.getByTestId("composer-access-options").parentElement).toContainElement(attach);
    expect(model).not.toContainElement(attach);
    expect(model).toContainElement(screen.getByTestId("send-button"));
  }

  it("keeps mobile composer controls at touch size and desktop ones compact and quiet", () => {
    everyControl("mobile");
    const mobileForm = screen.getByTestId("mobile-chat-composer");
    const mobileHost = mobileForm.querySelector('[data-slot="composer-host"]');
    const mobilePill = screen.getByTestId("composer-model-pill");
    expect(mobileForm).toHaveClass("max-w-[60rem]", "bg-chat-composer-panel", "rounded-xl");
    expect(mobileHost).toHaveClass("rounded-[20px]");
    expect(mobilePill).toHaveClass("min-h-11", "min-w-11", "rounded-full");
    expect(screen.getByTestId("chat-composer-textarea")).toHaveClass("text-base");
    expectGroups();
    cleanup();

    everyControl("desktop");
    const desktopForm = screen.getByTestId("mobile-chat-composer");
    const desktopHost = desktopForm.querySelector('[data-slot="composer-host"]');
    const desktopPill = screen.getByTestId("composer-model-pill");
    expect(desktopForm).toHaveClass("max-w-[46rem]");
    expect(desktopForm).not.toHaveClass("max-w-[60rem]");
    expect(desktopForm).not.toHaveClass("bg-chat-composer-panel");
    expect(desktopHost).toHaveClass("rounded-2xl");
    expect(desktopPill).toHaveClass("h-7", "text-[13px]", "bg-transparent", "text-chat-foreground-secondary");
    expect(screen.getByTestId("chat-composer-textarea")).toHaveClass("text-sm");
    expect(screen.getByTestId("attach-file-button")).toHaveClass("size-7");
    expect(screen.getByTestId("send-button")).toHaveClass("size-8");
    expectGroups();
  });

  it("matches t3code desktop column, header hierarchy, and recorded token usage while preserving mobile", () => {
    const messages = [
      { id: "u1", role: "user" as const, content: "Check usage", timestamp: 1 },
      {
        id: "a1",
        role: "assistant" as const,
        content: "Done.",
        timestamp: 2,
        referenceMeta: {
          provider: "claude" as const,
          model: "opus",
          usage: { inputTokens: 1200, outputTokens: 400 },
        },
      },
    ];

    render(
      <ChatDensityProvider value="desktop">
        <MobileChatWorkspace
          messages={messages}
          onSendMessage={vi.fn()}
          headerTitle="Refactor pane"
          headerSubtitle="/repo/ferryx"
          workspaceLabel="ferryx"
        />
      </ChatDensityProvider>,
    );

    expect(screen.getByTestId("chat-reading-column")).toHaveClass("max-w-[46rem]");
    expect(screen.getByTestId("mobile-chat-composer")).toHaveClass("max-w-[46rem]");
    expect(screen.getByTestId("mobile-chat-header")).toHaveClass("h-10", "px-3");
    const subtitle = screen.getByTestId("chat-header-subtitle");
    const title = screen.getByText("Refactor pane");
    expect(
      subtitle.compareDocumentPosition(title) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(subtitle).toHaveClass("min-w-0", "shrink", "truncate");
    expect(title).toHaveClass("min-w-10", "flex-1", "truncate");
    expect(screen.getByTestId("composer-context-ring").title).toContain("opus · 1200 in · 400 out");
    cleanup();

    render(
      <MobileChatWorkspace
        messages={messages}
        onSendMessage={vi.fn()}
        headerTitle="Refactor pane"
        headerSubtitle="/repo/ferryx"
        workspaceLabel="ferryx"
      />,
    );
    expect(screen.getByTestId("chat-reading-column")).toHaveClass("max-w-[780px]");
    expect(screen.getByTestId("mobile-chat-header")).toHaveClass("px-1", "py-1");
    expect(screen.getByTestId("chat-header-subtitle")).toHaveClass("font-mono", "text-xs");
    expect(screen.getByTestId("composer-context-ring").title).toContain("opus · 1200 in · 400 out");
  });

  it("keeps ToolCallCard expanded panels flat indented on desktop and bordered on mobile", () => {
    render(
      <ChatDensityProvider value="desktop">
        <ToolCallCard toolName="bash" command="cargo test" output="ok" />
      </ChatDensityProvider>,
    );
    fireEvent.click(screen.getByTestId("work-row"));
    const desktopPanel = screen.getByTestId("work-row-output").parentElement;
    expect(desktopPanel).toHaveClass("border-l-2", "border-chat-border", "pl-3");
    expect(desktopPanel).not.toHaveClass("rounded-lg");
    expect(desktopPanel).not.toHaveClass("border");
    expect(desktopPanel).not.toHaveClass("bg-chat-surface");
    cleanup();

    render(<ToolCallCard toolName="bash" command="cargo test" output="ok" />);
    fireEvent.click(screen.getByTestId("work-row"));
    const mobilePanel = screen.getByTestId("work-row-output").parentElement;
    expect(mobilePanel).toHaveClass("rounded-lg", "border", "border-chat-border", "bg-chat-surface", "px-3", "py-2");
    expect(mobilePanel).not.toHaveClass("border-l-2");
  });

  it("uses compact desktop sizing on DockedDecisionShelf while preserving mobile touch targets", () => {
    const items: readonly DecisionShelfItem[] = [
      { id: "a", label: "Allow command?", content: <button type="button">Allow</button> },
      { id: "b", label: "Pick a plan", content: <button type="button">Plan A</button> },
    ];

    render(
      <ChatDensityProvider value="desktop">
        <DockedDecisionShelf items={items} />
      </ChatDensityProvider>,
    );
    expect(screen.getByTestId("decision-shelf")).toHaveClass("max-w-[46rem]");
    expect(screen.getByTestId("decision-shelf")).not.toHaveClass("max-w-[780px]");
    expect(screen.getByTestId("decision-shelf-prev")).toHaveClass("size-7");
    expect(screen.getByTestId("decision-shelf-next")).toHaveClass("size-7");
    expect(screen.getByTestId("decision-shelf-later")).toHaveClass("h-7", "text-xs");
    expect(screen.getByTestId("decision-shelf-later")).not.toHaveClass("min-h-11");
    fireEvent.click(screen.getByTestId("decision-shelf-later"));
    expect(screen.getByTestId("decision-shelf-folded")).toHaveClass("min-h-9", "px-3", "text-xs");
    expect(screen.getByTestId("decision-shelf-show")).toHaveClass("h-7", "text-xs");
    expect(screen.getByTestId("decision-shelf-show")).not.toHaveClass("min-h-11");
    cleanup();

    render(<DockedDecisionShelf items={items} />);
    expect(screen.getByTestId("decision-shelf")).toHaveClass("max-w-[780px]");
    expect(screen.getByTestId("decision-shelf")).not.toHaveClass("max-w-[46rem]");
    expect(screen.getByTestId("decision-shelf-prev")).toHaveClass("size-11");
    expect(screen.getByTestId("decision-shelf-next")).toHaveClass("size-11");
    expect(screen.getByTestId("decision-shelf-later")).toHaveClass("min-h-11");
    fireEvent.click(screen.getByTestId("decision-shelf-later"));
    expect(screen.getByTestId("decision-shelf-folded")).toHaveClass("min-h-10", "px-3.5", "text-[13px]");
    expect(screen.getByTestId("decision-shelf-show")).toHaveClass("min-h-11");
  });

  it("sizes ComposerPrimaryControls follow-up and refusal buttons compactly on desktop and touch-sized on mobile", () => {
    const baseProps = {
      disabled: false,
      canSubmit: true,
      answersWaitingPrompt: false,
      showsSend: false,
      showsInterrupt: false,
      offersQueue: true,
      offersSteer: true,
      primaryFollowUp: "queue" as const,
      stopInPrimarySlot: false,
      stopButton: null,
      handleSend: vi.fn(),
      handleQueue: vi.fn(),
      handleSteer: vi.fn(),
      dictationAvailable: true,
      dictating: false,
      dictationSuspended: false,
      toggleDictation: vi.fn(),
    };

    render(
      <ChatDensityProvider value="desktop">
        <ComposerPrimaryControls {...baseProps} density="desktop" />
        <ChatHostRefusalBanner
          refusal={{ hostId: "h1", hostLabel: "studio", cause: "repairRequired" }}
          onRetry={vi.fn()}
          onShowTerminal={vi.fn()}
        />
        <ReferencePartList
          parts={[{ kind: "tool", name: "bash", summary: "", input: "ls", output: "ok", status: "completed" }]}
        />
      </ChatDensityProvider>,
    );
    expect(screen.getByTestId("queue-follow-up-button")).toHaveClass("h-7", "text-xs");
    expect(screen.getByTestId("dictation-mic-button")).toHaveClass("size-7");
    expect(screen.getByTestId("chat-host-refusal-retry")).toHaveClass("min-h-7", "text-xs");
    expect(screen.queryByTestId("chat-host-refusal-terminal")).toBeNull();
    fireEvent.click(screen.getByTestId("work-row"));
    expect(screen.getByTestId("reference-tool-output").parentElement).toHaveClass("border-l-2", "border-chat-border", "pl-3");
    cleanup();

    render(
      <ChatDensityProvider value="mobile">
        <ComposerPrimaryControls {...baseProps} density="mobile" />
        <ChatHostRefusalBanner
          refusal={{ hostId: "h1", hostLabel: "studio", cause: "repairRequired" }}
          onRetry={vi.fn()}
          onShowTerminal={vi.fn()}
        />
      </ChatDensityProvider>,
    );
    expect(screen.getByTestId("queue-follow-up-button")).toHaveClass("h-11", "text-sm");
    expect(screen.getByTestId("dictation-mic-button")).toHaveClass("size-11");
    expect(screen.getByTestId("chat-host-refusal-retry")).toHaveClass("min-h-11", "text-sm");
    expect(screen.queryByTestId("chat-host-refusal-terminal")).toBeNull();
    cleanup();

    render(
      <ChatDensityProvider value="desktop">
        <ChatHostRefusalBanner
          refusal={{ hostId: "h1", hostLabel: "studio", cause: "unreachable" }}
          onRetry={vi.fn()}
          onShowTerminal={vi.fn()}
        />
      </ChatDensityProvider>,
    );
    expect(screen.getByTestId("chat-host-refusal")).toHaveAttribute("role", "status");
    expect(screen.getByTestId("chat-host-refusal")).toHaveTextContent("Reconnecting…");
    expect(screen.queryByTestId("chat-host-refusal-retry")).toBeNull();
    expect(screen.queryByTestId("chat-host-refusal-terminal")).toBeNull();
  });

  it("exports single-source density classes with desktop parity and mobile guard values", () => {
    const desktop = chatDensityClasses("desktop");
    const mobile = chatDensityClasses("mobile");
    expect("gutter" in desktop).toBe(false);
    expect("gutter" in mobile).toBe(false);
    expect(desktop.columnWidth).toBe("max-w-[46rem]");
    expect(desktop.prose).toBe("text-sm leading-relaxed");
    expect(desktop.userRow).toBe("max-w-[80%]");
    expect(desktop.userBubble).not.toContain("border");
    expect(desktop.userBubble).toContain("rounded-2xl");
    expect(desktop.userBubble).toContain("text-sm");
    expect(desktop.header).toBe("h-10 px-3");
    expect(desktop.messageActionsPinned).toBe("opacity-100");
    expect(desktop.toolCallBody).toBe("border-l-2 border-chat-border pl-3");
    expect(desktop.decisionShelfAction).toBe("h-7 text-xs");
    expect(desktop.decisionShelfPagerButton).toBe("size-7");
    expect(desktop.suggestionRow).toBe("min-h-8 text-xs");

    expect(mobile.columnWidth).toBe("max-w-[780px]");
    expect(mobile.prose).toBe("text-base leading-[1.6]");
    expect(mobile.userRow).toBe("max-w-[88%]");
    expect(mobile.userBubble).toContain("border-chat-border/50");
    expect(mobile.userBubble).toContain("text-base");
    expect(mobile.input).toContain("text-base");
    expect(mobile.messageActionsPinned).toBe("");
    expect(mobile.toolCallBody).toBe("rounded-lg border border-chat-border bg-chat-surface px-3 py-2");
    expect(mobile.decisionShelfAction).toBe("min-h-11");
    expect(mobile.decisionShelfPagerButton).toBe("size-11");
    expect(mobile.suggestionRow).toBe("min-h-11 text-sm");
  });

  it("carries every chat theme hook a t3code theme targets", () => {
    const { container } = render(
      <MobileChatWorkspace
        messages={[
          { id: "u1", role: "user", content: "Add a metrics endpoint", timestamp: 1 },
          { id: "a1", role: "assistant", content: "Done. See **metrics.ts**.", timestamp: 2 },
        ]}
        onSendMessage={vi.fn()}
      />,
    );
    expect(assertChatThemeHooks(container)).toEqual([]);
  });

  it("names the desktop density on the conversation surface", () => {
    render(
      <ChatDensityProvider value="desktop">
        <MobileChatWorkspace messages={[]} onSendMessage={vi.fn()} />
      </ChatDensityProvider>,
    );
    expect(screen.getByTestId("mobile-chat-workspace")).toHaveAttribute("data-chat-density", "desktop");
  });
});
