# Ferryx Formal Verification Specs

This directory holds TLA+ specifications and trace-validation harnesses verified with official **TLC** and **CommunityModules** via `scripts/run-tlc.mjs`.

## What Each Spec Covers

| Spec | Production code it mirrors | Traces come from |
| --- | --- | --- |
| `DaemonHandover` | daemon rolling handover (`ferryx-core::handover`) | `crates/ferryx-core/tests/trace_export_handover.rs` |
| `SessionReplayGap` | output ring eviction and `ReplayGap` (`ferryx-core::ring_buffer`) | `crates/ferryx-core/tests/trace_export_protocols.rs` |
| `RemoteDesktopLock` | active desktop session lock | `crates/ferryx-core/tests/trace_export_protocols.rs` |
| `AgentState` | agent activity precedence: origins, state words, outcome, whitelist (`ferryx-core::protocol_kernels`, called by `src-tauri/src/daemon/agent_state.rs`) | ferryx-core kernel tests, plus the daemon hub and ingress paths in src-tauri |
| `AttentionGroup` | daemon attention judgment (`ferryx-hub` `panel_contract.rs`) and the UI fusion (`ui/src/lib/attentionGroup.ts`, `activity.ts`) | ferryx-hub lib test and `ui/src/lib/attentionGroup.trace.test.ts` |
| `NotificationDelivery` | notification edges, settle timer, bell suppression, window leadership and withdrawals (`ui/src/lib/notificationCoordinator.ts`) plus the backend order fence (`src-tauri/src/notification/service.rs`) | `ui/src/lib/notificationCoordinator.trace.test.ts` and the service test module |
| `BadgeConsistency` | Dock badge count, page-ordered window writes, backend-owned leader, window close, page reload and failed Dock updates (`ui/src/lib/attentionProjection.ts`, `src-tauri/src/notification/badge.rs`, `src-tauri/src/ipc/notifications.rs`) | `ui/src/lib/attentionProjection.trace.test.ts` and the `ipc::notifications` tests |

Not covered: whether the OS actually shows a banner (Focus modes are invisible to Ferryx), mail notification triggers, and Windows taskbar overlay drawing.

Every trace spec has at least one mutated trace that TLC must reject; CI checks that each one fails on the invariant it names.

## Requirements

- **Java 17+** (`java` on `PATH`; verified automatically by `scripts/run-tlc.mjs`)
- **Bun** (to execute `scripts/run-tlc.mjs` and tests under `specs/tests/`)

## Pinned Tooling

JARs are downloaded on demand into `.cache/tlaplus/` (gitignored via `.cache/` in `.gitignore`) and verified by exact SHA-256 checksum on every run:

| Artifact | Release | Source | SHA-256 |
| --- | --- | --- | --- |
| `tla2tools.jar` | `v1.8.0` | `Indosaram/ferryx` prerelease `tla2tools-1.8.0-20261224`, else `tlaplus/tlaplus` GitHub Releases | `9b36e67cd0e1200c7c9cb7cb33ee3b23ace9df55d15e90a9a939f04a5a771ea1` |
| `CommunityModules-deps.jar` | `202612160103` | `tlaplus/CommunityModules` GitHub Releases | `60d010f11a2711cd9848d52add7cee0493e235e6b67f00b078c594626cf48eb8` |

Upstream rebuilds `tla2tools.jar` under the same `v1.8.0` tag. To move the pin, upload the reviewed file to a new `tla2tools-*` prerelease of this repository, then change its address and hash here and in `scripts/run-tlc.mjs`.

`CommunityModules-deps.jar` provides `Json`, `IOUtils`, and `ndJsonDeserialize` (plus transitive dependencies) for loading runtime NDJSON traces directly inside TLC trace-validation specs.

## NDJSON Trace Schema

Trace files use newline-delimited JSON (`.ndjson`), one self-contained event object per line (no trailing commas, no surrounding array):

```json
{"step":1,"event":"open_session","state":{"sessions":1,"active":true}}
{"step":2,"event":"close_session","state":{"sessions":0,"active":false}}
```

Conventions:
- Every non-empty line must be a valid JSON object.
- `step` (integer, monotonically increasing starting at `1`) orders events explicitly.
- `event` (string) names the transition/action matched by the TLA+ trace spec.
- Additional domain fields (e.g. `state`, `session_id`, `generation`) are spec-specific and deserialized via `IOUtils` / `Json` (`ndJsonDeserialize`).
- When invoked with `--trace <spec> <ndjson>`, `scripts/run-tlc.mjs` validates the NDJSON syntax locally and passes `TRACE_PATH` and `JSON` (set to the absolute trace file path) in TLC's process environment.

## Local Commands

```bash
# Verify Java 17+, pinned JAR checksums, and CommunityModules Json loading
bun scripts/run-tlc.mjs --self-check

# Model-check a single spec (resolves specs/<name>.tla, specs/<name>/<name>.tla, or a path)
bun scripts/run-tlc.mjs --spec <name>

# Validate an NDJSON execution trace against a trace-validation spec
bun scripts/run-tlc.mjs --trace <spec> <path/to/trace.ndjson>

# Model-check all specs under specs/ that have a matching .cfg file
bun scripts/run-tlc.mjs --all

# Run the TLC runner self-proving gate tests (kept outside scripts/ so `bun test scripts/` stays Java-free)
bun test specs/tests/run-tlc.test.mjs specs/tests/verify-rejected-traces.test.mjs

# Check that TLC rejects mutated traces, one `SPEC TRACE_FILE EXPECTED` row per line on stdin
bash scripts/verify-rejected-traces.sh <trace-dir> < rows
```
