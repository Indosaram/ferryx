// The supervisor composer's model popover, after GOAT's ModelChip panel: a rail (starred models,
// then the thread's harness), a search field over the model rows (name, context size, image
// input, star) and, for a model with effort levels, a vertical effort slider on the right.
import * as SliderPrimitive from "@radix-ui/react-slider";
import { Check, Search, Star, TerminalSquare } from "lucide-react";
import { useMemo, useState, type ReactNode } from "react";

import { resolveAgentLogo, resolveAgentLogoByCommandName } from "../../lib/agentIcon";
import { cn } from "../../lib/cn";
import type { HarnessModelView, HarnessView } from "../../lib/supervisorChatTypes";

const EFFORT_LABELS: Readonly<Record<string, string>> = {
  minimal: "Minimal",
  low: "Low",
  medium: "Medium",
  high: "High",
  xhigh: "Extra high",
  max: "Max",
  ultra: "Ultra",
};

/** The models a harness offers; a harness that lists none offers its default model. */
export function harnessModels(harness: HarnessView | null): readonly HarnessModelView[] {
  if (!harness) return [];
  if (harness.models && harness.models.length > 0) return harness.models;
  return harness.defaultModel ? [{ id: harness.defaultModel, name: harness.defaultModel }] : [];
}

/**
 * The effort the next reply runs at: the picked one when the model offers it, else the model's
 * default, else its middle level; null for a model without effort levels. Shown and sent alike.
 */
export function resolveEffort(model: HarnessModelView | null, picked: string | null): string | null {
  const efforts = model?.efforts ?? [];
  if (efforts.length === 0) return null;
  if (picked && efforts.includes(picked)) return picked;
  if (model?.defaultEffort && efforts.includes(model.defaultEffort)) return model.defaultEffort;
  return efforts[Math.floor((efforts.length - 1) / 2)] ?? null;
}

/** An image staged in the supervisor chat composer: the file and an object URL for its preview chip. */
export type StagedImage = { readonly id: string; readonly file: File; readonly url: string };

/** How an effort level (spelled as the CLI takes it) reads in the composer. */
export function effortLabel(effort: string): string {
  return EFFORT_LABELS[effort] ?? effort;
}

export function contextLabel(tokens: number | undefined): string | null {
  if (!tokens || tokens <= 0) return null;
  if (tokens >= 1_000_000) return `${Number((tokens / 1_000_000).toFixed(1))}M`;
  return `${Math.round(tokens / 1000)}K`;
}

export function HarnessLogo({ harness, className }: { readonly harness: HarnessView; readonly className?: string }) {
  const logo = resolveAgentLogoByCommandName(harness.command) ?? resolveAgentLogo(harness.kind);
  if (!logo) return <TerminalSquare aria-hidden className={className} />;
  return <img src={logo} alt="" aria-hidden className={className} />;
}

function favoriteKey(harnessId: string, modelId: string): string {
  return `${harnessId}/${modelId}`;
}

type Tab = "favorites" | "harness";

export type SupervisorModelPickerProps = {
  readonly harness: HarnessView;
  readonly models: readonly HarnessModelView[];
  readonly selectedModelId: string | null;
  readonly onSelectModel: (modelId: string) => void;
  readonly effort: string | null;
  readonly onEffortChange: (effort: string) => void;
  readonly favorites: readonly string[];
  readonly onToggleFavorite: (key: string) => void;
  readonly mobile: boolean;
};

export function SupervisorModelPicker({
  harness,
  models,
  selectedModelId,
  onSelectModel,
  effort,
  onEffortChange,
  favorites,
  onToggleFavorite,
  mobile,
}: SupervisorModelPickerProps) {
  const [tab, setTab] = useState<Tab>("harness");
  const [query, setQuery] = useState("");
  const favoriteSet = useMemo(() => new Set(favorites), [favorites]);
  const needle = query.trim().toLowerCase();
  const rows = models.filter((model) =>
    needle
      ? model.name.toLowerCase().includes(needle) || model.id.toLowerCase().includes(needle)
      : tab === "harness" || favoriteSet.has(favoriteKey(harness.id, model.id)),
  );
  const sectionTitle = needle ? "Results" : tab === "favorites" ? "Favorites" : harness.name;
  const selected = models.find((model) => model.id === selectedModelId) ?? null;
  const efforts = selected?.efforts ?? [];
  const effortIndex = Math.max(0, efforts.indexOf(effort ?? efforts[efforts.length - 1] ?? ""));

  const railButton = (id: Tab, label: string, icon: ReactNode) => (
    <button
      type="button"
      aria-label={label}
      title={label}
      aria-pressed={!needle && tab === id}
      onClick={() => {
        setQuery("");
        setTab(id);
      }}
      className={cn(
        "flex shrink-0 items-center justify-center rounded-md transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
        mobile ? "size-11" : "size-7",
        !needle && tab === id ? "bg-chat-surface-hover text-chat-foreground" : "text-chat-foreground-tertiary hover:bg-chat-row-hover hover:text-chat-foreground",
      )}
    >
      {icon}
    </button>
  );

  return (
    <div
      role={mobile ? "region" : "dialog"}
      aria-label="Choose a model for the next reply"
      data-testid="chat-model-picker"
      className={cn(
        "flex overflow-hidden bg-chat-surface text-chat-foreground",
        mobile
          ? "min-h-[320px] w-full flex-col"
          : "h-[360px] w-[360px] rounded-xl border border-chat-border shadow-[0_12px_32px_rgba(0,0,0,0.35)]",
      )}
    >
      <div className="flex min-h-0 min-w-0 flex-1 overflow-hidden">
        <div
          role="group"
          aria-label="Providers"
          className={cn("flex shrink-0 flex-col items-center gap-1 border-r border-chat-border py-1.5", mobile ? "w-14" : "w-10")}
        >
          {railButton("favorites", "Starred models", <Star aria-hidden className={cn("fill-current", mobile ? "size-4" : "size-3")} />)}
          <span aria-hidden className="my-px h-px w-4 bg-chat-border" />
          {railButton("harness", harness.name, <HarnessLogo harness={harness} className={mobile ? "size-4" : "size-3.5"} />)}
        </div>
        <div className={cn("flex min-w-0 flex-1 flex-col", mobile ? "px-2 pt-2" : "px-[7px] pt-[7px]")}>
          <label className={cn("flex shrink-0 items-center rounded-md bg-chat-surface-raised", mobile ? "min-h-11 gap-2 px-3" : "h-7 gap-[7px] px-2")}>
            <Search aria-hidden className={cn("shrink-0 text-chat-foreground-tertiary", mobile ? "size-4" : "size-3")} />
            <input
              data-testid="chat-model-search"
              aria-label="Search models"
              placeholder="Search models"
              value={query}
              autoFocus={!mobile}
              onChange={(event) => setQuery(event.target.value)}
              className={cn(
                "min-w-0 flex-1 bg-transparent text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none",
                mobile ? "min-h-11 text-base" : "text-[13px]",
              )}
            />
          </label>
          <div className="flex min-h-0 flex-1 flex-col overflow-y-auto pb-1.5 scrollbar-sleek">
            <div className="px-[9px] pb-px pt-[9px] text-[11px] font-medium uppercase leading-[15px] tracking-[0.04em] text-chat-foreground-tertiary">
              {sectionTitle}
            </div>
            {rows.length === 0 ? (
              <p className="px-[9px] py-2 text-xs text-chat-foreground-tertiary">
                {needle ? "No models found" : tab === "favorites" ? "No starred models yet" : "This harness lists no models."}
              </p>
            ) : (
              <ul aria-label={`${sectionTitle} models`} className="flex flex-col">
                {rows.map((model) => {
                  const isSelected = model.id === selectedModelId;
                  const key = favoriteKey(harness.id, model.id);
                  const starred = favoriteSet.has(key);
                  const context = contextLabel(model.contextTokens);
                  return (
                    <li
                      key={model.id}
                      data-testid="chat-model-row"
                      data-model-id={model.id}
                      className={cn(
                        "flex shrink-0 items-center gap-1.5 rounded-md",
                        mobile ? "min-h-11 pl-2 pr-1" : "h-7 px-2",
                        isSelected && "bg-chat-surface-raised",
                      )}
                    >
                      <button
                        type="button"
                        aria-pressed={isSelected}
                        onClick={() => onSelectModel(model.id)}
                        className={cn(
                          "flex min-w-0 flex-1 items-center text-left text-chat-foreground focus-visible:outline-none focus-visible:underline",
                          mobile ? "min-h-11 text-[15px]" : "text-[13px]",
                        )}
                      >
                        <span className="truncate">{model.name}</span>
                      </button>
                      {context ? (
                        <span data-testid="chat-model-context" className="shrink-0 rounded px-1 text-[10px] font-medium leading-4 tabular-nums text-chat-foreground-secondary ring-1 ring-inset ring-chat-border">
                          {context}
                        </span>
                      ) : null}
                      {model.images ? (
                        <span className="shrink-0 rounded px-1 text-[10px] font-medium leading-4 text-chat-foreground-secondary ring-1 ring-inset ring-chat-border">Img</span>
                      ) : null}
                      <button
                        type="button"
                        aria-label={starred ? `Unstar ${model.name}` : `Star ${model.name}`}
                        aria-pressed={starred}
                        onClick={() => onToggleFavorite(key)}
                        className={cn(
                          "flex shrink-0 items-center justify-center rounded focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                          mobile ? "size-11" : "h-[22px] w-[18px]",
                          starred ? "text-chat-foreground" : "text-chat-foreground-tertiary hover:text-chat-foreground",
                        )}
                      >
                        <Star aria-hidden className={cn(mobile ? "size-4" : "size-[11px]", starred && "fill-current")} />
                      </button>
                      <span className="flex w-3 shrink-0 justify-center">
                        {isSelected ? <Check aria-hidden className={mobile ? "size-3.5" : "size-[11px]"} /> : null}
                      </span>
                    </li>
                  );
                })}
              </ul>
            )}
          </div>
        </div>
        {!mobile && efforts.length > 1 ? (
          <div data-testid="chat-effort-column" className="flex min-w-14 shrink-0 flex-col items-center border-l border-chat-border px-1.5 pt-2">
            <div aria-live="polite" className="whitespace-nowrap text-[13px] font-semibold leading-4 text-chat-foreground">
              {effortLabel(efforts[effortIndex] ?? "")}
            </div>
            <SliderPrimitive.Root
              orientation="vertical"
              min={0}
              max={efforts.length - 1}
              step={1}
              value={[effortIndex]}
              onValueChange={([value]) => {
                const next = value === undefined ? undefined : efforts[value];
                if (next) onEffortChange(next);
              }}
              className="relative mt-1.5 flex h-[166px] w-5 touch-none select-none flex-col items-center"
            >
              <SliderPrimitive.Track className="relative h-full w-5 overflow-hidden rounded-full bg-chat-surface-raised">
                <SliderPrimitive.Range className="absolute w-full rounded-full bg-chat-foreground" />
              </SliderPrimitive.Track>
              <SliderPrimitive.Thumb
                aria-label="Effort"
                aria-valuetext={effortLabel(efforts[effortIndex] ?? "")}
                className="block size-5 rounded-full border border-chat-border bg-chat-screen shadow focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              />
            </SliderPrimitive.Root>
            <div className="mt-1.5 text-xs text-chat-foreground-tertiary">Effort</div>
          </div>
        ) : null}
      </div>
      {mobile && efforts.length > 1 ? (
        <div data-testid="chat-effort-column" className="flex shrink-0 flex-col gap-2 border-t border-chat-border px-3 py-2.5">
          <div className="flex items-center justify-between text-xs text-chat-foreground-secondary">
            <span>Effort</span>
            <span aria-live="polite" className="font-semibold text-chat-foreground">
              {effortLabel(efforts[effortIndex] ?? "")}
            </span>
          </div>
          <div role="radiogroup" aria-label="Effort" className="flex flex-wrap gap-1.5">
            {efforts.map((level) => {
              const active = level === (efforts[effortIndex] ?? "");
              return (
                <button
                  key={level}
                  type="button"
                  role="radio"
                  aria-checked={active}
                  data-testid={`chat-effort-option-${level}`}
                  onClick={() => onEffortChange(level)}
                  className={cn(
                    "inline-flex min-h-11 min-w-11 flex-1 items-center justify-center rounded-lg border px-3 text-sm font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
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
        </div>
      ) : null}
    </div>
  );
}
