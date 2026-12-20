import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { StructuredContextUsagePill } from "./StructuredContextUsagePill";

const usage = (totalTokens: number, contextWindow?: number) => ({
  totalTokens,
  inputTokens: totalTokens,
  cachedInputTokens: 0,
  outputTokens: 0,
  ...(contextWindow === undefined ? {} : { contextWindow }),
});

describe("StructuredContextUsagePill", () => {
  it("draws nothing without a reported usage or context window", () => {
    const { container, rerender } = render(<StructuredContextUsagePill usage={null} />);
    expect(container).toBeEmptyDOMElement();
    rerender(<StructuredContextUsagePill usage={usage(12_000)} />);
    expect(container).toBeEmptyDOMElement();
  });

  it("names the share of the window the newest report used", () => {
    render(<StructuredContextUsagePill usage={usage(50_000, 200_000)} />);
    const pill = screen.getByTestId("structured-context-usage");
    expect(pill).toHaveAttribute("data-percent", "25");
    expect(pill).toHaveTextContent("25%");
    expect(pill).toHaveAccessibleName("Context 50.0k of 200.0k tokens (25%)");
    expect(pill).toHaveClass("text-chat-foreground-secondary");
  });

  it("warns near the limit and caps an over-full report at 100%", () => {
    const { rerender } = render(<StructuredContextUsagePill usage={usage(170_000, 200_000)} />);
    expect(screen.getByTestId("structured-context-usage")).toHaveClass("text-status-warning");
    rerender(<StructuredContextUsagePill usage={usage(260_000, 200_000)} />);
    const pill = screen.getByTestId("structured-context-usage");
    expect(pill).toHaveAttribute("data-percent", "100");
    expect(pill).toHaveClass("text-chat-danger");
  });
});
