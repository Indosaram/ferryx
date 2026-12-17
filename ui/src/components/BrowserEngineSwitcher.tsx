import { useRef, useState } from "react";
import { ChevronDown } from "lucide-react";

import {
  forgetSiteEnginePin,
  getTabEngineChoice,
  setSiteEnginePin,
  type EngineSwitchScope,
  type SiteEngine,
  type TabEngineChoice,
} from "../lib/browserEngineFallback";
import { browserErrorText } from "../lib/browserErrorText";
import { extractBrowserErrorCode } from "../lib/browserTauri";
import { openNativePopupMenu, type NativeMenuEntry } from "../lib/nativeMenu";

const ENGINE_NAME: Record<SiteEngine, string> = { chromium: "Chromium", system: "System engine" };

type MenuAction = () => Promise<unknown>;

function engineMenu(
  choice: TabEngineChoice,
  onSwitch: (engine: SiteEngine, scope: EngineSwitchScope) => Promise<void>,
): { items: NativeMenuEntry[]; actions: Record<string, MenuAction> } {
  const { engine, popup, site, siteEngine } = choice;
  const items: NativeMenuEntry[] = [
    { kind: "item", id: "tab:chromium", label: "Use Chromium for this tab", enabled: engine !== "chromium" && !popup },
    { kind: "item", id: "tab:system", label: "Use the system engine for this tab", enabled: engine !== "system" },
  ];
  const actions: Record<string, MenuAction> = {
    "tab:chromium": () => onSwitch("chromium", "tab"),
    "tab:system": () => onSwitch("system", "tab"),
  };
  if (popup) items.push({ kind: "item", id: "popup-note", label: "Popups stay on the system engine", enabled: false });
  if (site) {
    items.push({ kind: "separator" });
    for (const target of ["chromium", "system"] as const) {
      const id = `site:${target}`;
      items.push({
        kind: "item",
        id,
        label: `Always open ${site} in ${target === "chromium" ? "Chromium" : "the system engine"}`,
        enabled: siteEngine !== target && !(popup && target === "chromium"),
      });
      // A tab already on the target only needs the site choice kept; no reopen.
      actions[id] = engine === target ? () => setSiteEnginePin(site, target) : () => onSwitch(target, "site");
    }
    items.push({ kind: "item", id: "site:forget", label: `Forget the engine choice for ${site}`, enabled: siteEngine !== null });
    actions["site:forget"] = () => forgetSiteEnginePin(site);
  }
  return { items, actions };
}

/**
 * Shows which engine draws the tab and opens a native menu to move the tab, or its whole site,
 * to the other one. A native menu, not a popover: the page's native view paints over DOM popovers.
 */
export function BrowserEngineSwitcher({
  browserId,
  engine,
  onSwitch,
}: {
  browserId: string;
  engine: SiteEngine;
  onSwitch: (engine: SiteEngine, scope: EngineSwitchScope) => Promise<void>;
}) {
  const buttonRef = useRef<HTMLButtonElement>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const run = (action: MenuAction) => {
    setBusy(true);
    action().then(
      () => setError(null),
      (failure: unknown) => setError(extractBrowserErrorCode(failure)),
    ).finally(() => setBusy(false));
  };

  const openMenu = async () => {
    setError(null);
    let choice: TabEngineChoice;
    try {
      choice = await getTabEngineChoice(browserId);
    } catch (failure) {
      setError(extractBrowserErrorCode(failure));
      return;
    }
    const { items, actions } = engineMenu(choice, onSwitch);
    const rect = buttonRef.current?.getBoundingClientRect();
    const position = { x: rect?.left ?? 0, y: rect?.bottom ?? 0 };
    await openNativePopupMenu("cmd_native_tab_context_menu", items, position, (id) => {
      const action = actions[id];
      if (action) run(action);
    }).catch((failure: unknown) => setError(extractBrowserErrorCode(failure)));
  };

  return (
    <div className="flex items-center gap-1.5">
      {error ? (
        <span className="text-[10px] text-destructive" data-error-code={error} data-testid="browser-engine-switch-error">
          {browserErrorText(error)}
        </span>
      ) : null}
      <button
        ref={buttonRef}
        type="button"
        disabled={busy}
        onClick={() => void openMenu()}
        aria-label={`Browser engine: ${ENGINE_NAME[engine]}. Change engine`}
        title="Change the engine for this tab or site"
        data-testid="browser-engine-switcher"
        data-engine={engine}
        className="inline-flex h-6 items-center gap-0.5 rounded px-1.5 text-[10px] text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-60"
      >
        {ENGINE_NAME[engine]}
        <ChevronDown className="size-3" aria-hidden="true" />
      </button>
    </div>
  );
}
