//! Loopback Apple and Google fakes that speak TLS with ALPN `h2` only.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use ferryx_push::apns::{ApnsCredentials, ApnsEnvironment, ApnsSender};
use ferryx_push::fcm::{FcmCredentials, FcmSender};
use ferryx_push::service::{Clock, DeliveryOutcome, Destination, MailPushService};
use ferryx_push::signal::MailSignal;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use jwt_simple::algorithms::{ES256KeyPair, RS256KeyPair};
use serde_json::{json, Value};
use tokio_rustls::rustls;

const DEVICE: &str = "abababababababababababababababababababababababababababababababab";

#[derive(Clone)]
struct Seen {
    version: hyper::Version,
    path: String,
    headers: hyper::HeaderMap,
    body: String,
}

/// Status, `Retry-After` seconds and body of one scripted answer.
type Answer = (u16, Option<u64>, String);

struct Fake {
    url: String,
    certificate: Vec<u8>,
    seen: Arc<Mutex<Vec<Seen>>>,
    answers: Arc<Mutex<VecDeque<Answer>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fake {
    async fn start() -> Self {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let certificate = cert.der().to_vec();
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(signing_key.serialize_der().into()),
        )
        .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::<Seen>::new()));
        let answers = Arc::new(Mutex::new(VecDeque::<Answer>::new()));
        let (log, script) = (seen.clone(), answers.clone());
        let server = tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let (acceptor, log, script) = (acceptor.clone(), log.clone(), script.clone());
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let service = hyper::service::service_fn(
                        move |request: hyper::Request<hyper::body::Incoming>| {
                            let (log, script) = (log.clone(), script.clone());
                            async move {
                                let (parts, body) = request.into_parts();
                                let body = body.collect().await.unwrap().to_bytes();
                                let path = parts.uri.path().to_string();
                                log.lock().unwrap().push(Seen {
                                    version: parts.version,
                                    path: path.clone(),
                                    headers: parts.headers,
                                    body: String::from_utf8_lossy(&body).into_owned(),
                                });
                                let (status, after, body) = if path == "/token" {
                                    let token =
                                        json!({ "access_token": "access-1", "expires_in": 3600 });
                                    (200, None, token.to_string())
                                } else {
                                    script.lock().unwrap().pop_front().unwrap_or((
                                        200,
                                        None,
                                        String::new(),
                                    ))
                                };
                                let mut response = hyper::Response::builder().status(status);
                                if let Some(after) = after {
                                    response = response.header("retry-after", after);
                                }
                                Ok::<_, Infallible>(
                                    response.body(Full::new(Bytes::from(body))).unwrap(),
                                )
                            }
                        },
                    );
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(tls), service)
                        .await;
                });
            }
        });
        Self {
            url,
            certificate,
            seen,
            answers,
            server,
        }
    }

    fn client_builder(&self) -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_der(&self.certificate).unwrap())
    }

    fn client(&self) -> reqwest::Client {
        self.client_builder().build().unwrap()
    }

    fn answer(&self, status: u16, after: Option<u64>, body: Value) {
        self.answers
            .lock()
            .unwrap()
            .push_back((status, after, body.to_string()));
    }

    fn seen(&self, path_prefix: &str) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.path.starts_with(path_prefix))
            .cloned()
            .collect()
    }

    fn apns(&self) -> Arc<ApnsSender> {
        let key = ES256KeyPair::generate().to_pem().unwrap();
        Arc::new(ApnsSender::for_test(
            ApnsCredentials::for_test(key, "HLC2K69Y8G", "5DUM8WPB4C"),
            "com.ferryx.mobile".into(),
            self.client(),
            self.url.clone(),
        ))
    }

    fn fcm(&self) -> Arc<FcmSender> {
        let account = json!({
            "project_id": "ferryx-test",
            "client_email": "push@ferryx-test.iam.gserviceaccount.com",
            "private_key": RS256KeyPair::generate(2048).unwrap().to_pem().unwrap(),
            "token_uri": format!("{}/token", self.url),
        });
        Arc::new(FcmSender::for_test(
            FcmCredentials::from_json(account.to_string().as_bytes()).unwrap(),
            self.client(),
            self.url.clone(),
        ))
    }
}

/// Advances itself instead of sleeping and records every wait.
struct FakeClock {
    now: Mutex<u64>,
    slept: Mutex<Vec<Duration>>,
}

impl FakeClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(1_700_000_000),
            slept: Mutex::new(Vec::new()),
        })
    }
}

impl Clock for FakeClock {
    fn now(&self) -> u64 {
        *self.now.lock().unwrap()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        *self.now.lock().unwrap() += duration.as_secs();
        self.slept.lock().unwrap().push(duration);
        Box::pin(async {})
    }
}

const APNS: Destination<'static> = Destination::Apns {
    environment: ApnsEnvironment::Sandbox,
    token: DEVICE,
};
const FCM: Destination<'static> = Destination::Fcm {
    token: "fcm-device",
};

fn watched() -> MailSignal {
    MailSignal::WatchedArrived {
        mailbox: "0123456789abcdef0123456789abcdef".into(),
    }
}

#[tokio::test]
async fn apns_speaks_h2_with_the_delivery_headers_and_the_fake_refuses_http1() {
    let fake = Fake::start().await;
    let refused = fake
        .client_builder()
        .http1_only()
        .build()
        .unwrap()
        .get(format!("{}/3/device/{DEVICE}", fake.url))
        .send()
        .await;
    assert!(refused.is_err(), "HTTP/1.1 must not be served");

    let clock = FakeClock::new();
    let service = MailPushService::new(Some(fake.apns()), None).with_clock(clock.clone());
    let collapse = "9f8e7d6c5b4a39281706f5e4d3c2b1a0";
    assert_eq!(
        service
            .deliver(APNS, &watched(), Some(collapse), None)
            .await,
        DeliveryOutcome::Delivered
    );
    let seen = fake.seen("/3/device/").remove(0);
    assert_eq!(seen.version, hyper::Version::HTTP_2);
    assert_eq!(seen.path, format!("/3/device/{DEVICE}"));
    assert_eq!(seen.headers["apns-topic"], "com.ferryx.mobile");
    assert_eq!(seen.headers["apns-push-type"], "alert");
    assert_eq!(seen.headers["apns-priority"], "10");
    assert_eq!(seen.headers["apns-collapse-id"], collapse);
    assert_eq!(
        seen.headers["apns-expiration"],
        (1_700_000_000u64 + 86_400).to_string().as_str()
    );
    assert!(seen.headers["authorization"]
        .to_str()
        .unwrap()
        .starts_with("bearer "));
    let body = serde_json::from_str::<Value>(&seen.body).unwrap();
    assert_eq!(body["ferryx"]["kind"], "watched-arrived");
    // Visible and mutable, and it wakes the app to fetch.
    assert!(body["aps"]["alert"].is_object());
    assert_eq!(body["aps"]["mutable-content"], 1);
    assert_eq!(body["aps"]["content-available"], 1);
}

#[tokio::test]
async fn transient_failures_retry_and_stop_at_expiry() {
    let fake = Fake::start().await;
    let clock = FakeClock::new();
    let service = MailPushService::new(Some(fake.apns()), None).with_clock(clock.clone());
    fake.answer(503, Some(30), json!({ "reason": "ServiceUnavailable" }));
    assert_eq!(
        service.deliver(APNS, &watched(), None, None).await,
        DeliveryOutcome::Delivered
    );
    assert_eq!(*clock.slept.lock().unwrap(), vec![Duration::from_secs(30)]);

    // A wait that would pass the pulse's 30-minute life is not started.
    fake.answer(429, Some(3600), json!({ "reason": "TooManyRequests" }));
    assert!(matches!(
        service
            .deliver(APNS, &MailSignal::RefreshPulse, None, None)
            .await,
        DeliveryOutcome::Failed(_)
    ));
    assert_eq!(clock.slept.lock().unwrap().len(), 1);
    assert_eq!(fake.seen("/3/device/").len(), 3);
}

#[tokio::test]
async fn a_dead_token_is_gone_on_both_providers() {
    let fake = Fake::start().await;
    let service = MailPushService::new(Some(fake.apns()), Some(fake.fcm()));
    fake.answer(410, None, json!({ "reason": "Unregistered" }));
    assert_eq!(
        service.deliver(APNS, &watched(), None, None).await,
        DeliveryOutcome::Gone
    );
    fake.answer(
        404,
        None,
        json!({ "error": { "status": "NOT_FOUND", "details": [{ "errorCode": "UNREGISTERED" }] } }),
    );
    assert_eq!(
        service.deliver(FCM, &watched(), None, None).await,
        DeliveryOutcome::Gone
    );
    fake.answer(
        400,
        None,
        json!({ "error": { "details": [{ "errorCode": "INVALID_ARGUMENT" }] } }),
    );
    assert!(matches!(
        service.deliver(FCM, &watched(), None, None).await,
        DeliveryOutcome::Failed(_)
    ));
}

#[tokio::test]
async fn fcm_caches_its_access_token_and_renews_it_once_after_a_401() {
    let fake = Fake::start().await;
    let service = MailPushService::new(None, Some(fake.fcm()));
    for _ in 0..2 {
        assert_eq!(
            service.deliver(FCM, &watched(), None, None).await,
            DeliveryOutcome::Delivered
        );
    }
    assert_eq!(fake.seen("/token").len(), 1);
    assert!(fake.seen("/token")[0].body.contains("assertion="));
    let sent = fake
        .seen("/v1/projects/ferryx-test/messages:send")
        .remove(0);
    assert_eq!(sent.headers["authorization"], "Bearer access-1");
    let body: Value = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body["message"]["token"], "fcm-device");
    assert_eq!(body["message"]["android"]["priority"], "HIGH");

    fake.answer(401, None, json!({ "error": {} }));
    assert_eq!(
        service.deliver(FCM, &watched(), None, None).await,
        DeliveryOutcome::Delivered
    );
    assert_eq!(fake.seen("/token").len(), 2);
}

#[tokio::test]
async fn a_platform_without_credentials_is_unavailable() {
    let service = MailPushService::new(None, None);
    assert!(!service.is_configured());
    for destination in [APNS, FCM] {
        assert_eq!(
            service.deliver(destination, &watched(), None, None).await,
            DeliveryOutcome::Unavailable
        );
    }
}
