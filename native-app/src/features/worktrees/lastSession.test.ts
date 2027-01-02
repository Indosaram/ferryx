import type { LastTarget } from "../../../modules/ferryx-migration";
import type { PointerState } from "../../connection/continuity";
import { createLastSession, type LastSessionPorts } from "./lastSession";

const mockReaderState: { onState?: (state: PointerState) => void } = {};

jest.mock("../../connection/continuity", () => ({
  createPointerReader: (_ports: unknown, onState: (state: PointerState) => void) => {
    mockReaderState.onState = onState;
    return { read: jest.fn(), dispose: jest.fn() };
  },
  createPublisher: () => ({
    begin: () => ({ publish: jest.fn(async () => "saved") }),
    invalidate: jest.fn(),
  }),
  resolveRestore: jest.fn(),
}));

it("persists a newer remote pointer to local storage", () => {
  let saved: LastTarget | null = {
    machineId: "m1",
    workspaceId: "w1",
    worktreeSlug: "main",
    worktreeLabel: "main",
    sessionId: "s1",
  };
  const setLastTarget = jest.fn((next: LastTarget) => {
    saved = next;
  });

  const last = createLastSession({
    continuity: {} as unknown as LastSessionPorts["continuity"],
    network: {} as unknown as LastSessionPorts["network"],
    stored: { lastTarget: () => saved, setLastTarget },
    say: jest.fn(),
  });

  mockReaderState.onState?.({
    kind: "known",
    pointer: {
      machineId: "m1",
      workspaceId: "w1",
      worktreeSlug: "feat",
      sessionId: "s2",
      revision: 1,
    },
  });

  expect(setLastTarget).toHaveBeenCalledWith({
    machineId: "m1",
    workspaceId: "w1",
    worktreeSlug: "feat",
    worktreeLabel: null,
    sessionId: "s2",
  });
  expect(saved?.sessionId).toBe("s2");
  last.dispose();
});
