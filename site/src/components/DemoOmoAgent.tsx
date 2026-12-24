import { useEffect, useRef, useState } from "react";

const MODEL = "claude-opus-4-6";
const TICK_MS = 40;
const CHARS_PER_TICK = 2;
const HOLD_TICKS = 65;

type Segment = {
  readonly kind: "prompt" | "reasoning" | "tool" | "pass" | "text";
  readonly text: string;
};

const SCRIPT: readonly Segment[] = [
  { kind: "prompt", text: "verify headless PTY replay and active worktree status" },
  { kind: "reasoning", text: "Checking 4 isolated worktrees over daemon UDS..." },
  { kind: "tool", text: "Read  src-tauri/src/daemon/replay.rs" },
  { kind: "tool", text: "Bash  cargo test --workspace daemon::replay" },
  { kind: "pass", text: "✓ 48 passed; 0 failed — 512 KiB ring buffer replay verified" },
  { kind: "text", text: "feat/supervisor-fleet (omo) working · fix/native-ime-preedit (codex) waiting" },
  { kind: "text", text: "Sessions live in the headless daemon — safe to close or switch hosts." },
];

const TOTAL_CHARS = SCRIPT.reduce((sum, segment) => sum + segment.text.length, 0);

function usePlayback() {
  const [revealed, setRevealed] = useState(0);
  useEffect(() => {
    let holding = 0;
    const timer = window.setInterval(() => {
      setRevealed((current) => {
        if (current < TOTAL_CHARS) return Math.min(TOTAL_CHARS, current + CHARS_PER_TICK);
        holding += 1;
        if (holding <= HOLD_TICKS) return current;
        holding = 0;
        return 0;
      });
    }, TICK_MS);
    return () => window.clearInterval(timer);
  }, []);
  return revealed;
}

function segmentSlices(revealed: number) {
  let consumed = 0;
  return SCRIPT.map((segment) => {
    const start = consumed;
    consumed += segment.text.length;
    const shown = Math.max(0, Math.min(segment.text.length, revealed - start));
    return { segment, shown, streaming: revealed > start && revealed < consumed };
  });
}

function SegmentLine({ segment, shown }: { segment: Segment; shown: number }) {
  const text = segment.text.slice(0, shown);
  if (segment.kind === "prompt") {
    return (
      <div className="flex gap-2">
        <span className="shrink-0 text-emerald-400">❯</span>
        <span className="text-zinc-100">{text}</span>
      </div>
    );
  }
  if (segment.kind === "reasoning") {
    return <div className="text-zinc-400 italic">{text}</div>;
  }
  if (segment.kind === "tool") {
    return (
      <div className="flex gap-2">
        <span className="shrink-0 text-sky-400/80">⏺</span>
        <span className="text-zinc-400">{text}</span>
      </div>
    );
  }
  if (segment.kind === "pass") {
    return <div className="text-emerald-400">{text}</div>;
  }
  return <div className="text-zinc-300">{text}</div>;
}

export function DemoOmoAgent() {
  const revealed = usePlayback();
  const transcriptRef = useRef<HTMLDivElement>(null);
  const slices = segmentSlices(revealed);
  const streaming = revealed > 0 && revealed < TOTAL_CHARS;
  const tokens = Math.round(revealed * 0.31);

  useEffect(() => {
    const node = transcriptRef.current;
    if (node) node.scrollTop = node.scrollHeight;
  }, [revealed]);

  return (
    <div className="absolute inset-0 flex flex-col bg-terminal font-mono text-[12px] leading-[1.55] text-zinc-200">
      <div ref={transcriptRef} className="min-h-0 flex-1 space-y-1 overflow-hidden px-3 py-2">
        <div className="flex items-center justify-between gap-2 text-zinc-400">
          <span className="truncate">ferryx daemon • libghostty + wgpu</span>
          <span className="shrink-0 text-emerald-400/90">4 worktrees</span>
        </div>
        <div className="flex items-center gap-2 pb-1 pt-0.5 text-zinc-400">
          <span className="shrink-0 rounded bg-white/10 px-1.5 py-0.5 text-zinc-100">Claude Code</span>
          <span className="truncate text-zinc-400">worktree: main (6794d53)</span>
        </div>
        {slices.map(({ segment, shown }, index) =>
          shown > 0 ? <SegmentLine key={index} segment={segment} shown={shown} /> : null,
        )}
        {streaming ? (
          <span className="inline-block h-[13px] w-[6px] animate-pulse bg-zinc-300/80 align-middle" />
        ) : null}
      </div>

      <div className="shrink-0 px-3 pb-2">
        <div className="border-t border-border" />
        <div className="flex items-center gap-2 py-1.5">
          <span className="text-emerald-400">❯</span>
          {streaming ? (
            <span className="text-zinc-400">esc to interrupt</span>
          ) : (
            <span className="inline-block h-[14px] w-[7px] animate-pulse bg-zinc-400/80" />
          )}
        </div>
        <div className="border-t border-border" />
        <div className="flex items-center justify-between pt-1.5 text-[12px] text-zinc-400">
          <span>
            ~/code/ferryx • {tokens}/200K ({((tokens / 200000) * 100).toFixed(1)}%)
          </span>
          <span className="truncate pl-2">{MODEL}</span>
        </div>
        <div className="pt-0.5 text-[12px] text-zinc-400">daemon: connected • replay seq #4821</div>
      </div>
    </div>
  );
}
