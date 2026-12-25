import { Linter } from "eslint";
import tseslint from "typescript-eslint";
import { describe, expect, it } from "vitest";

import ferryxPlugin from "../../eslint-rules/ferryx-rules.js";

function lintWithRule(code: string, ruleName: string, severity: "error" | "warn" = "error") {
  const linter = new Linter({ configType: "flat" });
  return linter.verify(
    code,
    [
      {
        files: ["**/*.{ts,tsx}"],
        languageOptions: {
          parser: tseslint.parser,
          parserOptions: { ecmaFeatures: { jsx: true } },
        },
        plugins: { ferryx: ferryxPlugin },
        rules: { [`ferryx/${ruleName}`]: severity },
      },
    ],
    "test.tsx",
  );
}

describe("ferryx ESLint v10 custom rules", () => {
  it("ferryx/no-raw-fetch flags fetch, window.fetch, and globalThis.fetch", () => {
    const bad = lintWithRule(
      `
      export async function load() {
        await fetch("/api/a");
        await window.fetch("/api/b");
        await globalThis.fetch("/api/c");
      }
      `,
      "no-raw-fetch",
    );
    expect(bad).toHaveLength(3);
    expect(bad.every((m) => m.ruleId === "ferryx/no-raw-fetch")).toBe(true);

    const good = lintWithRule(
      `
      export async function load(client: { run: () => Promise<void> }) {
        await client.run();
      }
      `,
      "no-raw-fetch",
    );
    expect(good).toHaveLength(0);
  });

  it("ferryx/no-hardcoded-colors flags #rgb, #rrggbb, #rrggbbaa, and Tailwind arbitrary hex values", () => {
    const bad = lintWithRule(
      `
      const a = "#fff";
      const b = "#112233";
      const c = "#112233cc";
      export const Box = () => <div className="bg-[#0b0d10] text-foreground" />;
      `,
      "no-hardcoded-colors",
    );
    expect(bad).toHaveLength(4);
    expect(bad.every((m) => m.ruleId === "ferryx/no-hardcoded-colors")).toBe(true);

    const good = lintWithRule(
      `
      const note = "See PR #412 for details";
      export const Box = () => <div className="bg-chat-surface text-chat-foreground">{note}</div>;
      `,
      "no-hardcoded-colors",
    );
    expect(good).toHaveLength(0);
  });

  it("ferryx/no-dynamic-client-error-message flags raw String(err) and err.message in catch scopes while allowing structured ChatError", () => {
    const bad = lintWithRule(
      `
      export async function run(setError: (msg: string) => void) {
        try {
          throw new Error("boom");
        } catch (err) {
          setError(err instanceof Error ? err.message : String(err));
        }
      }
      `,
      "no-dynamic-client-error-message",
    );
    expect(bad).toHaveLength(2);
    expect(bad.every((m) => m.ruleId === "ferryx/no-dynamic-client-error-message")).toBe(true);

    const good = lintWithRule(
      `
      export function renderResult(
        result: { ok: false; error: { message: string; userMessage?: string } },
        setError: (msg: string) => void,
      ) {
        setError(result.error.userMessage ?? result.error.message);
      }
      `,
      "no-dynamic-client-error-message",
    );
    expect(good).toHaveLength(0);
  });

  it("ferryx/motion-tokens warns on hardcoded inline transitionDuration / animationDuration while allowing CSS motion tokens", () => {
    const bad = lintWithRule(
      `
      export const Box = () => (
        <div style={{ transitionDuration: "250ms", animationDuration: "0.4s" }} />
      );
      `,
      "motion-tokens",
      "warn",
    );
    expect(bad).toHaveLength(2);
    expect(bad.every((m) => m.ruleId === "ferryx/motion-tokens")).toBe(true);

    const good = lintWithRule(
      `
      export const Box = () => (
        <div style={{ transitionDuration: "var(--motion-duration-fast)", animationDuration: "0ms" }} />
      );
      `,
      "motion-tokens",
      "warn",
    );
    expect(good).toHaveLength(0);
  });
});
