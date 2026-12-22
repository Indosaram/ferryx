import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { ChatDensityProvider, chatDensityClasses, type ChatDensity } from "./ChatDensityContext";
import { MobileChatComposer } from "./MobileChatComposer";
import { MobileChatWorkspace } from "./MobileChatWorkspace";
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
        agentControl={{ agents: ["claude"], current: "claude", onChange: vi.fn() }}
        thinkingControl={{ levels: ["low", "high"], current: "low", onChange: vi.fn() }}
        fastModeControl={{ enabled: false, onChange: vi.fn() }}
        additionalDirsControl={{ dirs: ["/repo"], onAdd: vi.fn(), onRemove: vi.fn() }}
        queueModeControl={{ steeringMode: "all", followUpMode: "all", onChangeSteering: vi.fn(), onChangeFollowUp: vi.fn() }}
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

  it("opens desktop pill popovers that leave the native terminal drawing", () => {
    everyControl("desktop");
    for (const pill of ["composer-model-pill", "composer-mode-pill", "composer-tune-pill"]) {
      fireEvent.click(screen.getByTestId(pill));
      expect(screen.getByTestId(`${pill}-popover`)).toHaveAttribute("data-native-terminal-yield", "off");
      fireEvent.click(screen.getByTestId(pill));
    }
  });

  it("keeps mobile composer controls at touch size and desktop ones compact and quiet", () => {
    everyControl("mobile");
    const mobileForm = screen.getByTestId("mobile-chat-composer");
    const mobileHost = mobileForm.querySelector('[data-slot="composer-host"]');
    const mobilePill = screen.getByTestId("composer-model-pill");
    expect(mobileForm).toHaveClass("max-w-[60rem]", "bg-chat-composer-panel", "rounded-xl");
    expect(mobileHost).toHaveClass("rounded-[20px]");
    expect(mobilePill).toHaveClass("min-h-11", "rounded-full", "bg-chat-surface-raised");
    expect(screen.getByTestId("chat-composer-textarea")).toHaveClass("text-base");
    // Mobile keeps session options beside the attach button on the left.
    expect(screen.getByTestId("composer-session-options").parentElement).toContainElement(
      screen.getByTestId("attach-file-button"),
    );
    cleanup();

    everyControl("desktop");
    const desktopForm = screen.getByTestId("mobile-chat-composer");
    const desktopHost = desktopForm.querySelector('[data-slot="composer-host"]');
    const desktopPill = screen.getByTestId("composer-model-pill");
    expect(desktopForm).toHaveClass("max-w-[46rem]");
    expect(desktopForm).not.toHaveClass("max-w-[60rem]");
    expect(desktopForm).not.toHaveClass("bg-chat-composer-panel");
    expect(desktopHost).toHaveClass("rounded-2xl");
    expect(desktopPill).toHaveClass("h-7", "text-xs", "bg-transparent", "text-chat-foreground-secondary");
    expect(screen.getByTestId("chat-composer-textarea")).toHaveClass("text-sm");
    expect(screen.getByTestId("attach-file-button")).toHaveClass("size-7");
    expect(screen.getByTestId("send-button")).toHaveClass("size-8");
    // Desktop follows t3code order: attach on the left, options right-aligned beside primary actions.
    expect(screen.getByTestId("composer-session-options").parentElement).not.toContainElement(
      screen.getByTestId("attach-file-button"),
    );
    expect(screen.getByTestId("composer-session-options").parentElement).toContainElement(
      screen.getByTestId("send-button"),
    );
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
          onOpenTerminal={vi.fn()}
          headerTitle="Refactor pane"
          headerSubtitle="/repo/ferryx"
          workspaceLabel="ferryx"
        />
      </ChatDensityProvider>,
    );

    expect(screen.getByTestId("chat-reading-column")).toHaveClass("max-w-[46rem]");
    expect(screen.getByTestId("mobile-chat-composer")).toHaveClass("max-w-[46rem]");
    expect(screen.getByTestId("mobile-chat-header")).toHaveClass("h-11", "px-3");
    const subtitle = screen.getByTestId("chat-header-subtitle");
    const title = screen.getByText("Refactor pane");
    expect(
      subtitle.compareDocumentPosition(title) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(screen.getByTestId("open-terminal-button").parentElement).toHaveClass("h-7", "text-xs");
    const usage = screen.getByTestId("chat-token-usage");
    expect(usage).toHaveTextContent("1.6k tok");
    expect(usage).toHaveAttribute("title", "opus · 1200 in · 400 out");
    cleanup();

    render(
      <MobileChatWorkspace
        messages={messages}
        onSendMessage={vi.fn()}
        onOpenTerminal={vi.fn()}
        headerTitle="Refactor pane"
        headerSubtitle="/repo/ferryx"
        workspaceLabel="ferryx"
      />,
    );
    expect(screen.getByTestId("chat-reading-column")).toHaveClass("max-w-[780px]");
    expect(screen.getByTestId("mobile-chat-header")).toHaveClass("px-1", "py-1");
    expect(screen.getByTestId("chat-header-subtitle")).toHaveClass("font-mono", "text-xs");
    expect(screen.getByTestId("open-terminal-button").parentElement).toHaveClass("h-11", "text-[13px]");
    expect(screen.queryByTestId("chat-token-usage")).not.toBeInTheDocument();
  });

  it("exports single-source density classes with desktop parity and mobile guard values", () => {
    const desktop = chatDensityClasses("desktop");
    const mobile = chatDensityClasses("mobile");
    expect(desktop.columnWidth).toBe("max-w-[46rem]");
    expect(desktop.prose).toBe("text-sm leading-relaxed");
    expect(desktop.userRow).toBe("max-w-[80%]");
    expect(desktop.userBubble).not.toContain("border");
    expect(desktop.userBubble).toContain("rounded-2xl");
    expect(desktop.userBubble).toContain("text-sm");
    expect(desktop.header).toBe("h-11 px-3");

    expect(mobile.columnWidth).toBe("max-w-[780px]");
    expect(mobile.prose).toBe("text-base leading-[1.6]");
    expect(mobile.userRow).toBe("max-w-[88%]");
    expect(mobile.userBubble).toContain("border-chat-border/50");
    expect(mobile.userBubble).toContain("text-base");
    expect(mobile.input).toContain("text-base");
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
