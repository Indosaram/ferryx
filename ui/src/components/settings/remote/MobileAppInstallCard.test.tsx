import { afterEach, describe, expect, it, vi } from "vitest";

// Bootstrap jsdom when invoked directly via `bun test`.
if (typeof globalThis.document === "undefined") {
  const { JSDOM } = await import("jsdom");
  const dom = new JSDOM("<!doctype html><html><body></body></html>", { url: "http://localhost/" });
  const globals = globalThis as unknown as Record<string, unknown>;
  const domWindow = dom.window as unknown as Record<string, unknown>;
  globals.window = dom.window;
  globals.document = dom.window.document;
  for (const key of Object.getOwnPropertyNames(dom.window)) {
    if (key in globals) continue;
    const value = domWindow[key];
    globals[key] = typeof value === "function" ? value.bind(dom.window) : value;
  }
  globals.navigator = dom.window.navigator;
}

const { cleanup, fireEvent, render, screen } = await import("@testing-library/react");
await import("@testing-library/jest-dom/vitest");

const {
  DEFAULT_MOBILE_RELEASES_URL,
  MOBILE_PAIRING_GUIDE_URL,
  MobileAppInstallCard,
  resolveMobileInstallLinks,
} = await import("./MobileAppInstallCard");

describe("MobileAppInstallCard", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("resolves canonical fallback links and accepts https env overrides while rejecting unsafe schemes", () => {
    expect(resolveMobileInstallLinks({})).toEqual({
      testFlightUrl: DEFAULT_MOBILE_RELEASES_URL,
      testFlightDirect: false,
      androidApkUrl: DEFAULT_MOBILE_RELEASES_URL,
      androidApkDirect: false,
      pairingGuideUrl: MOBILE_PAIRING_GUIDE_URL,
    });

    expect(
      resolveMobileInstallLinks({
        VITE_FERRYX_TESTFLIGHT_URL: "https://testflight.apple.com/join/AbCdEf12",
        VITE_FERRYX_ANDROID_APK_URL: "https://github.com/Indosaram/ferryx/releases/download/v1.4.0/ferryx-signed.apk",
      }),
    ).toEqual({
      testFlightUrl: "https://testflight.apple.com/join/AbCdEf12",
      testFlightDirect: true,
      androidApkUrl: "https://github.com/Indosaram/ferryx/releases/download/v1.4.0/ferryx-signed.apk",
      androidApkDirect: true,
      pairingGuideUrl: MOBILE_PAIRING_GUIDE_URL,
    });

    // Reject javascript: or plaintext http: overrides.
    expect(
      resolveMobileInstallLinks({
        VITE_FERRYX_TESTFLIGHT_URL: "javascript:alert(1)",
        VITE_FERRYX_ANDROID_APK_URL: "http://insecure.example/app.apk",
      }),
    ).toEqual({
      testFlightUrl: DEFAULT_MOBILE_RELEASES_URL,
      testFlightDirect: false,
      androidApkUrl: DEFAULT_MOBILE_RELEASES_URL,
      androidApkDirect: false,
      pairingGuideUrl: MOBILE_PAIRING_GUIDE_URL,
    });
  });

  it("surfaces iOS TestFlight and signed Android APK links and setup guidance", () => {
    const openSpy = vi.spyOn(window, "open").mockImplementation(() => null);
    render(
      <MobileAppInstallCard
        links={resolveMobileInstallLinks({
          VITE_FERRYX_TESTFLIGHT_URL: "https://testflight.apple.com/join/ExampleBeta",
          VITE_FERRYX_ANDROID_APK_URL: "https://github.com/Indosaram/ferryx/releases/latest/download/Ferryx-android.apk",
        })}
      />,
    );

    const card = screen.getByTestId("mobile-app-install-card");
    expect(card).toHaveTextContent(/TestFlight/i);
    expect(card).toHaveTextContent(/signed Android APK/i);
    expect(card).toHaveTextContent(/SHA256SUMS/i);
    expect(card).toHaveTextContent(/same email/i);

    const tfLink = screen.getByTestId("mobile-install-testflight-link");
    const apkLink = screen.getByTestId("mobile-install-android-apk-link");
    const guideLink = screen.getByTestId("mobile-install-guide-link");

    expect(tfLink).toHaveAttribute("href", "https://testflight.apple.com/join/ExampleBeta");
    expect(apkLink).toHaveAttribute("href", "https://github.com/Indosaram/ferryx/releases/latest/download/Ferryx-android.apk");
    expect(guideLink).toHaveAttribute("href", MOBILE_PAIRING_GUIDE_URL);

    fireEvent.click(tfLink);
    expect(openSpy).toHaveBeenCalledWith(
      "https://testflight.apple.com/join/ExampleBeta",
      "_blank",
      "noopener,noreferrer",
    );
  });
});
