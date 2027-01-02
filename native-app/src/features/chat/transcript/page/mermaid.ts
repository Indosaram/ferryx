// The page that draws a diagram. It runs in a web view without a network; see ../web/WebBlock.tsx.
import mermaid from "mermaid";

type Document = { content: { text: string }; look: { scheme: "light" | "dark"; fontSize: number; colors: Record<string, string> } };
declare const window: { ReactNativeWebView: { postMessage(message: string): void } };
declare const document: { getElementById(id: string): { textContent: string | null; innerHTML: string } | null };

const { content, look } = JSON.parse(document.getElementById("document")!.textContent!) as Document;
const { colors } = look;

mermaid.initialize({
  startOnLoad: false,
  // No markup, no links and no scripts of the diagram's author.
  securityLevel: "strict",
  htmlLabels: false,
  theme: "base",
  themeVariables: {
    darkMode: look.scheme === "dark",
    fontSize: `${Math.round(look.fontSize * 0.85)}px`,
    background: colors.screen,
    primaryColor: colors.raised,
    primaryTextColor: colors.text,
    primaryBorderColor: colors.inputBorder,
    secondaryColor: colors.surface,
    tertiaryColor: colors.surface,
    lineColor: colors.textSecondary,
    textColor: colors.text,
  },
});

mermaid.render("diagram", content.text).then(
  ({ svg }) => {
    document.getElementById("root")!.innerHTML = svg;
  },
  (error: unknown) => window.ReactNativeWebView.postMessage(JSON.stringify({ on: "failed", what: "file", detail: String(error) })),
);
