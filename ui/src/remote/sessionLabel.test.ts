import { describe, expect, it } from "vitest";

import { sessionLabel, sessionLabels } from "./sessionLabel";

describe("sessionLabel", () => {
  it("keeps a title that says something, stripped of the agent's activity glyphs", () => {
    expect(sessionLabel({ title: "✳ Fix the login bug", agentType: "claude", threadTitle: "fix login" })).toBe("Fix the login bug");
    expect(sessionLabel({ title: "bun dev", foreground: { name: "zsh", shell: true } })).toBe("bun dev");
  });

  it("drops maho code's own name from its titles", () => {
    expect(sessionLabel({ title: "maho code - Fix the login bug", agentType: "maho" })).toBe("Fix the login bug");
  });

  it("names a pane by its agent, not by the shell wrapper Ferryx started it with", () => {
    expect(sessionLabel({ agentType: "maho", foreground: { name: 'sh shell="$1";', shell: true }, cwd: "." }, "main")).toBe("Maho");
  });

  it("names an agent session by its first prompt when its title only names the agent", () => {
    expect(sessionLabel({ title: "⠋ Claude Code", agentType: "claude", threadTitle: "add a retry to the uploader" }))
      .toBe("add a retry to the uploader");
    expect(sessionLabel({ title: "Maho", agentType: "maho", threadTitle: "review the PR" })).toBe("review the PR");
  });

  it("never shows a shell's user@host:path or bare-path title", () => {
    expect(sessionLabel({ title: "indo@mac:~/code/ferryx", foreground: { name: "zsh", shell: true }, cwd: "/Users/indo/code/ferryx" }))
      .toBe("zsh · ferryx");
    expect(sessionLabel({ title: "~/code/ferryx" })).toBe("Terminal");
  });

  it("names a shell at its prompt by its folder and any other program by its name", () => {
    expect(sessionLabel({ title: null, foreground: { name: "zsh", shell: true }, cwd: "src/remote" })).toBe("zsh · remote");
    // A host reports a pane at its worktree's root as `.`: the worktree names the folder.
    expect(sessionLabel({ title: null, foreground: { name: "zsh", shell: true }, cwd: "." }, "ferryx")).toBe("zsh · ferryx");
    expect(sessionLabel({ title: "vim", foreground: { name: "vim", shell: false } })).toBe("vim");
    expect(sessionLabel({ title: null, foreground: { name: "bun dev", shell: false } })).toBe("bun dev");
  });

  it("falls back to the agent's name, then Terminal, when nothing else is known (an older host)", () => {
    expect(sessionLabel({ title: "Terminal", agentType: "codex" })).toBe("Codex");
    expect(sessionLabel({ title: "main", worktreeLabel: "main" })).toBe("Terminal");
    expect(sessionLabel({ title: "feature" }, "feature")).toBe("Terminal");
    expect(sessionLabel({})).toBe("Terminal");
  });

  it("names an agent's pane by the agent, not by the program the agent is running", () => {
    expect(sessionLabel({ title: null, agentType: "codex", foreground: { name: "ssh", shell: false } })).toBe("Codex");
  });

  it("does not name an agent by the flags it was started with", () => {
    expect(sessionLabel({ title: "agy --dangerously-skip-permissions", agentType: "codex" })).toBe("Codex");
    expect(sessionLabel({ title: "fix the -v flag", agentType: "codex" })).toBe("fix the -v flag");
  });

  it("is stable when run again on its own output", () => {
    for (const source of [
      { title: "⠋ Claude Code", agentType: "claude", threadTitle: "add a retry" },
      { title: null, foreground: { name: "zsh", shell: true }, cwd: "/srv/app" },
      { title: "Terminal", agentType: "codex" },
    ]) {
      const once = sessionLabel(source);
      expect(sessionLabel({ title: once, agentType: source.agentType ?? null })).toBe(once);
    }
  });

  it("numbers names that still repeat within one list", () => {
    expect(sessionLabels([
      { title: null, agentType: "claude", threadTitle: "fix tests" },
      { title: null, agentType: "claude" },
      { title: null, agentType: "claude" },
      { title: null, foreground: { name: "zsh", shell: true }, cwd: "/srv/app" },
      { title: null },
    ])).toEqual(["fix tests", "Claude Code", "Claude Code (2)", "zsh · app", "Terminal"]);
  });

  it("prefers the tab's automatic name to the foreground program, but not to the session's title or agent", () => {
    expect(sessionLabel({ title: null, tabLabel: "Build", foreground: { name: "zsh", shell: true }, cwd: "/srv/app" })).toBe("Build");
    expect(sessionLabel({ title: null, agentType: "claude", tabLabel: "Build" })).toBe("Claude Code");
    expect(sessionLabel({ title: "deploy api", tabLabel: "Build" })).toBe("deploy api");
  });
});
