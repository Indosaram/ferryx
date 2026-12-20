import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { ChatDensityProvider, type ChatDensity } from "./ChatDensityContext";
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

  it("keeps mobile composer controls at touch size and desktop ones compact", () => {
    everyControl("mobile");
    expect(screen.getByTestId("composer-model-pill")).toHaveClass("min-h-11");
    expect(screen.getByTestId("chat-composer-textarea")).toHaveClass("text-base");
    cleanup();
    everyControl("desktop");
    expect(screen.getByTestId("composer-model-pill")).toHaveClass("h-7");
    expect(screen.getByTestId("chat-composer-textarea")).toHaveClass("text-[13.5px]");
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
