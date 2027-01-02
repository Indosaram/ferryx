import { Check, Clock, Download, Loader2 } from "lucide-react";

import type { PlainError } from "../../lib/userFacingError";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import type { CronPreset } from "./cronClient";

export interface CronPresetGalleryProps {
  readonly presets: readonly CronPreset[];
  readonly installedPresetIds: ReadonlySet<string>;
  readonly installingId: string | null;
  readonly errorByPresetId: Readonly<Record<string, PlainError | string>>;
  readonly noticeByPresetId: Readonly<Record<string, string>>;
  readonly onInstall: (preset: CronPreset) => void;
}

export function CronPresetGallery({
  presets,
  installedPresetIds,
  installingId,
  errorByPresetId,
  noticeByPresetId,
  onInstall,
}: CronPresetGalleryProps) {
  if (presets.length === 0) {
    return (
      <div className="rounded-xl border border-border bg-card px-4 py-6 text-center text-xs text-muted-foreground">
        No built-in presets available.
      </div>
    );
  }

  return (
    <div
      data-testid="cron-preset-gallery"
      className="grid gap-2.5 sm:grid-cols-2"
    >
      {presets.map((preset) => {
        const isInstalled = installedPresetIds.has(preset.id);
        const isInstalling = installingId === preset.id;
        const error = errorByPresetId[preset.id];
        const notice = noticeByPresetId[preset.id];

        return (
          <article
            key={preset.id}
            data-testid="cron-preset-card"
            data-preset-id={preset.id}
            className="flex flex-col gap-2.5 rounded-xl border border-border bg-card p-3.5"
          >
            <div className="flex items-start justify-between gap-2">
              <div className="min-w-0 flex-1">
                <h3 className="truncate text-[13px] font-semibold text-foreground">
                  {preset.name}
                </h3>
                <div className="mt-1 flex flex-wrap items-center gap-1.5">
                  <Badge variant="secondary" className="px-1.5 py-0 text-[10px] font-medium">
                    {preset.category}
                  </Badge>
                  {preset.one_shot ? (
                    <Badge variant="outline" className="px-1.5 py-0 text-[10px] font-medium text-muted-foreground">
                      One-shot
                    </Badge>
                  ) : null}
                  {isInstalled ? (
                    <span className="inline-flex items-center gap-1 text-[11px] font-medium text-status-success">
                      <Check aria-hidden className="size-3" />
                      Installed
                    </span>
                  ) : null}
                </div>
              </div>

              <Button
                type="button"
                size="sm"
                variant={isInstalled ? "secondary" : "default"}
                disabled={isInstalling}
                aria-label={`Install ${preset.name}`}
                onClick={() => onInstall(preset)}
                className="h-7 shrink-0 px-2.5 text-[11px]"
              >
                {isInstalling ? (
                  <Loader2 aria-hidden className="size-3 animate-spin motion-reduce:animate-none" />
                ) : (
                  <Download aria-hidden className="size-3" />
                )}
                {isInstalling ? "Installing…" : "Install"}
              </Button>
            </div>

            <p className="text-xs leading-relaxed text-muted-foreground">
              {preset.description}
            </p>

            <div className="mt-auto flex items-center gap-1.5 pt-1 text-[11px] text-muted-foreground">
              <Clock aria-hidden className="size-3 shrink-0" />
              <code className="rounded bg-muted px-1.5 py-0.5 font-mono text-[11px] text-foreground">
                {preset.default_schedule}
              </code>
            </div>

            {notice ? (
              <p role="status" className="text-xs text-status-success">
                {notice}
              </p>
            ) : null}

            {error ? <ErrorNote error={error} /> : null}
          </article>
        );
      })}
    </div>
  );
}
