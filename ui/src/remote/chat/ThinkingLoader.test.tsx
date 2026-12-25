import { act, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ActivityIndicator, ThinkingBlock } from "./MobileChatComponents";

describe("ThinkingBlock live and settled phases", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-20T00:00:00Z"));
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("draws streaming reasoning with rays and a pulsing Thinking label, then settles with its length", () => {
    const { rerender } = render(<ThinkingBlock text={"Weigh the two seams.\nThen pick one."} streaming />);
    const block = screen.getByTestId("thinking-block");
    expect(block).toHaveTextContent("Thinking…");
    expect(block.querySelector('[data-slot="thinking-rays"]')).not.toBeNull();
    expect(block.querySelector(".work-shimmer-text")).not.toBeNull();

    act(() => {
      vi.advanceTimersByTime(2_400);
    });
    rerender(<ThinkingBlock text={"Weigh the two seams.\nThen pick one."} streaming={false} />);

    expect(block).toHaveTextContent("Thought for 2.4s");
    expect(block).not.toHaveTextContent("Thinking");
    expect(block.querySelector('[data-slot="thinking-rays"]')).toBeNull();
  });

  it("reads a thought loaded from history as a plain Thought with no invented length", () => {
    render(<ThinkingBlock text="Checked the config." />);
    const block = screen.getByTestId("thinking-block");
    expect(block).toHaveTextContent(/^Thought Checked the config\.$/);
    expect(screen.queryByTestId("work-row-duration")).not.toBeInTheDocument();
  });

  it("keeps a prose thinking row free of the Thinking phase even while streaming", () => {
    render(<ThinkingBlock text="Looked at the parser." source="prose" streaming />);
    const block = screen.getByTestId("thinking-block");
    expect(block).not.toHaveTextContent("Thinking");
    expect(block.querySelector('[data-slot="thinking-rays"]')).toBeNull();
  });
});

describe("ActivityIndicator working clock", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-20T00:00:00Z"));
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("counts one working stretch across thinking and tool phases", () => {
    const { rerender } = render(<ActivityIndicator state="thinking" />);
    expect(screen.getByTestId("thinking-loader")).toHaveTextContent("Thinking…");
    act(() => {
      vi.advanceTimersByTime(3_000);
    });
    rerender(<ActivityIndicator state="running_tool" />);
    // The crossfade keeps the outgoing label in the DOM (aria-hidden) until its animation ends;
    // the incoming one is last.
    const incoming = screen.getAllByTestId("thinking-loader").at(-1);
    expect(incoming).toHaveTextContent("Running a tool…");
    expect(incoming).toHaveTextContent("3.0s");
  });

  it("draws waiting for the user without the working loader", () => {
    render(<ActivityIndicator state="waiting_for_input" />);
    expect(screen.queryByTestId("thinking-loader")).not.toBeInTheDocument();
    expect(screen.getByText("Waiting for you")).toBeInTheDocument();
  });

  it("delays visual shimmer reveal by 700ms by default and allows delayMs={0} immediate reveal", () => {
    render(<ActivityIndicator state="thinking" />);
    const loader = screen.getByTestId("thinking-loader");
    expect(loader).toHaveAttribute("data-shimmer-delayed", "true");
    expect(loader).toHaveClass("shimmer-delay-pending");

    act(() => {
      vi.advanceTimersByTime(699);
    });
    expect(loader).toHaveAttribute("data-shimmer-delayed", "true");

    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(loader).toHaveAttribute("data-shimmer-delayed", "false");
    expect(loader).toHaveClass("shimmer-delay-visible");

    const { container } = render(<ActivityIndicator state="thinking" delayMs={0} />);
    const immediate = container.querySelector('[data-testid="thinking-loader"]');
    expect(immediate).toHaveAttribute("data-shimmer-delayed", "false");
    expect(immediate).not.toHaveClass("shimmer-delay-pending");
  });
});
