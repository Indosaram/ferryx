//! Masks secrets and personal data in text the hub sends out (Slack, Discord, Telegram) and in
//! the outbox rows those posts are made from. A masked value becomes `[redacted]` and keeps its
//! label (`코드 [redacted]`, `FERRYX_MACHINE_TOKEN=[redacted]`, `token=[redacted]`), so the
//! owner still sees what arrived. Inbox rows are never touched: agent tools read the raw mail.
//!
//! [`redact`] is idempotent: redacting a redacted text changes nothing.
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::Value;

pub const REDACTED: &str = "[redacted]";

/// Env var with the owner's own address/phone strings, comma separated, masked wherever they appear.
pub const PII_LITERALS_ENV: &str = "FERRYX_HUB_PII_LITERALS";

/// Slack write methods whose `text` fields reach a channel.
const SLACK_POST_METHODS: [&str; 4] = [
    "chat.postMessage",
    "chat.update",
    "chat.postEphemeral",
    "chat.scheduleMessage",
];

/// How many characters away from a code label (`코드`, `OTP`, ...) a digit run is still a code.
const CODE_LABEL_REACH: usize = 24;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("outbound redaction pattern compiles")
}

/// Token shapes masked whole; `Bearer` keeps its scheme word.
static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?i)\b(?:xox[abdeprs]-[A-Za-z0-9-]{8,}",
        r"|sk-[A-Za-z0-9_-]{8,}",
        r"|ghp_[A-Za-z0-9]{8,}",
        r"|github_pat_[A-Za-z0-9_]{8,}",
        r"|glpat-[A-Za-z0-9_-]{8,})",
        r"|\bAKIA[0-9A-Z]{16}\b",
        r"|\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
    ))
});
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/=-]{8,}"));
/// `NAME_TOKEN=`, `NAME_KEY=`, `NAME_SECRET=` env assignments (quoted or bare values).
static ENV_SECRETS: LazyLock<Regex> = LazyLock::new(|| {
    regex(r#"\b([A-Z][A-Z0-9_]*_(?:TOKEN|KEY|SECRET)\s*=\s*)("[^"\n]*"|'[^'\n]*'|[^\s"'`]+)"#)
});
/// A `Cookie:` / `Set-Cookie:` header: the whole header value.
static COOKIE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)\b((?:set-)?cookie\s*:\s*)[^\n]+"));
/// Session cookies outside a header (`d=xoxd-…; d-s=…`, `sessionid=…`).
static SESSION_COOKIES: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)(^|[\s;,])((?:d|d-s|sid|[a-z_]*session[a-z_]*)=)([^;\s&,]{12,})"));
/// Secret-bearing URL query parameters.
static URL_PARAMS: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?i)([?&](?:[a-z_]*token|code|[a-z_]*key|sig|signature|auth|session|magic|otp",
        r"|payment_key|[a-z_]*secret|auto_?login)=)([^&#\s>|]+)",
    ))
});
/// Password-like labels and their value: the value needs a digit or symbol, so prose such as
/// "비밀번호를 변경하세요" or "password reset link" is left alone.
static PASSWORDS: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?i)((?:임시\s*)?비밀\s*번호|패스워드|password|passwd|passcode|pass\s+code)",
        r"(\s*(?:is|은|는|:|=|：)\s*|\s+)([^\s가-힣<>,]{4,})",
    ))
});
/// Korean mobile numbers (`010-1234-5678`, `01012345678`, `+82 10-1234-5678`).
static MOBILE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?:\+82[- ]?|0)1[016789][- ]?[0-9]{3,4}[- ]?[0-9]{4}"));
/// A candidate code: 4-8 digits, or the `123-456` form a code is often shown in.
static CODE_DIGITS: LazyLock<Regex> = LazyLock::new(|| regex(r"[0-9]{3}-[0-9]{3}|[0-9]{4,8}"));
static CODE_LABELS: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)code|코드|인증|otp|verification|verify|보안|passcode"));

/// [`redact`] with the owner's literals read from [`PII_LITERALS_ENV`].
pub fn redact(text: &str) -> String {
    let literals = crate::hub_env::var(PII_LITERALS_ENV).unwrap_or_default();
    redact_with(text, &literals)
}

/// Masks every secret and personal-data shape in `text`, plus each non-empty entry of the
/// comma-separated `literals`.
pub fn redact_with(text: &str, literals: &str) -> String {
    let mut out = text.to_owned();
    for literal in literals
        .split(',')
        .map(str::trim)
        .filter(|literal| !literal.is_empty())
    {
        out = out.replace(literal, REDACTED);
    }
    out = COOKIE_HEADER
        .replace_all(&out, format!("${{1}}{REDACTED}"))
        .into_owned();
    out = SESSION_COOKIES
        .replace_all(&out, format!("${{1}}${{2}}{REDACTED}"))
        .into_owned();
    out = BEARER
        .replace_all(&out, format!("${{1}}{REDACTED}"))
        .into_owned();
    out = TOKENS.replace_all(&out, REDACTED).into_owned();
    out = ENV_SECRETS
        .replace_all(&out, format!("${{1}}{REDACTED}"))
        .into_owned();
    out = URL_PARAMS
        .replace_all(&out, format!("${{1}}{REDACTED}"))
        .into_owned();
    out = PASSWORDS
        .replace_all(&out, |caps: &Captures| {
            let value = &caps[3];
            if value
                .chars()
                .any(|c| c.is_ascii_digit() || c.is_ascii_punctuation())
                && value != REDACTED
            {
                format!("{}{}{REDACTED}", &caps[1], &caps[2])
            } else {
                caps[0].to_owned()
            }
        })
        .into_owned();
    out = replace_bounded(&out, &MOBILE, |_, _| true);
    replace_bounded(&out, &CODE_DIGITS, near_code_label)
}

/// Replaces matches of `pattern` that stand alone as a number (not part of a longer number,
/// a word, a date, a time, a decimal or an amount) and that `keep` accepts.
fn replace_bounded(
    text: &str,
    pattern: &Regex,
    keep: impl Fn(&str, std::ops::Range<usize>) -> bool,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for found in pattern.find_iter(text) {
        let range = found.range();
        if standalone_number(text, range.clone()) && keep(text, range.clone()) {
            out.push_str(&text[last..range.start]);
            out.push_str(REDACTED);
            last = range.end;
        }
    }
    out.push_str(&text[last..]);
    out
}

fn standalone_number(text: &str, range: std::ops::Range<usize>) -> bool {
    let mut before = text[..range.start].chars().rev();
    let mut after = text[range.end..].chars();
    let joins_number = |c: char| matches!(c, '-' | ':' | '.' | ',' | '/');
    let ok_before = match before.next() {
        None => true,
        Some(c) if c.is_ascii_alphanumeric() || matches!(c, '$' | '₩' | '#' | '_' | '+') => false,
        Some(c) if joins_number(c) => !before.next().is_some_and(|c| c.is_ascii_digit()),
        Some(_) => true,
    };
    let ok_after = match after.next() {
        None => true,
        Some(c) if c.is_ascii_alphanumeric() || "년월일시분초원개건명회%_".contains(c) => {
            false
        }
        Some(c) if joins_number(c) => !after.next().is_some_and(|c| c.is_ascii_digit()),
        Some(_) => true,
    };
    ok_before && ok_after
}

/// A code label within [`CODE_LABEL_REACH`] characters before or after the digits.
fn near_code_label(text: &str, range: std::ops::Range<usize>) -> bool {
    let before: String = {
        let chars: Vec<char> = text[..range.start]
            .chars()
            .rev()
            .take(CODE_LABEL_REACH)
            .collect();
        chars.into_iter().rev().collect()
    };
    let after: String = text[range.end..].chars().take(CODE_LABEL_REACH).collect();
    CODE_LABELS.is_match(&before) || CODE_LABELS.is_match(&after)
}

/// Redacts every `text` string of a Slack write body (`text`, `blocks[*].text.text`, rich-text
/// `elements[*].text`, ...). Other methods and fields (channel, ts, button values) are untouched.
pub fn redact_slack_body(method: &str, body: &mut Value) {
    if SLACK_POST_METHODS.contains(&method) {
        redact_text_fields(body);
    }
}

fn redact_text_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, field) in map.iter_mut() {
                match field {
                    Value::String(text) if key == "text" => *text = redact(text),
                    _ => redact_text_fields(field),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_text_fields),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masked(text: &str) -> String {
        redact_with(text, "")
    }

    #[test]
    fn verification_codes_next_to_a_label_are_masked() {
        for (raw, want) in [
            ("Slack 확인 코드 169399", "Slack 확인 코드 [redacted]"),
            (
                "인증번호 [123456]를 입력하세요",
                "인증번호 [[redacted]]를 입력하세요",
            ),
            (
                "Your verification code is 4821",
                "Your verification code is [redacted]",
            ),
            ("169399 is your Slack code", "[redacted] is your Slack code"),
            ("Atlassian 코드: 169-399", "Atlassian 코드: [redacted]"),
            ("보안코드:83920111", "보안코드:[redacted]"),
            ("OTP 0042", "OTP [redacted]"),
        ] {
            assert_eq!(masked(raw), want, "{raw}");
        }
    }

    #[test]
    fn passwords_keep_their_label() {
        assert_eq!(masked("임시비밀번호 3786349"), "임시비밀번호 [redacted]");
        assert_eq!(
            masked("임시비밀번호는 3786349입니다"),
            "임시비밀번호는 [redacted]입니다"
        );
        assert_eq!(masked("password: sgq3Lap!v"), "password: [redacted]");
        assert_eq!(
            masked("공용 비밀번호 Kr2fBGE7x"),
            "공용 비밀번호 [redacted]"
        );
        assert_eq!(masked("Passcode = hunter2"), "Passcode = [redacted]");
    }

    #[test]
    fn env_assignments_and_token_shapes_are_masked() {
        assert_eq!(
            masked("FERRYX_MACHINE_TOKEN=abc123def456 ferryx-cli run"),
            "FERRYX_MACHINE_TOKEN=[redacted] ferryx-cli run"
        );
        assert_eq!(
            masked("export OPENAI_API_KEY='sk-xyz'"),
            "export OPENAI_API_KEY=[redacted]"
        );
        assert_eq!(
            masked("STRIPE_SECRET=\"whsec abc\""),
            "STRIPE_SECRET=[redacted]"
        );
        assert_eq!(
            masked("Authorization: Bearer eyJhbGciOi.x"),
            "Authorization: Bearer [redacted]"
        );
        for token in [
            "xoxb-1234567890-abcdefgh",
            "xoxd-AbCdEf123456789",
            "sk-proj-abcdefghijkl",
            "ghp_abcdefghijklmnop1234",
            "github_pat_11ABCDEFG_abcdefghijk",
            "AKIAIOSFODNN7EXAMPLE",
            "glpat-abcdefghij12345",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlLXZhbHVl",
        ] {
            assert_eq!(
                masked(&format!("값: {token} 끝")),
                "값: [redacted] 끝",
                "{token}"
            );
        }
    }

    #[test]
    fn cookies_magic_links_and_payment_urls_are_masked() {
        assert_eq!(masked("Cookie: d=xoxd-abc; b=1"), "Cookie: [redacted]");
        assert_eq!(
            masked("세션 d=QWERTYUIOPASDFGH; lc=1"),
            "세션 d=[redacted]; lc=1"
        );
        assert_eq!(
            masked("로그인: https://app.example.com/magic?token=abcDEF123&next=/home"),
            "로그인: https://app.example.com/magic?token=[redacted]&next=/home"
        );
        assert_eq!(
            masked("<https://pay.toss.im/x?paymentKey=tgen_2026&orderId=7|결제>"),
            "<https://pay.toss.im/x?paymentKey=[redacted]&orderId=7|결제>"
        );
        assert_eq!(
            masked("https://pin.it/a?code=99887766&auth=zz&sig=s1"),
            "https://pin.it/a?code=[redacted]&auth=[redacted]&sig=[redacted]"
        );
    }

    #[test]
    fn phone_numbers_and_owner_literals_are_masked() {
        assert_eq!(masked("연락처 010-1234-5678 로"), "연락처 [redacted] 로");
        assert_eq!(masked("tel 01012345678"), "tel [redacted]");
        assert_eq!(masked("+82 10-1234-5678"), "[redacted]");
        assert_eq!(
            redact_with(
                "배송지 서울시 강남구 테헤란로 1 · 생일 1990-01-02",
                " 서울시 강남구 테헤란로 1 ,1990-01-02,"
            ),
            "배송지 [redacted] · 생일 [redacted]"
        );
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        for text in [
            "PR #3786 merged",
            "2026-12-14 03:06 에 실행",
            "<@U0C9ST69M8B> 확인 부탁",
            "<#C0123456789|general> 코드 리뷰",
            "위시켓 요금 170,000원",
            "인증 수수료 12000원",
            "코드 리뷰 2026년 12월",
            "https://acme.slack.com/archives/C01/p1700000000000001 코드",
            "ts 1700000000.000001 code",
            "비밀번호를 변경하세요",
            "password reset link",
            "build took 1234 ms",
            "v1.2.3 코드 배포",
        ] {
            assert_eq!(masked(text), text);
        }
    }

    #[test]
    fn redaction_is_idempotent() {
        let raw = "Slack 확인 코드 169399, 임시비밀번호 3786349, FERRYX_MACHINE_TOKEN=abc, \
                   https://x.y/?token=t&code=1, 010-1234-5678, Bearer abcdefghijk, Cookie: a=b";
        let once = masked(raw);
        assert!(
            !once.contains("169399") && !once.contains("3786349") && !once.contains("5678"),
            "{once}"
        );
        assert_eq!(masked(&once), once);
    }

    #[test]
    fn slack_bodies_redact_text_fields_only_for_post_methods() {
        let mut body = serde_json::json!({
            "channel": "C1", "ts": "1700000000.000123", "text": "인증번호 123456",
            "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "코드 654321"}},
                       {"type": "rich_text", "elements": [{"type": "text", "text": "OTP 9999"}]},
                       {"type": "actions", "elements": [{"type": "button", "value": "code 123456"}]}],
        });
        let mut read = body.clone();
        redact_slack_body("chat.postMessage", &mut body);
        assert_eq!(body["text"], "인증번호 [redacted]");
        assert_eq!(body["blocks"][0]["text"]["text"], "코드 [redacted]");
        assert_eq!(body["blocks"][1]["elements"][0]["text"], "OTP [redacted]");
        assert_eq!(body["blocks"][2]["elements"][0]["value"], "code 123456");
        assert_eq!(body["ts"], "1700000000.000123");
        redact_slack_body("conversations.replies", &mut read);
        assert_eq!(read["text"], "인증번호 123456");
    }

    #[cfg(feature = "hub-slack")]
    mod transport {
        use crate::chat::session::SessionKey;
        use crate::chat::slack_web::mock;

        /// The `text` and `blocks` of every post and edit the mock Slack received.
        fn posted_texts(calls: &mock::Calls) -> Vec<String> {
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(method, _)| method == "chat.postMessage" || method == "chat.update")
                .map(|(_, body)| format!("{} {}", body["text"], body["blocks"]))
                .collect()
        }

        fn assert_masked(bodies: &[String]) {
            assert!(!bodies.is_empty());
            for body in bodies {
                println!("captured slack body: {body}");
                assert!(body.contains("[redacted]"), "{body}");
                assert!(!body.contains("483920"), "{body}");
                assert!(!body.contains("sgq3Lap"), "{body}");
                assert!(
                    !regex::Regex::new(r"[0-9]{6}").unwrap().is_match(body),
                    "{body}"
                );
            }
        }

        #[tokio::test]
        async fn post_json_and_update_send_masked_bodies() {
            let (base, calls) = mock::serve("B1").await;
            crate::chat::slack::with_test_api(base, "xoxb-test".into(), async {
                crate::chat::slack_web::post_message("C1", "인증번호 483920 입력")
                    .await
                    .unwrap();
                crate::chat::slack_web::update_message(
                    "C1",
                    "1700000000.000001",
                    "password: sgq3Lap!v",
                )
                .await
                .unwrap();
            })
            .await;
            assert_masked(&posted_texts(&calls));
        }

        #[tokio::test]
        async fn slack_call_sends_masked_text_and_blocks() {
            let (base, calls) = mock::serve("B1").await;
            crate::chat::slack::with_test_api(base, "xoxb-test".into(), async {
                assert!(crate::chat::slack::call_method("chat.postMessage", serde_json::json!({
                    "channel": "C1", "text": "Slack 확인 코드 483920",
                    "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "보안코드 483920"}}],
                })).await.unwrap());
            }).await;
            assert_masked(&posted_texts(&calls));
        }

        #[tokio::test]
        async fn an_outbox_row_is_stored_and_drained_masked() {
            let pool = crate::storage::memory().await.unwrap();
            let session = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner");
            let (base, calls) = mock::serve("B1").await;
            let posted = crate::chat::slack::with_test_api(
                base,
                "xoxb-test".into(),
                crate::chat::reply::queue_and_post(
                    &pool,
                    &session,
                    "메일: 인증번호 483920 (Atlassian)",
                ),
            )
            .await
            .unwrap();
            assert!(posted.is_some());
            let stored: String = sqlx::query_scalar("SELECT text FROM chat_outbox")
                .fetch_one(&pool)
                .await
                .unwrap();
            println!("stored outbox text: {stored}");
            assert_eq!(stored, "메일: 인증번호 [redacted] (Atlassian)");
            assert_masked(&posted_texts(&calls));
        }
    }
}
