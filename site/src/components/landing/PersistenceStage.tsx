import { useEffect, useRef, useState } from "react";
import { Check, LoaderCircle } from "lucide-react";
import type { LandingLocale } from "@/lib/locale";

const TESTS = 48;
const TICK_MS = 170;
/** The scene quits and reopens Ferryx by itself until the visitor takes over with the button. */
const QUIT_AT = 13;
const HOLD_DONE_MS = 4200;

/**
 * Two layers, because that is the point: the screen, where Ferryx can be open or gone, and the
 * agent's task under it, which advances either way.
 */
export function PersistenceStage({ basePath, locale }: { readonly basePath: string; readonly locale: LandingLocale }) {
  const t = locale.features.persistence;
  const root = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(true);
  const [passed, setPassed] = useState(TESTS);
  const [playing, setPlaying] = useState(false);
  const [manual, setManual] = useState(false);
  const done = passed === TESTS;

  useEffect(() => {
    if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) return;
    setPassed(0);
    const observer = new IntersectionObserver(([entry]) => setPlaying(entry!.isIntersecting), { threshold: 0.3 });
    observer.observe(root.current!);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    if (!playing) return;
    if (!done) {
      const timer = window.setTimeout(() => {
        setPassed(passed + 1);
        if (!manual && passed + 1 === QUIT_AT) setOpen(false);
      }, TICK_MS);
      return () => window.clearTimeout(timer);
    }
    if (manual) return;
    const timer = window.setTimeout(() => {
      if (open) setPassed(0);
      else setOpen(true);
    }, open ? HOLD_DONE_MS : 1100);
    return () => window.clearTimeout(timer);
  }, [playing, passed, done, manual, open]);

  const toggle = () => {
    setManual(true);
    if (open && done) setPassed(0);
    setPlaying(true);
    setOpen(!open);
  };
  const progress = (
    <span className="block h-2 overflow-hidden rounded-full bg-line-strong"><i className="block h-full origin-left rounded-full bg-status-success transition-transform duration-150 ease-linear" style={{ transform: `scaleX(${passed / TESTS})` }} /></span>
  );

  return (
    <div ref={root}>
      <div aria-hidden="true" className="relative h-[25rem] overflow-hidden rounded-t-xl border border-line-strong sm:h-[29rem] sm:rounded-t-[20px]">
        <img src={`${basePath}plates/coast.webp`} alt="" width={2400} height={1350} loading="lazy" className="absolute inset-0 h-full w-full object-cover" />
        <div className="scene-window absolute inset-x-4 bottom-[4.75rem] top-4 flex flex-col overflow-hidden rounded-xl border border-line-strong bg-page shadow-window sm:inset-x-[12%] sm:top-6" data-open={open}>
          <div className="flex h-10 shrink-0 items-center gap-2 border-b border-line px-4 text-[13px] text-ink-soft">
            <i className="h-3 w-3 rounded-full bg-[#ff5f57]" /><i className="h-3 w-3 rounded-full bg-[#febc2e]" /><i className="h-3 w-3 rounded-full bg-[#28c840]" />
            <span className="ml-2">Claude Code</span>
          </div>
          <div className="flex flex-1 flex-col gap-4 p-4 text-[15px] leading-relaxed text-ink sm:p-6">
            <p className="ml-auto max-w-[85%] rounded-2xl bg-bay-row px-4 py-2.5">{t.ask}</p>
            {done
              ? <p key="done" className="scene-in flex items-start gap-2.5"><Check className="mt-1 h-4 w-4 shrink-0 text-status-success" />{t.result}</p>
              : <p className="flex items-center gap-2.5 text-ink-soft"><LoaderCircle className="h-4 w-4 animate-spin" />{t.running} {passed} / {TESTS}</p>}
          </div>
        </div>
        <div className="absolute bottom-3 left-1/2 flex -translate-x-1/2 items-end gap-2 rounded-2xl bg-white/30 p-2">
          <i className="h-9 w-9 rounded-[10px] bg-[#1e8df2]" /><i className="h-9 w-9 rounded-[10px] bg-[#f4f1ec]" />
          <span className="relative"><img src={`${basePath}ferryx-icon-64.webp`} alt="" width={36} height={36} loading="lazy" className="h-9 w-9 rounded-[10px]" /><i className={`absolute -bottom-1.5 left-1/2 h-1 w-1 -translate-x-1/2 rounded-full bg-white transition-opacity duration-300 ${open ? "" : "opacity-0"}`} /></span>
          <i className="h-9 w-9 rounded-[10px] bg-[#34c26b]" /><i className="h-9 w-9 rounded-[10px] bg-[#8c8793]" />
        </div>
      </div>
      <div className="flex flex-col gap-5 rounded-b-xl border border-t-0 border-line-strong bg-surface p-4 sm:flex-row sm:items-center sm:gap-8 sm:rounded-b-[20px] sm:p-6">
        <div aria-hidden="true" className="min-w-0 flex-1 text-[15px]">
          <p className="mb-3 flex justify-between gap-4 text-ink"><span className="font-medium">{done ? t.finished : open ? t.working : t.workingClosed}</span><span className="shrink-0 tabular-nums text-ink-soft">{passed} / {TESTS}</span></p>
          {progress}
        </div>
        <button type="button" onClick={toggle} className="keycap inline-flex h-12 min-w-[10rem] items-center justify-center rounded-xl bg-bay-key px-5 text-[15px] font-medium text-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-focus">
          {open ? t.close : t.reopen}
        </button>
      </div>
    </div>
  );
}
