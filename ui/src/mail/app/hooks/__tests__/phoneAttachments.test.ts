import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useComposeAttachments } from "../useComposeAttachments";
import { toInboundDraft, useInboundCompose } from "../useInboundCompose";
import { providerAttachmentLimit, safeAttachmentName, storedDraftAttachments } from "../../utils/attachmentPolicy";
import { setMailTransport, type InboundCompose, type MailTransport } from "../../../shellTransport";

const share: InboundCompose = { mailto: null, text: "hello", files: [{ filename: "a.pdf", data: "YWJj" }], refused: [] };

function files(...items: File[]): FileList {
  return Object.assign(items, { item: (index: number) => items[index] ?? null }) as unknown as FileList;
}

function picker(toast: (type: string, message: string) => void, sizeLimit?: number) {
  return renderHook(() =>
    useComposeAttachments({ isOpen: true, prevIsOpenRef: { current: true }, t: (key) => key, toast, sizeLimit }),
  );
}

afterEach(() => setMailTransport(null));

describe("phone attachments", () => {
  it("keeps the draft when the picker is cancelled", async () => {
    const toast = vi.fn();
    const { result } = picker(toast);
    await act(() => result.current.handleFileSelected(files(new File(["a"], "a.txt"))));
    await act(() => result.current.handleFileSelected(files()));
    expect(result.current.attachments.map((file) => file.filename)).toEqual(["a.txt"]);
    expect(toast).not.toHaveBeenCalled();
  });

  it("strips paths from a picked name", async () => {
    const { result } = picker(vi.fn());
    await act(() => result.current.handleFileSelected(files(new File(["a"], "../../etc/passwd"))));
    expect(result.current.attachments[0]?.filename).toBe("passwd");
    expect(safeAttachmentName("..\\..\\")).toBe("attachment");
    expect(safeAttachmentName(`${"가".repeat(200)}.jpg`)).toBe(`${"가".repeat(124)}.jpg`);
  });

  it("refuses an oversized file and keeps the earlier one", async () => {
    const toast = vi.fn();
    const { result } = picker(toast, 4);
    await act(() => result.current.handleFileSelected(files(new File(["ab"], "a.txt"))));
    await act(() => result.current.handleFileSelected(files(new File(["abcde"], "big.txt"))));
    expect(result.current.attachments.map((file) => file.filename)).toEqual(["a.txt"]);
    expect(toast).toHaveBeenCalledWith("error", "compose.exceedsFileSize");
  });

  it("uses the provider limit", () => {
    expect(providerAttachmentLimit("a@icloud.com")).toBe(20 * 1024 * 1024);
    expect(providerAttachmentLimit("a@gmail.com")).toBe(25 * 1024 * 1024);
  });

  it("restores the files of a stored draft", () => {
    const stored = [{ filename: "a.pdf", mime_type: "application/pdf", data: "YWJj" }];
    expect(storedDraftAttachments(JSON.stringify(stored))).toEqual(stored);
  });

  it("maps mailto fields into a draft", () => {
    const draft = toInboundDraft({
      mailto: "mailto:a@example.com?cc=b@example.com&bcc=c@example.com&subject=Hi&body=Text&attach=/etc/passwd",
      text: null,
      files: [],
      refused: [],
    });
    expect(draft).toEqual({
      to: "a@example.com",
      cc: "b@example.com",
      bcc: "c@example.com",
      subject: "Hi",
      body: "Text",
      attachments: [],
      refused: [],
    });
  });

  it("takes a share only while a draft can open, and again when the app returns", async () => {
    let announce = () => {};
    const takeInbound = vi.fn<() => Promise<InboundCompose | null>>().mockResolvedValueOnce(null).mockResolvedValue(share);
    setMailTransport({
      takeInbound,
      watchInbound: (listener: () => void) => {
        announce = listener;
        return () => {};
      },
    } as unknown as MailTransport);
    const open = vi.fn();
    const { rerender } = renderHook(({ ready }) => useInboundCompose(ready, open), { initialProps: { ready: false } });
    expect(takeInbound).not.toHaveBeenCalled();
    rerender({ ready: true });
    await waitFor(() => expect(takeInbound).toHaveBeenCalledTimes(1));
    await act(async () => announce());
    expect(open).toHaveBeenCalledWith(toInboundDraft(share));
  });
});
