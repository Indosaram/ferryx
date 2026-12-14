# Air 데몬 부하: 남은 원인과 구현 계획

- 대상: indos-MacBook-Air (M5, 16 GB), Ferryx **2026.1213.1**
- 실측: 2026-12-13 08:00~08:25 KST, Air에서 `ps`·`top`·`sample`·로그 읽기만 수행. 프로세스와 설정은 건드리지 않았다.
- 코드 기준: `origin/main` (`4f5554786`). 아래 줄 번호는 모두 이 커밋 기준이다. 로컬 `main`은 244커밋 뒤처져 있으므로 작업 전 최신화가 필요하다.
- 선행 문서: [`../air-frontend-stall-2026-12-12/FIX_PLAN.md`](../air-frontend-stall-2026-12-12/FIX_PLAN.md). 그 문서의 P0~P2는 `bda3cab6c`로 1213.1에 들어갔다. 이 문서는 그 뒤에도 남은 것만 다룬다.

## 1. 현재 상태

1213.1로 WebView 포화는 해소됐다(프론트엔드 dispatch 30초에 6~11건, long task 0건). 남은 부하는 데몬 쪽이다.

| 항목 | 값 |
|---|---|
| 구 데몬 2026.1207.1 (pid 12551) | CPU 130~160%, 메모리 2.4 GB, SSH 세션 보유 |
| 새 데몬 2026.1213.1 (pid 43288) | CPU 135~210%, 메모리 1.7 GB |
| 구 데몬 2026.1212.1 (pid 21987) | CPU 4~45%, 메모리 1.2 GB, SSH 세션 보유 |
| 구 데몬 2026.1208.2 (pid 12810) | 유휴, 자식 프로세스 없음 |
| 스왑 | 5.1 GB 중 3.8 GB 사용 |
| `terminal_remote_status` emit | 30초에 3,900~9,500건, 4.6~8.9 MB (시간이 갈수록 증가) |
| `cmd_terminal_remote_retry` | 30초에 15~21회, 지속 |
| `cmd_terminal_remote_status` | 30초에 33~45회, 지속 |
| `cmd_agent_acknowledge_outcome` | 30초에 38~39회, 지속 |
| `cmd_switch_debug_log` | 30초에 180~370회 |
| handover 로그 | `retained=14`, `predecessors=3` |

`sample` 결과:

- 구 데몬 12551: `attach_remote_with_sequence_ranges` → `attach_snapshot_with_generation_ranges` → `strip_replay_queries` → `query_spans`. attach 스냅샷을 반복 생성한다.
- 새 데몬 43288: `recvfrom` → base64 `internal_decode` → `RemoteTerminalMirror::feed_segments` → `ghostty_terminal_vt_write`, 호출 지점은 `snapshot_reference_screen_segments`. 구 데몬에서 받은 히스토리를 반복 재생한다.

## 2. 원인과 코드 위치

### C1. 구 데몬 세션의 RemoteStatus가 걸러지지 않는다

1213.1의 중복 제거는 두 곳에만 있다. 새 데몬이 직접 소유한 세션의 notify(`terminal/remote.rs`)와 스트림 기록(`daemon/server.rs:4683` `StreamStatusSource::Remote`)이다.

구 데몬이 쥔 세션은 다른 경로로 온다. `daemon/proxy.rs:401` `attach_and_stream`이 구 데몬의 스트림 줄을 읽어, `AgentState`와 `Exit` 외에는 그대로 클라이언트에 쓴다(`:553` 부근의 `_ =>` 분기). 구 데몬은 출력 청크마다 `RemoteStatus`를 내는 옛 코드이므로 전부 통과한다. 앱 쪽 `native_terminal/surface_host.rs:5845`도 받은 프레임마다 `terminal_remote_status`를 emit한다.

프론트엔드가 버리므로 화면은 멀쩡하지만, 초당 130~315건의 직렬화·IPC·JS 평가 비용은 그대로다.

### C2. 구 데몬 attach가 매번 전체 히스토리를 옮긴다

`proxy.rs:562` `attach_session`은 구 데몬에 `binary_output: false`로 붙는다(`:574`). 히스토리가 JSON 안의 base64로 오고, 새 데몬이 통째로 디코드한다.

화면 읽기 캐시(`remote/reference_chat/screen_cache.rs`)는 재개 attach가 전체 히스토리로 응답하면 `Resume::Whole`로 분류해 매번 전체를 다시 재생한다(`:142`, `:232`). 구 데몬 세션에서 이 분기가 걸리면 캐시가 사실상 무력해진다.

**미확정**: 이 attach를 누가 반복 유발하는지는 특정하지 못했다. 후보는 셋이다.

1. C3의 재시도 루프
2. 데스크톱 chat lens의 프롬프트 조회(`remote/server.rs:10657` `desktop_reference_chat` → `reference_chat_prompt`)
3. supervisor 보유 기기(MacBook Pro)의 화면 읽기. Air는 standby다.

### C3. 프론트엔드 재시도 루프

`ui/src/lib/sshRecovery.ts:72` `rearm`이 `cmd_terminal_remote_retry`를 부른다. 30초에 15~21회가 20분 넘게 일정하게 유지되므로, 일부 세션이 `connected`에 도달하지 못하고 스케줄러가 계속 재무장하는 것으로 보인다. `cmd_terminal_remote_status`(probe)와 `cmd_terminal_list`도 같은 주기로 따라 돈다.

`cmd_agent_acknowledge_outcome`도 30초에 38~39회로 일정하다(`ui/src/App.tsx:1917`, `ui/src/components/NativeTerminalPane.tsx:1388-1425`). 같은 세션에 대한 ack가 성공하지 못해 반복되는 것으로 추정한다.

**미확정**: 어느 세션인지, 구 데몬 소유 세션인지 확인하지 못했다.

### C4. drain을 모르는 구 데몬은 비울 방법이 없다

협조적 drain(`src-tauri/src/daemon/retained_recovery.rs:144` `drain_retained_session`, 요청 `ReleaseRetainedSession`)은 `77ca4b563`으로 1213.1에 처음 들어갔다. `v2026.1212.1` 이하 태그에는 이 요청이 없다. 그래서 1207.1과 1212.1 데몬은 요청을 거절하고, 세션이 끝날 때까지 남는다.

구 데몬이 죽은 뒤의 복구 경로는 이미 있다(`retained_recovery.rs:91` `recover_retained_session`: `confirmed_dead()` 확인 → 저장된 descriptor로 복원 → 원격 PTY에 재접속). 없는 것은 "살아 있는 pre-drain 구 데몬을 안전하게 내리는" 절차다.

1213.1 → 다음 버전의 drain이 실제로 구 데몬을 비우고 종료시키는지도 실기기에서 확인된 적이 없다.

### C5. 디버그 로그가 건당 invoke

`ui/src/lib/switchDebug.ts:147`이 로그 한 건마다 `cmd_switch_debug_log`를 호출한다. 대기열 상한(64)은 있지만 묶음 전송은 없다.

### C6. (부차) 오프라인 paired host 재시도

`daemon.log`에 `relay refused the egress session allocation ... MACHINE_OFFLINE`가 분당 4건씩 한 기기(`36b219b4…`)에 대해 반복된다. 부하는 작지만 백오프가 없다.

## 3. 작업 계획

효과와 위험 순이다. W0는 나머지의 전제다.

### W0. 원인 귀속 계측

C2와 C3의 유발자를 수치로 확정한다. 코드 변경은 카운터 추가뿐이다.

- 새 데몬: `LegacyPeer::attach_session`과 `attach_and_stream` 호출 수를 호출자 태그(`reference_screen`, `remote_gateway`, `desktop_attach`, `recovery`)와 세션별로 센다. 스냅샷 바이트 수도 함께.
- 새 데몬: `ReferenceScreenCache::read`의 결과 분류(`Unchanged`/`Delta`/`Whole`/`Discontinuous`)별 건수, 요청 경로(HTTP 라우트, desktop lens, control pane)별 건수.
- 프론트엔드: `rearm` 호출을 세션 id·직전 상태·`blockedReason`과 함께 `app.perf.frontend`에 요약. `acknowledgeAgentOutcome`도 세션별 호출 수와 실패 코드.
- 기존 `app.perf.webview_traffic`은 invoke 목록이 12개에서 잘린다(`truncated: true`). 상한을 올리거나 상위 N개 + 나머지 합계로 바꾼다.
- 출력은 기존 `ferryx-switch-debug.jsonl`과 `daemon.log`(30초 주기 요약 한 줄).

완료 기준: Air에서 10분 수집 후 "attach의 N%가 어느 호출자, 재시도의 N%가 어느 세션"이라고 말할 수 있다.

### W1. 구 데몬 RemoteStatus 중복 제거 (C1)

- `proxy.rs` `attach_and_stream`의 `_ =>` 분기에서 `RemoteStatus`를 따로 받아, 직전에 전달한 프레임과 `state`·`generation`·`failure`·`replay_gap`·descriptor(`remote_cursor` 제외)가 같으면 쓰지 않는다. 비교 로직은 `server.rs:4683`의 것을 함수로 뽑아 공유한다.
- 방어선: `surface_host.rs:5845`에서 세션별 직전 emit 값을 들고 같으면 emit하지 않는다. `sess.remote_generation` 갱신은 그대로 둔다.
- 반드시 통과해야 하는 것: 재연결 후 첫 프레임, `replay_gap` 변화, generation 증가, descriptor 식별 필드 변화.
- 테스트: 구 데몬 스트림 모의로 동일 status 1000줄 → 클라이언트 쓰기 1회. 상태 전이마다 정확히 1회. 출력·Gap·Exit 프레임 순서 불변.

기대 효과: `terminal_remote_status` emit이 상태 전이 수 수준(분당 한 자릿수)으로 떨어진다.

### W2. 재시도·ack 루프 차단 (C3)

W0 결과로 원인 세션을 확인한 뒤 진행한다. 방향은 정해져 있다.

- (Corrected 2026-12-14) Shipped: automatic SSH recovery pauses after 12 attempts (`SSH_AUTO_RETRY_LIMIT`) and the pane shows "Automatic reconnect stopped after 12 attempts." with an enabled Reconnect button. A status change, `connected` or the window `online` event resumes it. No per-session exponential backoff was added.
- (Corrected 2026-12-14) Not shipped: no daemon error code or new `blockedReason` for retries that cannot succeed; the 12-attempt pause covers that case.
- `acknowledgeAgentOutcome`: 같은 `(세션, episode)`에 대해 성공했거나 영구 실패 코드를 받은 뒤에는 다시 보내지 않는다. 일시 실패만 백오프로 재시도한다.
- 테스트: 영구 실패 세션에서 retry 호출이 상한 이후 0회. 정상 재연결 경로(끊김 → 복구) 회귀 없음. stale generation 차단 유지.

완료 기준: 유휴 상태에서 `cmd_terminal_remote_retry`와 `cmd_agent_acknowledge_outcome`이 30초에 0~2회.

### W3. 구 데몬 attach 비용 축소 (C2)

- 화면 읽기 캐시: `Resume::Whole`일 때 응답의 `history_end_sequence`가 캐시된 값과 같으면 재생 없이 캐시를 돌려준다. 다르면 지금처럼 전체 재생하되, 구 데몬 세션에는 최소 재조회 간격(예: 2초)을 둔다.
- `attach_session`의 스냅샷 전용 호출자(화면 읽기처럼 스트림이 필요 없는 경우)는 스냅샷만 받고 즉시 연결을 닫는 경로를 쓴다. 지금은 호출마다 스트림 릴레이 태스크가 뜬다.
- `binary_output: true`로 붙는 것은 구 데몬이 지원하는 프로토콜 버전일 때만 시도한다. 지원 여부는 핸드셰이크 버전으로 판단하고, 미지원이면 현재 JSON 경로를 유지한다.
- 테스트: 출력이 없는 구 데몬 세션을 100회 읽어도 터미널 재생 1회. 출력이 있으면 결과가 캐시 없는 읽기와 동일(기존 `screen_cache.rs` 테스트의 `uncached` 비교 방식 재사용).

W0에서 유발자가 C3로 확정되면 W2만으로 대부분 해소될 수 있다. 그 경우 W3는 첫 항목만 남긴다.

### W4. pre-drain 구 데몬 인수 (C4)

구 데몬 프로세스를 내리는 작업이므로 사용자 확인 없이는 실행하지 않는다. AGENTS.md의 "데몬을 강제 종료하지 않는다" 원칙의 예외로 다루며, 자동 실행은 넣지 않는다.

**먼저 검증할 것** (코드 작성 전):

1. 구 버전 데몬이 SIGTERM을 받으면 원격 PTY를 닫는가, 연결만 놓는가. 1207.1에 대응하는 소스에서 종료 경로를 읽어 확인한다. 로컬에는 `v2026.1203.1`과 `v2026.1212.1` 태그만 있으므로 1207.1 빌드 커밋(`d6fe99c6` 런타임 접미사)을 먼저 찾는다.
2. 원격 helper가 버전별 root로 따로 떠 있다(MacBook Pro에서 `r/2026.1207.1/…`, `r/2026.1211.x/…`, `r/2026.1213.1/…` 확인). 1207.1 helper가 쥔 PTY에 1213.1 데몬이 저장된 descriptor로 다시 붙을 수 있는지 확인한다.
3. 구 데몬에만 있는 스크롤백이 얼마나 유실되는지, 원격 helper 쪽 버퍼로 얼마나 복원되는지 측정한다.

**구현**:

- (Corrected 2026-12-14) Shipped as two requests, `ListPredecessors` and `RetirePredecessor { pid, start, confirm_sessions }`, behind capability `predecessorRetireV1`, unix and local socket only. The steps below still describe the retire order.
- 데몬: `TakeOverPredecessor { pid }` 요청을 추가한다. 순서는 다음과 같다.
  1. 해당 구 데몬의 모든 세션에 대해 `load_retained_source`가 성공하는지 확인한다. 하나라도 실패하면 아무것도 하지 않고 거절한다.
  2. `ReleaseRetainedSession`을 먼저 시도한다(지원하는 구 데몬이면 여기서 끝난다).
  3. 미지원이면 구 데몬에 종료 신호를 보내고 `confirmed_dead()`를 기다린 뒤, 기존 `recover_retained_session_locked`로 세션을 복원한다.
  4. 결과를 세션별로(복원됨 / 실패와 사유) 구조화해 돌려준다.
- 종료 신호와 liveness 확인은 플랫폼 모듈 뒤에 둔다. Windows는 세션 이전이 없으므로 이 요청을 `UNSUPPORTED`로 거절한다.
- (Corrected 2026-12-14) Shipped as Settings > General > "Older background services" with a Retire button per generation. The group is hidden when the daemon answers `UNSUPPORTED` (Windows or an older daemon).
- UI: 구 세대 데몬이 세션을 쥐고 있으면 설정 또는 상태 영역에 세대별 세션 수와 메모리를 보여 주고, "이 세대 정리" 버튼을 둔다. 확인 대화상자에 영향받는 탭 목록과 "원격 프로세스는 유지되고 탭이 잠깐 재연결됨"을 명시한다.
- 세션이 0인 구 데몬(지금의 1208.2)이 왜 스스로 종료하지 않았는지도 같이 확인한다. `check_retirement_if_empty`가 호출되지 않는 경로가 있으면 고친다.
- 테스트: 기존 `retained_recovery_tests.rs`, `ssh_survival_tests.rs`에 pre-drain 구 데몬 모의를 추가한다. descriptor가 하나라도 없으면 종료 신호를 보내지 않는지, 복원 실패 세션이 결과에 남는지 확인한다.

**Air 적용 순서**: 세션이 2개뿐인 1212.1(pid 21987)부터 실행해 탭 복귀를 확인하고, 그다음 1207.1(pid 12551)을 정리한다.

### W5. 디버그 로그 배치 (C5)

- (Corrected 2026-12-14) Shipped values: flush after 1000 ms or at 256 entries (the backend batch limit), pending cap 1024. The first cut used 250 ms / 32 / 64 and made 45-67 invokes per 30 s on the Air.
- `switchDebug.ts` sink를 250 ms 또는 32건 단위 묶음으로 바꾸고, `cmd_switch_debug_log_batch`(엔트리 배열)를 추가한다. 기존 단건 명령은 한 릴리스 동안 유지한다.
- 창이 닫히거나 숨겨질 때 남은 묶음을 flush한다.
- 테스트: 100건 연속 기록 시 invoke 4회 이하, 순서 보존, 대기열 상한 유지.

### W6. (선택) 오프라인 paired host 백오프 (C6)

`paired_host/secure_http.rs`의 mux 요청이 `MACHINE_OFFLINE`을 받으면 기기별 백오프(상한 5분)를 적용하고, 로그는 상태 전이 때만 남긴다.

(Corrected 2026-12-14) Shipped: a local `HOST_UNAVAILABLE` refusal for 5, 10, 20, 40, then 60 s (cap 60 s, not 5 min), WARN once per streak. A refusal more than 60 s after the last pause ended starts a new streak.

## 4. 진행 순서

| 단계 | 내용 | 데몬 세대 교체 | 비고 |
|---|---|---|---|
| 1 | W0 계측 | 필요 | Air에서 10분 수집 후 2~3단계 범위 확정 |
| 2 | W1, W5 | W1의 proxy 쪽은 필요, surface_host 쪽과 W5는 앱만 | 독립적이라 병렬 가능 |
| 3 | W2 | 구조화 오류 코드를 넣으면 필요 | W0 결과에 따라 범위 조정 |
| 4 | W3 | 필요 | W2 후에도 attach가 남을 때 |
| 5 | W4 검증 3건 → 구현 | 필요 | 사용자 확인 후에만 실행 |
| 6 | W6 | 필요 | 별도 릴리스 가능 |

1·2·3단계를 한 릴리스에 묶으면 다음 업데이트 한 번으로 CPU 부하 대부분이 빠진다. 이 업데이트에서 1213.1이 구 데몬이 되므로 drain의 첫 실기기 검증도 같이 된다.

## 5. 검증

합격 기준(Air, 워크스페이스 41개·세션 96개 상태):

- 유휴 시 데몬 전 세대 합계 CPU 20% 미만, 원격 출력 폭주 중 80% 미만
- `terminal_remote_status` emit이 상태 전이 수와 일치
- 유휴 시 `cmd_terminal_remote_retry`·`cmd_agent_acknowledge_outcome` 30초에 0~2회
- 구 데몬 `sample`에 `query_spans` 스택이 반복해서 잡히지 않음
- 업데이트 1회 뒤 구 세대 데몬이 drain으로 종료(세대 수 1)
- W4 실행 뒤 영향받은 탭 전부 재연결, 원격 에이전트 프로세스 유지

회귀: SSH 재연결, replay gap, stale generation 차단, paired/legacy 세션 복구, v5 로컬 PTY handover, 호스트 간 attention 격리.

빌드와 테스트는 `scripts/pick-build-host.sh`가 고른 원격 호스트에서 돌리고, macOS·Linux·Windows 세 플랫폼에서 같은 테스트를 통과시킨다.

## Corrections (2026-12-14)

This plan was written before implementation. Where it differs from what shipped on `perf/air-daemon-load-20261213` (`584ac94f6`), the shipped behavior is:

- W2: automatic SSH recovery pauses after 12 attempts and offers a Reconnect button. There is no exponential backoff and no new `blockedReason`.
- W3: legacy attaches keep `binary_output: false`; the binary-output item was not done.
- W4: retire is unix-only (Windows answers `UNSUPPORTED` and does not advertise the capability), runs only on the local owner socket, and uses `ListPredecessors` / `RetirePredecessor` instead of `TakeOverPredecessor`. The Settings group is hidden on `UNSUPPORTED`.
- W5: switch-debug batches flush after 1000 ms or at 256 entries, with a pending cap of 1024.
- W6: the offline backoff runs 5 s to 60 s, not up to 5 minutes.
- Not in this plan: an upgrade whose `CommitHandover` the predecessor refuses with `HANDOVER_BUSY` is requested again after 10/30/60 s, at most 3 times. The candidate records the outcome in `handover-outcome-<generation>.json`. Found on the Air, where 2026.1213.1 refused the dev generation's commit.
- The C4 reference now points to `src-tauri/src/daemon/retained_recovery.rs`.

Measured results are in [`RESULTS.md`](RESULTS.md).

## 6. 남은 불확실성

- C2의 유발자와 C3의 원인 세션은 추정이다. W0 전에는 W2·W3의 범위를 확정할 수 없다.
- `terminal_remote_status` 건수가 20분 사이 3,900 → 9,500으로 늘었다. 원격 출력량 증가 때문인지 다른 증폭이 있는지 구분하지 못했다.
- 새 데몬 메모리 1.7 GB의 내역(히스토리 버퍼, 미러 터미널, 디코드 버퍼)을 나눠 보지 않았다. CPU 수정 뒤에도 남으면 별도 조사가 필요하다.
- W4의 검증 3건 중 하나라도 부정적이면(구 데몬 종료 시 원격 PTY가 닫힘, 구 root helper에 재접속 불가) 강제 인수는 쓸 수 없고, 구 데몬은 세션이 끝날 때까지 두는 수밖에 없다.
