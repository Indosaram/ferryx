import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  DRAFT_KEY_PREFIX,
  draftKey,
  loadDraft,
  revokeDrafts,
  saveDraft,
  keepUnconfirmed,
  loadUnconfirmed,
  UNKNOWN_DRAFT_HOST,
  type ChatDraftTarget,
  type DraftAttachment,
} from "./draftStorage";
import { useComposerDraft } from "./useComposerDraft";

const legacyA: ChatDraftTarget = {
  hostId: "one",
  ownerId: "daemon",
  epoch: "1",
  backendSessionId: "same",
};
const legacyB: ChatDraftTarget = { ...legacyA, hostId: "two" };

const scopedSupervisor: ChatDraftTarget = {
  hostId: "host-1",
  supervisorId: "sup-1",
  threadId: "thread-a",
};
const scopedSession: ChatDraftTarget = {
  hostId: "host-1",
  sessionId: "sup-1",
  threadId: "thread-a",
};
const scopedOtherThread: ChatDraftTarget = {
  hostId: "host-1",
  supervisorId: "sup-1",
  threadId: "thread-b",
};

const sampleAttachment: DraftAttachment = {
  hostId: "host-1",
  attachmentId: "att-1",
  sha256: "abc123",
  sizeBytes: 42,
  mediaType: "image/png",
};

describe("draftStorage", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("isolates legacy TargetRef drafts and revokes every protected key", () => {
    saveDraft(localStorage, legacyA, { text: "private A", attachments: [] });
    expect(loadDraft(localStorage, legacyB).text).toBe("");
    expect(draftKey(legacyA)).not.toBe(draftKey({ ...legacyA, epoch: "2" }));
    expect(draftKey(legacyA)).toBe(
      `${DRAFT_KEY_PREFIX}${encodeURIComponent(JSON.stringify(["one", "daemon", "1", "same"]))}`,
    );

    saveDraft(localStorage, legacyB, { text: "private B", attachments: [] });
    localStorage.setItem("ferryx.other", "keep");

    revokeDrafts(localStorage);

    expect(loadDraft(localStorage, legacyA).text).toBe("");
    expect(loadDraft(localStorage, legacyB).text).toBe("");
    expect(localStorage.getItem("ferryx.other")).toBe("keep");
  });

  it("revokes one computer's drafts and unconfirmed sends and keeps the others'", () => {
    const other: ChatDraftTarget = { hostId: "host-2", supervisorId: "sup-1", threadId: "thread-a" };
    const send = {
      requestId: "req-1",
      prompt: "private",
      modelOverride: null,
      effortOverride: null,
      permissionOverride: null,
      hadImages: false,
      sentAt: "2026-12-25T00:00:00.000Z",
    };
    for (const target of [scopedSupervisor, other]) {
      saveDraft(localStorage, target, { text: "private", attachments: [] });
      keepUnconfirmed(localStorage, target, send);
    }

    const unknown: ChatDraftTarget = { ...other, hostId: UNKNOWN_DRAFT_HOST };
    saveDraft(localStorage, unknown, { text: "private", attachments: [] });

    revokeDrafts(localStorage, "host-1");

    expect(loadDraft(localStorage, unknown).text).toBe("");
    expect(loadDraft(localStorage, scopedSupervisor).text).toBe("");
    expect(loadUnconfirmed(localStorage, scopedSupervisor)).toEqual([]);
    expect(loadDraft(localStorage, other).text).toBe("private");
    expect(loadUnconfirmed(localStorage, other)).toEqual([send]);
  });

  it("isolates (hostId, supervisorId | sessionId, threadId) targets without collision", () => {
    expect(draftKey(scopedSupervisor)).not.toBe(draftKey(scopedSession));
    expect(draftKey(scopedSupervisor)).not.toBe(draftKey(scopedOtherThread));

    saveDraft(localStorage, scopedSupervisor, {
      text: "supervisor draft",
      attachments: [sampleAttachment],
    });
    saveDraft(localStorage, scopedSession, { text: "session draft", attachments: [] });

    expect(loadDraft(localStorage, scopedSupervisor)).toEqual({
      text: "supervisor draft",
      attachments: [sampleAttachment],
    });
    expect(loadDraft(localStorage, scopedSession)).toEqual({
      text: "session draft",
      attachments: [],
    });
    expect(loadDraft(localStorage, scopedOtherThread)).toEqual({ text: "", attachments: [] });
  });

  it("removes the key when saving an empty draft", () => {
    saveDraft(localStorage, scopedSupervisor, { text: "temp", attachments: [] });
    expect(localStorage.getItem(draftKey(scopedSupervisor))).not.toBeNull();

    const result = saveDraft(localStorage, scopedSupervisor, { text: "", attachments: [] });
    expect(result).toEqual({ ok: true, quotaExceeded: false });
    expect(localStorage.getItem(draftKey(scopedSupervisor))).toBeNull();
  });

  it("falls back to an empty draft for corrupt or wrongly shaped entries", () => {
    for (const raw of ["{not json", "null", "42", '{"text":1,"attachments":[]}', '{"text":"x"}']) {
      localStorage.setItem(draftKey(legacyA), raw);
      expect(loadDraft(localStorage, legacyA)).toEqual({ text: "", attachments: [] });
    }
  });

  it("handles QuotaExceededError safely without throwing", () => {
    const quotaError = new DOMException("Storage quota exceeded", "QuotaExceededError");
    const storage: Storage = {
      length: 0,
      clear: vi.fn(),
      getItem: vi.fn(() => null),
      key: vi.fn(() => null),
      removeItem: vi.fn(),
      setItem: vi.fn(() => {
        throw quotaError;
      }),
    };

    const result = saveDraft(storage, scopedSupervisor, {
      text: "huge draft",
      attachments: [sampleAttachment],
    });
    expect(result).toEqual({ ok: false, quotaExceeded: true });
  });
});

describe("useComposerDraft", () => {
  it("inserts nothing while the IME is composing", () => {
    const { result } = renderHook(() =>
      useComposerDraft({ value: undefined, onValueChange: undefined, onClearDraft: undefined }),
    );
    act(() => {
      result.current.setText("hello");
    });

    act(() => {
      result.current.isComposingRef.current = true;
      result.current.writeAt(5, 5, "!");
    });
    expect(result.current.text).toBe("hello");

    act(() => {
      result.current.isComposingRef.current = false;
      result.current.writeAt(5, 5, "!");
    });
    expect(result.current.text).toBe("hello!");
  });
});
