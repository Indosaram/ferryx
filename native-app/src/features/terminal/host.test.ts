// What the terminal reads from its computer and sends there besides keys.
import type { ResponseLike } from "../../connection/types";
import { fakeConnection } from "../../connection/testing/fakes";
import { strings } from "../../strings";
import { keepLineDraft, lineDraft } from "./drafts";
import { uploadImage } from "./images";
import { linkAt } from "./links";
import { describeOutcome, holderName } from "./outcome";
import { clampSize, DEFAULT_SETTINGS, readSettings } from "./settings";

const say = strings.terminal;

describe("a tap on the screen", () => {
  const text = "see https://example.com/a?b=1, src/한글/main.rs:12:5 or plain words";
  const at = (part: string) => linkAt(text, text.indexOf(part) + 1);
  test("finds the address and the file under the finger, with its line", () => {
    expect(at("https")).toMatchObject({ type: "url", target: "https://example.com/a?b=1" });
    expect(at("main.rs")).toMatchObject({ type: "file", path: "src/한글/main.rs", line: 12, col: 5 });
    expect(at("plain")).toBeNull();
    expect(linkAt(text, -1)).toBeNull();
  });
  test("may be one cell beside it", () => {
    expect(linkAt(text, text.indexOf("https") - 1)?.type).toBe("url");
    expect(linkAt(text, text.indexOf("https") - 3)).toBeNull();
  });
});

describe("a picture", () => {
  const files = (size: number) => ({
    readImage: jest.fn(async (_token: string, offset: number, length: number) => `${offset}+${Math.min(length, size - offset)}`),
    discardImage: jest.fn(async () => undefined),
  });
  function computer(answers: (body: { chunkIndex: number; totalChunks: number }) => { status: number; body?: object }) {
    const sent: Record<string, unknown>[] = [];
    const { connection } = fakeConnection();
    connection.fetch = (async (_path: string, { body }: { body: string }): Promise<ResponseLike> => {
      sent.push(JSON.parse(body));
      const answer = answers(JSON.parse(body));
      return { status: answer.status, headers: {}, body: new TextEncoder().encode(JSON.stringify(answer.body ?? {})) };
    }) as unknown as typeof connection.fetch;
    return { connection, sent };
  }
  const ids = () => {
    let last = 0;
    return () => `id-${++last}`;
  };

  test("goes to the computer in pieces, and the program gets its path", async () => {
    const size = 70_000;
    const phone = files(size);
    const { connection, sent } = computer(({ chunkIndex, totalChunks }) => ({ status: 200, body: chunkIndex === totalChunks - 1 ? { remotePath: "/tmp/my pastes/a.png" } : {} }));
    expect(await uploadImage({ token: "t", mimeType: "image/png", size }, connection, phone, ids())).toBe("'/tmp/my pastes/a.png'");
    expect(sent.map(({ chunkIndex, totalChunks, data, uploadId, fileName }) => [chunkIndex, totalChunks, data, uploadId, fileName])).toEqual([
      [0, 3, "0+32768", "id-1", "paste-id-1.png"], [1, 3, "32768+32768", "id-1", "paste-id-1.png"], [2, 3, "65536+4464", "id-1", "paste-id-1.png"],
    ]);
    expect(phone.discardImage).toHaveBeenCalledWith("t");
  });

  test.each([[403, say.image.notAllowed], [404, say.image.update], [500, say.image.failed], [200, say.image.failed]])("that the computer answers with %d is refused in words", async (status, message) => {
    const phone = files(5);
    await expect(uploadImage({ token: "t", size: 5 }, computer(() => ({ status })).connection, phone, ids())).rejects.toThrow(message);
    expect(phone.discardImage).toHaveBeenCalledTimes(1);
  });

  test("that is too large, empty or unreadable is not sent", async () => {
    const { connection, sent } = computer(() => ({ status: 200 }));
    for (const size of [0, 30 * 1024 * 1024 + 1]) await expect(uploadImage({ token: "t", size }, connection, files(size), ids())).rejects.toThrow(say.image.tooLarge);
    await expect(uploadImage({}, connection, files(0), ids())).rejects.toThrow(say.image.unreadable);
    expect(sent).toEqual([]);
  });

  test("sanitizes the mime type in the uploaded file name", async () => {
    for (const mimeType of ["image/png; charset=utf-8", "image/"]) {
      const { connection, sent } = computer(() => ({ status: 200, body: { remotePath: "/tmp/a.png" } }));
      await uploadImage({ token: "t", mimeType, size: 5 }, connection, files(5), ids());
      expect(sent[0]?.fileName).toBe("paste-id-1.png");
    }
  });

  test("ignores cleanup errors when discarding the phone's copy", async () => {
    const failingFiles = () => ({ ...files(5), discardImage: jest.fn(async () => { throw new Error("cleanup failed"); }) });
    const ok = computer(() => ({ status: 200, body: { remotePath: "/tmp/a.png" } })).connection;
    expect(await uploadImage({ token: "t", mimeType: "image/png", size: 5 }, ok, failingFiles(), ids())).toBe("/tmp/a.png");
    const forbidden = computer(() => ({ status: 403 })).connection;
    await expect(uploadImage({ token: "t", mimeType: "image/png", size: 5 }, forbidden, failingFiles(), ids())).rejects.toThrow(say.image.notAllowed);
  });
});

describe("the look of the computer's terminal", () => {
  test("is taken over where it is valid", () => {
    expect(readSettings(JSON.stringify({ fontFamily: `"Fira Code", D2Coding, 'Menlo'`, fontSize: 90, macosOptionAsAlt: true, theme: { background: "#101010", foreground: "#eeeeee", cursor: "red", selectionBackground: "#11223344" } }))).toEqual({
      fontFamilies: ["Fira Code", "D2Coding", "Menlo"], fontSize: 36, optionAsMeta: true,
      theme: { ...DEFAULT_SETTINGS.theme, background: "#101010", foreground: "#eeeeee", cursor: "#eeeeee", selection: "#11223344" },
    });
  });
  test("is the usual one otherwise", () => {
    for (const body of ["", "[]", "{}", '{"theme":null,"fontSize":"13"}']) expect(readSettings(body)).toEqual(DEFAULT_SETTINGS);
    expect([clampSize(4), clampSize(20), clampSize(99)]).toEqual([10, 20, 36]);
  });
});

describe("why a terminal ended", () => {
  test("is said with the exit code", () => {
    expect(describeOutcome({ kind: "exited", code: 3 })).toEqual({ title: "This terminal has exited (code 3).", canRetry: false, canTakeOver: false });
    expect(describeOutcome({ kind: "exited", code: null }).title).toBe("This terminal has exited.");
  });
  test("names the holder, and offers to take over only where that works", () => {
    const conflict = { kind: "blocked", reason: "CONTROL_CONFLICT", holder: "Mac Studio" } as const;
    expect(describeOutcome({ ...conflict, canTakeOver: true })).toEqual({ title: "This terminal is already in use.", message: "Held by Mac Studio. Take it over here, or close it there first.", canRetry: true, canTakeOver: true });
    expect(describeOutcome({ ...conflict, canTakeOver: false }).message).toBe("Held by Mac Studio. Close it on that device to continue here.");
  });
  test.each(Object.entries(say.ended.reasons))("%s is explained", (reason, message) => {
    expect(describeOutcome({ kind: "blocked", reason, holder: null, canTakeOver: false })).toMatchObject({ message, canTakeOver: false, canRetry: reason !== "SESSION_EXPIRED" });
  });
  test("a reason from a newer computer still says something", () => {
    expect(describeOutcome({ kind: "blocked", reason: "NEW", holder: null, canTakeOver: false }).message).toBe(say.ended.unknownReason);
  });
  test("the name of a device cannot disturb the sentence", () => {
    expect(holderName("My\n\u202ePhone\u0007 ")).toBe("My Phone");
    for (const nothing of [null, " ", "\u200b\u2066"]) expect(holderName(nothing)).toBe(say.ended.anotherDevice);
    expect(holderName("x".repeat(200))).toHaveLength(80);
  });
});

test("a line that was not sent is kept for its session", () => {
  keepLineDraft("a", "half");
  expect([lineDraft("a"), lineDraft("b")]).toEqual(["half", ""]);
  keepLineDraft("a", "");
  expect(lineDraft("a")).toBe("");
});
