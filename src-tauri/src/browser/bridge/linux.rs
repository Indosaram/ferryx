//! Linux trusted bridge (design 3.2): a WebKitGTK script world plus a world-scoped message
//! handler, and the native GTK key source for app-chrome shortcuts (design 3.0, 4.2).
//!
//! Install order follows wry (connect the signal, then register the handler) and adds the
//! broker only once the handler exists, so a document never sees a broker without its channel.
//! The handler name exists only in the "ferryx-bridge" world, and the broker is injected in the
//! top frame only (design 3.2 step 4). That page script and subframes cannot reach the handler
//! is the documented WebKitGTK contract, UNVERIFIED by probe here (design 5.2 L2).

use super::keys::{chord_to_action, Chord, KeyId, KeyPlatform};
use super::{Attestation, BridgeInstallCtx, TrustedBridgeKind, TRUSTED_BROKER_SCRIPT};
use crate::browser::load_error::{
    challenge_host, challenge_id, map_webkitgtk_error, BrowserChallengeClosed, LoadErrorCode,
    BROWSER_CHALLENGE_CLOSED_EVENT,
};
use crate::browser::manager::BrowserManager;
use crate::browser::model::{
    BrowserChallenge, BrowserChallengeAnswer, BrowserChallengeKind, BROWSER_CHALLENGE_EVENT,
};
use crate::browser::security::BrowserError;
use gtk::gdk;
use gtk::glib;

/// Isolated script world shared with the other engines.
pub(crate) const WORLD_NAME: &str = "ferryx-bridge";
/// World-scoped message handler the broker posts to (webkit.messageHandlers.ferryxTrusted).
pub(crate) const HANDLER_NAME: &str = "ferryxTrusted";
const EVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The native steps of an install, so the sequencing is testable without a display.
trait WorldInstallApi {
    type Handler;
    /// Connects the script-message-received signal for [`HANDLER_NAME`].
    fn connect_message_handler(&self) -> Self::Handler;
    /// Registers [`HANDLER_NAME`] in [`WORLD_NAME`]; false when WebKit refuses.
    fn register_in_world(&self) -> bool;
    /// Adds [`TRUSTED_BROKER_SCRIPT`] to [`WORLD_NAME`], top frame, document start.
    fn add_broker_script(&self);
    /// Undoes [`Self::connect_message_handler`].
    fn disconnect(&self, handler: Self::Handler);
}

/// Connect, then register, then inject. A refused registration leaves nothing installed.
fn install_world<A: WorldInstallApi>(api: &A) -> TrustedBridgeKind {
    let handler = api.connect_message_handler();
    if !api.register_in_world() {
        api.disconnect(handler);
        return TrustedBridgeKind::Unavailable;
    }
    api.add_broker_script();
    TrustedBridgeKind::Isolated
}

struct GtkWorldApi<'a> {
    ucm: &'a webkit2gtk::UserContentManager,
    ctx: &'a BridgeInstallCtx,
}

impl WorldInstallApi for GtkWorldApi<'_> {
    type Handler = glib::SignalHandlerId;

    fn connect_message_handler(&self) -> Self::Handler {
        use javascriptcore::ValueExt;
        use webkit2gtk::UserContentManagerExt;

        let browser_id = self.ctx.browser_id.clone();
        let sink = std::sync::Arc::clone(&self.ctx.sink);
        self.ucm
            .connect_script_message_received(Some(HANDLER_NAME), move |_, message| {
                // The broker posts JSON.stringify(envelope), so anything else is not ours.
                match message.js_value() {
                    Some(value) if value.is_string() => sink(
                        &browser_id,
                        value.to_str().as_str(),
                        Attestation::IsolatedWorld,
                    ),
                    _ => tracing::warn!(
                        browser_id = %browser_id,
                        "ignored a trusted bridge message that is not a string"
                    ),
                }
            })
    }

    fn register_in_world(&self) -> bool {
        use webkit2gtk::UserContentManagerExt;
        self.ucm
            .register_script_message_handler_in_world(HANDLER_NAME, WORLD_NAME)
    }

    fn add_broker_script(&self) {
        use webkit2gtk::UserContentManagerExt;
        let script = webkit2gtk::UserScript::for_world(
            TRUSTED_BROKER_SCRIPT,
            webkit2gtk::UserContentInjectedFrames::TopFrame,
            webkit2gtk::UserScriptInjectionTime::Start,
            WORLD_NAME,
            &[],
            &[],
        );
        self.ucm.add_script(&script);
    }

    fn disconnect(&self, handler: Self::Handler) {
        use glib::ObjectExt;
        self.ucm.disconnect(handler);
    }
}

pub(crate) fn install<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    ctx: &BridgeInstallCtx,
) -> TrustedBridgeKind {
    use tauri::Manager;

    let outcome = std::sync::Arc::new(std::sync::Mutex::new(None::<TrustedBridgeKind>));
    let slot = std::sync::Arc::clone(&outcome);
    let app = webview.app_handle().clone();
    let window_label = webview.window().label().to_string();
    let ctx = ctx.clone();
    // `install` runs on the main thread, where tauri-runtime-wry runs this closure inline
    // (send_user_message). If it were ever deferred, the slot stays empty and the tab keeps
    // the conservative Unavailable kind.
    let dispatched = webview.with_webview(move |platform_webview| {
        use webkit2gtk::WebViewExt;

        let guest = platform_webview.inner();
        install_navigation_observers(&guest, &app, &ctx);
        install_focus_source(&guest, &app, &ctx, &window_label);
        install_key_source(&guest, app, ctx.browser_id.clone());
        let kind = match guest.user_content_manager() {
            Some(ucm) => install_world(&GtkWorldApi { ucm: &ucm, ctx: &ctx }),
            None => {
                tracing::warn!(browser_id = %ctx.browser_id, "guest webview has no user content manager");
                TrustedBridgeKind::Unavailable
            }
        };
        if let Ok(mut slot) = slot.lock() {
            *slot = Some(kind);
        }
    });
    if let Err(error) = dispatched {
        tracing::warn!(%error, "could not reach the guest webview to install the trusted bridge");
        return TrustedBridgeKind::Unavailable;
    }
    let kind = outcome.lock().ok().and_then(|slot| *slot);
    kind.unwrap_or_else(|| {
        tracing::warn!(
            "trusted bridge install did not run synchronously; treating the tab as Unavailable"
        );
        TrustedBridgeKind::Unavailable
    })
}

/// Adds `script` to the page world of the top frame at document start. WebKitGTK runs a user
/// content manager's scripts in the order they were added. `done` hears the outcome from inside
/// the webview callback.
pub(crate) fn add_page_document_start_script<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    script: String,
    done: super::DocumentStartDone,
) -> Result<(), BrowserError> {
    webview
        .with_webview(move |platform_webview| {
            use webkit2gtk::{UserContentManagerExt, WebViewExt};
            let Some(ucm) = platform_webview.inner().user_content_manager() else {
                done(Err(BrowserError::AutomationFailed(
                    "the guest webview has no user content manager".into(),
                )));
                return;
            };
            ucm.add_script(&webkit2gtk::UserScript::new(
                &script,
                webkit2gtk::UserContentInjectedFrames::TopFrame,
                webkit2gtk::UserScriptInjectionTime::Start,
                &[],
                &[],
            ));
            done(Ok(()));
        })
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))
}

pub(crate) async fn eval_in_world<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    script: String,
) -> Result<String, BrowserError> {
    let (sender, receiver) = tokio::sync::oneshot::channel::<Result<String, String>>();
    webview
        .with_webview(move |platform_webview| {
            use javascriptcore::ValueExt;
            use webkit2gtk::WebViewExt;

            platform_webview.inner().evaluate_javascript(
                &script,
                Some(WORLD_NAME),
                None,
                None::<&webkit2gtk::gio::Cancellable>,
                move |result| {
                    // Same shape as the page-world eval (wry's to_json), so callers such as
                    // picker::unwrap_eval_json read both alike.
                    let outcome = result
                        .map(|value| {
                            value
                                .to_json(0)
                                .map(|json| json.to_string())
                                .unwrap_or_default()
                        })
                        .map_err(|error| error.to_string());
                    let _ = sender.send(outcome);
                },
            );
        })
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
    tokio::time::timeout(EVAL_TIMEOUT, receiver)
        .await
        .map_err(|_| BrowserError::AutomationFailed("isolated world evaluation timed out".into()))?
        .map_err(|_| {
            BrowserError::AutomationFailed("isolated world evaluation was cancelled".into())
        })?
        .map_err(BrowserError::AutomationFailed)
}

/// GDK keyval to the physical key a chord names. Shifted US symbols map back to their key so
/// Ctrl+Shift+= / Ctrl+Shift+[ / Shift+Tab match the table the same way macOS keyCodes do.
pub(crate) fn gdk_key_id(keyval: u32) -> KeyId {
    use gdk::keys::constants as k;
    let key = gdk::keys::Key::from(keyval);
    match keyval {
        0x61..=0x7a => return KeyId::Letter(char::from(keyval as u8)),
        0x41..=0x5a => return KeyId::Letter(char::from(keyval as u8).to_ascii_lowercase()),
        0x30..=0x39 => return KeyId::Digit((keyval - 0x30) as u8),
        _ => {}
    }
    if key == k::comma {
        KeyId::Comma
    } else if key == k::equal || key == k::plus {
        KeyId::Equal
    } else if key == k::minus || key == k::underscore {
        KeyId::Minus
    } else if key == k::bracketleft || key == k::braceleft {
        KeyId::BracketLeft
    } else if key == k::bracketright || key == k::braceright {
        KeyId::BracketRight
    } else if key == k::Tab || key == k::ISO_Left_Tab || key == k::KP_Tab {
        KeyId::Tab
    } else if key == k::Page_Up || key == k::KP_Page_Up {
        KeyId::PageUp
    } else if key == k::Page_Down || key == k::KP_Page_Down {
        KeyId::PageDown
    } else {
        KeyId::Other
    }
}

/// GDK keyval + modifier state to a [`Chord`]. Meta is the Super/Hyper key (MOD4). GDK's
/// virtual META_MASK is deliberately ignored: X keymaps often alias it to Alt (MOD1), which
/// would turn every Alt chord into Alt+Meta (UNVERIFIED per keymap; Wayland and X11 differ).
pub(crate) fn gdk_chord(keyval: u32, state: gdk::ModifierType) -> Chord {
    use gdk::ModifierType as M;
    Chord {
        key: gdk_key_id(keyval),
        ctrl: state.contains(M::CONTROL_MASK),
        meta: state.intersects(M::SUPER_MASK | M::HYPER_MASK | M::MOD4_MASK),
        alt: state.contains(M::MOD1_MASK),
        shift: state.contains(M::SHIFT_MASK),
    }
}

/// The action a native key press on a guest maps to, or None. Pure, so it is testable.
pub(crate) fn guest_key_action(keyval: u32, state: gdk::ModifierType) -> Option<&'static str> {
    chord_to_action(gdk_chord(keyval, state), KeyPlatform::Linux)
}

fn layout_shortcut_keyval(base: u32, shifted: Option<u32>) -> u32 {
    // AZERTY puts digits on the shifted level of the same top-row keys.
    shifted
        .filter(|keyval| matches!(gdk_key_id(*keyval), KeyId::Digit(_)))
        .unwrap_or(base)
}

/// Resolve the first layout group, including its shifted top-row digits.
fn base_layout_keyval(event: &gdk::EventKey) -> Option<u32> {
    let display = gdk::Display::default()?;
    let keymap = gdk::Keymap::for_display(&display)?;
    let hardware_keycode = u32::from(event.hardware_keycode());
    let (base, ..) =
        keymap.translate_keyboard_state(hardware_keycode, gdk::ModifierType::empty(), 0)?;
    let shifted = keymap
        .translate_keyboard_state(hardware_keycode, gdk::ModifierType::SHIFT_MASK, 0)
        .map(|(keyval, ..)| keyval);
    Some(layout_shortcut_keyval(base, shifted))
}

/// Native key source (design 3.0): GTK key-press-event on the guest WebView. Page script cannot
/// synthesize these. A matched chord emits browser_shortcut_requested exactly like the macOS
/// key monitor and stops the event; everything else goes on to WebKit.
/// A WebKitGTK request held open until the user answers it. GObjects stay on the main thread;
/// only the challenge id and the answer cross threads.
enum PendingRequest {
    Certificate {
        guest: webkit2gtk::WebView,
        certificate: webkit2gtk::gio::TlsCertificate,
        host: String,
        uri: String,
    },
    Credentials {
        request: webkit2gtk::AuthenticationRequest,
    },
}

thread_local! {
    /// Requests waiting for the user, by challenge id. Main thread only.
    static PENDING_REQUESTS: std::cell::RefCell<std::collections::HashMap<String, PendingRequest>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Completes challenge `id` with the user's answer. Main thread.
fn finish_challenge(id: &str, answer: BrowserChallengeAnswer) {
    use glib::translate::ToGlibPtr;
    use webkit2gtk::{AuthenticationRequestExt, WebContextExt, WebViewExt};

    let Some(pending) = PENDING_REQUESTS.with_borrow_mut(|pending| pending.remove(id)) else {
        return;
    };
    match (pending, answer) {
        (
            PendingRequest::Certificate {
                guest,
                certificate,
                host,
                uri,
            },
            BrowserChallengeAnswer::Proceed,
        ) => {
            // Allowed for this certificate and host, for the web context's lifetime (memory only).
            match guest.context() {
                Some(context) => {
                    context.allow_tls_certificate_for_host(&certificate, &host);
                    guest.load_uri(&uri);
                }
                None => {
                    tracing::warn!(%host, "the guest has no web context; the certificate stays refused")
                }
            }
        }
        // The load already failed; the error panel stays.
        (PendingRequest::Certificate { .. }, _) => {}
        (
            PendingRequest::Credentials { request },
            BrowserChallengeAnswer::Credentials { username, password },
        ) => {
            let credential = webkit2gtk::Credential::new(
                &username,
                &password,
                webkit2gtk::CredentialPersistence::ForSession,
            );
            // SAFETY: both pointers are live for the call; WebKit copies the credential.
            unsafe {
                webkit2gtk::ffi::webkit_authentication_request_authenticate(
                    ToGlibPtr::<*mut webkit2gtk::ffi::WebKitAuthenticationRequest>::to_glib_none(
                        &request,
                    )
                    .0,
                    ToGlibPtr::<*const webkit2gtk::ffi::WebKitCredential>::to_glib_none(&credential)
                        .0 as *mut _,
                );
            }
        }
        (PendingRequest::Credentials { request }, _) => request.cancel(),
    }
}

/// Holds `pending`, asks the pane, and completes the request with the answer (or a cancel
/// after the challenge timeout) back on the main thread.
fn ask_user<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    manager: &std::sync::Arc<BrowserManager>,
    ask: BrowserChallenge,
    pending: PendingRequest,
) {
    use tauri::Emitter;

    let id = ask.challenge_id.clone();
    PENDING_REQUESTS.with_borrow_mut(|requests| requests.insert(id.clone(), pending));
    manager.mark_load_answered(&ask.browser_id);
    let runner = app.clone();
    let closed = BrowserChallengeClosed {
        browser_id: ask.browser_id.clone(),
        challenge_id: id.clone(),
    };
    manager.wait_for_challenge_answer(&ask, move |answer| {
        let _ = runner.emit(BROWSER_CHALLENGE_CLOSED_EVENT, &closed);
        if let Err(error) = runner.run_on_main_thread(move || finish_challenge(&id, answer)) {
            tracing::warn!(%error, "could not answer a browser challenge on the main thread");
        }
    });
    if let Err(error) = app.emit(BROWSER_CHALLENGE_EVENT, &ask) {
        tracing::warn!(%error, "could not show a browser challenge");
    }
}

/// Reports the engine's own Back/Forward flags. Loading is left alone unless `idle_clears_loading`.
fn report_history_flags(
    guest: &webkit2gtk::WebView,
    manager: &BrowserManager,
    browser_id: &str,
    idle_clears_loading: bool,
) {
    use webkit2gtk::WebViewExt;
    if let Ok(state) = manager.update_navigation_state(
        browser_id,
        None,
        None,
        uri_change_loading(idle_clears_loading, guest.is_loading()),
        Some(guest.can_go_back()),
        Some(guest.can_go_forward()),
        None,
    ) {
        manager.notify_state(&state);
    }
}

/// The loading a URI change reports: `Some(false)` for a same-document move (no load running),
/// else unchanged.
fn uri_change_loading(idle_clears_loading: bool, engine_loading: bool) -> Option<bool> {
    (idle_clears_loading && !engine_loading).then_some(false)
}

/// Moves the guest's own history one step. False when the engine has no entry that way.
pub(crate) fn history_step(guest: &webkit2gtk::WebView, forward: bool) -> bool {
    use webkit2gtk::WebViewExt;
    let can_move = if forward {
        guest.can_go_forward()
    } else {
        guest.can_go_back()
    };
    if can_move {
        if forward {
            guest.go_forward();
        } else {
            guest.go_back();
        }
    }
    can_move
}

/// Load failures, certificate and HTTP auth challenges, and engine history flags.
fn install_navigation_observers<R: tauri::Runtime>(
    guest: &webkit2gtk::WebView,
    app: &tauri::AppHandle<R>,
    ctx: &BridgeInstallCtx,
) {
    use glib::translate::ToGlibPtr;
    use webkit2gtk::{AuthenticationRequestExt, WebViewExt};

    let (manager, browser_id) = (std::sync::Arc::clone(&ctx.manager), ctx.browser_id.clone());
    guest.connect_load_failed(move |_, _, failing_uri, error| {
        // The load ended (failed or cancelled), so a challenge it raised can no longer be
        // answered; its waiter closes it.
        manager.cancel_tab_challenges(&browser_id);
        // SAFETY: the signal passes a live GError for the duration of the call.
        let code = unsafe { (*ToGlibPtr::<*const glib::ffi::GError>::to_glib_none(error).0).code };
        let Some(code) = map_webkitgtk_error(error.domain().as_str().as_str(), code) else {
            return false;
        };
        // A load the page started that fails before it commits never reported its address.
        if let Ok(state) = manager.fail_load(&browser_id, code, Some(failing_uri)) {
            manager.notify_state(&state);
        }
        // Handled: the pane draws the error, so WebKit's own error page (a second load that
        // would clear the code) is not loaded.
        true
    });

    let (manager, browser_id, app_for_tls) = (
        std::sync::Arc::clone(&ctx.manager),
        ctx.browser_id.clone(),
        app.clone(),
    );
    guest.connect_load_failed_with_tls_errors(move |guest, uri, certificate, _| {
        if let Ok(state) = manager.fail_load(&browser_id, LoadErrorCode::Tls, Some(uri)) {
            manager.notify_state(&state);
        }
        let host = challenge_host(uri);
        let ask = BrowserChallenge {
            browser_id: browser_id.clone(),
            challenge_id: challenge_id(&browser_id),
            kind: BrowserChallengeKind::Certificate,
            host: host.clone(),
            realm: None,
            detail: None,
        };
        let pending = PendingRequest::Certificate {
            guest: guest.clone(),
            certificate: certificate.clone(),
            host,
            uri: uri.to_string(),
        };
        ask_user(&app_for_tls, &manager, ask, pending);
        true
    });

    let (manager, browser_id, app_for_auth) = (
        std::sync::Arc::clone(&ctx.manager),
        ctx.browser_id.clone(),
        app.clone(),
    );
    guest.connect_authenticate(move |_, request| {
        use webkit2gtk::AuthenticationScheme;
        if !matches!(
            request.scheme(),
            AuthenticationScheme::HttpBasic
                | AuthenticationScheme::HttpDigest
                | AuthenticationScheme::Ntlm
                | AuthenticationScheme::Default
        ) {
            // Client certificates, Negotiate and the rest keep WebKit's default handling.
            return false;
        }
        let id = challenge_id(&browser_id);
        // WebKit drops the request when its load ends (Stop, a new load); the waiter then
        // closes the prompt. Fired by Ferryx's own cancel too, after the challenge was taken.
        let (cancel_manager, cancelled_id) = (std::sync::Arc::clone(&manager), id.clone());
        request.connect_cancelled(move |_| cancel_manager.cancel_challenge(&cancelled_id));
        let ask = BrowserChallenge {
            browser_id: browser_id.clone(),
            challenge_id: id,
            kind: BrowserChallengeKind::Credentials,
            host: request
                .host()
                .map(|host| host.to_string())
                .unwrap_or_default(),
            realm: request
                .realm()
                .map(|realm| realm.to_string())
                .filter(|realm| !realm.is_empty()),
            detail: None,
        };
        ask_user(
            &app_for_auth,
            &manager,
            ask,
            PendingRequest::Credentials {
                request: request.clone(),
            },
        );
        true
    });

    // The back-forward list's own changed signal has no binding; a URI change (which also
    // covers pushState and fragments) and every load step are when it can change.
    let (manager, browser_id) = (std::sync::Arc::clone(&ctx.manager), ctx.browser_id.clone());
    // A URI change with no load running is a same-document move (Back onto a pushState entry),
    // which sends no load-changed: it ends the loading a history dispatch set.
    guest.connect_uri_notify(move |guest| report_history_flags(guest, &manager, &browser_id, true));
    let (manager, browser_id) = (std::sync::Arc::clone(&ctx.manager), ctx.browser_id.clone());
    guest.connect_load_changed(move |guest, _| {
        report_history_flags(guest, &manager, &browser_id, false)
    });
}

fn install_focus_source<R: tauri::Runtime>(
    guest: &webkit2gtk::WebView,
    app: &tauri::AppHandle<R>,
    ctx: &BridgeInstallCtx,
    window_label: &str,
) {
    use gtk::prelude::WidgetExt;

    let in_app = app.clone();
    let in_manager = std::sync::Arc::clone(&ctx.manager);
    let in_id = ctx.browser_id.clone();
    let in_window = window_label.to_string();
    guest.connect_focus_in_event(move |_, _| {
        crate::ipc::browser::note_user_page_focused(&in_app, &in_manager, Some(&in_window), &in_id);
        glib::Propagation::Proceed
    });

    let out_manager = std::sync::Arc::clone(&ctx.manager);
    let out_id = ctx.browser_id.clone();
    let out_window = window_label.to_string();
    guest.connect_focus_out_event(move |_, _| {
        out_manager.clear_user_page_focus_if(Some(&out_window), &out_id);
        glib::Propagation::Proceed
    });
}

/// Clears the window's tracked focused page when the Ferryx app webview takes focus back from a
/// guest or Chromium pane, so clicking back into that same page emits `browser_page_focused`.
pub(crate) fn install_app_webview_focus_observer<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
) {
    use gtk::prelude::WidgetExt;
    use tauri::Manager;

    let app = window.app_handle().clone();
    let window_label = window.label().to_string();
    if let Err(error) = window.with_webview(move |platform_webview| {
        platform_webview
            .inner()
            .connect_focus_in_event(move |_, _| {
                if let Some(manager) = app.try_state::<std::sync::Arc<BrowserManager>>() {
                    manager.clear_user_page_focus(Some(&window_label));
                }
                glib::Propagation::Proceed
            });
    }) {
        tracing::warn!(%error, "could not attach app webview focus observer on Linux");
    }
}

fn install_key_source<R: tauri::Runtime>(
    guest: &webkit2gtk::WebView,
    app: tauri::AppHandle<R>,
    browser_id: String,
) {
    use gtk::prelude::WidgetExt;
    use std::cell::Cell;
    use std::rc::Rc;
    use tauri::Emitter;
    use webkit2gtk::{InputMethodContextExt, WebViewExt};

    // Only an app-provided WebKitInputMethodContext reports preedit. With the default GTK IM
    // module there is none and composition is not observable here (UNVERIFIED: whether an IM
    // module ever holds a Ctrl/Alt chord inside a preedit).
    let composing = Rc::new(Cell::new(false));
    if let Some(context) = guest.input_method_context() {
        let started = Rc::clone(&composing);
        context.connect_preedit_started(move |_| started.set(true));
        let finished = Rc::clone(&composing);
        context.connect_preedit_finished(move |_| finished.set(false));
    }
    let (release_app, release_browser_id) = (app.clone(), browser_id.clone());
    guest.connect_key_press_event(move |_, event| {
        if composing.get() || event.is_modifier() {
            return glib::Propagation::Proceed;
        }
        let state = event.state();
        let action = base_layout_keyval(event)
            .and_then(|keyval| guest_key_action(keyval, state))
            .or_else(|| guest_key_action(*event.keyval(), state));
        let Some(action) = action else {
            return glib::Propagation::Proceed;
        };
        let _ = app.emit(
            crate::browser::BROWSER_SHORTCUT_REQUESTED_EVENT,
            crate::browser::BrowserShortcutRequestedPayload {
                browser_id: browser_id.clone(),
                action: action.to_string(),
            },
        );
        glib::Propagation::Stop
    });
    // Releasing Control commits the Maho tab switcher: the app webview never sees the DOM keyup
    // while the guest owns focus. The event still reaches the page.
    guest.connect_key_release_event(move |_, event| {
        if let Some(action) = control_release_action(*event.keyval()) {
            let _ = release_app.emit(
                crate::browser::BROWSER_SHORTCUT_REQUESTED_EVENT,
                crate::browser::BrowserShortcutRequestedPayload {
                    browser_id: release_browser_id.clone(),
                    action: action.to_string(),
                },
            );
        }
        glib::Propagation::Proceed
    });
}

/// The guest action for a key release: Control_L/Control_R give the switcher commit.
pub(crate) fn control_release_action(keyval: u32) -> Option<&'static str> {
    use gdk::keys::constants as k;
    let key = gdk::keys::Key::from(keyval);
    (key == k::Control_L || key == k::Control_R)
        .then_some(crate::browser::bridge::keys::CONTROL_RELEASED_ACTION)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gdk::keys::constants as k;
    use gdk::ModifierType as M;
    use std::cell::RefCell;

    #[test]
    fn an_idle_uri_change_ends_a_same_document_history_move() {
        assert_eq!(uri_change_loading(true, false), Some(false));
        assert_eq!(uri_change_loading(true, true), None);
        assert_eq!(uri_change_loading(false, false), None);
    }

    #[test]
    fn only_a_control_release_commits_the_switcher() {
        assert_eq!(
            control_release_action(*k::Control_L),
            Some("control-released")
        );
        assert_eq!(
            control_release_action(*k::Control_R),
            Some("control-released")
        );
        assert_eq!(control_release_action(*k::Tab), None);
        assert_eq!(control_release_action(*k::Shift_L), None);
        assert_eq!(control_release_action(*k::Alt_L), None);
    }

    #[test]
    fn letters_digits_and_symbols_map_to_physical_keys() {
        assert_eq!(gdk_key_id(*k::w), KeyId::Letter('w'));
        assert_eq!(gdk_key_id(*k::W), KeyId::Letter('w'));
        assert_eq!(gdk_key_id(*k::T), KeyId::Letter('t'));
        assert_eq!(gdk_key_id(*k::_0), KeyId::Digit(0));
        assert_eq!(gdk_key_id(*k::_9), KeyId::Digit(9));
        assert_eq!(gdk_key_id(*k::comma), KeyId::Comma);
        assert_eq!(gdk_key_id(*k::plus), KeyId::Equal);
        assert_eq!(gdk_key_id(*k::equal), KeyId::Equal);
        assert_eq!(gdk_key_id(*k::underscore), KeyId::Minus);
        assert_eq!(gdk_key_id(*k::braceleft), KeyId::BracketLeft);
        assert_eq!(gdk_key_id(*k::bracketright), KeyId::BracketRight);
        assert_eq!(gdk_key_id(*k::ISO_Left_Tab), KeyId::Tab);
        assert_eq!(gdk_key_id(*k::Tab), KeyId::Tab);
        assert_eq!(gdk_key_id(*k::Page_Up), KeyId::PageUp);
        assert_eq!(gdk_key_id(*k::Page_Down), KeyId::PageDown);
        assert_eq!(gdk_key_id(*k::Escape), KeyId::Other);
        assert_eq!(gdk_key_id(*k::Cyrillic_tse), KeyId::Other);
    }

    #[test]
    fn azerty_digit_level_reaches_tab_and_workspace_shortcuts() {
        for (base, digit, tab, workspace) in [
            (*k::ampersand, *k::_1, "tab-select-1", "workspace-select-1"),
            (*k::eacute, *k::_2, "tab-select-2", "workspace-select-2"),
            (*k::minus, *k::_6, "tab-select-6", "workspace-select-6"),
        ] {
            let keyval = layout_shortcut_keyval(base, Some(digit));
            assert_eq!(guest_key_action(keyval, M::CONTROL_MASK), Some(tab));
            assert_eq!(guest_key_action(keyval, M::MOD1_MASK), Some(workspace));
            assert_eq!(guest_key_action(keyval, M::empty()), None);
        }
        assert_eq!(
            layout_shortcut_keyval(*k::minus, Some(*k::underscore)),
            *k::minus
        );
        assert_eq!(layout_shortcut_keyval(*k::w, Some(*k::W)), *k::w);
        assert_eq!(
            layout_shortcut_keyval(*k::less, Some(*k::greater)),
            *k::less
        );
        assert_eq!(layout_shortcut_keyval(*k::w, None), *k::w);
    }

    #[test]
    fn modifier_state_maps_to_chord_flags_without_meta_alias() {
        let chord = gdk_chord(*k::w, M::CONTROL_MASK | M::SHIFT_MASK);
        assert!(chord.ctrl && chord.shift && !chord.alt && !chord.meta);
        let chord = gdk_chord(*k::_1, M::MOD1_MASK | M::META_MASK);
        assert!(
            chord.alt && !chord.meta,
            "META_MASK alone must not read as Super"
        );
        assert!(gdk_chord(*k::w, M::SUPER_MASK).meta);
        assert!(gdk_chord(*k::w, M::MOD4_MASK).meta);
        // Lock and mouse-button bits never count as modifiers.
        let chord = gdk_chord(*k::w, M::LOCK_MASK | M::MOD2_MASK | M::BUTTON1_MASK);
        assert!(!chord.ctrl && !chord.meta && !chord.alt && !chord.shift);
    }

    #[test]
    fn linux_guest_chords_reach_the_shared_table() {
        let ctrl = M::CONTROL_MASK;
        let shift = M::SHIFT_MASK;
        assert_eq!(guest_key_action(*k::w, ctrl), Some("tab-close"));
        assert_eq!(guest_key_action(*k::t, ctrl), Some("tab-new-browser"));
        assert_eq!(
            guest_key_action(*k::T, ctrl | shift),
            Some("tab-reopen-closed")
        );
        assert_eq!(
            guest_key_action(*k::l, ctrl | M::LOCK_MASK),
            Some("focus-address")
        );
        assert_eq!(guest_key_action(*k::plus, ctrl | shift), Some("zoom-in"));
        assert_eq!(
            guest_key_action(*k::braceleft, ctrl | shift),
            Some("tab-cycle-previous")
        );
        assert_eq!(guest_key_action(*k::Tab, ctrl), Some("tab-next"));
        assert_eq!(
            guest_key_action(*k::ISO_Left_Tab, ctrl | shift),
            Some("tab-previous")
        );
        assert_eq!(guest_key_action(*k::Page_Down, ctrl), Some("tab-next"));
        assert_eq!(
            guest_key_action(*k::_3, M::MOD1_MASK),
            Some("workspace-select-3")
        );
        assert_eq!(guest_key_action(*k::_3, ctrl), Some("tab-select-3"));
        // Not chords: plain typing, Super as primary, and the self-scoped reload.
        assert_eq!(guest_key_action(*k::w, M::empty()), None);
        assert_eq!(guest_key_action(*k::w, M::SUPER_MASK), None);
        assert_eq!(guest_key_action(*k::r, ctrl), None);
        assert_eq!(guest_key_action(*k::Cyrillic_tse, ctrl), None);
        // An ISO layout has a separate less-than key; it must not open settings.
        assert_eq!(guest_key_action(*k::less, ctrl), None);
        assert_eq!(guest_key_action(*k::comma, ctrl), Some("settings-toggle"));
    }

    #[derive(Default)]
    struct FakeApi {
        register_ok: bool,
        calls: RefCell<Vec<&'static str>>,
    }

    impl WorldInstallApi for FakeApi {
        type Handler = u32;
        fn connect_message_handler(&self) -> u32 {
            self.calls.borrow_mut().push("connect");
            7
        }
        fn register_in_world(&self) -> bool {
            self.calls.borrow_mut().push("register");
            self.register_ok
        }
        fn add_broker_script(&self) {
            self.calls.borrow_mut().push("add_script");
        }
        fn disconnect(&self, handler: u32) {
            assert_eq!(handler, 7);
            self.calls.borrow_mut().push("disconnect");
        }
    }

    #[test]
    fn install_connects_before_registering_and_injects_last() {
        let api = FakeApi {
            register_ok: true,
            ..FakeApi::default()
        };
        assert_eq!(install_world(&api), TrustedBridgeKind::Isolated);
        assert_eq!(*api.calls.borrow(), ["connect", "register", "add_script"]);
    }

    #[test]
    fn refused_registration_is_unavailable_and_rolls_back() {
        let api = FakeApi {
            register_ok: false,
            ..FakeApi::default()
        };
        assert_eq!(install_world(&api), TrustedBridgeKind::Unavailable);
        assert_eq!(*api.calls.borrow(), ["connect", "register", "disconnect"]);
    }

    #[test]
    fn world_and_handler_names_match_the_broker() {
        assert!(TRUSTED_BROKER_SCRIPT.contains(&format!("messageHandlers.{HANDLER_NAME}")));
        assert_eq!(WORLD_NAME, "ferryx-bridge");
    }
}
