# Daemon memory on the Air (2026-12-13/14)

Status: source audit at `ef19c97be` plus three fixes on `wip/air-fu-daemon-memory`. No build or test
was run for this document; every bound below is read from source, and every measured number comes
from the evidence files named next to it.

## 1. What was measured

| Daemon | Uptime | Sessions | Reading | Source |
|---|---|---|---|---|
| 43288, 2026.1213.1 | 14 h 33 m | 44 | RSS 374,512 KB at 13:31Z | `task-14-before.txt` |
| 21987, 2026.1212.1 | 29 h 13 m | n/a | RSS 357,168 KB at 13:31Z | `task-14-before.txt` |
| 43288, 2026.1213.1 | ~17.5 h | 44 | RSS 1,584,896 KB at ~16:25Z | RESULTS section 3 |
| 21987, 2026.1212.1 | ~32 h | n/a | RSS 1,996,992 KB at ~16:25Z | RESULTS section 3 |
| 20190, 2026.1213.91 | 21 m | ~43 | footprint 291.9 MB, peak 374.4 MB | `task-14-air-raw3/sample-20190.txt` |
| 20190, 2026.1213.91 | 24 m | ~43 | RSS 314,176 KB | `task-15-before.txt` |

Two things in these numbers matter before any of the source analysis:

- **The old daemons grew by 1.2-1.6 GB in about three hours, not over days.** Both 43288 and 21987
  went from ~360 MB to 1.6-2.0 GB between 13:31Z and 16:25Z, and 12551 (2026.1207.1) went from
  142 MB to 639 MB in the same window. That window contains the dev GUI install (16:14Z), the
  rejected handover of 44 sessions (16:14:32Z-16:14:40Z) and 4,234-5,656 `terminal_remote_status`
  emits per 30 s. Slow uptime growth does not explain a jump of that size in all three daemons at
  once.
- **`ps` RSS is not a growth signal on this machine.** At 13:31Z the Air had 14 GB used with
  4,348 MB in the compressor and 192.8 M pages swapped out since boot (`task-14-before.txt`, `top`). RSS leaves out
  compressed and swapped pages, so a daemon's RSS can rise by gigabytes without one new allocation
  when pressure drops or when a task touches pages that were compressed. Only the physical
  footprint (`footprint`, `vmmap --summary`, or the `sample` header) counts them. The two
  generations were measured with different tools, so the 1.6-2.0 GB and 292 MB figures cannot be
  compared directly.

## 2. Budget per component

Sessions = 44 (the Air). "Ceiling" is the per-session retained-history share:
`min(1.5 GiB / 44, 64 MiB)` = 34.9 MiB.

| Component | Bound per session | At 44 sessions | Kind | Where |
|---|---|---|---|---|
| Retained history (full-replay text + images) | ceiling, text 16/17 and images 1/17 of it, text also 5,000 lines | **1.5 GiB aggregate** at rest | Bounded by design, fills with output | `terminal/preferences.rs:16,20,24`; `terminal/retained_history.rs:16,41,266`; `terminal/scrollback_budget.rs` |
| ... allocator overhead on top of it | per record: ~72 B `Record` in the `VecDeque`, malloc rounding, and before this change up to `len` of spare `Vec` capacity | not charged to the budget | Accounting gap (part fixed, see 3.3) | `terminal/retained_history.rs` `retain_unit` |
| ... in-flight unit | one unterminated unit, at most 16/17 of the ceiling | transient | Bounded | `terminal/retained_history.rs:266` doc |
| Screen mirror (libghostty, one per session) | 2,000 rows and `min(ceiling, 8 MiB)` of scrollback | <= 352 MiB | Bounded; compressed when idle | `terminal/screen_mirror.rs:30`; `terminal/output_hub.rs:1532` |
| Recovery ring (heap `RawLog`) | 512 KiB + 64 B header; allocated uninitialised, resident once written | <= 22 MiB | Bounded | `terminal/output_hub.rs:15`; `crates/ferryx-ptykeeper/src/rawlog.rs:154` |
| Keeper shared log mapped by a direct reader (macOS keeper sessions) | starts at 64 KiB, doubles up to 4 MiB; shared with the keeper | <= 176 MiB, counted in RSS when touched | Bounded | `crates/ferryx-ptykeeper/src/rawlog.rs:143,146`; `handoff.rs:184` |
| Output broadcast | 64 chunks per session; chunks are shared `Bytes`, so memory is held only while a slow receiver lags | transient | Bounded | `terminal/output_hub.rs:20` |
| Resize ledger | 4,096 points (ring) | ~100 KB each | Bounded | `terminal/output_hub.rs:21` |
| Reference-chat screen cache | one libghostty terminal per polled session, dropped 60 s after its last read. **Before:** 50,000 rows / 64 MiB scrollback. **After:** 2,000 rows / 8 MiB | before: up to 64 MiB per polled session; after: <= 8 MiB | Was effectively unbounded per polled session; fixed in 3.1 | `remote/reference_chat/screen_cache.rs:43`; `native_terminal/lifecycle.rs:164,177` |
| Reference-chat full read (transient) | a full attach copies the whole retained history twice (`history` plus `history_segments` copies) | up to ~70 MiB per read | Churn; the repeat case is fixed in 3.2 | `terminal/output_hub.rs:2138-2148` |
| Remote session input queue | 256 KiB | bounded | Bounded | `terminal/remote.rs:298` |
| Agent event bus | 256 observations, 32 input marks per session; per-session maps dropped on session removal | small | Bounded | `agent_control/events.rs:110,114,874` |
| Daemon remote events / budget events | broadcast 64 each | small | Bounded | `daemon/server.rs:4860`; `terminal/output_hub.rs:1213` |
| Stream attachment counts | entry removed when the last guard drops | small | Bounded | `daemon/server.rs:4548` |
| Foreground observer maps | pruned to live sessions every pass | small | Bounded | `daemon/server.rs:6615` |
| `daemon.perf` window | per-session map taken every 30 s | small | Bounded | `daemon/perf_counters.rs:89` |
| Pairing socket tickets | 256, expired ones purged on insert | small | Bounded | `remote/server.rs:270,343` |
| Reference control ledger | 4,096 records | small | Bounded | `remote/reference_chat/control.rs:57` |
| Daemon log | 1 MiB file x 3 generations, on disk | none in memory | Bounded | `daemon/logging.rs:15,17` |
| Terminal latency metrics | 4,096 samples | none in release | Debug builds with `FERRYX_TERMINAL_METRICS=1` only | `terminal/metrics.rs:6,58` |
| Machine delivery observer | append-only `Vec`s, never trimmed | n/a | Unbounded, but only built with `local-split-qa` | `remote/server.rs:3113` |
| Machine controllers | one entry per session that a remote device ever controlled, never removed | a few hundred bytes x sessions ever created | Grows with uptime, negligible; see 4 | `daemon/session_service.rs:939` |

Design ceiling for 44 sessions, without the screen cache: 1.5 GiB retained history + 352 MiB screen
mirrors + 22 MiB rings + up to 176 MiB of mapped keeper logs, about **2.0 GiB**, plus allocator
overhead and the process baseline. The 1.6-2.0 GB RSS of the old generations sits inside that
ceiling, and 2026.1212.1 had the same 1.5 GiB aggregate budget (without the 64 MiB per-session
cap), so **the source supports "the budget filled up", not a leak**. It does not prove it: see 5.

No `HashMap`/`Vec` in a production daemon path was found that is only ever inserted into, apart
from the negligible controller map, and no unbounded channel carries per-chunk data in production
(the unbounded channels in `terminal/remote.rs` are gated by `QueuePermits`, the others carry unit
signals or live only in tests). Per-client state is dropped on disconnect: attachment guards, the
remote controller lease (`drop(lease)` in `remote/server.rs`), socket tickets, and the agent bus.

## 3. What this lane changed

### 3.1 Reference screen cache mirrors are bounded like the hub mirror
`ReferenceScreenCache` keeps one reconstruction terminal per polled session for 60 s after its last
read. It was built with `RemoteTerminalMirror::new`, which inherits the native defaults of 50,000
rows and 64 MiB of scrollback, and a full replay feeds it the whole retained history (up to the
34.9 MiB ceiling). The cache only ever reads the bottom screen, so that scrollback was dead weight
of up to 64 MiB per polled session, outside every budget.

`RemoteTerminalMirror::for_screen_reads` (`remote/mirror.rs`) caps scrollback at the hub mirror's
2,000 rows and 8 MiB, and `full_replay` uses it. A resize pulls rows back only from the bottom of
scrollback, so the rendered screen does not change. Scrollable viewers (`ipc/terminal_grid.rs`,
private grid sockets) still use `new` and keep 50,000 rows.

### 3.2 Incomplete history no longer forces a full attach on every poll
A session whose history lost bytes (`publish_gap`, a handover or keeper gap) stays
`history_incomplete` until output contains a whole-screen reset (`ESC c`, `ESC [2J`,
`ESC [?1049h`; `terminal/output_hub.rs:32`). An agent TUI that draws in the main screen may never
send one. For such a session every
resume was classified `Discontinuous`, so every poll made a full attach (two copies of the whole
retained history) and built a new terminal, only to render the same gapped, empty screen, because
`replay` feeds nothing without whole history. The Air run shows this pattern: `screen_full`
225-249 per 30 s, each equal to `screen_discontinuous` (`task-14-air-raw3/daemon.log.tail`).

Now, when the cached read was gapped and the resume still reports incomplete history, the cache
serves the cached snapshot, counts `screen_unchanged` and moves its cursor
(`remote/reference_chat/screen_cache.rs:186`). The next whole-screen reset completes the history,
and the following read is a full replay again.

### 3.3 Closed retained text records release their spare capacity
Text units are assembled a slice and a byte at a time, and the open record grows by coalescing, so
each record's `Vec` could hold up to its own length again as spare capacity. The budget charges
`len`. Once a record can no longer grow (a new record follows it, or `seal`), its buffer is now
shrunk to fit (`terminal/retained_history.rs`, `retain_unit` and `seal`). Only the single open
record per session keeps slack.

### Tests added
- `remote::mirror::tests::a_screen_read_mirror_bounds_its_scrollback_like_the_hub_mirror`
- `remote::reference_chat::screen_cache::tests::a_cached_reconstruction_bounds_its_scrollback_like_the_hub_mirror`
- `remote::reference_chat::screen_cache::tests::incomplete_history_reads_reuse_the_gapped_screen_until_a_reset`
- `terminal::retained_history::tests::closed_text_records_keep_no_spare_capacity`

## 4. Found and left alone

- **Per-record overhead is not charged to the budget.** Records coalesce only within one published
  chunk, so there is one record per PTY read. Agent TUIs write many small chunks, and a 100-byte
  chunk costs about 72 B of `Record` plus malloc rounding beside its payload. A session at its
  ceiling can therefore hold noticeably more than the ceiling. Charging a per-record constant in
  `RetainedHistory::evict` would close this, but it changes eviction points that many tests pin
  byte-for-byte, so it needs its own lane and a gate run.
- **The 1.5 GiB default is a large share of an 8-16 GB laptop.** `MAX_CONCURRENT_SESSIONS` (192) is
  derived from it, so lowering the default also lowers admission. A budget scaled to physical
  memory would need a product decision. `FERRYX_SCROLLBACK_BUDGET_BYTES` already lowers it per
  deployment.
- **`machine_controllers` keeps one entry per session id for the daemon's lifetime.** Removing it on
  session end would reset the controller generation to 1, and the stale-socket fence compares
  generations, so a removal needs a different fence first. The cost is a few hundred bytes per
  session ever controlled.
- **Every screen-cache read counts as a focus event** (`subscribe_with_sequence` calls
  `note_session_focus`), so polled sessions are evicted last. This changes which session loses
  history first, not how much is kept.

## 5. What needs a real long-uptime measurement

The source bounds above say what the daemon may hold; they do not say what the 1.6-2.0 GB was. To
settle it on the Air with 2026.1213.91 or later:

1. Record `footprint -p <daemon pid>` (or the `sample` header) and `vmmap --summary <pid>` at launch,
   then every 2 h for 48 h, with the session count and the `memory_pressure` level at each point.
   RSS alone is not enough (section 1).
2. At each point, also record the sum of `retained_bytes` across sessions (the budget's own
   accounting) so footprint minus accounted history shows the overhead and anything unaccounted.
3. Capture one `vmmap` with `MallocStackLogging` (or `leaks --list`/`heap`) near the end, to
   attribute the malloc zones to retained history, Ghostty pages and transient attach buffers.
4. Run one sample through a handover and one through a remote-client reconnect storm, the two events
   in the 13:31Z-16:25Z window, and compare the footprint before and after each.

Expected result if the budget explanation holds: footprint climbs toward roughly 2 GiB as sessions
produce output and then flattens; it should not keep growing once every session is at its ceiling.
