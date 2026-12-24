import { useEffect, useState } from "react";
import { Eye } from "lucide-react";
import { PlatformIcon } from "@/components/ui/PlatformIcons";

const FRAME_MS = 900;

const REDUCED_MOTION_QUERY = "(prefers-reduced-motion: reduce)";

// Starts false so the hydrating render matches the server HTML; the effect corrects it before
// the first interval tick can fire, so a reduced-motion visitor never sees the loop advance.
function usePrefersReducedMotion() {
  const [reduced, setReduced] = useState(false);
  useEffect(() => {
    const query = window.matchMedia(REDUCED_MOTION_QUERY);
    setReduced(query.matches);
    const onChange = (event: MediaQueryListEvent) => setReduced(event.matches);
    query.addEventListener("change", onChange);
    return () => query.removeEventListener("change", onChange);
  }, []);
  return reduced;
}

/**
 * Steps through `length` frames. Under reduced motion there is no interval: the visual holds
 * `stillIndex`, which a progressive reveal sets to its last frame so nothing stays hidden.
 */
function useCycle(length: number, intervalMs = FRAME_MS, stillIndex = 0) {
  const reduced = usePrefersReducedMotion();
  const [index, setIndex] = useState(0);
  useEffect(() => {
    if (reduced) return;
    const timer = window.setInterval(() => setIndex((value) => (value + 1) % length), intervalMs);
    return () => window.clearInterval(timer);
  }, [length, intervalMs, reduced]);
  return reduced ? stillIndex : index;
}

/** The dark terminal-chrome frame: the only landing surface allowed product colour. */
export function TerminalFrame({ label, decorative = false, children }: { label: string; decorative?: boolean; children: React.ReactNode }) {
  return (
    <div className="overflow-hidden rounded-xl border border-line bg-[#0e0e10]" aria-hidden={decorative || undefined}>
      <div className="flex h-8 items-center gap-1.5 border-b border-white/10 px-3">
        <i className="h-2 w-2 rounded-full bg-white/25" />
        <i className="h-2 w-2 rounded-full bg-white/25" />
        <i className="h-2 w-2 rounded-full bg-white/25" />
        <span className="ml-1.5 font-mono text-[12px] text-white/65">{label}</span>
      </div>
      {children}
    </div>
  );
}

function Chrome({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <TerminalFrame label={label} decorative>
      {/* Fixed body height: a growing visual would reflow the whole page on every frame. */}
      <div className="h-[168px] overflow-hidden">{children}</div>
    </TerminalFrame>
  );
}

export function SupervisorVisual() {
  const step = useCycle(3, 1500);
  const frames = [
    {
      agent: "claude",
      line: "Step 2: run cargo test --workspace",
      kind: "lane" as const,
      badge: "Turn started · confirmed",
      footer: "lane active · Slack synced · Take over ready",
    },
    {
      agent: "codex",
      line: "Use pnpm or npm for workspace?",
      kind: "question" as const,
      badge: "Question routed to Inbox · waiting on you",
      footer: "routed to Inbox & Slack · never answers for you",
    },
    {
      agent: "claude",
      line: "git push --force origin main?",
      kind: "question" as const,
      badge: "Question routed to Inbox · waiting on you",
      footer: "held for your reply · Take over ready",
    },
  ];
  const current = frames[step];
  return (
    <Chrome label="supervisor">
      <div className="flex h-full flex-col justify-center gap-3 px-4 font-mono text-[13px]">
        <div className="truncate text-white/70">
          <span className="text-white/90">{current.agent}</span> {current.line}
        </div>
        <div
          className={`flex min-h-[28px] items-center gap-2 rounded-md px-2.5 text-[12px] transition-colors duration-300 ${
            current.kind === "lane"
              ? "bg-white/[0.12] text-white/90"
              : "bg-white/[0.06] text-white/80"
          }`}
        >
          <Eye className="h-3.5 w-3.5 shrink-0" />
          <span className={`min-w-0 truncate ${current.kind === "lane" ? "text-emerald-300/90" : "text-amber-300/90"}`}>
            {current.badge}
          </span>
        </div>
        <div className="truncate text-[12px] text-white/65">{current.footer}</div>
      </div>
    </Chrome>
  );
}

export function GhosttyVisual() {
  const frame = useCycle(3, FRAME_MS, 2);
  const rows = [
    "$ ferryx --version",
    "terminal: libghostty-vt",
    "renderer: wgpu / Metal",
  ];
  return (
    <Chrome label="ghostty">
      <div className="flex h-full flex-col justify-center gap-2 px-4 font-mono text-[13px] leading-[1.6]">
        {rows.map((row, index) => (
          <div
            key={row}
            className={`${row.startsWith("$") ? "text-white/85" : "text-emerald-300/80"} ${index <= frame ? "opacity-100" : "opacity-0"} transition-opacity duration-300`}
          >
            {row}
          </div>
        ))}
      </div>
    </Chrome>
  );
}

export function AgentsVisual() {
  const active = useCycle(3, 1100);
  const agents = [
    { name: "claude", task: "refactor ipc layer" },
    { name: "codex", task: "add regression test" },
    { name: "agy", task: "update docs" },
  ];
  return (
    <Chrome label="agents">
      <div className="flex h-full flex-col justify-center gap-3 px-4">
        {agents.map((agent, index) => (
          <div key={agent.name} className="flex items-center gap-3 font-mono text-[13px]">
            <span
              className={`h-2 w-2 shrink-0 rounded-full ${index === active ? "bg-emerald-400" : "bg-white/20"}`}
            />
            <span className="w-16 shrink-0 text-white/80">{agent.name}</span>
            <span className="truncate text-white/65">{agent.task}</span>
          </div>
        ))}
      </div>
    </Chrome>
  );
}

function Pane({ title, active = false, children }: { title: string; active?: boolean; children: React.ReactNode }) {
  return (
    <div
      className={`flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden rounded-md border ${active ? "border-white/20 bg-white/[0.06]" : "border-white/10 bg-white/[0.03]"}`}
    >
      <div className="truncate border-b border-white/10 px-2 py-0.5 text-[12px] text-white/60">{title}</div>
      <div className="flex flex-col gap-0.5 px-2 py-1 text-[12px] leading-[1.35]">{children}</div>
    </div>
  );
}

// Static: one agent pane beside a column split in two, so both split directions show at once.
// The agent pane reads as tool calls with their result; the bottom-right pane is the change
// summary of what that agent touched.
export function SplitVisual() {
  const changes = [
    { mark: "M", file: "ipc/stream.rs", added: 12, removed: 3 },
    { mark: "A", file: "tests/frame.rs", added: 48, removed: 0 },
  ];
  return (
    <Chrome label="split panes">
      <div className="flex h-full gap-1.5 p-2.5 font-mono">
        <Pane title="claude · feat/ipc" active>
          <div className="flex items-center gap-1.5">
            <span className="shrink-0 text-emerald-300/80">✓</span>
            <span className="shrink-0 text-white/85">Edit</span>
            <span className="min-w-0 truncate text-white/60">ipc/stream.rs</span>
          </div>
          <div className="truncate pl-4 text-white/60">+12 −3 · 1 hunk</div>
          <div className="flex items-center gap-1.5">
            <span className="shrink-0 text-emerald-300/80">✓</span>
            <span className="shrink-0 text-white/85">Bash</span>
            <span className="min-w-0 truncate text-white/60">cargo test ipc</span>
          </div>
          <div className="truncate pl-4 text-white/60">14 passed · 0.8s</div>
          <div className="flex items-center gap-1.5">
            <span className="shrink-0 text-white/60">·</span>
            <span className="min-w-0 truncate text-white/60">writing summary</span>
          </div>
        </Pane>
        <div className="flex min-w-0 flex-1 flex-col gap-1.5">
          <Pane title="zsh · ~/ferryx">
            <div className="truncate text-white/85">$ git status -s</div>
            <div className="truncate text-white/55"> M src/ipc/stream.rs</div>
          </Pane>
          <Pane title="changes · 2 files">
            {changes.map((change) => (
              <div key={change.file} className="flex items-center gap-1.5">
                <span className="shrink-0 text-white/60">{change.mark}</span>
                <span className="min-w-0 flex-1 truncate text-white/70">{change.file}</span>
                <span className="shrink-0 text-emerald-300/80">+{change.added}</span>
                {change.removed > 0 && <span className="shrink-0 text-white/60">−{change.removed}</span>}
              </div>
            ))}
          </Pane>
        </div>
      </div>
    </Chrome>
  );
}

export function MobileVisual() {
  const step = useCycle(2, 1500);
  return (
    <Chrome label="pairing">
      <div className="flex h-full items-center justify-center gap-6 px-4">
        <div className="grid grid-cols-4 gap-1">
          {Array.from({ length: 16 }).map((_, cell) => (
            <i
              key={cell}
              className={`h-3 w-3 rounded-[2px] ${(cell * 7 + step * 3) % 3 === 0 ? "bg-white/70" : "bg-white/15"}`}
            />
          ))}
        </div>
        <div className="font-mono text-[13px] text-white/60">
          <div className="text-[18px] text-white/85">4F2A-91</div>
          <div className="mt-1 text-[12px]">{step === 0 ? "waiting…" : "paired"}</div>
        </div>
      </div>
    </Chrome>
  );
}

export function ZeroElectronVisual() {
  const platforms = ["macos", "windows", "linux"] as const;
  const active = useCycle(platforms.length, 1200);
  return (
    <Chrome label="native builds">
      <div className="flex h-full items-center justify-center gap-10">
        {platforms.map((platform, index) => (
          <PlatformIcon
            key={platform}
            platform={platform}
            className={`h-10 w-10 transition-opacity duration-500 ${index === active ? "text-white/90" : "text-white/25"}`}
          />
        ))}
      </div>
    </Chrome>
  );
}

export function PersistenceVisual() {
  const step = useCycle(3, 1000, 2);
  const stages = ["snapshot", "daemon alive", "reattached"];
  return (
    <Chrome label="persistence">
      <div className="flex h-full flex-col justify-center gap-3 px-4 font-mono text-[13px]">
        {stages.map((stage, index) => (
          <div key={stage} className="flex items-center gap-3">
            <span className={index <= step ? "text-emerald-300/80" : "text-white/60"}>
              {index <= step ? "✓" : "·"}
            </span>
            <span className={index <= step ? "text-white/75" : "text-white/60"}>{stage}</span>
          </div>
        ))}
      </div>
    </Chrome>
  );
}
