import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));

/** @type {import('tailwindcss').Config} */
const opaque = (token) => `rgb(var(--${token}-rgb) / <alpha-value>)`;

export default {
  darkMode: ["class"],
  content: [
    path.resolve(__dirname, "./src/**/*.{astro,html,js,jsx,md,mdx,ts,tsx}"),
  ],
  theme: {
    extend: {
      colors: {
        page: opaque("page"),
        "page-raised": opaque("page-raised"),
        surface: opaque("surface"),
        ink: opaque("ink"),
        "ink-hover": opaque("ink-hover"),
        "ink-soft": opaque("ink-soft"),
        "ink-faint": opaque("ink-faint"),
        line: opaque("line"),
        "line-strong": opaque("line-strong"),
        "bay-focus": "var(--bay-focus-ring)",
        "bay-key": "var(--bay-key-top)",
        "bay-paper": "rgb(255 249 239 / <alpha-value>)",
        "bay-row": "var(--bay-row-active)",
        action: opaque("action"),
        "action-hover": opaque("action-hover"),
        "status-success": opaque("status-success"),
      },
      boxShadow: {
        menu: "var(--shadow-menu)",
        window: "var(--shadow-window)",
      },
      fontFamily: {
        sans: ["Inter", "-apple-system", "BlinkMacSystemFont", "sans-serif"],
        mono: ["JetBrains Mono", "SF Mono", "Menlo", "monospace"],
      },
      keyframes: {
        // transitions.dev menu-dropdown. Animates the individual `scale` property rather than
        // `transform`, so it composes with the panel's -translate-x-1/2 centring on narrow screens.
        "menu-in": {
          from: { opacity: "0", scale: "0.97" },
          to: { opacity: "1", scale: "1" },
        },
        "menu-out": {
          from: { opacity: "1", scale: "1" },
          to: { opacity: "0", scale: "0.97" },
        },
      },
      animation: {
        "menu-in": "menu-in 250ms cubic-bezier(0.22, 1, 0.36, 1)",
        "menu-out": "menu-out 150ms cubic-bezier(0.22, 1, 0.36, 1) forwards",
      },
    },
  },
  plugins: [],
};
