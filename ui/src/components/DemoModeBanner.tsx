import { Button } from "./ui/button";

export type DemoModeBannerProps = {
  onExit: () => void;
};

export function DemoModeBanner({ onExit }: DemoModeBannerProps) {
  return (
    <div
      role="status"
      aria-label="Demo mode active"
      data-testid="demo-mode-banner"
      className="flex items-center justify-between gap-3 bg-card border-b border-border px-3 py-1.5 text-[12px] text-foreground shrink-0"
    >
      <div className="flex items-center gap-2 min-w-0">
        <span className="inline-flex items-center rounded border border-border bg-background px-1.5 py-0.5 text-[11px] font-medium text-status-warning shrink-0">
          Demo Mode
        </span>
        <span className="truncate text-muted-foreground">
          Isolated sandbox workspace — real sessions, repositories, and daemon PTYs are untouched.
        </span>
      </div>
      <Button
        type="button"
        variant="outline"
        size="sm"
        onClick={onExit}
        className="h-6 px-2 text-[11px] shrink-0"
      >
        Exit Demo
      </Button>
    </div>
  );
}
