import { describe, expect, it } from "vitest";

import { ReferenceFileError } from "../remote/chat/referenceFiles";
import type { TargetRef } from "./scopedContracts";
import { createSupervisorChatClient } from "./supervisorChat";
import type { ChatOp, SupervisorChatTransport } from "./supervisorChatTypes";
import {
  SUPERVISOR_FILES_LEFT_BEHIND,
  stagedFileIds,
  supervisorPaneFailureNote,
  supervisorPaneFileStaging,
  supervisorPaneTransport,
} from "./supervisorPaneChat";

const LIMITS = { maxFiles: 8, maxFileBytes: 10 * 1024 * 1024, maxMessageBytes: 80 * 1024 * 1024 };
const target = { hostId: "supervisor:default", ownerId: "supervisor", epoch: "1", backendSessionId: "supervisor:default" } as unknown as TargetRef;
const payload = { name: "shot.png", mediaType: "image/png", sizeBytes: 3, contentBase64: "UE5H" } as const;

function clientAnswering(answer: (op: ChatOp) => unknown) {
  const ops: ChatOp[] = [];
  const client = createSupervisorChatClient({
    kind: "phone",
    async run(op: ChatOp) {
      ops.push(op);
      return answer(op);
    },
  } as unknown as SupervisorChatTransport);
  return { client, ops };
}

describe("supervisor pane files", () => {
  it("stages a file on the holder through the session's own pane request", async () => {
    const { client, ops } = clientAnswering(() => ({
      ok: true,
      value: {
        status: 200,
        body: {
          ok: true,
          data: {
            receipt: { hostId: "holder-host", attachmentId: "a1", sha256: "x", sizeBytes: 3, mediaType: "image/png" },
            displayName: "shot.png",
            mentionText: "@.ferryx-reference-chat-files/a1/shot.png ",
          },
        },
      },
    }));
    const staging = supervisorPaneFileStaging(client, "owner-2", LIMITS, "en");
    const staged = (await staging.transport.stage(target, payload, new AbortController().signal)) as {
      receipt: { hostId: string; attachmentId: string };
    };
    expect(ops).toHaveLength(1);
    const op = ops[0] as Extract<ChatOp, { op: "supervisorPane" }>;
    expect(op.session).toBe("owner-2");
    expect(op.request).toMatchObject({ kind: "fileStage", params: payload });
    expect(staged.receipt).toMatchObject({ attachmentId: "a1", hostId: "supervisor:default" });
    expect(staging.limits?.maxFilesPerTurn).toBe(8);
    expect(staging.limits?.maxTurnBytes).toBe(LIMITS.maxMessageBytes);
  });

  it("refuses, without a request, when the holder is older or away", async () => {
    const { client, ops } = clientAnswering(() => {
      throw new Error("must not be called");
    });
    const older = supervisorPaneFileStaging(client, "default", "older", "en");
    await expect(older.transport.stage(target, payload, new AbortController().signal)).rejects.toMatchObject({ code: "UNSUPPORTED" });
    const away = supervisorPaneFileStaging(client, "default", "away", "en");
    await expect(away.transport.stage(target, payload, new AbortController().signal)).rejects.toMatchObject({ code: "UNSUPPORTED" });
    expect(ops).toHaveLength(0);
  });

  it("words the holder's refusals in the person's language", async () => {
    const { client } = clientAnswering(() => ({
      ok: true,
      value: { status: 409, body: { error: { code: "PAYLOAD_TOO_LARGE", message: "holder text" } } },
    }));
    const refusal = async (language: "en" | "ko") =>
      supervisorPaneFileStaging(client, "default", LIMITS, language)
        .transport.stage(target, payload, new AbortController().signal)
        .then(() => null, (error: { code: string; message: string }) => error);
    const [en, ko] = [await refusal("en"), await refusal("ko")];
    expect(en?.code).toBe("PAYLOAD_TOO_LARGE");
    expect(ko?.code).toBe("PAYLOAD_TOO_LARGE");
    expect(ko?.message).not.toBe(en?.message);
    expect(en?.message).not.toBe("holder text");
  });

  it("calls an unanswered request unreachable and keeps a sent file", async () => {
    const away = clientAnswering(() => ({ ok: false, error: { code: "CHAT_OFFLINE", message: "x", status: null } }));
    await expect(
      supervisorPaneFileStaging(away.client, "default", LIMITS, "en").transport.stage(target, payload, new AbortController().signal),
    ).rejects.toMatchObject({ code: "UNSUPPORTED" });
    const sent = clientAnswering(() => ({
      ok: true,
      value: { status: 409, body: { error: { code: "REQUEST_CONFLICT", message: "sent" } } },
    }));
    await expect(
      supervisorPaneFileStaging(sent.client, "default", LIMITS, "en").transport.remove(target, "a1"),
    ).rejects.toMatchObject({ code: "REQUEST_CONFLICT" });
    expect(sent.ops[0]).toMatchObject({ op: "supervisorPane", request: { kind: "fileRemove", params: { attachmentId: "a1" } } });
  });

  it("tells a holder's refusal from an unreachable one", async () => {
    const refused = clientAnswering(() => ({ ok: false, error: { code: "PAYLOAD_TOO_LARGE", message: "x", status: 413 } }));
    await expect(
      supervisorPaneFileStaging(refused.client, "default", LIMITS, "en").transport.stage(target, payload, new AbortController().signal),
    ).rejects.toMatchObject({ code: "PAYLOAD_TOO_LARGE" });
  });

  it("takes the holder's types, and names a type it refuses", async () => {
    const heic = { ...payload, name: "IMG_1.HEIC", mediaType: "image/heic" } as const;
    const converting = supervisorPaneFileStaging(clientAnswering(() => null).client, "default", { ...LIMITS, mediaTypes: ["image/png", "image/heic"] }, "en");
    expect(converting.mediaTypes).toContain("image/heic");
    const plain = supervisorPaneFileStaging(clientAnswering(() => null).client, "default", LIMITS, "en");
    expect(plain.mediaTypes).not.toContain("image/heic");
    expect(plain.mediaTypes).toContain("image/gif");

    const { client } = clientAnswering(() => ({
      ok: true,
      value: { status: 415, body: { error: { code: "UNSUPPORTED_MEDIA_TYPE", message: "holder text" } } },
    }));
    for (const language of ["en", "ko"] as const) {
      const error = await supervisorPaneFileStaging(client, "default", LIMITS, language)
        .transport.stage(target, heic, new AbortController().signal)
        .then(() => null, (failed: { message: string }) => failed);
      expect(error?.message).toContain("HEIC");
    }
    const composer = new ReferenceFileError("INVALID_REQUEST", "x", false, { mediaType: "image/heic" });
    expect(plain.describe?.(composer).message).toContain("HEIC");
  });

  it("gets back the files a reloaded draft still names, once the holder answers", async () => {
    const id = "0b5f3c1e-2a4d-4c6b-8e9f-1a2b3c4d5e6f";
    const { client, ops } = clientAnswering(() => ({
      ok: true,
      value: {
        status: 200,
        body: {
          ok: true,
          data: {
            files: [
              {
                receipt: { hostId: "holder-host", attachmentId: id, sha256: "x", sizeBytes: 3, mediaType: "image/png" },
                displayName: "shot.png",
                mentionText: `@.ferryx-reference-chat-files/${id}/shot.png `,
              },
            ],
          },
        },
      },
    }));
    expect(await supervisorPaneFileStaging(client, "default", "away", "en").restore?.(target, "x")).toBeNull();
    const draft = `look @.ferryx-reference-chat-files/${id}/shot.png and text`;
    const back = await supervisorPaneFileStaging(client, "default", LIMITS, "en").restore?.(target, draft);
    expect(ops).toHaveLength(1);
    expect(ops[0]).toMatchObject({ request: { kind: "fileKeep", params: { keep: [id] } } });
    expect(back?.files.map((entry) => [entry.receipt.attachmentId, entry.receipt.hostId])).toEqual([[id, "supervisor:default"]]);
    expect(back?.rewrite).toBeUndefined();
    expect(stagedFileIds(`${draft} @.ferryx-reference-chat-files/${id}/shot.png`)).toEqual([id]);
  });

  it("stages a picked file again on the computer the supervisor moved to, and asks for one it no longer has", async () => {
    const before = "1b5f3c1e-2a4d-4c6b-8e9f-1a2b3c4d5e6f";
    const after = "2c5f3c1e-2a4d-4c6b-8e9f-1a2b3c4d5e6f";
    const gone = "3d5f3c1e-2a4d-4c6b-8e9f-1a2b3c4d5e6f";
    const staged = (id: string) => ({
      receipt: { hostId: "holder", attachmentId: id, sha256: "x", sizeBytes: 3, mediaType: "image/png" },
      displayName: "shot.png",
      mentionText: `@.ferryx-reference-chat-files/${id}/shot.png `,
    });
    let next = before;
    const { client, ops } = clientAnswering((op) => {
      const kind = (op as unknown as { readonly request: { readonly kind: string } }).request.kind;
      const data = kind === "fileKeep" ? { files: [] } : staged(next);
      return { ok: true, value: { status: 200, body: { ok: true, data } } };
    });
    await supervisorPaneFileStaging(client, "default", LIMITS, "en", "mach-a").transport.stage(target, payload, new AbortController().signal);

    next = after;
    const moved = supervisorPaneFileStaging(client, "default", LIMITS, "ko", "mach-b");
    expect(moved.restoreKey).not.toBe(supervisorPaneFileStaging(client, "default", LIMITS, "ko", "mach-a").restoreKey);
    const draft = `look @.ferryx-reference-chat-files/${before}/shot.png and @.ferryx-reference-chat-files/${gone}/old.png done`;
    const restored = await moved.restore?.(target, draft);
    const stages = ops.filter((op) => (op as unknown as { readonly request: { readonly kind: string } }).request.kind === "fileStage");
    expect(stages).toHaveLength(2);
    expect(stages[1]).toMatchObject({ request: { params: payload } });
    expect(restored?.files.map((entry) => entry.receipt.attachmentId)).toEqual([after]);
    expect(restored?.rewrite?.(`${draft} more`)).toBe(`look @.ferryx-reference-chat-files/${after}/shot.png and done more`);
    expect(restored?.notice?.code).toBe("NOT_FOUND");
    expect(restored?.notice?.message).toContain("old.png");
    expect(restored?.notice?.message).not.toContain("attach it again");
  });

  it("names the failure of a message whose files stayed on the old computer", () => {
    expect(supervisorPaneFailureNote(SUPERVISOR_FILES_LEFT_BEHIND, "en")).toContain("Attach its files again");
    expect(supervisorPaneFailureNote(SUPERVISOR_FILES_LEFT_BEHIND, "ko")).not.toBe(supervisorPaneFailureNote(SUPERVISOR_FILES_LEFT_BEHIND, "en"));
    expect(supervisorPaneFailureNote(null, "en")).toBeNull();
  });

  it("shows any other failure in the holder's own words, without its code", () => {
    // messages.rs stores a failed turn as `{code}: {message}`; the message is already worded.
    expect(supervisorPaneFailureNote("MESSAGE_HELD: Not started: the daily usage limit is reached.", "en")).toBe(
      "Not started: the daily usage limit is reached.",
    );
    expect(supervisorPaneFailureNote("its pane closed during the turn", "en")).toBe("its pane closed during the turn");
    expect(supervisorPaneFailureNote("  ", "en")).toBeNull();
  });

  it("words a sent message's file refusal in the person's language", async () => {
    const { client } = clientAnswering(() => ({
      ok: true,
      value: { status: 404, body: { error: { code: "NOT_FOUND", message: "a file in this message is gone" } } },
    }));
    const send = (language: "en" | "ko", text: string) =>
      supervisorPaneTransport(client, "default", language)(
        { kind: "submit", requestId: "r1", target: {} as never, registryId: null, params: { text } as never },
        new AbortController().signal,
      );
    const withFile = "see @.ferryx-reference-chat-files/0b5f3c1e-2a4d-4c6b-8e9f-1a2b3c4d5e6f/a.png";
    const [en, ko, plain] = [await send("en", withFile), await send("ko", withFile), await send("ko", "no files")];
    expect(en.ok || ko.ok || plain.ok).toBe(false);
    if (en.ok || ko.ok || plain.ok) return;
    expect(en.code).toBe("NOT_FOUND");
    expect(en.message).not.toBe("a file in this message is gone");
    expect(ko.message).not.toBe(en.message);
    expect(plain.message).toBe("a file in this message is gone");
  });
});
