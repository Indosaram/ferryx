# Corrections to the acard and BONG-LAB reviews of Ferryx (2026-12-08)

> Superseded 2026-12-15: Ferryx removed the desktop Changes tab, its diff view and diff line notes, the desktop git write buttons (stage, unstage, commit, push) and diff rendering in chat (`.omo/plans/mobile-standalone-diff-removal.md`). The phone keeps worktree commit, push, land, pull request creation and squash merge over the remote gateway, plus worktree delete. Statements below about those desktop features describe the state on the date of this document.


Two reviews compared Ferryx with other agent tools on 2026-12-08:

- the public acard page "에이전트 관리 솔루션 7종 한눈에 보기 (봉랩 시각판 261208)"
  (https://acard.dev/p/m0ad46486e69f4324a392efd36d0022de/exeREwdLsjBoRLX3AuiWCME0U6LZPMWOS2Psi1k47YE);
- the BONG-LAB "10 tools" comparison v2.1, which is not public (local copy
  `ferryx-wt/.evidence/acard-review-remediation-20261208/bonglab-10-tools-v2.1-20261208.html`).

This memo lists the claims about Ferryx that are wrong or outdated, each with the code or document
that corrects it, and the valid gaps, each with the plan todo that closes it. Todo numbers refer to
`.omo/plans/acard-review-remediation-20261208.md`. Every reference was re-read in this tree on
2026-12-08.

## Wrong or outdated claims

| Claim | Source | Correction | Evidence |
| :--- | :--- | :--- | :--- |
| The license is non-commercial for every company. | acard | Wrong. Free Use covers individuals, education, open-source work, non-profits and Small Companies. Only a company that is not a Small Company needs a Team subscription for work use, and only after a transition period that ends 90 days after the Team plan opens. | `LICENSE:24-35` (Commercial Use, Transition Period); Small Company defined at `LICENSE:116-119`; `site/src/content/docs/docs/license.md` |
| The relay is "in transition from plaintext to E2EE". | BONG-LAB | Outdated. Relays refuse plaintext by default: every plaintext proxy route answers 426 `E2E_REQUIRED` unless the operator sets `FERRYX_RELAY_REQUIRE_E2E=0`, and a relay that opts out logs a deprecation on each request. | `src-tauri/src/remote/relay_server.rs:194-235` (`RELAY_PLAINTEXT_DEPRECATION`, `require_e2e_from_env`, `plaintext_gate`) |
| OSC 7501 program status is "opt-in". | BONG-LAB, Opus | Wrong for Ferryx. The daemon enables it for every local session and every recovered keeper session. The opt-in is only in the libghostty API that Ferryx calls. | `src-tauri/src/terminal/service.rs:378-386` (keeper sessions), `:896-903` (local PTYs) |
| "No recovery after reboot." | BONG-LAB | Partly wrong. Processes do end on a daemon or host restart, which is documented. The conversation of 20 supported agents is resumed in a new pane. | `ui/src/lib/agentResume.ts:15-19` (`RESUMABLE_TUI_AGENTS`); `site/src/content/docs/docs/facts.md` (Sessions and the daemon) |
| The app ships "the same 94 MB binary twice". | BONG-LAB | Intentional. The second copy is the signed helper bundle `Ferryx Daemon.app` that the launchd daemon runs. The runtime stage copies it byte for byte and verifies it with `codesign --verify --strict`, so the daemon never runs from inside the app being replaced. | `src-tauri/src/daemon/runtime_stage.rs:10-31` |

## Valid gaps and the todo that closes each

| Gap | Source | Closed by |
| :--- | :--- | :--- |
| mhc and bun runtime add 301 MB to the app. | BONG-LAB | Todo 18, install the supervisor runtime on demand instead of bundling it. |
| Relay and account server binaries ship inside the desktop app. | BONG-LAB | Todo 21, keep the server binaries out of the desktop app. |
| No line comments on diffs sent back to the agent. | acard, BONG-LAB | Todos 1 and 2, line notes on the Changes panel diff and sending them to the worktree's agent. Planned, not merged on 2026-12-08: the compare pages do not claim this feature. |
| No Telegram notifications ("Slack only"). | BONG-LAB | Todos 13 and 17, the Telegram connector in the hub and its wiring and docs in the app. |
| No setup hook for new worktrees. | acard | Todo 22, run a repository's setup command in every new worktree. |
| Comparison pages for the reviewed tools are missing. | both | Todo 6: `site/src/content/docs/compare/{tern,goat-2,rex,doriterm,zeron,t3-code,ovis}.md`, each cell sourced from the tool's own site, repository or release notes, checked by `scripts/check-compare-sources.mjs`. |

## Valid, not planned here

| Gap | Source | Status |
| :--- | :--- | :--- |
| No file editor; files open as read-only previews. | BONG-LAB | Valid. Not in this plan; follow-up. |
