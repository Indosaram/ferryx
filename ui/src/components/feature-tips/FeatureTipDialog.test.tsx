import { act, cleanup, render, screen } from "@testing-library/react";
import { useRef } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/tauri")>()),
  setNativeTerminalDomOverlayInput: vi.fn(async () => undefined),
}));

import { FEATURE_TIPS } from "../../lib/featureTips";
import { resetNativeTerminalVisibilityForTests, useNativeSurfaceUnobstructed } from "../../lib/nativeTerminalVisibility";
import { FeatureTipDialog } from "./FeatureTipDialog";

/** Stands in for a restored browser pane: its native page view shows only while unobstructed. */
function NativePageView() {
  const ref = useRef<HTMLDivElement>(null);
  const unobstructed = useNativeSurfaceUnobstructed(ref);
  return <div ref={ref} data-testid="native-page" data-shown={String(unobstructed)} />;
}

const teammateTip = FEATURE_TIPS.find((tip) => tip.id === "supervisor-teammate")!;

function screenWith(tipOpen: boolean) {
  return (
    <>
      <NativePageView />
      {tipOpen ? <FeatureTipDialog tip={teammateTip} shortcut="Cmd+J" onClose={() => undefined} onAction={() => undefined} /> : null}
    </>
  );
}

describe("FeatureTipDialog over a native page view", () => {
  beforeEach(resetNativeTerminalVisibilityForTests);
  afterEach(() => {
    cleanup();
    resetNativeTerminalVisibilityForTests();
  });

  it("hides the native page while the startup tip is open, as every app modal does", async () => {
    const view = render(screenWith(false));
    expect(screen.getByTestId("native-page")).toHaveAttribute("data-shown", "true");

    await act(async () => view.rerender(screenWith(true)));
    expect(screen.getByRole("dialog", { name: teammateTip.title })).toBeInTheDocument();
    expect(screen.getByTestId("native-page")).toHaveAttribute("data-shown", "false");

    await act(async () => view.rerender(screenWith(false)));
    expect(screen.getByTestId("native-page")).toHaveAttribute("data-shown", "true");
  });
});
