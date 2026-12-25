import type { LandingLocale } from "@/lib/locale";
import { TerminalFrame } from "@/components/FeatureVisuals";

/** The PTY result of a release-build daemon (site/src/data/reliability/throughput.json `pty`). */
export interface PtyThroughput {
  version: string;
  date: string;
  medianMiBps: number;
  p5MiBps: number;
  p95MiBps: number;
  runs: number;
  payloadBytes: number;
}

const mibps = (value: number) => value.toFixed(1);

// One range bar on a zero-based axis: a bar that starts at p5 instead of 0 would exaggerate
// a 2 MiB/s spread. Labels are HTML so they keep their size when the SVG stretches.
function ThroughputFigure({ data, locale }: { data: PtyThroughput; locale: LandingLocale }) {
  const t = locale.benchmarks;
  const axisMax = Math.ceil((data.p95MiBps * 1.25) / 5) * 5;
  const pct = (value: number) => `${(value / axisMax) * 100}%`;
  const summary = `${t.throughputTitle}: ${t.median} ${mibps(data.medianMiBps)} MiB/s, p5 ${mibps(data.p5MiBps)} MiB/s, p95 ${mibps(data.p95MiBps)} MiB/s, ${data.runs} ${t.runs}`;
  return (
    <figure className="mt-8 rounded-3xl border border-line bg-surface p-6 shadow-card">
      <figcaption className="mb-5">
        <h3 className="text-[17px] font-medium tracking-[-0.015em] text-ink">{t.throughputTitle}</h3>
        <p className="mt-1 text-[13px] text-ink-soft">{t.throughputDescription}</p>
        <p className="mt-1 font-mono text-[12px] text-ink-faint">
          {t.releaseBuild} {data.version} · {t.measured} {data.date.slice(0, 10)} · {data.runs} {t.runs} ·{" "}
          {Math.round(data.payloadBytes / (1024 * 1024))} MiB {t.perRun}
        </p>
      </figcaption>
      <TerminalFrame label="pty throughput">
        <div role="img" aria-label={summary} className="px-5 pb-4 pt-3 font-mono">
          <div className="relative h-5 text-[12px] text-white/85">
            <span className="absolute -translate-x-1/2 whitespace-nowrap" style={{ left: pct(data.medianMiBps) }}>
              {t.median} {mibps(data.medianMiBps)}
            </span>
          </div>
          <svg className="block h-6 w-full overflow-visible" aria-hidden="true">
            <line x1="0" x2="100%" y1="12" y2="12" className="stroke-white/15" />
            {[0, axisMax / 2, axisMax].map((tick) => (
              <line key={tick} x1={pct(tick)} x2={pct(tick)} y1="8" y2="16" className="stroke-white/25" />
            ))}
            <rect
              x={pct(data.p5MiBps)}
              width={pct(data.p95MiBps - data.p5MiBps)}
              y="7"
              height="10"
              rx="5"
              className="fill-emerald-300/30"
            />
            <circle cx={pct(data.medianMiBps)} cy="12" r="5" className="fill-emerald-300" />
          </svg>
          <div className="relative mt-1 h-4 text-[12px] text-white/65">
            <span className="absolute left-0">0</span>
            <span className="absolute -translate-x-1/2" style={{ left: pct(axisMax / 2) }}>
              {axisMax / 2}
            </span>
            <span className="absolute right-0">{axisMax} MiB/s</span>
          </div>
          <div className="mt-2 text-[12px] text-white/65">
            p5–p95 {mibps(data.p5MiBps)}–{mibps(data.p95MiBps)} MiB/s
          </div>
        </div>
      </TerminalFrame>
    </figure>
  );
}

export function Benchmarks({ locale, throughput }: { locale: LandingLocale; throughput: PtyThroughput | null }) {
  const comparisonRows = locale.code === 'zh-cn' ? [
    { component: "终端解析器", implementation: "libghostty-vt", evidence: "crates/ferryx-native-vt/src/sys/ffi.rs" },
    { component: "桌面渲染器", implementation: "WGPU 原生子表面", evidence: "src-tauri/src/native_terminal/renderer/" },
    { component: "PTY 生命周期", implementation: "无头 Rust 守护进程与顺序回放", evidence: "src-tauri/src/daemon/ · crates/ferryx-terminal/src/output_hub.rs" },
    { component: "嵌入式浏览器", implementation: "原生 WebView 分屏标签", evidence: "ui/src/components/BrowserPane.tsx" },
    { component: "移动终端", implementation: "无需依赖的 DOM 网格", evidence: "ui/src/remote/RemoteTerminal.tsx" },
    { component: "智能体监控", implementation: "基于清单的状态检测", evidence: "crates/ferryx-agent-detect/src/" },
  ] : [
    { component: "Terminal parser", implementation: "libghostty-vt", evidence: "crates/ferryx-native-vt/src/sys/ffi.rs" },
    { component: "Desktop renderer", implementation: "WGPU native child surfaces", evidence: "src-tauri/src/native_terminal/renderer/" },
    { component: "PTY lifecycle", implementation: "Headless Rust daemon with sequenced replay", evidence: "src-tauri/src/daemon/ · crates/ferryx-terminal/src/output_hub.rs" },
    { component: "Embedded browser", implementation: "Native WebView split-tabs", evidence: "ui/src/components/BrowserPane.tsx" },
    { component: "Mobile terminal", implementation: "Dependency-free DOM grid", evidence: "ui/src/remote/RemoteTerminal.tsx" },
    { component: "Agent supervision", implementation: "Manifest-driven status detection", evidence: "crates/ferryx-agent-detect/src/" },
  ];

  return (
    <section id="architecture" className="py-24 sm:py-28 border-t border-line bg-page-raised relative">
      <div className="mx-auto max-w-6xl px-4 sm:px-6">
        <div className="text-center max-w-2xl mx-auto mb-16">
          <h2 className="text-[clamp(2rem,4vw,3rem)] font-medium tracking-[-0.035em] leading-[1.05] text-ink text-balance">
            {locale.benchmarks.title}
          </h2>
          <p className="mt-4 text-[15px] leading-relaxed text-ink-soft">
            {locale.benchmarks.description}
          </p>
        </div>

        <div className="rounded-3xl border border-line bg-surface overflow-hidden shadow-card">
          <div className="p-6 border-b border-line bg-page-raised">
            <h3 className="text-[17px] font-medium tracking-[-0.015em] text-ink">{locale.benchmarks.inventory}</h3>
            <p className="text-[13px] text-ink-faint mt-1">{locale.benchmarks.source}</p>
          </div>
          <div className="overflow-x-auto">
            <table className="w-full text-left">
              <thead className="border-b border-line bg-page-raised text-[12px] text-ink-faint">
                <tr>
                  <th className="py-3.5 px-6 font-medium">{locale.benchmarks.component}</th>
                  <th className="py-3.5 px-6 font-medium text-ink">{locale.benchmarks.implementation}</th>
                  <th className="py-3.5 px-6 font-medium text-ink-faint">{locale.benchmarks.evidence}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-line">
                {comparisonRows.map((row) => (
                  <tr key={row.component} className="hover:bg-page-raised transition-colors">
                    <td className={`py-4 px-6 text-[15px] text-ink font-medium${locale.code === 'zh-cn' ? ' whitespace-nowrap' : ''}`}>{row.component}</td>
                    <td className="py-4 px-6 text-[14px] text-ink-soft">{row.implementation}</td>
                    <td className="py-4 px-6 font-mono text-[12px] text-ink-faint">{row.evidence}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
        {throughput && <ThroughputFigure data={throughput} locale={locale} />}
      </div>
    </section>
  );
}

