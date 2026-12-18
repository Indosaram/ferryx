// Todo 37: the phone's git write confirmation. It only travels the paired end-to-end channel,
// names the worktree by workspace id and slug (never a path), binds the confirmation digest to the
// branch and head shown, reuses one request id across retries and holds an unknown outcome.
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { createHash } from "node:crypto";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { writeRepoId } from "../lib/gitWriteTypes";
import { APPROVAL_ISSUE_PATH, COMMIT_STAGE_ALL_UNSUPPORTED, remoteGitWriteBody, RemoteGitConfirmSheet, type RemoteGitConfirmSheetProps } from "./RemoteGitConfirmSheet";

const transport = vi.hoisted(() => ({
  relayE2EFor: vi.fn(),
  remoteFetchE2E: vi.fn(),
}));

vi.mock("./relayE2E", () => ({
  E2E_CHANNEL_REQUIRED: "E2E_CHANNEL_REQUIRED",
  relayE2EFor: transport.relayE2EFor,
  remoteFetchE2E: transport.remoteFetchE2E,
}));

const BASE = "https://relay.example.test/host/machine-1";
const HEAD = "a".repeat(40);
const HEAD2 = "b".repeat(40);
const BRANCH = "ferryx/ws-1/feature";

function reply(status: number, body: unknown): Response {
  return { ok: status >= 200 && status < 300, status, json: async () => body } as unknown as Response;
}

function posted(): Array<{ path: string; body: Record<string, unknown> }> {
  return transport.remoteFetchE2E.mock.calls.map(([, path, init]) => ({
    path: path as string,
    body: JSON.parse((init as RequestInit).body as string) as Record<string, unknown>,
  }));
}

function renderSheet(overrides: Partial<RemoteGitConfirmSheetProps> = {}) {
  const props: RemoteGitConfirmSheetProps = {
    baseUrl: BASE,
    token: "device-token",
    workspaceId: "ws-1",
    slug: "feature",
    action: "prMergeSquash",
    head: { head: HEAD, branch: BRANCH },
    baseBranch: "main",
    prNumber: 12,
    approvalReceiptId: "approval-1",
    refreshGitState: vi.fn(async () => ({ head: HEAD, branch: BRANCH })),
    onClose: vi.fn(),
    ...overrides,
  };
  render(<RemoteGitConfirmSheet {...props} />);
  return props;
}

const confirmButton = (label = "Confirm squash merge") => screen.getByRole("button", { name: label });

beforeEach(() => {
  transport.relayE2EFor.mockReset().mockReturnValue({ fetchLike: vi.fn(), openWebSocket: vi.fn() });
  transport.remoteFetchE2E.mockReset();
});

afterEach(cleanup);

describe("RemoteGitConfirmSheet", () => {
  it("refuses to send anything without the paired end-to-end channel", () => {
    transport.relayE2EFor.mockReturnValue(null);
    renderSheet();
    expect(screen.getByTestId("remote-git-e2e-required").getAttribute("data-error-code")).toBe("E2E_CHANNEL_REQUIRED");
    expect(confirmButton()).toBeDisabled();
    fireEvent.click(confirmButton());
    expect(transport.remoteFetchE2E).not.toHaveBeenCalled();
  });

  it("shows branch, short head and the irreversible badge, and binds the digest to them", async () => {
    transport.remoteFetchE2E.mockResolvedValue(
      reply(200, {
        requestId: "r",
        action: "prMergeSquash",
        repoId: "ws-1/ws-1/feature",
        repository: "o/r",
        prNumber: 12,
        headBranch: BRANCH,
        baseBranch: "main",
        expectedHeadSha: HEAD,
        status: "applied",
        recordedAtMs: 1,
      }),
    );
    renderSheet();
    expect(screen.getByTestId("git-write-head-branch")).toHaveTextContent(BRANCH);
    expect(screen.getByTestId("git-write-expected-head")).toHaveTextContent(HEAD.slice(0, 8));
    expect(screen.getByTestId("git-write-irreversible")).toBeInTheDocument();

    fireEvent.click(confirmButton());
    expect(await screen.findByTestId("git-write-receipt")).toHaveTextContent("Squash merged o/r#12");

    const [{ path, body }] = posted();
    expect(path).toBe("/api/v1/github/pr/merge");
    const confirmation = body.confirmation as Record<string, unknown>;
    const digest = createHash("sha256")
      .update(JSON.stringify(["ferryx.write-confirmation.v1", "prMergeSquash", "ws-1/ws-1/feature", BRANCH, "main", HEAD, confirmation.requestId, 12]))
      .digest("hex");
    expect(body).toEqual({
      workspaceId: "ws-1",
      slug: "feature",
      approvalReceiptId: "approval-1",
      confirmation: {
        repoId: "ws-1/ws-1/feature",
        headBranch: BRANCH,
        baseBranch: "main",
        expectedHeadSha: HEAD,
        action: "prMergeSquash",
        requestId: confirmation.requestId,
        prNumber: 12,
        confirmationDigest: digest,
      },
    });
    const [, , init] = transport.remoteFetchE2E.mock.calls[0];
    expect((init as RequestInit).headers).toEqual({ Authorization: "Bearer device-token", "Content-Type": "application/json" });
  });

  it("sends one write for a double tap and retries a transient refusal with the same request id", async () => {
    let answer: (value: Response) => void = () => undefined;
    transport.remoteFetchE2E.mockImplementationOnce(() => new Promise<Response>((resolve) => {
      answer = resolve;
    }));
    renderSheet({ action: "land", prNumber: null });
    fireEvent.click(confirmButton("Confirm land"));
    fireEvent.click(confirmButton("Working..."));
    expect(transport.remoteFetchE2E).toHaveBeenCalledTimes(1);

    answer(reply(409, { code: "REQUEST_IN_PROGRESS", message: "still running" }));
    expect((await screen.findByTestId("git-write-error")).getAttribute("data-error-code")).toBe("REQUEST_IN_PROGRESS");
    transport.remoteFetchE2E.mockResolvedValueOnce(reply(200, { kind: "upToDate", upstreamHead: HEAD }));
    fireEvent.click(confirmButton("Retry land"));
    await screen.findByTestId("git-write-receipt");

    const [first, second] = posted();
    expect(first.path).toBe("/api/v1/worktrees/land");
    expect((second.body.confirmation as { requestId: string }).requestId).toBe((first.body.confirmation as { requestId: string }).requestId);
  });

  it("holds OPERATION_OUTCOME_UNKNOWN and never offers to resend", async () => {
    transport.remoteFetchE2E.mockResolvedValue(reply(504, { code: "OPERATION_OUTCOME_UNKNOWN", message: "reply lost" }));
    renderSheet();
    fireEvent.click(confirmButton());

    const held = await screen.findByTestId("git-write-held");
    expect(held).toHaveTextContent("do not resend");
    expect(confirmButton()).toBeDisabled();
    fireEvent.click(confirmButton());
    expect(transport.remoteFetchE2E).toHaveBeenCalledTimes(1);
  });

  it("treats a connection dropped mid-send as an unknown outcome", async () => {
    transport.remoteFetchE2E.mockRejectedValue(new Error("tunnel closed"));
    renderSheet({ action: "push" });
    fireEvent.click(confirmButton("Confirm push"));
    expect((await screen.findByTestId("git-write-held")).getAttribute("data-error-code")).toBe("OPERATION_OUTCOME_UNKNOWN");
    expect(confirmButton("Confirm push")).toBeDisabled();
  });

  it("re-reads the git state on GIT_HEAD_MOVED and confirms again with a new request id and head", async () => {
    const refreshGitState = vi.fn(async () => ({ head: HEAD2, branch: BRANCH }));
    transport.remoteFetchE2E.mockResolvedValueOnce(reply(409, { code: "GIT_HEAD_MOVED", message: "moved" }));
    renderSheet({ refreshGitState });
    fireEvent.click(confirmButton());

    expect(await screen.findByTestId("git-write-moved")).toBeInTheDocument();
    await waitFor(() => expect(screen.getByTestId("git-write-expected-head")).toHaveTextContent(HEAD2.slice(0, 8)));
    expect(refreshGitState).toHaveBeenCalledTimes(1);

    transport.remoteFetchE2E.mockResolvedValueOnce(
      reply(200, { requestId: "r", action: "prMergeSquash", repoId: "ws-1/ws-1/feature", repository: "o/r", headBranch: BRANCH, baseBranch: "main", expectedHeadSha: HEAD2, status: "applied", recordedAtMs: 1 }),
    );
    fireEvent.click(confirmButton());
    await screen.findByTestId("git-write-receipt");
    const [first, second] = posted().map((call) => call.body.confirmation as { requestId: string; expectedHeadSha: string });
    expect(second.expectedHeadSha).toBe(HEAD2);
    expect(second.requestId).not.toBe(first.requestId);
  });

  it("asks the computer to approve the shown digest before a merge and sends the receipt it issued", async () => {
    const worktreePath = "/repo/.ferryx-worktrees/ws-1/feature";
    transport.remoteFetchE2E
      .mockResolvedValueOnce(reply(200, { receiptId: "receipt-9" }))
      .mockResolvedValueOnce(
        reply(200, { requestId: "r", action: "prMergeSquash", repoId: "ws-1/ws-1/feature", repository: "o/r", prNumber: 12, headBranch: BRANCH, baseBranch: "main", expectedHeadSha: HEAD, status: "applied", recordedAtMs: 1 }),
      );
    renderSheet({ approvalReceiptId: null, worktreePath });
    const shownDigest = screen.getByTestId("git-write-digest").getAttribute("title");

    fireEvent.click(confirmButton());
    await screen.findByTestId("git-write-receipt");

    const [issue, merge] = posted();
    expect(issue).toEqual({ path: APPROVAL_ISSUE_PATH, body: { op: "prMergeSquash", targetDigest: shownDigest, worktreePath } });
    expect(merge.path).toBe("/api/v1/github/pr/merge");
    expect(merge.body.approvalReceiptId).toBe("receipt-9");
    expect((merge.body.confirmation as { confirmationDigest: string }).confirmationDigest).toBe(shownDigest);
    const [, , issueInit] = transport.remoteFetchE2E.mock.calls[0];
    expect((issueInit as RequestInit).headers).toEqual({ Authorization: "Bearer device-token", "Content-Type": "application/json" });
  });

  it("sends no write when the approval is refused, and lets the person retry", async () => {
    transport.remoteFetchE2E.mockResolvedValueOnce(reply(403, { code: "APPROVAL_REQUIRED", message: "owner must approve" }));
    renderSheet({ action: "land", prNumber: null, approvalReceiptId: null, worktreePath: "/repo/.ferryx-worktrees/ws-1/feature" });
    fireEvent.click(confirmButton("Confirm land"));

    expect((await screen.findByTestId("git-write-error")).getAttribute("data-error-code")).toBe("APPROVAL_REQUIRED");
    expect(posted().map((call) => call.path)).toEqual([APPROVAL_ISSUE_PATH]);
    expect(confirmButton("Retry land")).not.toBeDisabled();
  });

  it("commits with the message typed on the phone, fenced to the head shown", async () => {
    transport.remoteFetchE2E.mockResolvedValue(
      reply(200, { requestId: "r", op: "commit", repoId: "ws-1/ws-1/feature", branch: BRANCH, expectedHead: HEAD, resultingHead: HEAD2, status: "applied", recordedAtMs: 1 }),
    );
    renderSheet({ action: "commit", prNumber: null, approvalReceiptId: null, commitStageAllSupported: true });
    expect(screen.getByLabelText("Include all changes")).toBeChecked();
    expect(screen.getByTestId("git-write-blocker")).toHaveTextContent("The commit message is empty.");
    expect(confirmButton("Confirm commit")).toBeDisabled();

    fireEvent.change(screen.getByLabelText("Commit message"), { target: { value: "fix: phone commit" } });
    fireEvent.click(confirmButton("Confirm commit"));
    expect((await screen.findByTestId("git-write-receipt")).getAttribute("data-outcome")).toBe("commit");

    const [{ path, body }] = posted();
    expect(path).toBe("/api/v1/worktrees/commit");
    expect(body).toEqual({
      workspaceId: "ws-1",
      slug: "feature",
      requestId: body.requestId,
      expectedHead: HEAD,
      expectedBranch: BRANCH,
      message: "fix: phone commit",
      stageAll: true,
    });
    expect(typeof body.requestId).toBe("string");
  });

  it("never sends stageAll to a computer that does not advertise it", async () => {
    transport.remoteFetchE2E.mockResolvedValue(
      reply(200, { requestId: "r", op: "commit", repoId: "ws-1/ws-1/feature", branch: BRANCH, expectedHead: HEAD, resultingHead: HEAD2, status: "applied", recordedAtMs: 1 }),
    );
    renderSheet({ action: "commit", prNumber: null, approvalReceiptId: null, commitMessage: "staged only" });
    expect(screen.getByTestId("git-write-blocker")).toHaveTextContent(COMMIT_STAGE_ALL_UNSUPPORTED);
    expect(confirmButton("Confirm commit")).toBeDisabled();

    fireEvent.click(screen.getByLabelText("Include all changes"));
    fireEvent.click(confirmButton("Confirm commit"));
    await screen.findByTestId("git-write-receipt");
    const [{ body }] = posted();
    expect(body).not.toHaveProperty("stageAll");
    expect(body.message).toBe("staged only");
  });

  it("pushes through the fenced push route with ids and the fence only", async () => {
    transport.remoteFetchE2E.mockResolvedValue(
      reply(200, { requestId: "r", op: "push", repoId: "ws-1/ws-1/feature", branch: BRANCH, expectedHead: HEAD, remoteRef: "origin:refs/heads/feature", status: "applied", recordedAtMs: 1 }),
    );
    renderSheet({ action: "push", prNumber: null, approvalReceiptId: null });
    expect(screen.queryByLabelText("Commit message")).not.toBeInTheDocument();
    fireEvent.click(confirmButton("Confirm push"));
    expect((await screen.findByTestId("git-write-receipt")).getAttribute("data-outcome")).toBe("push");

    const [{ path, body }] = posted();
    expect(path).toBe("/api/v1/worktrees/push");
    expect(body).toEqual({ workspaceId: "ws-1", slug: "feature", requestId: body.requestId, expectedHead: HEAD, expectedBranch: BRANCH });
  });

  it("shows a push the remote rejected as GIT_PUSH_REJECTED", async () => {
    transport.remoteFetchE2E.mockResolvedValue(
      reply(200, { requestId: "r", op: "push", repoId: "ws-1/ws-1/feature", branch: BRANCH, expectedHead: HEAD, status: "rejected", recordedAtMs: 1 }),
    );
    renderSheet({ action: "push", prNumber: null, approvalReceiptId: null });
    fireEvent.click(confirmButton("Confirm push"));
    expect((await screen.findByTestId("git-write-error")).getAttribute("data-error-code")).toBe("GIT_PUSH_REJECTED");
  });

  it("builds commit and push bodies from ids and the fence only, never a path", () => {
    const base = {
      workspaceId: "ws-1",
      slug: "feature",
      requestId: "req-1",
      head: { head: HEAD, branch: BRANCH },
      commitMessage: "fix",
      title: "",
      body: "",
      confirmation: null,
      approvalReceiptId: null,
    };
    expect(remoteGitWriteBody({ ...base, action: "commit" })).toEqual({
      workspaceId: "ws-1",
      slug: "feature",
      requestId: "req-1",
      expectedHead: HEAD,
      expectedBranch: BRANCH,
      message: "fix",
    });
    expect(remoteGitWriteBody({ ...base, action: "push" })).toEqual({
      workspaceId: "ws-1",
      slug: "feature",
      requestId: "req-1",
      expectedHead: HEAD,
      expectedBranch: BRANCH,
    });
    // The root checkout is addressed by workspace alone (hosts advertising gitRootCheckout).
    expect(remoteGitWriteBody({ ...base, slug: null, action: "push" })).toEqual({
      workspaceId: "ws-1",
      requestId: "req-1",
      expectedHead: HEAD,
      expectedBranch: BRANCH,
    });
    expect(writeRepoId("ws-1", null)).toBe("ws-1/ws-1");
    expect(writeRepoId("ws-1", "feature")).toBe("ws-1/ws-1/feature");
  });
});
