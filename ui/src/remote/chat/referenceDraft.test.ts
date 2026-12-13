/**
 * Ported from the pinned upstream `src/lib/composerDraft.test.ts`
 * (`devswha/herdr-web-ui` @ `54e5a1f6…`, MIT). Authored, NOT EXECUTED — execution override.
 */
import { describe, expect, it } from "vitest";
import type { TargetRef } from "../../lib/scopedContracts";
import { REFERENCE_DRAFT_STORAGE_PREFIX, ReferenceDraftStore, referenceDeliveryState } from "./referenceDraft";
import { referenceDraftKey, type ReferenceTargetRef } from "./referenceTypes";

const base: TargetRef = {
  hostId: "host-a",
  ownerId: "owner-a",
  epoch: "18446744073709551615",
  backendSessionId: "sess-1",
};

function target(
  overrides: Partial<TargetRef> = {},
  providerSessionId?: string | null,
): ReferenceTargetRef {
  return { target: { ...base, ...overrides }, providerSessionId };
}

const paneA = target();
const paneB = target({ backendSessionId: "sess-2" });
const otherHost = target({ hostId: "host-b" });

function fixture() {
  const data = new Map<string, string>();
  const storage = {
    getItem: (key: string) => data.get(key) ?? null,
    setItem: (key: string, value: string) => {
      data.set(key, value);
    },
    removeItem: (key: string) => {
      data.delete(key);
    },
  };
  return { data, store: new ReferenceDraftStore(() => storage) };
}

describe("reference draft target scoping", () => {
  it("ui-reference-logic-r7-1: a draft saved under an older owner-bearing key is found after a gateway restart", () => {
    const { data } = fixture();
    const storage = {
      getItem: (key: string) => data.get(key) ?? null,
      setItem: (key: string, value: string) => {
        data.set(key, value);
      },
      removeItem: (key: string) => {
        data.delete(key);
      },
      key: (index: number) => [...data.keys()][index] ?? null,
      get length() {
        return data.size;
      },
    };
    const legacyKey = `${REFERENCE_DRAFT_STORAGE_PREFIX}${base.hostId}|owner-before-restart|${base.epoch}|${base.backendSessionId}`;
    data.set(legacyKey, "half-typed message");
    data.set(`${REFERENCE_DRAFT_STORAGE_PREFIX}${base.hostId}|owner-before-restart|${base.epoch}|sess-other`, "other pane");
    const store = new ReferenceDraftStore(() => storage);

    expect(store.read(target({ ownerId: "owner-after-restart" })).text).toBe("half-typed message");
    expect(store.storageKey(paneA).startsWith("ferryx.")).toBe(true);
    expect(data.get(store.storageKey(paneA))).toBe("half-typed message");
    expect(data.has(legacyKey)).toBe(false);
    expect(store.read(paneB).text).toBe("");
  });

  it("ui-reference-logic-r9-1: drafts under every older owner-bearing key are kept, and every legacy key is removed", () => {
    const data = new Map<string, string>();
    const storage = {
      getItem: (key: string) => data.get(key) ?? null,
      setItem: (key: string, value: string) => {
        data.set(key, value);
      },
      removeItem: (key: string) => {
        data.delete(key);
      },
      key: (index: number) => [...data.keys()][index] ?? null,
      get length() {
        return data.size;
      },
    };
    const legacyA = `${REFERENCE_DRAFT_STORAGE_PREFIX}${base.hostId}|owner-a-old|${base.epoch}|${base.backendSessionId}`;
    const legacyB = `${REFERENCE_DRAFT_STORAGE_PREFIX}${base.hostId}|owner-b-old|${base.epoch}|${base.backendSessionId}`;
    const otherPane = `${REFERENCE_DRAFT_STORAGE_PREFIX}${base.hostId}|owner-b-old|${base.epoch}|sess-other`;
    data.set(legacyA, "deploy later");
    data.set(otherPane, "other pane");
    data.set(legacyB, "run tests");
    const store = new ReferenceDraftStore(() => storage);

    expect(store.read(target({ ownerId: "owner-c" })).text).toBe("deploy later\nrun tests");
    expect(data.get(store.storageKey(paneA))).toBe("deploy later\nrun tests");
    expect(data.has(legacyA)).toBe(false);
    expect(data.has(legacyB)).toBe(false);
    expect(data.get(otherPane)).toBe("other pane");
  });

  it("ui-reference-logic-r22-1: a draft saved before a rolling handover is found under the successor's new epoch", () => {
    const data = new Map<string, string>();
    const storage = {
      getItem: (key: string) => data.get(key) ?? null,
      setItem: (key: string, value: string) => {
        data.set(key, value);
      },
      removeItem: (key: string) => {
        data.delete(key);
      },
      key: (index: number) => [...data.keys()][index] ?? null,
      get length() {
        return data.size;
      },
    };
    // the current epoch-bearing format and the older owner-bearing format, both from the predecessor
    const epochKey = `${REFERENCE_DRAFT_STORAGE_PREFIX}${base.hostId}|epoch-before-handover|${base.backendSessionId}`;
    const ownerKey = `${REFERENCE_DRAFT_STORAGE_PREFIX}${base.hostId}|owner-old|epoch-older|${base.backendSessionId}`;
    const otherPane = `${REFERENCE_DRAFT_STORAGE_PREFIX}${base.hostId}|epoch-before-handover|sess-other`;
    data.set(epochKey, "half-typed message");
    data.set(otherPane, "other pane");
    data.set(ownerKey, "older text");
    const store = new ReferenceDraftStore(() => storage);
    const successor = target({ epoch: "epoch-after-handover" });

    expect(store.read(successor).text).toBe("half-typed message\nolder text");
    expect(data.get(store.storageKey(successor))).toBe("half-typed message\nolder text");
    expect(data.has(epochKey)).toBe(false);
    expect(data.has(ownerKey)).toBe(false);
    expect(data.get(otherPane)).toBe("other pane");
  });

  it("keys a draft on the frozen target key, ignoring the provider session", () => {
    const { store } = fixture();
    expect(store.storageKey(paneA)).toBe(REFERENCE_DRAFT_STORAGE_PREFIX + referenceDraftKey(paneA));
    expect(store.targetKey(paneA)).toBe(referenceDraftKey(paneA));
    expect(store.targetKey(target({}, "provider-7"))).toBe(store.targetKey(paneA));
  });

  it("keeps a draft per target so a cross-target edit never leaks", () => {
    const { store, data } = fixture();
    store.set(paneA, "draft on A");
    store.set(paneB, "draft on B");
    store.set(otherHost, "draft on another host");

    expect(store.read(paneA).text).toBe("draft on A");
    expect(store.read(paneB).text).toBe("draft on B");
    expect(store.read(otherHost).text).toBe("draft on another host");

    store.set(paneB, "edited B");
    expect(store.read(paneA).text).toBe("draft on A");
    expect(data.get(store.storageKey(paneA))).toBe("draft on A");
    expect(data.get(store.storageKey(otherHost))).toBe("draft on another host");
  });

  it("keeps the draft across a new epoch or a restarted gateway's new owner for the same backend session", () => {
    const { store } = fixture();
    const otherEpoch = target({ epoch: "7" });
    const otherOwner = target({ ownerId: "owner-b" });
    store.set(paneA, "A");
    expect(store.read(otherEpoch).text).toBe("A");
    expect(store.read(otherOwner).text).toBe("A");
    expect(store.storageKey(otherEpoch)).toBe(store.storageKey(paneA));
    expect(store.storageKey(otherOwner)).toBe(store.storageKey(paneA));
  });
});

describe("reference draft acknowledgement", () => {
  it("clears the sent prefix only and leaves later edits on another target intact", () => {
    const { store, data } = fixture();
    store.set(paneA, "hello");
    store.set(paneB, "held for B");
    store.begin(paneA, "hello");
    store.set(paneA, "hello world");

    expect(store.settle(paneA, "hello")).toEqual({ text: " world", edited: false });
    expect(store.read(paneA).text).toBe(" world");
    expect(store.read(paneB).text).toBe("held for B");
    expect(data.get(store.storageKey(paneA))).toBe(" world");
    expect(data.get(store.storageKey(paneB))).toBe("held for B");
  });

  it("clears a fully acknowledged draft and drops its storage slot without touching a neighbour", () => {
    const { store, data } = fixture();
    store.set(paneA, "sent");
    store.begin(paneA);
    store.set(paneB, "other pane");
    expect(store.begin(paneA)).toBe(false);
    store.settle(paneA, "sent");
    store.end(paneA);

    expect(store.read(paneA)).toEqual({ text: "", sending: false });
    expect(data.has(store.storageKey(paneA))).toBe(false);
    expect(store.read(paneB).text).toBe("other pane");
  });

  it("preserves appended text, internal edits and newer edits from another tab", () => {
    const { store, data } = fixture();
    store.set(paneA, "sent plus next");
    expect(store.settle(paneA, "sent")).toEqual({ text: " plus next", edited: false });

    store.set(paneA, "edited sent");
    expect(store.settle(paneA, "sent")).toEqual({ text: "edited sent", edited: true });

    data.set(store.storageKey(paneA), "another tab's draft");
    expect(store.settle(paneA, "sent").text).toBe("another tab's draft");
  });

  it("clears a trimmed send from a draft that had leading whitespace", () => {
    const { store, data } = fixture();
    store.set(paneA, "\nfix the build");
    store.begin(paneA, "fix the build");
    expect(store.settle(paneA, "fix the build")).toEqual({ text: "", edited: false });
    store.end(paneA);
    expect(data.has(store.storageKey(paneA))).toBe(false);

    store.set(paneA, "  \nnext step");
    store.begin(paneA, "next step");
    store.set(paneA, "  \nnext step and more");
    expect(store.settle(paneA, "next step")).toEqual({ text: " and more", edited: false });
    store.end(paneA);
  });

  it("keeps a draft cleared and retyped while its send was on its way", () => {
    const { store } = fixture();
    store.set(paneA, "a");
    store.begin(paneA, "a");
    store.set(paneA, "");
    store.set(paneA, "ab");
    expect(store.settle(paneA, "a")).toEqual({ text: "ab", edited: true });
    store.end(paneA);

    store.set(paneA, "x");
    store.begin(paneA, "x");
    store.set(paneA, "xy");
    expect(store.settle(paneA, "x")).toEqual({ text: "y", edited: false });
    store.end(paneA);
  });

  it("keeps a draft another tab cleared and retyped while this tab's send was on its way", () => {
    const { store, data } = fixture();
    store.set(paneA, "sent");
    store.begin(paneA, "sent");
    data.delete(store.storageKey(paneA));
    store.refresh(paneA);
    data.set(store.storageKey(paneA), "sent again");
    store.refresh(paneA);
    expect(store.settle(paneA, "sent")).toEqual({ text: "sent again", edited: true });
    store.end(paneA);
  });

  it("reconciles a raw storage event for the same target before the acknowledgement lands", () => {
    const { store, data } = fixture();
    store.set(paneA, "sent");
    store.begin(paneA, "sent");
    data.delete(store.storageKey(paneA));
    store.refreshStorageKey(store.storageKey(paneA));
    data.set(store.storageKey(paneA), "sent again");
    store.refreshStorageKey(store.storageKey(paneA));
    expect(store.settle(paneA, "sent")).toEqual({ text: "sent again", edited: true });
    store.end(paneA);
  });

  it("treats a cross-tab append that still starts with the sent text as unedited", () => {
    const { store, data } = fixture();
    store.set(paneA, "sent");
    store.begin(paneA, "sent");
    data.set(store.storageKey(paneA), "sent plus next");
    store.refreshStorageKey(store.storageKey(paneA));
    expect(store.settle(paneA, "sent")).toEqual({ text: " plus next", edited: false });
    store.end(paneA);
  });
});

describe("reference draft notification and failure", () => {
  it("notifies a remounted composer and keeps a failed send's draft", () => {
    const { store } = fixture();
    store.set(paneA, "sent");
    store.begin(paneA);
    let updates = 0;
    const off = store.subscribe(() => {
      updates += 1;
    });
    store.end(paneA);
    expect(store.read(paneA).text).toBe("sent");
    store.settle(paneA, "sent");
    expect(updates).toBe(2);
    off();
  });

  it("retains unsaved edits when browser storage is unavailable", () => {
    const store = new ReferenceDraftStore(() => {
      throw new Error("blocked");
    });
    store.set(paneA, "sent then next");
    expect(store.settle(paneA, "sent").text).toBe(" then next");
  });

  it("makes a storage failure visible and clears it once a write succeeds again", () => {
    const data = new Map<string, string>();
    let blocked = true;
    const store = new ReferenceDraftStore(() => {
      if (blocked) throw new Error("quota");
      return {
        getItem: (key: string) => data.get(key) ?? null,
        setItem: (key: string, value: string) => {
          data.set(key, value);
        },
        removeItem: (key: string) => {
          data.delete(key);
        },
      };
    });

    store.set(paneA, "typed while blocked");
    expect(store.isUnsaved(paneA)).toBe(true);
    expect(store.isUnsaved(paneB)).toBe(false);
    expect(store.read(paneA).text).toBe("typed while blocked");

    blocked = false;
    store.set(paneA, "typed while blocked");
    expect(store.isUnsaved(paneA)).toBe(false);
    expect(data.get(store.storageKey(paneA))).toBe("typed while blocked");
  });

  it("does not discard an unsaved draft when a refresh cannot read storage", () => {
    const store = new ReferenceDraftStore(() => {
      throw new Error("denied");
    });
    store.set(paneA, "keep me");
    store.refresh(paneA);
    expect(store.read(paneA).text).toBe("keep me");
    expect(store.isUnsaved(paneA)).toBe(true);
  });

  it("ui-reference-logic-r15-2: a legacy draft whose migration cannot be written stays visible and unsaved", () => {
    const data = new Map<string, string>();
    const PREFIX = REFERENCE_DRAFT_STORAGE_PREFIX + referenceDraftKey(paneA);
    const storage = {
      getItem: (key: string) => data.get(key) ?? null,
      setItem: (key: string, value: string) => {
        if (key.startsWith(PREFIX)) throw new Error("QuotaExceededError");
        data.set(key, value);
      },
      removeItem: (key: string) => {
        data.delete(key);
      },
      key: (index: number) => [...data.keys()][index] ?? null,
      get length() {
        return data.size;
      },
    };
    const legacyKey = `${REFERENCE_DRAFT_STORAGE_PREFIX}${base.hostId}|owner-before-restart|${base.epoch}|${base.backendSessionId}`;
    data.set(legacyKey, "half-typed message");
    const store = new ReferenceDraftStore(() => storage);

    expect(store.read(paneA).text).toBe("half-typed message");
    expect(store.isUnsaved(paneA)).toBe(true);
    expect(data.get(legacyKey)).toBe("half-typed message");
  });
});

describe("reference draft overlapping sends", () => {
  it("keeps text typed after a send that began while another was in flight", () => {
    const { store } = fixture();
    expect(store.begin(paneA, "A")).toBe(true);
    expect(store.begin(paneA, "fix")).toBe(false);
    store.set(paneA, "");
    store.settle(paneA, "A");
    store.end(paneA);
    store.set(paneA, "fix the test");
    store.settle(paneA, "fix");
    expect(store.read(paneA).text).toBe("fix the test");
  });

  it("keeps the pending record of a later send when an overlapped send is acknowledged", () => {
    const { store } = fixture();
    expect(store.begin(paneA, "a")).toBe(true);
    expect(store.begin(paneA, "b")).toBe(false);
    store.settle(paneA, "a");
    store.end(paneA);
    expect(store.begin(paneA, "continue")).toBe(true);
    store.set(paneA, "");
    store.set(paneA, "continue with tests");
    store.settle(paneA, "b");
    expect(store.read(paneA).text).toBe("continue with tests");
    store.settle(paneA, "continue");
    expect(store.read(paneA).text).toBe("continue with tests");
  });

  it("ui-reference-logic-r6-1: ending an overlapped send keeps the pending record of a newer send", () => {
    const { store } = fixture();
    expect(store.begin(paneA, "a")).toBe(true);
    expect(store.begin(paneA, "b")).toBe(false);
    store.settle(paneA, "a");
    store.end(paneA, "a");
    expect(store.begin(paneA, "yes")).toBe(true);
    store.set(paneA, "");
    store.settle(paneA, "b");
    store.end(paneA, "b");
    // the user types the same words again while the newer send is still on its way
    store.set(paneA, "yes");
    store.settle(paneA, "yes");
    expect(store.read(paneA).text).toBe("yes");
  });

  it("ui-reference-logic-4: an overlapped send's acknowledgement never strips its prefix from text typed afterwards", () => {
    const { store } = fixture();
    expect(store.begin(paneA, "A")).toBe(true);
    expect(store.begin(paneA, "fix")).toBe(false);
    store.set(paneA, "");
    store.settle(paneA, "A");
    store.end(paneA);
    store.set(paneA, "fix the test");
    expect(store.settle(paneA, "fix")).toEqual({ text: "fix the test", edited: true });
    expect(store.read(paneA).text).toBe("fix the test");
  });

  it("an outcome-unknown hold refuses another begin until the send is explicitly ended", () => {
    const { store } = fixture();
    expect(store.begin(paneA, "maybe sent")).toBe(true);
    store.holdUnknown(paneA);
    expect(store.isUnknownHeld(paneA)).toBe(true);
    expect(store.read(paneA).sending).toBe(true);
    expect(store.begin(paneA, "maybe sent")).toBe(false);
    expect(store.begin(paneB, "other")).toBe(true);
    store.end(paneA, "maybe sent");
    expect(store.isUnknownHeld(paneA)).toBe(false);
    expect(store.read(paneA).sending).toBe(false);
    expect(store.begin(paneA, "retry after release")).toBe(true);
  });

  it("maps settled sends canonically and keeps an unknown outcome held with resend locked out", () => {
    expect(referenceDeliveryState({ ok: true, requestId: "r-1" })).toEqual({ state: "sent", receipt: { requestId: "r-1" } });
    expect(referenceDeliveryState({ ok: false, code: "OFFLINE_OR_THROTTLED", message: "" })).toEqual({ state: "queued", reason: "OFFLINE_OR_THROTTLED" });
    expect(referenceDeliveryState({ ok: false, code: "AGENT_BUSY", message: "" }).state).toBe("queued");
    expect(referenceDeliveryState({ ok: false, code: "INVALID_TARGET", message: "gone" }).state).toBe("failed");

    const { store } = fixture();
    expect(store.begin(paneA, "maybe sent")).toBe(true);
    const unknown = referenceDeliveryState({ ok: false, code: "OPERATION_OUTCOME_UNKNOWN", message: "timeout" });
    store.recordDelivery(paneA, unknown);
    expect(store.deliveryState(paneA)).toEqual(unknown);
    expect(store.canResend(paneA)).toBe(false);
    expect(store.begin(paneA, "maybe sent")).toBe(false);
    expect(store.canResend(paneB)).toBe(true);
    store.end(paneA, "maybe sent");
    expect(store.canResend(paneA)).toBe(true);
    expect(store.deliveryState(paneA)).toBeNull();
  });

  it("reports a held draft as unknown(held) even when only holdUnknown recorded it", () => {
    const { store } = fixture();
    expect(store.deliveryState(paneA)).toBeNull();
    store.begin(paneA, "x");
    store.holdUnknown(paneA);
    expect(store.deliveryState(paneA)).toMatchObject({ state: "unknown", held: true });
  });
});
