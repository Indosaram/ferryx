import "@testing-library/jest-dom/vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { APPROVE_PENDING_CODE_KEY, ApprovePage, isApproveRoute } from "./ApprovePage";
import { RemoteApp } from "./RemoteApp";
import * as accountSessionModule from "./accountSession";
import { AccountSessionError, type MachineRequestView } from "./accountSession";

const relayUrl = "https://relay.example.com";
const nowSecs = Date.parse("2026-11-26T00:00:00Z") / 1000;
const request: MachineRequestView = {
  requestId: "req-1",
  machineId: "mach-new",
  displayName: "noye",
  platform: "linux",
  appVersion: "2026.1023.1",
  requesterIp: "203.0.113.42",
  createdAt: nowSecs,
  expiresAt: nowSecs + 900,
};

async function flush() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("ApprovePage", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    vi.useFakeTimers();
    vi.setSystemTime(nowSecs * 1000);
    sessionStorage.clear();
    window.history.replaceState(null, "", "/approve?code=abcd-efgh");
    vi.spyOn(accountSessionModule, "resolveAccountOrigin").mockResolvedValue(relayUrl);
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    window.history.replaceState(null, "", "/");
  });

  it("isApproveRoute matches /approve with or without a trailing slash only", () => {
    expect(isApproveRoute("/approve")).toBe(true);
    expect(isApproveRoute("/approve/")).toBe(true);
    expect(isApproveRoute("/")).toBe(false);
    expect(isApproveRoute("/approve/extra")).toBe(false);
  });

  it("signed out: shows the account login page and keeps the code out of the URL", async () => {
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue(null);
    const consume = vi.spyOn(accountSessionModule, "consumeLogin");
    const lookup = vi.spyOn(accountSessionModule, "lookupMachineRequest");
    render(<ApprovePage relayUrl={relayUrl} />);
    await flush();

    expect(screen.getByPlaceholderText("name@example.com")).toBeInTheDocument();
    // The approval code is not a magic-link login code.
    expect(window.location.search).toBe("");
    expect(consume).not.toHaveBeenCalled();
    expect(lookup).not.toHaveBeenCalled();
    expect(sessionStorage.getItem(APPROVE_PENDING_CODE_KEY)).toBe("abcd-efgh");
  });

  it("signed in: looks up the ?code= request and approves it", async () => {
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue("tok");
    const lookup = vi.spyOn(accountSessionModule, "lookupMachineRequest").mockResolvedValue(request);
    const approve = vi.spyOn(accountSessionModule, "approveMachineRequest").mockResolvedValue({ machineId: "mach-new" });
    const deny = vi.spyOn(accountSessionModule, "denyMachineRequest").mockResolvedValue(undefined);
    render(<ApprovePage relayUrl={relayUrl} />);
    await flush();

    expect(lookup).toHaveBeenCalledWith(relayUrl, "tok", "ABCD-EFGH");
    expect(screen.getByTestId("approve-page-code-display")).toHaveTextContent("ABCD-EFGH");
    expect(screen.getByTestId("machine-approval-card")).toHaveTextContent("noye");
    expect(screen.getByRole("button", { name: "Deny" })).toHaveFocus();

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Approve" })); });
    expect(approve).toHaveBeenCalledWith(relayUrl, "tok", "req-1", "ABCD-EFGH");
    expect(deny).not.toHaveBeenCalled();
    expect(sessionStorage.getItem(APPROVE_PENDING_CODE_KEY)).toBeNull();
  });

  it("retries the identical code when the first lookup fails transiently", async () => {
    // Given: a transient failure for the initial approval code.
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue("tok");
    const lookup = vi.spyOn(accountSessionModule, "lookupMachineRequest")
      .mockRejectedValueOnce(new TypeError("Network unavailable"))
      .mockResolvedValueOnce(request);
    render(<ApprovePage relayUrl={relayUrl} />);
    await flush();
    expect(screen.getByRole("alert")).toBeInTheDocument();

    // When: the unchanged code is submitted again.
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Find computer" })); });

    // Then: a second lookup recovers the request.
    expect(lookup).toHaveBeenCalledTimes(2);
    expect(lookup).toHaveBeenLastCalledWith(relayUrl, "tok", "ABCD-EFGH");
    expect(screen.getByTestId("machine-approval-card")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("returns to empty code entry when a different code is requested", async () => {
    // Given: a loaded approval card.
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue("tok");
    const lookup = vi.spyOn(accountSessionModule, "lookupMachineRequest").mockResolvedValue(request);
    render(<ApprovePage relayUrl={relayUrl} />);
    await flush();

    // When: the user chooses a different code.
    fireEvent.click(screen.getByRole("button", { name: "Enter a different code" }));

    // Then: the card and stored code are cleared without another lookup.
    expect(screen.queryByTestId("machine-approval-card")).toBeNull();
    expect(screen.getByLabelText("Approval code")).toHaveValue("");
    expect(sessionStorage.getItem(APPROVE_PENDING_CODE_KEY)).toBeNull();
    expect(lookup).toHaveBeenCalledTimes(1);
  });

  it.each(["Approve", "Deny"] as const)("confirms the terminal continues when %s completes", async (decision) => {
    // Given: a loaded request with successful decision endpoints.
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue("tok");
    vi.spyOn(accountSessionModule, "lookupMachineRequest").mockResolvedValue(request);
    const approve = vi.spyOn(accountSessionModule, "approveMachineRequest").mockResolvedValue({ machineId: "mach-new" });
    const deny = vi.spyOn(accountSessionModule, "denyMachineRequest").mockResolvedValue(undefined);
    render(<ApprovePage relayUrl={relayUrl} />);
    await flush();

    // When: the user completes the selected decision.
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: decision })); });

    // Then: confirmation replaces the approval card and never funnels into the web app.
    expect({ Approve: approve, Deny: deny }[decision]).toHaveBeenCalledWith(relayUrl, "tok", "req-1", "ABCD-EFGH");
    expect(screen.getByRole("status")).toBeInTheDocument();
    expect(screen.queryByTestId("machine-approval-card")).toBeNull();
    // Only an approval promises that the terminal takes over; a denial says the opposite.
    expect(screen.getByTestId("approve-page-done")).toHaveTextContent(
      { Approve: "You are not signed in here", Deny: "was not added to your account" }[decision],
    );
    expect(screen.queryByRole("link", { name: "Open Ferryx" })).toBeNull();
    expect(screen.getByRole("button", { name: "Approve another computer" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Deny" })).toBeNull();
    expect(sessionStorage.getItem(APPROVE_PENDING_CODE_KEY)).toBeNull();
  });

  it("starts another approval when a completed request is cleared", async () => {
    // Given: a completed approval.
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue("tok");
    vi.spyOn(accountSessionModule, "lookupMachineRequest").mockResolvedValue(request);
    vi.spyOn(accountSessionModule, "approveMachineRequest").mockResolvedValue({ machineId: "mach-new" });
    render(<ApprovePage relayUrl={relayUrl} />);
    await flush();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Approve" })); });

    // When: another computer needs approval.
    fireEvent.click(screen.getByRole("button", { name: "Approve another computer" }));

    // Then: empty code entry replaces the completed request.
    expect(screen.getByLabelText("Approval code")).toHaveValue("");
    expect(screen.queryByTestId("machine-approval-card")).toBeNull();
    expect(screen.queryByTestId("approve-page-done")).toBeNull();
  });

  it("signs in, then continues to the lookup with the remembered code", async () => {
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue(null);
    const lookup = vi.spyOn(accountSessionModule, "lookupMachineRequest").mockResolvedValue(request);
    vi.spyOn(accountSessionModule, "requestLogin").mockResolvedValue({ loginHandle: "h" });
    vi.spyOn(accountSessionModule, "pollLogin").mockResolvedValue({ status: "approved", token: "new-tok", email: "a@b.c" });
    vi.spyOn(accountSessionModule, "storeAccountSessionToken").mockImplementation(() => {});
    vi.useFakeTimers();
    try {
      render(<ApprovePage relayUrl={relayUrl} />);
      await flush();
      fireEvent.change(screen.getByPlaceholderText("name@example.com"), { target: { value: "a@b.c" } });
      await act(async () => { fireEvent.submit(screen.getByPlaceholderText("name@example.com").closest("form")!); });
      await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
      await flush();
    } finally {
      vi.useRealTimers();
    }
    expect(lookup).toHaveBeenCalledWith(relayUrl, "new-tok", "ABCD-EFGH");
    expect(screen.getByTestId("machine-approval-card")).toBeInTheDocument();
  });

  it("maps a foreign-account lookup refusal by code", async () => {
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue("tok");
    vi.spyOn(accountSessionModule, "lookupMachineRequest").mockRejectedValue(
      new AccountSessionError("MACHINE_REQUEST_FOREIGN_ACCOUNT", "raw", 403),
    );
    render(<ApprovePage relayUrl={relayUrl} />);
    await flush();
    expect(screen.getByRole("alert")).toHaveTextContent(/different Ferryx account/);
    expect(screen.queryByTestId("machine-approval-card")).toBeNull();
  });

  it("drops an expired session back to sign-in on UNAUTHORIZED", async () => {
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue("old");
    const clear = vi.spyOn(accountSessionModule, "clearStoredAccountSessionToken").mockImplementation(() => {});
    vi.spyOn(accountSessionModule, "lookupMachineRequest").mockRejectedValue(
      new AccountSessionError("UNAUTHORIZED", "expired", 401),
    );
    render(<ApprovePage relayUrl={relayUrl} />);
    await flush();
    expect(clear).toHaveBeenCalled();
    expect(screen.getByPlaceholderText("name@example.com")).toBeInTheDocument();
  });

  it("without a code asks for one", async () => {
    window.history.replaceState(null, "", "/approve");
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue("tok");
    const lookup = vi.spyOn(accountSessionModule, "lookupMachineRequest").mockResolvedValue(request);
    render(<ApprovePage relayUrl={relayUrl} />);
    await flush();
    expect(lookup).not.toHaveBeenCalled();
    fireEvent.change(screen.getByLabelText("Approval code"), { target: { value: "wxyz2345" } });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Find computer" })); });
    await flush();
    expect(lookup).toHaveBeenCalledWith(relayUrl, "tok", "WXYZ-2345");
  });
});

describe("RemoteApp /approve route", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    vi.useFakeTimers();
    vi.setSystemTime(nowSecs * 1000);
    sessionStorage.clear();
    localStorage.clear();
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    window.history.replaceState(null, "", "/");
  });

  it("renders the approval flow instead of the remote workspace", async () => {
    window.history.replaceState(null, "", "/approve?code=ABCD-EFGH");
    vi.spyOn(accountSessionModule, "resolveAccountOrigin").mockResolvedValue(relayUrl);
    vi.spyOn(accountSessionModule, "getStoredAccountSessionToken").mockReturnValue("tok");
    const lookup = vi.spyOn(accountSessionModule, "lookupMachineRequest").mockResolvedValue(request);
    render(<RemoteApp />);
    await flush();

    expect(lookup).toHaveBeenCalledWith(relayUrl, "tok", "ABCD-EFGH");
    expect(screen.getByRole("heading", { name: "Approve a computer" })).toBeInTheDocument();
    expect(screen.getByTestId("machine-approval-card")).toBeInTheDocument();
  });
});
