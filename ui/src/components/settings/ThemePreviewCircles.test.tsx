import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";
import { buildThemePreviewGradient, getStandardThemeColors, previewColorsOf } from "../../lib/themePalettes";
import { ThemePreviewCircles } from "./ThemePreviewCircles";

afterEach(cleanup);
const lightColors = getStandardThemeColors("light");
const darkColors = getStandardThemeColors("dark");

describe("ThemePreviewCircles", () => {
  it("renders distinct light/dark radial swatches and selected appearance states", () => {
    const select = vi.fn();
    const view = render(<ThemePreviewCircles label="Preview" lightColors={lightColors} darkColors={darkColors} selectedLight onSelectAppearance={select} />);
    const light = screen.getByRole("button", { name: "Use Preview (light)" });
    const dark = screen.getByRole("button", { name: "Use Preview (dark)" });
    // jsdom drops CSS Color 4 gradients. SSR preserves React's actual style
    // output; the companion Chromium suite verifies browser rendering.
    const markup = renderToStaticMarkup(<ThemePreviewCircles label="Preview" lightColors={lightColors} darkColors={darkColors} />);
    for (const [colors, appearance] of [[lightColors, "light"], [darkColors, "dark"]] as const) {
      const gradient = buildThemePreviewGradient(previewColorsOf(colors, appearance), appearance);
      expect(markup).toContain(`background:${gradient}`);
      expect(gradient).toContain("radial-gradient");
    }
    expect(buildThemePreviewGradient(previewColorsOf(lightColors, "light"), "light")).not.toBe(buildThemePreviewGradient(previewColorsOf(darkColors, "dark"), "dark"));
    expect(light).toHaveAttribute("aria-pressed", "true");
    expect(dark).toHaveAttribute("aria-pressed", "false");
    view.rerender(<ThemePreviewCircles label="Preview" lightColors={lightColors} darkColors={darkColors} selectedDark onSelectAppearance={select} />);
    expect(light).toHaveAttribute("aria-pressed", "false");
    expect(dark).toHaveAttribute("aria-pressed", "true");
  });

  it("stops circle clicks before reaching the parent selection handler", () => {
    const parent = vi.fn();
    const select = vi.fn();
    // A keyboard-accessible parent avoids invalid nested native buttons.
    render(<div role="button" tabIndex={0} onClick={parent}><ThemePreviewCircles label="Preview" lightColors={lightColors} darkColors={darkColors} onSelectAppearance={select} /></div>);
    fireEvent.click(screen.getByRole("button", { name: "Use Preview (dark)" }));
    fireEvent.click(screen.getByRole("button", { name: "Use Preview (light)" }));
    expect(select.mock.calls).toEqual([["dark"], ["light"]]);
    expect(parent).not.toHaveBeenCalled();
  });

  it("renders decorative swatches without focusable controls when no selection callback exists", () => {
    const { container } = render(<ThemePreviewCircles label="Preview" lightColors={lightColors} darkColors={darkColors} size="sm" />);
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
    const swatches = container.querySelectorAll('span[aria-hidden="true"]');
    expect(swatches).toHaveLength(2);
    for (const swatch of swatches) {
      expect(swatch).toHaveClass("size-7");
    }
    const markup = renderToStaticMarkup(<ThemePreviewCircles label="Preview" lightColors={lightColors} darkColors={darkColors} size="sm" />);
    expect(markup.match(/style="background:radial-gradient/g)).toHaveLength(2);
  });
});
