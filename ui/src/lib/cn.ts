import { clsx, type ClassValue } from "clsx";
import { extendTailwindMerge } from "tailwind-merge";

/**
 * tailwind-merge only knows Tailwind's own font sizes: it takes `text-phone-body` for a text colour
 * and drops it when a real colour follows. The names are `fontSize` in `tailwind.config.js`.
 */
const twMerge = extendTailwindMerge({
  extend: { theme: { text: ["phone-meta", "phone-label", "phone-body", "phone-input", "phone-title", "phone-display"] } },
});

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs));
}
