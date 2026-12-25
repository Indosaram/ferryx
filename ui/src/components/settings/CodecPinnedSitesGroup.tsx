import { useCallback, useEffect, useState, type FormEvent } from "react";
import { Trash2 } from "lucide-react";

import { extractBrowserErrorCode } from "../../lib/browserTauri";
import {
  forgetSiteEnginePin,
  listSiteEnginePins,
  onSiteEnginePinsChanged,
  setSiteEnginePin,
  type SiteEngine,
  type SiteEnginePin,
} from "../../lib/browserEngineFallback";
import { Input } from "../ui/input";
import { AlertText, MicroButton, SettingRow, SettingsGroup } from "./primitives";

const OTHER: Record<SiteEngine, SiteEngine> = { chromium: "system", system: "chromium" };
const ENGINE_LABEL: Record<SiteEngine, string> = { chromium: "Chromium", system: "the system engine" };
const ENGINE_DESCRIPTION: Record<SiteEngine, string> = {
  system: "Opens in the system engine (plays codecs and DRM Chromium lacks).",
  chromium: "Opens in the Chromium engine.",
};

/**
 * Settings > Browser > Site engines: the engine each listed site opens on. Sites land here from a
 * Chromium tab's codec/DRM bar, the pane's engine menu, or the form below; removing one puts the
 * site back on the default (Chromium) engine. Open tabs keep their engine until reopened.
 */
export function CodecPinnedSitesGroup() {
  const [pins, setPins] = useState<SiteEnginePin[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [draft, setDraft] = useState("");

  const refresh = useCallback(() => {
    void listSiteEnginePins().then(
      (next) => {
        setPins(next);
        setError(null);
      },
      (failure: unknown) => setError(extractBrowserErrorCode(failure)),
    );
  }, []);

  useEffect(() => {
    refresh();
    let disposed = false;
    let cleanup: (() => void) | undefined;
    void onSiteEnginePinsChanged(refresh).then(
      (unlisten) => {
        if (disposed) unlisten();
        else cleanup = unlisten;
      },
      () => undefined,
    );
    return () => {
      disposed = true;
      cleanup?.();
    };
  }, [refresh]);

  const apply = (change: Promise<void>) => {
    void change.then(refresh, (failure: unknown) => setError(extractBrowserErrorCode(failure)));
  };

  const add = (engine: SiteEngine) => (event?: FormEvent) => {
    event?.preventDefault();
    const site = draft.trim();
    if (!site) return;
    apply(setSiteEnginePin(site, engine).then(() => setDraft("")));
  };

  return (
    <SettingsGroup
      title="Site engines"
      description="The engine each site opens on. Sites the Chromium engine cannot play (H.264, AAC, Widevine DRM) are added from the media notice; you can also add a site here or from a tab's engine menu. Removing a site opens it on Chromium again."
    >
      {error ? <AlertText className="px-3 py-2">{error}</AlertText> : null}
      <form className="flex items-center gap-2 py-3" onSubmit={add("system")}>
        <Input
          value={draft}
          onChange={(event) => setDraft(event.target.value)}
          placeholder="example.com"
          aria-label="Site to add"
          className="h-8 flex-1 text-[13px]"
        />
        <MicroButton type="submit" variant="outline" disabled={!draft.trim()}>
          Add as system engine
        </MicroButton>
        <MicroButton type="button" variant="outline" disabled={!draft.trim()} onClick={add("chromium")}>
          Add as Chromium
        </MicroButton>
      </form>
      {pins !== null && pins.length === 0 ? (
        <div className="px-3 py-2 text-[13px] text-muted-foreground" data-testid="codec-pins-empty">
          No sites with a chosen engine.
        </div>
      ) : null}
      {(pins ?? []).map((pin) => (
        <SettingRow key={pin.host} label={pin.host} description={ENGINE_DESCRIPTION[pin.engine]}>
          <div className="flex items-center gap-1.5">
            <MicroButton
              type="button"
              variant="outline"
              onClick={() => apply(setSiteEnginePin(pin.host, OTHER[pin.engine]))}
              aria-label={`Open ${pin.host} in ${ENGINE_LABEL[OTHER[pin.engine]]}`}
              data-testid={`codec-pin-toggle-${pin.host}`}
            >
              Use {OTHER[pin.engine] === "chromium" ? "Chromium" : "system engine"}
            </MicroButton>
            <MicroButton
              type="button"
              variant="outline"
              onClick={() => apply(forgetSiteEnginePin(pin.host))}
              aria-label={`Remove ${pin.host}`}
              title="Forget this site's engine; it opens on the default (Chromium) engine again"
              data-testid={`codec-pin-remove-${pin.host}`}
            >
              <Trash2 className="size-3" />
            </MicroButton>
          </div>
        </SettingRow>
      ))}
    </SettingsGroup>
  );
}
