/** Mail's one loading state (pane, popout, account boot); kept outside the lazy Mail bundle, which it stands in for. */
export function MailPaneSkeleton({ label }: { readonly label: string }) {
  return (
    <div role="status" aria-busy="true" className="flex h-full w-full flex-col gap-3 bg-background p-4" data-testid="mail-loading-skeleton">
      <span className="sr-only">{label}</span>
      <div aria-hidden="true" className="flex items-center justify-between gap-3">
        <div className="h-5 w-28 animate-pulse rounded-md bg-muted" />
        <div className="h-8 w-20 animate-pulse rounded-lg bg-muted" />
      </div>
      <div aria-hidden="true" className="h-10 w-full animate-pulse rounded-xl bg-muted/70" />
      <div aria-hidden="true" className="flex flex-col gap-4 pt-1">
        {[0, 1, 2, 3, 4, 5].map((row) => (
          <div key={row} className="flex items-start gap-3">
            <div className="h-8 w-8 shrink-0 animate-pulse rounded-full bg-muted" />
            <div className="flex min-w-0 flex-1 flex-col gap-2">
              <div className="h-3 w-1/3 animate-pulse rounded bg-muted" />
              <div className="h-3 w-4/5 animate-pulse rounded bg-muted/70" />
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}
