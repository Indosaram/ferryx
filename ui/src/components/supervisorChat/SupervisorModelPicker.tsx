// The supervisor composer's harness and model selector, after GOAT's ModelChip panel: a rail (starred
// models, then one logo per harness), a search field over every harness, the open harness's models
// under their provider, and a vertical effort slider on the right. Choosing keeps the panel open.
import * as SliderPrimitive from "@radix-ui/react-slider";
import { Check, Search, Star, TerminalSquare } from "lucide-react";
import { useEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from "react";

import { isMonochromeAgentLogo, resolveAgentLogo } from "../../lib/agentIcon";
import { cn } from "../../lib/cn";
import type { CoreHarnessView, HarnessModelView, HarnessView } from "../../lib/supervisorChatTypes";

const EFFORT_LABELS: Readonly<Record<string, string>> = {
  off: "Off",
  minimal: "Minimal",
  low: "Low",
  medium: "Medium",
  high: "High",
  xhigh: "Extra high",
  max: "Max",
  ultra: "Ultra",
};

/** A harness the composer offers, and what its logo is found by. */
export type PickerHarness = CoreHarnessView & { readonly logo: string };

/** A harness that lists no models offers its default one. */
function listedModels(models: readonly HarnessModelView[] | undefined, defaultModel: string | null): readonly HarnessModelView[] {
  if (models?.length) return models;
  return defaultModel ? [{ id: defaultModel, name: defaultModel }] : [];
}

/**
 * The harnesses a chat on `harness` can choose between. Only the supervisor, on a hub that says
 * so, has more than its own.
 */
export function pickerHarnesses(harness: HarnessView | null): readonly PickerHarness[] {
  if (!harness) return [];
  if (harness.core && harness.coreHarnesses?.length) {
    return harness.coreHarnesses.map((item) => ({ ...item, models: listedModels(item.models, item.defaultModel), logo: item.id }));
  }
  const { defaultModel, models } = harness;
  return [
    {
      id: harness.id,
      label: harness.name,
      available: harness.available,
      unavailableReason: null,
      defaultModel,
      models: listedModels(models, defaultModel),
      permissionModes: harness.permissionModes ?? [],
      // The supervisor answers for its own model when the hub has not listed it yet.
      images: harness.kind === "mhc",
      logo: resolveAgentLogo(harness.command) ? harness.command : harness.kind,
    },
  ];
}

/** The effort the next reply runs at: the picked one when the model offers it, else its default; null when neither is known. */
export function resolveEffort(model: HarnessModelView | null, picked: string | null): string | null {
  const efforts = model?.efforts ?? [];
  if (picked && efforts.includes(picked)) return picked;
  return model?.defaultEffort && efforts.includes(model.defaultEffort) ? model.defaultEffort : null;
}

/** An image staged in the supervisor chat composer: the file and an object URL for its preview chip. */
export type StagedImage = { readonly id: string; readonly file: File; readonly url: string };

/** How an effort level (spelled as the CLI takes it) reads in the composer; null is the model's own choice. */
export function effortLabel(effort: string | null): string {
  return effort === null ? "Default" : (EFFORT_LABELS[effort] ?? effort);
}

export function contextLabel(tokens: number | undefined): string | null {
  if (!tokens || tokens <= 0) return null;
  if (tokens >= 1_000_000) return `${Number((tokens / 1_000_000).toFixed(1))}M`;
  return `${Math.round(tokens / 1000)}K`;
}

/** The provider a harness that serves several puts before the model id (`provider/model`). */
function providerOf(model: HarnessModelView): string | null {
  const slash = model.id.indexOf("/");
  return slash > 0 ? model.id.slice(0, slash) : null;
}

/** The model's name without its provider, which stands above it or beside it. */
export function modelLabel(model: HarnessModelView): string {
  const provider = providerOf(model);
  return provider && model.name.startsWith(`${provider}/`) ? model.name.slice(provider.length + 1) : model.name;
}

export function HarnessLogo({ logo, className }: { readonly logo: string; readonly className?: string }) {
  const src = resolveAgentLogo(logo);
  if (!src) return <TerminalSquare aria-hidden className={className} />;
  return <img src={src} alt="" aria-hidden className={cn("object-contain", isMonochromeAgentLogo(logo) && "agent-tab-logo--monochrome", className)} />;
}

type EffortProps = {
  readonly efforts: readonly string[];
  readonly effort: string | null;
  readonly onEffortChange: (effort: string) => void;
};

/** Moves freely while dragged and picks a level once, on release: each pick can be a command to a running agent. */
export function EffortSlider({ efforts, effort, onEffortChange, orientation }: EffortProps & { readonly orientation: "vertical" | "horizontal" }) {
  const vertical = orientation === "vertical";
  const [dragged, setDragged] = useState<number | null>(null);
  // A level the hub does not know the default of stands in the middle, under the name "Default".
  const index = dragged ?? (effort === null ? Math.floor((efforts.length - 1) / 2) : Math.max(0, efforts.indexOf(effort)));
  return (
    <SliderPrimitive.Root
      orientation={orientation}
      min={0}
      max={efforts.length - 1}
      step={1}
      value={[index]}
      onValueChange={([value]) => setDragged(value ?? null)}
      // The middle level is picked by a press on it, which moves no thumb.
      onValueCommit={([value]) => {
        setDragged(null);
        const next = value === undefined ? undefined : efforts[value];
        if (next && next !== effort) onEffortChange(next);
      }}
      className={cn("relative flex touch-none select-none items-center", vertical ? "min-h-0 w-7 flex-1 flex-col" : "h-7 w-full")}
    >
      <SliderPrimitive.Track className={cn("relative overflow-hidden rounded-full border border-chat-border bg-chat-screen/40", vertical ? "h-full w-7" : "h-7 w-full")}>
        <SliderPrimitive.Range className={cn("absolute rounded-full", vertical ? "w-full" : "h-full", "bg-chat-foreground/20")} />
        <span aria-hidden className={cn("absolute flex justify-between", vertical ? "inset-x-0 inset-y-3 flex-col-reverse items-center" : "inset-x-3 inset-y-0 items-center")}>
          {efforts.map((level) => (
            <span key={level} className="size-1 rounded-full bg-chat-foreground-tertiary" />
          ))}
        </span>
      </SliderPrimitive.Track>
      <SliderPrimitive.Thumb
        aria-label="Effort"
        aria-valuetext={effortLabel(effort)}
        className="block size-6 rounded-full bg-chat-foreground shadow focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
      />
    </SliderPrimitive.Root>
  );
}

function EffortOptions({ efforts, effort, onEffortChange }: EffortProps) {
  return (
    <div role="radiogroup" aria-label="Effort" className="flex flex-wrap gap-1.5">
      {efforts.map((level) => {
        const active = level === effort;
        return (
          <button
            key={level}
            type="button"
            role="radio"
            aria-checked={active}
            data-testid={`chat-effort-option-${level}`}
            onClick={() => onEffortChange(level)}
            className={cn(
              "inline-flex min-h-11 min-w-11 grow items-center whitespace-nowrap justify-center rounded-lg border px-3 text-sm font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              active
                ? "border-chat-primary bg-chat-primary text-chat-primary-foreground"
                : "border-chat-border bg-chat-surface-raised text-chat-foreground hover:bg-chat-surface-hover",
            )}
          >
            {effortLabel(level)}
          </button>
        );
      })}
    </div>
  );
}

/** The effort control on its own, opened from the effort button beside the model. */
export function SupervisorEffortPicker({ mobile, ...props }: EffortProps & { readonly mobile: boolean }) {
  if (mobile) {
    return (
      <div data-testid="chat-effort-picker" className="p-3">
        <EffortOptions {...props} />
      </div>
    );
  }
  return (
    <div
      role="dialog"
      aria-label="Choose the effort"
      data-testid="chat-effort-picker"
      className="flex flex-col gap-3 rounded-xl border border-chat-border bg-chat-surface p-3 text-chat-foreground shadow-[0_12px_32px_rgba(0,0,0,0.35)]"
    >
      <div className="flex items-baseline justify-between text-xs text-chat-foreground-tertiary">
        <span>Effort</span>
        <span aria-live="polite" className="text-[13px] font-semibold text-chat-foreground">
          {effortLabel(props.effort)}
        </span>
      </div>
      <EffortSlider {...props} orientation="horizontal" />
    </div>
  );
}

const FAVORITES = "favorites";

type Row = { readonly harness: PickerHarness; readonly model: HarnessModelView | null };
type Section = { readonly key: string; readonly title: string; readonly rows: readonly Row[] };

const favoriteKey = (harnessId: string, modelId: string) => `${harnessId}/${modelId}`;

/** The rows of one harness, under a title per provider when it serves models of several. */
function harnessSections(harness: PickerHarness, models: readonly HarnessModelView[], named: boolean): Section[] {
  const groups = new Map<string | null, Row[]>();
  for (const model of models) {
    const provider = providerOf(model);
    groups.set(provider, [...(groups.get(provider) ?? []), { harness, model }]);
  }
  return [...groups].map(([provider, rows]) => ({
    key: `${harness.id}/${provider ?? ""}`,
    title: provider === null ? harness.label : named ? `${harness.label} · ${provider}` : provider,
    rows,
  }));
}

export type SupervisorModelPickerProps = {
  readonly harnesses: readonly PickerHarness[];
  readonly selectedHarnessId: string;
  readonly selectedModelId: string | null;
  /** A null model leaves the choice to a harness that lists none. */
  readonly onSelect: (harnessId: string, modelId: string | null) => void;
  readonly effort: string | null;
  readonly onEffortChange: (effort: string) => void;
  readonly favorites: readonly string[];
  readonly onToggleFavorite: (key: string) => void;
  /** Said under the rows, such as what changing the harness does to this conversation. */
  readonly notice?: string | null;
  readonly mobile: boolean;
  readonly className?: string;
};

export function SupervisorModelPicker({
  harnesses,
  selectedHarnessId,
  selectedModelId,
  onSelect,
  effort,
  onEffortChange,
  favorites,
  onToggleFavorite,
  notice = null,
  mobile,
  className,
}: SupervisorModelPickerProps) {
  const [tab, setTab] = useState(selectedHarnessId);
  const [query, setQuery] = useState("");
  const panelRef = useRef<HTMLDivElement>(null);
  const favoriteSet = useMemo(() => new Set(favorites), [favorites]);
  const searching = query.trim() !== "";
  const open = harnesses.find((harness) => harness.id === tab) ?? null;

  const sections = useMemo<readonly Section[]>(() => {
    if (searching) {
      const words = query.trim().toLowerCase().split(/\s+/);
      return harnesses.flatMap((harness) =>
        harnessSections(
          harness,
          harness.models.filter((model) => {
            const text = `${harness.label} ${model.name} ${model.id}`.toLowerCase();
            return words.every((word) => text.includes(word));
          }),
          true,
        ),
      );
    }
    if (!open) {
      const rows = harnesses.flatMap((harness) =>
        harness.models.filter((model) => favoriteSet.has(favoriteKey(harness.id, model.id))).map((model) => ({ harness, model })),
      );
      return rows.length > 0 ? [{ key: FAVORITES, title: "Favorites", rows }] : [];
    }
    if (open.models.length === 0) {
      return open.available ? [{ key: open.id, title: open.label, rows: [{ harness: open, model: null }] }] : [];
    }
    const starred = open.models.filter((model) => favoriteSet.has(favoriteKey(open.id, model.id)));
    const others = open.models.filter((model) => !starred.includes(model));
    return [
      ...(starred.length > 0 ? [{ key: "starred", title: "Starred", rows: starred.map((model) => ({ harness: open, model })) }] : []),
      ...harnessSections(open, others, false),
    ];
  }, [favoriteSet, harnesses, open, query, searching]);

  const selected = harnesses.find((harness) => harness.id === selectedHarnessId)?.models.find((model) => model.id === selectedModelId) ?? null;
  const efforts = selected?.efforts ?? [];

  // Opens on the choice in use, ready for the arrow keys; the phone keeps its keyboard down.
  useEffect(() => {
    if (!mobile) panelRef.current?.querySelector<HTMLButtonElement>("[data-model-row][aria-pressed='true']:not(:disabled)")?.focus();
  }, [mobile]);

  /** Up and Down walk the rows from anywhere but the effort slider, which uses them itself. */
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.nativeEvent.isComposing) return;
    const target = event.target as HTMLElement;
    const rows = [...(panelRef.current?.querySelectorAll<HTMLButtonElement>("[data-model-row]:not(:disabled)") ?? [])];
    if (event.key === "Enter" && target.tagName === "INPUT") {
      event.preventDefault();
      rows[0]?.click();
      return;
    }
    if ((event.key !== "ArrowDown" && event.key !== "ArrowUp") || rows.length === 0) return;
    if (target.closest("[data-testid='chat-effort-column']")) return;
    event.preventDefault();
    const at = rows.indexOf(target as HTMLButtonElement);
    const checked = rows.findIndex((row) => row.getAttribute("aria-pressed") === "true");
    const step = event.key === "ArrowDown" ? 1 : -1;
    const next = at >= 0 ? at + step : checked >= 0 && !searching ? checked : step > 0 ? 0 : rows.length - 1;
    rows[Math.min(rows.length - 1, Math.max(0, next))]?.focus();
  };

  const railButton = (id: string, label: string, icon: ReactNode, unavailable = false) => (
    <button
      key={id}
      type="button"
      aria-label={label}
      title={label}
      aria-pressed={!searching && tab === id}
      onClick={() => {
        setQuery("");
        setTab(id);
      }}
      className={cn(
        "relative flex shrink-0 items-center justify-center rounded-md transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
        mobile ? "size-11" : "size-8",
        !searching && tab === id ? "bg-chat-surface-hover text-chat-foreground" : "text-chat-foreground-tertiary hover:bg-chat-row-hover hover:text-chat-foreground",
        unavailable && "opacity-40",
      )}
    >
      {icon}
    </button>
  );

  const renderRow = ({ harness, model }: Row, withLogo: boolean) => {
    const isSelected = harness.id === selectedHarnessId && (model?.id ?? null) === selectedModelId;
    const name = model ? modelLabel(model) : "Default model";
    const key = model ? favoriteKey(harness.id, model.id) : null;
    const starred = key !== null && favoriteSet.has(key);
    const context = contextLabel(model?.contextTokens);
    const provider = model && withLogo ? providerOf(model) : null;
    return (
      <li
        key={key ?? harness.id}
        data-testid="chat-model-row"
        data-harness-id={harness.id}
        data-model-id={model?.id}
        className={cn(
          "flex shrink-0 items-center gap-1.5 rounded-lg has-[[data-model-row]:focus-visible]:ring-1 has-[[data-model-row]:focus-visible]:ring-inset has-[[data-model-row]:focus-visible]:ring-ring",
          mobile ? "min-h-11 pl-2 pr-1" : "group/model h-8 px-2",
          isSelected ? "bg-chat-foreground/10" : "hover:bg-chat-row-hover",
          !harness.available && "opacity-40",
        )}
      >
        <button
          type="button"
          data-model-row
          aria-label={withLogo ? `${name} on ${harness.label}` : name}
          aria-pressed={isSelected}
          disabled={!harness.available}
          onClick={() => onSelect(harness.id, model?.id ?? null)}
          className={cn(
            "flex min-w-0 flex-1 items-center gap-1.5 self-stretch text-left text-chat-foreground focus-visible:outline-none",
            mobile ? "min-h-11 text-[15px]" : "text-[13px]",
          )}
        >
          {withLogo ? <HarnessLogo logo={harness.logo} className={cn("shrink-0", mobile ? "size-4" : "size-3")} /> : null}
          <span className="truncate">{name}</span>
          {provider ? <span className="shrink-0 text-[11px] text-chat-foreground-tertiary">{provider}</span> : null}
        </button>
        {context ? (
          <span data-testid="chat-model-context" className="shrink-0 text-xs tabular-nums text-chat-foreground-secondary">
            {context}
          </span>
        ) : null}
        {model?.images ? (
          <span className="shrink-0 rounded px-1 text-[10px] font-medium leading-4 text-chat-foreground-secondary ring-1 ring-inset ring-chat-border">Img</span>
        ) : null}
        {key ? (
          <button
            type="button"
            aria-label={starred ? `Unstar ${name}` : `Star ${name}`}
            aria-pressed={starred}
            onClick={() => onToggleFavorite(key)}
            className={cn(
              "flex shrink-0 items-center justify-center rounded focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              mobile ? "size-11" : "h-[22px] w-[18px]",
              starred ? "text-chat-foreground" : "text-chat-foreground-tertiary hover:text-chat-foreground",
              !mobile && !starred && "opacity-0 focus-visible:opacity-100 group-focus-within/model:opacity-100 group-hover/model:opacity-100",
            )}
          >
            <Star aria-hidden className={cn(mobile ? "size-4" : "size-[11px]", starred && "fill-current")} />
          </button>
        ) : null}
        <span className="flex w-3 shrink-0 justify-center">
          {isSelected ? <Check aria-hidden className={mobile ? "size-3.5" : "size-[11px]"} /> : null}
        </span>
      </li>
    );
  };

  return (
    <div
      ref={panelRef}
      role={mobile ? "region" : "dialog"}
      aria-label="Choose a harness and model"
      data-testid="chat-model-picker"
      onKeyDown={onKeyDown}
      className={cn(
        "flex overflow-hidden bg-chat-surface text-chat-foreground",
        mobile
          ? "h-[min(60dvh,520px)] w-full flex-col"
          : "h-[380px] w-full rounded-2xl border border-chat-border shadow-[0_12px_32px_rgba(0,0,0,0.35)]",
        className,
      )}
    >
      <div className="flex min-h-0 min-w-0 flex-1 overflow-hidden">
        <div
          role="group"
          aria-label="Harnesses"
          className={cn(
            "flex shrink-0 flex-col items-center gap-1 overflow-y-auto [scrollbar-width:none]",
            mobile ? "w-14 border-r border-chat-border py-1.5" : "w-12 py-2",
          )}
        >
          {railButton(FAVORITES, "Starred models", <Star aria-hidden className={cn("fill-current", mobile ? "size-4" : "size-3")} />)}
          <span aria-hidden className="my-px h-px w-4 shrink-0 bg-chat-border" />
          {harnesses.map((harness) =>
            railButton(
              harness.id,
              harness.available ? harness.label : `${harness.label} (unavailable)`,
              <HarnessLogo logo={harness.logo} className={mobile ? "size-5" : "size-4"} />,
              !harness.available,
            ),
          )}
        </div>
        <div className={cn("flex min-w-0 flex-1 flex-col", mobile ? "px-2 pt-2" : "my-2 mr-2 overflow-hidden rounded-xl bg-chat-foreground/5")}>
          <label className={cn("flex shrink-0 items-center", mobile ? "min-h-11 gap-2 rounded-md bg-chat-surface-raised px-3" : "h-9 gap-2 border-b border-chat-border px-3")}>
            <Search aria-hidden className={cn("shrink-0 text-chat-foreground-tertiary", mobile ? "size-4" : "size-3.5")} />
            <input
              data-testid="chat-model-search"
              aria-label="Search models"
              placeholder="Search models"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              className={cn(
                "min-w-0 flex-1 bg-transparent text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none",
                mobile ? "min-h-11 text-base" : "text-[13px]",
              )}
            />
          </label>
          <div className="flex min-h-0 flex-1 flex-col overflow-y-auto px-1 pb-1.5 scrollbar-sleek">
            {!searching && open && !open.available ? (
              <p data-testid="chat-harness-unavailable" className="px-[9px] pt-3 text-xs leading-[1.5] text-chat-foreground-secondary">
                {open.label} can&apos;t run on the supervisor&apos;s computer. {open.unavailableReason}
              </p>
            ) : sections.length === 0 ? (
              <p className="px-[9px] py-3 text-xs text-chat-foreground-secondary">
                {searching ? "No models found" : "No starred models yet"}
              </p>
            ) : null}
            {sections.map((section) => (
              <section key={section.key} aria-label={section.title} className="shrink-0">
                <h3 className="px-[9px] pb-px pt-[9px] text-[11px] font-medium leading-[15px] text-chat-foreground-secondary">{section.title}</h3>
                <ul className="flex flex-col">{section.rows.map((row) => renderRow(row, searching || !open))}</ul>
              </section>
            ))}
          </div>
          {notice ? (
            <p role="status" data-testid="chat-model-notice" className="shrink-0 border-t border-chat-border px-[9px] py-1.5 text-[11px] leading-[1.4] text-chat-foreground-secondary">
              {notice}
            </p>
          ) : null}
        </div>
        {!mobile && efforts.length > 1 ? (
          <div data-testid="chat-effort-column" className="flex w-16 shrink-0 flex-col items-center gap-2 py-3 pr-2">
            <div aria-live="polite" className="whitespace-nowrap text-xs font-medium leading-4 text-chat-foreground-secondary">
              {effortLabel(effort)}
            </div>
            <EffortSlider efforts={efforts} effort={effort} onEffortChange={onEffortChange} orientation="vertical" />
          </div>
        ) : null}
      </div>
      {mobile && efforts.length > 1 ? (
        <div data-testid="chat-effort-column" className="flex shrink-0 flex-col gap-2 border-t border-chat-border px-3 py-2.5">
          <div className="flex items-center justify-between text-xs text-chat-foreground-secondary">
            <span>Effort</span>
            <span aria-live="polite" className="font-semibold text-chat-foreground">
              {effortLabel(effort)}
            </span>
          </div>
          <EffortOptions efforts={efforts} effort={effort} onEffortChange={onEffortChange} />
        </div>
      ) : null}
    </div>
  );
}
