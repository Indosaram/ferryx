// A signed-in phone at home, with one connected computer.
import { act, screen } from "@testing-library/react-native";
import { Alert } from "react-native";

import { computer, layOut, openPhone, openRow, SIGNED_IN } from "../testing/phone";
import { project, session, worktreeComputer } from "./testing";

export const agent = (id: string, more: object = {}) => session(id, "app", "login", { agentType: "claude", title: id, ...more });

type StudioOptions = NonNullable<Parameters<typeof worktreeComputer>[0]> & {
  /** The row to press; the session that it opens is there when this returns. */
  readonly open?: string;
  /** Says yes to every question. */
  readonly confirm?: boolean;
};

export async function studioPhone({ open, confirm = false, ...options }: StudioOptions = {}) {
  if (confirm) jest.spyOn(Alert, "alert").mockImplementation((_title, _message, buttons) => buttons?.find(({ style }) => style === "destructive")?.onPress?.());
  const studio = worktreeComputer({ projects: [project("app", ["login"])], ...options });
  const phone = await openPhone({ stored: SIGNED_IN, computers: [computer("studio")], open: async () => studio.connection });
  await act(async () => studio.subscribed());
  await phone.settled();
  await layOut("home");
  if (open) {
    await openRow(open);
    await screen.findByTestId("session");
  }
  return { phone, studio };
}
