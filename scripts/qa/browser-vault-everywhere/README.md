# Browser & Vault Everywhere — Two-Machine QA Harness

End-to-end automated verification harness for Plan Todo 18 (`browser-vault-everywhere`).
Runs strictly under **Bun** (`Bun.serve`, `Bun.spawn`, `bun:sqlite`, `fetch`) — never `node`,
`npx`, or `npm`.

## Isolation & Safety Guarantees

- Creates a fresh private temporary run directory per invocation with completely isolated
  `HOME`, `FERRYX_DATA_DIR`, `FERRYX_RUNTIME_DIR`, `FERRYX_SESSION_DIR`, and `FERRYX_VAULT_HOME`
  for every simulated machine (`P` daemon-only Pro, `A` aware desktop-app Air, `C` removal target,
  plus ephemeral degraded-mode daemons).
- Refuses to start if any computed path overlaps a production Ferryx directory
  (`~/Library/Application Support/Ferryx`, `~/.local/share/ferryx`, `/tmp/ferryx-<uid>`, etc.) or
  places `qa-presence.json` inside `FERRYX_VAULT_HOME`.
- **Never touches production daemons, live vaults, or user browser profiles.**
- Redacts every secret, cookie, recovery secret, page text, item title, and raw URL before
  writing `result.json`, and runs a final multi-encoding canary sweep (`raw`, `base64`,
  `base64url`, `hex`, URL-encoded) across the serialized report.
- Cleans up all child processes (`ferryx-account`, `ferryx-relay`, daemons, fixture HTTP servers)
  on normal exit, `SIGINT`, and `SIGTERM`.

## Prerequisites

1. Standalone server binaries (`cargo build --locked -p ferryx-account --bin ferryx-account -p ferryx-relay --bin ferryx-relay`):
   - `ferryx-account`
   - `ferryx-relay` (provides Noise-IK E2E paired-host channels + embedded account store)
2. Daemon & CLI binaries built with QA gateway port isolation and scripted presence for automated vault approvals (IS-11):
   - `ferryx` / `ferryx-cli` (built with `cargo build --locked --manifest-path src-tauri/Cargo.toml --features local-split-qa,vault-scripted-presence --bin ferryx --bin ferryx-cli`)
3. Chromium engine (`ferryx_engine`) in `FERRYX_CEF_ENGINE_DIR` (or passed via `--engine-dir`)
   for engine-backed browser checks (IS-1, IS-2, IS-6).
4. On headless Linux, ensure an unlocked Secret Service (or `dbus-run-session gnome-keyring-daemon`)
   is available if exercising `OsKeySlot` browser sync keys.

## Usage

```bash
# Run the full IS-1..IS-15 + rolling-upgrade/degraded matrix
bun scripts/qa/browser-vault-everywhere/run.mjs \
  --out-dir .omo/evidence/browser-vault-everywhere/latest \
  --ferryx-bin /path/to/ferryx \
  --cli-bin /path/to/ferryx-cli \
  --account-bin /path/to/ferryx-account \
  --relay-bin /path/to/ferryx-relay \
  --engine-dir /path/to/ferryx-engine \
  --require-engine

# Run only specific IS scenarios
bun scripts/qa/browser-vault-everywhere/run.mjs --scenario IS-3,IS-8,IS-14

# Run only happy-path (IS-1..IS-14) or degraded-mode matrix (IS-15)
bun scripts/qa/browser-vault-everywhere/run.mjs --scenario happy
bun scripts/qa/browser-vault-everywhere/run.mjs --scenario degraded

# Explicit no-engine run (marks engine-dependent checks SKIPPED_NO_ENGINE; never fakes PASS)
bun scripts/qa/browser-vault-everywhere/run.mjs --skip-engine

# Run the fast unit self-tests (fixtures, CLI parsing, isolation, SKILL.md extraction, redaction, verdict)
bun test scripts/qa/browser-vault-everywhere/harness.test.mjs
```

## Scenario Coverage

| ID | Verification |
| --- | --- |
| `IS-1` | From A, list, open, read, drive (form submit via SSE), screenshot (PNG verified), and close non-private tabs on daemon-only P |
| `IS-2` | Concurrent per-tab driver leases on two tabs both succeed; competing claim on same tab returns `BROWSER_DRIVER_BUSY`; heartbeat/release/reclaim works |
| `IS-3` | Profiles, spaces, folders, and tabs converge in identical order across A and P within 2 s via long-poll (`browserRegistryChanged` event-driven) |
| `IS-4` | Stop account service, edit browser state + split registers concurrently on A and P, restart account service -> both survive and converge |
| `IS-5` | Synced tabs arrive asleep (zero live engine instances created on arrival); remote close sets final `closedStamp` (`TAB_CLOSED`) while preserving active local live instance |
| `IS-6` | Synced `pageState` (scroll/zoom) restores; live view on P captures PNG; cookie-login, second-domain isolation, device-bound rejection, and `browser login send` CLI verified |
| `IS-7` | `localhost`, `127.0.0.1`, `[::1]` tabs retain `originMachineId`; reachable when A online, offline ("Only on A") when A stops |
| `IS-8` | Vault item added on A -> synced to account -> A stopped completely -> P starts later -> `ferryx-cli vault list` on P has item; raw `account-store.sqlite3` dump has zero plaintext |
| `IS-9` | Concurrent vault edits on A and P keep both MVR heads (`item.versions` leaks zero secrets); `mode: "both"` splits without losing any secret; `mode: "one"` keeps chosen |
| `IS-10` | Both A and P add vault items offline with no writer lease; both converge cleanly on reconnect |
| `IS-11` | `vault request` on daemon-only P -> pending offer on A -> attested approval on A -> `vault exec` succeeds on P; refusal matrix verifies `APPROVAL_NONCE_REPLAYED`, `APPROVAL_WRONG_TARGET`, `APPROVAL_SELF_SIGNED`, `APPROVAL_SIGNER_REVOKED`, `APPROVAL_EXPIRED`, `APPROVAL_ACTION_LOCAL_ONLY` |
| `IS-12` | Full SQLite zero-plaintext audit across all collections; removing machine C rotates sync key + rekeys vault so C cannot decrypt post-removal tab or vault item |
| `IS-13` | Synced agent policy enforces on P; concurrent edits converge to stricter rule; rogue/removed-device policy refused with `POLICY_UNTRUSTED_SIGNER` |
| `IS-14` | Extracts every `ferryx-cli` command from `SKILL.md` and verifies none returns unknown command; verifies MCP `tools/list` optional `host` schema and `browser_list { host: "all" }` |
| `IS-15` | Rolling upgrade & degraded matrix: `old-app-new-daemon`, `new-app-old-daemon`, `signed-out`, `account-service-down`, `two-different-accounts` (`accountMismatch`), `removing-machine-resumable-rotation` |

## Exit Codes

- `0`: Every selected IS row (and all 6 IS-15 subchecks if selected) is `PASS` and `leakScan.leakCount === 0`.
- `1`: One or more checks is `FAIL` or `SKIPPED_NO_ENGINE`, or any sensitive needle leaked.
- `2`: CLI usage / argument error.
