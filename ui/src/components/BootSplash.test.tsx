import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { BootSplash } from "./BootSplash";

afterEach(() => cleanup());

describe("BootSplash", () => {
  it("renders the crown mark and the delayed ferry ring", () => {
    const { container } = render(<BootSplash label="Initializing project" />);

    const splash = screen.getByRole("status");
    expect(splash).toHaveAttribute("aria-label", "Initializing project");
    // Two copies of the same mark: the base crown and the brighter specular band.
    const marks = [...container.querySelectorAll("img")].map((img) => img.getAttribute("src"));
    expect(marks).toEqual(["/boot-crown.png", "/boot-crown.png"]);
    expect(container.querySelector(".boot-ring")).not.toBeNull();
  });

  it("continues the document splash clock instead of restarting the sweep", () => {
    // The document splash in index.html has been on screen since the HTML parsed; React replaces
    // it, so every animation must adopt the elapsed time or the band visibly snaps back.
    const seen: Animation[] = [];
    const original = Element.prototype.getAnimations;
    Element.prototype.getAnimations = function () {
      return [0, 0].map(() => {
        const animation = { currentTime: 0 } as unknown as Animation;
        seen.push(animation);
        return animation;
      });
    };

    try {
      render(<BootSplash />);
    } finally {
      Element.prototype.getAnimations = original;
    }

    expect(seen.length).toBeGreaterThan(0);
    for (const animation of seen) expect(animation.currentTime).toBeGreaterThan(0);
  });
});
