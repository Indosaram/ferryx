import "@testing-library/jest-dom/vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  DAEMON_CONNECTION_COPY,
  DaemonConnectionBanner,
  type ProjectConnectionError,
} from "./DaemonConnectionBanner";

function daemonConnectionErrorCodes(): string[] {
  const source = readFileSync(resolve(process.cwd(), "../crates/ferryx-foundation/src/ipc_error.rs"), "utf8");
  const body = source.slice(source.indexOf("pub enum IpcErrorCode {"));
  const variants = body.slice(0, body.indexOf("\n}")).match(/^\s{4}([A-Z][A-Za-z0-9]*),/gm) ?? [];
  return variants
    .map((line) => line.trim().replace(/,$/, ""))
    .filter((name) => name.startsWith("Daemon") || name === "HostUnavailable")
    .map((name) => name.replace(/([a-z0-9])([A-Z])/g, "$1_$2").toUpperCase());
}

describe("DaemonConnectionBanner", () => {
  afterEach(() => {
    cleanup();
  });

  it("maps every daemon-client connection error code the backend can emit", () => {
    const codes = daemonConnectionErrorCodes();
    expect(codes).toEqual(expect.arrayContaining([
      "DAEMON_BUSY", "HOST_UNAVAILABLE", "DAEMON_RETIRING", "DAEMON_DETACH_UNAVAILABLE",
    ]));
    for (const code of codes) {
      expect(DAEMON_CONNECTION_COPY[code], code).toBeDefined();
    }
    // Never emitted by the backend; a mapping for it would hide unmapped real codes.
    expect(DAEMON_CONNECTION_COPY.DAEMON_UNAVAILABLE).toBeUndefined();
  });

  it.each(["HOST_UNAVAILABLE", "DAEMON_BUSY", "DAEMON_RETIRING"])(
    "renders only a compact reconnecting status row for %s in both variants",
    (code) => {
      for (const variant of ["banner", "toast"] as const) {
        cleanup();
        render(
          <DaemonConnectionBanner
            variant={variant}
            error={{ code, message: "raw backend text" }}
            onRetry={vi.fn()}
            onDismiss={vi.fn()}
          />,
        );

        const banner = screen.getByTestId("daemon-connection-banner");
        expect(banner).toHaveAttribute("role", "status");
        expect(screen.getByText("Reconnecting…")).toBeInTheDocument();
        expect(screen.queryByRole("alert")).toBeNull();
        expect(screen.queryByTestId("daemon-connection-retry")).toBeNull();
        expect(screen.queryByText("raw backend text")).toBeNull();
        expect(screen.queryByText(code)).toBeNull();
        expect(screen.queryByText(DAEMON_CONNECTION_COPY[code])).toBeNull();
      }
    },
  );

  it.each([
    "DAEMON_DETACH_UNAVAILABLE",
    "DAEMON_ACCESS_DENIED",
    "DAEMON_PROTOCOL_MISMATCH",
    "DAEMON_UPGRADE_REQUIRED",
  ])(
    "renders one plain sentence for %s and keeps the code behind Details",
    (code) => {
      const onRetry = vi.fn();
      render(<DaemonConnectionBanner error={{ code, message: "raw backend text" }} onRetry={onRetry} />);

      expect(screen.getByRole("alert")).toBeInTheDocument();
      expect(screen.getByText(DAEMON_CONNECTION_COPY[code])).toBeInTheDocument();

      const detail = screen.getByTestId("error-detail");
      expect(detail).toHaveTextContent(`${code}: raw backend text`);
      expect(detail.closest("details")).not.toHaveAttribute("open");
      expect(screen.queryByText(code)).toBeNull();

      const retryBtn = screen.getByTestId("daemon-connection-retry");
      fireEvent.click(retryBtn);
      expect(onRetry).toHaveBeenCalledTimes(1);
    },
  );

  it("renders generic/other error code with a plain sentence and hides raw details behind Details", () => {
    const error: ProjectConnectionError = {
      code: "PROJECT_NOT_FOUND",
      message: "The requested project path does not exist on disk.",
    };
    const onRetry = vi.fn();

    render(<DaemonConnectionBanner error={error} onRetry={onRetry} />);

    expect(screen.getByRole("alert")).toBeInTheDocument();
    expect(screen.getByText("Couldn't open this project. Something went wrong. Try again.")).toBeInTheDocument();

    const detail = screen.getByTestId("error-detail");
    expect(detail).toHaveTextContent("PROJECT_NOT_FOUND: The requested project path does not exist on disk.");
    expect(detail.closest("details")).not.toHaveAttribute("open");

    const retryBtn = screen.getByTestId("daemon-connection-retry");
    fireEvent.click(retryBtn);
    expect(onRetry).toHaveBeenCalledTimes(1);
  });
});
