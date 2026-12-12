import { useEffect, useState } from "react";

function documentIsDark(): boolean {
  return typeof document !== "undefined" && document.documentElement.classList.contains("dark");
}

/** Whether Ferryx is in a dark theme (`html.dark`, set by lib/appearanceSettings), kept live. */
export function useAppDarkTheme(): boolean {
  const [dark, setDark] = useState(documentIsDark);
  useEffect(() => {
    if (typeof MutationObserver === "undefined") return;
    const observer = new MutationObserver(() => setDark(documentIsDark()));
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ["class"] });
    setDark(documentIsDark());
    return () => observer.disconnect();
  }, []);
  return dark;
}
