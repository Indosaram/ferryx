import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { EmailBodyView } from "../EmailBodyView";
import { createMockEmailDetail, TestProviders } from "../../../test/mocks";
import * as emailHtmlProcessing from "../../../utils/emailHtmlProcessing";

const notices = vi.hoisted(() => ({ toast: vi.fn(), toastAction: vi.fn() }));
vi.mock("../../ui/Toast", () => ({ useToast: () => notices }));

function loadBody(html: string, onEmailAddressClick = vi.fn()) {
  render(
    <EmailBodyView
      emailDetail={createMockEmailDetail({ email: { body_html: html } })}
      onEmailAddressClick={onEmailAddressClick}
    />,
    { wrapper: TestProviders },
  );
  const iframe = screen.getByTitle<HTMLIFrameElement>("Email body");
  const doc = iframe.contentDocument;
  if (!doc) throw new Error("Email body document is missing");
  // jsdom does not load srcDoc; materialize the actual component output and
  // dispatch its load event so the production listener handles every click.
  const parsed = new DOMParser().parseFromString(iframe.srcdoc, "text/html");
  doc.replaceChild(doc.importNode(parsed.documentElement, true), doc.documentElement);
  fireEvent.load(iframe);
  return doc;
}

afterEach(() => vi.restoreAllMocks());

// The body is sanitized (F0) with SANITIZE_DOM, which drops ids that clobber document/form
// properties (`target`, `action`, ...), so the fixtures use an id no DOM property shadows.
describe("EmailBodyView link navigation", () => {
  it.each([
    ['<a href="https://example.test/path"><span id="link-under-test">Visit</span></a>', "click"],
    ['<a href="https://example.test/path"><span id="link-under-test">Visit</span></a>', "auxclick"],
    ['<svg><a href="https://example.test/path"><text id="link-under-test">Visit</text></a></svg>', "click"],
    ['<svg><a xlink:href="https://example.test/path"><text id="link-under-test">Visit</text></a></svg>', "click"],
  ])("opens external link outside the body frame: %s (%s)", (html, eventType) => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    const doc = loadBody(html);
    const target = doc.getElementById("link-under-test");
    if (!target) throw new Error("Link target is missing");
    const event = new MouseEvent(eventType, {
      bubbles: true, cancelable: true, button: eventType === "auxclick" ? 1 : 0,
    });

    fireEvent(target, event);

    expect(event.defaultPrevented).toBe(true);
    expect(open).toHaveBeenCalledExactlyOnceWith(
      "https://example.test/path", "_blank", "noopener,noreferrer",
    );
  });

  it.each(["javascript:alert(1)", "file:///tmp/message", "chrome://settings/"])(
    "blocks a privileged or executable destination: %s", (href) => {
      const open = vi.spyOn(window, "open").mockReturnValue(null);
      const doc = loadBody('<a id="link-under-test">Visit</a>');
      const target = doc.getElementById("link-under-test");
      if (!target) throw new Error("Link target is missing");
      target.setAttribute("href", href);
      const event = new MouseEvent("click", { bubbles: true, cancelable: true });

      fireEvent(target, event);

      expect(event.defaultPrevented).toBe(true);
      expect(open).not.toHaveBeenCalled();
    },
  );

  it("tells the user why a plain http link did not open and offers to copy it", () => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    notices.toastAction.mockClear();
    const doc = loadBody('<a href="http://example.test/path"><span id="link-under-test">Visit</span></a>');
    const target = doc.getElementById("link-under-test");
    if (!target) throw new Error("Link target is missing");
    const event = new MouseEvent("click", { bubbles: true, cancelable: true });

    fireEvent(target, event);

    expect(event.defaultPrevented).toBe(true);
    expect(open).not.toHaveBeenCalled();
    expect(notices.toastAction).toHaveBeenCalledExactlyOnceWith(
      "info", expect.any(String), expect.objectContaining({ onClick: expect.any(Function) }), expect.any(Number),
    );
  });

  it("keeps linkified addresses on the compose callback", () => {
    const onEmailAddressClick = vi.fn();
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    const doc = loadBody("Contact alice@example.test", onEmailAddressClick);
    const target = doc.querySelector("a.maho-email-link");
    if (!target) throw new Error("Email address link is missing");

    fireEvent.click(target);

    expect(onEmailAddressClick).toHaveBeenCalledExactlyOnceWith("alice@example.test");
    expect(open).not.toHaveBeenCalled();
  });
});

describe("EmailBodyView dark-mode toggle performance", () => {
  it("toggles iframe dark class in-place without re-running sanitization, theme rebuild, or changing srcDoc", () => {
    const sanitizeSpy = vi.spyOn(emailHtmlProcessing, "prepareSanitizedIframeDocument");
    const themeSpy = vi.spyOn(emailHtmlProcessing, "applyIframeThemeAndFont");
    const newsletterBlocks = Array.from(
      { length: 40 },
      (_, i) => `<section><h2>Item ${i}</h2><p>Body paragraph ${i} with <a href="https://example.test/${i}">link</a>.</p></section>`,
    ).join("");
    const html = `<html><body>${newsletterBlocks}</body></html>`;

    render(
      <EmailBodyView emailDetail={createMockEmailDetail({ email: { body_html: html } })} />,
      { wrapper: TestProviders },
    );

    const iframe = screen.getByTitle<HTMLIFrameElement>("Email body");
    const doc = iframe.contentDocument;
    if (!doc) throw new Error("Email body document is missing");
    const parsed = new DOMParser().parseFromString(iframe.srcdoc, "text/html");
    doc.replaceChild(doc.importNode(parsed.documentElement, true), doc.documentElement);
    fireEvent.load(iframe);

    const initialSrcDoc = iframe.srcdoc;
    expect(sanitizeSpy).toHaveBeenCalledTimes(1);
    expect(themeSpy).toHaveBeenCalledTimes(1);
    expect(iframe.getAttribute("sandbox")).toBe("allow-same-origin");
    expect(initialSrcDoc).toContain('http-equiv="Content-Security-Policy"');
    const initialDark = doc.documentElement.classList.contains("dark");

    // Open ViewSettingsMenu popover and toggle dark mode multiple times.
    const menuTrigger = screen.getByRole("button", { expanded: false });
    fireEvent.click(menuTrigger);
    const darkToggle = document.getElementById("view-settings-dark-mode");
    if (!darkToggle) throw new Error("Dark mode toggle not found");

    const t0 = performance.now();
    fireEvent.click(darkToggle);
    const toggleMs = performance.now() - t0;

    expect(doc.documentElement.classList.contains("dark")).toBe(!initialDark);
    expect(iframe.srcdoc).toBe(initialSrcDoc);
    expect(sanitizeSpy).toHaveBeenCalledTimes(1);
    expect(themeSpy).toHaveBeenCalledTimes(1);

    // Toggle back to original state
    fireEvent.click(darkToggle);
    expect(doc.documentElement.classList.contains("dark")).toBe(initialDark);
    expect(iframe.srcdoc).toBe(initialSrcDoc);
    expect(sanitizeSpy).toHaveBeenCalledTimes(1);
    expect(themeSpy).toHaveBeenCalledTimes(1);

    console.info(`10WH_BENCH email_body_dark_toggle_ms=${toggleMs.toFixed(4)} sanitize_calls=${sanitizeSpy.mock.calls.length} theme_calls=${themeSpy.mock.calls.length}`);
  });

  it("syncs toggled dark mode class when iframe finishes loading afterward", () => {
    render(
      <EmailBodyView emailDetail={createMockEmailDetail({ email: { body_html: "<p>Hello</p>" } })} />,
      { wrapper: TestProviders },
    );

    const iframe = screen.getByTitle<HTMLIFrameElement>("Email body");
    const doc = iframe.contentDocument;
    if (!doc) throw new Error("Email body document is missing");

    // Toggle dark mode BEFORE iframe load fires
    const menuTrigger = screen.getByRole("button", { expanded: false });
    fireEvent.click(menuTrigger);
    const darkToggle = document.getElementById("view-settings-dark-mode");
    if (!darkToggle) throw new Error("Dark mode toggle not found");
    const wasDark = doc.documentElement.classList.contains("dark");
    fireEvent.click(darkToggle);

    // Simulate iframe finishing load with stale initial srcdoc documentElement
    const parsed = new DOMParser().parseFromString(iframe.srcdoc, "text/html");
    doc.replaceChild(doc.importNode(parsed.documentElement, true), doc.documentElement);
    fireEvent.load(iframe);

    expect(doc.documentElement.classList.contains("dark")).toBe(!wasDark);
  });
});
