import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { AccountSignIn, loginCodeFromInput } from "./AccountSignIn";
import * as accountSessionModule from "../../remote/accountSession";
import { AccountSessionError } from "../../remote/accountSession";

describe("AccountSignIn - magic link auto sign-in polling", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    vi.useFakeTimers();
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("CASE A: requests magic link, displays info message, polls until approved, and stores token", async () => {
    const loginHandle = "a".repeat(64);
    const requestSpy = vi
      .spyOn(accountSessionModule, "requestLogin")
      .mockResolvedValue({ loginHandle });
    const pollSpy = vi
      .spyOn(accountSessionModule, "pollLogin")
      .mockResolvedValueOnce({ status: "pending" })
      .mockResolvedValueOnce({
        status: "approved",
        token: "tok-1",
        email: "user@example.com",
      });
    const storeSpy = vi
      .spyOn(accountSessionModule, "storeAccountSessionToken")
      .mockImplementation(() => {});
    const onSignIn = vi.fn();

    render(<AccountSignIn onSignIn={onSignIn} />);

    fireEvent.change(screen.getByLabelText("Email Address"), {
      target: { value: "user@example.com" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send Magic Link" }));
    });

    expect(requestSpy).toHaveBeenCalledWith("https://relay.ferryx.dev", "user@example.com");

    const infoMessage = screen.getByTestId("account-signin-info");
    expect(infoMessage).not.toBeNull();
    expect(infoMessage.textContent).toContain("will sign in automatically");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(pollSpy).toHaveBeenCalledTimes(1);
    expect(pollSpy).toHaveBeenCalledWith("https://relay.ferryx.dev", loginHandle);
    expect(storeSpy).not.toHaveBeenCalled();
    expect(onSignIn).not.toHaveBeenCalled();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(pollSpy).toHaveBeenCalledTimes(2);
    expect(storeSpy).toHaveBeenCalledWith("tok-1", "https://relay.ferryx.dev");
    expect(onSignIn).toHaveBeenCalledWith("tok-1", "user@example.com");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10000);
    });
    expect(pollSpy).toHaveBeenCalledTimes(2);
  });

  it("CASE B (transient): transient failure keeps polling and completes on subsequent approval", async () => {
    const loginHandle = "b".repeat(64);
    vi.spyOn(accountSessionModule, "requestLogin").mockResolvedValue({ loginHandle });
    const pollSpy = vi
      .spyOn(accountSessionModule, "pollLogin")
      .mockRejectedValueOnce(new TypeError("Load failed"))
      .mockResolvedValueOnce({
        status: "approved",
        token: "tok-2",
        email: "user2@example.com",
      });
    const storeSpy = vi
      .spyOn(accountSessionModule, "storeAccountSessionToken")
      .mockImplementation(() => {});
    const onSignIn = vi.fn();

    render(<AccountSignIn onSignIn={onSignIn} />);

    fireEvent.change(screen.getByLabelText("Email Address"), {
      target: { value: "user2@example.com" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send Magic Link" }));
    });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(pollSpy).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("account-signin-error")).toBeNull();
    expect(screen.getByTestId("account-signin-info")).not.toBeNull();
    expect(storeSpy).not.toHaveBeenCalled();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(pollSpy).toHaveBeenCalledTimes(2);
    expect(storeSpy).toHaveBeenCalledWith("tok-2", "https://relay.ferryx.dev");
    expect(onSignIn).toHaveBeenCalledWith("tok-2", "user2@example.com");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10000);
    });
    expect(pollSpy).toHaveBeenCalledTimes(2);
  });

  it("CASE B (terminal): terminal failure stops polling and displays error banner", async () => {
    const loginHandle = "c".repeat(64);
    vi.spyOn(accountSessionModule, "requestLogin").mockResolvedValue({ loginHandle });
    const terminalError = new AccountSessionError(
      "LOGIN_HANDLE_INVALID",
      "Invalid or expired login handle",
      401,
    );
    const pollSpy = vi
      .spyOn(accountSessionModule, "pollLogin")
      .mockRejectedValue(terminalError);
    const storeSpy = vi
      .spyOn(accountSessionModule, "storeAccountSessionToken")
      .mockImplementation(() => {});
    const onSignIn = vi.fn();

    render(<AccountSignIn onSignIn={onSignIn} />);

    fireEvent.change(screen.getByLabelText("Email Address"), {
      target: { value: "user3@example.com" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send Magic Link" }));
    });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(pollSpy).toHaveBeenCalledTimes(1);

    const errorBanner = screen.getByTestId("account-signin-error");
    expect(errorBanner).not.toBeNull();
    expect(errorBanner.textContent).toContain("That sign-in link has expired or is no longer valid.");
    expect(screen.getByTestId("error-detail").textContent).toContain("Invalid or expired login handle");
    expect(errorBanner.getAttribute("data-code")).toBe("LOGIN_HANDLE_INVALID");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10000);
    });
    expect(pollSpy).toHaveBeenCalledTimes(1);
    expect(storeSpy).not.toHaveBeenCalled();
    expect(onSignIn).not.toHaveBeenCalled();
  });

  it("resends a fresh link from the expired screen without retyping the email", async () => {
    const requestSpy = vi
      .spyOn(accountSessionModule, "requestLogin")
      .mockResolvedValue({ loginHandle: "d".repeat(64) });
    vi.spyOn(accountSessionModule, "pollLogin").mockResolvedValue({ status: "pending" });
    vi.spyOn(accountSessionModule, "storeAccountSessionToken").mockImplementation(() => {});

    render(<AccountSignIn onSignIn={vi.fn()} />);
    fireEvent.change(screen.getByLabelText("Email Address"), { target: { value: "user@example.com" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send Magic Link" }));
    });
    expect(requestSpy).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("button", { name: "Send a new link" })).toBeNull();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10 * 60 * 1000);
    });
    // The screen names the terminal reason structurally; the click below proves it is actionable.
    expect(screen.getByTestId("account-signin-error")).toHaveAttribute("data-code", "EXPIRED");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send a new link" }));
    });
    expect(requestSpy).toHaveBeenCalledTimes(2);
    expect(requestSpy).toHaveBeenLastCalledWith("https://relay.ferryx.dev", "user@example.com");
    expect(screen.queryByTestId("account-signin-error")).toBeNull();
    expect(screen.getByTestId("account-signin-info")).toHaveTextContent("user@example.com");
  });

  it("pasting the emailed link signs in with the code it carries", async () => {
    vi.spyOn(accountSessionModule, "requestLogin").mockResolvedValue({ loginHandle: "b".repeat(64) });
    vi.spyOn(accountSessionModule, "pollLogin").mockResolvedValue({ status: "pending" });
    const consumeSpy = vi
      .spyOn(accountSessionModule, "consumeLogin")
      .mockResolvedValue({ token: "tok-2", accountId: "usr_1", email: "user@example.com" });
    vi.spyOn(accountSessionModule, "storeAccountSessionToken").mockImplementation(() => {});
    const onSignIn = vi.fn();

    render(<AccountSignIn onSignIn={onSignIn} />);
    fireEvent.change(screen.getByLabelText("Email Address"), { target: { value: "user@example.com" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send Magic Link" }));
    });

    fireEvent.change(screen.getByLabelText("Sign-in Link"), {
      target: { value: " https://relay.ferryx.dev/login?code=abc123 " },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Sign In" }));
    });

    expect(consumeSpy).toHaveBeenCalledWith("https://relay.ferryx.dev", "abc123");
    expect(onSignIn).toHaveBeenCalledWith("tok-2", "user@example.com");
  });
});

describe("loginCodeFromInput", () => {
  it("takes the code from an emailed link and keeps a bare code as is", () => {
    expect(loginCodeFromInput("https://relay.ferryx.dev/login?code=abc123")).toBe("abc123");
    expect(loginCodeFromInput("  abc123  ")).toBe("abc123");
    expect(loginCodeFromInput("https://relay.ferryx.dev/login")).toBe("");
  });
});
