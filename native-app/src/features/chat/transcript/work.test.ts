import type { Part, TurnMeta } from "./shared";
import { contextTokensOf, stepsOf } from "./work";

const asPart = (value: Record<string, unknown>): Part => value as unknown as Part;
const asTurn = (contextTokens?: number): { readonly meta?: TurnMeta | null } =>
  ({ meta: contextTokens === undefined ? null : { usage: { contextTokens } } }) as unknown as { readonly meta?: TurnMeta | null };

describe("contextTokensOf", () => {
  it("finds the last turn with contextTokens without relying on Array.prototype.findLast", () => {
    const turns = [asTurn(100), asTurn(250), asTurn()];
    Object.defineProperty(turns, "findLast", { value: undefined });
    expect(contextTokensOf(turns)).toBe(250);
  });

  it("returns null when no turn has contextTokens", () => {
    const turns = [asTurn(), asTurn(0)];
    Object.defineProperty(turns, "findLast", { value: undefined });
    expect(contextTokensOf(turns)).toBeNull();
  });
});

describe("stepsOf", () => {
  it("omits a taskResult entry when all of its tasks are nested under an earlier tool call", () => {
    const parts: Part[] = [
      asPart({ kind: "tool", id: "t1", callId: "c1", name: "task", input: "" }),
      asPart({ kind: "text", text: "between" }),
      asPart({ kind: "taskResult", tasks: [{ id: "r1", parentCallId: "c1", status: "done" }] }),
    ];

    const steps = stepsOf(parts);

    expect(steps.has(2)).toBe(false);
    const first = steps.get(0)?.[0];
    expect(first?.kind === "tool" ? first.tasks.map(({ id }) => id) : []).toEqual(["r1"]);
  });

  it("keeps unnested tasks in the taskResult entry", () => {
    const parts: Part[] = [
      asPart({ kind: "tool", id: "t1", callId: "c1", name: "task", input: "" }),
      asPart({
        kind: "taskResult",
        tasks: [
          { id: "r1", parentCallId: "c1", status: "done" },
          { id: "r2", parentCallId: "missing", status: "done" },
        ],
      }),
    ];

    const steps = stepsOf(parts);

    expect(steps.get(1)?.map(({ key }) => key)).toEqual(["1/r2"]);
  });
});
