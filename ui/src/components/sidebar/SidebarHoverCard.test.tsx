import "@testing-library/jest-dom/vitest";
import { DndContext, DragOverlay, KeyboardSensor, useDraggable, useSensor, useSensors } from "@dnd-kit/core";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useNativeTerminalVisibilityState, resetNativeTerminalVisibilityForTests } from "../../lib/nativeTerminalVisibility";
import { RemoteSidebar } from "../../remote/RemoteSidebar";
import { sidebarModelFixture } from "../../remote/remoteSidebarTestUtils";
import { SidebarWorktreeRow } from "./SidebarWorktreeRow";
import { setNativeTerminalDomOverlayInput } from "../../lib/tauri";
import {
  SidebarHoverCardDndMonitor,
  SidebarHoverCardProvider,
  useSidebarHoverCardTrigger,
  type SidebarHoverPreload,
} from "./SidebarHoverCard";

const platform = vi.hoisted(() => ({ mac: false }));
vi.mock("../../lib/shortcuts", () => ({ isMacShortcutPlatform: () => platform.mac }));
vi.mock("../../lib/tauri", () => ({ setNativeTerminalDomOverlayInput: vi.fn().mockResolvedValue(undefined) }));

const resizeCallbacks = new Set<ResizeObserverCallback>();
let boundaryWidth = 240;
class BoundaryObserver {
  constructor(readonly callback: ResizeObserverCallback) { resizeCallbacks.add(callback); }
  observe() {}
  unobserve() {}
  disconnect() { resizeCallbacks.delete(this.callback); }
}

function Trigger({ id = "first", disabled = false, onPreload }: { id?: string; disabled?: boolean; onPreload?: SidebarHoverPreload }) {
  const props = useSidebarHoverCardTrigger({ id, disabled, onPreload, payload: {
    title: `${id} full name`, hostLabel: "Build machine", hostPlatform: "linux",
    hostConnectivity: "online", activityLabel: "Running", detail: `/repo/${id}/full/path`,
  } });
  return <button {...props}>{id}</button>;
}
function Visibility() {
  const state = useNativeTerminalVisibilityState();
  return <output data-testid="visibility">{JSON.stringify(state)}</output>;
}
function Harness({ disabled = false, nested = false }: { disabled?: boolean; nested?: boolean }) {
  const rows = <><Trigger /><Trigger id="second" /><Trigger id="overlay" disabled /><Visibility /></>;
  return <SidebarHoverCardProvider disabled={disabled}><div data-sidebar-boundary="true">
    {nested ? <SidebarHoverCardProvider>{rows}</SidebarHoverCardProvider> : rows}
  </div></SidebarHoverCardProvider>;
}
function PreloadHarness({ first, second, disabled = false }: { first: SidebarHoverPreload; second: SidebarHoverPreload; disabled?: boolean }) {
  return <SidebarHoverCardProvider disabled={disabled}><div data-sidebar-boundary="true">
    <Trigger onPreload={first} /><Trigger id="second" onPreload={second} /><Visibility />
  </div></SidebarHoverCardProvider>;
}
function keyboardFocus(button: HTMLElement) {
  fireEvent.keyDown(document, { key: "Tab" });
  fireEvent.focus(button);
}
function hover(button: HTMLElement, pointerType = "mouse") {
  fireEvent.pointerEnter(button, { pointerType });
}

beforeEach(() => {
  boundaryWidth = 240;
  vi.useFakeTimers();
  vi.stubGlobal("ResizeObserver", BoundaryObserver);
  // jsdom does not implement PointerEvent on every supported version.
  class TestPointerEvent extends MouseEvent {
    readonly pointerType: string;
    constructor(type: string, init: PointerEventInit = {}) { super(type, init); this.pointerType = init.pointerType ?? "mouse"; }
  }
  vi.stubGlobal("PointerEvent", TestPointerEvent);
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
    const box = this.hasAttribute("data-sidebar-boundary")
      ? { x: 100, y: 0, width: boundaryWidth, height: 700 }
      : this.getAttribute("role") === "tooltip" ? { x: 0, y: 0, width: 224, height: 100 }
      : { x: 330, y: window.innerHeight - 35, width: 10, height: 25 };
    return { ...box, left: box.x, top: box.y, right: box.x + box.width, bottom: box.y + box.height, toJSON: () => box };
  });
});
afterEach(() => {
  cleanup();
  resetNativeTerminalVisibilityForTests();
  resizeCallbacks.clear();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("shared sidebar hover card", () => {
  it("waits exactly 400ms, shares one nested portal, and reopens adjacent rows while warm", () => {
    render(<Harness nested />);
    const first = screen.getByRole("button", { name: "first" });
    const second = screen.getByRole("button", { name: "second" });
    hover(first);
    act(() => vi.advanceTimersByTime(399));
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    act(() => vi.advanceTimersByTime(1));
    expect(screen.getAllByRole("tooltip")).toHaveLength(1);
    expect(first).toHaveAttribute("aria-describedby", screen.getByRole("tooltip").id);
    fireEvent.pointerLeave(first);
    expect(first).not.toHaveAttribute("aria-describedby");
    act(() => vi.advanceTimersByTime(399));
    hover(second);
    expect(screen.getByRole("tooltip")).toHaveTextContent("second full name");
    fireEvent.pointerLeave(second);
    act(() => vi.advanceTimersByTime(401));
    hover(first);
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
  });

  it("opens on Tab focus immediately, not touch or mouse click focus", () => {
    render(<Harness />);
    const first = screen.getByRole("button", { name: "first" });
    hover(first, "touch");
    fireEvent.pointerDown(first, { pointerType: "touch" });
    fireEvent.focus(first);
    act(() => vi.advanceTimersByTime(400));
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    fireEvent.pointerDown(first, { pointerType: "mouse" });
    fireEvent.focus(first);
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    vi.spyOn(first, "matches").mockReturnValue(false);
    keyboardFocus(first);
    expect(screen.getByRole("tooltip")).toHaveTextContent("/repo/first/full/path");
    fireEvent.blur(first);
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
  });

  it("keeps a stale grouped-touch row focusable without selecting it", () => {
    const model = sidebarModelFixture([{ workspaceId: "repo", slug: "stale" }]);
    model.projects[0]!.worktrees[0]!.stale = true;
    const onSelect = vi.fn();
    render(<RemoteSidebar density="touch" groupedTouch pending={null} view="worktrees" onSelect={onSelect}
      sections={[{ machineId: "remote", label: "Remote", platform: "linux", state: "offline", model, signals: {}, error: null }]} />);
    const row = screen.getByRole("button", { name: /stale Out of date/ });
    expect(row).toHaveAttribute("aria-disabled", "true");
    expect(row).not.toBeDisabled();
    keyboardFocus(row);
    expect(screen.getByRole("tooltip")).toHaveTextContent("Out of date");
    fireEvent.click(row);
    expect(onSelect).not.toHaveBeenCalled();
  });

  it("measures width and clamps horizontally to the sidebar and vertically above the trigger", () => {
    render(<Harness />);
    keyboardFocus(screen.getByRole("button", { name: "first" }));
    const card = screen.getByRole("tooltip");
    const left = Number.parseFloat(card.style.left);
    const width = Number.parseFloat(card.style.width);
    const top = Number.parseFloat(card.style.top);
    expect(width).toBe(224);
    expect(left).toBe(108);
    expect(left + width).toBeLessThanOrEqual(332);
    expect(top).toBe(window.innerHeight - 139);
    expect(top).toBeGreaterThanOrEqual(8);
    expect(top + 100).toBeLessThanOrEqual(window.innerHeight - 8);
    expect(card).toHaveClass("max-h-[45vh]", "overflow-hidden");
  });

  it.each([true, false])("does not yield terminal visibility or input (macOS=%s)", async (mac) => {
    platform.mac = mac;
    render(<Harness />);
    await act(async () => { keyboardFocus(screen.getByRole("button", { name: "first" })); });
    expect(screen.getByRole("tooltip")).toBeInTheDocument();
    expect(JSON.parse(screen.getByTestId("visibility").textContent!)).toEqual({ visible: true, interactive: true });
  });

  it.each(["scroll", "escape", "resize", "boundary resize"])("dismisses on %s and cancels pending dwell", (event) => {
    render(<Harness />);
    const first = screen.getByRole("button", { name: "first" });
    const invalidate = () => {
      if (event === "scroll") fireEvent.scroll(first.closest("div")!);
      if (event === "escape") fireEvent.keyDown(document, { key: "Escape" });
      if (event === "resize") fireEvent(window, new Event("resize"));
      if (event === "boundary resize") act(() => {
        boundaryWidth -= 10;
        for (const callback of [...resizeCallbacks]) callback([], {} as ResizeObserver);
      });
    };
    keyboardFocus(first);
    invalidate();
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    hover(first);
    invalidate();
    act(() => vi.advanceTimersByTime(400));
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
  });

  it("never opens disabled triggers or providers, and dismisses when disabled or unmounted", () => {
    const view = render(<Harness />);
    keyboardFocus(screen.getByRole("button", { name: "overlay" }));
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    keyboardFocus(screen.getByRole("button", { name: "first" }));
    view.rerender(<Harness disabled />);
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    hover(screen.getByRole("button", { name: "first" }));
    act(() => vi.advanceTimersByTime(400));
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    view.rerender(<Harness />);
    keyboardFocus(screen.getByRole("button", { name: "first" }));
    view.unmount();
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
  });

  it("dismisses on pointer down and cancels dwell when its trigger unmounts", () => {
    const view = render(<Harness />);
    const first = screen.getByRole("button", { name: "first" });
    keyboardFocus(first);
    fireEvent.pointerDown(first, { pointerType: "mouse" });
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    hover(first);
    view.rerender(<SidebarHoverCardProvider><div data-sidebar-boundary="true" /></SidebarHoverCardProvider>);
    act(() => vi.advanceTimersByTime(400));
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
  });

  it("does not open without a sidebar boundary or a provider", () => {
    const view = render(<SidebarHoverCardProvider><Trigger /></SidebarHoverCardProvider>);
    keyboardFocus(screen.getByRole("button"));
    hover(screen.getByRole("button"));
    act(() => vi.advanceTimersByTime(400));
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    view.rerender(<Trigger />);
    keyboardFocus(screen.getByRole("button"));
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
  });

  it("removes all native titles from hover-carded worktree buttons and their slots", () => {
    render(<SidebarHoverCardProvider><div data-sidebar-boundary="true"><SidebarWorktreeRow
      node={{ label: "Full worktree name", path: "/repo/path", hostLabel: "Remote", hostPlatform: "windows", hostConnectivity: "ssh", stale: false }}
      live={{ active: false, slot: "working", supervisorTyping: false }}
    /></div></SidebarHoverCardProvider>);
    const row = screen.getByRole("button");
    expect(row).not.toHaveAttribute("title");
    expect(row.querySelector("[title]")).toBeNull();
    keyboardFocus(row);
    expect(screen.getByRole("tooltip")).toHaveTextContent("SSH");
  });
});

describe("50ms hover preload", () => {
  it("fires one data preload at exactly 50ms and never attaches a native surface", () => {
    const release = vi.fn();
    const first = vi.fn<SidebarHoverPreload>(() => release);
    render(<PreloadHarness first={first} second={vi.fn()} />);
    // <Visibility /> subscribes on mount and reports the initial `false` owner state once.
    vi.mocked(setNativeTerminalDomOverlayInput).mockClear();
    const row = screen.getByRole("button", { name: "first" });
    hover(row);
    act(() => vi.advanceTimersByTime(49));
    expect(first).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(1));
    expect(first).toHaveBeenCalledOnce();
    const signal = first.mock.calls[0][0];
    expect(signal.aborted).toBe(false);
    act(() => vi.advanceTimersByTime(400));
    expect(first).toHaveBeenCalledOnce();
    expect(JSON.parse(screen.getByTestId("visibility").textContent!)).toEqual({ visible: true, interactive: true });
    expect(setNativeTerminalDomOverlayInput).not.toHaveBeenCalled();
    fireEvent.pointerLeave(row);
    expect(signal.aborted).toBe(true);
    expect(release).toHaveBeenCalledOnce();
  });

  it("cancels row A when the pointer reaches row B within 30ms so only B preloads", () => {
    const first = vi.fn<SidebarHoverPreload>();
    const second = vi.fn<SidebarHoverPreload>();
    render(<PreloadHarness first={first} second={second} />);
    hover(screen.getByRole("button", { name: "first" }));
    act(() => vi.advanceTimersByTime(30));
    fireEvent.pointerLeave(screen.getByRole("button", { name: "first" }));
    hover(screen.getByRole("button", { name: "second" }));
    act(() => vi.advanceTimersByTime(49));
    expect(first).not.toHaveBeenCalled();
    expect(second).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(1));
    expect(first).not.toHaveBeenCalled();
    expect(second).toHaveBeenCalledOnce();
  });

  it("keeps at most one live slot, aborting A before B starts even without a pointer leave", () => {
    const signals: Array<{ id: string; signal: AbortSignal }> = [];
    const record = (id: string): SidebarHoverPreload => (signal) => { signals.push({ id, signal }); };
    render(<PreloadHarness first={record("first")} second={record("second")} />);
    hover(screen.getByRole("button", { name: "first" }));
    act(() => vi.advanceTimersByTime(50));
    hover(screen.getByRole("button", { name: "second" }));
    expect(signals.map((entry) => [entry.id, entry.signal.aborted])).toEqual([["first", true]]);
    act(() => vi.advanceTimersByTime(50));
    expect(signals.map((entry) => entry.id)).toEqual(["first", "second"]);
    expect(signals.filter((entry) => !entry.signal.aborted)).toHaveLength(1);
  });

  it("ignores touch and disabled providers, and releases on unmount", () => {
    const first = vi.fn<SidebarHoverPreload>();
    const view = render(<PreloadHarness first={first} second={vi.fn()} />);
    hover(screen.getByRole("button", { name: "first" }), "touch");
    act(() => vi.advanceTimersByTime(100));
    expect(first).not.toHaveBeenCalled();
    view.rerender(<PreloadHarness first={first} second={vi.fn()} disabled />);
    hover(screen.getByRole("button", { name: "first" }));
    act(() => vi.advanceTimersByTime(100));
    expect(first).not.toHaveBeenCalled();
    view.rerender(<PreloadHarness first={first} second={vi.fn()} />);
    hover(screen.getByRole("button", { name: "first" }));
    view.unmount();
    act(() => vi.advanceTimersByTime(100));
    expect(first).not.toHaveBeenCalled();
  });
});

function Draggable() {
  const drag = useDraggable({ id: "drag" });
  return <button ref={drag.setNodeRef} {...drag.attributes} {...drag.listeners}>drag</button>;
}
function DragHarness() {
  const sensors = useSensors(useSensor(KeyboardSensor));
  return <SidebarHoverCardProvider><DndContext sensors={sensors}><SidebarHoverCardDndMonitor />
    <div data-sidebar-boundary="true"><Draggable /><Trigger /></div>
    <DragOverlay><div data-sidebar-boundary="true"><Trigger id="drag overlay" disabled /></div></DragOverlay>
  </DndContext></SidebarHoverCardProvider>;
}
it("dismisses and suppresses during an actual dnd-kit keyboard drag and resumes after cancellation", async () => {
  vi.useRealTimers();
  render(<DragHarness />);
  const first = screen.getByRole("button", { name: "first" });
  keyboardFocus(first);
  expect(screen.getByRole("tooltip")).toBeInTheDocument();
  const drag = screen.getByRole("button", { name: "drag" });
  act(() => drag.focus());
  let dispose = () => {};
  const keyboardReady = new Promise<void>((resolve, reject) => {
    const timeout = setTimeout(() => { dispose(); reject(new Error("KeyboardSensor did not register keydown")); }, 1000);
    const original = document.addEventListener.bind(document);
    const spy = vi.spyOn(document, "addEventListener").mockImplementation((type, listener, options) => {
      original(type, listener, options);
      if (type === "keydown") { clearTimeout(timeout); spy.mockRestore(); resolve(); }
    });
    dispose = () => { clearTimeout(timeout); spy.mockRestore(); };
  });
  try {
    await act(async () => {
      fireEvent.keyDown(drag, { key: " ", code: "Space" });
      await keyboardReady;
    });
  } finally { dispose(); }
  expect(drag).toHaveAttribute("aria-pressed", "true");
  expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
  hover(first);
  keyboardFocus(first);
  expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
  const overlay = screen.getByRole("button", { name: "drag overlay" });
  hover(overlay);
  keyboardFocus(overlay);
  expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
  fireEvent.keyDown(document, { key: "Escape", code: "Escape" });
  expect(drag).not.toHaveAttribute("aria-pressed", "true");
  keyboardFocus(first);
  expect(screen.getByRole("tooltip")).toBeInTheDocument();
});
