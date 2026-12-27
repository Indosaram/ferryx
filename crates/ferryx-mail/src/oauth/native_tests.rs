use std::cell::Cell;
use std::sync::{Arc, Mutex};

use super::super::host_token::{
    set_host_token_provider, HostTokenError, HostTokenProvider, HostTokenRequest,
};
use super::*;

const KEY: [u8; 32] = [21; 32];
const REDIRECT: &str = "msauth.com.ferryx.mobile://auth";
const NOW: u64 = 1_800_000_000_000;

struct Fake {
    email: String,
    refresh_token: Option<String>,
    exchanges: Cell<u32>,
}

impl Fake {
    fn new(email: &str, refresh_token: Option<&str>) -> Self {
        Self {
            email: email.into(),
            refresh_token: refresh_token.map(str::to_string),
            exchanges: Cell::new(0),
        }
    }
}

impl OAuthTransport for Fake {
    fn exchange_code(&self, request: &TokenExchangeRequest<'_>) -> Result<TokenExchange> {
        assert!(request.client_secret.is_empty());
        self.exchanges.set(self.exchanges.get() + 1);
        Ok(TokenExchange {
            access_token: "access".into(),
            refresh_token: self.refresh_token.clone(),
            expires_at: None,
        })
    }

    fn fetch_userinfo(&self, _: &str, _: &str) -> Result<UserInfo> {
        Ok(UserInfo {
            subject: Some("sub".into()),
            email: self.email.clone(),
            name: "Phone User".into(),
        })
    }

    fn exchange_id_token(&self, _: &TokenExchangeRequest<'_>) -> Result<String> {
        Ok("id-token".into())
    }
}

fn start(dir: &Path, purpose: Purpose) -> StartOAuthResponse {
    let request = NativeSignIn {
        provider: "outlook",
        client_id: "client",
        redirect_uri: REDIRECT,
        purpose,
        reauthorize_account_id: None,
        nonce: Some("nonce-1"),
    };
    begin_at(dir, &KEY, request, NOW).expect("begin")
}

fn accounts(pool: &SqlitePool, email: &str) -> i64 {
    pool.get()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM accounts WHERE email = ?1",
            [email],
            |row| row.get(0),
        )
        .unwrap()
}

fn finish_at(
    dir: &Path,
    pool: &SqlitePool,
    callback: &str,
    fake: &Fake,
    now: u64,
) -> std::result::Result<SignedIn, SignInError> {
    finish_with(dir, &KEY, pool, callback, fake, now)
}

fn code_of(outcome: std::result::Result<SignedIn, SignInError>) -> &'static str {
    match outcome {
        Ok(_) => "OK",
        Err(error) => error.code(),
    }
}

#[test]
fn the_pending_attempt_is_encrypted_and_completes_once_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let pool = crate::test_support::pool_with_seeded_data();
    let started = start(dir.path(), Purpose::Account);
    let stored = std::fs::read(pending_path(dir.path())).unwrap();
    assert!(!String::from_utf8_lossy(&stored).contains(&started.state));
    assert!(started.auth_url.contains("nonce=nonce-1"));

    // Nothing but the file carries the attempt, as after process death.
    let callback = format!("{REDIRECT}?code=abc&state={}", started.state);
    let fake = Fake::new("restart@outlook.com", Some("refresh"));
    assert_eq!(
        code_of(finish_at(dir.path(), &pool, &callback, &fake, NOW + 1)),
        "OK"
    );
    assert_eq!(accounts(&pool, "restart@outlook.com"), 1);
    assert_eq!(
        code_of(finish_at(dir.path(), &pool, &callback, &fake, NOW + 2)),
        "OAUTH_NO_PENDING",
        "replay"
    );
    assert_eq!(fake.exchanges.get(), 1);
}

#[test]
fn another_redirect_or_state_is_refused_and_leaves_the_attempt_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let pool = crate::test_support::pool_with_seeded_data();
    let state = start(dir.path(), Purpose::Account).state;
    let fake = Fake::new("exact@outlook.com", Some("refresh"));
    for redirect in [
        "msauth.com.ferryx.mobile://auth/",
        "msauth.com.ferryx.mobile://auth.evil",
        "msauth.com.ferryx.mobilex://auth",
    ] {
        let callback = format!("{redirect}?code=abc&state={state}");
        assert_eq!(
            code_of(finish_at(dir.path(), &pool, &callback, &fake, NOW)),
            "OAUTH_REDIRECT_MISMATCH"
        );
    }
    for query in [
        "code=abc&state=wrong".to_string(),
        format!("code=abc&state={state}&state=x"),
    ] {
        assert_eq!(
            code_of(finish_at(
                dir.path(),
                &pool,
                &format!("{REDIRECT}?{query}"),
                &fake,
                NOW
            )),
            "OAUTH_STATE_MISMATCH"
        );
    }
    assert_eq!(fake.exchanges.get(), 0);
    let callback = format!("{REDIRECT}?code=abc&state={state}");
    assert_eq!(
        code_of(finish_at(dir.path(), &pool, &callback, &fake, NOW)),
        "OK"
    );
}

#[test]
fn denial_expiry_cancel_and_a_missing_refresh_token_create_no_account() {
    let dir = tempfile::tempdir().unwrap();
    let pool = crate::test_support::pool_with_seeded_data();
    let fake = Fake::new("none@outlook.com", None);

    let state = start(dir.path(), Purpose::Account).state;
    let denied = format!("{REDIRECT}?error=access_denied&state={state}");
    assert_eq!(
        code_of(finish_at(dir.path(), &pool, &denied, &fake, NOW)),
        "OAUTH_DENIED"
    );

    let state = start(dir.path(), Purpose::Account).state;
    let callback = format!("{REDIRECT}?code=abc&state={state}");
    assert_eq!(
        code_of(finish_at(dir.path(), &pool, &callback, &fake, NOW + TTL_MS)),
        "OAUTH_EXPIRED"
    );

    let state = start(dir.path(), Purpose::Account).state;
    assert!(cancel(dir.path(), &KEY, &state).unwrap());
    let callback = format!("{REDIRECT}?code=abc&state={state}");
    assert_eq!(
        code_of(finish_at(dir.path(), &pool, &callback, &fake, NOW)),
        "OAUTH_NO_PENDING"
    );

    let state = start(dir.path(), Purpose::Account).state;
    let callback = format!("{REDIRECT}?code=abc&state={state}");
    assert_eq!(
        code_of(finish_at(dir.path(), &pool, &callback, &fake, NOW)),
        "OAUTH_MISSING_REFRESH_TOKEN"
    );
    assert_eq!(accounts(&pool, "none@outlook.com"), 0);
}

#[test]
fn an_identity_sign_in_returns_the_id_token_and_stores_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let pool = crate::test_support::pool_with_seeded_data();
    let state = start(dir.path(), Purpose::IdentityToken).state;
    let fake = Fake::new("identity@outlook.com", Some("refresh"));
    let callback = format!("{REDIRECT}?code=abc&state={state}");
    match finish_at(dir.path(), &pool, &callback, &fake, NOW) {
        Ok(SignedIn::IdentityToken(token)) => assert_eq!(token, "id-token"),
        _ => panic!("expected an ID token"),
    }
    assert_eq!(accounts(&pool, "identity@outlook.com"), 0);
    assert!(!pending_path(dir.path()).exists());
}

struct Tokens {
    consent: Mutex<bool>,
    rejected: Mutex<Vec<Option<String>>>,
}

impl HostTokenProvider for Tokens {
    fn access_token(
        &self,
        request: &HostTokenRequest,
    ) -> std::result::Result<HostToken, HostTokenError> {
        assert_eq!(request.email, "host@gmail.com");
        self.rejected
            .lock()
            .unwrap()
            .push(request.rejected_token.clone());
        if *self.consent.lock().unwrap() {
            return Err(HostTokenError::ConsentRequired);
        }
        Ok(HostToken {
            access_token: "renewed".into(),
            expires_at: "2999-01-01T00:00:00Z".into(),
        })
    }
}

// The only test that installs a host token provider: it is process-wide.
#[test]
fn a_host_token_account_renews_from_the_host_and_reports_consent() {
    let pool = crate::test_support::pool_with_seeded_data();
    let token = HostToken {
        access_token: "first".into(),
        expires_at: "2000-01-01T00:00:00Z".into(),
    };
    let account = host_sign_in_with(&pool, &KEY, token, None, &Fake::new("host@gmail.com", None))
        .expect("host account");
    let provider = Arc::new(Tokens {
        consent: Mutex::new(false),
        rejected: Mutex::default(),
    });
    set_host_token_provider(provider.clone());

    let resolved = account::resolve_account_auth_pooled(&pool, &KEY, &account.id).expect("renewed");
    assert!(matches!(
        resolved.auth,
        account::ImapAuth::OAuth2 { ref access_token } if access_token == "renewed"
    ));
    assert_eq!(
        *provider.rejected.lock().unwrap(),
        [Some("first".to_string())]
    );

    *provider.consent.lock().unwrap() = true;
    account::invalidate_oauth2_token(&pool.get().unwrap(), &account.id).unwrap();
    let error = account::resolve_account_auth_pooled(&pool, &KEY, &account.id)
        .err()
        .expect("consent required");
    assert!(error.to_string().contains("consent_required"), "{error}");
}
