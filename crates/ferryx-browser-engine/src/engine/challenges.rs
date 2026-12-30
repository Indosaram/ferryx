//! Page load challenges: CEF asks, Ferryx decides.
//!
//! An untrusted server certificate and an HTTP or proxy login stop the load. Each one is held
//! here and reported to Ferryx as [`Event::Challenge`]; [`Command::AnswerChallenge`] settles
//! it. A challenge from a window that is not a Ferryx tab is cancelled, so the load stops as if
//! nobody answered; nothing is ever accepted without Ferryx's answer.
//!
//! CEF calls `get_auth_credentials` on its IO thread and `on_certificate_error` on the UI
//! thread. The tab table lives on the UI thread, so a login hops there in [`HoldLogin`] first.
//!
//! [`Command::AnswerChallenge`]: ferryx_browser_engine_protocol::Command::AnswerChallenge

use cef::*;
use ferryx_browser_engine_protocol::{ChallengeAnswer, ChallengeKind, Event};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// A held CEF callback. `settle` runs once, with Ferryx's answer or `None` to cancel.
trait Held {
    fn settle(&self, answer: Option<ChallengeAnswer>);
}

/// A login: credentials go on, anything else cancels it.
impl Held for AuthCallback {
    fn settle(&self, answer: Option<ChallengeAnswer>) {
        match answer {
            Some(ChallengeAnswer::Credentials { user, password }) => {
                self.cont(
                    Some(&CefString::from(user.as_str())),
                    Some(&CefString::from(password.as_str())),
                );
            }
            _ => self.cancel(),
        }
    }
}

/// An untrusted certificate: proceed goes on, anything else cancels it.
impl Held for Callback {
    fn settle(&self, answer: Option<ChallengeAnswer>) {
        match answer {
            Some(ChallengeAnswer::Proceed) => self.cont(),
            _ => self.cancel(),
        }
    }
}

struct Pending {
    tab: String,
    held: Box<dyn Held>,
}

thread_local! {
    static PENDING: RefCell<HashMap<u64, Pending>> = RefCell::new(HashMap::new());
    static NEXT_REQUEST: Cell<u64> = const { Cell::new(1) };
}

/// How many main-frame loads each browser (by CEF browser id) has started. A login reads it on
/// the IO thread when CEF asks and again on the UI thread when it is held, so it is shared.
static LOAD_GENERATION: LazyLock<Mutex<HashMap<i32, u64>>> = LazyLock::new(Default::default);

fn load_generation(browser: &Browser) -> u64 {
    let generations = LOAD_GENERATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    generations
        .get(&browser.identifier())
        .copied()
        .unwrap_or_default()
}

/// A login asked for during load `started` belongs to the page now showing only while no other
/// main-frame load started since (`now`). Otherwise its page is gone: the load-start cancel
/// already ran, so holding it would leave a prompt nobody can answer.
fn login_still_current(started: u64, now: u64) -> bool {
    started == now
}

/// A login from a proxy or from the server itself.
fn login_kind(is_proxy: ::std::os::raw::c_int) -> ChallengeKind {
    if is_proxy != 0 {
        ChallengeKind::Proxy
    } else {
        ChallengeKind::Credentials
    }
}

/// Chromium's name for a net error, `ERR_CERT_AUTHORITY_INVALID` and the like.
fn error_name(code: Errorcode) -> String {
    format!("{:?}", code.as_ref())
}

/// `host:port`, without the port when it is the default for the page's scheme. A proxy always
/// shows its port.
fn host_label(host: &str, port: i32, proxy: bool, origin: &str) -> String {
    let default_port = match origin.split_once("://").map(|(scheme, _)| scheme) {
        Some("https") if !proxy => Some(443),
        Some("http") if !proxy => Some(80),
        _ => None,
    };
    if port <= 0 || Some(port) == default_port {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

/// The `host[:port]` of a URL, without any user info.
fn url_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .to_string()
}

fn tab_of(browser: &mut Browser) -> Option<String> {
    match super::key_of(browser) {
        Some(super::Key::Tab(tab)) => Some(tab),
        _ => None,
    }
}

/// Holds `held` for `tab` under a new request id.
fn register(tab: String, held: Box<dyn Held>) -> u64 {
    let request = NEXT_REQUEST.get();
    NEXT_REQUEST.set(request + 1);
    PENDING.with_borrow_mut(|pending| pending.insert(request, Pending { tab, held }));
    request
}

fn hold(
    tab: String,
    held: Box<dyn Held>,
    kind: ChallengeKind,
    host: String,
    realm: Option<String>,
    detail: Option<String>,
) {
    let request = register(tab.clone(), held);
    super::emit(Event::Challenge {
        tab,
        request,
        kind,
        host,
        realm,
        detail,
    });
}

/// Applies Ferryx's answer; an unknown request (already closed) is ignored. An answer that does
/// not fit the challenge (credentials for a certificate, proceed for a login) cancels it.
pub fn answer(request: u64, answer: ChallengeAnswer) {
    // Out of the table before it settles, so nothing can settle it again.
    if let Some(pending) = PENDING.with_borrow_mut(|pending| pending.remove(&request)) {
        pending.held.settle(Some(answer));
    }
}

/// Cancels the tab's challenges and returns their request ids.
fn cancel_tab(tab: &str) -> Vec<u64> {
    let dropped: Vec<(u64, Pending)> = PENDING.with_borrow_mut(|pending| {
        let ids: Vec<u64> = pending
            .iter()
            .filter(|(_, held)| held.tab == tab)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| pending.remove(&id).map(|held| (id, held)))
            .collect()
    });
    dropped
        .into_iter()
        .map(|(request, pending)| {
            pending.held.settle(None);
            request
        })
        .collect()
}

/// The tab's browser closed, or its page was left: its challenges are cancelled and their
/// prompts go.
pub fn forget_tab(tab: &str) {
    for request in cancel_tab(tab) {
        super::emit(Event::ChallengeClosed {
            tab: tab.to_string(),
            request,
        });
    }
}

/// A navigation started in the tab's main frame (Ferryx's, or the omnibox, a redirect, page
/// script): a challenge of the page it leaves can no longer be answered.
pub fn on_load_start(browser: &mut Browser, frame: &Frame) {
    if frame.is_main() == 0 {
        return;
    }
    *LOAD_GENERATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(browser.identifier())
        .or_default() += 1;
    if let Some(tab) = tab_of(browser) {
        forget_tab(&tab);
    }
}

/// Drops a closed browser's load count so the table does not grow for the engine's lifetime.
pub fn forget_browser(browser: &Browser) {
    LOAD_GENERATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&browser.identifier());
}

// A login CEF asked for on its IO thread, carried to the UI thread where the tabs are.
wrap_task! {
    struct HoldLogin {
        browser: Browser,
        callback: AuthCallback,
        kind: ChallengeKind,
        host: String,
        realm: Option<String>,
        generation: u64,
    }

    impl Task {
        fn execute(&self) {
            let mut browser = self.browser.clone();
            // The page that asked is gone: refused without a prompt.
            if !login_still_current(self.generation, load_generation(&browser)) {
                self.callback.cancel();
                return;
            }
            match tab_of(&mut browser) {
                Some(tab) => hold(
                    tab,
                    Box::new(self.callback.clone()),
                    self.kind,
                    self.host.clone(),
                    self.realm.clone(),
                    None,
                ),
                // Not a Ferryx tab: the login is refused, as if nobody answered.
                None => self.callback.cancel(),
            }
        }
    }
}

wrap_request_handler! {
    pub struct EngineRequestHandler;

    impl RequestHandler {
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _user_gesture: ::std::os::raw::c_int,
            _is_redirect: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            if let Some(request) = request {
                let url = CefString::from(&request.url()).to_string();
                if super::is_blocked_chrome_profile_url(&url) {
                    return 1;
                }
            }
            0
        }

        fn auth_credentials(
            &self,
            browser: Option<&mut Browser>,
            origin_url: Option<&CefString>,
            is_proxy: ::std::os::raw::c_int,
            host: Option<&CefString>,
            port: ::std::os::raw::c_int,
            realm: Option<&CefString>,
            _scheme: Option<&CefString>,
            callback: Option<&mut AuthCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(browser), Some(callback)) = (browser.cloned(), callback.cloned()) else { return 0 };
            let origin = origin_url.map(CefString::to_string).unwrap_or_default();
            let host = host.map(CefString::to_string).unwrap_or_default();
            let realm = realm.map(CefString::to_string).filter(|realm| !realm.is_empty());
            let kind = login_kind(is_proxy);
            let host = host_label(&host, port, kind == ChallengeKind::Proxy, &origin);
            let held = callback.clone();
            let generation = load_generation(&browser);
            let mut task = HoldLogin::new(browser, callback, kind, host, realm, generation);
            // Not posted (CEF is shutting down): the task never runs, so the login is refused here.
            if post_task(ThreadId::UI, Some(&mut task)) == 0 {
                held.cancel();
            }
            1
        }

        fn on_certificate_error(
            &self,
            browser: Option<&mut Browser>,
            cert_error: Errorcode,
            request_url: Option<&CefString>,
            ssl_info: Option<&mut Sslinfo>,
            callback: Option<&mut Callback>,
        ) -> ::std::os::raw::c_int {
            let Some(callback) = callback.cloned() else { return 0 };
            // Not a Ferryx tab: Chromium's default, which cancels the load.
            let Some(tab) = browser.and_then(tab_of) else { return 0 };
            let url = request_url.map(CefString::to_string).unwrap_or_default();
            let subject = ssl_info
                .and_then(|info| info.x509_certificate())
                .and_then(|certificate| certificate.subject())
                .map(|subject| CefString::from(&subject.display_name()).to_string())
                .filter(|subject| !subject.is_empty());
            let name = error_name(cert_error);
            let detail = match subject {
                Some(subject) => format!("{name}; {subject}"),
                None => name,
            };
            hold(tab, Box::new(callback), ChallengeKind::Certificate, url_host(&url), None, Some(detail));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    /// Records how a held callback was settled, in place of a CEF callback.
    struct FakeHeld(Rc<RefCell<Vec<Option<ChallengeAnswer>>>>);

    impl Held for FakeHeld {
        fn settle(&self, answer: Option<ChallengeAnswer>) {
            self.0.borrow_mut().push(answer);
        }
    }

    fn fake_hold(tab: &str) -> (u64, Rc<RefCell<Vec<Option<ChallengeAnswer>>>>) {
        let settled = Rc::new(RefCell::new(Vec::new()));
        (
            register(tab.to_string(), Box::new(FakeHeld(Rc::clone(&settled)))),
            settled,
        )
    }

    #[test]
    fn a_login_is_held_only_while_its_page_still_shows() {
        assert!(login_still_current(0, 0));
        assert!(login_still_current(3, 3));
        // A main-frame load started between CEF's request and the hold on the UI thread.
        assert!(!login_still_current(3, 4));
        assert!(!login_still_current(0, 1));
    }

    #[test]
    fn an_answer_settles_its_callback_once() {
        let (request, settled) = fake_hold("answer-tab");
        answer(request, ChallengeAnswer::Proceed);
        answer(request, ChallengeAnswer::Cancel);
        assert!(cancel_tab("answer-tab").is_empty());
        assert_eq!(*settled.borrow(), vec![Some(ChallengeAnswer::Proceed)]);
    }

    #[test]
    fn forgetting_a_tab_cancels_its_callbacks_once() {
        let (first, first_settled) = fake_hold("forget-tab");
        let (second, second_settled) = fake_hold("forget-tab");
        let (other, other_settled) = fake_hold("forget-other-tab");
        let mut cancelled = cancel_tab("forget-tab");
        cancelled.sort();
        assert_eq!(cancelled, vec![first, second]);
        assert!(cancel_tab("forget-tab").is_empty());
        answer(first, ChallengeAnswer::Proceed);
        assert_eq!(*first_settled.borrow(), vec![None]);
        assert_eq!(*second_settled.borrow(), vec![None]);
        // Another tab's challenge is still held.
        assert!(other_settled.borrow().is_empty());
        let creds = ChallengeAnswer::Credentials {
            user: "u".into(),
            password: "p".into(),
        };
        answer(other, creds.clone());
        assert_eq!(*other_settled.borrow(), vec![Some(creds)]);
    }

    #[test]
    fn certificate_errors_carry_chromium_names() {
        assert_eq!(
            error_name(Errorcode::CERT_AUTHORITY_INVALID),
            "ERR_CERT_AUTHORITY_INVALID"
        );
        assert_eq!(
            error_name(Errorcode::CERT_DATE_INVALID),
            "ERR_CERT_DATE_INVALID"
        );
        assert_eq!(
            error_name(Errorcode::CERT_COMMON_NAME_INVALID),
            "ERR_CERT_COMMON_NAME_INVALID"
        );
        assert_eq!(error_name(Errorcode::CERT_REVOKED), "ERR_CERT_REVOKED");
    }

    #[test]
    fn a_proxy_login_is_its_own_kind_and_shows_its_port() {
        assert_eq!(login_kind(1), ChallengeKind::Proxy);
        assert_eq!(login_kind(0), ChallengeKind::Credentials);
        assert_eq!(
            host_label("proxy.corp", 443, true, "https://a.test/"),
            "proxy.corp:443"
        );
        assert_eq!(
            host_label("a.test", 443, false, "https://a.test/"),
            "a.test"
        );
        assert_eq!(
            host_label("a.test", 8080, false, "http://a.test:8080/"),
            "a.test:8080"
        );
        assert_eq!(host_label("a.test", 0, false, ""), "a.test");
    }

    #[test]
    fn a_certificate_host_comes_from_the_url_without_user_info() {
        assert_eq!(
            url_host("https://me:pw@self-signed.badssl.com:8443/x?y#z"),
            "self-signed.badssl.com:8443"
        );
        assert_eq!(url_host("https://a.test"), "a.test");
    }
}
