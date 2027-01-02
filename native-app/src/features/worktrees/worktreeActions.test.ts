import { strings } from "../../strings";
import type { Computer } from "./computer";
import { createWorktree } from "./worktreeActions";

jest.mock("../../connection/faults", () => {
  class MockConnectionError extends Error {
    readonly code: string;
    readonly status: number | undefined;
    constructor(code: string, status?: number) {
      super(code);
      this.code = code;
      this.status = status;
    }
  }
  return {
    ConnectionError: MockConnectionError,
    faultOf: (error: unknown) => (error instanceof MockConnectionError ? { code: error.code } : { code: "UNKNOWN" }),
    makeError: (code: string, status?: number) => new MockConnectionError(code, status),
  };
});

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

function makeComputer(error: Error): Computer {
  const call = jest.fn<Promise<Record<string, unknown>>, []>().mockRejectedValue(error);
  const refresh = jest.fn<Promise<void>, []>().mockResolvedValue(undefined);
  return { requests: { call }, refresh } as unknown as Computer;
}

it("reports unknown outcome for timeouts, 5xx, and OPERATION_OUTCOME_UNKNOWN", async () => {
  const { makeError } = jest.requireMock<{ makeError: (code: string, status?: number) => Error }>("../../connection/faults");
  const say = strings.worktrees.create;
  const base = { name: "Studio", workspaceId: "ws-1", slug: "feat", requestId: "req-1" };

  for (const error of [
    makeError("REQUEST_TIMEOUT", 408),
    makeError("INTERNAL_ERROR", 503),
    makeError("OPERATION_OUTCOME_UNKNOWN", 400),
  ]) {
    await expect(createWorktree({ ...base, computer: makeComputer(error) })).resolves.toEqual({
      ok: false,
      message: say.unreachable("Studio"),
    });
  }

  await expect(createWorktree({ ...base, computer: makeComputer(makeError("CONFLICT", 409)) })).resolves.toEqual({
    ok: false,
    message: say.exists("feat"),
  });

  await expect(createWorktree({ ...base, computer: makeComputer(makeError("INVALID_REQUEST", 400)) })).resolves.toEqual({
    ok: false,
    message: say.failed,
  });
});
