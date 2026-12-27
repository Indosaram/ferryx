//! Nothing the watcher logs or prints about a mailbox contains its credentials.

mod support;

use std::sync::Arc;

use parking_lot::Mutex;
use support::*;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn logs_and_debug_output_hold_no_credential() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    // The paused current-thread runtime runs every watch task on this thread.
    let _logging = tracing::subscriber::set_default(subscriber);
    let mut h = Harness::new().await;
    h.server.set_password("changed");
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    assert_eq!(h.report_until("login-rejected").await, "m1");
    h.net.answer("pop.example.com", &["10.0.0.1"]);
    assert!(h.register("m2", pop3("pop.example.com"), 1).await.is_err());

    // What a panic message or crash report would print.
    let printed = format!(
        "{:?}{}",
        imap("mail.example.com"),
        String::from_utf8_lossy(&log.0.lock())
    );
    for secret in [PASSWORD, USERNAME] {
        assert!(!printed.contains(secret), "{secret}");
    }
}
