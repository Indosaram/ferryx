import {
  DANGEROUS_EXTENSIONS,
  DANGEROUS_MIME_TYPES,
  isDangerousAttachment,
  normalizeMimeType,
} from "../attachmentSafety";
import {
  createAttachmentsController,
  estimateBase64Bytes,
  getMimeType,
  MAX_FILE_SIZE,
  MAX_TOTAL_SIZE,
  resolveAttachmentLimits,
} from "../attachments";
import type { AttachmentFileReader, AttachmentSanitizer, SelectedFile } from "../sendPorts";
import { createDeferred } from "./testHelpers";

const identitySanitizer: AttachmentSanitizer = {
  safeAttachmentName: (name) => name.replace(/[/\\]/g, "_"),
};

const makeFile = (overrides: Partial<SelectedFile> = {}): SelectedFile => ({
  uri: "file:///tmp/doc.pdf",
  name: "doc.pdf",
  size: 100,
  mimeType: "application/pdf",
  ...overrides,
});

describe("attachmentSafety", () => {
  it("strips MIME parameters before checking dangerous MIME types (Contract §8 fix)", () => {
    expect(normalizeMimeType("text/html; charset=utf-8")).toBe("text/html");
    expect(isDangerousAttachment({ filename: "readme.txt", mimeType: "text/html; charset=utf-8" })).toBe(true);
    expect(isDangerousAttachment({ filename: "icon.bin", mimeType: "IMAGE/SVG+XML ; charset=UTF-8" })).toBe(true);
  });

  it("flags double extensions and control/whitespace obfuscation", () => {
    expect(isDangerousAttachment({ filename: "invoice.pdf.exe" })).toBe(true);
    expect(isDangerousAttachment({ filename: "report.p\u0000s1.txt" })).toBe(true);
    expect(isDangerousAttachment({ filename: "macro.docm" })).toBe(true);
    expect(isDangerousAttachment({ filename: "archive.tar.gz", mimeType: "application/gzip" })).toBe(false);
    expect(isDangerousAttachment({ filename: "noextension", mimeType: "application/octet-stream" })).toBe(false);
  });

  it("contains all 16 dangerous MIME types and representative extensions", () => {
    expect(DANGEROUS_MIME_TYPES.size).toBe(16);
    expect(DANGEROUS_EXTENSIONS.has("exe")).toBe(true);
    expect(DANGEROUS_EXTENSIONS.has("onepkg")).toBe(true);
  });
});

describe("attachments helpers", () => {
  it("computes exact base64 decoded byte length accounting for padding (Contract §8 fix)", () => {
    expect(estimateBase64Bytes("")).toBe(0);
    expect(estimateBase64Bytes("YQ==")).toBe(1); // "a"
    expect(estimateBase64Bytes("YWI=")).toBe(2); // "ab"
    expect(estimateBase64Bytes("YWJj")).toBe(3); // "abc"
  });

  it("maps known extensions and falls back to application/octet-stream", () => {
    expect(getMimeType("photo.JPEG")).toBe("image/jpeg");
    expect(getMimeType("deck.pptx")).toBe(
      "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    );
    expect(getMimeType("unknown.xyz")).toBe("application/octet-stream");
    expect(getMimeType("README")).toBe("application/octet-stream");
  });

  it("clamps provider sizeLimit to both MAX_FILE_SIZE and MAX_TOTAL_SIZE (Contract §8 fix)", () => {
    expect(resolveAttachmentLimits({ sizeLimit: 100 * 1024 * 1024 })).toEqual({
      maxFileSize: MAX_FILE_SIZE,
      maxTotalSize: MAX_TOTAL_SIZE,
      maxFileCount: 10,
    });
    expect(resolveAttachmentLimits({ sizeLimit: 10 * 1024 * 1024 })).toEqual({
      maxFileSize: 10 * 1024 * 1024,
      maxTotalSize: 10 * 1024 * 1024,
      maxFileCount: 10,
    });
  });
});

describe("createAttachmentsController", () => {
  it("keeps valid files when another file in the same batch fails to read (Contract §8 fix)", async () => {
    const reader: AttachmentFileReader = {
      async readAsBase64(uri) {
        if (uri.includes("bad")) throw new Error("disk error");
        return "data:application/pdf;base64,YWJj";
      },
    };
    const ctrl = createAttachmentsController({ reader, sanitizer: identitySanitizer });

    const notices = await ctrl.addFiles([
      makeFile({ uri: "file:///good.pdf", name: "good.pdf" }),
      makeFile({ uri: "file:///bad.pdf", name: "bad.pdf" }),
    ]);

    expect(notices).toEqual([{ kind: "readFailed", name: "bad.pdf" }]);
    expect(ctrl.get().attachments).toEqual([
      { filename: "good.pdf", mime_type: "application/pdf", data: "YWJj" },
    ]);
    expect(ctrl.get().isReading).toBe(false);
  });

  it("rejects entire batch when max file count is exceeded", async () => {
    const reader: AttachmentFileReader = { readAsBase64: async () => "YWJj" };
    const ctrl = createAttachmentsController({
      reader,
      sanitizer: identitySanitizer,
      limits: { maxFileCount: 2 },
    });

    const notices = await ctrl.addFiles([
      makeFile({ name: "1.pdf" }),
      makeFile({ name: "2.pdf" }),
      makeFile({ name: "3.pdf" }),
    ]);

    expect(notices).toEqual([{ kind: "tooMany", max: 2 }]);
    expect(ctrl.get().attachments).toHaveLength(0);
  });

  it("skips oversized files and files exceeding total size", async () => {
    const reader: AttachmentFileReader = { readAsBase64: async () => "YWJj" };
    const ctrl = createAttachmentsController({
      reader,
      sanitizer: identitySanitizer,
      limits: { maxFileSize: 1_000, maxTotalSize: 1_500 },
    });

    const notices = await ctrl.addFiles([
      makeFile({ name: "too-big.pdf", size: 1_200 }),
      makeFile({ name: "ok.pdf", size: 900 }),
      makeFile({ name: "pushes-over.pdf", size: 700 }),
    ]);

    expect(notices).toEqual([
      { kind: "exceedsFileSize", name: "too-big.pdf" },
      { kind: "totalTooLarge", maxMb: 0 },
    ]);
    expect(ctrl.get().attachments.map((a) => a.filename)).toEqual(["ok.pdf"]);
  });

  it("guards against double taps while reading and discards stale reads after reset (Contract §8 fix)", async () => {
    const deferred = createDeferred<string>();
    const reader: AttachmentFileReader = { readAsBase64: () => deferred.promise };
    const ctrl = createAttachmentsController({ reader, sanitizer: identitySanitizer });

    const first = ctrl.addFiles([makeFile({ name: "slow.pdf" })]);
    expect(ctrl.get().isReading).toBe(true);

    const secondNotices = await ctrl.addFiles([makeFile({ name: "second.pdf" })]);
    expect(secondNotices).toEqual([{ kind: "stillLoading" }]);

    // Compose closes/resets before read finishes.
    ctrl.reset();
    expect(ctrl.get().isReading).toBe(false);

    deferred.resolve("YWJj");
    await first;
    expect(ctrl.get().attachments).toHaveLength(0);
  });

  it("removes attachments by index or first matching filename", async () => {
    const reader: AttachmentFileReader = { readAsBase64: async () => "YWJj" };
    const ctrl = createAttachmentsController({ reader, sanitizer: identitySanitizer });
    await ctrl.addFiles([
      makeFile({ name: "a.pdf", mimeType: null }),
      makeFile({ name: "b.txt", mimeType: "" }),
    ]);

    expect(ctrl.get().attachments[1]?.mime_type).toBe("text/plain");
    ctrl.removeAttachment("a.pdf");
    expect(ctrl.get().attachments.map((a) => a.filename)).toEqual(["b.txt"]);
    ctrl.removeAttachment(0);
    expect(ctrl.get().attachments).toHaveLength(0);
  });
});
