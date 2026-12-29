import "@testing-library/jest-dom/vitest";
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { MarkdownDocument } from "./MarkdownDocument";

const mermaidMock = vi.hoisted(() => ({
  initialize: vi.fn(),
  render: vi.fn(async () => ({ svg: "<svg><g>diagram</g></svg>" })),
}));

vi.mock("mermaid", () => ({ default: mermaidMock }));

afterEach(() => {
  cleanup();
  window.localStorage.clear();
});

describe.each(["document", "chat"] as const)("MarkdownDocument (%s)", (variant) => {
  const draw = (text: string, renderMath?: boolean) =>
    render(<MarkdownDocument text={text} variant={variant} renderMath={renderMath} />).container;

  it("draws a mermaid fence as a diagram", async () => {
    const container = draw("```mermaid\ngraph TD\nA-->B\n```");
    await waitFor(() => expect(screen.getByTestId("mermaid-diagram")).toHaveAttribute("data-state", "rendered"));
    expect(container.querySelector(".mermaid-diagram-svg svg")).not.toBeNull();
  });

  it("strikes only double tildes", () => {
    const container = draw("24~38 and 15~23, ~~gone~~");
    expect([...container.querySelectorAll("del")].map((node) => node.textContent)).toEqual(["gone"]);
    expect(container).toHaveTextContent("24~38 and 15~23");
  });

  it("closes and opens bold between punctuation and a Korean letter", () => {
    const container = draw("**설정(Settings)**에서 값은**(필수)**");
    expect([...container.querySelectorAll("strong")].map((node) => node.textContent)).toEqual([
      "설정(Settings)",
      "(필수)",
    ]);
    expect(container.textContent).not.toContain("*");
  });

  it("leaves code and escaped asterisks alone", () => {
    const container = draw("`**a)**은` and \\*\\*b)\\*\\*은\n\n```\n**c)**은\n```");
    expect(container.querySelector("strong")).toBeNull();
    for (const literal of ["**a)**은", "**b)**은", "**c)**은"]) expect(container.textContent).toContain(literal);
  });

  it("breaks table cells at br and shows other HTML as text", () => {
    const container = draw("| a |\n| --- |\n| x<br>y<br/><b>z</b> |");
    const cell = container.querySelector("td")!;
    expect(cell.querySelectorAll("br")).toHaveLength(2);
    expect(cell.querySelector("b")).toBeNull();
    expect(cell.textContent).toContain("<b>z</b>");
    expect(cell.textContent).not.toContain("<br");
  });

  it("colours fenced code with the shared highlighter", async () => {
    const container = draw("```ts\nconst answer = 42;\n```");
    await waitFor(() => expect(container.querySelector(".hljs-keyword")).not.toBeNull());
  });

  it("shows task items as read-only checkboxes", () => {
    const container = draw("- [x] done\n- [ ] open");
    expect(screen.getByRole("checkbox", { name: "Completed task" })).toBeChecked();
    expect(screen.getByRole("checkbox", { name: "Incomplete task" })).not.toBeChecked();
    for (const box of screen.getAllByRole("checkbox")) expect(box).toBeDisabled();
    expect(container.textContent).not.toContain("[x]");
  });

  it("draws math without turning prices into formulas", async () => {
    await import("../../remote/chat/chatMath");
    const container = draw("It costs $5, and $x^2$ grows. Pay $5 and $10.", true);
    await waitFor(() => expect(container.querySelector(".katex")).not.toBeNull());
    expect(container.querySelectorAll(".katex")).toHaveLength(1);
    expect(container.textContent).toContain("It costs $5, and ");
    expect(container.textContent).toContain("Pay $5 and $10.");
  });

  it("keeps dollars literal when math is off", () => {
    const container = draw("$x^2$", false);
    expect(container.querySelector(".katex")).toBeNull();
    expect(container).toHaveTextContent("$x^2$");
  });

  it("keeps script and event-handler markup inert", () => {
    const container = draw('<script>window.__pwned = 1</script>\n\n<img src=x onerror="window.__pwned = 1">');
    expect(container.querySelector("script, img, [onerror]")).toBeNull();
    expect(container.textContent).toContain("<script>");
    expect(container.textContent).toContain("onerror");
    expect((window as unknown as { __pwned?: number }).__pwned).toBeUndefined();
  });

  it("renders an <img> tag as an image and keeps one with a handler as text", () => {
    const text = '<p align="center">\n  <img src="logo.png" width="80" alt="Logo">\n</p>\n\nInline <img src="a.png"> and <img src="b.png" onload="x()">';
    const { container } = render(
      <MarkdownDocument text={text} variant={variant} components={{ img: ({ src, width }) => <img src={src} width={width} /> }} />,
    );
    const images = [...container.querySelectorAll("img")];
    expect(images.map((image) => image.getAttribute("src"))).toEqual(["logo.png", "a.png"]);
    expect(images[0].getAttribute("width")).toBe("80");
    expect(container.textContent).toContain("onload");
  });
});
