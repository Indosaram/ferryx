import { ArrowLeft, ArrowRight, ArrowUp, Check, FileText, Globe, LoaderCircle, Mail, MessageSquare, Monitor, Plus, RotateCw, SquareTerminal, type LucideIcon } from "lucide-react";
import { useEffect, useState } from "react";
import { PlaybackButton } from "@/components/landing/PlaybackButton";
import { Pointer } from "@/components/landing/Pointer";
import type { LandingLocale } from "@/lib/locale";
import { useSteps } from "@/lib/useSteps";

const PROMPT = "Add a monthly / yearly toggle to the pricing page.";
const TYPE_MS = 34;
// One task from request to result. Each step holds long enough to be read before the next pane moves.
const Step = { Type: 0, Sent: 1, Edited: 2, PointBrowser: 3, ClickBrowser: 4, PointRemote: 5, ClickRemote: 6, Mail: 7, Ask: 8, Yes: 9, Done: 10 } as const;
const STEPS = [PROMPT.length * TYPE_MS + 700, 1300, 1700, 1000, 1700, 1000, 1700, 2200, 1900, 1900, 4500];

function Typed({ text, playing }: { text: string; playing: boolean }) {
  const [length, setLength] = useState(0);
  useEffect(() => {
    if (!playing || length === text.length) return;
    const timer = window.setTimeout(() => setLength(length + 1), TYPE_MS);
    return () => window.clearTimeout(timer);
  }, [playing, length, text]);
  return <span className="text-ink">{text.slice(0, length)}<i className="ml-px inline-block h-[1.1em] w-0.5 bg-ink align-text-bottom" /></span>;
}

function Pane({ icon: Icon, title, active, className = "", action, children }: { icon: LucideIcon; title: string; active: boolean; className?: string; action?: React.ReactNode; children: React.ReactNode }) {
  return (
    <div className={`flex min-w-0 flex-col bg-page ${className}`}>
      <div className={`flex h-10 shrink-0 items-center gap-2.5 border-b border-line px-4 text-[13px] font-medium transition-colors duration-300 ${active ? "bg-bay-row text-ink" : "text-ink-soft"}`}>
        <Icon className="h-4 w-4 shrink-0" />
        <span className="truncate">{title}</span>
        {action}
      </div>
      <div className="relative min-h-0 flex-1 overflow-hidden">{children}</div>
    </div>
  );
}

const PLANS = [["Starter", "$0", "$0"], ["Pro", "$10", "$96"], ["Team", "$25", "$240"]] as const;

/** The page the agent is building; shown in the browser pane and again on the remote machine. */
function PricingPage({ compact = false, toggle, yearly, pointer }: { compact?: boolean; toggle: boolean; yearly: boolean; pointer: "away" | "on" | "press" }) {
  return (
    <div className={`h-full bg-white text-[#18181b] ${compact ? "px-3 py-3" : "px-5 py-6 sm:px-8"}`}>
      <p className={`text-center font-semibold tracking-[-0.03em] ${compact ? "text-[13px]" : "text-[22px]"}`}>Simple pricing</p>
      <div className={compact ? "mt-2 h-[22px]" : "mt-4 h-9"}>
        {toggle && (
          <div className={`scene-in relative mx-auto grid w-fit grid-cols-2 rounded-full bg-[#f1f1f3] p-1 text-center font-medium ${compact ? "text-[9px]" : "text-[13px]"}`}>
            <i className="absolute inset-y-1 left-1 w-[calc(50%-4px)] rounded-full bg-[#2563eb] transition-transform duration-300 ease-out" style={{ transform: yearly ? "translateX(100%)" : "none" }} />
            <span className={`relative px-3 py-1 transition-colors duration-300 ${yearly ? "text-[#52525b]" : "text-white"}`}>Monthly</span>
            <span className={`relative px-3 py-1 transition-colors duration-300 ${yearly ? "text-white" : "text-[#52525b]"}`}>Yearly<Pointer at={pointer !== "away"} pressed={pointer === "press"} from="translate(120px, 80px)" /></span>
          </div>
        )}
      </div>
      <div className={`grid grid-cols-3 ${compact ? "mt-2.5 gap-1.5" : "mt-5 gap-3"}`}>
        {PLANS.map(([name, monthly, annual]) => (
          <div key={name} className={`rounded-lg border ${name === "Pro" ? "border-[#2563eb]" : "border-[#e4e4e7]"} ${compact ? "p-2" : "p-4"}`}>
            <p className={compact ? "text-[9px]" : "text-[13px] text-[#52525b]"}>{name}</p>
            <p key={String(yearly)} className={`scene-in font-semibold tracking-[-0.03em] ${compact ? "text-[14px]" : "mt-1 text-[24px]"}`}>{yearly ? annual : monthly}</p>
            {!compact && <p className="text-[12px] text-[#52525b]">{yearly ? "per year" : "per month"}</p>}
          </div>
        ))}
      </div>
    </div>
  );
}

const INBOX = [
  { from: "Mina Park", subject: "Re: Pricing page", text: "Looks great. Can we ship it today?", time: "10:24", unread: true },
  { from: "GitHub", subject: "Review requested", text: "Add yearly pricing toggle", time: "10:21", unread: true },
  { from: "Stripe", subject: "Your payout is on the way", text: "Expected December 28", time: "9:02", unread: false },
];

/** One Ferryx window with every pane on the same task. Redrawn from the app's split panes. */
export function WorkbenchStage({ locale }: { readonly locale: LandingLocale }) {
  const labels = locale.features.workbench.panes;
  const { ref, step, playing, toggle } = useSteps<HTMLDivElement>(STEPS);
  return (
    <div>
      <div ref={ref} aria-hidden="true" className="band-ink overflow-hidden rounded-xl border border-line-strong bg-page text-ink shadow-window sm:rounded-[20px]">
        <div className="flex h-11 items-center gap-2 border-b border-line px-4">
          <i className="h-3 w-3 rounded-full bg-[#ff5f57]" />
          <i className="h-3 w-3 rounded-full bg-[#febc2e]" />
          <i className="h-3 w-3 rounded-full bg-[#28c840]" />
          <span className="ml-3 truncate text-[13px] text-ink-faint">Ferryx</span>
        </div>
        <div className="grid gap-px bg-line-strong md:grid-cols-2 lg:grid-cols-[5fr_4fr_4fr] lg:grid-rows-[22rem_19rem]">
          <Pane
            icon={MessageSquare}
            title={labels.chat}
            active={step <= Step.Edited || step >= Step.Ask}
            className="md:col-span-2 lg:col-span-1 lg:row-span-2"
            action={<span className="ml-auto flex shrink-0 items-center gap-1.5 rounded-md bg-surface px-2 py-1 text-[12px]"><SquareTerminal className="h-3.5 w-3.5" />{labels.terminal}</span>}
          >
            <div className="flex h-[34rem] flex-col gap-4 p-4 text-[15px] leading-relaxed sm:p-5 lg:h-full">
              {step >= Step.Sent && <p className="scene-in ml-auto max-w-[85%] rounded-2xl bg-bay-row px-4 py-2.5">{PROMPT}</p>}
              {step === Step.Sent && <p className="scene-in flex items-center gap-2.5 text-ink-soft"><LoaderCircle className={`h-4 w-4 ${playing ? "animate-spin" : ""}`} />Working</p>}
              {step >= Step.Edited && (
                <>
                  <p className="scene-in text-ink-soft">I added the toggle and the yearly prices. Checking the page in the browser now.</p>
                  <ul className="space-y-1.5 text-[13px] text-ink-faint">
                    <li className="scene-in flex items-center gap-2"><FileText className="h-3.5 w-3.5" />Edited Pricing.tsx</li>
                    {step >= Step.PointBrowser && <li className="scene-in flex items-center gap-2"><Globe className="h-3.5 w-3.5" />Opened localhost:3000/pricing</li>}
                    {step >= Step.ClickBrowser && <li className="scene-in flex items-center gap-2"><Check className="h-3.5 w-3.5 text-status-success" />Yearly shows the right prices</li>}
                  </ul>
                </>
              )}
              {(step === Step.Ask || step === Step.Yes) && (
                <div className="scene-in rounded-xl border border-line-strong bg-surface p-4">
                  <p className="font-medium">Run the tests?</p>
                  <p className={`relative mt-3 rounded-lg bg-ink px-3 py-2 text-[14px] font-medium text-page transition-opacity duration-150 ${step === Step.Yes ? "opacity-70" : ""}`}>Yes<Pointer at={step === Step.Yes} pressed={step === Step.Yes} from="translate(90px, 120px)" /></p>
                  <p className="mt-1.5 rounded-lg border border-line-strong px-3 py-2 text-[14px] text-ink-soft">No, tell Claude what to do</p>
                </div>
              )}
              {step === Step.Done && <p className="scene-in flex items-start gap-2.5"><Check className="mt-1 h-4 w-4 shrink-0 text-status-success" />All 48 tests pass. The pricing page is ready to ship.</p>}
              <div className="mt-auto flex min-h-[3.25rem] items-center gap-3 rounded-2xl border border-line-strong px-3 py-2.5 text-[14px] leading-snug text-ink-faint">
                <Plus className="h-4 w-4 shrink-0" />{step === Step.Type ? <Typed text={PROMPT} playing={playing} /> : "Message Claude Code"}
                <span className="ml-auto grid h-7 w-7 shrink-0 place-items-center rounded-full bg-ink text-page"><ArrowUp className="h-4 w-4" /></span>
              </div>
            </div>
          </Pane>
          <Pane icon={Globe} title={labels.browser} active={step === Step.PointBrowser || step === Step.ClickBrowser} className="md:col-span-2">
            <div className="flex h-full flex-col">
              <div className="flex items-center gap-3 px-3 py-2 text-ink-faint">
                <ArrowLeft className="h-4 w-4" /><ArrowRight className="h-4 w-4" /><RotateCw className="h-3.5 w-3.5" />
                <span className="flex-1 truncate rounded-full bg-surface px-3 py-1.5 text-[12px] text-ink-soft">localhost:3000/pricing</span>
              </div>
              <div className="min-h-0 flex-1"><PricingPage toggle={step >= Step.Edited} yearly={step >= Step.ClickBrowser} pointer={step === Step.PointBrowser ? "on" : step === Step.ClickBrowser ? "press" : "away"} /></div>
            </div>
          </Pane>
          <Pane icon={Monitor} title={`${labels.desktop}: Windows PC`} active={step === Step.PointRemote || step === Step.ClickRemote}>
            <div className="relative h-full min-h-[15rem] bg-[#0b4a9e]">
              <div className="absolute inset-x-[7%] top-[8%] overflow-hidden rounded-md shadow-window">
                <div className="flex h-6 items-center bg-[#dfe6ee] px-2 text-[10px] text-[#18181b]">Pricing<span className="ml-auto tracking-[0.35em]">&#8211;&#9633;&#215;</span></div>
                <PricingPage compact toggle={step >= Step.Edited} yearly={step >= Step.ClickRemote} pointer={step === Step.PointRemote ? "on" : step === Step.ClickRemote ? "press" : "away"} />
              </div>
              <div className="absolute inset-x-0 bottom-0 flex h-8 items-center justify-center gap-2.5 bg-[#e8eef5]">
                <span className="grid grid-cols-2 gap-[1.5px]">{[0, 1, 2, 3].map((n) => <i key={n} className="h-[7px] w-[7px] bg-[#0078d4]" />)}</span>
                <i className="h-4 w-4 rounded bg-[#f3b73e]" /><i className="h-4 w-4 rounded-full bg-[#1a9bd7]" />
              </div>
            </div>
          </Pane>
          <Pane icon={Mail} title={labels.mail} active={step === Step.Mail}>
            <ul className="divide-y divide-line">
              {INBOX.filter((mail) => mail.from !== "Mina Park" || step >= Step.Mail).map((mail) => (
                <li key={mail.from} className="scene-in px-4 py-3 text-[13px]">
                  <p className={`flex items-center gap-2 ${mail.unread ? "font-semibold text-ink" : "text-ink-soft"}`}>
                    {mail.unread && <i className="h-2 w-2 rounded-full bg-[#3b82f6]" />}{mail.from}
                    <span className="ml-auto text-[12px] font-normal text-ink-faint">{mail.time}</span>
                  </p>
                  <p className={`mt-0.5 truncate ${mail.unread ? "text-ink" : "text-ink-soft"}`}>{mail.subject}</p>
                  <p className="truncate text-ink-faint">{mail.text}</p>
                </li>
              ))}
            </ul>
          </Pane>
        </div>
      </div>
      <div className="mt-3 flex justify-end"><PlaybackButton playing={playing} labels={locale.scene} onToggle={toggle} /></div>
    </div>
  );
}
