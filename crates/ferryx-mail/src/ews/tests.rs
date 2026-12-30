//! Protocol fakes: a scripted Exchange server behind the transport seam. NTLM runs
//! through sspi's real client for both legs, but the fake does not verify the response or
//! the channel binding, and it models no connections or TLS: connection reuse in
//! [`super::http::ReqwestEws`] is not exercised here.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use base64::prelude::BASE64_STANDARD;
use base64::Engine as _;
use ferryx_mail_core::error::AppError;
use ferryx_mail_core::mailbox::{
    ListRange, ListRequest, MailboxBackend, MessageFlag, MessageRef, OutgoingMessage,
};

use super::autodiscover::{discover_for_test, server_url, DiscoverRequest, Discovery};
use super::http::{channel_binding, EwsResponse, EwsTransport, Session, TransportError};
use super::{read_response, soap, EwsBackend};

const USER: &str = "CORP\\ann";
const PASSWORD: &str = "secret";
const NTLM: &str = "Negotiate, NTLM";

enum Reply {
    Xml(u16, String),
    Redirect(String),
    Fail(TransportError),
}

#[derive(Default)]
struct Server {
    offers: String,
    replies: VecDeque<Reply>,
    /// Every request as (authorization, body).
    requests: Vec<(Option<String>, String)>,
    signed_in: bool,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Server>>);

/// A CHALLENGE_MESSAGE: unicode and NTLM, with a timestamped target info.
fn challenge() -> Vec<u8> {
    let mut info = Vec::new();
    info.extend_from_slice(&[7, 0, 8, 0]);
    info.extend_from_slice(&133_000_000_000_000_000_u64.to_le_bytes());
    info.extend_from_slice(&[0, 0, 0, 0]);
    let length = (info.len() as u16).to_le_bytes();
    let mut message = b"NTLMSSP\0".to_vec();
    message.extend_from_slice(&2_u32.to_le_bytes());
    message.extend_from_slice(&[0, 0, 0, 0, 48, 0, 0, 0]);
    message.extend_from_slice(&0x0080_0201_u32.to_le_bytes());
    message.extend_from_slice(&[1; 8]);
    message.extend_from_slice(&[0; 8]);
    message.extend_from_slice(&length);
    message.extend_from_slice(&length);
    message.extend_from_slice(&48_u32.to_le_bytes());
    message.extend_from_slice(&info);
    message
}

fn refused(offers: &str) -> EwsResponse {
    EwsResponse {
        status: 401,
        challenges: vec![offers.to_string()],
        ..EwsResponse::default()
    }
}

impl EwsTransport for Fake {
    fn post(
        &self,
        authorization: Option<&str>,
        body: &[u8],
    ) -> Result<EwsResponse, TransportError> {
        let mut server = self.0.lock().unwrap();
        server.requests.push((
            authorization.map(str::to_string),
            String::from_utf8_lossy(body).into_owned(),
        ));
        let offers = server.offers.clone();
        let accepted = match authorization {
            Some(header) => match header.split_once(' ') {
                Some(("Basic", secret)) => {
                    secret == BASE64_STANDARD.encode(format!("{USER}:{PASSWORD}"))
                }
                Some(("NTLM", token)) => {
                    let token = BASE64_STANDARD.decode(token).unwrap();
                    assert_eq!(&token[..8], b"NTLMSSP\0");
                    if token[8] == 1 {
                        assert!(body.is_empty(), "the negotiate leg carries no request");
                        return Ok(refused(&format!(
                            "NTLM {}",
                            BASE64_STANDARD.encode(challenge())
                        )));
                    }
                    assert_eq!(token[8], 3);
                    server.signed_in = true;
                    true
                }
                _ => false,
            },
            None => server.signed_in && !body.is_empty(),
        };
        if !accepted {
            return Ok(refused(&offers));
        }
        match server.replies.pop_front().expect("an unexpected request") {
            Reply::Xml(status, text) => Ok(EwsResponse {
                status,
                body: text.into_bytes(),
                ..EwsResponse::default()
            }),
            Reply::Redirect(location) => Ok(EwsResponse {
                status: 302,
                location: Some(location),
                ..EwsResponse::default()
            }),
            Reply::Fail(error) => Err(error),
        }
    }
}

fn server(offers: &str, replies: Vec<Reply>) -> Fake {
    Fake(Arc::new(Mutex::new(Server {
        offers: offers.to_string(),
        replies: replies.into(),
        ..Server::default()
    })))
}

impl Fake {
    fn backend(&self, password: &str) -> EwsBackend<Fake> {
        EwsBackend::new(Session::new(
            self.clone(),
            USER.to_string(),
            password.to_string(),
        ))
    }

    fn push(&self, reply: Reply) {
        self.0.lock().unwrap().replies.push_back(reply);
    }

    fn requests(&self) -> Vec<(Option<String>, String)> {
        self.0.lock().unwrap().requests.clone()
    }

    fn bodies_with(&self, needle: &str) -> Vec<String> {
        self.requests()
            .into_iter()
            .map(|(_, body)| body)
            .filter(|body| body.contains(needle))
            .collect()
    }
}

fn soap_of(version: (u32, u32), body: &str) -> String {
    format!(
        "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" \
xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\">\
<s:Header><t:ServerVersionInfo MajorVersion=\"{}\" MinorVersion=\"{}\"/></s:Header>\
<s:Body>{body}</s:Body></s:Envelope>",
        version.0, version.1
    )
}

fn results(messages: &str) -> Reply {
    Reply::Xml(
        200,
        soap_of(
            (15, 2),
            &format!("<m:R><m:ResponseMessages>{messages}</m:ResponseMessages></m:R>"),
        ),
    )
}

fn success(content: &str) -> String {
    format!(
        "<m:M ResponseClass=\"Success\"><m:ResponseCode>NoError</m:ResponseCode>{content}</m:M>"
    )
}

fn error(code: &str) -> String {
    format!("<m:M ResponseClass=\"Error\"><m:ResponseCode>{code}</m:ResponseCode></m:M>")
}

fn inbox_folder() -> String {
    success("<m:Folders><t:Folder><t:FolderId Id=\"in\"/></t:Folder></m:Folders>")
}

/// The two requests that resolve folder paths.
fn folders() -> [Reply; 2] {
    let folder = |id: &str, parent: &str, name: &str, class: &str| {
        format!("<t:Create><t:Folder><t:FolderId Id=\"{id}\"/><t:ParentFolderId Id=\"{parent}\"/><t:FolderClass>{class}</t:FolderClass><t:DisplayName>{name}</t:DisplayName></t:Folder></t:Create>")
    };
    let changes = [
        folder("in", "root", "Posteingang", "IPF.Note"),
        folder("sub", "in", "A/B", "IPF.Note"),
        folder("cfg", "root", "Settings", "IPF.Configuration"),
    ]
    .concat();
    let special = [
        inbox_folder(),
        error("ErrorFolderNotFound"),
        error("ErrorFolderNotFound"),
        error("ErrorFolderNotFound"),
        error("ErrorFolderNotFound"),
    ]
    .concat();
    [
        results(&success(&format!("<m:SyncState>h</m:SyncState><m:IncludesLastFolderInRange>true</m:IncludesLastFolderInRange><m:Changes>{changes}</m:Changes>"))),
        results(&special),
    ]
}

fn changes(state: &str, last: bool, changes: &str) -> Reply {
    results(&success(&format!("<m:SyncState>{state}</m:SyncState><m:IncludesLastItemInRange>{last}</m:IncludesLastItemInRange><m:Changes>{changes}</m:Changes>")))
}

fn created(id: &str) -> String {
    format!("<t:Create><t:Message><t:ItemId Id=\"{id}\" ChangeKey=\"k\"/></t:Message></t:Create>")
}

fn item(id: &str, received: &str, read: bool) -> String {
    success(&format!("<m:Items><t:Message><t:ItemId Id=\"{id}\" ChangeKey=\"k\"/><t:Subject>S {id}&#x1;</t:Subject><t:DateTimeReceived>{received}</t:DateTimeReceived><t:IsRead>{read}</t:IsRead><t:InternetMessageId>&lt;{id}@x&gt;</t:InternetMessageId><t:From><t:Mailbox><t:Name>Bo</t:Name><t:EmailAddress>bo@corp.example</t:EmailAddress></t:Mailbox></t:From><t:Flag><t:FlagStatus>Flagged</t:FlagStatus></t:Flag><t:Attachments><t:FileAttachment><t:AttachmentId Id=\"att\"/><t:Name>a.txt</t:Name><t:ContentType>text/plain</t:ContentType><t:Size>3</t:Size></t:FileAttachment></t:Attachments></t:Message></m:Items>"))
}

fn listing<'a>(state: Option<&'a str>, known: &'a [String]) -> ListRequest<'a> {
    ListRequest {
        range: ListRange::After(0),
        sync_state: state,
        known_remote_ids: known,
    }
}

fn message(remote_id: &str) -> MessageRef {
    MessageRef {
        uid: 1,
        remote_id: Some(remote_id.to_string()),
    }
}

#[test]
fn ntlm_signs_in_once_and_sends_each_request_with_one_copy() {
    let fake = server(
        NTLM,
        vec![results(&inbox_folder()), results(&inbox_folder())],
    );
    let mut backend = fake.backend(PASSWORD);

    backend.connect().unwrap();
    backend.connect().unwrap();

    let requests = fake.requests();
    // Probe, negotiate, authenticate, then the signed-in connection.
    assert_eq!(requests.len(), 4);
    assert!(requests[..2].iter().all(|(_, body)| body.is_empty()));
    assert!(requests[2].0.as_deref().unwrap().starts_with("NTLM "));
    assert!(requests[2].1.contains("GetFolder"));
    assert!(requests[3].0.is_none() && requests[3].1.contains("GetFolder"));
}

#[test]
fn basic_is_used_without_ntlm_and_a_wrong_password_is_tried_once() {
    let fake = server("Basic realm=\"x\"", vec![results(&inbox_folder())]);
    fake.backend(PASSWORD).connect().unwrap();
    assert!(fake.requests()[1]
        .0
        .as_deref()
        .unwrap()
        .starts_with("Basic "));

    let fake = server("Basic realm=\"x\"", Vec::new());
    assert!(matches!(
        fake.backend("wrong").connect(),
        Err(AppError::Auth(_))
    ));
    assert_eq!(fake.requests().len(), 2);
}

#[test]
fn a_kerberos_only_server_is_reported_unsupported_and_gets_no_credential() {
    let fake = server("Negotiate", Vec::new());
    let Err(AppError::Auth(reason)) = fake.backend(PASSWORD).connect() else {
        panic!("Kerberos is not supported");
    };
    assert!(reason.contains("Kerberos") && reason.contains("does not support"));
    assert!(fake.requests().iter().all(|(auth, _)| auth.is_none()));
}

#[test]
fn the_channel_binding_uses_the_certificate_signature_hash() {
    let certificate = |oid_last: u8| {
        // SEQUENCE { SEQUENCE {}, SEQUENCE { OID sha*WithRSAEncryption } }
        vec![
            0x30, 0x0f, 0x30, 0x00, 0x30, 0x0b, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d,
            0x01, 0x01, oid_last,
        ]
    };
    let prefix = b"tls-server-end-point:".len();
    assert_eq!(channel_binding(&certificate(0x0b)).len(), prefix + 32);
    assert_eq!(channel_binding(&certificate(0x0c)).len(), prefix + 48);
    assert_eq!(channel_binding(&certificate(0x0d)).len(), prefix + 64);
}

#[test]
fn synchronization_lists_everything_once_and_then_only_changes() {
    let fake = server(NTLM, Vec::new());
    for reply in folders() {
        fake.push(reply);
    }
    fake.push(changes("one", false, &created("b")));
    fake.push(changes("two", true, &created("a")));
    fake.push(results(
        &[
            item("b", "2026-02-01T00:00:00Z", false),
            item("a", "2026-01-01T00:00:00Z", true),
        ]
        .concat(),
    ));
    let mut backend = fake.backend(PASSWORD);

    let paths: Vec<String> = backend
        .list_folders()
        .unwrap()
        .into_iter()
        .map(|folder| folder.raw_path)
        .collect();
    assert_eq!(paths, ["INBOX", "INBOX/A%2FB"]);

    let first = backend.list_messages("INBOX", listing(None, &[])).unwrap();
    assert_eq!(first.sync_state.as_deref(), Some("two"));
    let ids: Vec<_> = first
        .messages
        .iter()
        .map(|m| m.remote_id.clone().unwrap())
        .collect();
    assert_eq!(ids, ["a", "b"], "oldest first");
    assert_eq!(first.messages[0].subject, "S a");
    assert_eq!(first.messages[0].flags, ["Seen", "Flagged"]);
    assert_eq!(first.messages[0].attachments[0].part_id, "att");

    fake.push(changes(
        "three",
        true,
        "<t:ReadFlagChange><t:ItemId Id=\"a\"/><t:IsRead>false</t:IsRead></t:ReadFlagChange><t:Delete><t:ItemId Id=\"b\"/></t:Delete>",
    ));
    fake.push(results(&item("a", "2026-01-01T00:00:00Z", false)));
    let known = vec!["a".to_string(), "b".to_string()];
    let next = backend
        .list_messages("INBOX", listing(Some("two"), &known))
        .unwrap();
    assert_eq!(next.removed, ["b"]);
    assert_eq!(next.messages.len(), 1);
    assert_eq!(next.messages[0].flags, ["Flagged"]);
    assert!(fake.bodies_with("<m:SyncState>two</m:SyncState>").len() == 1);
}

#[test]
fn an_invalid_sync_state_lists_again_and_removes_what_is_gone() {
    let fake = server(NTLM, Vec::new());
    for reply in folders() {
        fake.push(reply);
    }
    fake.push(results(&error("ErrorInvalidSyncStateData")));
    fake.push(changes("new", true, &created("a")));
    fake.push(results(&item("a", "2026-01-01T00:00:00Z", true)));
    let known = vec!["a".to_string(), "stale".to_string()];

    let list = fake
        .backend(PASSWORD)
        .list_messages("INBOX", listing(Some("old"), &known))
        .unwrap();

    assert_eq!(list.sync_state.as_deref(), Some("new"));
    assert_eq!(list.removed, ["stale"]);
    assert_eq!(list.messages.len(), 1);
}

#[test]
fn moves_deletes_and_finds_a_moved_message_again() {
    let fake = server(NTLM, Vec::new());
    for reply in folders() {
        fake.push(reply);
    }
    fake.push(results(&success("")));
    fake.push(results(&success(
        "<m:RootFolder><t:Items><t:Message><t:ItemId Id=\"moved\"/></t:Message></t:Items></m:RootFolder>",
    )));
    fake.push(results(&error("ErrorItemNotFound")));
    let mut backend = fake.backend(PASSWORD);

    backend
        .move_messages("INBOX", &[message("a")], "INBOX/A%2FB")
        .unwrap();
    let found = backend
        .find_by_message_id("INBOX/A%2FB", "<a@x>")
        .unwrap()
        .unwrap();
    assert_eq!(found.remote_id.as_deref(), Some("moved"));
    backend.delete_messages("INBOX", &[message("a")]).unwrap();
    assert_eq!(fake.bodies_with("HardDelete").len(), 1);
}

#[test]
fn a_flag_change_names_the_current_change_key() {
    let fake = server(
        NTLM,
        vec![
            results(&success(
                "<m:Items><t:Message><t:ItemId Id=\"a\" ChangeKey=\"v7\"/></t:Message></m:Items>",
            )),
            results(&success("")),
        ],
    );
    fake.backend(PASSWORD)
        .set_flag("INBOX", &[message("a")], MessageFlag::Seen, true)
        .unwrap();
    let update = fake.bodies_with("<m:UpdateItem");
    assert!(
        update[0].contains("ChangeKey=\"v7\"") && update[0].contains("<t:IsRead>true</t:IsRead>")
    );
}

#[test]
fn an_attachment_is_downloaded() {
    let content = BASE64_STANDARD.encode("abc");
    let fake = server(
        NTLM,
        vec![results(&success(&format!(
            "<m:Attachments><t:FileAttachment><t:Content>{content}</t:Content></t:FileAttachment></m:Attachments>"
        )))],
    );
    assert_eq!(
        fake.backend(PASSWORD)
            .fetch_attachment("INBOX", &message("a"), "att")
            .unwrap(),
        b"abc"
    );
}

#[test]
fn xml_is_bounded_and_entities_are_never_expanded() {
    let doctype =
        "<?xml version=\"1.0\"?><!DOCTYPE r [<!ENTITY x SYSTEM \"file:///etc/passwd\">]><r>&x;</r>";
    assert!(soap::parse(doctype).is_err());
    let crowded = format!("<r>{}</r>", "<a/>".repeat(600_000));
    assert!(soap::parse(&crowded).is_err());
    assert!(soap::text_of(&vec![b' '; soap::MAX_RESPONSE + 1]).is_err());
    assert_eq!(
        soap::text_of(b"<r>a&#x1;b&#9;c&#31;</r>").unwrap(),
        "<r>ab&#9;c</r>"
    );
    assert_eq!(
        soap::escape("<a b=\"'&\">\u{1}"),
        "&lt;a b=&quot;&apos;&amp;&quot;&gt;"
    );
}

#[test]
fn exchange_online_and_old_servers_are_refused() {
    for address in [
        "outlook.office365.com",
        "https://outlook.office.com/EWS/Exchange.asmx",
        "smtp-mail.outlook.com",
    ] {
        let Err(AppError::Validation(reason)) = server_url(address) else {
            panic!("{address} is Exchange Online");
        };
        assert!(reason.contains("Microsoft Graph"), "{reason}");
    }
    assert!(server_url("http://mail.corp.example").is_err());
    assert_eq!(
        server_url("mail.corp.example").unwrap(),
        "https://mail.corp.example/EWS/Exchange.asmx"
    );

    // A custom host name in front of Exchange Online is recognized by its version.
    for (version, expected) in [((15, 20), "Microsoft Graph"), ((15, 0), "2016")] {
        let body = format!(
            "<m:R><m:ResponseMessages>{}</m:ResponseMessages></m:R>",
            inbox_folder()
        );
        let fake = server(NTLM, vec![Reply::Xml(200, soap_of(version, &body))]);
        let Err(AppError::Validation(reason)) = fake.backend(PASSWORD).connect() else {
            panic!("{version:?} must be refused");
        };
        assert!(reason.contains(expected), "{reason}");
    }
}

fn send(fake: &Fake) -> Result<Vec<u8>, AppError> {
    let to = ["bo@corp.example".to_string()];
    let bcc = ["Cy <cy@corp.example>".to_string()];
    fake.backend(PASSWORD).send(&OutgoingMessage {
        use_xoauth2: false,
        from: "ann@corp.example",
        to: &to,
        cc: &[],
        bcc: &bcc,
        subject: "Hi",
        body_text: Some("Hello"),
        body_html: None,
        in_reply_to: None,
        references: None,
        read_receipt_to: None,
        attachments: &[],
        calendar_alternative: None,
    })
}

#[test]
fn a_send_is_made_once_and_names_blind_recipients() {
    let fake = server(NTLM, vec![results(&inbox_folder()), results(&success(""))]);
    send(&fake).unwrap();
    let sent = fake.bodies_with("<m:CreateItem");
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("SendOnly"));
    assert!(sent[0].contains("<t:EmailAddress>cy@corp.example</t:EmailAddress>"));
}

#[test]
fn an_uncertain_send_is_reported_and_never_repeated() {
    let outcomes = [
        Reply::Fail(TransportError::Uncertain("reset".into())),
        results(&error("ErrorInternalServerTransientError")),
        Reply::Xml(
            500,
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><s:Fault><faultcode>s:Server</faultcode></s:Fault></s:Body></s:Envelope>".into(),
        ),
        Reply::Xml(502, String::new()),
        Reply::Xml(200, "not xml".into()),
    ];
    for outcome in outcomes {
        let fake = server(NTLM, vec![results(&inbox_folder()), outcome]);
        assert!(matches!(send(&fake), Err(AppError::DeliveryUncertain(_))));
        assert_eq!(fake.bodies_with("<m:CreateItem").len(), 1);
    }

    let fake = server(
        NTLM,
        vec![
            results(&inbox_folder()),
            results(&error("ErrorQuotaExceeded")),
        ],
    );
    assert!(matches!(send(&fake), Err(AppError::Validation(_))));

    let fake = server(
        NTLM,
        vec![
            results(&inbox_folder()),
            Reply::Fail(TransportError::NotSent("refused".into())),
        ],
    );
    assert!(matches!(send(&fake), Err(AppError::Network(_))));
}

fn discovery(url: Option<&str>) -> DiscoverRequest {
    DiscoverRequest {
        email: "ann@corp.example".into(),
        username: Some(USER.into()),
        password: PASSWORD.into(),
        url: url.map(str::to_string),
        redirects: 0,
    }
}

fn answer(account: &str) -> Reply {
    Reply::Xml(
        200,
        format!("<Autodiscover><Response><Account>{account}</Account></Response></Autodiscover>"),
    )
}

#[test]
fn autodiscover_finds_the_address_and_asks_before_following_a_redirect() {
    let found = answer("<Action>settings</Action><Protocol><Type>EXCH</Type><EwsUrl>https://in.corp.example/EWS/Exchange.asmx</EwsUrl></Protocol><Protocol><Type>EXPR</Type><EwsUrl>https://mail.corp.example/EWS/Exchange.asmx</EwsUrl></Protocol>");
    let fake = server(NTLM, vec![found]);
    assert_eq!(
        discover_for_test(public, |_| Ok(fake.clone()), &discovery(None)).unwrap(),
        Discovery::Found {
            url: "https://mail.corp.example/EWS/Exchange.asmx".into()
        }
    );

    let fake = server(
        NTLM,
        vec![Reply::Redirect(
            "https://auto.other.example/autodiscover/autodiscover.xml".into(),
        )],
    );
    let mut asked = Vec::new();
    let result = discover_for_test(
        public,
        |address| {
            asked.push(address.to_string());
            Ok(fake.clone())
        },
        &discovery(None),
    )
    .unwrap();
    assert!(matches!(result, Discovery::Redirect { url: Some(_), .. }));
    assert_eq!(
        asked,
        ["https://autodiscover.corp.example/autodiscover/autodiscover.xml"]
    );

    let fake = server(
        NTLM,
        vec![answer("<Action>redirectAddr</Action><RedirectAddr>ann@corp.mail.onmicrosoft.com</RedirectAddr>")],
    );
    let refused = discover_for_test(public, |_| Ok(fake.clone()), &discovery(None));
    assert!(
        matches!(refused, Err(AppError::Validation(reason)) if reason.contains("Microsoft Graph"))
    );
}

fn public(_: &str, port: u16) -> Vec<SocketAddr> {
    vec![SocketAddr::from(([93, 184, 216, 34], port))]
}

#[test]
fn a_redirect_into_a_private_network_or_a_fourth_redirect_is_refused() {
    let confirmed = "https://auto.other.example/autodiscover/autodiscover.xml";
    let fake = server(NTLM, Vec::new());
    let refused = discover_for_test(
        |_, port| vec![SocketAddr::from(([10, 0, 0, 5], port))],
        |_| Ok(fake.clone()),
        &discovery(Some(confirmed)),
    );
    assert!(matches!(refused, Err(AppError::Validation(reason)) if reason.contains("private")));
    assert!(fake.requests().is_empty(), "nothing is sent there");

    let fake = server(NTLM, vec![Reply::Redirect(confirmed.into())]);
    let mut request = discovery(Some(confirmed));
    request.redirects = 3;
    let refused = discover_for_test(public, |_| Ok(fake.clone()), &request);
    assert!(matches!(refused, Err(AppError::Validation(reason)) if reason.contains("too many")));
}

#[test]
fn an_oversized_or_unreadable_answer_moves_on_to_the_next_address() {
    let page = Reply::Xml(200, "<!DOCTYPE html><html></html>".into());
    let huge = Reply::Xml(200, " ".repeat(64 * 1024 + 1));
    let fake = server(NTLM, vec![page]);
    fake.push(huge);
    let result = discover_for_test(public, |_| Ok(fake.clone()), &discovery(None)).unwrap();
    assert!(matches!(result, Discovery::Manual { reason } if reason.contains("too large")));
}

#[test]
fn a_replayed_move_and_a_flag_change_skip_messages_that_are_gone() {
    let fake = server(NTLM, Vec::new());
    for reply in folders() {
        fake.push(reply);
    }
    fake.push(results(&error("ErrorItemNotFound")));
    fake.push(results(&error("ErrorItemNotFound")));
    let mut backend = fake.backend(PASSWORD);

    backend
        .move_messages("INBOX", &[message("a")], "INBOX/A%2FB")
        .unwrap();
    backend
        .set_flag("INBOX", &[message("a")], MessageFlag::Seen, true)
        .unwrap();
    assert!(fake.bodies_with("<m:UpdateItem").is_empty());
}

#[test]
fn a_missing_attachment_and_an_oversized_send_are_errors() {
    let fake = server(NTLM, vec![results(&success("<m:Attachments/>"))]);
    assert!(matches!(
        fake.backend(PASSWORD)
            .fetch_attachment("INBOX", &message("a"), "att"),
        Err(AppError::Validation(_))
    ));

    let fake = server(
        NTLM,
        vec![results(&inbox_folder()), Reply::Xml(413, String::new())],
    );
    assert!(matches!(send(&fake), Err(AppError::Validation(reason)) if reason.contains("larger")));
}

#[test]
fn an_exchange_account_is_stored_with_its_service_address() {
    use crate::account::{create_account_with_incoming, IncomingChoice};

    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
    let ews: IncomingChoice = serde_json::from_str(r#"{"protocol":"ews"}"#).unwrap();
    let mut create = |url: &str| {
        let request = serde_json::from_value(serde_json::json!({
            "email": "ann@corp.example", "display_name": "Ann",
            "imap_host": url, "imap_port": 443, "imap_encryption": "Tls",
            "smtp_host": url, "smtp_port": 443, "smtp_encryption": "Tls",
            "username": "CORP\\ann", "password": "pw",
        }))
        .unwrap();
        create_account_with_incoming(&mut conn, &[0; 32], request, ews)
    };

    assert!(create("https://outlook.office365.com/EWS/Exchange.asmx").is_err());
    let account = create("https://mail.corp.example/EWS/Exchange.asmx").unwrap();
    let protocol: String = conn
        .query_row(
            "SELECT protocol FROM accounts WHERE id = ?1",
            [&account.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(protocol, "ews");
}

#[test]
fn only_a_busy_server_counts_as_unreachable() {
    let error = |status| {
        read_response(&EwsResponse {
            status,
            ..EwsResponse::default()
        })
        .unwrap_err()
    };
    for status in [429, 503, 504] {
        assert!(matches!(error(status), AppError::Network(_)), "{status}");
    }
    for status in [400, 500, 502] {
        assert!(matches!(error(status), AppError::Server(_)), "{status}");
    }
}

#[test]
fn fetch_body_uses_fast_body_fields_without_mime_content_and_preserves_mdn() {
    let fake = server(
        "Basic",
        vec![results(&success(
            "<m:Items><t:Message>\
                <t:ItemClass>IPM.Note</t:ItemClass>\
                <t:Body BodyType=\"HTML\">&lt;p&gt;Quarterly update&lt;/p&gt;</t:Body>\
                <t:TextBody>Quarterly update</t:TextBody>\
                <t:InternetMessageHeaders>\
                    <t:InternetMessageHeader HeaderName=\"Disposition-Notification-To\">boss@corp.example</t:InternetMessageHeader>\
                </t:InternetMessageHeaders>\
                <t:Attachments>\
                    <t:FileAttachment><t:AttachmentId Id=\"att-1\"/><t:Name>deck.pdf</t:Name><t:Size>26214400</t:Size></t:FileAttachment>\
                </t:Attachments>\
            </t:Message></m:Items>",
        ))],
    );
    let mut backend = fake.backend(PASSWORD);
    let msg = MessageRef {
        uid: 42,
        remote_id: Some("item-25mb".into()),
        message_id: None,
    };

    let fetched = backend.fetch_body("INBOX", &msg).unwrap().unwrap();
    assert_eq!(
        fetched.body_html.as_deref(),
        Some("<p>Quarterly update</p>")
    );
    assert_eq!(fetched.body_text.as_deref(), Some("Quarterly update"));
    assert_eq!(fetched.mdn_requested.as_deref(), Some("boss@corp.example"));

    let get_items = fake.bodies_with("<m:GetItem>");
    assert_eq!(get_items.len(), 1, "fast path must complete in 1 GetItem");
    assert!(
        !get_items[0].contains("<t:IncludeMimeContent>true</t:IncludeMimeContent>"),
        "fast path must not request IncludeMimeContent"
    );
    assert!(get_items[0].contains("<t:BodyType>Best</t:BodyType>"));
    assert!(get_items[0].contains("FieldURI=\"item:Body\""));
}

#[test]
fn fetch_body_falls_back_to_mime_for_smime_empty_body_and_invalid_property() {
    let raw_mime = b"From: a@corp.example\r\nSubject: Fallback\r\nDisposition-Notification-To: mdn@corp.example\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nRecovered via MIME\r\n";
    let mime_b64 = BASE64_STANDARD.encode(raw_mime);
    let mime_reply = || {
        results(&success(&format!(
            "<m:Items><t:Message><t:MimeContent CharacterSet=\"UTF-8\">{mime_b64}</t:MimeContent></t:Message></m:Items>"
        )))
    };

    // 1. S/MIME item triggers fallback.
    let smime_fake = server(
        "Basic",
        vec![
            results(&success(
                "<m:Items><t:Message><t:ItemClass>IPM.Note.SMIME.MultipartSigned</t:ItemClass><t:Body BodyType=\"Text\">partial</t:Body></t:Message></m:Items>",
            )),
            mime_reply(),
        ],
    );
    let msg = MessageRef {
        uid: 1,
        remote_id: Some("smime-1".into()),
        message_id: None,
    };
    let fetched = smime_fake
        .backend(PASSWORD)
        .fetch_body("INBOX", &msg)
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched.body_text.as_deref().map(str::trim),
        Some("Recovered via MIME")
    );
    assert_eq!(fetched.mdn_requested.as_deref(), Some("mdn@corp.example"));
    let reqs = smime_fake.bodies_with("<m:GetItem>");
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].contains("<t:IncludeMimeContent>true</t:IncludeMimeContent>"));

    // 2. Empty Body/UniqueBody triggers fallback.
    let empty_fake = server(
        "Basic",
        vec![
            results(&success(
                "<m:Items><t:Message><t:ItemClass>IPM.Note</t:ItemClass><t:Body BodyType=\"HTML\"></t:Body></t:Message></m:Items>",
            )),
            mime_reply(),
        ],
    );
    let fetched = empty_fake
        .backend(PASSWORD)
        .fetch_body("INBOX", &msg)
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched.body_text.as_deref().map(str::trim),
        Some("Recovered via MIME")
    );
    assert_eq!(empty_fake.bodies_with("<m:GetItem>").len(), 2);

    // 3. ErrorInvalidPropertyRequest (older Exchange schema) triggers fallback.
    let legacy_fake = server(
        "Basic",
        vec![
            results(
                "<m:M ResponseClass=\"Error\"><m:ResponseCode>ErrorInvalidPropertyRequest</m:ResponseCode></m:M>",
            ),
            mime_reply(),
        ],
    );
    let fetched = legacy_fake
        .backend(PASSWORD)
        .fetch_body("INBOX", &msg)
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched.body_text.as_deref().map(str::trim),
        Some("Recovered via MIME")
    );
    assert_eq!(legacy_fake.bodies_with("<m:GetItem>").len(), 2);
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_ews_fetch_body_fast_vs_mime() {
    use std::time::Instant;

    let html = format!("<p>{}</p>", "Hello world ".repeat(400));
    let fast_xml = format!(
        "<m:Items><t:Message><t:ItemClass>IPM.Note</t:ItemClass><t:Body BodyType=\"HTML\">{}</t:Body><t:TextBody>Hello world</t:TextBody></t:Message></m:Items>",
        soap::escape(&html)
    );
    let fast_reply = results(&success(&fast_xml));

    // Build a realistic 5 MiB attachment inside MIME (double-base64 in MimeContent).
    let attachment = vec![0x5Au8; 5 * 1024 * 1024];
    let att_b64 = BASE64_STANDARD.encode(&attachment);
    let raw_mime = format!(
        "From: a@corp.example\r\nSubject: Big\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}\r\n--b\r\nContent-Type: application/pdf; name=big.pdf\r\nContent-Transfer-Encoding: base64\r\n\r\n{att_b64}\r\n--b--\r\n"
    );
    let mime_b64 = BASE64_STANDARD.encode(raw_mime.as_bytes());
    let mime_bytes = mime_b64.len();
    let fast_bytes = fast_xml.len();
    let mime_reply = results(&success(&format!(
        "<m:Items><t:Message><t:MimeContent CharacterSet=\"UTF-8\">{mime_b64}</t:MimeContent></t:Message></m:Items>"
    )));

    let msg = MessageRef {
        uid: 1,
        remote_id: Some("bench-1".into()),
        message_id: None,
    };

    let fast_fake = server("Basic", vec![fast_reply]);
    let t_fast = Instant::now();
    let _ = fast_fake
        .backend(PASSWORD)
        .fetch_body("INBOX", &msg)
        .unwrap()
        .unwrap();
    let fast_ms = t_fast.elapsed().as_secs_f64() * 1_000.0;

    let mime_fake = server(
        "Basic",
        vec![
            results(&success(
                "<m:Items><t:Message><t:ItemClass>IPM.Note.SMIME</t:ItemClass></t:Message></m:Items>",
            )),
            mime_reply,
        ],
    );
    let t_mime = Instant::now();
    let _ = mime_fake
        .backend(PASSWORD)
        .fetch_body("INBOX", &msg)
        .unwrap()
        .unwrap();
    let mime_ms = t_mime.elapsed().as_secs_f64() * 1_000.0;

    println!(
        "10WH_BENCH ews_fetch_body fast_ms={fast_ms:.3} mime_ms={mime_ms:.3} fast_bytes={fast_bytes} mime_bytes={mime_bytes}"
    );
}
