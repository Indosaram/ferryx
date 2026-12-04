# 다중 이메일 계정 운용 — 기존 메일 자산의 ferryx 통합 분석

작성일: 2026-12-03
대상 저장소: `/Volumes/T9-Mac/project/ferryx` (HEAD `cf2f3e16b`)
분석 방식: 코드 정독 + 실행 실측 (추정 없음, 모든 수치는 이번 세션 도구 출력 기준)

---

## 0. 결론 먼저

1. **ferryx는 메일 통합이 이미 절반 이상 끝나 있다.** zele CLI를 백엔드로 인박스 수집(실측 1,783건), 메일 요약 브리핑, 발신 승인 게이트, cron 연동까지 동작 중이다. 없는 것은 세 가지뿐이다 — ①계정 1개 고정 ②에이전트가 직접 부를 `mail` 툴 부재 ③발신하지 않는 초안 생성 경로(단, `zele draft create`는 이미 있고 승인 없이 동작한다 — D5).
2. **maho browser 쪽 "메일 작업"： 코드는 없지만 데이터는 있다(이전 판정 번복).** `~/code/project/maho`는 빈 껍데기(`wordlist.txt` 1개)이고 `MahoRD.app`의 `imap`/`smtp` 문자열 4건은 전부 X.509 상수라 **코드는 0줄**이다. 그러나 `app.mahomail.mail/maho_mail.db`(241MB)는 **sqlcipher로 정상 오픈**되며 4,439건의 실제 메일 본문·**현재도 로그인되는 naver IMAP/SMTP 자격증명**·`smart_category` 4,439건이 들어 있다(§2.5·§2.6). → **이식할 코드는 없고, 이관할 데이터는 있다.** (단 연락처 817건은 `emails`에서 전량 재생성되므로 이관 대상이 아니다 — §4.3)
3. **권고: zele를 유일한 메일 백엔드로 유지하고, ferryx 쪽 5개 지점만 고친다.** 새 크레이트·새 IMAP 클라이언트·브라우저 웹메일 자동화는 만들지 않는다. 변경량은 Rust 코드 약 115줄 + zele 필터 정규화 1곳, **DB 마이그레이션 0개**.
4. **선행 버그 2건이 다중 계정보다 급하다(신규 실측).** ①`MAIL_FILTER`의 `-category:`가 IMAP 계정에서 **본문 검색어로 새어 결과를 0건으로 만든다**. naver에서 `from:naver` 단독 60건 → `-category:promotions` 추가 0건. naver를 붙이는 순간 인박스 수집이 조용히 멈춘다(§3 D6). ②`after:<unix_timestamp>` 커서는 IMAP 번역기가 인식 못해 **조용히 무시**된다(무제한 반환, D7·D8). **이 둘을 고치지 않으면 계정을 늘려도 메일이 안 들어오거나 중복으로 들어온다.**
5. **naver 계정은 이번 세션에 실제로 zele에 등록해 검증했다.** 다중 계정 조회·계정 필터(Q1·Q2)는 **이미 통과**했다. 반면 본문 한글은 깨지고(D10) 필터는 미통과(§7). 되돌리기는 `zele logout freedom_zero@naver.com --force`.
6. **단, naver를 붙여도 `is:unread`로는 0건이다.** IMAP 직접 조회 결과 naver INBOX 2,626통 전부 SEEN(UNSEEN 0). 현재 `MAIL_FILTER`가 `is:unread` 전제라서 **naver는 필터 전략을 바꾸지 않으면 수집 대상이 없다**(D11). 다중 계정의 실제 가치는 **과거 4,396건 이력과 이미 분류된 `smart_category` 4,439건** 쪽이 크다(연락처 817건은 파생물이라 제외 — §4.3).

---

## 1. 이상 상태 정의

| 항목 | 이상 상태 (관찰 가능한 형태) |
|---|---|
| 계정 | Gmail/IMAP 계정 N개를 등록하면, 인박스 수집·검색·요약이 **계정 구분 없이 하나의 목록**으로 들어온다. 각 항목은 어느 계정으로 왔는지 식별 가능하다. |
| 조회 | 에이전트가 "안 읽은 메일 봐줘"에 대해 계정별/통합 목록을 즉시 낸다. |
| 분류 | 수집된 메일이 소유자/봇/FYI/무시로 분류되고, 요약 브리핑이 붙는다. (현재 동작 유지) |
| 초안 | `zele draft create`로 발신 없이 초안을 저장한다. 이 명령은 **이미 Effect::Read로 분류되어 승인 없이 실행된다**(실측). |
| 발신 | 실제 발송은 오직 소유자가 명시적으로 지시했고, 승인 원장(ledger)을 통과했을 때만 일어난다. 에이전트 툴 표면에는 `send`가 없다. |
| 실패 | zele 인증 만료·경로 소실 시 조용히 0건이 되지 않고 경보가 뜬다. |

---

## 2. 현재 상태 — 실측

### 2.1 ferryx 메일 파이프라인 (이미 가동 중)

| 구성요소 | 파일 | 실측 동작 |
|---|---|---|
| 인박스 폴링 | `crates/ferryx-hub/src/inbox_watch.rs:697` `fetch_mail_with()` | `zele mail list --folder inbox --account <A> --filter "is:unread -category:promotions -category:social" --limit 100` |
| 실시간 감시 | `inbox_watch.rs:399` `mail_watch_command()` | `zele mail watch --interval 60 --folder inbox --account <A> --filter <동일>` |
| 출력 파서 | `inbox_watch.rs:608` `decode_structured_output()` | JSON → NDJSON → YAML 3단 폴백. zele는 YAML로 응답 |
| 요약 브리핑 | `mail_brief.rs:54` `read_mail()` | `zele mail read <thread> --account <A>` → 배경 모델이 요약 |
| 발신 게이트 | `effect.rs:797` | `send`/`reply`/`forward` 포함 시 `Effect::ExternalSend` + 수신자 추출 |
| 계정 설정 | `~/.ferryx/hub/env` | `OMON_MAIL_ACCOUNT=freedomzero91@gmail.com` (단일 문자열) |
| 적재 테이블 | `migrations/0003_parity.sql:309` | `inbox_items` — `UNIQUE(source, source_ref)` |

**가동 증거** (`~/.ferryx/hub/hub.sqlite` 직접 조회):

```
source     count(*)   max(received_at)
kakao        13496    2026-12-03T00:41:46
mail          1783    2026-12-03T00:20:07
imessage       890    2026-12-02T13:30:48
github         246    2026-12-02T15:43:58
cron           162    2026-12-02T01:00:18
slack           52    2026-10-23T23:18:19
```

최근 수집된 메일 3건(실제 행): `Security alert`, `중소기업현황시스템 임시비밀번호 발급`, `중소기업현황시스템 아이디전송`.

→ **zele 호출·YAML 파싱·DB 적재·요약까지 전 구간이 현재 살아 있다.** 새로 만들 필요가 없다.

### 2.2 다중 계정 관점의 결손 3개 (코드 실측)

**(a) 계정이 단일 문자열로 고정**

`inbox_watch.rs:115`:

```rust
pub fn mail_account_from(raw: Option<&str>) -> Option<String> { ... }   // Some/None만
pub fn mail_account() -> Option<String> { ... }                        // 단일 계정
```

사용처 3곳(`inbox_watch.rs:736`, `:1146`, `mail_brief.rs:55`)이 모두 `Option<String>` 하나를 받는다. 계정 2개를 넣을 자리가 타입에 없다.

**(b) `inbox_items`에 계정 컬럼이 없다**

`migrations/0003_parity.sql:309`:

```sql
CREATE TABLE IF NOT EXISTS inbox_items (
    id TEXT PRIMARY KEY,
    source TEXT NOT NULL CHECK(source IN ('mail','kakao','discord','imessage','cron','slack','github')),
    source_ref TEXT NOT NULL,      -- 메일은 thread_id만 들어간다
    ...
    UNIQUE(source, source_ref)
);
```

`inbox_sources.rs:425`에서 `source_ref: id.to_owned()` — Gmail thread id만 저장한다. 그리고 `inbox_sources.rs:58`이 행 id를 `format!("{}:{}", item.source, item.source_ref)`로 만드니, 결과적으로 **행 id가 `mail:<thread_id>`** 가 된다.

계정 2개를 붙이면 두 가지가 깨진다:

1. `INSERT OR IGNORE`(`:98`) — 두 번째 계정의 같은 thread_id는 `UNIQUE(source, source_ref)`에 걸려 **조용히 무시**된다(`rows_affected() == 0`).
2. 그보다 먼저, `:59-95`의 메일 전용 분기가 기존 행을 찾아 **UPDATE로 덮어쓴다**. 즉 2번째 계정 메일이 1번째 계정 메일 행을 덮어써 제목·발신자가 뒤바뀐다. 이건 유실보다 나쁘다 — 데이터가 섞인다.

기존 1,783건의 `source_ref`에는 `:`가 **0건**이므로, 계정 접두사를 붙여도(`{account}:{thread_id}`) 기존 행과 충돌하지 않는다(실측).

**(c) 링크가 첫 계정(`u/0`) 고정**

`inbox_sources.rs:431`:

```rust
link: Some(format!("https://mail.google.com/mail/u/0/#all/{id}")),
```

계정이 2개 이상이면 두 번째 계정 메일의 링크가 **엉뚱한 계정의 메일함**을 연다.

### 2.3 에이전트가 메일에 접근하는 경로 (실측)

| 표면 | 내용 | 메일 접근 |
|---|---|---|
| `tools.rs:11` `NAMES` | `browser, cron, file, mcp, message_context, skills, terminal, web` | **없음** |
| `context.rs:2` `TOOLS` | 동일 8개 | **없음** |
| `tools.rs:23` `dispatch()` | 위 8개 + `memory` 분기 | **없음** |
| `mcp.rs` 툴 | `agents.list/read/wait/send/answer/stop`, `chat.reply`, `cron`, `deploy` | **없음** |
| 인박스 감시자 | 백그라운드 수집 + 경보 | 있음(단방향 push) |

즉 에이전트는 **메일이 도착하면 알림을 받지만, 능동적으로 "지난주 그 메일 찾아줘"를 할 수단이 없다.** `terminal` 툴로 `zele`를 직접 부를 수는 있으나, 그러면 매번 명령 문자열을 조립해야 하고 YAML 파싱을 모델이 떠안는다.

### 2.4 zele 자체는 이미 다중 계정을 지원한다 (실측)

| 항목 | 실측 결과 |
|---|---|
| 버전 | 0.8.0 (`~/.bun/bin/zele` → `dist/cli.js`) |
| DB | `~/.zele/sqlite.db` 291MB, Thread 4,479건 (이번 세션 직접 `count(*)`) |
| 계정 테이블 | `Account` PK `(email, appId)` — **이미 다계정 구조** |
| 스레드 테이블 | `Thread` FK `(email, appId)`, `UNIQUE(email, appId, threadId)` |
| 계정 필터 | `--account` repeatable, 생략 시 **전 계정 병합**(`src/commands/mail.ts:4,132,186`) |
| 계정 표시 | `clients.length > 1`이면 각 항목에 `account` 필드 자동 출력 |
| 로그인 경로 | google OAuth / microsoft OAuth(Thunderbird client ID) / imap·smtp 비밀번호 |
| 초안 | **`draft create`** / `draft list` / `draft get` / `draft send` / `draft delete` (IMAP도 지원) |
| 현재 인증 | **2계정** — `freedomzero91@gmail.com`(google, `gmail,calendar,smtp`) + `freedom_zero@naver.com`(imap_smtp, `imap,smtp`) |

> **정정**: 이전 판은 `mail send --draft`를 전제로 분석했으나, `mail send`에 `--draft` 옵션은 **존재하지 않는다**(`--help` 전수 확인). 초안은 별도 서브커맨드 **`zele draft create`** 가 담당하며 IMAP도 지원한다(`imap-smtp-client.ts:1123` `createDraft`, `:1256` `createDraftReply`, `:1337` `createDraftForward`). 이전 판의 "`--draft` 오분류" 진단은 **전제부터 틀렸다**.

→ **다중 계정 확장은 zele 쪽 작업이 아니라 ferryx 쪽 배선 작업이다.** zele는 계정을 추가하면 그대로 병합 조회해 준다.

### 2.5 maho 메일 자산 — **재사용 가능 (2026-12-03 재실측으로 이전 판정 번복)**

> **이전 판의 오류**: `maho_mail.db`를 "복호화 불가"로 판정했다. 틀렸다. 키 적용 방식이 틀렸던 것이고, **올바른 방식으로 열면 전부 읽힌다.**
> 정정 근거는 아래 실측 표와 §2.6이다.

| 자산 | 재실측 결과 | 판정 |
|---|---|---|
| `app.mahomail.mail/maho_mail.db` (241MB) | `sqlcipher <db> "PRAGMA key = '<maho_mail.db.key 64자>';"` → **정상 오픈**. `emails` 4,439건 / 고유 `message_id` 4,396 / `accounts` **2건** / `contacts` 817 / 38테이블 | **읽기 가능** |
| `app.mahomail.desktop/maho_mail.db` (49MB) | 같은 키 형식으로 오픈. `emails` 1,669건, `accounts` 1건(gmail). `.mail` DB와 `message_id` 교집합 **856건** → **중복본** | 읽기 가능(중복) |
| 계정 자격증명 (`encrypted_credentials`) | `.encryption_key`(32B) + AES-256-GCM(`nonce` 12B)으로 **4건 전부 복호화 성공** (값 미출력, 복호화 성공 여부만 측정) | **사용 가능** |
| naver 자격증명 유효성 | `imap.naver.com:993` 로그인 **성공**, `INBOX` 2,626건 조회. `smtp.naver.com:465` 로그인 **성공** | **현재 살아 있음** |
| `~/code/project/maho` | `wordlist.txt` 1개뿐 — 소스 코드 없음 | 코드 없음(사실) |
| `/Applications/MahoRD.app` | `imap|smtp` 4건 전부 `SmtpUTF8Mailbox`(X.509 상수) | 메일 기능 없음(사실) |
| `maho-data/maho.db` (466KB) | 브라우저 프로필. `passwords` 0건, `history` 419건. 메일 테이블 없음 | 브라우저 자산(메일 아님) |
| 앱 번들 `app.mahomail.*` | LaunchServices·mdfind **0건** | 앱은 소멸, **데이터·키는 온전** |
| `superwiki-mail-otp` | 인바운드 OTP 전용, 조회·답장 API 없음 | 범위 밖 |

**정정 결론**: maho 메일 자산은 "0건"이 아니다. **naver 2,894건 + gmail 1,507건(고유 기준)의 실제 메일 본문·연락처 817건·살아있는 IMAP/SMTP 자격증명**이 남아 있다. 다만 이건 **`ferryx`가 아니라 이미 폐기된 Electron 앱(Mailspring 계열 포크)의 데이터**이므로, 코드를 이식하는 것이 아니라 **데이터를 zele로 이관**하는 것이 맞다(§4.3).

### 2.6 maho 데이터의 실제 내용 (신규 실측)

| 항목 | 값 |
|---|---|
| 계정 | `freedom_zero@naver.com`(password, imap.naver.com) / `freedomzero91@gmail.com`(oauth2_gmail) |
| 메일 건수 | naver 2,931행(고유 2,894) / gmail 1,508행(고유 1,507) — **합 4,439행, 고유 4,396** |
| 본문 보유 | `body_text` 4,310건 / `body_html` 4,390건 (사실상 전량) |
| naver 기간 | 2004-03-18 ~ 2026-06-24 |
| naver 발신자 | 고유 496명 |
| naver 폴더 | INBOX 610 / Sent 503 / Archive 503 / **SNU MAIL 449** / 내게쓴메일함 312 / _체험단 245 / 여행 209 / Affiliate 76 … |
| gmail 폴더 | 전체보관함 516 / 보낸편지함 503 / 중요 413 / 별표 37 / INBOX 20 |
| 연락처 | 817건 (frequency>1이 386건). 최다: freedom_zero@naver.com 816, Indo Yoon 509. **단, 전부 `emails`에서 파생 가능(§4.3) — 독립 자산 아님** |
| `smart_category` | 4,439건 전량 분류됨 (`personal` 3,561 / `notification` 822 / `newsletter` 30 / `promotion` 26, 전부 `source=auto`). **정확도 검증 결과 D6 대체재로는 부족** — 56건(1.3%)만 걸러지고 `personal`에 시스템 발신자 349건 오분류(§4.3.2) |
| 폴더 | `folders` 38건 (naver 16 / gmail 22) |
| 사용자 상태 | `is_pinned` 2 / `is_starred` 42 / `snoozed_until` 0 / `reminder_at` 0 / `is_draft` 0 / `has_attachments` 302 |
| FTS | `emails_fts` 4,439행, `match 'security'` → **127건 정상 동작** |
| 비어있는 것 | `mail_rules` 0 / `email_templates` 0 / `signatures` 0 / `auto_drafts` 0 / `saved_searches` 0 / `labels` 0 / `email_labels` 0 |
| AI 관련(전부 무가치) | `ai_configs` 1건은 `base_url`=`http://127.0.0.1:8317/v1` **미기동(curl http_code=000)** / `ai_action_log` 1건 / `agent_sessions` 1 / `agent_messages` 2 — 마지막 것은 **"메일을 직접 열어볼 수 없다"는 실패 답변** |
| 날짜 형식 결함 | gmail 1,508행 전부 RFC2822(`Wed, 25 Jan 2023 …`) → SQLite `julianday()` **NULL**. naver는 ISO8601이라 정상. **앱 자체의 버그**이지 데이터 손실은 아니다 |

추가 사실: 이 앱은 **Mailspring 포크**다(폴더명 `Mailspring/Snoozed`, `[Mailbox]/To Watch` 등). 따라서 스키마·마이그레이션 체계(`app_migrations`, `schema_version` 48단계)를 그대로 재사용할 수는 없고, **데이터만 뽑아 쓰는 것**이 맞다.

---

## 3. 차이 목록 (이상 − 현재)

| # | 차이 | 관찰 증거 |
|---|---|---|
| D1 | 계정 N개를 넣을 타입이 없다 | `mail_account() -> Option<String>` 단일 |
| D2 | 계정 2개째 메일이 1번째 계정 행을 덮어쓴다 | `source_ref` = thread_id 단독 → 행 id `mail:<thread_id>` 충돌. `:98` INSERT OR IGNORE + `:59-95` UPDATE 분기 |
| D3 | 2번째 계정 메일 링크가 1번째 계정을 연다 | `u/0` 하드코딩 |
| D4 | 에이전트가 능동 조회할 `mail` 툴이 없다 | `NAMES`/`TOOLS` 8개에 없음 |
| D5 | ~~`zele ... --draft` 발신 오분류~~ | **철회.** `mail send`에 `--draft` 옵션이 없다. 초안은 `zele draft create`가 담당하고, 이는 `Effect::Read`로 분류되어 이미 승인 없이 동작한다(실측). |
| D6 | **`-category:` 필터가 IMAP에서 0건을 만든다** | `MAIL_FILTER` = `is:unread -category:promotions -category:social`. naver에서 `from:naver` 단독 → 60건, `from:naver -category:promotions` → **0건**, `from:naver zzzzqqq`(둘 다 본문 검색어) → 0건. gmail 같은 조건은 60건 유지(Gmail API가 직접 처리). 원인: `imap-smtp-client.ts:350-360` 스트립 목록에 `category:`가 없어 본문 검색어로 새는데, `is:unread`가 `hasSpecificCriteria=true`를 세워 `searchCriteria.body`로 들어간다 |
| D7 | **`after:<unix초>` 커서가 IMAP에서 조용히 무시된다** | `inbox_watch.rs:133-134`가 `after:{timestamp}`(초 단위 정수)를 만들고 `parse_mail_at`(`inbox_sources.rs:420-422`)도 유닉스초를 커서로 반환한다. IMAP 번역기는 `/after:(\d{4}\/\d{1,2}\/\d{1,2})/`만 인식하고 정수형은 **strip 목록(`after:\S+`)에서 지워져 버린다** → 날짜 제한 없이 전부 반환. **결정적 실측(epoch 경계)**: `after:1900000000`(2030년) → gmail **No threads**(정상 차단), naver **200건**(무시 확인). `after:1000000000`(2001년) → 둘 다 200건. **결과: IMAP 계정은 매 폴링마다 인박스 전체를 다시 읽어 중복·비용이 발생한다**(본문 검색어 누수는 아니고, 커서 무력화다) |
| D8 | **`.replace(/after:\S+/gi,'')`가 정수형을 함께 지운다** | D7의 직접 원인(`imap-smtp-client.ts:356`). `after:\S+`가 `after:1796288866`을 포함해 모두 삭제하므로, 정수형은 날짜로도 본문으로도 해석되지 않고 **소멸**한다. `after:YYYY/MM/DD` 정규식(`:341`)을 정수형 유닉스초까지 확장해야 한다 |
| D9 | **naver thread id의 콜론이 행 id를 3분절로 만든다** | gmail은 `1a23b1b5c3d7c97f`(hex), naver는 `INBOX:63124`. `inbox_sources.rs:58` `format!("{source}:{source_ref}")` → 행 id `mail:INBOX:63124`. 현재 `:` 분해 코드는 0건(`thread_ref`는 문자열 동등비교만)이라 **지금은 동작하나**, 계정 접두사(P2)를 붙이면 `mail:{account}:INBOX:63124`가 되어 분절이 4개로 늘어난다 |
| D10 | **naver 본문이 quoted-printable에서 mojibake** | `zele mail read INBOX:63124` 출력이 깨진다. 원문은 `charset=utf-8`·`multipart/alternative`이고 파이썬 `email` 라이브러리로는 정상 한글이 나온다. 원인: `imap-smtp-client.ts:1622` `String.fromCharCode(parseInt(hex,16))`가 **바이트당 하나의 latin1 문자**를 만들어 UTF-8 다중바이트를 파괴 |
| D11 | ~~naver 인박스에 실제 unread가 적다~~ | **보통 동작 — 결함 아님(실측 확정).** IMAP 직접 접속 결과 naver `INBOX` 2,626통 중 **UNSEEN 0 / SEEN 2,626 / FLAGGED 11**. 즉 `is:unread` 0건은 zele 버그가 아니라 **실제로 안 읽은 메일이 없다**는 뜻이다. 대조로 `is:starred`는 11건(FLAGGED와 일치). → **함의: naver를 붙여도 `is:unread` 필터로는 수집량이 0이다.** naver를 인박스 소스로 쓰려면 필터 전략을 바꿔야 한다(`is:unread` → `newer_than:7d` 또는 폴더 기반) |

---

## 4. 도달 계획

### 4.1 손대는 지점 (전부 `crates/ferryx-hub`)

| 단계 | 파일 | 변경 | 규모 |
|---|---|---|---|
| P1 | `inbox_watch.rs:115-129` | `mail_account_from()` → 콤마 분리 `mail_accounts() -> Vec<String>` (기존 단일 함수는 첫 계정 반환으로 유지, 호출부 3곳 순회로 전환) | ~40줄 |
| P2 | `inbox_sources.rs:58,425,431` | `source_ref = "{account}:{thread_id}"`(→ 행 id가 `mail:{account}:{thread_id}`), `link`의 `u/0` → 계정별 인덱스(`u/{n}`) 매핑 | ~15줄 |
| P3 | `tools.rs:11,23`, `context.rs:2` | `mail` 툴 추가 + `dispatch` 분기. 액션 `list/search/read/draft`만. **`send`는 의도적으로 미노출** | ~80줄 |
| P4 | ~~`effect.rs:797-806` `--draft` 예외~~ | **불필요 — 철회.** `mail send`에 `--draft`가 없고, `zele draft create`는 `send`/`reply`/`forward` 문자열을 포함하지 않아 이미 `Effect::Read`로 분류된다. `mail` 툴의 `draft` 액션은 기존 승인 로직 변경 없이 그대로 실행된다 | 0줄 |
| P5 | `docs/`, `~/.ferryx/hub/env` | `OMON_MAIL_ACCOUNT=acct1@gmail.com,acct2@...` 형식 문서화 | 문서 |
| P6 | `~/.bun/.../zele/src/imap-smtp-client.ts:350-360` | plainText 스트립 목록에 `category:` 추가. 더 근본적으로는 **Gmail 전용 연산자를 IMAP 계정에 보내지 않도록** `MAIL_FILTER`를 계정 유형별로 나누는 게 맞다(ferryx 쪽에서 `--filter` 생성을 `imap`이면 `is:unread`만, `gmail`이면 현행 유지) | 3줄(zele) 또는 ~15줄(ferryx) |
| P7 | `imap-smtp-client.ts:1622` | QP 디코딩을 `Buffer.from(hex, 'hex')` 누적 후 `.toString('utf-8')`으로 교체. 단 이건 **zele 업스트림 수정**이라 포크 관리 부담이 생긴다 — 대안: ferryx가 `mail read`를 쓸 때 자체 디코딩 | ~10줄 |
| P8 | `inbox_watch.rs:133-134` + `mail_list_args` | `after:` 커서를 `after:YYYY/MM/DD`로 변환하거나, zele의 `after:(\d{4}\/\d{1,2}\/\d{1,2})` 정규식을 유닉스초까지 확장. **전자가 안전** — zele 업스트림을 건드리지 않는다 | ~10줄 |
**마이그레이션은 불필요하다.** D2는 `source_ref`에 계정 접두사를 붙이는 것으로 해결된다. 다만 기존 행의 링크는 `u/0` 그대로 남으므로, 필요하면 1회 백필 스크립트로 맞춘다(선택).

**P4는 철회되어 회귀 테스트도 불필요하다.** `effect.rs`의 `zele` 분기(`:797-811`)는 `send`/`reply`/`forward` 문자열만 보고, `zele draft create`는 이 셋을 포함하지 않으므로 **이미 `Effect::Read`로 통과한다**. 다만 이 동작은 지금 테스트로 고정되어 있지 않으므로, 회귀 방지를 위해 2건만 추가한다:

| 명령 | 기대 |
|---|---|
| `zele mail send --to a@b.c --subject s --body b` | `Effect::ExternalSend` |
| `zele draft create --to a@b.c --subject s --body b` | `Effect::Read` (승인 없이 초안 생성) |

### 4.2 하지 않는 것

- **별도 `mail` 크레이트 신설 안 함.** IMAP/SMTP/OAuth를 직접 구현하면 zele가 이미 하는 일(3종 인증, YAML, 캐시, 드래프트, 필터, 첨부)을 다시 만드는 것이다.
- **browser-engine으로 웹메일 자동화 안 함.** `sign_in_handoff.rs`가 Google의 `disallowed_useragent` 차단을 우회하는 핸드오프까지 구현해 뒀지만, 웹 UI 자동화는 Gmail 개편마다 깨지고 초안·검색·라벨을 안정적으로 다루지 못한다. zele가 같은 일을 API 레벨에서 한다.
- **mahomail DB 복호화에 의존하는 실시간 연동은 안 함.** DB는 읽힌다(§2.5). 그러나 이 앱은 **2026-06-24 이후 갱신이 멈춘 스냅샷**이라 실시간 수신 경로가 아니다(최신 메일 `2026-06-24T13:48:56+00:00`, AI 로그 `2026-06-30`, `ai_configs.updated_at` `2026-06-27`). 메일 원본은 naver·gmail 서버에 있고 zele가 IMAP/OAuth로 직접 읽는다. mahomail DB는 **과거 이력 대조·`smart_category` 추출**용으로만 쓴다(§4.3).

---

### 4.3 mahomail 데이터 이관 — **연락처는 이관 대상이 아니다 (2026-12-03 재측정으로 정정)**

§2.5·§2.6에서 복호화에 성공했으므로 **과거 이력만** 뽑아 쓴다. 단, 초안에 적었던 "연락처 817건 이관"은 **재측정 결과 불필요**로 판정했다.

**연락처가 독립 자산이 아닌 이유 (817건 전수 검사)**

| 검사 | 결과 |
|---|---|
| `frequency` == 해당 주소의 `emails` 발신 건수 | **817 / 817 일치** |
| 발신 이력이 있는 주소 | **817 / 817** (이력 없는 연락처 0건) |
| `name` 보유 | 743건 |
| 그중 `emails.from_name`과 동일 | 561건 (나머지 182건은 따옴표·공백 정규화 차이) |
| `is_vip=1` | **0건** |
| `birthday` 보유 | **0건** |

즉 `contacts`는 `emails`에 대한 **파생 뷰**다. 게다가 **zele에도 ferryx에도 연락처 테이블이 없다**(zele `sqlite.db` 테이블: `Account`·`Thread`·`Label`·`Profile`·`CalendarList`·`ThreadRead`·`SyncState` / ferryx 마이그레이션 0072개에 `contact` 계열 0건). **이관할 곳이 없고, 이관해도 새 정보가 없다.** 수신자 자동완성이 필요하면 `emails`에서 `GROUP BY from_address`로 즉석 생성하면 된다(§4.3.1).

**실제 이관 가치가 있는 것**

| 대상 | 추출 방법 | 용도 | 판정 |
|---|---|---|---|
| 과거 메일 본문 4,396건 | `emails`(`body_text` 4,310·`body_html` 4,390) | 과거 이력 검색·대조. zele 캐시로는 과거 전체를 못 가져온다 | **이관 권고** |
| naver 자격증명 | `encrypted_credentials` → AES-256-GCM | **이미 zele에 재등록 완료**(§7) | 완료 |
| `smart_category` 4,439건 | `emails.smart_category` (`personal` 3,561 / `notification` 822 / `newsletter` 30 / `promotion` 26, 전부 `source=auto`) | **D6 대체재로는 부족(§4.3.2 검증)**. 과거 이력의 보조 정렬 기준 정도 | 참고만 |
| `folders` 38건 (naver 16 / gmail 22) | `folders.name` | 폴더 구조 참고. naver 폴더는 서버에 그대로 있으므로 정보 가치는 낮다 | 참고만 |
| `is_pinned` 2 / `is_starred` 42 | `emails` 플래그 | 사용자가 직접 만든 상태. 양이 적어 이관 실익 낮다 | 선택 |

**이관하지 않는 것 (재측정 확정)**

| 대상 | 실측 |
|---|---|
| `mail_rules` | **0건** — 재사용할 규칙 없음 |
| `email_templates` / `signatures` / `auto_drafts` / `saved_searches` / `labels` / `email_labels` | **전부 0건** |
| `ai_configs` | 1건 있으나 `base_url` = `http://127.0.0.1:8317/v1`(provider `ollama`, model `gpt-5.4`) — **포트 8317 미기동, `curl` http_code=000**. 죽은 설정이라 이관 무의미 |
| `ai_action_log` | **1건**. 2026-06-30 Instagram 복구코드 메일에 대한 `reply_draft`(provider `ollama`, model `gpt-5.4`, success, output 200자) |
| `agent_sessions` / `agent_messages` | **1세션 / 2메시지**. 사용자가 "최근 온 메일 중 testflight 관련메일 찾아줘"라고 물었고 AI가 **"지금은 제가 실제 받은메일함 내용을 직접 열어볼 수는 없어서"**라고 답한 **실패 기록**. 이식할 가치 없음 |

> **AI 초안 기능의 실제 상태**: `ai_action_log` 1건이 `success`지만, `agent_messages`는 같은 앱에서 "메일을 못 읽는다"고 답했다. 두 기능이 다른 경로(초안 생성 vs 에이전트 조회)였고 **에이전트 조회는 실패**했다. 어느 쪽도 ferryx에 이식할 코드가 없다(앱 소멸).

**주의 3가지**
1. **날짜 형식이 계정별로 다르다.** gmail 1,508행은 RFC2822(`Wed, 25 Jan 2023 …`)라 SQLite `julianday()`가 **NULL**을 돌려준다. naver(ISO8601)만 정상. 추출 시 `date`를 파이썬에서 파싱해 정규화해야 한다.
2. **`.desktop` DB는 중복이다.** `message_id` 교집합 856건. `.mail`만 쓰면 된다.
3. **적재 위치는 `inbox_items`가 아니다.** 이건 과거 이력이라 인박스 최신순 정렬을 오염시킨다. **별도 테이블**로 두고, `inbox_items`에는 실시간 수집분만 넣는다. zele 로컬 캐시(`~/.zele/sqlite.db`)는 `Thread`가 gmail만 4,556건 캐시하고 naver는 0건이라 **naver 과거분의 착지점이 될 수 없다**(라이브 조회만).

#### 4.3.1 연락처가 필요해질 때 (이관 대신 파생)

```sql
-- 과거 이력에서 수신자 빈도 뷰를 만든다 (mahomail contacts와 동등)
SELECT lower(from_address) AS email,
       (SELECT from_name FROM emails x
         WHERE lower(x.from_address)=lower(e.from_address) AND x.from_name<>''
         ORDER BY x.date DESC LIMIT 1) AS name,
       COUNT(*) AS frequency
FROM emails e GROUP BY lower(from_address);
```

이 쿼리는 mahomail `contacts` 817건을 **그대로 재현**한다(`frequency` 817/817 일치 확인). 따라서 별도 연락처 테이블·이관 스크립트를 만들지 않는다.

#### 4.3.2 `smart_category`는 D6 대체재로 **부족하다** (표본·정량 검증)

초안에서는 `smart_category`를 D6의 대체재로 적었으나, **검증 결과 대체재로 쓸 수 없다.**

| 검사 | 결과 |
|---|---|
| `promotion` + `newsletter` 건수 | **56건 / 4,439건 = 1.3%** |
| 그중 실제 벌크 발신자(`noreply`·`newsletter`·`promo`·`marketing` 포함 주소) | 12건 (나머지 44건은 판단 불명) |
| `personal` 3,561건 중 **시스템 발신자**(`noreply`·`no_reply`·`notification`·`do-not-reply`) | **349건 오분류** |
| `personal` 중 개인 도메인(gmail·naver·snu·daum·hanmail) | 1,877건 |
| 명백한 오분류 표본 | 라이온킹 티켓 안내 메일 → `newsletter` |

**판정**: 4,439건 중 56건(1.3%)만 걸러내므로, gmail 서버측 `-category:promotions`가 제거하던 양에 크게 못 미친다. 게다가 `personal`에 시스템 알림 349건이 섞여 있어 "개인 메일만 보기"에도 쓸 수 없다. **D6/P6 수정을 대체할 수 없고, 과거 이력 검색의 보조 정렬 기준 정도로만 쓸 수 있다.**

### 4.4 마이그레이션 경로 (M1~M3)

옵션 A는 **코드 경로만** 마이그레이션 0개다. 과거 이력(옵션 D)을 넣으면 스키마가 필요하다. 현재 최신은 `0072_watch_notice_bindings.sql`이므로 **`0073`부터** 발급한다.

| # | 파일 | 내용 | 필요한 이유 |
|---|---|---|---|
| **M1** | `0073_mail_archive.sql` | `mail_archive` 테이블(과거 이력 전용): `account TEXT`·`message_id TEXT`·`subject`·`from_address`·`from_name`·`date_utc TEXT`·`snippet`·`body_text`·`smart_category TEXT`·`UNIQUE(account, message_id)` | 과거 4,396건을 `inbox_items`에 넣으면 인박스 최신순이 오염된다(§4.3 주의3). 별도 테이블이면 실시간 수집과 섞이지 않는다 |
| **M2** | `0074_mail_archive_fts.sql` | `mail_archive_fts`(FTS5, `subject`·`body_text`·`from_name`) + AFTER INSERT/UPDATE/DELETE 트리거 | 과거 이력의 목적이 "검색·대조"다. FTS 없이 LIKE로 4,396건을 훑으면 느리다. mahomail 원본에도 `emails_fts`가 있었다 |
| **M3** | `0075_mail_account_prefix.sql` | `inbox_items`에 `mail_account TEXT` 컬럼 추가 + `(source, mail_account, source_ref)` 보조 인덱스 | 지금은 `source='mail'` 하나뿐이라 계정 구분이 행 id 문자열(`mail:INBOX:63124`)에만 있다. D9의 콜론 문제를 구조로 풀고, P2(계정 접두사)를 안전하게 만든다 |

**M3을 지금 넣지 않는 이유**: 현재 `inbox_items`를 읽는 쿼리가 `source`·`source_ref`만 쓰므로 계정 컬럼 없이도 동작한다. 계정이 2개를 넘거나 `inbox_items`에서 계정별 필터가 필요해지는 시점에 넣는다. **M1·M2는 과거 이력을 실제로 적재하기로 한 경우에만** 필요하다.

### 다중 계정 확장 순서

1. 지금 인증된 `freedomzero91@gmail.com`은 그대로 둔다.
2. 두 번째 계정은 성격에 따라 경로를 고른다 — Gmail이면 `zele login --method google`, Outlook이면 `zele login microsoft`, 그 외(Fastmail 등)면 `zele login imap --imap-host ... --smtp-host ...`.
3. `~/.ferryx/hub/env`의 `OMON_MAIL_ACCOUNT`를 콤마 구분으로 갱신 후 hub 재시작.
4. Q1~Q4로 수집 확인.

---

## 5. 검증 QA 시나리오

각 항목은 **실패할 수 있게** 설계했다. 통과/실패가 도구 출력으로 갈린다.

| # | 시나리오 | 명령/관찰 | 통과 조건 |
|---|---|---|---|
| Q1 | 다중 계정 조회 | `zele mail list --limit 5` (계정 2개 등록 후) | 5건에 `account` 필드가 붙고 두 계정 주소가 모두 나타난다 |
| Q2 | 계정 필터 | `zele mail list --account <acct2> --limit 3` | 전건이 acct2 것이고 acct1 것이 0건 |
| Q3 | 수집 유실 없음 | 계정 2개로 hub 재시작 후 `select count(*) from inbox_items where source='mail'` | 증가분이 두 계정 합계와 일치하고, `source_ref`가 `{account}:{thread_id}` 형태다 |
| Q4 | 링크 정합 | 2번째 계정 메일 행의 `link` | `u/0`이 아니라 해당 계정 인덱스를 가리킨다 |
| Q5 | 초안 무승인 생성 | `mail` 툴 `draft` 액션 → `zele draft create ...` | 승인 프롬프트 없이 실행되고 `zele draft list`에 새 항목이 보인다 |
| Q6 | 발신 차단 | `mail` 툴 스키마에 `send` 액션 존재 여부 | **없어야 통과.** `zele mail send`(draft 없이)는 `Effect::ExternalSend`로 분류되어 승인 없이 실행 불가 |
| Q7 | 인증 만료 복구 | zele 토큰 만료 후 hub 관찰 | 0건 침묵이 아니라 경보/로그(`is_auth_failure("zele login required")` 경로) 발생 |
| Q8 | 회귀 | `cargo test -p ferryx-hub` (maho-mac에서) | 기존 인박스·이펙트 테스트 전건 통과 + P4 신규 3케이스 통과 |
| Q9 | **IMAP 필터 정합(P6)** | naver에서 `from:naver -category:promotions` | 0건이 아니라 60건 이상. **현재 실측은 0건 — 미통과** |
| Q10 | **본문 한글 무결성(P7)** | `zele mail read INBOX:63124` | 한글이 깨지지 않는다. **현재 실측은 mojibake — 미통과** |
| Q11 | **커서 날짜 형식(P8)** | 양쪽 계정에 `after:1900000000`(2030년) 전달 | 결과가 0건이어야 통과. gmail은 0건(통과), **naver는 200건(미통과)** |

Q6이 핵심 안전 게이트다. `mail` 툴에 `send`를 넣는 순간 에이전트가 스스로 메일을 보낼 수 있게 되므로, **툴 표면에서 의도적으로 제외**하고 발신은 기존 `terminal` + `effect.rs` 승인 원장 경로만 남긴다.

---

## 6. 옵션 비교 (왜 위 권고인가)

| 옵션 | 내용 | 장점 | 단점 | 판정 |
|---|---|---|---|---|
| **A. zele 유지 + ferryx 5지점 수정** (권고) | P1~P3 + P5~P8 | 변경 ~190줄, **코드 경로 마이그레이션 0개**, 이미 검증된 수집 파이프라인 재사용, 초안·검색·라벨 전부 확보 | zele 의존(외부 CLI), YAML 파서 유지, **P6·P7은 zele 업스트림 수정이 필요**. 과거 이력을 넣으려면 마이그레이션 1개 추가(M1) | **채택** | | **채택** |
| B. hub에 mail 크레이트 신설 | IMAP/SMTP/OAuth 직접 구현 | zele 의존 제거, 타입 안전, P6~P8 문제도 동시 해결 | 3종 인증 + 캐시 + 첨부 + 드래프트 재구현. 최소 수천 줄. 기존 1,783건 파이프라인 교체 리스크 | 기각 (지금 필요 없음) |
| C. browser-engine 웹메일 자동화 | vault·핸드오프 재사용 | 새 인증 불필요 | Gmail UI 변경마다 파손, 초안·검색 안정성 낮음, 계정 전환마다 프로필 분리 필요 | 기각 |
| **D. mahomail 데이터 이관** (재판정) | 복호화된 DB에서 과거 메일 본문·`smart_category` 추출 | **이미 복호화 성공** — 과거 4,396건 본문과 `smart_category` 4,439건이 실제로 손에 들어온다 | 실시간 수신은 안 된다(2026-06 스냅샷). 앱이 없어 증분 갱신 불가. **연락처 817건은 `emails` 파생물이라 이관 불필요(§4.3)** | **부분 채택** — 과거 이력·분류만 추출하고, 실시간은 zele IMAP이 담당(§4.3) |

## 7. 실측 진행 상황과 미검증 항목

### 7.1 이번 세션에 실제로 완료한 것

| 항목 | 결과 |
|---|---|
| **naver 계정 zele 등록** | **완료.** `zele login imap --email freedom_zero@naver.com --imap-host imap.naver.com --smtp-host smtp.naver.com` → `"Authenticated (IMAP + SMTP)"`. `Account` 테이플 **2행** 확인 |
| **Q1 다중 계정 조회** | **통과.** `zele mail list --limit 8`가 각 항목에 `account:` 필드를 붙임 |
| **Q2 계정 필터** | **통과.** `--account freedom_zero@naver.com` → 전건 naver |
| **Q3 스레드 읽기** | 동작하나 **본문 mojibake**(D10). 읽기 자체는 성공(`INBOX:63124` 반환) |
| **Q9 IMAP 필터 정합** | **미통과.** `from:naver -category:promotions` → 0건(단독은 60건) |
| **Q10 본문 한글 무결성** | **미통과.** mojibake 재현 |
| **naver 자격증명 유효성** | 확인. IMAP `INBOX` 2,626건 조회, SMTP 로그인 성공 |
| **mahomail DB 복호화** | **완료.** 4,439행·고유 4,396·`smart_category` 4,439·자격증명 4건 복호화 |
| **mahomail 잔여 자산 전수 측정** | **완료.** 38테이블 중 비어있지 않은 13개 전수 확인. `mail_rules`·`email_templates`·`signatures`·`auto_drafts`·`saved_searches`·`labels`·`email_labels` **전부 0건**. `ai_configs` 1건은 죽은 localhost:8317. 연락처 817건은 `emails` 파생물(817/817 frequency 일치)로 이관 불필요 판정(§4.3) |

**되돌리는 방법**: `zele logout freedom_zero@naver.com --force` (기존 gmail 계정은 영향 없음).

### 7.2 미검증 (계획이지 결과가 아니다)

| 항목 | 상태 |
|---|---|
| 계정 2개로 **hub 수집** 실제 가동 | **미실시** — `OMON_MAIL_ACCOUNT`를 아직 2계정으로 바꾸지 않았다. Q4는 계획이다. |
| `zele draft create` 실제 초안 생성 | **미실시** — 명령·IMAP 구현(`createDraft`)은 확인했으나 외부 상태 변경이라 임의 실행하지 않았다. |
| naver `is:unread` 0건의 원인 | **확정됨(결함 아님).** IMAP 직접 조회로 `UNSEEN 0 / SEEN 2,626 / FLAGGED 11` 확인. 다만 **naver를 `is:unread` 필터로 수집하면 0건**이므로 필터 전략 변경이 필요하다(D11) |
| Outlook 등 다른 IMAP 서버의 필터 호환성 | **미확인** — naver 1종만 측정했다 |
| hub 재시작 없이 env 변경 반영 여부 | **미확인** |
| `after:` 커서의 의도된 날짜 형식 | **확정됨.** zele은 `after:YYYY/MM/DD`만 처리하고 정수형은 strip한다(`imap-smtp-client.ts:338-339` 정규식 / `:356` 스트립). epoch 경계 실측(`after:1900000000` → gmail 0건·naver 200건)으로 확정. 정본은 **zele의 날짜 형식**이고 hub가 맞춰야 한다(P8) |
| 연락처를 zele·ferryx 어디에 넣을지 | **확정됨 — 넣지 않는다.** zele `sqlite.db` 테이블 7개(`Account`·`Thread`·`Label`·`Profile`·`CalendarList`·`ThreadRead`·`SyncState`)에 연락처 저장소가 없고, ferryx 마이그레이션 0072개에도 `contact` 계열 0건. 연락처는 `emails`에서 SQL 한 줄로 재생성된다(§4.3.1) |
| `smart_category` 자동 분류 정확도 | **검증완료 — 대체재로 부족.** 56건(1.3%)만 프로모션·소식지로 분류, `personal`에 시스템 발신자 349건 오분류, 라이온킹 티켓 메일이 `newsletter`로 오분류(§4.3.2) |

---

## 8. 부록 — 근거 파일 목록

```
crates/ferryx-hub/src/inbox_watch.rs        115 (mail_account_from), 122 (mail_account), 131 (mail_list_args),
                                             133-134 (after: 커서 — D7), 25 (MAIL_FILTER),
                                             399 (mail_watch_command), 608 (decode_structured_output),
                                             697 (fetch_mail_with)
crates/ferryx-hub/src/inbox_sources.rs      58 (행 id 조립 — D9), 98 (INSERT OR IGNORE), 389 (parse_mail_at),
                                             420-422 (newest_ts 커서 반환), 425 (source_ref), 431 (link u/0),
                                             478 (mail_date), 509 (display_date)
crates/ferryx-hub/src/mail_brief.rs         54 (read_mail)
crates/ferryx-hub/src/effect.rs             12 (Draft variant), 136 (requires_always_ask),
                                             797-811 (zele 분기 — send/reply/forward만 검사)
crates/ferryx-hub/src/tools.rs              11 (NAMES), 23 (dispatch), 58 (effect_may_run)
crates/ferryx-hub/src/context.rs            2 (TOOLS)
crates/ferryx-hub/migrations/0003_parity.sql 309 (inbox_items)
~/.ferryx/hub/env                           OMON_MAIL_ACCOUNT
~/.ferryx/hub/hub.sqlite                    inbox_items 소스별 건수 (mail 1,783)
~/.zele/sqlite.db                           Account (2행) / Thread 스키마
~/.bun/install/global/node_modules/zele/src/imap-smtp-client.ts  338-339 (after: 정규식 — D8, YYYY/MM/DD만),
                                             350-360 (필터 스트립 — D6), 356 (after:\S+ 스트립 — D7 직접원인),
                                             1084 (listDrafts), 1123 (createDraft), 1256 (createDraftReply),
                                             1337 (createDraftForward), 1622 (QP 디코딩 — D10)
~/.bun/install/global/node_modules/zele/src/commands/mail.ts  4, 132, 186
```

### 8.2 maho 메일 자산 실측 근거

```
app.mahomail.mail/maho_mail.db            241MB, sqlcipher — maho_mail.db.key(64자 hex)로 정상 오픈
                                          emails 4,439 / 고유 message_id 4,396 / accounts 2 / contacts 817 / 38테이블
                                          emails_fts 4,439행, match 'security' → 127건
app.mahomail.mail/.encryption_key         32B — AES-256-GCM(encrypted_credentials.nonce 12B) 복호화 성공 4건
app.mahomail.desktop/maho_mail.db         49MB, emails 1,669, message_id 교집합 856 → 중복본
~/code/project/maho                       crates/maho-core/src/vault_generator/wordlist.txt 1개뿐 — 코드 0줄
/Applications/MahoRD.app                  imap|smtp 4건 전부 SmtpUTF8Mailbox (X.509) — 메일 기능 없음
maho-data/maho.db                         466KB, passwords 0 / history 419 — 브라우저 프로필
LaunchServices / mdfind (app.mahomail.*)   0건 — 앱 번들 소멸, 데이터·키는 온전
```
