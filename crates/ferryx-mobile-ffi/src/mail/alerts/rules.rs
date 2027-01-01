//! The alert setting of every account, published where the native alert code reads it: a
//! watching computer's sealed alert and the iOS extension's provider alert are shown without the
//! app's Rust code. Android keeps it in `MailNoticeBridge`, iOS in the App Group.

use std::collections::BTreeMap;

use ferryx_mail::alert_policy::{AlertMode, AlertPreview, AlertRule};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedRule {
    pub mode: AlertMode,
    pub preview: AlertPreview,
    /// The localized "New mail".
    pub new_mail: String,
}

/// By account ID.
pub fn published(
    new_mail: &str,
    rules: impl IntoIterator<Item = (String, AlertRule)>,
) -> BTreeMap<String, PublishedRule> {
    rules
        .into_iter()
        .map(|(id, rule)| {
            let published = PublishedRule {
                mode: rule.mode,
                preview: rule.preview,
                new_mail: new_mail.to_string(),
            };
            (id, published)
        })
        .collect()
}

#[cfg(any(target_os = "ios", target_os = "android"))]
pub(super) fn publish() {
    use ferryx_mail::alert_policy;

    let json = || -> Result<String, String> {
        let text = |error: ferryx_mail::error::MailFfiError| error.to_string();
        let ctx = ferryx_mail::state::ctx().map_err(text)?;
        let accounts = ferryx_mail::read::list_accounts(&ctx).map_err(text)?;
        let rules = ctx
            .with_db(|conn| {
                let new_mail = alert_policy::new_mail_text(conn)?;
                let rules = accounts
                    .iter()
                    .map(|account| Ok((account.id.clone(), alert_policy::rule(conn, &account.id)?)))
                    .collect::<ferryx_mail::error::Result<Vec<_>>>()?;
                Ok(published(&new_mail, rules))
            })
            .map_err(text)?;
        serde_json::to_string(&rules).map_err(|error| error.to_string())
    };
    if let Err(error) = json().and_then(|json| crate::mail::arrivals::publish_rules(&json)) {
        eprintln!("the alert settings were not published: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_published_form_is_what_the_native_code_reads() {
        let rule = PublishedRule {
            mode: AlertMode::People,
            preview: AlertPreview::SenderOnly,
            new_mail: "새 메일".into(),
        };
        assert_eq!(
            serde_json::to_value(rule).expect("json"),
            serde_json::json!({ "mode": "people", "preview": "sender_only", "newMail": "새 메일" })
        );
    }
}
