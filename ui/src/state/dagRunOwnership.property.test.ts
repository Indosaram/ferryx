// @vitest-environment node
import * as fc from "fast-check";
import { beforeEach, describe, expect, it } from "vitest";

import { dagRunOwnership } from "./dagRunOwnership";

const fcSeed = process.env.FC_SEED ? Number(process.env.FC_SEED) : undefined;
const fcOptions = (numRuns: number): fc.Parameters<unknown> =>
  fcSeed !== undefined && Number.isFinite(fcSeed) ? { seed: fcSeed, numRuns } : { numRuns };

type Model = Map<string, string>;

type Real = typeof dagRunOwnership;

const runIdArb = fc.constantFrom("run-1", "run-2", "run-3", "run-4", "run-5");
const ownerIdArb = fc.constantFrom("pane-a", "pane-b", "pane-c", "pane-d");

function assertOwnershipMatches(real: Real, model: Model): void {
  const snapshot = real.getState();
  const expected = Object.fromEntries(model);
  expect(snapshot).toEqual(expected);
  for (const [runId, ownerId] of model.entries()) {
    expect(real.ownerOf(runId)).toBe(ownerId);
  }
}

class ClaimCommand implements fc.Command<Model, Real> {
  constructor(
    readonly runId: string,
    readonly ownerId: string,
    readonly explicit: boolean,
  ) {}

  check(): boolean {
    return true;
  }

  run(model: Model, real: Real): void {
    const previousOwner = model.get(this.runId);
    const snapshotBefore = { ...real.getState() };

    real.claim(this.runId, this.ownerId, this.explicit);

    // First claimer wins unless explicit takeover is requested.
    if (previousOwner === undefined || this.explicit) {
      model.set(this.runId, this.ownerId);
    } else {
      expect(real.ownerOf(this.runId)).toBe(previousOwner);
    }

    // Ownership isolation: claiming one run never mutates any other run.
    const snapshotAfter = real.getState();
    for (const [otherRunId, otherOwner] of Object.entries(snapshotBefore)) {
      if (otherRunId !== this.runId) {
        expect(snapshotAfter[otherRunId]).toBe(otherOwner);
      }
    }

    assertOwnershipMatches(real, model);
  }

  toString(): string {
    return `Claim(run=${this.runId}, owner=${this.ownerId}, explicit=${this.explicit})`;
  }
}

class RetainCommand implements fc.Command<Model, Real> {
  constructor(
    readonly activeRunIds: string[],
    readonly scopeRunIds: string[] | undefined,
  ) {}

  check(): boolean {
    return true;
  }

  run(model: Model, real: Real): void {
    const keep = new Set(this.activeRunIds);
    const scope = this.scopeRunIds ? new Set(this.scopeRunIds) : null;
    const before = new Map(model);

    real.retain(this.activeRunIds, this.scopeRunIds);

    for (const runId of [...model.keys()]) {
      const shouldDelete = scope ? scope.has(runId) && !keep.has(runId) : !keep.has(runId);
      if (shouldDelete) {
        model.delete(runId);
      }
    }

    // Out-of-scope runs must be strictly preserved.
    if (scope) {
      for (const [runId, owner] of before.entries()) {
        if (!scope.has(runId)) {
          expect(real.ownerOf(runId)).toBe(owner);
        }
      }
    }

    assertOwnershipMatches(real, model);
  }

  toString(): string {
    return `Retain(active=[${this.activeRunIds.join(",")}], scope=${this.scopeRunIds ? `[${this.scopeRunIds.join(",")}]` : "all"})`;
  }
}

class ResetCommand implements fc.Command<Model, Real> {
  check(): boolean {
    return true;
  }

  run(model: Model, real: Real): void {
    real.reset();
    model.clear();
    expect(real.getState()).toEqual({});
    assertOwnershipMatches(real, model);
  }

  toString(): string {
    return "Reset()";
  }
}

describe("dagRunOwnership property & model-based tests", () => {
  beforeEach(() => {
    dagRunOwnership.reset();
  });

  it("enforces first-claimer-wins, scoped retain, and strict ownership isolation across command sequences", () => {
    const commandArb = fc.commands(
      [
        fc.tuple(runIdArb, ownerIdArb, fc.boolean()).map(
          ([runId, ownerId, explicit]) => new ClaimCommand(runId, ownerId, explicit),
        ),
        fc.tuple(
          fc.array(runIdArb, { maxLength: 4 }),
          fc.option(fc.array(runIdArb, { maxLength: 4 }), { nil: undefined }),
        ).map(([active, scope]) => new RetainCommand(active, scope)),
        fc.constant(new ResetCommand()),
      ],
      { maxCommands: 40 },
    );

    return fc.assert(
      fc.property(commandArb, (cmds) => {
        const setup = () => {
          dagRunOwnership.reset();
          return {
            model: new Map<string, string>() as Model,
            real: dagRunOwnership,
          };
        };
        fc.modelRun(setup, cmds);
      }),
      fcOptions(200),
    );
  });
});
