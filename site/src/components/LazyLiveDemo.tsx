import { Suspense, lazy, useEffect, useState } from "react";
import type { LandingLocale } from "@/lib/locale";

// Eagerly mounted on client load so the live dark workspace is visible above the fold.
const LiveFerryxDemo = lazy(() => import("./LiveFerryxDemo"));

function DemoChromeFallback({ message }: { message: string }) {
  return (
    <div className="relative flex h-[560px] flex-col overflow-hidden rounded-[20px] bg-[#0e0e10] ring-1 ring-line-strong/80 shadow-window">
      <div className="flex h-10 items-center gap-2 border-b border-white/10 px-4">
        <i className="h-3 w-3 rounded-full bg-[#ff5f57]" />
        <i className="h-3 w-3 rounded-full bg-[#febc2e]" />
        <i className="h-3 w-3 rounded-full bg-[#28c840]" />
        <span className="ml-2 font-mono text-[12px] text-white/60">ferryx — workspace</span>
      </div>
      <div className="flex flex-1 items-center justify-center font-mono text-[13px] text-white/65">
        {message}
      </div>
    </div>
  );
}

export default function LazyLiveDemo({ locale }: { locale: LandingLocale }) {
  const [mount, setMount] = useState(false);

  useEffect(() => {
    setMount(true);
  }, []);

  const loadingText = locale.code === 'en' ? 'Loading the live preview...' : '正在加载实时预览……';

  return (
    <div onKeyDownCapture={(event) => {
      // The desktop terminal consumes Tab. Let website visitors leave the demo
      // using the normal page sequence instead of forwarding Tab into the PTY.
      if (event.key === "Tab" && event.target instanceof HTMLTextAreaElement) {
        event.preventDefault();
        event.stopPropagation();
        const target = event.shiftKey
          ? document.querySelector<HTMLAnchorElement>('#preview > a')
          : document.querySelector<HTMLAnchorElement>('#features a');
        target?.focus();
      }
    }}>
      {mount ? (
        <Suspense fallback={<DemoChromeFallback message={loadingText} />}>
          <LiveFerryxDemo />
        </Suspense>
      ) : (
        <DemoChromeFallback message={loadingText} />
      )}
    </div>
  );
}
