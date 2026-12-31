/** Theme file texts, in the shapes that ui/src/lib/themeParity.test.ts imports. */
export const sampleThemes = [
  {
    name: "Nightfall",
    source: `{
  "name": "Nightfall",
  "appearance": "dark",
  "canvas": "#1a1b26",
  "accent": "#7aa2f7",
  "colors": { "error": "#f7768e" },
  "css": "[data-slot=\\"sidebar\\"] { backdrop-filter: blur(8px); }"
}`,
  },
  {
    name: "Paper and pine",
    source: `{
  "version": 1,
  "id": "paper-and-pine",
  "name": "Paper and pine",
  "appearance": "light",
  "colors": {
    "canvas": "#f6f1e4", "surface": "#fffaf0", "surfaceRaised": "#ebe3d0", "text": "#22301f", "textMuted": "#55604d",
    "placeholder": "#5f6957", "border": "#cfc5ae", "input": "#8b8469", "accent": "#256b43", "accentForeground": "#ffffff",
    "messageAction": "#256b43", "messageSurface": "#e6ddc8", "error": "#a92b1f"
  },
  "variants": {
    "dark": {
      "canvas": "#10201a", "surface": "#162a22", "surfaceRaised": "#1d352b", "text": "#eaf3ea", "textMuted": "#a5bbab",
      "placeholder": "#8fa797", "border": "#335044", "input": "#6d8a7b", "accent": "#7fd49b", "accentForeground": "#0b1a12",
      "messageAction": "#7fd49b", "messageSurface": "#234035", "error": "#ff8a7a"
    }
  }
}`,
  },
  {
    name: "Tokyo Night Storm (VS Code)",
    source: `{
  // VS Code files may have comments and trailing commas.
  "name": "tokyo-night-storm",
  "type": "dark",
  "colors": {
    "editor.background": "#24283b",
    "editor.foreground": "#c0caf5",
    "button.background": "#7aa2f7",
    "sideBar.background": "#1f2335",
    "terminal.background": "#1f2335",
    "panel.border": "#1d202f80",
  },
}`,
  },
  { name: "Broken file", source: `{ "version": 1, "name": "Broken", "appearance": "dark", "colors": { "canvas": "blurple" ` },
  { name: "Unknown color", source: `{ "version": 1, "name": "Wrong", "appearance": "dark", "colors": { "canvas": "blurple" } }` },
] as const;
