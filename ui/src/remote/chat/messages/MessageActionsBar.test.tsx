import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { ChatDensityProvider } from "../ChatDensityContext";
import { MessageActionsBar } from "./MessageActionsBar";

describe("MessageActionsBar", () => {
  it("keeps 44px targets and stays visible on a phone", () => {
    render(<MessageActionsBar copyText="hello" formattedTime="09:41" />);
    expect(screen.getByTestId("message-copy-button")).toHaveClass("size-11");
    expect(screen.getByTestId("message-actions-bar")).not.toHaveClass("opacity-0");
    expect(screen.getByText("09:41")).toBeInTheDocument();
  });

  it("is compact and revealed by hover or focus on a desktop pane", () => {
    render(
      <ChatDensityProvider value="desktop">
        <MessageActionsBar copyText="hello" formattedTime={null} />
      </ChatDensityProvider>,
    );
    const bar = screen.getByTestId("message-actions-bar");
    expect(bar).toHaveClass("opacity-0", "group-hover/message:opacity-100", "focus-within:opacity-100");
    expect(screen.getByTestId("message-copy-button")).toHaveClass("size-7");
  });
});
