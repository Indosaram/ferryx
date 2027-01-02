import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import type { GoalBlock } from "../../lib/unifiedSupervisor";
import { StopReasonLine } from "./StopReasonLine";

describe("StopReasonLine", () => {
  it("renders nothing when blocks is missing, empty, or unknown", () => {
    const { container, rerender } = render(<StopReasonLine />);
    expect(container.firstChild).toBeNull();

    rerender(<StopReasonLine blocks={[]} />);
    expect(container.firstChild).toBeNull();

    rerender(
      <StopReasonLine
        blocks={[{ kind: "unrecognized", releaser: "owner", sinceMs: 1, actions: ["approve"] }]}
      />,
    );
    expect(container.firstChild).toBeNull();
  });

  it("renders the stop reason line and only actions with wired handlers", () => {
    const onMapHost = vi.fn();
    const blocks: GoalBlock[] = [
      {
        kind: "host_unreachable",
        releaser: "host",
        sinceMs: 1700000000000,
        actions: ["map_host", "cancel", "not_a_known_action"],
      },
    ];

    render(<StopReasonLine blocks={blocks} handlers={{ map_host: onMapHost }} />);

    expect(screen.getByTestId("stop-reason-line")).toHaveTextContent(
      "stopped because the host is unreachable, waiting for the host",
    );
    const mapButton = screen.getByTestId("stop-reason-action-map_host");
    expect(mapButton).toHaveTextContent("Map host");
    expect(screen.queryByTestId("stop-reason-action-cancel")).toBeNull();

    fireEvent.click(mapButton);
    expect(onMapHost).toHaveBeenCalledTimes(1);
  });
});
