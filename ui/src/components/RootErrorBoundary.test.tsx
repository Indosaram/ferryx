import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { RootErrorBoundary } from "./RootErrorBoundary";

vi.mock("../lib/tauri", () => ({
  bootTrace: vi.fn(async () => undefined),
}));

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function CrashOnRender(): never {
  throw new TypeError("undefined is not an object (evaluating 'n.sessionRef')");
}

describe("RootErrorBoundary", () => {
  it("renders children when there is no error", () => {
    render(
      <RootErrorBoundary>
        <div>Healthy UI</div>
      </RootErrorBoundary>,
    );
    expect(screen.getByText("Healthy UI")).toBeTruthy();
  });

  it("catches render errors and renders a reload fallback instead of a blank screen", () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    const onReload = vi.fn();
    render(
      <RootErrorBoundary onReload={onReload}>
        <CrashOnRender />
      </RootErrorBoundary>,
    );
    expect(screen.getByRole("alert")).toBeTruthy();
    expect(screen.getByText(/unexpected UI error/i)).toBeTruthy();
    expect(screen.getByText(/n\.sessionRef/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Reload" }));
    expect(onReload).toHaveBeenCalledTimes(1);
  });
});
