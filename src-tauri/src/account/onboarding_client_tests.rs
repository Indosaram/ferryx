//! Client-side login and enrollment-retention tests against the real account router.

use std::sync::Arc;

use ferryx_account::machine_requests::ProxyHeaders;
use ferryx_account::mailer::FileMailer;
use ferryx_account::origin::DeploymentMode;
use ferryx_account::service::{router, AccountState};
use ferryx_account::store::{random_token, token_hash, MachineRecord, SessionRecord, UserRecord};
use ferryx_foundation::util::now_secs;

const ORIGIN: &str = "https://relay.test";

struct Fixture {
    url: String,
    state: Arc<AccountState>,
    server: tokio::task::JoinHandle<()>,
    _tmp: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn spawn(mode: DeploymentMode) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let mailer = Arc::new(FileMailer::with_dir(tmp.path().join("mail")));
    let state = Arc::new(
        AccountState::new(tmp.path(), ORIGIN, mailer)
            .with_deployment_mode(mode)
            .with_proxy_headers(ProxyHeaders::Cloudflare),
    );
    let app = router(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Fixture {
        url: format!("http://{addr}"),
        state,
        server,
        _tmp: tmp,
    }
}

/// Seeds a user with a live session and returns its bearer token.
fn seed_user(fx: &Fixture, user_id: &str, email: &str) -> String {
    let token = random_token();
    let (user_id, email, hash) = (user_id.to_string(), email.to_string(), token_hash(&token));
    fx.state
        .mutate(|store| {
            store.users.insert(
                user_id.clone(),
                UserRecord {
                    user_id: user_id.clone(),
                    email,
                    created_at: 1,
                },
            );
            store.sessions.insert(
                hash,
                SessionRecord {
                    user_id,
                    expires_at: now_secs() + 3600,
                },
            );
            Ok(())
        })
        .unwrap();
    token
}

fn seed_machine(fx: &Fixture, owner: &str, machine_id: &str, public_key: &str) {
    let (owner, machine_id, public_key) = (
        owner.to_string(),
        machine_id.to_string(),
        public_key.to_string(),
    );
    fx.state
        .mutate(|store| {
            store.machines.insert(
                format!("rec-{machine_id}"),
                MachineRecord {
                    machine_record_id: format!("rec-{machine_id}"),
                    owner_user_id: owner,
                    machine_id: machine_id.clone(),
                    display_name: machine_id,
                    public_key: public_key.clone(),
                    attach_public_key: public_key,
                    relay_origin: ORIGIN.to_string(),
                    platform: "linux".to_string(),
                    enrollment_epoch: 1,
                    enrolled_at: 1,
                    last_seen_at: 0,
                    device_key: None,
                },
            );
            Ok(())
        })
        .unwrap();
}

/// F4 MAJOR-B: `ferryx account login` on a machine already enrolled to the approving owner keeps
/// the enrollment record byte for byte (its epoch binds every paired client's attach
/// handshake) and only saves the session. An unenrolled machine, or one enrolled to another
/// owner, is still enrolled.
#[tokio::test]
async fn login_keeps_an_enrollment_of_the_same_owner_and_enrolls_otherwise() {
    use crate::account::enroll_client::{
        finish_login_at, AccountEnrollmentRecord, DeviceAuthApproval, ACCOUNT_ENROLLMENT_FILE,
        ACCOUNT_SESSION_FILE,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fx = spawn(DeploymentMode::SelfHost).await;
    let owner = seed_user(&fx, "user-a", "a@test.local");
    let stranger = seed_user(&fx, "user-b", "b@test.local");
    seed_machine(&fx, "user-a", "mach-login", "pk");
    let enrolled = AccountEnrollmentRecord {
        account_id: "user-a".into(),
        machine_record_id: "rec-mach-login".into(),
        account_origin: fx.url.clone(),
        relay_origin: ORIGIN.into(),
        enrollment_epoch: "1".into(),
        enrolled_at: 1,
        device_key_omitted: false,
    };
    let fresh = AccountEnrollmentRecord {
        enrollment_epoch: "2".into(),
        ..enrolled.clone()
    };
    let approval = |session: &str| DeviceAuthApproval {
        enrollment_code: "unused-code".into(),
        session_token: Some(session.to_owned()),
    };
    let enrolls = AtomicUsize::new(0);
    let enroll = || {
        enrolls.fetch_add(1, Ordering::SeqCst);
        let record = fresh.clone();
        async move { Ok(record) }
    };

    // Already enrolled to the approving owner: kept byte for byte, session saved.
    let dir = tempfile::tempdir().unwrap();
    let record_path = dir.path().join(ACCOUNT_ENROLLMENT_FILE);
    crate::remote::auth::write_private_json(&record_path, &enrolled).unwrap();
    let before = std::fs::read(&record_path).unwrap();
    let login = finish_login_at(
        dir.path(),
        &format!("{}/", fx.url),
        &approval(&owner),
        enroll,
    )
    .await
    .unwrap();
    assert!(login.kept_enrollment);
    assert_eq!(enrolls.load(Ordering::SeqCst), 0, "no re-enrollment");
    assert_eq!(
        std::fs::read(&record_path).unwrap(),
        before,
        "the enrollment record is unchanged"
    );
    assert_eq!(login.record.enrollment_epoch, "1", "the epoch is unchanged");
    assert!(matches!(login.session_saved, Some(Ok(()))));
    let saved = crate::account::enroll_client::load_account_session_at(
        &dir.path().join(ACCOUNT_SESSION_FILE),
    )
    .unwrap();
    assert_eq!(saved.session_token, owner);

    // Enrolled, but the login was approved by another owner: enrolled again.
    let login = finish_login_at(dir.path(), &fx.url, &approval(&stranger), enroll)
        .await
        .unwrap();
    assert!(!login.kept_enrollment);
    assert_eq!(enrolls.load(Ordering::SeqCst), 1);

    // An older account service sends no session: ownership cannot be checked, so it enrolls.
    let no_session = DeviceAuthApproval {
        enrollment_code: "unused-code".into(),
        session_token: None,
    };
    let login = finish_login_at(dir.path(), &fx.url, &no_session, enroll)
        .await
        .unwrap();
    assert!(!login.kept_enrollment);
    assert!(login.session_saved.is_none());
    assert_eq!(enrolls.load(Ordering::SeqCst), 2);

    // The ownership check fails (the account refuses the session): the login fails closed,
    // without re-enrolling and with the record untouched.
    let error = finish_login_at(dir.path(), &fx.url, &approval("unknown-session"), enroll)
        .await
        .unwrap_err();
    assert_eq!(error.status, 401, "{error}");
    assert_eq!(
        enrolls.load(Ordering::SeqCst),
        2,
        "no re-enrollment on a failed check"
    );
    assert_eq!(std::fs::read(&record_path).unwrap(), before);

    // Not enrolled: enrolled, and the session saved.
    let empty = tempfile::tempdir().unwrap();
    let login = finish_login_at(empty.path(), &fx.url, &approval(&owner), enroll)
        .await
        .unwrap();
    assert!(!login.kept_enrollment);
    assert_eq!(enrolls.load(Ordering::SeqCst), 3);
    assert_eq!(login.record.enrollment_epoch, "2");
    assert!(empty.path().join(ACCOUNT_SESSION_FILE).is_file());

    // Enrolled at another origin: enrolled at this one.
    let elsewhere = tempfile::tempdir().unwrap();
    let other_origin = AccountEnrollmentRecord {
        account_origin: "https://other.test".into(),
        ..enrolled.clone()
    };
    crate::remote::auth::write_private_json(
        &elsewhere.path().join(ACCOUNT_ENROLLMENT_FILE),
        &other_origin,
    )
    .unwrap();
    let login = finish_login_at(elsewhere.path(), &fx.url, &approval(&owner), enroll)
        .await
        .unwrap();
    assert!(!login.kept_enrollment);
    assert_eq!(enrolls.load(Ordering::SeqCst), 4);
}
