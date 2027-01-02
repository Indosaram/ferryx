import type { ChatLane } from "../transcript/contract";
import { type PickedFile, uploadFiles } from "./files";

it("discards every picked file even when upload stops early without reading bytes", async () => {
  const firstDiscard = jest.fn();
  const secondDiscard = jest.fn();
  const picked: readonly PickedFile[] = [
    { name: "a.png", type: "image/png", size: 10, bytes: jest.fn(async () => new Uint8Array()), discard: firstDiscard },
    { name: "b.png", type: "image/png", size: 10, bytes: jest.fn(async () => new Uint8Array()), discard: secondDiscard },
  ];
  const lane = { target: null } as unknown as ChatLane;

  const result = await uploadFiles(lane, picked, []);

  expect(result.files).toEqual([]);
  expect(result.problem).not.toBeNull();
  expect(firstDiscard).toHaveBeenCalledTimes(1);
  expect(secondDiscard).toHaveBeenCalledTimes(1);
});
