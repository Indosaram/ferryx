//! Account session bearer resolution and typed CLI error contract shared by billing,
//! account CLI commands, and supervisor holder pairing.

pub const ACCOUNT_SESSION_REQUIRED: &str = "ACCOUNT_SESSION_REQUIRED";

/// Environment input for an existing account session: the bearer and the origin that issued it.
pub const SESSION_TOKEN_ENV: &str = "FERRYX_ACCOUNT_SESSION_TOKEN";
pub const SESSION_ORIGIN_ENV: &str = "FERRYX_ACCOUNT_SESSION_ORIGIN";

pub const EXIT_PLAN_BLOCKED: i32 = 3;

/// CLI failure carrying the process exit code the account commands must use.
///
/// `3` is reserved for responses that mean "the plan blocks this": `PLAN_LIMIT_REACHED` (too many
/// enrolled computers) and `REMOTE_SUSPENDED` (remote access stopped after the grace period).
/// Everything else keeps the historical exit code `1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountCliError {
    pub message: String,
    pub exit_code: i32,
}

impl AccountCliError {
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: 1,
        }
    }

    pub fn local(code: &str, message: impl Into<String>) -> Self {
        Self::usage(format!("{code}: {}", message.into()))
    }

    pub fn plan_blocked(&self) -> bool {
        self.exit_code == EXIT_PLAN_BLOCKED
    }
}

impl std::fmt::Display for AccountCliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

/// Help shown whenever the account-session input is missing, mismatched, or unusable.
pub const SESSION_HELP: &str =
    "the entitlement read reuses an existing account session: set FERRYX_ACCOUNT_SESSION_TOKEN to the \
     session bearer and FERRYX_ACCOUNT_SESSION_ORIGIN to the account origin that issued it (it must be \
     the requested --origin); this command never writes the session to disk";

/// Resolves the account session bearer from the environment.
pub fn resolve_session_token(requested_origin: &str) -> Result<String, AccountCliError> {
    resolve_session_token_with(requested_origin, |key| std::env::var(key).ok())
}

/// [`resolve_session_token`] over an injected environment lookup, so the origin guard is testable
/// without mutating process-wide state. The bearer is only returned when the configured issuer origin
/// equals the requested origin, so a session minted for one account service is never sent to another.
pub fn resolve_session_token_with<F>(
    requested_origin: &str,
    lookup: F,
) -> Result<String, AccountCliError>
where
    F: Fn(&str) -> Option<String>,
{
    let token = lookup(SESSION_TOKEN_ENV)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AccountCliError::local(ACCOUNT_SESSION_REQUIRED, SESSION_HELP))?;
    let issuer = lookup(SESSION_ORIGIN_ENV)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AccountCliError::local(ACCOUNT_SESSION_REQUIRED, SESSION_HELP))?;
    let issuer = crate::origin::normalize_account_origin(&issuer)
        .map_err(|_| AccountCliError::local(ACCOUNT_SESSION_REQUIRED, SESSION_HELP))?;
    let requested = crate::origin::normalize_account_origin(requested_origin)
        .map_err(|_| AccountCliError::local(ACCOUNT_SESSION_REQUIRED, SESSION_HELP))?;
    if issuer != requested {
        return Err(AccountCliError::local(
            ACCOUNT_SESSION_REQUIRED,
            format!(
                "the account session belongs to {issuer}, not {requested}; {}",
                SESSION_HELP
            ),
        ));
    }
    Ok(token)
}

/// [`resolve_session_token_with`], falling back to the session saved at login
/// ([`crate::enroll_client::StoredAccountSession`]) when the environment names none.
/// The environment always wins; the saved session is used only for the origin that issued it.
pub fn resolve_session_token_or_stored<F>(
    requested_origin: &str,
    lookup: F,
    stored: Option<&crate::enroll_client::StoredAccountSession>,
) -> Result<String, AccountCliError>
where
    F: Fn(&str) -> Option<String>,
{
    let env_set = lookup(SESSION_TOKEN_ENV).is_some_and(|value| !value.trim().is_empty());
    if env_set {
        return resolve_session_token_with(requested_origin, lookup);
    }
    let stored =
        stored.ok_or_else(|| AccountCliError::local(ACCOUNT_SESSION_REQUIRED, SESSION_HELP))?;
    let saved = crate::origin::normalize_account_origin(&stored.account_origin);
    let requested = crate::origin::normalize_account_origin(requested_origin);
    match (saved, requested) {
        (Ok(saved), Ok(requested))
            if saved == requested && !stored.session_token.trim().is_empty() =>
        {
            Ok(stored.session_token.trim().to_string())
        }
        _ => Err(AccountCliError::local(
            ACCOUNT_SESSION_REQUIRED,
            SESSION_HELP,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(entries: Vec<(&'static str, &str)>) -> impl Fn(&str) -> Option<String> {
        let entries: Vec<(&'static str, String)> = entries
            .into_iter()
            .map(|(key, value)| (key, value.to_string()))
            .collect();
        move |key: &str| {
            entries
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn session_token_resolves_when_the_issuer_origin_matches() {
        let token = resolve_session_token_with(
            "https://account.example",
            lookup(vec![
                (SESSION_TOKEN_ENV, "session-bearer-1"),
                (SESSION_ORIGIN_ENV, "https://account.example/"),
            ]),
        )
        .expect("matching issuer");
        assert_eq!(token, "session-bearer-1");
    }

    #[test]
    fn session_token_requires_both_environment_inputs() {
        for entries in [
            vec![(SESSION_ORIGIN_ENV, "https://account.example")],
            vec![(SESSION_TOKEN_ENV, "session-bearer-1")],
            vec![
                (SESSION_TOKEN_ENV, "   "),
                (SESSION_ORIGIN_ENV, "https://account.example"),
            ],
            vec![
                (SESSION_TOKEN_ENV, "session-bearer-1"),
                (SESSION_ORIGIN_ENV, "not-an-origin"),
            ],
        ] {
            let error = resolve_session_token_with("https://account.example", lookup(entries))
                .expect_err("blocked");
            assert_eq!(error.exit_code, 1);
            assert!(
                error.message.contains(ACCOUNT_SESSION_REQUIRED),
                "{}",
                error.message
            );
            assert!(
                !error.message.contains("session-bearer-1"),
                "{}",
                error.message
            );
        }
    }

    #[test]
    fn session_token_is_never_sent_to_another_origin() {
        for (issuer, requested) in [
            ("https://account.example", "https://other.example"),
            ("http://127.0.0.1:43822", "http://127.0.0.1:43823"),
        ] {
            let error = resolve_session_token_with(
                requested,
                lookup(vec![
                    (SESSION_TOKEN_ENV, "session-bearer-1"),
                    (SESSION_ORIGIN_ENV, issuer),
                ]),
            )
            .expect_err("origin mismatch");
            assert!(
                error.message.contains(ACCOUNT_SESSION_REQUIRED),
                "{}",
                error.message
            );
            assert!(error.message.contains(issuer), "{}", error.message);
            assert!(error.message.contains(requested), "{}", error.message);
            assert!(
                !error.message.contains("session-bearer-1"),
                "{}",
                error.message
            );
        }
    }
}
