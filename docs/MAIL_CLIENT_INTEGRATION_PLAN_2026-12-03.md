# Maho Mail 전체 통합 계획 (백엔드 + UI + hub 수집)

작성일: 2026-12-03 · 기준: ferryx `d4fe3d6e4`, 원본 `Project-Maho/maho-browser@c2830251`
이 문서는 `MAIL_MULTIACCOUNT_INTEGRATION_2026-12-03.md`의 §4(zele 유지안)와 §6 옵션 A를 대체한다.

## 0. 결정 사항 (소유자 확정, 2026-12-03)

| 항목 | 결정 |
|---|---|
| UI 위치 | 새 pane 종류 `"mail"` (터미널·브라우저와 같은 분할·DnD·레이아웃 복원) |
| hub 수집 | zele를 걷어내고 mail-core로 전환 |
| 기존 데이터 | `app.mahomail.mail/maho_mail.db`(4,439건)를 1회 가져오기 |
| 범위 | mail-core 전체(메일, 캘린더, S/MIME·PGP, AI, OTP, 예약 발송) |

## 0.1 목표 경험: Roost Mail 수준

도달 기준은 [Roost Mail](https://roostmail.app/)(macOS SwiftUI 앱, 1.6.4, 이 Mac의 `/Applications/Roost.app`)이다. Roost는 서드파티 상용 앱(서명 팀 `NYL8U8ZXUV`)이라 코드·디자인 자산은 가져오지 않고, **기능과 동작만 기준으로 삼는다.** 구현 재료는 maho mail이다.

maho mail 원본(`api/index.ts` export 163개, mojom 177개, 컴포넌트 87개)과 Roost 기능 목록을 이름 단위로 대조했다. "있음"은 해당 API·컴포넌트가 존재한다는 뜻이고, 동작 품질은 M2에서 확인한다.

| Roost 기능 | maho mail | 판정 |
|---|---|---|
| **모든 계정을 한 목록으로(계정 색 줄 표시)** | `listEmails(accountId, folderId, …)`가 계정·폴더 필수. `Sidebar.tsx`에 통합 받은편지함 없음 | **없음 — 핵심 결손.** 백엔드에 계정 횡단 목록 쿼리, UI에 "All inboxes"와 계정 색 추가 |
| 계정별 색, 별칭("Shop"), 순서 끌어 바꾸기, 폴더 고정 | 색 관련 코드만 일부 | 대부분 신규 |
| 받은 편지함 계정으로 답장(From 자동 선택) | `getReplyContext` | 있음, 확인 필요 |
| 보내기 실행 취소 | `UndoSendToast`, `scheduleSend` | 있음 |
| 보관·삭제 5초 실행 취소, 오프라인 outbox | `listOutbox`/`flushOutbox`, `flushPendingMutations`/`listPendingMutations` | outbox 있음. 보관·삭제 지연은 확인 필요 |
| 나중에 답장(시간 지정), 답장 없으면 알림 | `snoozeEmail`, `setReminder` | 있음 |
| 예약 발송("fri 3pm" 자연어) | `scheduleSend` | 있음, 자연어 입력은 확인 필요 |
| 원클릭 구독 취소 | `organize_api.rs`에 unsubscribe | 있음 |
| 대화 음소거 | `muteThread` 외 4개 | 있음 |
| 발신자 차단 | 없음 | **없음** |
| 템플릿, 계정별 여러 서명 | `listTemplates`·`listSignatures` 외 | 있음 |
| 전 계정 로컬 검색, `from:`·`is:`·`has:` 연산자, 서버 측 과거 메일 검색 | `searchEmails`, FTS(`services/search.rs`), `saveSearch` | 로컬 있음. 전 계정 동시·서버 검색은 확인 필요 |
| 번역, 한 줄 요약 | `translateText`, `getEmailSummary` | 있음 |
| 메일에 질문하고 근거 메일 표시(⌘J) | `naturalLanguageSearch`, `*AgentSession*` | 있음. 단 기존 DB 기록상 "메일을 열어볼 수 없다"고 실패한 적 있음 → 근거 인용까지 재구현 |
| 문장 다시 쓰기(짧게·친근하게·격식·문법) | `adjustTone`, `ToneAdjustButton` | 있음 |
| 몇 단어로 답장 전체 작성 | `getReplyDraft` | 있음 |
| 자체 AI 키(Claude·OpenAI·OpenRouter·Ollama) | `ai_api.rs` 프로바이더 Anthropic·Ollama·OpenRouter | 있음. ferryx 모델 설정에 연결 |
| **AI 앱(Claude·Codex 등)이 체크한 계정만 검색·읽기·초안, 발신·이동·삭제 불가** | 없음(Roost는 `mcp.sock`으로 제공) | **없음.** ferryx는 hub MCP가 있으므로 `mail` 툴에 계정 허용 목록과 열람 기록을 붙여 M4에서 구현 |
| 인증 코드·로그인 링크를 화면 상단에 표시, 복사 | `extractOtp`, `otp/` 모듈 | 추출 있음. 표시는 ferryx 알림으로 신규 |
| 메뉴 막대 안 읽은 수, Dock 배지 | `useTrayBadge` | ferryx `notification/`으로 재구현 |
| 메일 옆 노트 | 없음 | **없음** |
| 캘린더(iCloud·Google·Outlook), 초대 응답 | `calendar_api.rs`, 캘린더 컴포넌트 14개 | 있음. iCloud(CalDAV)는 확인 필요 |
| 추적기 차단, 원격 이미지 기본 차단, 스크립트 금지 | `utils/trackerBlocker.ts`, `sanitizeHtml.ts` | 있음 |
| 단일 키 단축키, `?` 도움말, Gmail 키 배치 | `useHotkeys`, `ShortcutCheatsheet` | 있음, 키 배치는 확인 필요 |
| 최근 90일 + 안 읽음·깃발 과거분만 동기화 | `sync.rs`·`backfill.rs` 정책 미확인 | 확인 필요 |
| 음성 받아쓰기(오른쪽 ⌘) | 없음 | 범위 밖(나중) |

Roost에 없고 ferryx에서만 가능한 것: hub 분류(소유자/봇/FYI)와 요약 브리핑, 터미널 pane 옆에 메일 pane, 원격 웹 클라이언트, Windows·Linux(Roost는 macOS 전용).

## 1. 원본 구성 (실측)

| 부분 | 원본 경로 | 규모 | ferryx에서 |
|---|---|---|---|
| 도메인 라이브러리 | `maho/mail-core/vendor/maho-core` | 40파일 · 370KB. IMAP(`imap` 2.4)·SMTP(`lettre` 0.11)·자격증명 AES-256-GCM·스키마 v25~v52·검색·오프라인 큐 | 그대로 복사 |
| 백엔드 | `maho/mail-core` (`maho-mail-ffi`) | 73파일 · 1.4MB. `extern "C"` 161개 | C ABI를 걷어내고 Rust API로 |
| Chromium 연결부 | `maho-chromium/browser/mail_helper`, `ui/webui/maho_mail` | 36+파일 C++. `maho_mail_helper_main.cc`가 명령→FFI 매핑 | 가져오지 않음. 매핑만 Rust 디스패처로 옮긴다 |
| UI | `maho-chromium/browser/resources/maho_mail/react` + `maho_common/react` | 158파일 · 1.2MB + 공용 38 + 온보딩 17. 컴포넌트 87, 훅 33 | 복사, 전송층 2파일만 교체 |
| UI↔백엔드 계약 | `maho_mail.mojom-webui.js.d.ts` | PageHandler 메서드 177개, 모두 `{ok, resultJson}` 반환 | 하나의 Tauri 명령으로 |

UI의 백엔드 호출은 `react/api/index.ts`(export 163개) 한 곳에 모여 있고, 그 파일은 `handler`(`mojo_client.ts`)와 `callbackRouter`(`events.ts`)만 쓴다. 주석 그대로 "Tauri 반환 형식에 맞춘" 래퍼라서, 이 UI는 원래 Tauri 앱(`mahomail`)의 UI를 Chromium으로 옮긴 것이다. 따라서 Tauri로 되돌리는 비용이 낮다.

## 2. 목표 구조

```
ui/src/mail/                 maho_mail/react + maho_common/react 복사본
   mailTransport.ts          mojo_client.ts 대체: handler.X(json) → invoke("cmd_mail_call")
   events.ts                 callbackRouter → Tauri 이벤트 "mail://event"
      │ Tauri IPC
src-tauri/src/ipc/mail.rs    cmd_mail_call(method, argsJson) → 데몬으로 전달
      │ UDS (DaemonRequest::Mail)
ferryx --daemon
   crates/ferryx-mail        mail-core 이식본: dispatch(method, args) + sync/backfill/IDLE 워커
   crates/ferryx-mail-core   vendor/maho-core 이식본: DB·IMAP·SMTP·자격증명
   crates/ferryx-hub         새 메일 이벤트 → inbox_items (zele 대체)
<data>/mail/mail.db          plain SQLite(WAL) + 필드 단위 AES-256-GCM
```

**메일 런타임은 데몬이 소유한다.** 이유:
- hub가 `ferryx-cli --daemon` 안에서 돈다(`hub_runtime.rs:1`). 앱 창이 닫혀 있어도 수집이 계속되려면 동기화 워커도 데몬에 있어야 한다.
- 동기화 워커는 계정당 하나여야 한다. 프로세스가 둘이면 IDLE 연결과 백필이 중복된다.
- 원격 웹 클라이언트(`RemoteApp`)가 나중에 같은 경로로 붙을 수 있다.

데몬 요청은 메서드마다 하나씩이 아니라 `DaemonRequest::Mail { method, args_json }` 하나로 둔다. 177개 메서드가 이미 JSON 입출력이라 디스패처 하나로 충분하다. 이벤트(새 메일, 계정 변경, 재인증 필요, 동기화 진행)는 데몬 이벤트 하나로 묶어 GUI에서 `mail://event`로 다시 내보낸다.

## 3. 단계

각 단계는 `/Volumes/T9-Mac/project/ferryx-wt/mail-integration-20261203` worktree에서 진행하고, 단계 끝마다 통과 조건을 도구 출력으로 확인한다.

### M0. 크레이트 이식과 빌드 게이트

1. `vendor/maho-core` → `crates/ferryx-mail-core`, `mail-core` → `crates/ferryx-mail`. 파일마다 원본 경로 헤더 주석, `docs/browser/maho-source-manifest.json`에 행 추가(`owner-granted-copy`).
2. **SQLite 버전 맞추기 (차단 요인).** ferryx는 `libsqlite3-sys 0.30.1`(`rusqlite 0.32.1` + `sqlx-sqlite 0.8.6`)이고 mail-core는 `rusqlite 0.33` → `libsqlite3-sys 0.31.0`이다. `links = "sqlite3"` 때문에 한 빌드에 둘이 공존할 수 없다. mail-core를 `rusqlite 0.32` / `r2d2_sqlite 0.25`로 내린다. 0.32↔0.33 API 차이는 작지만 컴파일로 확인해야 한다.
3. `build.rs`의 cbindgen과 `staticlib` 산출물 제거. `GMAIL_CLIENT_ID` / `OUTLOOK_CLIENT_ID` 빌드 시 주입은 유지한다.
4. `legacy-ffi`·`keyring` 기능은 가져오지 않는다.

통과: `cargo check` (기본 기능) + `--no-default-features` 헤드리스 빈 3개, `cargo test -p ferryx-mail -p ferryx-mail-core` 원본 테스트 전부 통과.

### M1. Rust API와 데몬 연결

1. `extern "C" fn MahoMailX(..., cb, user_data)` 161개를 `fn x(ctx, args) -> Result<Value>`로 바꾼다. 콜백·`catch_unwind`·`CStr` 변환은 사라진다.
2. `dispatch(method: &str, args: Value)`를 만든다. 매핑 원본은 `maho_mail_helper_main.cc`의 `if (command == "...")` 블록과 mojom 177개다. 매핑 표를 테스트로 고정한다(mojom 메서드 이름 전부가 디스패처에서 `unknown method`가 아니어야 한다).
3. 전역 상태(`state::set_ctx`, 전용 tokio 런타임)를 데몬의 런타임과 수명에 맞춘다. 동기식 DB·IMAP 호출은 `run_blocking` 규칙을 따른다.
4. 키: 원본은 Chromium OSCrypt가 `credential_key`를 주입했다. ferryx는 vault와 같은 OS 키스토어에 32바이트 키를 둔다. `sqlcipher_key` 필드는 원본에서도 이미 쓰지 않으므로 제거한다.
5. `DaemonRequest::Mail`, 메일 이벤트, `cmd_mail_call` Tauri 명령. 오류는 구조화된 `{ code, message, details }`로 낸다(문자열 매칭 금지 규칙).

통과: 데몬을 띄우고 `ferryx-cli` 또는 테스트 클라이언트로 `listAccounts`, `addAccount`(naver IMAP), `startAllAccountSync`, `listEmails`가 실제 결과를 낸다.

### M2. UI와 mail pane

1. `react/`와 `maho_common/react/`를 `ui/src/mail/`로 복사한다.
2. 교체하는 파일:
   - `mojo_client.ts` → `mailTransport.ts`. `handler`를 Proxy로 두고 `handler.listAccounts()` 같은 호출을 `invoke("cmd_mail_call", { method, argsJson })`로 보낸다. `api/index.ts`는 건드리지 않는다.
   - `events.ts`의 `callbackRouter.onX.addListener` → `mail://event` 구독.
   - Chromium 전용: `browser_translator.ts`(Chromium 번역 API) → mail-core AI 번역 경로, `useTrayBadge` → `src-tauri/src/notification` Dock 배지, `openExternal.ts`·`usePopoutWindow.ts` → Tauri opener와 창.
   - `bundle_react.mjs`의 Trusted Types 배너는 필요 없지만 `sanitizeHtml.ts`와 `trackerBlocker.ts`는 그대로 쓴다.
3. `PaneLeafKind`에 `"mail"` 추가. `"dag"`가 거쳐 간 지점을 그대로 따른다: `state/paneTree.ts`, `state/layoutSync.ts`(`SHARED_PANE_KINDS`, 직렬화), `lib/sessionPersistence.ts`, `lib/types.ts`(pane content), `state/layout.ts`, `components/TerminalSplitView.tsx`. 메일 pane은 DOM pane이라 네이티브 서피스 마스킹 대상이 아니다.
4. 열기 경로: 커맨드 팔레트 "Open Mail", 액티비티 바 아이콘, 새 메일 알림 클릭.
5. 테마: `theme/app.css`의 zinc 변수가 ferryx 전역 Tailwind 변수를 덮어쓰지 않도록 mail pane 루트에 범위를 둔다.

통과: 원본 vitest 스위트를 ferryx `bun run --cwd ui test`에 편입해 통과, `bun run --cwd ui build` 성공, 실제 앱에서 mail pane을 열고 계정 추가 → 목록 → 읽기 → 초안 저장 → 분할·이동·재시작 후 복원을 화면으로 확인(데스크톱과 좁은 폭).

### M3. 기존 mahomail DB 가져오기

원본 DB는 SQLCipher(스키마 v48, 2026-07-13)이고 ferryx는 SQLCipher를 링크하지 않는다. 원본의 `transfer.rs` `import_migration_archive`는 이전 앱이 만든 암호화 전송 아티팩트와 암호구를 요구하는데, 그 아티팩트는 없다. 그래서 2단계로 한다.

1. 일회성 스크립트 `scripts/import-mahomail.mjs`(Bun): 시스템 `sqlcipher`로 `sqlcipher_export`를 실행해 평문 사본을 임시 디렉터리에 만든다. 키는 `maho_mail.db.key`에서 읽고, 로그에 남기지 않는다.
2. `ferryx-mail`의 `import_legacy_plain(path, legacy_credential_key)`:
   - 평문 사본에 마이그레이션 v49~v52를 적용한다(코드에 이미 있다).
   - `encrypted_credentials`를 `.encryption_key`로 풀고 ferryx 키로 다시 암호화한다.
   - gmail 1,508행의 RFC2822 `date`를 ISO8601로 정규화한다.
   - `<data>/mail/mail.db`에 계정 단위로 병합한다. 같은 계정이 이미 있으면 `message_id`로 중복을 건너뛴다.
3. `app.mahomail.desktop` DB는 `.mail`과 856건이 겹치는 중복본이라 가져오지 않는다.
4. 원본 파일은 읽기만 하고 지우지 않는다.

통과: 가져온 뒤 `emails` 고유 `message_id` 4,396, 계정 2, `smart_category` 4,439, FTS `match 'security'` 127건이 원본 실측과 같다. naver 계정이 재로그인 없이 동기화를 시작한다.

### M4. hub 수집 전환과 zele 제거

1. `inbox_watch.rs`의 `fetch_mail_with("zele")`, `mail_watch_command`를 mail-core의 새 메일 이벤트(`RegisterNewMailCallback` 경로)로 바꾼다. 같은 데몬 안이라 프로세스 호출과 YAML 파싱이 사라진다.
2. `SourceItem.source_ref` = `{account_id}:{email_id}`. 링크는 Gmail이면 `?authuser=<email>`, 그 외는 ferryx mail pane 딥링크(`ferryx://mail/<account>/<email>`).
3. `mail_brief.rs` `read_mail`은 `source_ref`에서 계정을 꺼내 mail-core 읽기 API를 부른다.
4. 에이전트 `mail` 툴(`tools.rs`/`context.rs`): `list/search/read/draft`. 발신은 mail-core의 `agent_send_delay`(취소 가능한 지연 발송)를 hub 승인 원장 뒤에 둔다.
5. `effect.rs`의 `zele` 분기와 `OMON_MAIL_ACCOUNT`를 제거하고, 이미 쌓인 `inbox_items`의 `mail:<thread_id>` 행은 그대로 둔다(새 행과 id 형식이 달라 충돌하지 않는다).

통과: `cargo test -p ferryx-hub` 통과, 실제 데몬에서 두 계정 메일이 `inbox_items`에 계정별로 들어오고 같은 메일이 두 번 들어오지 않는다. 기존 `MAIL_MULTIACCOUNT` 문서의 D2·D3·D6·D7·D10이 재현되지 않는다.

### M4.5 Roost 수준 결손 채우기 (§0.1의 "없음")

1. 통합 받은편지함: `ferryx-mail`에 계정 횡단 `listAllInboxes(limit, offset)`(최신순, 계정 id 포함), UI 사이드바 "All inboxes" + 행마다 계정 색 줄.
2. 계정 표시 설정: 색, 별칭, 순서, 폴더 고정(`accounts` 표시 열 또는 앱 설정 테이블, mail-core 마이그레이션 v53+).
3. 발신자 차단, 메일 노트: 새 테이블과 UI.
4. 보관·삭제 5초 지연과 ⌘Z: `pending_mutations` 경로가 이미 지연을 지원하는지 확인하고, 없으면 그 큐에 지연을 둔다.
5. AI 앱 접근 범위: hub `mail` 툴과 MCP에 계정 허용 목록, 열람 기록(설정 화면에 표시), 초안 저장 허용 토글. 발신·이동·삭제는 노출하지 않는다.

통과: §0.1 표의 각 행을 실제 앱에서 한 번씩 조작해 확인하고 결과를 표에 기록한다.

### M5. 크로스플랫폼 마감

- S/MIME: macOS·Linux는 `openssl` 크레이트(시스템 OpenSSL 또는 `vendored`), Windows는 원본 `smime/windows.rs`(CNG). ferryx는 지금 rustls만 쓰므로 OpenSSL 의존이 새로 생긴다. 빌드 호스트 프로비저닝(`provision-linux-build-host.sh`)과 릴리스 런북에 반영한다.
- 알림 권한·배지: 원본 `_mac.mm`/`_win.cc` 대신 ferryx `notification/` 모듈.
- OAuth loopback 리다이렉트가 세 OS에서 동작하는지, 릴리스 빌드에 `GMAIL_CLIENT_ID`/`OUTLOOK_CLIENT_ID`가 들어가는지.
- 원격 웹 클라이언트에서 mail pane: 같은 `DaemonRequest::Mail`을 원격 게이트웨이로 노출. 별도 단계로 둔다.

## 4. 권리와 문서

- `docs/browser/MAHO_INTEGRATION.md`: 소유자 허가 표의 Source tree에 `maho/mail-core`, `maho-chromium/browser/resources/maho_mail`, `maho_common/react` 추가. "Not imported"에서 `mail` 제거.
- `.omo/plans/maho-browser-merge.md` 24행 "mail: Do not import" 결정을 이 문서로 대체한다고 기록.
- 원본 안의 서드파티(`maho_mail/bun.lock`의 npm 패키지, Rust 크레이트) 라이선스는 `THIRD_PARTY_NOTICES.md`에 추가.

## 5. 확인이 필요한 위험

| 위험 | 확인 방법 | 단계 |
|---|---|---|
| `rusqlite 0.33 → 0.32` 다운그레이드로 깨지는 API | `cargo check` | M0 |
| 데몬 프로토콜에 요청 종류를 추가할 때 버전 증가가 필요한지 (필요하면 데몬 재시작 = 모든 PTY 종료) | `src-tauri/src/daemon` 프로토콜 호환 규칙 확인 | M1 |
| mail-core의 전역 상태·자체 tokio 런타임이 데몬 런타임과 충돌 | 데몬 통합 테스트 | M1 |
| maho UI의 Tailwind·React 버전이 ferryx(React 18.3, Tailwind 3.4)와 다를 가능성 | 원본 `website/package.json` 확인 후 `bun run --cwd ui build` | M2 |
| 메일 HTML iframe(`srcdoc`)이 Tauri CSP에서 막힐 가능성 | 실제 앱에서 HTML 메일 렌더 | M2 |
| 시스템 `sqlcipher`가 없는 환경 | 가져오기는 데이터가 있는 이 Mac에서 1회만 실행 | M3 |
| OpenSSL 의존 추가로 Windows·Linux 빌드 비용 증가 | 원격 빌드 호스트에서 `cargo check` | M5 |
| 원본 AI 기능이 쓰던 `ai_configs`(localhost:8317, 죽은 설정) | 가져오지 않고 ferryx 모델 설정으로 다시 연결 | M3·M5 |

## 6. 하지 않는 것

- Chromium `mail_helper` C++(헬퍼 프로세스, 샌드박스, mojom) 이식.
- SQLCipher를 ferryx 바이너리에 링크하는 것.
- zele와 mail-core를 같이 운용하는 과도기 구성(M4에서 한 번에 전환).
