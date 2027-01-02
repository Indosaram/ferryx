import type { MouseEvent } from "react";
import { ExternalLink, Smartphone } from "lucide-react";

import { openExternalUrl } from "../../../lib/browserTauri";
import { openExternal, safeExternalUrl } from "../../../lib/externalLinks";
import { SettingRow, SettingsGroup } from "../primitives";

export const DEFAULT_MOBILE_RELEASES_URL = "https://github.com/Indosaram/ferryx/releases/latest";
export const MOBILE_PAIRING_GUIDE_URL = "https://ferryx.dev/blog/pair-ferryx-with-phone/";

export interface MobileInstallLinks {
  readonly testFlightUrl: string;
  readonly testFlightDirect: boolean;
  readonly androidApkUrl: string;
  readonly androidApkDirect: boolean;
  readonly pairingGuideUrl: string;
}

function safeHttpsOverride(raw: string | undefined): string | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const validated = safeExternalUrl(trimmed);
  return validated && validated.startsWith("https://") ? validated : null;
}

/**
 * Resolves companion-app install URLs from optional build-time Vite env overrides, falling back
 * to the canonical Ferryx GitHub releases page while store listings complete publication.
 */
export function resolveMobileInstallLinks(
  env?: Partial<Record<"VITE_FERRYX_TESTFLIGHT_URL" | "VITE_FERRYX_ANDROID_APK_URL", string>>,
): MobileInstallLinks {
  const source =
    env ??
    ((import.meta as unknown as { env?: Record<string, string | undefined> }).env ?? {});
  const overrideTestFlight = safeHttpsOverride(source.VITE_FERRYX_TESTFLIGHT_URL);
  const overrideAndroidApk = safeHttpsOverride(source.VITE_FERRYX_ANDROID_APK_URL);
  return {
    testFlightUrl: overrideTestFlight ?? DEFAULT_MOBILE_RELEASES_URL,
    testFlightDirect: overrideTestFlight !== null,
    androidApkUrl: overrideAndroidApk ?? DEFAULT_MOBILE_RELEASES_URL,
    androidApkDirect: overrideAndroidApk !== null,
    pairingGuideUrl: MOBILE_PAIRING_GUIDE_URL,
  };
}

function hasTauriInternals(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

function handleDesktopExternalClick(event: MouseEvent<HTMLAnchorElement>): void {
  if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) {
    return;
  }
  const href = safeExternalUrl(event.currentTarget.href);
  if (!href) return;
  event.preventDefault();
  if (hasTauriInternals()) {
    void openExternalUrl(href).catch(() => openExternal(href)).catch(() => undefined);
    return;
  }
  void openExternal(href).catch(() => undefined);
}

const ACTION_LINK_CLASS =
  "inline-flex items-center gap-1.5 rounded-md border border-border bg-background px-2.5 py-1.5 text-[12px] font-medium text-foreground transition-colors hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";

export interface MobileAppInstallCardProps {
  /** Optional explicit link overrides (primarily for testing). */
  links?: MobileInstallLinks;
}

/**
 * Surfaces clear iOS TestFlight and signed Android APK download links and setup instructions
 * in desktop Remote Access settings while App Store / Google Play publication completes.
 */
export function MobileAppInstallCard({ links: providedLinks }: MobileAppInstallCardProps = {}) {
  const links = providedLinks ?? resolveMobileInstallLinks();

  return (
    <section aria-label="Mobile companion app" data-testid="mobile-app-install-card">
      <SettingsGroup
        title="Mobile companion app"
        description="Get Ferryx on iPhone, iPad, or Android while App Store and Google Play publication completes. Sign in with the same email as this computer after installing."
      >
        <SettingRow
          label="iOS & iPadOS (TestFlight)"
          description={
            links.testFlightDirect
              ? "Install Apple TestFlight, open the Ferryx beta invite, then sign in with the same email."
              : "Install Apple TestFlight, follow the TestFlight link in the latest Ferryx release notes, then sign in with the same email."
          }
        >
          <a
            href={links.testFlightUrl}
            target="_blank"
            rel="noopener noreferrer"
            data-testid="mobile-install-testflight-link"
            onClick={handleDesktopExternalClick}
            className={ACTION_LINK_CLASS}
          >
            <Smartphone className="size-3.5 text-muted-foreground" aria-hidden="true" />
            <span>{links.testFlightDirect ? "Join TestFlight" : "TestFlight & releases"}</span>
            <ExternalLink className="size-3 text-muted-foreground" aria-hidden="true" />
          </a>
        </SettingRow>

        <SettingRow
          label="Android (Signed APK)"
          description="Download the signed Android APK from Ferryx Releases (check SHA256SUMS), allow installs from your browser when prompted, then sign in with the same email."
        >
          <a
            href={links.androidApkUrl}
            target="_blank"
            rel="noopener noreferrer"
            data-testid="mobile-install-android-apk-link"
            onClick={handleDesktopExternalClick}
            className={ACTION_LINK_CLASS}
          >
            <Smartphone className="size-3.5 text-muted-foreground" aria-hidden="true" />
            <span>{links.androidApkDirect ? "Download signed APK" : "Signed Android APK"}</span>
            <ExternalLink className="size-3 text-muted-foreground" aria-hidden="true" />
          </a>
        </SettingRow>

        <div className="bg-card/30 px-4 py-2.5 text-[12px] text-muted-foreground">
          <span>
            You can also open your relay URL directly in a mobile browser. Need step-by-step help?{" "}
          </span>
          <a
            href={links.pairingGuideUrl}
            target="_blank"
            rel="noopener noreferrer"
            data-testid="mobile-install-guide-link"
            onClick={handleDesktopExternalClick}
            className="font-medium text-foreground underline underline-offset-2 hover:text-foreground/80"
          >
            Read the phone setup guide
          </a>
          .
        </div>
      </SettingsGroup>
    </section>
  );
}
