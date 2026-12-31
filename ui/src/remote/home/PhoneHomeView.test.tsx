import { act, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { PhoneSupervisorHomeProps } from "../supervisorPanel/PhoneSupervisorHome";
import { PhoneHomeView } from "./PhoneHomeView";

describe("PhoneHomeView", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("takes the tab bar away while the soft keyboard is open", () => {
    const viewport = Object.assign(new EventTarget(), { height: window.innerHeight, offsetTop: 0 });
    vi.stubGlobal("visualViewport", viewport);
    render(
      <PhoneHomeView
        panel={{ state: { kind: "loading" }, now: 0 } as unknown as PhoneSupervisorHomeProps}
        destination="worktrees"
        onSelectTab={() => undefined}
        worktrees={<div />}
      />,
    );
    const nav = screen.getByTestId("phone-home-nav");
    expect(nav).toBeVisible();

    act(() => {
      viewport.height = window.innerHeight - 300;
      viewport.dispatchEvent(new Event("resize"));
    });
    expect(nav).not.toBeVisible();

    act(() => {
      viewport.height = window.innerHeight;
      viewport.dispatchEvent(new Event("resize"));
    });
    expect(nav).toBeVisible();
  });
});
