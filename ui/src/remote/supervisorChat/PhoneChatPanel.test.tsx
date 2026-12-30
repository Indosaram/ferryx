import { act, cleanup, fireEvent, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SupervisorChatSurfaceProps } from "../../components/supervisorChat/SupervisorChatSurface";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { PhoneChatPanel } from "./PhoneChatPanel";
import { usePhoneChatPresence } from "./phoneChatPresence";
import { chatInputs, fakeMachine, json } from "./phoneChatTestUtils";

const surface = vi.hoisted(() => ({ props: [] as SupervisorChatSurfaceProps[] }));

vi.mock("../../components/supervisorChat/SupervisorChatSurface", () => ({
  SupervisorChatSurface: (props: SupervisorChatSurfaceProps) => {
    surface.props.push(props);
    return (
      <div data-testid="chat-surface" data-thread={props.threadId ?? ""}>
        {props.headerActions}
      </div>
    );
  },
}));

const lastSurface = () => surface.props[surface.props.length - 1];

afterEach(() => {
  cleanup();
  surface.props.length = 0;
  window.localStorage.clear();
});

const DETAIL = "GET /api/v1/supervisor/chat/threads/thr-123";
/** Every pane-chat read and send (`supervisorSessions`, `supervisorPane`, ...). */
const PANE = "POST /api/v1/supervisor/chat/pane";

describe("PhoneChatPanel", () => {
  it("offers no control that moves the supervisor", () => {
    render(<PhoneChatPanel chat={chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder")} variant="wide" />);
    const panel = screen.getByTestId("phone-chat-panel");
    expect(within(panel).queryByRole("button", { name: /move|take over|run here|release/i })).toBeNull();
    expect(panel.textContent ?? "").not.toMatch(/move here/i);
  });

  it("says the holder is unreachable once a read finds it so", async () => {
    const holder = fakeMachine("mach-holder", "Studio", { [PANE]: () => "throw" });
    const standby = fakeMachine("mach-standby", "Laptop", {});
    render(<PhoneChatPanel chat={chatInputs([holder, standby], "mach-holder")} threadId="thr-123" variant="phone" />);
    // The chat surface (mocked here) reads its sessions as soon as it is drawn.
    await act(async () => void (await lastSurface().client.supervisorSessions()));

    await waitFor(() => expect(screen.getByTestId("phone-chat-route")).toHaveTextContent("Studio unreachable"));
    expect(lastSurface().holderUnavailableReason).toMatch(/can't reach Studio/);
    expect(standby.requests).toEqual([]);
  });

  it("lists harnesses read-only", async () => {
    const harness = {
      id: "h1",
      name: "Claude Code",
      kind: "claude_code",
      command: "claude",
      args: [],
      defaultModel: null,
      byok: { provider: "anthropic", envVar: "ANTHROPIC_API_KEY", configured: true },
      permissionMode: "supervised",
      enabled: true,
      available: true,
      createdAt: "x",
      updatedAt: "x",
    };
    const holder = fakeMachine("mach-holder", "Studio", { "GET /api/v1/supervisor/harnesses": () => json(200, { harnesses: [harness] }) });
    render(<PhoneChatPanel chat={chatInputs([holder], "mach-holder")} variant="phone" />);

    fireEvent.click(screen.getByTestId("phone-chat-open-harnesses"));
    const row = await screen.findByTestId("phone-chat-harness");
    expect(row).toHaveTextContent("Claude Code");
    expect(row).toHaveTextContent("ANTHROPIC_API_KEY set");
    expect(within(screen.getByTestId("phone-chat-harness-sheet")).queryByRole("textbox")).toBeNull();
  });

  it("opens the pane session a notification names, on the holder it names", () => {
    const voicePort = {} as VoiceCallPort;
    render(
      <PhoneChatPanel chat={chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder")} threadId="pane:release/r1" variant="phone" voicePort={voicePort} />,
    );
    expect(lastSurface()).toMatchObject({ threadId: "pane:release/r1", variant: "mobile", compact: false, hostId: "mach-holder", voicePort, readOnly: false });
    expect(lastSurface().holderUnavailableReason).toBeNull();
    expect(screen.getByTestId("phone-chat-route")).toHaveAttribute("data-reachable", "true");
    expect(screen.getByTestId("phone-chat-route")).toHaveTextContent("Studio");
  });

  it("tells in the chat that the holder is out of reach, and hands the surface the shown bot's client", async () => {
    const holder = fakeMachine("mach-holder", "Studio", { [DETAIL]: () => "throw" });
    render(<PhoneChatPanel chat={{ ...chatInputs([holder], "mach-holder"), botId: "work" }} variant="phone" fill active={false} />);
    expect(lastSurface().client.botId).toBe("work");
    expect(lastSurface().active).toBe(false);
    await act(async () => {
      await lastSurface().client.threadDetail("thr-123");
    });
    await waitFor(() => expect(lastSurface().feed?.map((entry) => entry.key)).toContain("route"));
    expect(lastSurface().holderUnavailableReason).not.toBeNull();
  });

  it("draws the desktop chat, compact, on a wide screen", () => {
    render(<PhoneChatPanel chat={chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder")} variant="wide" />);
    expect(lastSurface()).toMatchObject({ variant: "desktop", compact: true });
  });

  it("reads memory on the standby while the holder has no tunnel", async () => {
    const memories = "GET /api/v1/supervisor/memories";
    const standby = fakeMachine("mach-standby", "Laptop", { [memories]: () => json(200, { memories: [] }) });
    render(<PhoneChatPanel chat={chatInputs([fakeMachine("mach-holder", "Studio", null), standby], "mach-holder")} variant="phone" />);
    let read: Awaited<ReturnType<ReturnType<typeof lastSurface>["client"]["queryMemories"]>> | undefined;
    await act(async () => {
      read = await lastSurface().client.queryMemories({});
    });
    expect(read?.ok && read.value.answeredOn).toBe("Laptop");
    expect(standby.requests).toEqual([memories]);
  });

  it("counts the messages held on this device", async () => {
    const held = { session: "default", text: "ship it", request: { kind: "submit", requestId: "h1", params: { text: "ship it" } } };
    window.localStorage.setItem("ferryx.supervisorPane.outbox.default", JSON.stringify([held]));
    try {
      const holder = fakeMachine("mach-holder", "Studio", { [PANE]: () => "throw" });
      const presence = renderHook(() => usePhoneChatPresence());
      render(<PhoneChatPanel chat={chatInputs([holder], "mach-holder")} threadId="thr-123" variant="phone" />);
      await act(async () => void (await lastSurface().client.supervisorSessions()));
      await waitFor(() => expect(presence.result.current).toMatchObject({ queued: 1 }));
      await waitFor(() => expect(screen.getByTestId("phone-chat-route")).toHaveTextContent("Studio unreachable · 1 waiting here"));
    } finally {
      window.localStorage.removeItem("ferryx.supervisorPane.outbox.default");
    }
  });
});
