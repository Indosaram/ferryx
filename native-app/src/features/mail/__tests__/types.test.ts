import type {
  AttachmentsSheetProps,
  ComposeAttachment,
  IncomingAttachmentFile,
  UndoSendToastProps,
} from "../types";

type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2
    ? true
    : false;

function assertType<T extends true>(value: T): T {
  return value;
}

describe("mail types contracts", () => {
  it("stores local file URI and byte size on attachments instead of base64 payloads", () => {
    expect(assertType<Equal<ComposeAttachment["uri"], string>>(true)).toBe(true);
    expect(assertType<Equal<ComposeAttachment["size"], number>>(true)).toBe(true);
    expect(
      assertType<Equal<"data" extends keyof ComposeAttachment ? true : false, false>>(true),
    ).toBe(true);
    expect(assertType<Equal<IncomingAttachmentFile["uri"], string>>(true)).toBe(true);
    expect(
      assertType<
        Equal<"readBase64" extends keyof IncomingAttachmentFile ? true : false, false>
      >(true),
    ).toBe(true);

    const incoming: IncomingAttachmentFile = {
      name: "report.pdf",
      size: 2048,
      mimeType: "application/pdf",
      uri: "file:///tmp/report.pdf",
    };
    const attachment: ComposeAttachment = {
      id: "att-1",
      filename: incoming.name,
      mime_type: incoming.mimeType ?? "application/octet-stream",
      uri: incoming.uri,
      size: incoming.size,
    };

    expect(attachment.uri).toBe("file:///tmp/report.pdf");
    expect(attachment.size).toBe(2048);
    expect("data" in attachment).toBe(false);
  });

  it("removes attachments by stable string id rather than positional index", () => {
    expect(assertType<Equal<ComposeAttachment["id"], string>>(true)).toBe(true);
    expect(
      assertType<
        Equal<Parameters<AttachmentsSheetProps["onRemoveAttachment"]>[0], string>
      >(true),
    ).toBe(true);

    let list: readonly ComposeAttachment[] = [
      { id: "att-a", filename: "a.txt", mime_type: "text/plain", uri: "file:///a.txt", size: 10 },
      { id: "att-b", filename: "b.txt", mime_type: "text/plain", uri: "file:///b.txt", size: 20 },
    ];
    const onRemoveAttachment: AttachmentsSheetProps["onRemoveAttachment"] = (id) => {
      list = list.filter((item) => item.id !== id);
    };

    onRemoveAttachment("att-a");
    onRemoveAttachment("att-a");

    expect(list.map((item) => item.id)).toEqual(["att-b"]);
  });

  it("supports async cancellation result reporting on UndoSendToastProps.onUndo", async () => {
    expect(
      assertType<
        Equal<
          ReturnType<UndoSendToastProps["onUndo"]>,
          Promise<{ readonly ok: boolean; readonly error?: string }> | void
        >
      >(true),
    ).toBe(true);

    const syncHandler: UndoSendToastProps["onUndo"] = () => undefined;
    expect(syncHandler()).toBeUndefined();

    const asyncHandler: UndoSendToastProps["onUndo"] = async () => ({
      ok: false,
      error: "Send window elapsed",
    });
    const result = await asyncHandler();
    expect(result).toEqual({ ok: false, error: "Send window elapsed" });
  });
});
