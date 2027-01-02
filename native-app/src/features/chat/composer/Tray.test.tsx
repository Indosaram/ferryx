import { fireEvent, render, screen } from "@testing-library/react-native";

import { strings } from "../../../strings";
import type { Outgoing } from "./outbox";
import type { QueuedRow } from "./shared";
import { Queue, Unconfirmed } from "./Tray";

it("Unconfirmed re-enables actions when onCheck rejects", async () => {
  const onEdit = jest.fn();
  const message: Outgoing = { id: "m1", text: "hello", at: 1, kind: "message", repeated: false };
  await render(
    <Unconfirmed
      message={message}
      onCheck={() => Promise.reject(new Error("boom"))}
      onAgain={() => undefined}
      onEdit={onEdit}
      onDiscard={() => undefined}
    />,
  );
  await fireEvent.press(screen.getByTestId("unconfirmed-check"));
  await fireEvent.press(screen.getByTestId("unconfirmed-edit"));
  expect(onEdit).toHaveBeenCalledTimes(1);
});

it("Queue edit re-enables cancel when onEdit rejects", async () => {
  const onEditing = jest.fn();
  const row = { id: "q1", text: "hello", state: "queued" } as unknown as QueuedRow;
  await render(
    <Queue
      rows={[row]}
      running={false}
      asking={false}
      editing="q1"
      onEditing={onEditing}
      onSendNow={() => undefined}
      onInterrupt={() => undefined}
      onRetry={() => undefined}
      onEdit={() => Promise.reject(new Error("boom"))}
      onRemove={() => undefined}
    />,
  );
  await fireEvent.press(screen.getByTestId("queue-save"));
  await fireEvent.press(screen.getByText(strings.chatWriting.queue.cancel));
  expect(onEditing).toHaveBeenCalledWith(null);
});
