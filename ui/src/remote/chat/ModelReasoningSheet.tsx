import { Check, ChevronDown, Search, ShieldCheck, Star, X } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import { isMonochromeAgentLogo, resolveAgentLogo } from "../../lib/agentIcon";
import { cn } from "../../lib/cn";
import { LINE_WINDOW_ROW_ATTRIBUTE, useLineWindow } from "../../lib/useLineWindow";
import { useOverlayHistory } from "../home/usePhoneNavigation";
import {
  CHAT_LAUNCH_HARNESS_SPECS,
  normalizeLaunchAgentId,
  supportedLaunchPermissionModes,
  supportsLaunchEffort,
  type ChatLaunchHarnessId,
  type ChatModelInfo,
  type ChatPermissionMode,
} from "../../lib/chatLaunchTypes";

export type HarnessId = ChatLaunchHarnessId;

export type HarnessDescriptor = {
  readonly id: HarnessId;
  readonly label: string;
};

export const HARNESS_CATALOG: readonly HarnessDescriptor[] = CHAT_LAUNCH_HARNESS_SPECS.map((spec) => ({
  id: spec.id,
  label: spec.label,
}));

export function HarnessIcon({
  id,
  className = "size-4",
}: {
  readonly id: string;
  readonly className?: string;
}) {
  const logo = resolveAgentLogo(id);
  if (!logo) {
    return (
      <span
        aria-hidden="true"
        className={cn("inline-grid place-items-center font-mono text-[11px] font-semibold", className)}
      >
        {id.slice(0, 1).toUpperCase()}
      </span>
    );
  }
  const monochrome = isMonochromeAgentLogo(id);
  return (
    <img
      src={logo}
      alt=""
      aria-hidden="true"
      className={cn("shrink-0 object-contain", className, monochrome && "agent-tab-logo--monochrome opacity-90")}
    />
  );
}

export function harnessDescriptor(provider: string | null | undefined): HarnessDescriptor {
  const norm = normalizeLaunchAgentId(provider);
  return HARNESS_CATALOG.find((item) => item.id === norm) ?? HARNESS_CATALOG[0]!;
}

export const REASONING_EFFORTS = [
  { id: "low", label: "Low" },
  { id: "standard", label: "Standard" },
  { id: "high", label: "High" },
  { id: "max", label: "Max" },
] as const;

export type ReasoningEffortId = (typeof REASONING_EFFORTS)[number]["id"];

const PERMISSION_OPTIONS: readonly { readonly id: ChatPermissionMode; readonly label: string }[] = [
  { id: "full-access", label: "Full access" },
  { id: "auto", label: "Auto" },
  { id: "auto-accept-edits", label: "Auto-accept edits" },
  { id: "supervised", label: "Supervised" },
];

const MODEL_WINDOW_THRESHOLD = 100;
const MODEL_ROW_ESTIMATED_HEIGHT = 54;

const FAVORITES_STORAGE_KEY = "ferryx.mobile.favoriteModels.v1";

function readFavoriteModels(): string[] {
  try {
    const raw = localStorage.getItem(FAVORITES_STORAGE_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed) && parsed.every((item) => typeof item === "string") ? parsed : [];
  } catch {
    return [];
  }
}

function writeFavoriteModels(ids: readonly string[]): void {
  try {
    localStorage.setItem(FAVORITES_STORAGE_KEY, JSON.stringify(ids));
  } catch {
    // Storage unavailable; keep favorites in memory only.
  }
}

export type ModelReasoningSheetProps = {
  readonly open: boolean;
  readonly onClose: () => void;
  readonly availableHarnesses?: readonly HarnessId[];
  readonly selectedHarness: HarnessId;
  readonly selectedModelId: string | null;
  readonly selectedEffort: ReasoningEffortId;
  readonly selectedPermissionMode: ChatPermissionMode;
  readonly liveModels?: readonly ChatModelInfo[];
  readonly liveHarnessId?: HarnessId | null;
  readonly loadingModels?: boolean;
  readonly onSelectHarness: (harness: HarnessId) => void;
  readonly onSelectModel: (harness: HarnessId, modelId: string | null) => void;
  readonly onSelectEffort: (effort: ReasoningEffortId) => void;
  readonly onSelectPermissionMode: (mode: ChatPermissionMode) => void;
};

export function ModelReasoningSheet({
  open,
  onClose,
  availableHarnesses,
  selectedHarness,
  selectedModelId,
  selectedEffort,
  selectedPermissionMode,
  liveModels = [],
  liveHarnessId = null,
  loadingModels = false,
  onSelectHarness,
  onSelectModel,
  onSelectEffort,
  onSelectPermissionMode,
}: ModelReasoningSheetProps) {
  const [search, setSearch] = useState("");
  const [favoritesOnly, setFavoritesOnly] = useState(false);
  const [favorites, setFavorites] = useState<string[]>(() => readFavoriteModels());
  const [permissionMenuOpen, setPermissionMenuOpen] = useState(false);
  const scrollContainerRef = useRef<HTMLDivElement | null>(null);

  const harnesses = useMemo(() => {
    if (!availableHarnesses || availableHarnesses.length === 0) return HARNESS_CATALOG;
    const set = new Set(availableHarnesses);
    const filtered = HARNESS_CATALOG.filter((item) => set.has(item.id));
    return filtered.length > 0 ? filtered : HARNESS_CATALOG;
  }, [availableHarnesses]);

  const activeHarness = harnessDescriptor(selectedHarness);

  useOverlayHistory(open, () => {
    if (permissionMenuOpen) setPermissionMenuOpen(false);
    else onClose();
  });

  useEffect(() => {
    if (!open) {
      setPermissionMenuOpen(false);
      return;
    }
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.stopPropagation();
        if (permissionMenuOpen) setPermissionMenuOpen(false);
        else onClose();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [open, onClose, permissionMenuOpen]);

  const toggleFavorite = (key: string) => {
    setFavorites((current) => {
      const next = current.includes(key) ? current.filter((item) => item !== key) : [...current, key];
      writeFavoriteModels(next);
      return next;
    });
  };

  const activeLiveModels = useMemo(() => {
    if (liveHarnessId && liveHarnessId !== activeHarness.id) return [];
    return liveModels;
  }, [activeHarness.id, liveHarnessId, liveModels]);

  const modelRows = useMemo(() => {
    const base: { readonly id: string | null; readonly name: string; readonly provider: string | null }[] = [
      { id: null, name: `${activeHarness.label} default`, provider: null },
    ];
    for (const m of activeLiveModels) {
      const label = m.label || m.id;
      // `provider/model`: the provider goes on its own line, or it pushes the model name off the row.
      const slash = label === m.id ? label.indexOf("/") : -1;
      base.push({
        id: m.id,
        name: label.slice(slash + 1),
        provider: slash > 0 ? label.slice(0, slash) : activeHarness.label,
      });
    }
    const q = search.trim().toLowerCase();
    return base.filter((row) => {
      const favKey = `${activeHarness.id}:${row.id ?? "default"}`;
      if (favoritesOnly && !favorites.includes(favKey)) return false;
      if (!q) return true;
      return (
        row.name.toLowerCase().includes(q) ||
        (row.provider?.toLowerCase().includes(q) ?? false) ||
        (row.id?.toLowerCase().includes(q) ?? false)
      );
    });
  }, [activeHarness, activeLiveModels, favorites, favoritesOnly, search]);

  const selectedModelLabel = useMemo(() => {
    if (!selectedModelId) return `${activeHarness.label} default`;
    const match = modelRows.find((row) => row.id === selectedModelId);
    return match?.name ?? selectedModelId;
  }, [activeHarness.label, modelRows, selectedModelId]);

  const modelWindow = useLineWindow({
    count: modelRows.length,
    enabled: open && modelRows.length > MODEL_WINDOW_THRESHOLD,
    estimatedRowHeight: MODEL_ROW_ESTIMATED_HEIGHT,
    contentKey: `${activeHarness.id}:${favoritesOnly ? 1 : 0}:${search}`,
  });

  useEffect(() => {
    if (scrollContainerRef.current) scrollContainerRef.current.scrollTop = 0;
  }, [activeHarness.id, favoritesOnly, search]);

  const visibleModelRows = modelWindow.active
    ? modelRows.slice(modelWindow.start, modelWindow.end)
    : modelRows;

  const effortIndex = Math.max(
    0,
    REASONING_EFFORTS.findIndex((item) => item.id === selectedEffort),
  );
  const currentEffort = REASONING_EFFORTS[effortIndex] ?? REASONING_EFFORTS[1]!;
  const effortSupported = supportsLaunchEffort(activeHarness.id);
  const supportedPermissions = supportedLaunchPermissionModes(activeHarness.id);
  const permissionOptions = useMemo(
    () => PERMISSION_OPTIONS.filter((item) => supportedPermissions.includes(item.id)),
    [supportedPermissions],
  );
  const currentPermission =
    permissionOptions.find((item) => item.id === selectedPermissionMode) ??
    permissionOptions.find((item) => item.id === "supervised") ??
    permissionOptions[0] ??
    null;

  useEffect(() => {
    if (permissionOptions.length === 0) setPermissionMenuOpen(false);
  }, [permissionOptions.length]);

  if (!open) return null;

  return (
    <div className="fixed inset-0 z-50 flex flex-col justify-end" data-testid="model-reasoning-sheet">
      <button
        type="button"
        aria-label="Close Model & reasoning"
        onClick={onClose}
        className="absolute inset-0 bg-black/55"
      />
      <div
        role="dialog"
        aria-modal="true"
        aria-label="Model & reasoning"
        className="relative z-10 flex max-h-[84dvh] w-full flex-col rounded-t-[24px] border-t border-chat-border/70 bg-chat-surface-raised shadow-2xl"
      >
        <div className="flex justify-center pt-2.5">
          <span aria-hidden="true" className="h-1 w-9 rounded-full bg-chat-border/80" />
        </div>

        <div className="flex items-center justify-between py-1 pl-4 pr-2">
          <h2 className="text-[0.9375rem] font-semibold text-chat-foreground">
            Model &amp; reasoning
          </h2>
          <button
            type="button"
            aria-label="Close"
            onClick={onClose}
            className="grid size-11 place-items-center rounded-full text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground"
          >
            <X aria-hidden="true" className="size-4" />
          </button>
        </div>

        <div
          role="tablist"
          aria-label="Harnesses"
          data-testid="model-sheet-harness-tabs"
          className="flex items-center gap-1.5 overflow-x-auto px-4 pb-3 scrollbar-none"
        >
          <button
            type="button"
            aria-label="Favorite models"
            aria-pressed={favoritesOnly}
            onClick={() => setFavoritesOnly((v) => !v)}
            className={cn(
              "grid size-11 shrink-0 place-items-center rounded-xl border transition-colors",
              favoritesOnly
                ? "border-chat-border bg-chat-surface-hover text-chat-foreground"
                : "border-transparent text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground",
            )}
          >
            <Star aria-hidden="true" className={cn("size-4", favoritesOnly && "fill-current")} />
          </button>
          {harnesses.map((harness) => {
            const active = harness.id === activeHarness.id && !favoritesOnly;
            return (
              <button
                key={harness.id}
                type="button"
                role="tab"
                data-testid={`harness-tab-${harness.id}`}
                aria-selected={harness.id === activeHarness.id}
                onClick={() => {
                  setFavoritesOnly(false);
                  onSelectHarness(harness.id);
                }}
                className={cn(
                  "inline-flex h-11 shrink-0 items-center gap-1.5 rounded-xl border px-3 text-sm font-medium transition-colors",
                  active
                    ? "border-chat-border/80 bg-chat-surface-hover text-chat-foreground"
                    : "border-transparent text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground",
                )}
              >
                <HarnessIcon id={harness.id} className="size-4" />
                <span>{harness.label}</span>
              </button>
            );
          })}
        </div>

        <div className="mx-4 flex min-h-0 flex-1 flex-col overflow-hidden rounded-2xl border border-chat-border/60 bg-chat-screen">
          <div className="flex items-center gap-2 border-b border-chat-border/40 px-3.5 py-2.5">
            <Search aria-hidden="true" className="size-4 shrink-0 text-chat-foreground-tertiary" />
            <input
              type="search"
              value={search}
              onChange={(event) => setSearch(event.target.value)}
              placeholder={`Search ${activeHarness.label} models`}
              aria-label={`Search ${activeHarness.label} models`}
              className="min-h-10 min-w-0 flex-1 bg-transparent text-base text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none"
            />
            {search.length > 0 ? (
              <button
                type="button"
                aria-label="Clear model search"
                onClick={() => setSearch("")}
                className="grid size-10 place-items-center rounded-md text-chat-foreground-tertiary hover:text-chat-foreground"
              >
                <X aria-hidden="true" className="size-3.5" />
              </button>
            ) : null}
          </div>

          <div
            ref={(el) => {
              scrollContainerRef.current = el;
              modelWindow.scrollRef(el);
            }}
            data-testid="model-sheet-list"
            data-windowed={modelWindow.active ? "true" : undefined}
            className="min-h-0 flex-1 overflow-y-auto scrollbar-sleek"
          >
            {modelRows.length === 0 ? (
              <div className="px-4 py-6 text-center text-xs text-chat-foreground-tertiary">
                No matching models
              </div>
            ) : (
              <div ref={modelWindow.listRef}>
                {modelWindow.padTop > 0 ? (
                  <div
                    aria-hidden="true"
                    data-testid="model-sheet-spacer-top"
                    style={{ height: modelWindow.padTop }}
                  />
                ) : null}
                <div className="divide-y divide-chat-border/25">
                  {visibleModelRows.map((row) => {
                    const isSelected = selectedModelId === row.id;
                    const favKey = `${activeHarness.id}:${row.id ?? "default"}`;
                    const isFav = favorites.includes(favKey);
                    return (
                      <div
                        key={favKey}
                        {...{ [LINE_WINDOW_ROW_ATTRIBUTE]: "" }}
                        className={cn(
                          "flex items-center gap-2 transition-colors",
                          isSelected && "bg-chat-surface-raised/90",
                        )}
                      >
                        <button
                          type="button"
                          onClick={() => {
                            onSelectModel(activeHarness.id, row.id);
                            onClose();
                          }}
                          className="flex min-h-[50px] min-w-0 flex-1 flex-col justify-center px-3.5 py-2 text-left hover:bg-chat-row-hover"
                        >
                          <span
                            className={cn(
                              "truncate text-[14.5px] leading-snug text-chat-foreground",
                              isSelected ? "font-semibold" : "font-medium",
                            )}
                          >
                            {row.name}
                          </span>
                          {row.provider ? (
                            <span className="truncate text-xs text-chat-foreground-tertiary">
                              {row.provider}
                            </span>
                          ) : null}
                        </button>
                        <button
                          type="button"
                          aria-label={isFav ? `Unfavorite ${row.name}` : `Favorite ${row.name}`}
                          onClick={() => toggleFavorite(favKey)}
                          className="mr-1.5 grid size-11 shrink-0 place-items-center rounded-lg text-chat-foreground-tertiary hover:bg-chat-row-hover hover:text-chat-foreground"
                        >
                          <Star aria-hidden="true" className={cn("size-4", isFav && "fill-current text-status-warning")} />
                        </button>
                      </div>
                    );
                  })}
                </div>
                {modelWindow.padBottom > 0 ? (
                  <div
                    aria-hidden="true"
                    data-testid="model-sheet-spacer-bottom"
                    style={{ height: modelWindow.padBottom }}
                  />
                ) : null}
              </div>
            )}
            {activeLiveModels.length === 0 && search.trim().length === 0 && !favoritesOnly ? (
              <div
                data-testid="model-sheet-live-empty"
                className="px-4 py-3.5 text-xs text-chat-foreground-tertiary"
              >
                {loadingModels
                  ? `Loading ${activeHarness.label} models from host…`
                  : liveHarnessId === activeHarness.id
                    ? "The computer did not return a model list."
                    : `Models appear once ${activeHarness.label} is running on your computer.`}
              </div>
            ) : null}
          </div>
        </div>

        {effortSupported ? (
          <div
            className={cn(
              "mt-3 border-t border-chat-border/50 px-4 pt-3",
              currentPermission ? "pb-2" : "pb-[calc(env(safe-area-inset-bottom,0px)+12px)]",
            )}
          >
            <div className="flex items-center justify-between gap-2 text-xs">
              <span className="truncate text-chat-foreground-secondary">{selectedModelLabel}</span>
              <span className="shrink-0 font-semibold text-chat-foreground">{currentEffort.label}</span>
            </div>
            <div className="mt-2.5 flex min-h-11 items-center rounded-full border border-chat-border/50 bg-chat-screen px-3 py-2">
              <input
                type="range"
                min={0}
                max={REASONING_EFFORTS.length - 1}
                step={1}
                value={effortIndex}
                aria-label="Reasoning effort"
                onChange={(event) => {
                  const next = REASONING_EFFORTS[Number(event.target.value)];
                  if (next) onSelectEffort(next.id);
                }}
                className="h-7 w-full cursor-pointer accent-chat-foreground"
              />
            </div>
          </div>
        ) : (
          <div
            className={cn(
              "mt-3 border-t border-chat-border/50 px-4 pt-3",
              currentPermission ? "pb-2" : "pb-[calc(env(safe-area-inset-bottom,0px)+12px)]",
            )}
          >
            <div className="flex items-center justify-between gap-2 text-xs">
              <span className="truncate text-chat-foreground-secondary">{selectedModelLabel}</span>
            </div>
          </div>
        )}

        {currentPermission ? (
          <div className="relative mt-1 flex items-center justify-end border-t border-chat-border/50 px-4 pt-2.5 pb-[calc(env(safe-area-inset-bottom,0px)+12px)]">
            {permissionMenuOpen ? (
              <>
                <button
                  type="button"
                  aria-label="Close permission menu"
                  onClick={() => setPermissionMenuOpen(false)}
                  className="fixed inset-0 z-10 bg-transparent"
                />
                <div
                  role="menu"
                  aria-label="Permission mode"
                  className="absolute bottom-14 right-4 z-20 w-52 rounded-2xl border border-chat-border bg-chat-surface-raised p-1.5 shadow-2xl"
                >
                  {permissionOptions.map((option) => (
                    <button
                      key={option.id}
                      type="button"
                      role="menuitemradio"
                      aria-checked={option.id === currentPermission.id}
                      onClick={() => {
                        onSelectPermissionMode(option.id);
                        setPermissionMenuOpen(false);
                      }}
                      className="flex min-h-10 w-full items-center justify-between gap-2 rounded-xl px-3 text-left text-sm text-chat-foreground hover:bg-chat-row-hover"
                    >
                      <span>{option.label}</span>
                      {option.id === currentPermission.id ? (
                        <Check aria-hidden="true" className="size-4 text-status-working" />
                      ) : null}
                    </button>
                  ))}
                </div>
              </>
            ) : null}
            <button
              type="button"
              data-testid="model-sheet-permission-button"
              onClick={() => setPermissionMenuOpen((v) => !v)}
              className="inline-flex min-h-11 items-center gap-1.5 rounded-xl px-3 text-xs font-medium text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground"
            >
              <ShieldCheck aria-hidden="true" className="size-4" />
              <span>{currentPermission.label}</span>
              <ChevronDown aria-hidden="true" className="size-3.5 opacity-80" />
            </button>
          </div>
        ) : null}
      </div>
    </div>
  );
}
