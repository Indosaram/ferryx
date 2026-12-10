import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BrowserChallengeBar } from "./BrowserChallengeBar";
import type { BrowserChallenge } from "../lib/browserTauri";
import { useNativeTerminalVisibility } from "../lib/nativeTerminalVisibility";

function NativeSurfaceProbe() {
  return <span data-testid="native-surface-probe">{String(useNativeTerminalVisibility())}</span>;
}

type Handler = (event: { payload: unknown }) => void;
const events = vi.hoisted(() => ({ handlers: new Map<string, Handler[]>() }));
const ipc = vi.hoisted(() => ({ invoke: vi.fn() }));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: Handler) => {
    events.handlers.set(name, [...(events.handlers.get(name) ?? []), handler]);
    return () => events.handlers.set(name, (events.handlers.get(name) ?? []).filter((h) => h !== handler));
  }),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: ipc.invoke, isTauri: () => true }));

function emit(name: string, payload: unknown) {
  act(() => {
    for (const handler of events.handlers.get(name) ?? []) handler({ payload });
  });
}

function fire(payload: BrowserChallenge) {
  emit("browser_challenge", payload);
}

async function subscribed() {
  await vi.waitFor(() => expect(events.handlers.get("browser_challenge")?.length ?? 0).toBeGreaterThan(0));
}

const certificate: BrowserChallenge = {
  browserId: "b1",
  challengeId: "c1",
  kind: "certificate",
  host: "self-signed.test",
  detail: "Issuer is not trusted",
};

const credentials: BrowserChallenge = {
  browserId: "b1",
  challengeId: "c2",
  kind: "credentials",
  host: "intranet.test",
  realm: "Staff",
};

describe("BrowserChallengeBar", () => {
  beforeEach(() => {
    events.handlers.clear();
    ipc.invoke.mockReset();
    ipc.invoke.mockResolvedValue(undefined);
  });
  afterEach(cleanup);

  it("offers Proceed once for an untrusted certificate and answers proceed", async () => {
    render(<BrowserChallengeBar browserId="b1" />);
    await subscribed();
    fire(certificate);
    const bar = await screen.findByTestId("browser-challenge-certificate");
    expect(bar).toHaveTextContent("self-signed.test");
    expect(bar).toHaveTextContent("Issuer is not trusted");
    fireEvent.click(screen.getByRole("button", { name: "Proceed once (unsafe)" }));
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_browser_answer_challenge", {
      browserId: "b1",
      challengeId: "c1",
      answer: { action: "proceed" },
    });
    expect(screen.queryByTestId("browser-challenge-certificate")).toBeNull();
  });

  it("Back to safety cancels the certificate challenge", async () => {
    render(<BrowserChallengeBar browserId="b1" />);
    await subscribed();
    fire(certificate);
    fireEvent.click(await screen.findByRole("button", { name: "Back to safety" }));
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_browser_answer_challenge", {
      browserId: "b1",
      challengeId: "c1",
      answer: { action: "cancel" },
    });
  });

  it("submits the typed user name and password for an HTTP login", async () => {
    render(<BrowserChallengeBar browserId="b1" />);
    await subscribed();
    fire(credentials);
    const form = await screen.findByTestId("browser-challenge-credentials");
    expect(form).toHaveTextContent("intranet.test");
    expect(form).toHaveTextContent("Staff");
    fireEvent.change(screen.getByLabelText("User name"), { target: { value: "ada" } });
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: "s3cret" } });
    fireEvent.click(screen.getByRole("button", { name: "Sign in" }));
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_browser_answer_challenge", {
      browserId: "b1",
      challengeId: "c2",
      answer: { action: "credentials", username: "ada", password: "s3cret" },
    });
  });

  it("Escape in the login form cancels it", async () => {
    render(<BrowserChallengeBar browserId="b1" />);
    await subscribed();
    fire(credentials);
    fireEvent.keyDown(await screen.findByLabelText("Password"), { key: "Escape" });
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_browser_answer_challenge", {
      browserId: "b1",
      challengeId: "c2",
      answer: { action: "cancel" },
    });
    expect(screen.queryByTestId("browser-challenge-credentials")).toBeNull();
  });

  it("ignores another tab's challenge and shows queued ones in order", async () => {
    render(<BrowserChallengeBar browserId="b1" />);
    await subscribed();
    fire({ ...certificate, browserId: "b2" });
    expect(screen.queryByTestId("browser-challenge-certificate")).toBeNull();
    fire(certificate);
    fire(credentials);
    fireEvent.click(await screen.findByRole("button", { name: "Proceed once (unsafe)" }));
    expect(await screen.findByTestId("browser-challenge-credentials")).toBeInTheDocument();
  });

  it("shows the structured error code when the answer is rejected", async () => {
    ipc.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_browser_answer_challenge") throw { code: "BROWSER_NOT_FOUND", message: "gone" };
      return undefined;
    });
    render(<BrowserChallengeBar browserId="b1" />);
    await subscribed();
    fire(certificate);
    fireEvent.click(await screen.findByRole("button", { name: "Back to safety" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("This tab is no longer open.");
  });

  it("drops a challenge the host closed (timed out or cancelled) and keeps other tabs' ones", async () => {
    render(<BrowserChallengeBar browserId="b1" />);
    await subscribed();
    await vi.waitFor(() => expect(events.handlers.get("browser_challenge_closed")?.length ?? 0).toBeGreaterThan(0));
    fire(certificate);
    fire(credentials);
    emit("browser_challenge_closed", { browserId: "b2", challengeId: "c1" });
    expect(screen.getByTestId("browser-challenge-certificate")).toBeInTheDocument();
    emit("browser_challenge_closed", { browserId: "b1", challengeId: "c1" });
    expect(screen.queryByTestId("browser-challenge-certificate")).toBeNull();
    expect(screen.getByTestId("browser-challenge-credentials")).toBeInTheDocument();
    emit("browser_challenge_closed", { browserId: "b1", challengeId: "c2" });
    expect(screen.queryByTestId("browser-challenge-credentials")).toBeNull();
  });

  it("keeps a challenge through URL and loading changes until the host closes it", async () => {
    render(<BrowserChallengeBar browserId="b1" />);
    await subscribed();
    await vi.waitFor(() => expect(events.handlers.get("browser_challenge_closed")?.length ?? 0).toBeGreaterThan(0));
    emit("browser_state_changed", { browserId: "b1", url: "https://self-signed.test/", loading: true });
    fire(certificate);
    // A redirect's URL update can reach the bar after the challenge it raised.
    emit("browser_state_changed", { browserId: "b1", url: "https://elsewhere.test/", loading: true });
    expect(screen.getByTestId("browser-challenge-certificate")).toBeInTheDocument();
    expect(ipc.invoke).not.toHaveBeenCalledWith("cmd_browser_answer_challenge", expect.anything());
    emit("browser_challenge_closed", { browserId: "b1", challengeId: "c1" });
    expect(screen.queryByTestId("browser-challenge-certificate")).toBeNull();
  });

  it("is not a dialog, so its own pane's native page view stays shown", async () => {
    render(
      <>
        <NativeSurfaceProbe />
        <BrowserChallengeBar browserId="b1" />
      </>,
    );
    await subscribed();
    fire(credentials);
    await screen.findByTestId("browser-challenge-credentials");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.queryByRole("alertdialog")).toBeNull();
    await act(async () => {});
    expect(screen.getByTestId("native-surface-probe")).toHaveTextContent("true");
  });
});
