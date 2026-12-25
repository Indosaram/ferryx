/** The mouse in a staged scene. Place it inside the control it clicks: `at` is on it, away from it otherwise. */
export function Pointer({ at, pressed = false, from }: { readonly at: boolean; readonly pressed?: boolean; readonly from: string }) {
  return (
    <svg viewBox="0 0 24 24" className="pointer-events-none absolute left-1/2 top-1/2 z-10 !h-7 !w-7 drop-shadow-md transition-[transform,opacity] duration-700 ease-in-out motion-reduce:hidden" style={{ transform: at ? `translate(0, 0) scale(${pressed ? 0.8 : 1})` : from, opacity: at ? 1 : 0, transitionDuration: pressed ? "120ms" : undefined }}>
      <path d="M4 2.5v17.2l4.6-4.3 2.9 6.6 3.1-1.4-2.9-6.4h6.4z" fill="#100f10" stroke="#fff" strokeWidth="1.5" strokeLinejoin="round" />
    </svg>
  );
}
