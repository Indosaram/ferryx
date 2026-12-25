import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SupervisorChatSurfaceProps } from "../../components/supervisorChat/SupervisorChatSurface";
import type { SyncedMemoryDrawerProps } from "../../components/supervisorChat/SyncedMemoryDrawer";
import type { DecisionShelfItem } from "../chat/DockedDecisionShelf";
import { PhoneChatPanel } from "./PhoneChatPanel";
import { chatInputs, fakeMachine, json, THREAD } from "./phoneChatTestUtils";

const surface = vi.hoisted(() => ({ props: [] as SupervisorChatSurfaceProps[] }));
const drawer = vi.hoisted(() => ({ props: [] as SyncedMemoryDrawerProps[] }));

vi.mock("../../components/supervisorChat/SupervisorChatSurface", () => ({
  SupervisorChatSurface: (props: SupervisorChatSurfaceProps) => {
    surface.props.push(props);
    return (
      <div data-testid="chat-surface" data-thread={props.threadId ?? ""} data-queue={props.queueMachineLabel ?? ""}>
        {props.headerActions}
      </div>
    );
  },
}));
vi.mock("../../components/supervisorChat/SyncedMemoryDrawer", () => ({
  SyncedMemoryDrawer: (props: SyncedMemoryDrawerProps) => {
    drawer.props.push(props);
    return <div data-testid="memory-drawer" />;
  },
}));

const lastSurface = () => surface.props[surface.props.length - 1];

afterEach(() => {
  cleanup();
  surface.props.length = 0;
  drawer.props.length = 0;
});

const DETAIL = "GET /api/v1/supervisor/chat/threads/thr-123";

describe("PhoneChatPanel", () => {
  it("opens the deep-linked thread on the mobile surface and names the holder", async () => {
    const holder = fakeMachine("mach-holder", "Studio", { [DETAIL]: () => json(200, { thread: THREAD, turns: [], children: [] }) });
    const inputs = chatInputs([holder], "mach-holder");
    const { rerender } = render(<PhoneChatPanel chat={inputs} threadId="thr-123" variant="phone" />);

    expect(screen.getByTestId("chat-surface")).toHaveAttribute("data-thread", "thr-123");
    expect(lastSurface().variant).toBe("mobile");
    expect(screen.getByTestId("phone-chat-route")).toHaveTextContent("Running on Studio");
    await waitFor(() => expect(holder.requests).toContain(DETAIL));

    rerender(<PhoneChatPanel chat={inputs} threadId="thr-456" variant="phone" />);
    expect(screen.getByTestId("chat-surface")).toHaveAttribute("data-thread", "thr-456");
  });

  it("offers no control that moves the supervisor", () => {
    render(<PhoneChatPanel chat={chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder")} variant="wide" />);
    const panel = screen.getByTestId("phone-chat-panel");
    expect(within(panel).queryByRole("button", { name: /move|take over|run here|release/i })).toBeNull();
    expect(panel.textContent ?? "").not.toMatch(/move here/i);
  });

  it("names the standby holding the queue once the holder is unreachable", async () => {
    const holder = fakeMachine("mach-holder", "Studio", { [DETAIL]: () => "throw", "GET /api/v1/supervisor/chat/outbox": () => "throw" });
    const standby = fakeMachine("mach-standby", "Laptop", {
      "GET /api/v1/supervisor/chat/outbox": () =>
        json(200, { machineId: "mach-standby", entries: [{ requestId: "r", threadId: "thr-123", prompt: "p", originMachineId: "m", createdAt: "x", state: "queued" }] }),
    });
    render(<PhoneChatPanel chat={chatInputs([holder, standby], "mach-holder")} threadId="thr-123" variant="phone" />);

    await waitFor(() => expect(screen.getByTestId("phone-chat-route")).toHaveTextContent("Studio unreachable"));
    expect(lastSurface().holderUnavailableReason).toMatch(/Studio is unreachable/);
    await act(async () => {
      await lastSurface().client.outboxList();
    });
    expect(screen.getByTestId("phone-chat-route")).toHaveTextContent("Studio unreachable · 1 queued on Laptop");
    expect(screen.getByTestId("chat-surface")).toHaveAttribute("data-queue", "Laptop");
  });

  it("opens memory with a client that reaches a standby's memory", async () => {
    const holder = fakeMachine("mach-holder", "Studio", null);
    const standby = fakeMachine("mach-standby", "Laptop", {
      "GET /api/v1/supervisor/memories": () => json(200, { memories: [] }),
    });
    render(<PhoneChatPanel chat={chatInputs([holder, standby], "mach-holder")} variant="phone" />);

    fireEvent.click(screen.getByTestId("phone-chat-open-memory"));
    expect(await screen.findByTestId("memory-drawer")).toBeInTheDocument();
    const props = drawer.props[drawer.props.length - 1];
    expect(props.variant).toBe("mobile");
    expect(props.open).toBe(true);
    let read: Awaited<ReturnType<typeof props.client.queryMemories>> | undefined;
    await act(async () => {
      read = await props.client.queryMemories();
    });
    expect(read?.ok).toBe(true);
    expect(standby.requests).toEqual(["GET /api/v1/supervisor/memories"]);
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

  it("hands SupervisorChatSurface the shown bot's client and the decision shelf items", () => {
    const decisionItems: DecisionShelfItem[] = [
      { id: "ap-1", label: "Allow command?", kind: "approval", content: <button type="button">Approve</button> },
    ];

    render(
      <PhoneChatPanel
        chat={{ ...chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder"), botId: "work" }}
        variant="phone"
        decisionItems={decisionItems}
        active={false}
      />,
    );

    const props = lastSurface();
    expect(props.client.botId).toBe("work");
    expect(props.decisionItems).toEqual(decisionItems);
    expect(props.active).toBe(false);
  });

  it("uses desktop density and omits duplicate memory button in wide mode", () => {
    render(
      <PhoneChatPanel
        chat={chatInputs([fakeMachine("mach-holder", "Studio", {})], "mach-holder")}
        variant="wide"
        fill
      />,
    );

    expect(lastSurface().variant).toBe("desktop");
    expect(lastSurface().compact).toBe(true);
    expect(screen.queryByTestId("phone-chat-open-memory")).toBeNull();
    expect(screen.getByTestId("phone-chat-route")).toHaveTextContent("Running on Studio");
  });

  // The wide column fits few buttons: one more would push the menu, and Pause in it, out of the header.
  it("keeps harnesses and sub-threads in the menu of the wide header", async () => {
    const pause = vi.fn();
    const child = { ...THREAD, threadId: "thr-child", parentThreadId: "thr-123", title: "Changelog" };
    const holder = fakeMachine("mach-holder", "Studio", {
      [DETAIL]: () => json(200, { thread: THREAD, turns: [], children: [child] }),
    });
    render(
      <PhoneChatPanel
        chat={chatInputs([holder], "mach-holder")}
        threadId="thr-123"
        variant="wide"
        fill
        menuItems={[{ label: "Pause supervisor", onSelect: pause }]}
      />,
    );
    const header = within(screen.getByTestId("chat-surface"));
    fireEvent.click(header.getByRole("button", { name: "More supervisor actions" }));
    await header.findByRole("menuitem", { name: "Sub-threads (1)" });
    expect(header.getAllByRole("button")).toHaveLength(1);
    expect(header.getAllByRole("menuitem").map((item) => item.textContent)).toEqual(["Harnesses", "Sub-threads (1)", "Pause supervisor"]);
    fireEvent.click(header.getByRole("menuitem", { name: "Pause supervisor" }));
    expect(pause).toHaveBeenCalledTimes(1);
  });
});
