import { Bell, Check, ChevronRight, LoaderCircle, Lock, Mic, SquareTerminal, Wifi } from "lucide-react";
import { PlaybackButton } from "@/components/landing/PlaybackButton";
import { Pointer } from "@/components/landing/Pointer";
import type { LandingLocale } from "@/lib/locale";
import { useSteps } from "@/lib/useSteps";

// 0: PhoneSupervisorHome / Supervisor queue waiting item
// 1: MobileChatWorkspace interactive Approve / Decline card
// 2: Approved state + iOS Live Activity / encrypted push pill
// 3: Voice & DOM terminal toggle + finished picture (also SSR / reduced-motion state)
const Step = { Inbox: 0, Approval: 1, Approved: 2, Terminal: 3 } as const;
const STEPS = [1900, 2000, 2100, 4200] as const;

export function MobileStage({ locale }: { readonly locale: LandingLocale }) {
  const s = locale.features.mobile.stage;
  const { ref, step, playing, toggle } = useSteps<HTMLDivElement>(STEPS);
  const liveActive = step >= Step.Approved;
  const terminalActive = step === Step.Terminal;

  return (
    <div>
      <div
        ref={ref}
        aria-hidden="true"
        className="band-ink relative overflow-hidden rounded-xl border border-line-strong bg-page-raised px-3 py-5 text-ink shadow-window sm:rounded-[20px] sm:px-6 sm:py-8"
      >
        <div className="mx-auto w-full max-w-[356px] rounded-[2.25rem] border-[5px] border-line-strong bg-page px-3.5 pb-3 pt-2.5 shadow-window">
          {/* Status bar */}
          <div className="flex items-center justify-between px-1.5 text-[11px] font-semibold tabular-nums text-ink-soft">
            <span>9:41</span>
            <span className="h-4 w-16 rounded-full bg-black/90 ring-1 ring-line" />
            <span className="flex items-center gap-1.5 text-ink-soft">
              <Wifi className="h-3 w-3" />
              <span className="inline-flex h-2.5 w-5 items-center rounded-[3px] border border-ink-faint p-[1.5px]">
                <i className="block h-full w-3.5 rounded-[1px] bg-ink" />
              </span>
            </span>
          </div>

          {/* iOS Live Activity / Encrypted Push Pill */}
          <div className="mt-2.5">
            <div
              className={`flex items-center gap-2 rounded-2xl border px-3 py-2 transition-all duration-300 motion-reduce:transition-none ${
                liveActive
                  ? "border-status-success/40 bg-surface text-ink"
                  : "border-line bg-surface/60 text-ink-soft"
              }`}
            >
              <i
                className={`h-2 w-2 shrink-0 rounded-full ${
                  liveActive
                    ? `bg-status-success ${playing && step === Step.Approved ? "animate-pulse motion-reduce:animate-none" : ""}`
                    : "bg-amber-400"
                }`}
              />
              <span className="min-w-0 flex-1 truncate text-[12px] font-medium">
                {s.liveActivity}
              </span>
              <span className="inline-flex shrink-0 items-center gap-1 rounded-full border border-line-strong bg-page px-2 py-0.5 font-mono text-[10px] text-ink-faint">
                <Lock className="h-2.5 w-2.5" />
                E2E
              </span>
            </div>
          </div>

          {/* App header */}
          <div className="mt-3 flex items-center justify-between border-b border-line pb-2.5">
            <div className="min-w-0">
              <p className="truncate text-[13px] font-semibold text-ink">
                {step === Step.Inbox ? "Supervisor" : "MobileChatWorkspace"}
              </p>
              <p className="truncate font-mono text-[11px] text-ink-faint">
                Claude Code · website
              </p>
            </div>
            <span
              className={`inline-flex shrink-0 items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-[11px] font-medium transition-colors duration-200 motion-reduce:transition-none ${
                liveActive
                  ? "border-line bg-surface text-ink-soft"
                  : "border-amber-400/40 bg-amber-400/10 text-ink"
              }`}
            >
              {liveActive ? (
                <Check className="h-3 w-3 text-status-success" />
              ) : (
                <Bell className="h-3 w-3 text-amber-400" />
              )}
              {s.inboxBadge}
            </span>
          </div>

          {/* Screen body — fixed min-height to prevent layout shift across steps */}
          <div className="mt-3 flex min-h-[19rem] flex-col gap-3">
            {step === Step.Inbox && (
              <div key="inbox" className="scene-in flex flex-1 flex-col gap-2.5">
                <div className="rounded-xl border border-line-strong bg-bay-row p-3.5">
                  <div className="flex items-center justify-between gap-2">
                    <span className="inline-flex items-center gap-1.5 text-[11px] font-medium text-amber-300">
                      <i className="h-1.5 w-1.5 rounded-full bg-amber-400" />
                      {s.statusWaiting}
                    </span>
                    <span className="font-mono text-[10px] text-ink-faint">now</span>
                  </div>
                  <p className="mt-1.5 text-[14px] font-medium leading-snug text-ink">
                    {s.approvalQuestion}
                  </p>
                  <div className="mt-2.5 flex items-center justify-between text-[11px] text-ink-soft">
                    <span className="font-mono">Claude Code · website</span>
                    <ChevronRight className="h-3.5 w-3.5 text-ink-faint" />
                  </div>
                </div>

                <div className="rounded-xl border border-line bg-surface/60 p-3 opacity-80">
                  <div className="flex items-center justify-between gap-2 text-[11px] text-ink-faint">
                    <span className="font-mono">Codex · api</span>
                    <span className="font-mono">2m</span>
                  </div>
                  <p className="mt-1 truncate text-[13px] text-ink-soft">
                    Apply migration 014_sessions.sql?
                  </p>
                </div>
              </div>
            )}

            {step === Step.Approval && (
              <div key="approval" className="scene-in flex flex-1 flex-col gap-2.5">
                <p className="ml-auto max-w-[88%] rounded-2xl bg-bay-row px-3.5 py-2 text-[12.5px] leading-snug text-ink">
                  Add yearly pricing toggle and run tests.
                </p>
                <div className="rounded-xl border border-line-strong bg-surface p-3.5">
                  <p className="flex items-center gap-1.5 text-[11px] font-medium text-amber-300">
                    <Bell className="h-3 w-3" />
                    {s.statusWaiting}
                  </p>
                  <p className="mt-1.5 text-[14px] font-medium leading-snug text-ink">
                    {s.approvalQuestion}
                  </p>
                  <div className="mt-3.5 flex items-center gap-2">
                    <span className="relative inline-flex h-9 flex-1 items-center justify-center rounded-lg bg-bay-key px-3 text-[12.5px] font-semibold text-ink">
                      {s.approve}
                      <Pointer at={step === Step.Approval} pressed={false} from="translate(64px, 48px)" />
                    </span>
                    <span className="inline-flex h-9 flex-1 items-center justify-center rounded-lg border border-line-strong px-3 text-[12.5px] font-medium text-ink-soft">
                      {s.decline}
                    </span>
                  </div>
                </div>
              </div>
            )}

            {step === Step.Approved && (
              <div key="approved" className="scene-in flex flex-1 flex-col gap-2.5">
                <div className="rounded-xl border border-status-success/35 bg-surface p-3.5">
                  <p className="flex items-center gap-1.5 text-[11.5px] font-medium text-status-success">
                    <Check className="h-3.5 w-3.5" />
                    {s.statusApproved}
                  </p>
                  <p className="mt-1 text-[13.5px] font-medium text-ink">
                    {s.approvalQuestion}
                  </p>
                  <div className="mt-3 flex items-center gap-2">
                    <span className="inline-flex h-8 flex-1 items-center justify-center gap-1.5 rounded-lg border border-status-success/40 bg-status-success/15 px-3 text-[12px] font-semibold text-status-success">
                      <Check className="h-3.5 w-3.5" />
                      {s.approve}
                    </span>
                    <span className="inline-flex h-8 flex-1 items-center justify-center rounded-lg border border-line px-3 text-[12px] text-ink-faint opacity-50">
                      {s.decline}
                    </span>
                  </div>
                </div>

                <div className="rounded-xl border border-line bg-bay-row p-3">
                  <div className="flex items-center justify-between gap-2 text-[12px]">
                    <span className="flex items-center gap-2 text-ink">
                      <LoaderCircle className={`h-3.5 w-3.5 text-status-success ${playing ? "animate-spin motion-reduce:animate-none" : ""}`} />
                      <span className="truncate">{s.liveActivity}</span>
                    </span>
                    <span className="shrink-0 font-mono text-[11px] tabular-nums text-ink-soft">32 / 48</span>
                  </div>
                  <span className="mt-2.5 block h-1.5 overflow-hidden rounded-full bg-line-strong">
                    <i className="block h-full w-2/3 rounded-full bg-status-success" />
                  </span>
                </div>
              </div>
            )}

            {step === Step.Terminal && (
              <div key="terminal" className="scene-in flex flex-1 flex-col gap-2.5">
                <div className="rounded-xl border border-status-success/35 bg-surface px-3.5 py-2.5">
                  <div className="flex items-center justify-between gap-2">
                    <span className="flex items-center gap-1.5 text-[12px] font-medium text-status-success">
                      <Check className="h-3.5 w-3.5" />
                      {s.statusRunning}
                    </span>
                    <span className="rounded-md bg-status-success/15 px-2 py-0.5 text-[10.5px] font-medium text-status-success">
                      {s.approve}
                    </span>
                  </div>
                  <p className="mt-1 truncate text-[12px] text-ink-soft">
                    {s.approvalQuestion}
                  </p>
                </div>

                <div className="flex-1 rounded-xl border border-line-strong bg-page-raised p-3 font-mono text-[11.5px] leading-relaxed">
                  <div className="flex items-center justify-between border-b border-line pb-1.5 text-[10.5px] text-ink-faint">
                    <span className="flex items-center gap-1.5 text-ink-soft">
                      <SquareTerminal className="h-3 w-3" />
                      DOM · website
                    </span>
                    <span>{s.statusApproved}</span>
                  </div>
                  <div className="mt-2 space-y-1">
                    <p className="text-ink-soft">
                      <span className="text-status-success">$ </span>
                      bun test
                    </p>
                    <p className="text-status-success">✓ 48 pass, 0 fail [1.42s]</p>
                    <p className="text-ink-faint">relay · e2e synced</p>
                  </div>
                </div>
              </div>
            )}

            {/* Bottom Voice & DOM Terminal Toggle Bar */}
            <div className="mt-auto grid grid-cols-2 gap-1.5 rounded-xl border border-line bg-surface p-1">
              <span
                className={`inline-flex h-8 items-center justify-center gap-1.5 rounded-lg text-[12px] font-medium transition-colors duration-200 motion-reduce:transition-none ${
                  !terminalActive ? "bg-bay-row text-ink" : "text-ink-soft"
                }`}
              >
                <Mic className="h-3.5 w-3.5" />
                {s.voiceToggle}
              </span>
              <span
                className={`inline-flex h-8 items-center justify-center gap-1.5 rounded-lg text-[12px] font-medium transition-colors duration-200 motion-reduce:transition-none ${
                  terminalActive ? "bg-bay-key text-ink" : "text-ink-soft"
                }`}
              >
                <SquareTerminal className="h-3.5 w-3.5" />
                {s.terminalToggle}
              </span>
            </div>
          </div>

          {/* Home indicator */}
          <div className="mx-auto mt-3 h-1 w-24 rounded-full bg-line-strong" />
        </div>

        {/* Step dots */}
        <div className="mt-4 flex items-center justify-center gap-1.5">
          {STEPS.map((_, idx) => (
            <i
              key={idx}
              className={`block h-1.5 rounded-full transition-all duration-300 motion-reduce:transition-none ${
                idx === step ? "w-5 bg-ink" : "w-1.5 bg-line-strong"
              }`}
            />
          ))}
        </div>
      </div>

      <div className="mt-3 flex justify-end">
        <PlaybackButton playing={playing} labels={locale.scene} onToggle={toggle} />
      </div>
    </div>
  );
}
