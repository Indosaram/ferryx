import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));

/** @type {import('tailwindcss').Config} */
const opaque = (token) => `rgb(var(--${token}-rgb) / <alpha-value>)`;
const translucent = (token) => `rgb(var(--${token}-rgb) / calc(var(--${token}-alpha) * <alpha-value>))`;

export default {
  darkMode: ["class"],
  content: [
    path.resolve(__dirname, "./src/**/*.{astro,html,js,jsx,md,mdx,ts,tsx}"),
    path.resolve(__dirname, "../ui/src/**/*.{js,ts,jsx,tsx}"),
  ],
  theme: {
    extend: {
      colors: {
        page: opaque("page"),
        "nav-fill": opaque("nav-fill"),
        "page-raised": opaque("page-raised"),
        surface: opaque("surface"),
        ink: opaque("ink"),
        "ink-hover": opaque("ink-hover"),
        "ink-soft": opaque("ink-soft"),
        "ink-faint": opaque("ink-faint"),
        line: opaque("line"),
        "line-strong": opaque("line-strong"),
        "mark-off": opaque("mark-off"),
        "code-bg": opaque("code-bg"),
        "code-border": opaque("code-border"),
        "code-ink": opaque("code-ink"),
        border: translucent("border"),
        input: translucent("input"),
        ring: opaque("ring"),
        background: opaque("background"),
        foreground: opaque("foreground"),
        panel: opaque("panel"),
        "surface-hover": opaque("surface-hover"),
        primary: {
          DEFAULT: opaque("primary"),
          foreground: opaque("primary-foreground"),
        },
        secondary: {
          DEFAULT: opaque("secondary"),
          foreground: opaque("secondary-foreground"),
        },
        destructive: {
          DEFAULT: opaque("destructive"),
          foreground: opaque("destructive-foreground"),
        },
        muted: {
          DEFAULT: opaque("muted"),
          foreground: opaque("muted-foreground"),
        },
        accent: {
          DEFAULT: opaque("accent"),
          foreground: opaque("accent-foreground"),
        },
        popover: {
          DEFAULT: opaque("popover"),
          foreground: opaque("popover-foreground"),
        },
        card: {
          DEFAULT: opaque("card"),
          foreground: opaque("card-foreground"),
        },
        terminal: opaque("terminal"),
        sidebar: opaque("sidebar"),
        "sidebar-foreground": opaque("sidebar-foreground"),
        "sidebar-primary": opaque("sidebar-primary"),
        "sidebar-primary-foreground": opaque("sidebar-primary-foreground"),
        "sidebar-accent": opaque("sidebar-accent"),
        "sidebar-accent-foreground": opaque("sidebar-accent-foreground"),
        "sidebar-border": translucent("sidebar-border"),
        "sidebar-ring": opaque("sidebar-ring"),
        "worktree-sidebar": opaque("worktree-sidebar"),
        "worktree-sidebar-foreground": opaque("worktree-sidebar-foreground"),
        "worktree-sidebar-accent": opaque("worktree-sidebar-accent"),
        "worktree-sidebar-accent-foreground": opaque("worktree-sidebar-accent-foreground"),
        "worktree-sidebar-border": translucent("worktree-sidebar-border"),
        "worktree-sidebar-ring": opaque("worktree-sidebar-ring"),
        status: {
          working: opaque("status-working"),
          warning: opaque("status-warning"),
          success: opaque("status-success"),
          idle: opaque("status-idle"),
          "working-container": opaque("status-working-container"),
          "warning-container": opaque("status-warning-container"),
          "success-container": opaque("status-success-container"),
          "idle-container": opaque("status-idle-container"),
          "working-border": opaque("status-working-border"),
          "warning-border": opaque("status-warning-border"),
          "success-border": opaque("status-success-border"),
          "idle-border": opaque("status-idle-border"),
          "working-solid": opaque("status-working-solid"),
          "warning-solid": opaque("status-warning-solid"),
          "success-solid": opaque("status-success-solid"),
          "working-on": opaque("status-working-on-container"),
          "warning-on": opaque("status-warning-on-container"),
          "success-on": opaque("status-success-on-container"),
          "idle-on": opaque("status-idle-on-container"),
        },
      },
      boxShadow: {
        nav: "var(--shadow-nav)",
        card: "var(--shadow-card)",
        menu: "var(--shadow-menu)",
        window: "var(--shadow-window)",
      },
      backgroundImage: {
        "demo-wash": "var(--demo-wash)",
      },
      spacing: {
        sidebar: "14.75rem",
        titlebar: "2.25rem",
        tabbar: "2rem",
      },
      minWidth: {
        tab: "8rem",
      },
      maxWidth: {
        tab: "14rem",
        agent: "12rem",
        error: "28rem",
      },
      borderRadius: {
        lg: "var(--radius)",
        md: "calc(var(--radius) - 2px)",
        sm: "calc(var(--radius) - 4px)",
      },
      fontFamily: {
        sans: ["Inter", "-apple-system", "BlinkMacSystemFont", "sans-serif"],
        mono: ["JetBrains Mono", "SF Mono", "Menlo", "monospace"],
      },
      keyframes: {
        "pulse-subtle": {
          "0%, 100%": { opacity: "1" },
          "50%": { opacity: "0.85" },
        },
        float: {
          "0%, 100%": { transform: "translateY(0)" },
          "50%": { transform: "translateY(-4px)" },
        },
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
        "pulse-subtle": "pulse-subtle 4s ease-in-out infinite",
        float: "float 6s ease-in-out infinite",
        "menu-in": "menu-in 250ms cubic-bezier(0.22, 1, 0.36, 1)",
        "menu-out": "menu-out 150ms cubic-bezier(0.22, 1, 0.36, 1) forwards",
      },
    },
  },
  plugins: [],
};
