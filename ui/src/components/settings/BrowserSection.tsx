import { useCallback, useEffect, useRef, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { Cookie, FolderOpen, Globe, Plus, RotateCcw, Trash2, X } from "lucide-react";

import { browserErrorText, isRawBrowserErrorCode, logBrowserError } from "../../lib/browserErrorText";

import {
  BROWSER_ZOOM_LEVELS,
  DEFAULT_BROWSER_PROFILE,
  DEFAULT_EXTERNAL_CHROME_PORT,
  browserNamedProfilesSupported,
  isBuiltInBrowserProfileId,
  loadBrowserSettings,
  makeBrowserProfileId,
  normalizeExternalChromePort,
  normalizeHomePageInput,
  supportedBrowserProfiles,
  useBrowserSettings,
  type BrowserProfile,
  type BrowserSettingsState,
  type RemoteLocalhostAction,
} from "../../lib/browserSettings";
import { clearAllBrowserHistory } from "../../lib/browserLibrary";
import {
  deleteBrowserProfileData,
  extractBrowserCookieImportReason,
  extractBrowserErrorCode,
  focusBrowser,
  getBrowserCookieImportActionableMessage,
  importBrowserCookies,
  importInstalledBrowserCookies,
  listBrowsers,
  setBrowserZoom,
} from "../../lib/browserTauri";
import { isInstalledBrowserCookieImportSupported, isMacHost } from "../../lib/platform";
import {
  loadFileOpenTargets,
  saveFileOpenTargets,
  type FileOpenCategory,
  type FileOpenTarget,
} from "../../lib/fileOpenTargets";
import type { BrowserSessionSummary } from "../../lib/types";
import { errorDetail, plainError, type PlainError } from "../../lib/userFacingError";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectValue,
} from "../ui/select";
import { Switch } from "../ui/switch";
import { BrowserEngineGroup } from "./BrowserEngineGroup";
import { SiteSettingsGroup } from "./SiteSettingsGroup";
import { BrowserExtensionsGroup } from "./BrowserExtensionsGroup";
import { BrowserAgentAccessGroup } from "./BrowserAgentAccessGroup";
import { DefaultBrowserGroup } from "./DefaultBrowserGroup";
import { BrowserPasswordsGroup } from "./BrowserPasswordsGroup";
import { BrowserSyncGroup } from "./BrowserSyncGroup";
import { AlertText, FieldSelectTrigger, MicroButton, SettingRow, SettingsGroup, SettingsHeading } from "./primitives";
import { ImportBrowserDataDialog } from "./ImportBrowserDataDialog";

function toBrowserPlainError(error: unknown, lead: string): PlainError {
  const code = extractBrowserErrorCode(error);
  if (isRawBrowserErrorCode(code) && code !== "INTERNAL_ERROR" && code !== "UNKNOWN_ERROR") {
    const text = browserErrorText(code);
    if (text !== "Something went wrong.") {
      return { text: `${lead} ${text}`, detail: errorDetail(error) };
    }
  }
  return plainError(error, lead);
}

function cookieImportError(error: unknown): PlainError {
  const reason = extractBrowserCookieImportReason(error);
  const actionable = reason ? getBrowserCookieImportActionableMessage(reason) : null;
  if (actionable) {
    return { text: actionable, detail: errorDetail(error) };
  }
  const code = extractBrowserErrorCode(error);
  if (code === "BROWSER_COOKIE_IMPORT_FAILED") {
    return {
      text: "Cookies could not be imported.",
      detail: errorDetail(error),
    };
  }
  return toBrowserPlainError(error, "Couldn't import cookies.");
}

export function BrowserSection() {
  const { settings, updateSettings, resetSettings } = useBrowserSettings();
  const [homeDraft, setHomeDraft] = useState(settings.homePage);
  const [homeError, setHomeError] = useState<string | null>(null);
  const [externalPortDraft, setExternalPortDraft] = useState(String(settings.externalChromePort));
  const [tabActionError, setTabActionError] = useState<PlainError | null>(null);
  const [profileDraft, setProfileDraft] = useState("");
  const [importStatus, setImportStatus] = useState<Record<string, string>>({});
  const [importErrors, setImportErrors] = useState<Record<string, PlainError>>({});
  const [importingProfiles, setImportingProfiles] = useState<ReadonlySet<string>>(new Set());
  const [pendingDeleteProfileId, setPendingDeleteProfileId] = useState<string | null>(null);
  const [activeBrowsers, setActiveBrowsers] = useState<BrowserSessionSummary[]>([]);
  // Section-level failures (listing tabs, applying the default zoom) have no field of their own, so
  // they surface once at the top of the section; per-row actions (Focus) report inside their row.
  // One entry per action: a later success of one action must not hide that another one failed.
  const [actionErrors, setActionErrors] = useState<Record<string, PlainError>>({});
  const [focusErrors, setFocusErrors] = useState<Record<string, PlainError>>({});
  const actionSeqRef = useRef<Record<string, number>>({});
  const tabActionSeqRef = useRef(0);
  const namedProfilesSupported = browserNamedProfilesSupported();
  const visibleProfiles = supportedBrowserProfiles(settings);
  const [fileOpenTargets, setFileOpenTargets] = useState(loadFileOpenTargets);

  const updateFileOpenTarget = (category: FileOpenCategory, target: FileOpenTarget) => {
    const next = { ...fileOpenTargets, [category]: target };
    setFileOpenTargets(next);
    saveFileOpenTargets(next);
  };

  useEffect(() => setHomeDraft(settings.homePage), [settings.homePage]);
  useEffect(() => setExternalPortDraft(String(settings.externalChromePort)), [settings.externalChromePort]);

  /** Runs one request of `action`; only the newest request of the same action sets its error. */
  const trackAction = useCallback(async (action: string, lead: string, request: () => Promise<unknown>) => {
    const seq = (actionSeqRef.current[action] ?? 0) + 1;
    actionSeqRef.current[action] = seq;
    let nextError: PlainError | null = null;
    try {
      await request();
    } catch (error) {
      logBrowserError(action, error);
      nextError = toBrowserPlainError(error, lead);
    }
    if (seq !== actionSeqRef.current[action]) return;
    setActionErrors(({ [action]: _previous, ...others }) => (nextError ? { ...others, [action]: nextError } : others));
  }, []);

  useEffect(() => {
    void trackAction(
      "List browser tabs",
      "Couldn't list browser tabs.",
      async () => {
        setActiveBrowsers(await listBrowsers());
      },
    );
  }, [trackAction]);

  const update = async (patch: Partial<BrowserSettingsState>) => {
    const next = updateSettings(patch);
    if (patch.defaultZoom !== undefined) {
      // Native browser state can disappear while a tab is closing, but a partially applied zoom
      // must be visible instead of assumed.
      await trackAction(
        "Apply default zoom",
        "Couldn't apply the default zoom.",
        async () => {
          const list = await listBrowsers();
          setActiveBrowsers(list);
          await Promise.all(list.map((browser) => setBrowserZoom(browser.browserId, next.defaultZoom / 100)));
        },
      );
    }
    return next;
  };

  const saveHomePage = () => {
    try {
      const homePage = normalizeHomePageInput(homeDraft);
      setHomeDraft(homePage);
      setHomeError(null);
      void update({ homePage });
    } catch (error) {
      setHomeError(
        error instanceof Error && error.message.trim()
          ? error.message.trim()
          : "Enter a valid http(s) URL.",
      );
    }
  };

  const addProfile = () => {
    if (!namedProfilesSupported) return;
    const name = profileDraft.trim();
    if (!name) return;
    const profile: BrowserProfile = { id: makeBrowserProfileId(name, settings.profiles), name: name.slice(0, 80) };
    setProfileDraft("");
    void update({ profiles: [...settings.profiles, profile] });
  };

  const renameProfile = (profileId: string, name: string) => {
    if (isBuiltInBrowserProfileId(profileId)) return;
    const nextName = name.trim();
    if (!nextName) return;
    void update({
      profiles: settings.profiles.map((profile) => profile.id === profileId ? { ...profile, name: nextName.slice(0, 80) } : profile),
    });
  };

  const [deletingProfiles, setDeletingProfiles] = useState<Set<string>>(() => new Set());

  const deleteProfile = (profileId: string) => {
    if (isBuiltInBrowserProfileId(profileId) || deletingProfiles.has(profileId)) return;
    setPendingDeleteProfileId(null);
    setDeletingProfiles((prev) => {
      const next = new Set(prev);
      next.add(profileId);
      return next;
    });
    void trackAction(
      `Delete profile data (${profileId})`,
      `Couldn't delete profile data (${profileId}).`,
      async () => {
      try {
        // Delete disk data FIRST so a failure never prematurely tombstones the profile in the
        // daemon registry (or mints a mismatched UUID on rollback).
        await deleteBrowserProfileData(profileId);
        const current = loadBrowserSettings();
        const profiles = current.profiles.filter((profile) => profile.id !== profileId);
        await update({
          profiles,
          defaultProfileId:
            current.defaultProfileId === profileId
              ? DEFAULT_BROWSER_PROFILE.id
              : current.defaultProfileId,
        });
        void listBrowsers().then(setActiveBrowsers).catch(() => undefined);
      } finally {
        setDeletingProfiles((prev) => {
          if (!prev.has(profileId)) return prev;
          const next = new Set(prev);
          next.delete(profileId);
          return next;
        });
      }
    });
  };

  const setImporting = (profileId: string, importing: boolean) => {
    setImportingProfiles((prev) => {
      if (prev.has(profileId) === importing) return prev;
      const next = new Set(prev);
      if (importing) next.add(profileId);
      else next.delete(profileId);
      return next;
    });
  };

  const importCookies = async (profileId: string) => {
    if (importingProfiles.has(profileId)) return;
    setImporting(profileId, true);
    try {
      const selected = await open({
        multiple: false,
        directory: false,
        filters: [
          { name: "Cookie files", extensions: ["json", "txt", "cookies"] },
        ],
      });
      const path = Array.isArray(selected) ? selected[0] : selected;
      if (!path) return;
      setImportErrors(({ [profileId]: _cleared, ...others }) => others);
      setImportStatus((prev) => ({ ...prev, [profileId]: "Importing…" }));
      const count = await importBrowserCookies(profileId, path);
      setImportStatus((prev) => ({ ...prev, [profileId]: `Imported ${count} cookie${count === 1 ? "" : "s"}` }));
    } catch (error) {
      logBrowserError("cookie-import", error);
      setImportStatus(({ [profileId]: _cleared, ...others }) => others);
      setImportErrors((prev) => ({ ...prev, [profileId]: cookieImportError(error) }));
    } finally {
      setImporting(profileId, false);
    }
  };

  const importInstalledCookies = async (profileId: string, source: "chrome" | "edge") => {
    if (importingProfiles.has(profileId)) return;
    setImporting(profileId, true);
    try {
      setImportErrors(({ [profileId]: _cleared, ...others }) => others);
      setImportStatus((prev) => ({
        ...prev,
        [profileId]: `Importing from ${source === "chrome" ? "Chrome" : "Edge"}…`,
      }));
      const { importedCount, skippedCount, blocked } = await importInstalledBrowserCookies(profileId, source);
      const skippedText = skippedCount > 0 ? ` (${skippedCount} skipped)` : "";
      // A refusal the browser reported while the rest imported is part of the outcome, not a
      // detail to hide: it comes back typed, and says why those rows were skipped.
      const blockedText = blocked?.reason ? getBrowserCookieImportActionableMessage(blocked.reason) : null;
      setImportStatus((prev) => ({
        ...prev,
        [profileId]: blockedText
          ? `Imported ${importedCount} cookies${skippedText} - ${blockedText}`
          : `Imported ${importedCount} cookies${skippedText}`,
      }));
    } catch (error) {
      logBrowserError("cookie-import", error);
      setImportStatus(({ [profileId]: _cleared, ...others }) => others);
      setImportErrors((prev) => ({ ...prev, [profileId]: cookieImportError(error) }));
    } finally {
      setImporting(profileId, false);
    }
  };

  const installedImportSupported = isInstalledBrowserCookieImportSupported();
  const isMac = isMacHost();

  return (
    <section aria-labelledby="settings-browser-heading">
      <SettingsHeading
        icon={<Globe />}
        title="Browser"
        description="Configure navigation, link routing, browser sessions, and cookies."
      />
      <h2 id="settings-browser-heading" className="sr-only">Browser</h2>
      {Object.entries(actionErrors).map(([action, error]) => (
        <div
          key={action}
          data-testid="browser-settings-error"
          className="mb-4 flex items-start justify-between gap-2 rounded border border-destructive/30 bg-destructive/10 px-2 py-1"
        >
          <ErrorNote error={error} className="min-w-0 flex-1 text-[13px]" />
          <button
            type="button"
            aria-label="Dismiss"
            onClick={() => setActionErrors(({ [action]: _dismissed, ...others }) => others)}
            className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/10 hover:text-destructive"
          >
            <X className="size-3" aria-hidden="true" />
          </button>
        </div>
      ))}
      <SettingsGroup
        title="Web & Navigation"
        action={
          <MicroButton
            type="button"
            variant="outline"
            onClick={() => {
              const next = resetSettings();
              setHomeDraft(next.homePage);
              setHomeError(null);
              setTabActionError(null);
              const seq = ++tabActionSeqRef.current;
              // Re-list first, as update() does: the mount-time list misses tabs opened since.
              void listBrowsers()
                .then((list) => {
                  setActiveBrowsers(list);
                  return Promise.all(list.map((browser) => setBrowserZoom(browser.browserId, next.defaultZoom / 100)));
                })
                .catch((error: unknown) => {
                  logBrowserError("Reset default zoom", error);
                  if (seq === tabActionSeqRef.current) {
                    setTabActionError(
                      toBrowserPlainError(
                        error,
                        "Settings were reset, but the default zoom could not be applied to every open tab.",
                      ),
                    );
                  }
                });
            }}
            className="no-drag shrink-0 gap-1.5 text-muted-foreground hover:text-foreground"
          >
            <RotateCcw className="size-3" />
            Reset to defaults
          </MicroButton>
        }
      >
        <div className="border-b border-border">
          <SettingRow label="Default Home Page" description="New browser tabs open this URL. Leave it blank to open a blank tab.">
            <div className="w-[330px]">
              <div className="flex gap-1.5">
                <Input
                  value={homeDraft}
                  onChange={(event) => setHomeDraft(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") saveHomePage();
                  }}
                  placeholder="https://example.com or blank"
                  aria-label="Default Home Page"
                  aria-invalid={homeError ? true : undefined}
                  aria-describedby={homeError ? "browser-home-error" : undefined}
                  className="h-8 min-w-0 flex-1 text-[13px]"
                />
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={saveHomePage}
                  className="h-8 px-3 text-[13px]"
                >
                  Save
                </Button>
              </div>
              {homeError ? <AlertText id="browser-home-error" className="mt-1">{homeError}</AlertText> : null}
            </div>
          </SettingRow>

          <SettingRow label="Default Search Engine" description="Used by both the address bar and new-tab search input.">
            <Select
              value={settings.searchEngine}
              onValueChange={(value) => void update({ searchEngine: value as BrowserSettingsState["searchEngine"] })}
            >
              <FieldSelectTrigger
                id="browser-search-engine"
                aria-label="Default search engine"
              >
                <SelectValue placeholder="Default search engine" />
              </FieldSelectTrigger>
              <SelectContent>
                <SelectItem value="google">Google</SelectItem>
                <SelectItem value="bing">Bing</SelectItem>
                <SelectItem value="duckduckgo">DuckDuckGo</SelectItem>
                <SelectItem value="brave">Brave Search</SelectItem>
              </SelectContent>
            </Select>
          </SettingRow>

          <SettingRow label="Default Zoom" description="Applied to new, restored, and currently open built-in browser tabs.">
            <Select
              value={settings.defaultZoom.toString()}
              onValueChange={(value) => void update({ defaultZoom: Number(value) })}
            >
              <FieldSelectTrigger
                id="browser-default-zoom"
                aria-label="Default zoom level"
              >
                <SelectValue placeholder="Default zoom level" />
              </FieldSelectTrigger>
              <SelectContent>
                {BROWSER_ZOOM_LEVELS.map((level) => (
                  <SelectItem key={level} value={level.toString()}>
                    {level}%
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </SettingRow>

          <SettingRow label="Restore browser tabs on launch" description="Persist built-in browser tabs as part of the workspace session.">
            <Switch
              id="browser-restore-tabs"
              aria-label="Restore tabs on launch"
              checked={settings.restoreTabsOnLaunch}
              onCheckedChange={(checked) => void update({ restoreTabsOnLaunch: checked })}
            />
          </SettingRow>
          <SettingRow label="Remember browsing history" description="Keep the pages you visit in the built-in browser (never private tabs). Turning this off clears it.">
            <Switch
              id="browser-remember-history"
              aria-label="Remember browsing history"
              checked={settings.rememberBrowsingHistory}
              onCheckedChange={(checked) => {
                if (!checked) {
                  void trackAction(
                    "Clear browsing history",
                    "Couldn't clear browsing history.",
                    clearAllBrowserHistory,
                  );
                }
                void update({ rememberBrowsingHistory: checked });
              }}
            />
          </SettingRow>
          <SettingRow label="Show bookmarks bar" description="Show your bookmarks below the address bar.">
            <Switch
              id="browser-show-bookmark-bar"
              aria-label="Show bookmarks bar"
              checked={settings.showBookmarkBar}
              onCheckedChange={(checked) => void update({ showBookmarkBar: checked })}
            />
          </SettingRow>
          <SettingRow label="Search suggestions" description="Send what you type in the address bar to your search engine for suggestions. Off: only bookmarks, history and open tabs.">
            <Switch
              id="browser-search-suggestions"
              aria-label="Search suggestions"
              checked={settings.searchSuggestions}
              onCheckedChange={(checked) => void update({ searchSuggestions: checked })}
            />
          </SettingRow>
        </div>
      </SettingsGroup>

      <DefaultBrowserGroup />

      <BrowserEngineGroup />
      <BrowserExtensionsGroup />

      <SiteSettingsGroup />

      <BrowserAgentAccessGroup />
      <BrowserPasswordsGroup />
      <BrowserSyncGroup />

      <div id="browser-link-routing" className="scroll-mt-4">
        <SettingsGroup title="Link Routing">
          <div className="border-b border-border">
            <SettingRow label="Click a link" description="Default browser for links clicked in the embedded browser, terminal, and chat.">
            <Select
              value={settings.linkClickTarget}
              onValueChange={(value) => {
                const linkClickTarget = value === "external" ? "external" : "builtin";
                void update({
                  linkClickTarget,
                  openLinksInBuiltInBrowser: linkClickTarget === "builtin",
                });
              }}
            >
              <FieldSelectTrigger id="browser-link-click-target" aria-label="Click a link">
                <SelectValue />
              </FieldSelectTrigger>
              <SelectContent>
                <SelectItem value="builtin">Built-in browser</SelectItem>
                <SelectItem value="external">System browser</SelectItem>
              </SelectContent>
            </Select>
          </SettingRow>
          <SettingRow label="Command/Ctrl-click or middle-click a link" description="On macOS this is Command-click. On Windows and Linux it is Ctrl-click. Links that open a new window follow this setting too.">
            <Select
              value={settings.modifierClickTarget}
              onValueChange={(value) => void update({ modifierClickTarget: value === "builtin" ? "builtin" : "external" })}
            >
              <FieldSelectTrigger id="browser-modifier-click-target" aria-label="Command or Ctrl-click a link">
                <SelectValue />
              </FieldSelectTrigger>
              <SelectContent>
                <SelectItem value="builtin">Built-in browser</SelectItem>
                <SelectItem value="external">System browser</SelectItem>
              </SelectContent>
            </Select>
          </SettingRow>
          <SettingRow label="Hold Shift to open in your web browser" description="Shift-click bypasses the built-in browser and opens the system default web browser.">
            <Switch
              id="browser-shift-opens-system"
              aria-label="Hold Shift to open in your web browser"
              checked={settings.shiftOpensSystemBrowser}
              onCheckedChange={(checked) => void update({ shiftOpensSystemBrowser: checked })}
            />
          </SettingRow>
          <SettingRow
            label="Show link actions on plain click"
            description="Plain-clicking a link in terminal or chat shows open choices. Command/Ctrl-click opens immediately with your configured browser. Turn off to open immediately on plain click too."
          >
            <Switch
              id="browser-show-terminal-actions"
              aria-label="Show link actions on plain click"
              checked={settings.showTerminalLinkActions}
              onCheckedChange={(checked) => void update({ showTerminalLinkActions: checked })}
            />
          </SettingRow>
          <SettingRow
            label="Remote localhost links"
            description="How localhost links in paired or SSH terminals and chats open. SSH-only hosts always use port forwarding."
          >
            <Select
              value={settings.remoteLocalhostAction}
              onValueChange={(value) => {
                const remoteLocalhostAction: RemoteLocalhostAction =
                  value === "port-forward" || value === "ask" ? value : "remote-browser";
                void update({ remoteLocalhostAction });
              }}
            >
              <FieldSelectTrigger id="browser-remote-localhost-action" aria-label="Remote localhost links">
                <SelectValue />
              </FieldSelectTrigger>
              <SelectContent>
                <SelectItem value="remote-browser">Remote browser on that machine</SelectItem>
                <SelectItem value="port-forward">Forward port &amp; open locally</SelectItem>
                <SelectItem value="ask">Ask every time</SelectItem>
              </SelectContent>
            </Select>
          </SettingRow>
          <SettingRow label="Localhost Worktree Labels" description="Append the source worktree/branch to localhost and 127.0.0.1 browser tab labels.">
            <Switch
              id="browser-localhost-worktree-labels"
              aria-label="Localhost Worktree Labels"
              checked={settings.localhostWorktreeLabels}
              onCheckedChange={(checked) => void update({ localhostWorktreeLabels: checked })}
            />
          </SettingRow>
          <SettingRow label="Ask where to save downloads" description="Choose a folder for each download instead of saving it to the Downloads folder.">
            <Switch
              id="browser-ask-where-to-save"
              aria-label="Ask where to save downloads"
              checked={settings.askWhereToSave}
              onCheckedChange={(checked) => void update({ askWhereToSave: checked })}
            />
          </SettingRow>
          <SettingRow
            label="External Chrome CDP Bridge (127.0.0.1 only)"
            description="Opt-in bridge to attach to a local Chrome instance started with --remote-debugging-port on 127.0.0.1. Non-loopback endpoints are always rejected."
          >
            <Switch
              id="browser-external-chrome-enabled"
              aria-label="External Chrome CDP Bridge"
              checked={settings.externalChromeEnabled}
              onCheckedChange={(checked) => void update({ externalChromeEnabled: checked })}
            />
          </SettingRow>
          {settings.externalChromeEnabled ? (
            <SettingRow
              label="External Chrome Loopback Port"
              description={`Strict 127.0.0.1 TCP port for Chrome /json/list discovery (default ${DEFAULT_EXTERNAL_CHROME_PORT}).`}
            >
              <div className="flex items-center gap-1.5">
                <span className="font-mono text-[12px] text-muted-foreground">127.0.0.1:</span>
                <Input
                  id="browser-external-chrome-port"
                  aria-label="External Chrome loopback port"
                  inputMode="numeric"
                  value={externalPortDraft}
                  onChange={(event) => setExternalPortDraft(event.target.value)}
                  onBlur={() => {
                    const normalized = normalizeExternalChromePort(externalPortDraft);
                    setExternalPortDraft(String(normalized));
                    void update({ externalChromePort: normalized });
                  }}
                  className="h-7 w-24 font-mono text-xs"
                />
              </div>
            </SettingRow>
          ) : null}
        </div>
      </SettingsGroup>
      </div>

      <SettingsGroup title="File Links">
        <div className="border-b border-border">
          <SettingRow label="Markdown" description="Where Command/Ctrl-click on a terminal file path opens.">
            <Select
              value={fileOpenTargets.markdown}
              onValueChange={(value) => updateFileOpenTarget("markdown", value as FileOpenTarget)}
            >
              <FieldSelectTrigger id="file-open-target-markdown" aria-label="Open Markdown files in">
                <SelectValue />
              </FieldSelectTrigger>
              <SelectContent>
                <SelectItem value="in-app">Ferryx tab</SelectItem>
                <SelectItem value="external">External app</SelectItem>
              </SelectContent>
            </Select>
          </SettingRow>
          <SettingRow label="Images">
            <Select
              value={fileOpenTargets.image}
              onValueChange={(value) => updateFileOpenTarget("image", value as FileOpenTarget)}
            >
              <FieldSelectTrigger id="file-open-target-image" aria-label="Open Image files in">
                <SelectValue />
              </FieldSelectTrigger>
              <SelectContent>
                <SelectItem value="in-app">Ferryx tab</SelectItem>
                <SelectItem value="external">External app</SelectItem>
              </SelectContent>
            </Select>
          </SettingRow>
          <SettingRow label="PDF">
            <Select
              value={fileOpenTargets.pdf}
              onValueChange={(value) => updateFileOpenTarget("pdf", value as FileOpenTarget)}
            >
              <FieldSelectTrigger id="file-open-target-pdf" aria-label="Open PDF files in">
                <SelectValue />
              </FieldSelectTrigger>
              <SelectContent>
                <SelectItem value="in-app">Ferryx tab</SelectItem>
                <SelectItem value="external">External app</SelectItem>
              </SelectContent>
            </Select>
          </SettingRow>
          <SettingRow label="Video & audio">
            <Select
              value={fileOpenTargets.media}
              onValueChange={(value) => updateFileOpenTarget("media", value as FileOpenTarget)}
            >
              <FieldSelectTrigger id="file-open-target-media" aria-label="Open Video & audio files in">
                <SelectValue />
              </FieldSelectTrigger>
              <SelectContent>
                <SelectItem value="in-app">Ferryx tab</SelectItem>
                <SelectItem value="external">External app</SelectItem>
              </SelectContent>
            </Select>
          </SettingRow>
          <SettingRow label="Other text files">
            <Select
              value={fileOpenTargets.text}
              onValueChange={(value) => updateFileOpenTarget("text", value as FileOpenTarget)}
            >
              <FieldSelectTrigger id="file-open-target-text" aria-label="Open Other text files in">
                <SelectValue />
              </FieldSelectTrigger>
              <SelectContent>
                <SelectItem value="in-app">Ferryx tab</SelectItem>
                <SelectItem value="external">External app</SelectItem>
              </SelectContent>
            </Select>
          </SettingRow>
        </div>
      </SettingsGroup>

      <SettingsGroup
        title="Session & Cookies"
        description="Ferryx manages all browser profiles at the app level without separate Chromium profiles. Default persists cookies and logins, Private is ephemeral, and custom app-managed profiles keep separate persistent data directories under Ferryx."
        action={
          namedProfilesSupported ? (
            <div className="flex items-center gap-1.5">
              <Input
                value={profileDraft}
                onChange={(event) => setProfileDraft(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === "Enter") addProfile();
                }}
                aria-label="New browser profile name"
                placeholder="Profile name"
                className="h-8 w-36 text-[13px]"
              />
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={addProfile}
                className="h-8 gap-1 px-2 text-[13px]"
              >
                <Plus className="size-3" /> Add Profile
              </Button>
            </div>
          ) : null
        }
      >

      <div className="divide-y divide-border">
        {visibleProfiles.map((profile) => {
          const isDefault = profile.id === settings.defaultProfileId;
          const isBuiltIn = isBuiltInBrowserProfileId(profile.id);
          return (
            <div key={profile.id} className="flex flex-wrap items-center gap-x-3 gap-y-2 py-3" data-testid={`browser-profile-row-${profile.id}`}>
              <Cookie className="size-4 shrink-0 text-muted-foreground" />
              {/* The name column keeps a readable minimum; the actions wrap below it instead of
                  squeezing it, so the pill and buttons never overlap the name or id. */}
              <div className="min-w-[10rem] flex-1 basis-40">
                <input
                  key={`${profile.id}:${profile.name}`}
                  defaultValue={profile.name}
                  disabled={isBuiltIn}
                  aria-label={`Profile name ${profile.id}`}
                  onBlur={(event) => {
                    // A blank name is rejected; restore the visible text so it matches state.
                    if (!event.target.value.trim()) {
                      event.target.value = profile.name;
                      return;
                    }
                    renameProfile(profile.id, event.target.value);
                  }}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") event.currentTarget.blur();
                  }}
                  className="h-7 w-full max-w-56 rounded border border-transparent bg-transparent px-1 text-[13px] font-medium outline-none hover:border-border focus:border-ring disabled:opacity-80"
                />
                <div className="truncate px-1 font-mono text-[13px] text-muted-foreground" title={profile.id}>{profile.id}</div>
                {importStatus[profile.id] ? <div className="mt-0.5 px-1 text-[13px] text-muted-foreground">{importStatus[profile.id]}</div> : null}
                {importErrors[profile.id] ? <ErrorNote error={importErrors[profile.id]} className="mt-0.5 px-1 text-[13px]" /> : null}
                {!installedImportSupported ? (
                  <div className="mt-0.5 px-1 text-[13px] text-muted-foreground" data-testid="browser-profile-import-hint">
                    To bring cookies from Chrome or Edge, use Import browser data… under Import below.
                  </div>
                ) : isMac ? (
                  <div className="mt-0.5 px-1 text-[13px] text-muted-foreground">macOS will ask for Keychain access</div>
                ) : null}
              </div>
              <div className="flex flex-wrap items-center justify-end gap-1.5">
              {isDefault ? (
                <Badge variant="secondary" className="shrink-0 rounded-full px-2 py-0.5 text-[12px] font-medium">Default</Badge>
              ) : (
                <MicroButton
                  type="button"
                  variant="outline"
                  onClick={() => void update({ defaultProfileId: profile.id })}
                  className="shrink-0"
                >
                  Make Default
                </MicroButton>
              )}
              <MicroButton
                type="button"
                variant="outline"
                disabled={importingProfiles.has(profile.id)}
                onClick={() => void importCookies(profile.id)}
                className="shrink-0 gap-1"
              >
                <FolderOpen className="size-3" /> Import Cookies
              </MicroButton>
              {installedImportSupported ? (
                <>
                    <MicroButton
                      type="button"
                      variant="outline"
                      disabled={importingProfiles.has(profile.id)}
                      onClick={() => void importInstalledCookies(profile.id, "chrome")}
                      className="shrink-0"
                    >
                      Import from Chrome
                    </MicroButton>
                    <MicroButton
                      type="button"
                      variant="outline"
                      disabled={importingProfiles.has(profile.id)}
                      onClick={() => void importInstalledCookies(profile.id, "edge")}
                      className="shrink-0"
                    >
                      Import from Edge
                    </MicroButton>
                </>
              ) : null}
              {pendingDeleteProfileId === profile.id ? (
                <div role="group" aria-label={`Confirm delete profile ${profile.name}`} className="flex items-center gap-1.5">
                  <MicroButton
                    type="button"
                    variant="destructive"
                    aria-label={`Confirm delete profile ${profile.name}`}
                    onClick={() => deleteProfile(profile.id)}
                  >
                    Confirm Delete
                  </MicroButton>
                  <MicroButton
                    type="button"
                    variant="outline"
                    onClick={() => setPendingDeleteProfileId(null)}
                  >
                    Cancel
                  </MicroButton>
                </div>
              ) : (
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                  disabled={isBuiltIn}
                  aria-label={`Delete profile ${profile.name}`}
                  onClick={() => setPendingDeleteProfileId(profile.id)}
                  title={isBuiltIn ? "Built-in profiles cannot be deleted" : "Delete profile"}
                  className="h-7 w-7 text-muted-foreground hover:text-foreground disabled:cursor-not-allowed disabled:opacity-30"
                >
                  <Trash2 className="size-3.5" />
                </Button>
              )}
              </div>
            </div>
          );
        })}
      </div>
      </SettingsGroup>

      <SettingsGroup title="Active Browser Tabs">
        <div className="divide-y divide-border">
          {activeBrowsers.length === 0 ? (
            <div className="py-4 text-center text-[13px] text-muted-foreground">No active browser tabs open.</div>
          ) : (
            activeBrowsers.map((browser) => (
              <div key={browser.browserId} className="flex items-center gap-3 py-2.5">
                <div className="min-w-0 flex-1">
                  <div className="truncate text-[14px] font-medium">{browser.title || browser.url || browser.browserId}</div>
                  <div className="truncate font-mono text-[13px] text-muted-foreground">{browser.url} · profile:{browser.profileId}</div>
                  {focusErrors[browser.browserId] ? (
                    <div className="mt-0.5 flex items-start gap-1.5">
                      <ErrorNote error={focusErrors[browser.browserId]} className="min-w-0 flex-1 text-[13px]" />
                      <button
                        type="button"
                        aria-label={`Dismiss focus error for ${browser.title || browser.browserId}`}
                        onClick={() =>
                          setFocusErrors((prev) => {
                            if (!(browser.browserId in prev)) return prev;
                            const remaining = { ...prev };
                            delete remaining[browser.browserId];
                            return remaining;
                          })
                        }
                        className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/10 hover:text-destructive"
                      >
                        <X className="size-3" aria-hidden="true" />
                      </button>
                    </div>
                  ) : null}
                </div>
                <MicroButton
                  type="button"
                  variant="outline"
                  aria-label={`Focus browser tab ${browser.title || browser.browserId}`}
                  onClick={() => {
                    // cmd_browser_focus reports a missing webview instead of succeeding silently,
                    // and this list can outlive a browser that is closing.
                    void focusBrowser(browser.browserId)
                      .then(() => setFocusErrors((prev) => {
                        if (!(browser.browserId in prev)) return prev;
                        const remaining = { ...prev };
                        delete remaining[browser.browserId];
                        return remaining;
                      }))
                      .catch((error: unknown) => {
                        logBrowserError("Focus browser tab", error);
                        setFocusErrors((prev) => ({
                          ...prev,
                          [browser.browserId]: toBrowserPlainError(
                            error,
                            "Couldn't focus that browser tab.",
                          ),
                        }));
                      });
                  }}
                >
                  Focus
                </MicroButton>
              </div>
            ))
          )}
        </div>
        {tabActionError ? (
          <div className="mt-2 flex items-start justify-between gap-2">
            <ErrorNote error={tabActionError} className="min-w-0 flex-1 text-[13px]" />
            <button
              type="button"
              aria-label="Dismiss"
              onClick={() => setTabActionError(null)}
              className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/10 hover:text-destructive"
            >
              <X className="size-3" aria-hidden="true" />
            </button>
          </div>
        ) : null}
      </SettingsGroup>
      <ImportBrowserDataGroup
        profiles={visibleProfiles.filter((profile) => profile.id !== "private")}
        defaultProfileId={settings.defaultProfileId === "private" ? "default" : settings.defaultProfileId}
      />
    </section>
  );
}

function ImportBrowserDataGroup({
  profiles,
  defaultProfileId,
}: {
  profiles: { id: string; name: string }[];
  defaultProfileId: string;
}) {
  const [open, setOpen] = useState(false);
  // Each opening gets a fresh dialog (its own state), but a closed one stays mounted so Radix can
  // play the exit animation instead of the dialog vanishing.
  const [opening, setOpening] = useState(0);
  return (
    <SettingsGroup
      title="Import"
      description="Bring bookmarks, history, cookies and passwords from another browser or a password manager export."
      action={
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => {
            setOpening((count) => count + 1);
            setOpen(true);
          }}
          className="h-8 px-2 text-[13px]"
        >
          Import browser data…
        </Button>
      }
    >
      {opening > 0 ? (
        <ImportBrowserDataDialog
          key={opening}
          open={open}
          onOpenChange={setOpen}
          profiles={profiles}
          defaultProfileId={defaultProfileId}
        />
      ) : null}
    </SettingsGroup>
  );
}

export { BrowserSection as BrowserSettings, BrowserSection as BrowserSettingsPanel };
export default BrowserSection;
