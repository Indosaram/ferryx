import type { HtmlSanitizer, SignatureErrorClassifier, SignatureTransport } from "../ports";
import { createSignaturesController, signatureBodyText } from "../signatures";
import { flushMicrotasks } from "./testClock";

const passthroughSanitizer: HtmlSanitizer = {
  sanitizeEmailHtml: (raw) => raw.replace(/<script[\s\S]*?<\/script>/gi, ""),
};

const classifier: SignatureErrorClassifier = {
  classify: (error) => ({
    status: error instanceof Error && error.message.includes("offline") ? "unavailable" : "error",
    messageKey: "mailSettings.signatures.loadFailed",
  }),
};

describe("signatureBodyText", () => {
  it("converts breaks and block tags to newlines and collapses 3+ newlines", () => {
    const html = "<p>Best regards,<br/>Jane Doe</p><div><br><br><br></div><div>ACME Corp</div>";
    expect(signatureBodyText(html, passthroughSanitizer)).toBe("Best regards,\nJane Doe\n\nACME Corp");
  });
});

describe("SignaturesController", () => {
  it("enables Save during 150ms debounce (Defect #1), validates trimmed inputs (Defect #2), and flushes body", async () => {
    const upsertSpy = jest.fn(async (_requestJson: string) => ({ ok: true }));
    const transport: SignatureTransport = {
      listSignatures: jest.fn(async () => ({ ok: true, resultJson: "[]" })),
      upsertSignature: upsertSpy,
      deleteSignature: jest.fn(async () => ({ ok: true })),
      subscribeChanges: () => () => {},
    };

    const ctrl = createSignaturesController({
      transport,
      sanitizer: passthroughSanitizer,
      errorClassifier: classifier,
      accountId: "acc-1",
    });

    await ctrl.load();
    ctrl.startCreate();
    ctrl.updateEditing({ name: "  Work  " });
    expect(ctrl.getState().canSave).toBe(false);

    // RichTextEditor reports pending edit before 150ms debounce commits body_html.
    ctrl.markBodyPendingEdit();
    expect(ctrl.getState().canSave).toBe(true);

    // Whitespace-only flushed body must still fail validation.
    const rejected = await ctrl.save(() => ({ html: "<p>   </p>" }));
    expect(rejected).toBe(false);
    expect(ctrl.getState().formErrorKey).toBe("mailSettings.signatures.fillRequired");

    const saved = await ctrl.save(() => ({ html: "<p>Cheers,<br>Jane</p>" }));
    expect(saved).toBe(true);
    expect(upsertSpy).toHaveBeenCalledTimes(1);
    const sentPayload = JSON.parse(upsertSpy.mock.calls[0]?.[0] ?? "{}") as Record<string, unknown>;
    expect(sentPayload).toEqual({
      account_id: "acc-1",
      name: "Work",
      body_html: "<p>Cheers,<br>Jane</p>",
      body_text: "Cheers,\nJane",
      is_default: false,
    });
    ctrl.dispose();
  });

  it("guards Delete against double-taps and ignores stale concurrent loads (Defects #3 & #4)", async () => {
    let resolveDelete!: (val: unknown) => void;
    let resolveFirstLoad!: (val: unknown) => void;
    let resolveSecondLoad!: (val: unknown) => void;
    let loadCalls = 0;

    const deleteSpy = jest.fn(
      () =>
        new Promise((resolve) => {
          resolveDelete = resolve;
        }),
    );

    const transport: SignatureTransport = {
      listSignatures: jest.fn(() => {
        loadCalls += 1;
        return new Promise((resolve) => {
          if (loadCalls === 1) resolveFirstLoad = resolve;
          else resolveSecondLoad = resolve;
        });
      }),
      upsertSignature: jest.fn(async () => ({ ok: true })),
      deleteSignature: deleteSpy,
      subscribeChanges: () => () => {},
    };

    const ctrl = createSignaturesController({
      transport,
      sanitizer: passthroughSanitizer,
      errorClassifier: classifier,
    });

    const p1 = ctrl.load();
    const p2 = ctrl.load();

    resolveSecondLoad({
      ok: true,
      resultJson: JSON.stringify([{ id: "s2", account_id: null, name: "New", body_html: "<p>New</p>", is_default: true }]),
    });
    await p2;

    // Older first load must not overwrite newer list.
    resolveFirstLoad({
      ok: true,
      resultJson: JSON.stringify([{ id: "s1", account_id: null, name: "Old", body_html: "<p>Old</p>", is_default: false }]),
    });
    await p1;

    expect(ctrl.getState().signatures.map((s) => s.id)).toEqual(["s2"]);

    // Double-tap delete on "s2" issues only one transport call.
    const d1 = ctrl.deleteSignature("s2");
    const d2 = ctrl.deleteSignature("s2");
    expect(deleteSpy).toHaveBeenCalledTimes(1);
    expect(await d2).toBe(false);

    resolveDelete({ ok: true });
    await flushMicrotasks();
    // Resolve reload triggered by delete.
    expect(ctrl.getState().deletingIds.has("s2")).toBe(false);
    void d1;
    ctrl.dispose();
  });
});
