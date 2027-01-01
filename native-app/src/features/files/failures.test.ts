import { failureOf } from "./failures";

const answer = (status: number, code: string) => failureOf({ status, body: JSON.stringify({ error: { code, message: "words of the computer" } }) });

test("each reason the computer names has words of its own, and says what can pass", () => {
  const codes = ["FILE_OUTSIDE_WORKTREE", "FILE_NOT_SHOWN_IN_SESSION", "FILE_NOT_FOUND", "FILE_BINARY", "FILE_TOO_LARGE", "FILE_CHANGED", "SESSION_NOT_FOUND", "WORKTREE_NOT_FOUND", "PERMISSION_DENIED"];
  const said = codes.map((code) => answer(400, code));
  expect(new Set(said.map(({ message }) => message)).size).toBe(codes.length);
  expect(said.filter(({ retryable }) => retryable).map(({ detail }) => detail)).toEqual(["FILE_CHANGED, HTTP 400"]);
});

test("a reason this app does not know is not shown in the computer's words", () => {
  expect(answer(500, "NEW_REASON")).toMatchObject({ detail: "NEW_REASON, HTTP 500", retryable: true });
  expect(answer(500, "NEW_REASON").message).not.toContain("words of the computer");
});
