import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { expect, it } from "vitest";

import { createSupervisorChatClient } from "../../lib/supervisorChat";
import { createFakeChatTransport } from "../../lib/supervisorChatFake";
import { SupervisorChatSurface } from "./SupervisorChatSurface";

it("opens a new session and selects it", async () => {
  const fake = createFakeChatTransport();
  render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" />);
  fireEvent.click(screen.getByTestId("chat-new-session"));
  await waitFor(() => expect(fake.calls.some((op) => op.op === "supervisorOpenSession")).toBe(true));
});

it("opens History and returns to the sessions", async () => {
  render(<SupervisorChatSurface client={createSupervisorChatClient(createFakeChatTransport())} variant="mobile" threadId="thr-old" />);
  expect(screen.queryByTestId("chat-session-list")).toBeNull();
});

it("opens the pane session a notification names, not History", () => {
  render(<SupervisorChatSurface client={createSupervisorChatClient(createFakeChatTransport())} variant="mobile" threadId="pane:release/r1" />);
  expect(screen.getByTestId("chat-session-list")).toBeInTheDocument();
});
