use std::collections::HashMap;
use std::sync::Mutex;

use super::*;

const AUTOCONFIG: &str = "https://autoconfig.company.example/mail/config-v1.1.xml";
const WELL_KNOWN: &str = "https://company.example/.well-known/autoconfig/mail/config-v1.1.xml";
const ISPDB: &str = "https://autoconfig.thunderbird.net/v1.1/company.example";

#[derive(Default)]
struct Fake {
    pages: HashMap<String, (u16, Option<String>, Vec<u8>)>,
    private_hosts: Vec<&'static str>,
    srv: HashMap<String, Vec<(u16, u16, u16, &'static str)>>,
    hang: bool,
    requested: Mutex<Vec<String>>,
}

impl Fake {
    fn page(mut self, url: &str, body: &str) -> Self {
        self.pages
            .insert(url.into(), (200, None, body.as_bytes().to_vec()));
        self
    }

    fn redirect(mut self, url: &str, to: &str) -> Self {
        self.pages
            .insert(url.into(), (302, Some(to.into()), Vec::new()));
        self
    }

    fn mail_srv(mut self) -> Self {
        self.srv.insert(
            "_imaps._tcp.company.example.".into(),
            vec![
                (20, 0, 993, "backup.company.example."),
                (10, 1, 993, "srv-imap.company.example."),
            ],
        );
        self.srv.insert(
            "_submission._tcp.company.example.".into(),
            vec![(10, 0, 587, "srv-smtp.company.example.")],
        );
        self
    }

    fn requested(&self) -> Vec<String> {
        self.requested.lock().unwrap().clone()
    }
}

impl Network for Fake {
    async fn resolve(&self, host: &str) -> Vec<IpAddr> {
        if self.private_hosts.contains(&host) {
            vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))]
        } else {
            vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]
        }
    }

    async fn get(&self, url: &Url, _addresses: &[IpAddr]) -> Option<Reply> {
        self.requested.lock().unwrap().push(url.to_string());
        if self.hang {
            std::future::pending::<()>().await;
        }
        self.pages
            .get(url.as_str())
            .map(|(status, location, body)| Reply {
                status: *status,
                location: location.clone(),
                body: body.clone(),
            })
    }

    async fn srv(&self, name: &str) -> Vec<SrvRecord> {
        self.srv
            .get(name)
            .into_iter()
            .flatten()
            .map(|&(priority, weight, port, target)| SrvRecord {
                priority,
                weight,
                port,
                target: target.to_string(),
            })
            .collect()
    }
}

fn config(prefix: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<clientConfig version="1.1"><emailProvider id="company.example">
  <incomingServer type="imap"><hostname>plain.company.example</hostname><port>143</port><socketType>plain</socketType></incomingServer>
  <incomingServer type="imap"><hostname>{prefix}-imap.%EMAILDOMAIN%</hostname><port>993</port><socketType>SSL</socketType><username>%EMAILLOCALPART%</username></incomingServer>
  <outgoingServer type="smtp"><hostname>{prefix}-smtp.company.example</hostname><port>587</port><socketType>STARTTLS</socketType></outgoingServer>
</emailProvider></clientConfig>"#
    )
}

async fn run(fake: &Fake) -> Discovery {
    discover(fake, "Jo.Doe@Company.Example").await.unwrap()
}

fn found(discovery: Discovery) -> Settings {
    match discovery {
        Discovery::Found(settings) => settings,
        other => panic!("expected settings, got {other:?}"),
    }
}

#[tokio::test]
async fn the_domain_beats_ispdb_which_beats_srv() {
    let all = Fake::default()
        .page(AUTOCONFIG, &config("own"))
        .page(ISPDB, &config("ispdb"))
        .mail_srv();
    let settings = found(run(&all).await);
    assert_eq!(settings.source, Source::Autoconfig);
    assert_eq!(settings.imap_host, "own-imap.company.example");
    assert_eq!(settings.smtp_host, "own-smtp.company.example");
    assert_eq!((settings.imap_port, settings.smtp_port), (993, 587));
    assert_eq!(settings.username.as_deref(), Some("Jo.Doe"));
    assert_eq!(settings.redirected_to, None);

    let well_known = Fake::default()
        .page(WELL_KNOWN, &config("known"))
        .page(ISPDB, &config("ispdb"));
    assert_eq!(
        found(run(&well_known).await).imap_host,
        "known-imap.company.example"
    );

    let ispdb = Fake::default().page(ISPDB, &config("ispdb")).mail_srv();
    assert_eq!(found(run(&ispdb).await).source, Source::Ispdb);
    assert_eq!(ispdb.requested(), [AUTOCONFIG, WELL_KNOWN, ISPDB]);
    assert!(ispdb.requested().iter().all(|url| !url.contains("Doe")));

    let srv = found(run(&Fake::default().mail_srv()).await);
    assert_eq!(srv.source, Source::Srv);
    assert_eq!(srv.imap_host, "srv-imap.company.example");
    assert!(matches!(srv.imap_encryption, Encryption::Tls));
    assert!(matches!(srv.smtp_encryption, Encryption::StartTls));

    assert!(matches!(
        run(&Fake::default()).await,
        Discovery::Manual { refused: false }
    ));
}

#[tokio::test]
async fn malformed_and_oversized_documents_are_not_used() {
    let oversized = format!("{}{}", config("big"), " ".repeat(MAX_RESPONSE_BYTES));
    let fake = Fake::default()
        .page(AUTOCONFIG, "<clientConfig><incomingServer")
        .page(WELL_KNOWN, &oversized)
        .page(ISPDB, &config("ispdb"));
    assert_eq!(found(run(&fake).await).source, Source::Ispdb);

    let entities = r#"<!DOCTYPE c [<!ENTITY a "x">]><clientConfig>&a;</clientConfig>"#;
    let fake = Fake::default().page(AUTOCONFIG, entities);
    assert!(matches!(run(&fake).await, Discovery::Manual { .. }));

    let mut body = Vec::new();
    assert!(append_capped(&mut body, &vec![0; MAX_RESPONSE_BYTES]));
    assert!(!append_capped(&mut body, &[0; 4096]));
    assert_eq!(body.len(), MAX_RESPONSE_BYTES + 1);
}

#[tokio::test]
async fn hostile_redirects_are_refused() {
    let insecure = Fake::default()
        .redirect(AUTOCONFIG, "http://autoconfig.company.example/config.xml")
        .page(ISPDB, &config("ispdb"));
    assert!(matches!(
        run(&insecure).await,
        Discovery::Manual { refused: true }
    ));
    assert_eq!(insecure.requested(), [AUTOCONFIG]);

    for target in [
        "https://10.0.0.5/c",
        "https://[::1]/c",
        "https://router.lan/c",
    ] {
        let mut private = Fake::default().redirect(AUTOCONFIG, target);
        private.private_hosts = vec!["router.lan"];
        assert!(
            matches!(run(&private).await, Discovery::Manual { refused: true }),
            "{target}"
        );
        assert_eq!(private.requested(), [AUTOCONFIG], "{target}");
    }

    let looping = Fake::default().redirect(AUTOCONFIG, AUTOCONFIG);
    assert!(matches!(
        run(&looping).await,
        Discovery::Manual { refused: true }
    ));
    assert_eq!(looping.requested().len(), MAX_REDIRECTS + 1);
}

#[tokio::test]
async fn a_cross_domain_redirect_is_reported_for_display() {
    let fake = Fake::default()
        .redirect(AUTOCONFIG, "https://config.hoster.example/company")
        .page("https://config.hoster.example/company", &config("hosted"));
    let settings = found(run(&fake).await);
    assert_eq!(
        settings.redirected_to.as_deref(),
        Some("config.hoster.example")
    );
}

#[tokio::test(start_paused = true)]
async fn one_deadline_ends_the_whole_search() {
    let fake = Fake {
        hang: true,
        ..Fake::default()
    };
    let started = tokio::time::Instant::now();
    assert!(matches!(
        run(&fake).await,
        Discovery::Manual { refused: false }
    ));
    assert_eq!(started.elapsed(), DEADLINE);
    assert_eq!(fake.requested(), [AUTOCONFIG]);
}

#[test]
fn only_public_addresses_and_real_domains_are_searched() {
    for private in [
        "127.0.0.1",
        "10.1.2.3",
        "172.16.0.1",
        "192.168.0.1",
        "169.254.1.1",
        "100.64.0.1",
        "0.0.0.0",
        "::1",
        "fe80::1",
        "fd00::1",
        "::ffff:10.0.0.1",
        "64:ff9b::a00:1",
    ] {
        assert!(!is_public(private.parse().unwrap()), "{private}");
    }
    for public in ["93.184.216.34", "2606:4700::1111", "64:ff9b::5db8:d822"] {
        assert!(is_public(public.parse().unwrap()), "{public}");
    }
    for email in [
        "user@localhost",
        "user@127.0.0.1",
        "user@a.example/path",
        "nobody",
        "@company.example",
    ] {
        assert!(parse_address(email).is_err(), "{email}");
    }
}
