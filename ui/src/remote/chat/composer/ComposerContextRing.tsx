import { contextLabel } from "../../../components/supervisorChat/SupervisorModelPicker";
import { cn } from "../../../lib/cn";
import { tr } from "../../../mail/app/i18n/language";
import type { ComposerContextUsage } from "./composerTypes";

const RADIUS = 6;
const LENGTH = 2 * Math.PI * RADIUS;

/** How much of the model's context the conversation fills. */
export function ComposerContextRing({ usage }: { readonly usage: ComposerContextUsage | null }) {
  if (usage === null) return null;
  // Without both numbers there is no share to draw: the ring stays empty and the tooltip has the counts.
  const share = usage.limitTokens && usage.usedTokens ? Math.min(1, usage.usedTokens / usage.limitTokens) : 0;
  const label = tr("Context used", "컨텍스트 사용량");
  const amount = usage.limitTokens && usage.usedTokens
    ? `${Math.round(share * 100)}% (${contextLabel(usage.usedTokens) ?? "0"} / ${contextLabel(usage.limitTokens)})`
    : null;
  const title = `${label}: ${[amount, usage.detail].filter(Boolean).join(" · ")}`;
  return (
    <span data-testid="composer-context-ring" role="img" aria-label={title} title={title} className="flex shrink-0 px-1">
      <svg viewBox="0 0 16 16" aria-hidden="true" className="size-4 -rotate-90 fill-none [stroke-width:2]">
        <circle cx="8" cy="8" r={RADIUS} className="stroke-chat-border" />
        {share > 0 ? (
          <circle
            cx="8"
            cy="8"
            r={RADIUS}
            strokeDasharray={`${share * LENGTH} ${LENGTH}`}
            className={cn(share >= 0.9 ? "stroke-chat-danger" : "stroke-chat-foreground")}
          />
        ) : null}
      </svg>
    </span>
  );
}
