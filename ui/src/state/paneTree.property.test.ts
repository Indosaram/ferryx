// @vitest-environment node
import * as fc from "fast-check";
import { describe, expect, it } from "vitest";

import {
  clampRatio,
  collectLeafIds,
  createLeafNode,
  equalizeRatios,
  findFirstLeafId,
  findSiblingLeafId,
  MAX_PANE_RATIO,
  MIN_PANE_RATIO,
  removeLeaf,
  setRatioAtPath,
  splitLeaf,
  swapLeaves,
  type PaneDirection,
  type PaneNode,
} from "./paneTree";

const fcSeed = process.env.FC_SEED ? Number(process.env.FC_SEED) : undefined;
const fcOptions = (numRuns: number): fc.Parameters<unknown> =>
  fcSeed !== undefined && Number.isFinite(fcSeed) ? { seed: fcSeed, numRuns } : { numRuns };

type Model = {
  leafIds: Set<string>;
  nextId: number;
};

type Real = {
  root: PaneNode | null;
};

function collectSplits(node: PaneNode | null): Array<{ direction: PaneDirection; ratio: number; path: string }> {
  if (!node || node.type === "leaf") return [];
  const splits: Array<{ direction: PaneDirection; ratio: number; path: string }> = [];
  const visit = (current: PaneNode, path: string) => {
    if (current.type === "leaf") return;
    splits.push({ direction: current.direction, ratio: current.ratio, path });
    visit(current.first, path ? `${path}.first` : "first");
    visit(current.second, path ? `${path}.second` : "second");
  };
  visit(node, "");
  return splits;
}

function assertTreeInvariants(real: Real, model: Model): void {
  if (model.leafIds.size === 0) {
    expect(real.root).toBeNull();
    return;
  }
  expect(real.root).not.toBeNull();
  const root = real.root as PaneNode;

  // Every leaf id must be unique and match the model exactly.
  const leafIds = collectLeafIds(root);
  expect(leafIds.length).toBeGreaterThan(0);
  expect(new Set(leafIds).size).toBe(leafIds.length);
  expect(new Set(leafIds)).toEqual(model.leafIds);

  // Every split node must have two non-empty children and a finite ratio inside [0.1, 0.9].
  const checkNode = (node: PaneNode) => {
    if (node.type === "leaf") {
      expect(typeof node.leafId).toBe("string");
      expect(node.leafId.length).toBeGreaterThan(0);
      return;
    }
    expect(node.first).toBeTruthy();
    expect(node.second).toBeTruthy();
    expect(Number.isFinite(node.ratio)).toBe(true);
    expect(node.ratio).toBeGreaterThanOrEqual(MIN_PANE_RATIO);
    expect(node.ratio).toBeLessThanOrEqual(MAX_PANE_RATIO);
    expect(collectLeafIds(node.first).length).toBeGreaterThan(0);
    expect(collectLeafIds(node.second).length).toBeGreaterThan(0);
    checkNode(node.first);
    checkNode(node.second);
  };
  checkNode(root);

  // Navigation helpers stay total and grounded in existing leaves.
  expect(model.leafIds.has(findFirstLeafId(root))).toBe(true);
  if (leafIds.length === 1) {
    expect(findSiblingLeafId(root, leafIds[0])).toBeNull();
  } else {
    for (const id of leafIds) {
      const sibling = findSiblingLeafId(root, id);
      expect(sibling).not.toBeNull();
      expect(sibling).not.toBe(id);
      expect(model.leafIds.has(sibling as string)).toBe(true);
    }
  }
}

const malformedRatioArb = fc.oneof(
  fc.double({ min: -10, max: 10, noNaN: false, noDefaultInfinity: false }),
  fc.constant(Number.NaN),
  fc.constant(Number.POSITIVE_INFINITY),
  fc.constant(Number.NEGATIVE_INFINITY),
  fc.constant(0),
  fc.constant(1),
  fc.constant(-0),
);

const directionArb = fc.constantFrom<PaneDirection>("horizontal", "vertical");
const positionArb = fc.constantFrom<"first" | "second">("first", "second");

class SplitCommand implements fc.Command<Model, Real> {
  constructor(
    readonly targetIndex: number,
    readonly direction: PaneDirection,
    readonly position: "first" | "second",
    readonly ratio: number,
  ) {}

  check(model: Readonly<Model>): boolean {
    return model.leafIds.size > 0 && model.leafIds.size < 16;
  }

  run(model: Model, real: Real): void {
    const root = real.root as PaneNode;
    const ids = collectLeafIds(root);
    const targetId = ids[this.targetIndex % ids.length];
    const newId = `leaf-${model.nextId++}`;

    real.root = splitLeaf(root, targetId, newId, this.direction, this.position, this.ratio);
    model.leafIds.add(newId);

    assertTreeInvariants(real, model);
  }

  toString(): string {
    return `Split(idx=${this.targetIndex}, dir=${this.direction}, pos=${this.position}, ratio=${this.ratio})`;
  }
}

class RemoveCommand implements fc.Command<Model, Real> {
  constructor(readonly targetIndex: number) {}

  check(model: Readonly<Model>): boolean {
    return model.leafIds.size > 0;
  }

  run(model: Model, real: Real): void {
    const root = real.root as PaneNode;
    const ids = collectLeafIds(root);
    const targetId = ids[this.targetIndex % ids.length];
    const prevCount = ids.length;
    const prevSplits = collectSplits(root).length;

    const next = removeLeaf(root, targetId);
    model.leafIds.delete(targetId);
    real.root = next;

    if (prevCount === 1) {
      expect(next).toBeNull();
    } else {
      expect(next).not.toBeNull();
      const nextRoot = next as PaneNode;
      expect(collectLeafIds(nextRoot)).toHaveLength(prevCount - 1);
      expect(collectLeafIds(nextRoot)).not.toContain(targetId);
      // Removing a leaf collapses its parent split container exactly once.
      expect(collectSplits(nextRoot)).toHaveLength(prevSplits - 1);
    }

    assertTreeInvariants(real, model);
  }

  toString(): string {
    return `Remove(idx=${this.targetIndex})`;
  }
}

class RemoveMissingCommand implements fc.Command<Model, Real> {
  check(model: Readonly<Model>): boolean {
    return model.leafIds.size > 0;
  }

  run(model: Model, real: Real): void {
    const prev = real.root as PaneNode;
    const next = removeLeaf(prev, "non-existent-leaf-id");
    expect(next).toBe(prev);
    assertTreeInvariants(real, model);
  }

  toString(): string {
    return "RemoveMissing()";
  }
}

class SwapCommand implements fc.Command<Model, Real> {
  constructor(
    readonly sourceIndex: number,
    readonly targetIndex: number,
  ) {}

  check(model: Readonly<Model>): boolean {
    return model.leafIds.size >= 2;
  }

  run(model: Model, real: Real): void {
    const root = real.root as PaneNode;
    const ids = collectLeafIds(root);
    const src = ids[this.sourceIndex % ids.length];
    const dst = ids[this.targetIndex % ids.length];

    const next = swapLeaves(root, src, dst);
    if (src === dst) {
      expect(next).toBe(root);
    } else {
      // Involution: swapping twice restores the exact leaf order.
      const back = swapLeaves(next, src, dst);
      expect(collectLeafIds(back)).toEqual(ids);
      expect(collectLeafIds(next).indexOf(src)).toBe(ids.indexOf(dst));
      expect(collectLeafIds(next).indexOf(dst)).toBe(ids.indexOf(src));
    }

    real.root = next;
    assertTreeInvariants(real, model);
  }

  toString(): string {
    return `Swap(src=${this.sourceIndex}, dst=${this.targetIndex})`;
  }
}

class SetRatioCommand implements fc.Command<Model, Real> {
  constructor(
    readonly splitIndex: number,
    readonly ratio: number,
  ) {}

  check(model: Readonly<Model>): boolean {
    return model.leafIds.size >= 2;
  }

  run(model: Model, real: Real): void {
    const root = real.root as PaneNode;
    const splits = collectSplits(root);
    if (splits.length === 0) return;
    const target = splits[this.splitIndex % splits.length];

    real.root = setRatioAtPath(root, target.path, this.ratio);
    const updated = collectSplits(real.root).find((s) => s.path === target.path);
    expect(updated?.ratio).toBe(clampRatio(this.ratio));

    assertTreeInvariants(real, model);
  }

  toString(): string {
    return `SetRatio(splitIdx=${this.splitIndex}, ratio=${this.ratio})`;
  }
}

class EqualizeCommand implements fc.Command<Model, Real> {
  check(model: Readonly<Model>): boolean {
    return model.leafIds.size > 0;
  }

  run(model: Model, real: Real): void {
    const root = real.root as PaneNode;
    const prevIds = collectLeafIds(root);
    const next = equalizeRatios(root);
    expect(collectLeafIds(next)).toEqual(prevIds);
    for (const s of collectSplits(next)) {
      expect(s.ratio).toBe(0.5);
    }
    // Idempotence: second equalize returns exact same reference.
    expect(equalizeRatios(next)).toBe(next);

    real.root = next;
    assertTreeInvariants(real, model);
  }

  toString(): string {
    return "Equalize()";
  }
}

class SeedLeafIfEmptyCommand implements fc.Command<Model, Real> {
  check(model: Readonly<Model>): boolean {
    return model.leafIds.size === 0;
  }

  run(model: Model, real: Real): void {
    const newId = `leaf-${model.nextId++}`;
    real.root = createLeafNode(newId);
    model.leafIds.add(newId);
    assertTreeInvariants(real, model);
  }

  toString(): string {
    return "SeedLeafIfEmpty()";
  }
}

describe("paneTree property & model-based tests", () => {
  it("clampRatio always returns a finite value in [0.1, 0.9] and is idempotent", () => {
    return fc.assert(
      fc.property(malformedRatioArb, (input) => {
        const clamped = clampRatio(input);
        expect(Number.isFinite(clamped)).toBe(true);
        expect(clamped).toBeGreaterThanOrEqual(MIN_PANE_RATIO);
        expect(clamped).toBeLessThanOrEqual(MAX_PANE_RATIO);
        expect(clampRatio(clamped)).toBe(clamped);
        if (!Number.isFinite(input)) {
          expect(clamped).toBe(0.5);
        }
      }),
      fcOptions(300),
    );
  });

  it("maintains unique leafIds, ratio bounds, collapse rules, and non-empty splits across arbitrary command sequences", () => {
    const commandArb = fc.commands(
      [
        fc.tuple(fc.nat(32), directionArb, positionArb, malformedRatioArb).map(
          ([idx, dir, pos, ratio]) => new SplitCommand(idx, dir, pos, ratio),
        ),
        fc.nat(32).map((idx) => new RemoveCommand(idx)),
        fc.constant(new RemoveMissingCommand()),
        fc.tuple(fc.nat(32), fc.nat(32)).map(([a, b]) => new SwapCommand(a, b)),
        fc.tuple(fc.nat(32), malformedRatioArb).map(([idx, ratio]) => new SetRatioCommand(idx, ratio)),
        fc.constant(new EqualizeCommand()),
        fc.constant(new SeedLeafIfEmptyCommand()),
      ],
      { maxCommands: 40 },
    );

    return fc.assert(
      fc.property(commandArb, (cmds) => {
        const setup = () => ({
          model: { leafIds: new Set<string>(["leaf-0"]), nextId: 1 },
          real: { root: createLeafNode("leaf-0") as PaneNode | null },
        });
        fc.modelRun(setup, cmds);
      }),
      fcOptions(150),
    );
  });
});
