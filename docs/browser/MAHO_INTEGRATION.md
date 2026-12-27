# Maho Browser integration

Ferryx takes over Maho's agent-driven browsing workflow inside its existing
browser panes. Provenance lives in `maho-source-manifest.json`; the design
contract is `.omo/plans/maho-browser-merge.md` (C1-C4).

## Rights and reuse

### Owner grant

The Maho browser source is owned by the Ferryx owner. The owner granted reuse of that code in Ferryx as is.

| Item | Value |
| --- | --- |
| Grant | "maho 코드: 내가 maho 소유자, 그대로 써" |
| Translation | "Maho code: I am the owner of Maho, use it as is" |
| Date | 2026-11-01 |
| Source tree | `maho/crates/maho-core`, `maho/crates/maho-types`, `maho/crates/maho-import`, `maho/crates/maho-browser-mcp`, `maho/crates/maho-cli`, `maho/mail-core`, `maho-chromium` (including `browser/resources/maho_mail`, `maho_common` and the Mail panes of `maho_settings`) |
| Source repo and commit | `Project-Maho/maho-browser@c2830251` |
| Recorded in | `maho-source-manifest.json` `ownerGrant`; `rights.compatible` is true because of it |

### What follows from the grant

- Code from these paths may be copied into Ferryx without a separate license review.
- Each ported file gets a row in `docs/browser/maho-source-manifest.json` with `reuseMode` set to `"owner-granted-copy"` and the source commit `Project-Maho/maho-browser@c2830251`.
- A row's `verbatim` is true when the Ferryx file's git blob equals the Maho blob, false when the copy was adapted afterwards.
- A ported file keeps a header comment that names its Maho source path.

### What the grant doesn't cover

- Third-party code vendored inside Maho keeps its own license. Check it before copying anything from a vendored directory.
- Chromium and CEF binaries keep their own licenses.

### Agent automation files

The agent automation work below predates the owner grant being recorded and was written as a
clean reimplementation: its manifest rows are `behavior-reference` (behavior was read and
reimplemented in Ferryx code; no Maho source text, tests, fixtures or catalog prose were
copied). Files ported later under the grant use `owner-granted-copy`.

### Code ported under the grant

| Maho source | Ferryx destination | Rows |
| --- | --- | --- |
| `maho-core` `vault_crypto/*`, `maho-types` `vault.rs` | `src-tauri/src/browser/vault/crypto.rs`, `crypto_tests.rs` | Record envelope and its tests. The passphrase KDF (`kdf.rs`, `metadata.rs`) is `not-imported`: the OS keystore holds the key |
| `maho-core` `vault_generator.rs` and `wordlist.txt`, `maho-types` `vault_generator.rs` | `vault/generator.rs`, `vault/wordlist.txt` | Wordlist adapted (yo-yo becomes yolk) |
| `maho-core` `vault_manager/origin.rs` | `vault/origin.rs` | Exact-origin policy only |
| `maho-core` `vault_manager/record.rs`, `maho_core/vault_items.rs` | `vault/store.rs` | Reduced to logins |
| `maho-core` `bookmark_manager.rs` | `src-tauri/src/browser/library/bookmarks.rs` | Adapted |
| `maho/mail-core/vendor/maho-core` (mail domain library) | `crates/ferryx-mail-core` | Store, migrations, IMAP/SMTP clients and services. The legacy stub C ABI (`ffi.rs`) and its `credential_store.rs` are `not-imported` |
| `maho/mail-core` (mail backend) | `crates/ferryx-mail` | Sync, backfill, OAuth, compose, organize, calendar, crypto and AI. Pinned to rusqlite 0.32 so it links the same SQLite as `src-tauri`; tests release the single shared connection before calling the backend. Ferryx adds migration v58 (`email_notes`), `GetEmailNote`/`SetEmailNote`, and the hub reads in `read.rs` (`list_all_inboxes`, `body_text`) that skip accounts listed under `mail.ai_excluded_accounts`. cbindgen output is `not-imported` |
| `maho-chromium/browser/resources/maho_mail/react`, `maho_common/react` | `ui/src/mail/app`, `ui/src/mail/common` | The mail client and the shared UI it imports, with their tests. `mojo_client.ts` is rewritten onto the daemon transport; Chromium-only pieces (Trusted Types banner, chrome://image proxy, plan picker, MCP guidance card, native contract tests) are `not-imported`. Ferryx-only: `account_display.ts` (account colour, short name, order, assistant access), sender block from the row menu (a `from equals` rule into Spam) and `components/email/EmailNote.tsx` |
| `maho-chromium/browser/resources/maho_settings/react/mail_*` | `ui/src/mail/settings` | The seven Mail settings panes; `store.ts` is a Ferryx adapter over the same backend and `shell.tsx` keeps only the pane chrome they render |
| `maho-import` (whole crate) | `crates/ferryx-browser-import` | One row per file: 46 verbatim, 33 adapted. Two example probes and `tests/safari_fda_paths.rs` are `not-imported`. `src/sqlite_snapshot.rs` is Ferryx-only |

The agent rows that pointed at `browser/agent/mcp.rs`, `pipe.rs` and `ownership.rs` were
corrected when those files did not exist yet. The MCP client/server and pipe sources are now
`behavior-reference` rows for `browser/agent/pipe.rs` and `browser/agent/mcp.rs`
(`ferryx browser pipe` and `ferryx browser mcp`), and the task-space ownership policy points at
`browser/agent/authority.rs` (tab leases and desktop reclaim).

## Imported behavior

- Paired controllers with per-origin read / interact / eval grants.
- One authorization path for CLI, pipe, MCP and remote clients.
- Exclusive per-tab control, background agent tabs, human takeover and handoff.
- Observe / act / wait with stale-ref detection and applied-vs-dispatched results.
- Human-approved upload and native screenshots on macOS, Windows and Linux.

## Not imported

Passkeys, the vault's passphrase KDF and sync, Maho's own agent/LLM runtime, memory
CLI, CSS boosts, notes, reading list, site scripts, Chromium patches and mobile shells.

## Behavior baseline (before integration)

- Local CLI clients are admitted by the shared `browser.token` alone and get
  full browser authority (`ipc/browser_cli.rs` `handle_connection`).
- Remote control uses one global driver lease (`browser/remote_driver.rs`).
- Native screenshots exist on macOS only; other platforms return Unsupported.
- The Windows framed remote backend is an Unsupported stub.

## Agent automation on both engines (2026-11-01)

| Piece | Where | Engines |
| --- | --- | --- |
| Observe/act seam | `src-tauri/src/browser/agent/page.rs` | Chromium engine tabs over DevTools, webview tabs through their webview |
| Chromium backend | `agent/cef_backend.rs`, `agent/cdp.rs` | CDP `Runtime.evaluate`, `Input.dispatchMouseEvent` / `dispatchKeyEvent` / `insertText`, `Page.captureScreenshot` |
| DevTools transport | protocol `Command::Devtools` / `Event::Devtools`; engine `CefBrowserHost::SendDevToolsMessage` + observer | No DevTools port and no token: calls travel the engine's private stdin/stdout pipe |
| Authority | `agent/authority.rs`, `agent/service.rs` | Paired controllers (SHA-256 digest only), exact-origin read/interact/eval grants, one-shot file/native capabilities, 15 s tab leases, desktop reclaim |
| Redaction | `agent/redact.rs` | Snapshot URL, title and element names: bearer/JWT/API-key shapes, opaque tokens, URL userinfo and secret query/fragment parameters. Form values and passwords are never read |
| CLI | `ferryx browser controllers pair --name <label>`, `grant --origin <url> --scopes read,interact`, `grant --tool <browser.tool>`, `list`, `revoke`; `--controller <uuid>` on any browser command | Credential in `<data>/browser/controllers/` (0600) |

Admission: a request carrying `controllerAuth` always goes through the policy. With
`requirePairing` on (the default), a request carrying only the transport token is refused with
`BROWSER_CONTROLLER_PAIRING_REQUIRED`, whose message names the pair command and the approval
card. Exceptions: `open-file` (editor policy) and `remoteAttach` (the remote gateway's own
connection, authorized per framed command for its paired device; a separate gateway token is
plan T3). Settings > Browser > Agent access can turn the requirement off.

Consent UI: `BrowserAgentApprovalCard` (app chrome, top centre, above any Chromium window)
shows the oldest pending pairing, site grant or one-time capability from
`cmd_browser_agent_overview` / `browser_agent_approvals_changed`, and resolves it with
`cmd_browser_agent_resolve` (`approveOnce`, `approvePersistent` only with the "keep after
restart" box, `deny`). `BrowserAgentAccessGroup` in Settings > Browser lists paired
controllers and their sites, revokes a site or a whole controller, and holds the
`requirePairing` switch.

Trusted input differs by engine: Chromium tabs get real clicks and keys (`isTrusted` true) on
macOS and Windows; webview tabs keep the synthetic DOM path for clicks, and get a trusted
keypress on macOS and on Windows (WebView2 DevTools protocol). Linux webview tabs return a
typed Unsupported for trusted keypress. Because webview clicks are synthetic, an agent click on
a `target=_blank` link opens no tab there (`bridge::new_window_policy` needs a user gesture);
the skill tells agents to `open --url` the link's `href` instead.
On macOS system webview tabs a person's click on a `target=_blank` link inside an iframe does
not open a tab at once: the broker that turns a click into a tab runs in the main frame only, and
WebKit gives the host no gesture proof for the native new-window request (Windows has WebView2
`IsUserInitiated`). The app asks "Open in new tab?" instead, and Open opens it. The same click
on a top-level link opens a tab.
Linux has no Chromium engine yet.

## Observe and act (plan T4, C4)

- `src-tauri/src/browser/agent/observe.js` is the one page script both engines run for
  snapshot, element actions and act postconditions. Chromium engine tabs run it in an isolated
  world (`Page.createIsolatedWorld`, cached per tab, replaced after a navigation). Webview tabs
  run it in the page's world; it then takes every DOM and builtin function from a fresh
  about:blank frame, so page code that overwrites `querySelector`, prototypes, `JSON` or
  `Array.prototype` cannot steer it (known limit: the bootstrap itself uses a few page
  functions once per call).
- Refs are node identities (`<document token>.<n>`, WeakMap-held), not CSS selectors. A
  replaced or removed node, a ref from another document, or a node whose tag, role or name
  changed since the observe fails with `BROWSER_AUTOMATION_SNAPSHOT_STALE`; nothing lands on a
  look-alike replacement. The host keeps each ref's fingerprint per document generation.
- Observe returns role, accessible name (aria-labelledby, aria-label, label, title,
  placeholder, text), disabled and checked state, open shadow roots, frame boundaries
  (`frames`, never entered) and `truncated` past 1000 elements. Hidden elements and all field
  values (passwords included) are left out.
- Act returns `{dispatched, applied?}`. `applied` appears only when the request carried a
  `postcondition` (text, selector, URL or load state, optional timeout; scripts and network idle
  are refused) that the page did not already show before the act: true once the page matched,
  false at the timeout. CLI:
  `--expect-text|--expect-selector|--expect-url <value> [--expect-timeout-ms <ms>]` on any act
  command.

## Remote browser concurrency limits

Remote browser driver leases are scoped per tab rather than one global lease per machine
(`crates/ferryx-browser/src/browser/remote_driver.rs`, `crates/ferryx-browser-host/src/remote/browser_admission.rs`,
`crates/ferryx-browser-host/src/browser/remote_service.rs`):

| Limit | Constant | Value |
| --- | --- | --- |
| Concurrent drivers per machine | `MAX_GLOBAL_DRIVERS` | 8 (per-tab driver lease, 1 driver per tab, 15 s idle TTL) |
| Concurrently captured browsers per machine | `MAX_CAPTURED_BROWSERS` | 4 |
| Viewers per browser | `MAX_VIEWERS_PER_BROWSER` | 4 |
