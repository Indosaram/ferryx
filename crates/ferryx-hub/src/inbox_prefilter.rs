//! omo-gateway's inbox prefilter (`src/inbox/prefilter.rs`): noise that never reaches triage.
//! Rules are read from `inbox-filters.json` in the default bot's home (never written here); a missing file
//! uses omo's defaults. Drops are counted per owner-local day in `inbox_filter_stats` like omo.
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::inbox_sources::SourceItem;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct PrefilterRules {
    pub owner_kakao_name: String,
    /// KakaoTalk sender names that are the owner himself; his own messages never need his action.
    pub owner_kakao_authors: Vec<String>,
    pub kakao_keywords: Vec<String>,
    pub excluded_kakao_rooms: HashSet<String>,
}

pub fn rules_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| {
        crate::supervisor_home::supervisor_home_in(
            Path::new(&home),
            &crate::supervisor_home::SupervisorId::default(),
        )
        .join("inbox-filters.json")
    })
}

impl PrefilterRules {
    /// omo's rules file, or omo's defaults when it is missing or unreadable.
    pub fn load(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                tracing::warn!(%error, "inbox filter rules are invalid; using omo defaults");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn from_home() -> Self {
        Self::load(rules_path().as_deref())
    }

    /// omo's `drop_reason` for the sources ferryx collects raw (mail, KakaoTalk, iMessage).
    /// Slack and GitHub rows are already selected by their sources.
    pub fn drop_reason(&self, item: &SourceItem) -> Option<&'static str> {
        if item.source_ref.trim().is_empty() || item.snippet.trim().is_empty() {
            return Some("empty");
        }
        let author = item.author.as_deref().unwrap_or_default();
        let title = item.title.as_deref().unwrap_or_default();
        let text = format!("{author} {title} {}", item.snippet).to_lowercase();
        match item.source {
            "mail" => {
                let has = |category: &str| item.mail_categories.iter().any(|c| c == category);
                if has("promotions")
                    || contains_any(&text, &["category:promotions", "[promotions]"])
                {
                    return Some("mail_promotions");
                }
                if has("social") || contains_any(&text, &["category:social", "[social]"]) {
                    return Some("mail_social");
                }
                if contains_any(
                    &text,
                    &[
                        "인증 코드",
                        "인증코드",
                        "인증번호",
                        "보안 코드",
                        "verification code",
                        "security code",
                        "one-time code",
                        "login code",
                    ],
                ) || mentions_leaked_code(&text)
                {
                    return Some("mail_otp");
                }
                // Security, billing and account notices come from no-reply senders in Gmail's
                // Updates tab; the owner must see them (2026-10-23: such mail never reached him).
                if is_account_critical(&text) {
                    return None;
                }
                if has("updates") || contains_any(&text, &["category:updates", "[updates]"]) {
                    return Some("mail_updates");
                }
                let sender = author.to_lowercase();
                if contains_any(
                    &sender,
                    &["no-reply", "noreply", "donotreply", "do-not-reply"],
                ) && !contains_any(&sender, &["github.com", "discord.com", "linkedin.com"])
                {
                    return Some("mail_no_reply");
                }
                None
            }
            "kakao" => {
                let room = item.thread_ref.as_deref().unwrap_or(&item.source_ref);
                if self.excluded_kakao_rooms.contains(room) {
                    return Some("kakao_excluded_room");
                }
                if self.owner_kakao_authors.iter().any(|name| name == author) {
                    return Some("kakao_owner_author");
                }
                let room_type = item.room_type.as_deref().unwrap_or_default();
                if matches!(room_type, "OM" | "OD" | "PlusChat") {
                    let matches_owner = !self.owner_kakao_name.is_empty()
                        && text.contains(&self.owner_kakao_name.to_lowercase());
                    if !matches_owner
                        && !self
                            .kakao_keywords
                            .iter()
                            .any(|keyword| text.contains(&keyword.to_lowercase()))
                    {
                        return Some("kakao_noise_room_no_keyword");
                    }
                } else if !matches!(room_type, "DirectChat" | "MultiChat") {
                    return Some("kakao_unsupported_room_type");
                }
                None
            }
            "imessage" => {
                if author.len() >= 2
                    && author.len() <= 6
                    && author.chars().all(|ch| ch.is_ascii_digit())
                {
                    return Some("imessage_shortcode");
                }
                let body = item.snippet.trim_start();
                let body = body.strip_prefix("[Web발신]").unwrap_or(body).trim_start();
                if body.starts_with("(광고)") {
                    return Some("imessage_ad");
                }
                if contains_any(
                    &text,
                    &[
                        "인증 코드",
                        "인증코드",
                        "보안 코드",
                        "verification code",
                        "security code",
                    ],
                ) || mentions_leaked_code(&text)
                {
                    return Some("imessage_otp");
                }
                None
            }
            _ => None,
        }
    }

    /// omo's `direct_class`: known notification mail is FYI without a judge call. Mail is
    /// `owner` when a paid provider sends a failure, suspension, incident or security-alert
    /// notice ([`is_provider_notice`]) or any sender's subject names a failed payment or a
    /// suspended account ([`names_payment_failure`]); repository notifications (`[owner/repo]`
    /// anywhere in the subject) never are. CI failures of a repository the owner muted
    /// (`report_rules`, active rules) and newsletters that are not account notices are FYI.
    pub fn direct_class(
        &self,
        item: &SourceItem,
        report_rules: &[crate::report_rules::Rule],
    ) -> Option<&'static str> {
        if item.source != "mail" {
            return None;
        }
        let author = item.author.as_deref().unwrap_or_default().to_lowercase();
        let subject = item.title.as_deref().unwrap_or_default().to_lowercase();
        if muted_ci_failure(&author, &subject, report_rules) {
            return Some("fyi");
        }
        if repo_tag(&subject).is_none()
            && (is_provider_notice(&author, &subject) || names_payment_failure(&subject))
        {
            return Some("owner");
        }
        // A payment failure from a newsletter platform is not a newsletter.
        if is_newsletter(&author) && !is_account_critical(&subject) {
            return Some("fyi");
        }
        let text = format!(
            "{} {}",
            item.title.as_deref().unwrap_or_default(),
            item.snippet
        )
        .to_lowercase();
        let known = ["github.com", "discord.com", "linkedin.com"]
            .iter()
            .any(|sender| author.contains(sender));
        let escalated = contains_any(
            &text,
            &["failed", "error", "review requested", "mentioned you"],
        );
        (known && !escalated)
            .then_some("fyi")
            .or_else(|| is_unsolicited_recruiting(&author, &text).then_some("fyi"))
    }
}

/// Mass recruiting mail: job-board scouts and headhunter pitches the owner did not ask for.
/// He reads job leads on his own; they never need his action (2026-10-25: a BizReach
/// "プラチナスカウト" was alerted as owner mail). `author` and `text` are lowercased.
fn is_unsolicited_recruiting(author: &str, text: &str) -> bool {
    let job_board = contains_any(
        author,
        &[
            "bizreach.co.jp",
            "doda.jp",
            "type.jp",
            "en-japan.com",
            "green-japan.com",
            "wantedly.com",
            "rikunabi.com",
            "r-agent.com",
            "jac-recruitment",
            "michaelpage",
            "robertwalters",
            "hays.co.jp",
            "saramin.co.kr",
            "jobkorea.co.kr",
            "wanted.co.kr",
            "rememberapp.co.kr",
            "peoplenjob.com",
        ],
    );
    let scout = contains_any(
        text,
        &[
            "スカウト",
            "ヘッドハンター",
            "転職",
            "求人",
            "스카우트",
            "헤드헌터",
            "채용 제안",
            "포지션 제안",
            "이직 제안",
            "경력직 채용",
            "job opportunity",
            "new role",
            "recruiter",
        ],
    );
    (job_board || scout) && !is_application_in_progress(text)
}

/// A reply about an application the owner made (interview, result, offer) is not a pitch.
fn is_application_in_progress(text: &str) -> bool {
    contains_any(
        text,
        &[
            "面接",
            "面談日程",
            "選考結果",
            "内定",
            "応募いただき",
            "ご応募",
            "면접 일정",
            "서류 결과",
            "지원해 주셔서",
            "interview",
            "your application",
            "offer letter",
        ],
    )
}

/// Sign-in code and temporary-password wordings that reached the owner's Slack before this
/// list caught them (2026-12-14 audit: "Slack 확인 코드", "임시비밀번호", magic links). Such
/// mail and iMessage are dropped before storage like the other code messages. Lowercase;
/// see [`mentions_leaked_code`] for the uses of these words that are not a code.
const LEAKED_CODE_KEYWORDS: &[&str] = &[
    "확인 코드",
    "확인코드",
    "임시비밀번호",
    "임시 비밀번호",
    "passcode",
    "temporary password",
    "보안코드",
    "sign-in code",
    "magic link",
    "로그인 링크",
];

/// How far after `보안코드` (in characters) the code's digits must start.
const CODE_DIGITS_REACH: usize = 24;

/// Whether the lowercased sender, subject and snippet name a sign-in code or temporary
/// password in one of the [`LEAKED_CODE_KEYWORDS`] wordings. Uses that mean something else
/// still reach the owner: a code review (`확인 코드리뷰`), a meeting invite's passcode (outbound
/// masking hides its value), and a card's `보안코드(CVC)` in a billing notice.
fn mentions_leaked_code(text: &str) -> bool {
    LEAKED_CODE_KEYWORDS.iter().any(|keyword| {
        text.match_indices(keyword).any(|(at, _)| {
            let after = text[at + keyword.len()..].trim_start();
            if after.starts_with("리뷰") || after.starts_with("review") {
                return false;
            }
            match *keyword {
                "passcode" => !is_meeting_invite(text),
                "보안코드" => !is_known_account_notice(text) && has_code_digits(after),
                _ => true,
            }
        })
    })
}

/// A Zoom, Teams, Meet or Webex invitation; its passcode is how the owner joins.
fn is_meeting_invite(text: &str) -> bool {
    contains_any(
        text,
        &[
            "zoom.us/",
            "teams.microsoft.com/",
            "meet.google.com/",
            "webex.com/",
            "meeting id",
            "회의 id",
        ],
    )
}

/// A 4-8 digit run starting within [`CODE_DIGITS_REACH`] characters of `after`.
fn has_code_digits(after: &str) -> bool {
    let near: String = after.chars().take(CODE_DIGITS_REACH).collect();
    near.split(|ch: char| !ch.is_ascii_digit())
        .any(|run| (4..=8).contains(&run.len()))
}

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

/// Security, billing and account notices: sign-in alerts, password and 2FA changes, failed
/// payments, suspended or expiring accounts. `text` is the lowercased sender, subject and snippet.
pub(crate) fn is_account_critical(text: &str) -> bool {
    is_known_account_notice(text) || contains_any(text, INCIDENT_WORDS)
}

/// The account-notice wordings the sign-in-code filter ([`mentions_leaked_code`]) also reads;
/// [`INCIDENT_WORDS`] never exempt a code mail from being dropped.
fn is_known_account_notice(text: &str) -> bool {
    contains_any(
        text,
        &[
            "security alert",
            "보안 알림",
            "new sign-in",
            "new login",
            "suspicious",
            "unusual activity",
            "새로운 로그인",
            "로그인 알림",
            "password was changed",
            "password changed",
            "reset your password",
            "비밀번호",
            "two-factor",
            "2-step",
            "2단계",
            "payment failed",
            "payment declined",
            "card declined",
            "결제 실패",
            "결제가 실패",
            "invoice",
            "청구서",
            "billing",
            "past due",
            "overdue",
            "미납",
            "account suspended",
            "account has been suspended",
            "account will be",
            "계정이 정지",
            "계정 정지",
            "subscription expir",
            "subscription has been cancel",
            "domain expir",
            "will expire",
            "만료",
            "action required",
            "login alert",
            "sign-in from new location",
            "update your card",
            "has been paused",
            "sites are offline",
        ],
    )
}

const INCIDENT_WORDS: &[&str] = &[
    // 2026-12-14 audit: a Railway security incident and a GitHub billing warning
    // never reached the owner.
    "security incident",
    "security notice",
    "security breach",
    "data breach",
    "보안 사고",
    "보안사고",
    "보안 경고",
    "suspended",
    "suspension",
    "정지되",
    "unable to charge",
    "could not charge",
    "couldn't charge",
    "payment was unsuccessful",
    "payment unsuccessful",
    "payment issue",
    "결제에 실패",
    "결제 오류",
    "이용 정지",
    "spending limit",
];

/// A paid provider's or account provider's notice about a failed payment, a suspension, an
/// incident or a security alert. A receipt or any other provider mail is not one, and no other
/// sender's mail is decided here. `sender` and `subject` are lowercased.
fn is_provider_notice(sender: &str, subject: &str) -> bool {
    sender_domains(sender).any(|(_, domain)| {
        NOTICE_PROVIDERS
            .iter()
            .any(|provider| domain_is(domain, provider))
    }) && (contains_any(subject, NOTICE_TOPICS) || contains_any(subject, INCIDENT_WORDS))
}

/// A subject from any sender that names a failed payment or a suspended account; a receipt or
/// payment confirmation never does. `subject` is lowercased.
fn names_payment_failure(subject: &str) -> bool {
    contains_any(subject, PAYMENT_FAILURE_SUBJECTS) && !contains_any(subject, RECEIPT_SUBJECTS)
}

const PAYMENT_FAILURE_SUBJECTS: &[&str] = &[
    "payment failed",
    "payment declined",
    "account suspended",
    "suspension",
    "결제 실패",
    "계정 정지",
    "이용 정지",
];

const RECEIPT_SUBJECTS: &[&str] = &["your receipt", "payment received", "결제 완료", "영수증"];

const NOTICE_PROVIDERS: &[&str] = &[
    "github.com",
    "railway.app",
    "railway.com",
    "vercel.com",
    "cloudflare.com",
    "amazonaws.com",
    "aws.amazon.com",
    "accounts.google.com",
];

const NOTICE_TOPICS: &[&str] = &[
    "payment failed",
    "payment declined",
    "card declined",
    "past due",
    "overdue",
    "account suspended",
    "has been suspended",
    "security alert",
    "new sign-in",
    "unusual activity",
    "suspicious",
    "결제 실패",
    "계정 정지",
];

const ADDRESS_SEPARATORS: [char; 7] = ['<', '>', ',', ';', '"', '(', ')'];

/// `(mailbox, domain)` of every address in the lowercased `text`.
fn sender_domains(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.split(|ch: char| ch.is_whitespace() || ADDRESS_SEPARATORS.contains(&ch))
        .filter_map(|token| token.split_once('@'))
        .filter(|(mailbox, domain)| !mailbox.is_empty() && domain.contains('.'))
}

/// `domain` is `provider` or one of its subdomains.
fn domain_is(domain: &str, provider: &str) -> bool {
    domain == provider
        || domain
            .strip_suffix(provider)
            .is_some_and(|head| head.ends_with('.'))
}

/// Newsletter and inspiration mail the owner never acts on (2026-12-14 audit: newsletters and
/// Pinterest arrived every day). The mail store keeps no `List-Unsubscribe` header; it files
/// such mail by its own header-free newsletter category, which the prefilter drops, and these
/// senders are what slips past it. `sender` is lowercased.
fn is_newsletter(sender: &str) -> bool {
    sender_domains(sender).any(|(mailbox, domain)| {
        NEWSLETTER_MAILBOXES
            .iter()
            .any(|prefix| mailbox.starts_with(*prefix))
            || NEWSLETTER_DOMAINS
                .iter()
                .any(|provider| domain_is(domain, provider))
    })
}

const NEWSLETTER_MAILBOXES: &[&str] = &["newsletter", "digest", "news"];

const NEWSLETTER_DOMAINS: &[&str] = &[
    "pinterest.com",
    "substack.com",
    "beehiiv.com",
    "medium.com",
    "list-manage.com",
    "mcsv.net",
    "mailchimpapp.com",
    "stibee.com",
    "maily.so",
];

/// The `owner/repo` tag of a repository notification: the first `[...]` with a `/` anywhere in
/// the subject, so `Re: [owner/repo] ...` counts. Work in a repository (a pull request about
/// billing code) is never an account notice. `subject` is lowercased.
fn repo_tag(subject: &str) -> Option<&str> {
    subject
        .split('[')
        .skip(1)
        .filter_map(|rest| rest.split_once(']'))
        .map(|(tag, _)| tag.trim())
        .find(|tag| tag.contains('/') && !tag.contains(' '))
}

/// Whether a GitHub Actions failure mail (`[owner/repo] Run failed: ...`) is about a repository
/// an active owner mute rule covers: a whole-source GitHub mute, or a GitHub or
/// mail mute whose scope or words name the repository. `subject` is lowercased.
fn muted_ci_failure(sender: &str, subject: &str, rules: &[crate::report_rules::Rule]) -> bool {
    if !sender_domains(sender).any(|(_, domain)| domain_is(domain, "github.com"))
        || !subject.contains("run failed")
    {
        return false;
    }
    let Some(repo) = repo_tag(subject) else {
        return false;
    };
    let name = repo.rsplit('/').next().unwrap_or(repo);
    rules.iter().any(|rule| {
        let scope = &rule.scope;
        let names_repo = |text: &str| {
            let text = text.to_lowercase();
            text.contains(repo) || (name.chars().count() >= 3 && text.contains(name))
        };
        let source_wide = scope.source == "github"
            && scope.sender_key.is_none()
            && scope.topic_key.is_none()
            && scope.pattern.is_none();
        let named = [scope.pattern.as_deref(), scope.topic_key.as_deref()]
            .into_iter()
            .flatten()
            .chain([rule.owner_words.as_str()])
            .any(names_repo);
        rule.effect == crate::report_rules::Effect::Mute
            && matches!(scope.source.as_str(), "github" | "mail")
            && (source_wide || named)
    })
}

/// omo's `record_drop`, per owner-local day. Aggregates counts in memory and commits once so
/// a noisy prefilter batch does not execute one auto-commit transaction per dropped item.
pub async fn record_drops(pool: &SqlitePool, drops: &[(&'static str, &'static str)]) {
    use crate::storage::WriteTx;
    if drops.is_empty() {
        return;
    }
    let mut counts = std::collections::BTreeMap::<(&'static str, &'static str), i64>::new();
    for &(source, rule) in drops {
        *counts.entry((source, rule)).or_insert(0) += 1;
    }
    let day = drop_day(Utc::now());
    let mut tx = match pool.begin_write().await {
        Ok(tx) => tx,
        Err(error) => {
            tracing::debug!(%error, "inbox filter stats transaction did not begin");
            return;
        }
    };
    for ((source, rule), count) in counts {
        let mut res = sqlx::query(
            "INSERT INTO inbox_filter_stats(day, source, rule, count) VALUES(?, ?, ?, ?)
             ON CONFLICT(day, source, rule) DO UPDATE SET count = count + excluded.count",
        )
        .bind(&day)
        .bind(source)
        .bind(rule)
        .bind(count)
        .execute(&mut *tx)
        .await;
        if let Err(error) = &res {
            if error.to_string().contains("no such table") {
                let _ = sqlx::query(
                    "CREATE TABLE IF NOT EXISTS inbox_filter_stats (
                        day TEXT NOT NULL,
                        source TEXT NOT NULL,
                        rule TEXT NOT NULL,
                        count INTEGER NOT NULL CHECK(count >= 0),
                        PRIMARY KEY(day, source, rule)
                    )",
                )
                .execute(&mut *tx)
                .await;
                res = sqlx::query(
                    "INSERT INTO inbox_filter_stats(day, source, rule, count) VALUES(?, ?, ?, ?)
                     ON CONFLICT(day, source, rule) DO UPDATE SET count = count + excluded.count",
                )
                .bind(&day)
                .bind(source)
                .bind(rule)
                .bind(count)
                .execute(&mut *tx)
                .await;
            }
        }
        if let Err(error) = res {
            tracing::debug!(%error, "inbox filter stat was not recorded");
            return;
        }
    }
    if let Err(error) = tx.commit().await {
        tracing::debug!(%error, "inbox filter stats commit failed");
    }
}

/// The `inbox_filter_stats.day` of a drop at `at`: the owner's calendar date.
fn drop_day(at: chrono::DateTime<Utc>) -> String {
    crate::locale::current().local_date(at).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(source: &'static str, author: &str, snippet: &str) -> SourceItem {
        SourceItem {
            source,
            source_ref: "r1".into(),
            snippet: snippet.into(),
            received_at: Utc::now(),
            thread_ref: Some("room".into()),
            author: Some(author.into()),
            title: None,
            link: None,
            room_type: None,
            mail_categories: Vec::new(),
        }
    }

    #[test]
    fn kakao_noise_rooms_and_the_owner_are_dropped_like_omo() {
        let rules = PrefilterRules {
            owner_kakao_authors: vec!["윤인도".to_owned()],
            excluded_kakao_rooms: ["18491246151592761".to_owned()].into_iter().collect(),
            ..Default::default()
        };
        let mut open_chat = item("kakao", "someone", "공지");
        open_chat.room_type = Some("OM".into());
        assert_eq!(
            rules.drop_reason(&open_chat),
            Some("kakao_noise_room_no_keyword")
        );
        let mut direct = item("kakao", "friend", "hi");
        direct.room_type = Some("DirectChat".into());
        assert_eq!(rules.drop_reason(&direct), None);
        let mut own = direct.clone();
        own.author = Some("윤인도".into());
        assert_eq!(rules.drop_reason(&own), Some("kakao_owner_author"));
        let mut excluded = direct.clone();
        excluded.thread_ref = Some("18491246151592761".into());
        assert_eq!(rules.drop_reason(&excluded), Some("kakao_excluded_room"));
        let mut unknown = direct.clone();
        unknown.room_type = None;
        assert_eq!(
            rules.drop_reason(&unknown),
            Some("kakao_unsupported_room_type")
        );
        let keyed = PrefilterRules {
            kakao_keywords: vec!["ferryx".into()],
            ..Default::default()
        };
        let mut mention = open_chat.clone();
        mention.snippet = "Ferryx 질문".into();
        assert_eq!(keyed.drop_reason(&mention), None);
    }

    #[test]
    fn mail_and_imessage_noise_is_dropped_like_omo() {
        let rules = PrefilterRules::default();
        assert_eq!(
            rules.drop_reason(&item(
                "mail",
                "Slack <no-reply@slack.com>",
                "Your security code is 1"
            )),
            Some("mail_otp")
        );
        assert_eq!(
            rules.drop_reason(&item("mail", "Survey <noreply@x.example>", "answer")),
            Some("mail_no_reply")
        );
        let mut promo = item("mail", "Shop <shop@x.example>", "sale");
        promo.mail_categories = vec!["promotions".into()];
        assert_eq!(rules.drop_reason(&promo), Some("mail_promotions"));
        let mut update = item("mail", "Shop <shop@x.example>", "your order shipped");
        update.mail_categories = vec!["updates".into()];
        assert_eq!(rules.drop_reason(&update), Some("mail_updates"));
        let mut alert = item(
            "mail",
            "Google <no-reply@accounts.google.com>",
            "Security alert: new sign-in on Mac",
        );
        alert.mail_categories = vec!["updates".into()];
        assert_eq!(
            rules.drop_reason(&alert),
            None,
            "security notices reach the owner"
        );
        assert_eq!(
            rules.drop_reason(&item(
                "mail",
                "Cloudflare <noreply@notify.cloudflare.com>",
                "Payment failed for your invoice"
            )),
            None,
            "billing notices reach the owner"
        );
        assert_eq!(
            rules.drop_reason(&item("mail", "Person <p@x.example>", "Re: quote")),
            None
        );
        assert_eq!(
            rules.drop_reason(&item("imessage", "1588", "hi")),
            Some("imessage_shortcode")
        );
        assert_eq!(
            rules.drop_reason(&item("imessage", "+8210", "[Web발신] (광고) sale")),
            Some("imessage_ad")
        );
        assert_eq!(rules.drop_reason(&item("imessage", "+8210", "점심?")), None);
        assert_eq!(rules.drop_reason(&item("slack", "U1", "anything")), None);
        assert_eq!(rules.drop_reason(&item("mail", "a", "  ")), Some("empty"));
    }

    #[test]
    fn leaked_code_wordings_are_dropped_and_url_numbers_are_not_codes() {
        let rules = PrefilterRules::default();
        let shop = "Shop <help@shop.example>";
        for (author, title, snippet) in [
            (
                "Slack <no-reply@slack.com>",
                "Slack 확인 코드: 169-399",
                "확인 코드 169399",
            ),
            (
                shop,
                "임시비밀번호 안내",
                "임시비밀번호 3786349 로 로그인하세요",
            ),
            (shop, "비밀번호 재발급", "임시 비밀번호: 3786349"),
            (shop, "보안코드", "보안코드 482913"),
            (shop, "Your passcode", "Passcode 482913"),
            (
                shop,
                "Temporary password",
                "Your temporary password is Ab12cd",
            ),
            (shop, "Your sign-in code", "Sign-in code: 4829"),
            (
                shop,
                "Your magic link",
                "Click https://x.example/?token=abc",
            ),
            (shop, "로그인 링크", "아래 로그인 링크를 누르세요"),
            (shop, "확인코드", "확인코드는 4829입니다"),
        ] {
            let mut mail = item("mail", author, snippet);
            mail.title = Some(title.into());
            assert_eq!(rules.drop_reason(&mail), Some("mail_otp"), "{title}");
        }
        assert_eq!(
            rules.drop_reason(&item("imessage", "+8210", "[Web발신] 확인코드 [169399]")),
            Some("imessage_otp")
        );
        assert_eq!(
            rules.drop_reason(&item("imessage", "+8210", "임시비밀번호 3786349")),
            Some("imessage_otp")
        );

        // A ticket number in a URL is no code: the mail reaches triage, and the hub's only
        // digit-as-code rule (outbound masking) leaves the number as it is.
        let mut ticket = item(
            "mail",
            "Support <support@vendor.example>",
            "Your request was updated: https://vendor.example/hc/requests/990392 (#990392)",
        );
        ticket.title = Some("[Vendor] Re: refund request".into());
        assert_eq!(rules.drop_reason(&ticket), None);
        assert_eq!(
            crate::outbound_redact::redact_with(&ticket.snippet, ""),
            ticket.snippet,
            "no code is read out of a URL or ticket number"
        );
        assert_eq!(
            rules.drop_reason(&item("mail", "Person <p@x.example>", "PR #3786 확인 부탁")),
            None
        );

        // The same words used for something else still reach triage.
        let person = "Kim <kim@client.example>";
        for (title, snippet) in [
            (
                "Zoom meeting",
                "zoom.us/j/8123456789 Meeting ID: 812 345 6789 Passcode: 482913",
            ),
            (
                "Teams 회의 초대",
                "https://teams.microsoft.com/l/meetup-join/x Passcode: aB3dE5",
            ),
            (
                "Weekly sync",
                "Join at meet.google.com/abc-defg-hij, passcode 4829",
            ),
            (
                "카드 결제 실패",
                "보안코드(CVC) 불일치로 결제가 실패했습니다",
            ),
            ("Card update", "보안코드 3자리를 다시 입력해 주세요"),
            ("PR #3786", "확인 코드리뷰 부탁드립니다"),
            ("PR #3790", "확인코드 리뷰 요청"),
            ("Review", "Please do a sign-in code review on PR #12"),
        ] {
            let mut mail = item("mail", person, snippet);
            mail.title = Some(title.into());
            assert_eq!(rules.drop_reason(&mail), None, "{title}");
        }
    }

    #[test]
    fn recruiter_scouts_are_fyi_but_an_application_in_progress_is_not() {
        let rules = PrefilterRules::default();
        let mail = |author: &str, title: &str, snippet: &str| {
            let mut item = item("mail", author, snippet);
            item.title = Some(title.into());
            item
        };
        let scout = mail(
            "ビズリーチスカウト <scout@bizreach.co.jp>",
            "[プラチナスカウト]【特別スカウト】キャリア相談",
            "ヘッドハンターからプラチナスカウトが届きました",
        );
        assert_eq!(rules.direct_class(&scout, &[]), Some("fyi"));
        let pitch = mail(
            "김지훈 <jkim@prosearchkorea.com>",
            "경력직 채용 제안 드립니다.",
            "클라우드 풀스택 엔지니어",
        );
        assert_eq!(rules.direct_class(&pitch, &[]), Some("fyi"));
        let interview = mail(
            "Michael Page Japan <MichaelPage@mail.michaelpage.co.jp>",
            "面接日程のご連絡",
            "ご応募いただきありがとうございます",
        );
        assert_eq!(
            rules.direct_class(&interview, &[]),
            None,
            "a step in an application he made still reaches triage"
        );
        let quote = mail("Person <p@x.example>", "Re: quote", "please sign");
        assert_eq!(rules.direct_class(&quote, &[]), None);
    }

    #[test]
    fn security_and_billing_mail_is_owner_and_newsletters_and_muted_ci_are_fyi() {
        use crate::report_rules::{Effect, Rule, Scope};
        let rules = PrefilterRules::default();
        let mail = |author: &str, title: &str, snippet: &str| {
            let mut item = item("mail", author, snippet);
            item.title = Some(title.into());
            item.mail_categories = vec!["updates".into()];
            item
        };
        // Happy: a paid provider's failure, suspension, incident or security alert is `owner`.
        for (author, title) in [
            (
                "Railway <team@railway.app>",
                "Security Incident Notification",
            ),
            (
                "GitHub <noreply@github.com>",
                "[GitHub] We could not charge your payment method",
            ),
            (
                "Vercel <noreply@vercel.com>",
                "Payment failed for your Vercel team",
            ),
            (
                "Cloudflare <noreply@notify.cloudflare.com>",
                "Your zone has been suspended",
            ),
            (
                "Amazon Web Services <no-reply@aws.amazon.com>",
                "AWS spending limit reached",
            ),
            (
                "Google <no-reply@accounts.google.com>",
                "Security alert: new sign-in on Mac",
            ),
            ("Shop <billing@shop.example>", "Payment failed"),
            ("Host <ops@host.example>", "계정 정지 안내"),
            ("Store <help@store.example>", "서비스 이용 정지 예정"),
        ] {
            let notice = mail(author, title, "details inside");
            assert_eq!(rules.drop_reason(&notice), None, "{title}");
            assert_eq!(rules.direct_class(&notice, &[]), Some("owner"), "{title}");
        }
        // Receipts, look-alike domains and other senders' mail are never forced to `owner`.
        for (author, title) in [
            ("GitHub <billing@github.com>", "Your receipt"),
            ("Vercel <billing@vercel.com>", "Payment received, thank you"),
            ("Fake <security@github.com.evil.example>", "Security alert"),
            ("Shop <shop@shop.example>", "결제 완료 영수증"),
        ] {
            let other = mail(author, title, "x");
            assert_ne!(rules.direct_class(&other, &[]), Some("owner"), "{title}");
        }
        // Repository work is never an account notice, also as a reply or forward.
        for title in [
            "Re: [Indosaram/ferryx] Payment failed handling (PR #12)",
            "Fwd: Re: [indosaram/ferryx] security alert banner (Issue #3)",
        ] {
            let note = mail("Kim <notifications@github.com>", title, "x");
            assert_ne!(rules.direct_class(&note, &[]), Some("owner"), "{title}");
        }
        // A payment failure from a newsletter platform is not filed as a newsletter.
        let failed = mail("Substack <no-reply@substack.com>", "Payment failed", "x");
        assert_ne!(rules.direct_class(&failed, &[]), Some("fyi"));
        // A sign-in code mail is still dropped first, whatever incident words it carries.
        let code = mail(
            "Bank <help@bank.example>",
            "보안 사고 예방 보안코드",
            "보안코드 482913",
        );
        assert_eq!(rules.drop_reason(&code), Some("mail_otp"));
        let deploy = mail(
            "Vercel <notifications@vercel.com>",
            "Deployment ready",
            "preview",
        );
        assert_ne!(rules.direct_class(&deploy, &[]), Some("owner"));
        let pr = mail(
            "Kim <notifications@github.com>",
            "[Indosaram/ferryx] fix billing page (PR #12)",
            "opened",
        );
        assert_eq!(rules.direct_class(&pr, &[]), Some("fyi"));

        // Failure: newsletters and Pinterest are fyi.
        for author in [
            "Weekly <newsletter@brand.example>",
            "Writer <writer@substack.com>",
            "Pinterest <recommendations@inspire.pinterest.com>",
        ] {
            assert_eq!(
                rules.direct_class(&mail(author, "This week", "read"), &[]),
                Some("fyi"),
                "{author}"
            );
        }

        // CI failures are fyi only for a repository the owner muted.
        let ci = mail(
            "Indo <notifications@github.com>",
            "[Indosaram/ferryx-site] Run failed: CI - main (abc1234)",
            "build failed",
        );
        assert_eq!(
            rules.direct_class(&ci, &[]),
            None,
            "an unmuted repository stays for triage"
        );
        fn rule(source: &str, pattern: Option<&str>, words: &str, effect: Effect) -> Rule {
            Rule {
                id: "orr_1".into(),
                scope: Scope {
                    source: source.into(),
                    sender_key: None,
                    topic_key: None,
                    pattern: pattern.map(str::to_owned),
                },
                effect,
                owner_words: words.into(),
                origin_alert_ref: None,
                mhc_receipt: None,
                created_at: "2026-12-14T00:00:00Z".into(),
                superseded_by: None,
                closed_at: None,
            }
        }
        let repo_mute = rule(
            "github",
            Some("[ci failed] ferryx-site#: deploy"),
            "이거 그만",
            Effect::Mute,
        );
        assert_eq!(rules.direct_class(&ci, &[repo_mute]), Some("fyi"));
        let source_mute = rule("github", None, "깃허브 알림 꺼", Effect::Mute);
        assert_eq!(
            rules.direct_class(&ci, &[source_mute]),
            Some("fyi"),
            "a whole-source GitHub mute covers every repository"
        );
        let other_repo = rule("github", Some("other-repo"), "x", Effect::Mute);
        assert_eq!(rules.direct_class(&ci, &[other_repo]), None);
        let send = rule("github", None, "ferryx-site", Effect::Send);
        assert_eq!(
            rules.direct_class(&ci, &[send]),
            None,
            "only a mute makes it fyi"
        );
    }

    #[test]
    fn omo_rules_files_load_and_missing_files_use_defaults() {
        let dir = std::env::temp_dir().join(format!("fx-prefilter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("inbox-filters.json");
        std::fs::write(
            &path,
            r#"{"owner_kakao_name":"","kakao_keywords":["x"],"excluded_kakao_rooms":["1"],"owner_discord_id":"9","bot_discord_id":null}"#,
        )
        .unwrap();
        let rules = PrefilterRules::load(Some(&path));
        assert_eq!(rules.kakao_keywords, vec!["x".to_owned()]);
        assert!(rules.excluded_kakao_rooms.contains("1"));
        assert!(
            rules.owner_kakao_authors.is_empty(),
            "no owner name is built in; the rules file names the owner"
        );
        let missing = PrefilterRules::load(Some(&dir.join("missing.json")));
        assert!(missing.excluded_kakao_rooms.is_empty() && missing.owner_kakao_authors.is_empty());
        assert!(
            !dir.join("missing.json").exists(),
            "the rules file is never written"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn drops_are_counted_on_the_owners_day() {
        let pool = crate::storage::memory().await.unwrap();
        let before = Utc::now().date_naive().to_string();
        crate::locale::scope(crate::locale::OwnerLocale::english_utc(), async {
            record_drops(&pool, &[("mail", "mail_otp")]).await;
        })
        .await;
        let after = Utc::now().date_naive().to_string();
        let day: String = sqlx::query_scalar("SELECT day FROM inbox_filter_stats")
            .fetch_one(&pool)
            .await
            .unwrap();
        // The UTC owner's day, also when the call straddled midnight.
        assert!(day == before || day == after, "{day}");
        let evening = chrono::DateTime::parse_from_rfc3339("2026-10-31T16:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(drop_day(evening), "2026-11-01", "a Seoul owner's day");
        let utc = crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            drop_day(evening)
        });
        assert_eq!(utc, "2026-10-31");
    }

    #[tokio::test]
    async fn record_drops_batches_duplicate_rules_into_one_transaction() {
        let pool = crate::storage::memory().await.unwrap();
        let mut drops = vec![("kakao", "kakao_noise_room_no_keyword"); 50];
        drops.extend(std::iter::repeat_n(("mail", "mail_otp"), 12));
        crate::locale::scope(crate::locale::OwnerLocale::english_utc(), async {
            record_drops(&pool, &drops).await;
        })
        .await;
        let kakao: i64 = sqlx::query_scalar(
            "SELECT count FROM inbox_filter_stats WHERE source = 'kakao' AND rule = 'kakao_noise_room_no_keyword'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let mail: i64 = sqlx::query_scalar(
            "SELECT count FROM inbox_filter_stats WHERE source = 'mail' AND rule = 'mail_otp'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kakao, 50);
        assert_eq!(mail, 12);
    }
}
