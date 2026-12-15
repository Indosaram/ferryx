use super::*;
use std::time::{Duration, Instant};

const KINDS: [TrustedBridgeKind; 2] = [TrustedBridgeKind::Isolated, TrustedBridgeKind::Unavailable];
const ATTESTATIONS: [Attestation; 3] = [
    Attestation::IsolatedWorld,
    Attestation::NativeUserInitiated,
    Attestation::None,
];
const URL: &str = "https://example.com/file.pdf";

fn ctx<'a>(
    is_popup: bool,
    token: Option<&'a str>,
    native: &'a [(String, Instant)],
    now: Instant,
) -> AdmitCtx<'a> {
    AdmitCtx {
        is_popup,
        armed_pick_token: token,
        recent_native_user_initiated: native,
        now,
    }
}

fn trusted(kind: TrustedBridgeKind, attestation: Attestation) -> bool {
    kind == TrustedBridgeKind::Isolated && attestation == Attestation::IsolatedWorld
}

#[test]
fn parse_envelope_accepts_well_formed_v1_envelopes() {
    assert_eq!(
        parse_envelope(r#"{"v":1,"kind":"download","url":"https://example.com/a.zip"}"#),
        Ok(TrustedAction::Download {
            url: "https://example.com/a.zip".into()
        })
    );
    assert_eq!(
        parse_envelope(r#"{"v":1,"kind":"link","url":"http://example.com/","modifier":true}"#),
        Ok(TrustedAction::Link {
            url: "http://example.com/".into(),
            modifier: true,
            blank: false,
            background: false
        })
    );
    assert_eq!(
        parse_envelope(r#"{"v":1,"kind":"link","url":"https://example.com/"}"#),
        Ok(TrustedAction::Link {
            url: "https://example.com/".into(),
            modifier: false,
            blank: false,
            background: false
        })
    );
    assert_eq!(
        parse_envelope(
            r#"{"v":1,"kind":"popupOpen","url":"https://auth.example/","handle":"d1-p1","activationAgeMs":12.5}"#
        ),
        Ok(TrustedAction::PopupOpen {
            url: "https://auth.example/".into(),
            handle: "d1-p1".into()
        })
    );
    assert_eq!(
        parse_envelope(r#"{"v":1,"kind":"pickReady","token":"tok-1"}"#),
        Ok(TrustedAction::PickReady {
            token: "tok-1".into()
        })
    );
    assert_eq!(
        parse_envelope(r#"{"v":1,"kind":"popupSelfClose"}"#),
        Ok(TrustedAction::PopupSelfClose)
    );
    assert_eq!(
        parse_envelope(r#"{"v":1,"kind":"scriptedOpen","url":"https://auth.example/"}"#),
        Ok(TrustedAction::ScriptedOpen {
            url: "https://auth.example/".into()
        })
    );
}

#[test]
fn parse_envelope_rejects_everything_else() {
    let oversize = format!(
        r#"{{"v":1,"kind":"download","url":"https://example.com/{}"}}"#,
        "a".repeat(MAX_ENVELOPE_BYTES)
    );
    let long_handle = format!(
        r#"{{"v":1,"kind":"popupOpen","url":"https://a.example/","handle":"{}","activationAgeMs":1}}"#,
        "h".repeat(200)
    );
    let cases: [(&str, &str); 25] = [
        (
            "scripted open without url",
            r#"{"v":1,"kind":"scriptedOpen"}"#,
        ),
        (
            "scripted open javascript",
            r#"{"v":1,"kind":"scriptedOpen","url":"javascript:alert(1)"}"#,
        ),
        (
            "unknown field",
            r#"{"v":1,"kind":"download","url":"https://e.com/","extra":1}"#,
        ),
        (
            "version 2",
            r#"{"v":2,"kind":"download","url":"https://e.com/"}"#,
        ),
        (
            "missing version",
            r#"{"kind":"download","url":"https://e.com/"}"#,
        ),
        (
            "unknown kind",
            r#"{"v":1,"kind":"shortcut","url":"https://e.com/"}"#,
        ),
        (
            "javascript url",
            r#"{"v":1,"kind":"link","url":"javascript:alert(1)"}"#,
        ),
        (
            "data url",
            r#"{"v":1,"kind":"download","url":"data:text/html,x"}"#,
        ),
        (
            "file url",
            r#"{"v":1,"kind":"link","url":"file:///etc/passwd"}"#,
        ),
        ("relative url", r#"{"v":1,"kind":"link","url":"/x"}"#),
        ("missing url", r#"{"v":1,"kind":"download"}"#),
        (
            "popup without handle",
            r#"{"v":1,"kind":"popupOpen","url":"https://a.example/","activationAgeMs":1}"#,
        ),
        (
            "popup without activation",
            r#"{"v":1,"kind":"popupOpen","url":"https://a.example/","handle":"p1"}"#,
        ),
        (
            "stale activation",
            r#"{"v":1,"kind":"popupOpen","url":"https://a.example/","handle":"p1","activationAgeMs":1000.5}"#,
        ),
        (
            "negative activation",
            r#"{"v":1,"kind":"popupOpen","url":"https://a.example/","handle":"p1","activationAgeMs":-1}"#,
        ),
        ("pick without token", r#"{"v":1,"kind":"pickReady"}"#),
        ("empty token", r#"{"v":1,"kind":"pickReady","token":"  "}"#),
        ("not json", "nope"),
        (
            "blank not bool",
            r#"{"v":1,"kind":"link","url":"https://e.com/","blank":"yes"}"#,
        ),
        (
            "external javascript",
            r#"{"v":1,"kind":"externalScheme","url":"javascript:alert(1)"}"#,
        ),
        (
            "external data",
            r#"{"v":1,"kind":"externalScheme","url":"data:text/html,x"}"#,
        ),
        (
            "external file",
            r#"{"v":1,"kind":"externalScheme","url":"file:///etc/passwd"}"#,
        ),
        (
            "external https",
            r#"{"v":1,"kind":"externalScheme","url":"https://e.com/"}"#,
        ),
        ("external without url", r#"{"v":1,"kind":"externalScheme"}"#),
        (
            "external relative",
            r#"{"v":1,"kind":"externalScheme","url":"/x"}"#,
        ),
    ];
    for (label, raw) in cases {
        assert!(parse_envelope(raw).is_err(), "{label} must be rejected");
    }
    assert_eq!(parse_envelope(&oversize), Err(EnvelopeError::TooLarge));
    assert_eq!(parse_envelope(&long_handle), Err(EnvelopeError::TooLarge));
}

#[test]
fn admit_download_row() {
    let now = Instant::now();
    for kind in KINDS {
        for attestation in ATTESTATIONS {
            let decision = admit(
                TrustedAction::Download { url: URL.into() },
                attestation,
                kind,
                &ctx(false, None, &[], now),
            );
            let emit = BridgeEmit::Download { url: URL.into() };
            if trusted(kind, attestation) {
                assert_eq!(decision, Decision::Emit(emit), "{kind:?}/{attestation:?}");
            } else {
                assert_eq!(
                    decision,
                    Decision::NeedsConfirmation(emit),
                    "{kind:?}/{attestation:?}"
                );
            }
        }
    }
    // A fresh native record for the same URL attests it even without a world.
    let native = [(URL.to_string(), now)];
    assert_eq!(
        admit(
            TrustedAction::Download { url: URL.into() },
            Attestation::NativeUserInitiated,
            TrustedBridgeKind::Unavailable,
            &ctx(false, None, &native, now + Duration::from_millis(500)),
        ),
        Decision::Emit(BridgeEmit::Download { url: URL.into() })
    );
}

#[test]
fn admit_scripted_open_is_never_an_action() {
    let now = Instant::now();
    let native = [(URL.to_string(), now)];
    for kind in KINDS {
        for attestation in ATTESTATIONS {
            assert_eq!(
                admit(
                    TrustedAction::ScriptedOpen { url: URL.into() },
                    attestation,
                    kind,
                    &ctx(true, None, &native, now)
                ),
                Decision::Deny(DENY_SCRIPTED_OPEN_NOT_AN_ACTION),
                "{kind:?}/{attestation:?}"
            );
        }
    }
}

#[test]
fn admit_link_row_downgrades_without_attestation() {
    let now = Instant::now();
    let url = "https://example.com/docs";
    for kind in KINDS {
        for attestation in ATTESTATIONS {
            for modifier in [false, true] {
                let decision = admit(
                    TrustedAction::Link {
                        url: url.into(),
                        modifier,
                        blank: false,
                        background: false,
                    },
                    attestation,
                    kind,
                    &ctx(false, None, &[], now),
                );
                if trusted(kind, attestation) {
                    assert_eq!(
                        decision,
                        Decision::Emit(BridgeEmit::Link {
                            url: url.into(),
                            modifier,
                            blank: false,
                            background: false
                        })
                    );
                } else {
                    assert_eq!(
                        decision,
                        Decision::Downgrade(BridgeEmit::NavigateInTab { url: url.into() })
                    );
                }
            }
        }
    }
    let native = [(url.to_string(), now)];
    assert_eq!(
        admit(
            TrustedAction::Link {
                url: url.into(),
                modifier: true,
                blank: false,
                background: false
            },
            Attestation::NativeUserInitiated,
            TrustedBridgeKind::Unavailable,
            &ctx(false, None, &native, now + Duration::from_millis(1000)),
        ),
        Decision::Emit(BridgeEmit::Link {
            url: url.into(),
            modifier: true,
            blank: false,
            background: false
        })
    );
    // External link with a native record older than 1000 ms is downgraded.
    assert_eq!(
        admit(
            TrustedAction::Link {
                url: url.into(),
                modifier: true,
                blank: false,
                background: false
            },
            Attestation::NativeUserInitiated,
            TrustedBridgeKind::Unavailable,
            &ctx(false, None, &native, now + Duration::from_millis(1001)),
        ),
        Decision::Downgrade(BridgeEmit::NavigateInTab { url: url.into() })
    );
    // A record for a different URL does not attest this one.
    let other = [("https://example.com/other".to_string(), now)];
    assert_eq!(
        admit(
            TrustedAction::Link {
                url: url.into(),
                modifier: true,
                blank: false,
                background: false
            },
            Attestation::NativeUserInitiated,
            TrustedBridgeKind::Unavailable,
            &ctx(false, None, &other, now),
        ),
        Decision::Downgrade(BridgeEmit::NavigateInTab { url: url.into() })
    );
    // A page-originated request cannot borrow a native record.
    assert_eq!(
        admit(
            TrustedAction::Link {
                url: url.into(),
                modifier: true,
                blank: false,
                background: false
            },
            Attestation::None,
            TrustedBridgeKind::Unavailable,
            &ctx(false, None, &native, now),
        ),
        Decision::Downgrade(BridgeEmit::NavigateInTab { url: url.into() })
    );
}

#[test]
fn admit_popup_open_row_denies_without_activation() {
    let now = Instant::now();
    let url = "https://auth.example/authorize";
    let action = || TrustedAction::PopupOpen {
        url: url.into(),
        handle: "d-p1".into(),
    };
    for kind in KINDS {
        for attestation in ATTESTATIONS {
            let decision = admit(action(), attestation, kind, &ctx(false, None, &[], now));
            if trusted(kind, attestation) {
                assert_eq!(
                    decision,
                    Decision::Emit(BridgeEmit::PopupOpen {
                        url: url.into(),
                        handle: "d-p1".into()
                    })
                );
            } else {
                assert_eq!(
                    decision,
                    Decision::Deny(DENY_POPUP_ACTIVATION),
                    "{kind:?}/{attestation:?}"
                );
            }
        }
    }
    let native = [(url.to_string(), now)];
    assert_eq!(
        admit(
            action(),
            Attestation::NativeUserInitiated,
            TrustedBridgeKind::Unavailable,
            &ctx(false, None, &native, now)
        ),
        Decision::Emit(BridgeEmit::PopupOpen {
            url: url.into(),
            handle: "d-p1".into()
        })
    );
    assert_eq!(
        admit(
            action(),
            Attestation::NativeUserInitiated,
            TrustedBridgeKind::Unavailable,
            &ctx(false, None, &native, now + Duration::from_millis(1500)),
        ),
        Decision::Deny(DENY_POPUP_ACTIVATION)
    );
}

#[test]
fn admit_pick_ready_row_requires_world_and_armed_token() {
    let now = Instant::now();
    let pick = |token: &str| TrustedAction::PickReady {
        token: token.into(),
    };
    // Accepted only with Isolated kind, world attestation and the armed token.
    assert_eq!(
        admit(
            pick("tok"),
            Attestation::IsolatedWorld,
            TrustedBridgeKind::Isolated,
            &ctx(false, Some("tok"), &[], now)
        ),
        Decision::Emit(BridgeEmit::ElementPicked {
            token: "tok".into()
        })
    );
    // Wrong token.
    assert_eq!(
        admit(
            pick("guess"),
            Attestation::IsolatedWorld,
            TrustedBridgeKind::Isolated,
            &ctx(false, Some("tok"), &[], now)
        ),
        Decision::Deny(DENY_PICK_TOKEN)
    );
    // Absent token, and consumed token (the host clears it on accept, so the ctx is None).
    assert_eq!(
        admit(
            pick("tok"),
            Attestation::IsolatedWorld,
            TrustedBridgeKind::Isolated,
            &ctx(false, None, &[], now)
        ),
        Decision::Deny(DENY_PICK_TOKEN)
    );
    for kind in KINDS {
        for attestation in ATTESTATIONS {
            if trusted(kind, attestation) {
                continue;
            }
            assert_eq!(
                admit(
                    pick("tok"),
                    attestation,
                    kind,
                    &ctx(false, Some("tok"), &[], now)
                ),
                Decision::Deny(DENY_PICK_UNAVAILABLE),
                "{kind:?}/{attestation:?}"
            );
        }
    }
}

#[test]
fn admit_popup_self_close_row_requires_a_popup_tab() {
    let now = Instant::now();
    for kind in KINDS {
        for attestation in ATTESTATIONS {
            assert_eq!(
                admit(
                    TrustedAction::PopupSelfClose,
                    attestation,
                    kind,
                    &ctx(true, None, &[], now)
                ),
                Decision::Emit(BridgeEmit::CloseSelf)
            );
            assert_eq!(
                admit(
                    TrustedAction::PopupSelfClose,
                    attestation,
                    kind,
                    &ctx(false, None, &[], now)
                ),
                Decision::Deny(DENY_SELF_CLOSE_NOT_POPUP),
                "{kind:?}/{attestation:?}"
            );
        }
    }
}

#[test]
fn admit_geolocation_denied_is_a_refusal_notice_only_where_the_os_refused() {
    let now = Instant::now();
    let denied = || TrustedAction::GeolocationDenied {
        origin: "https://embed.example".into(),
    };
    for kind in KINDS {
        for attestation in ATTESTATIONS {
            let decision = admit(denied(), attestation, kind, &ctx(false, None, &[], now));
            if cfg!(target_os = "macos") {
                assert_eq!(
                    decision,
                    Decision::Emit(BridgeEmit::GeolocationRefused {
                        origin: "https://embed.example".into()
                    }),
                    "{kind:?}/{attestation:?}"
                );
            } else {
                assert_eq!(
                    decision,
                    Decision::Deny(DENY_GEOLOCATION_ASKED),
                    "{kind:?}/{attestation:?}"
                );
            }
        }
    }
}

/// r2 new 3: the notice names the requesting frame's origin, which the envelope must carry as a
/// bare http(s) origin; a missing, non-web, or path-carrying value is refused.
#[test]
fn geolocation_envelope_carries_only_a_bare_web_origin() {
    assert_eq!(
        parse_envelope(
            r#"{"v":1,"kind":"geolocationDenied","origin":"https://embed.example:8443"}"#
        ),
        Ok(TrustedAction::GeolocationDenied {
            origin: "https://embed.example:8443".into()
        })
    );
    assert_eq!(
        parse_envelope(r#"{"v":1,"kind":"geolocationDenied"}"#),
        Err(EnvelopeError::Missing("origin"))
    );
    for origin in [
        "null",
        "file://",
        "https://embed.example/path",
        "https://u:p@embed.example",
        "javascript:alert(1)",
    ] {
        let raw = format!(
            r#"{{"v":1,"kind":"geolocationDenied","origin":{}}}"#,
            serde_json::json!(origin)
        );
        assert!(
            matches!(parse_envelope(&raw), Err(EnvelopeError::BadUrl(_))),
            "{origin} must be refused"
        );
    }
}

#[test]
fn trusted_bridge_kind_defaults_to_unavailable_and_is_camel_case() {
    assert_eq!(TrustedBridgeKind::default(), TrustedBridgeKind::Unavailable);
    assert_eq!(
        serde_json::to_string(&TrustedBridgeKind::Isolated).unwrap(),
        "\"isolated\""
    );
    assert_eq!(
        serde_json::to_string(&TrustedBridgeKind::Unavailable).unwrap(),
        "\"unavailable\""
    );
    // Browser state persisted before the field existed still loads, as Unavailable.
    let legacy = serde_json::json!({
        "browserId": "b1", "webviewLabel": "browser-x", "workspaceId": null,
        "worktreePath": null, "profileId": "default", "generation": 1,
        "url": "https://example.com/", "title": null, "loading": false,
        "canGoBack": false, "canGoForward": false, "zoomFactor": 1.0,
        "loadError": null, "visible": true
    });
    let state: crate::browser::BrowserState = serde_json::from_value(legacy).unwrap();
    assert_eq!(state.trusted_bridge, TrustedBridgeKind::Unavailable);
    let round = serde_json::to_value(&state).unwrap();
    assert_eq!(round["trustedBridge"], "unavailable");
}

/// Every `window.<name> =` / `window[...] =` / defineProperty(window, ...) write.
fn writes_page_global(script: &str) -> bool {
    script.contains("window.__")
        || script.contains("window[")
        || script.contains("defineProperty(window")
        || script.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("window.") && trimmed.contains(" = ")
        })
}

#[test]
fn picker_scripts_write_no_page_globals_and_require_trusted_clicks() {
    let armed = picker_arm_script("tok-\"quoted</script>");
    for script in [
        PICKER_ARM_SCRIPT,
        armed.as_str(),
        PICKER_READ_SCRIPT,
        PICKER_DISARM_SCRIPT,
    ] {
        assert!(
            !writes_page_global(script),
            "picker must keep state world-local:\n{script}"
        );
        assert!(!script.contains("__ferryxElementPick"));
        assert!(!script.contains("__ferryxPickReady"));
        assert!(!script.contains("__ferryxPicker"));
        assert!(script.contains("globalThis.__ferryxWorld"));
    }
    assert!(PICKER_ARM_SCRIPT.contains("if (event.isTrusted !== true) return;"));
    assert!(PICKER_ARM_SCRIPT.contains("kind: 'pickReady', token: state.token"));
    // The token is embedded as an escaped JSON string, never raw.
    assert!(!armed.contains("__FERRYX_PICK_TOKEN__"));
    assert!(armed.contains(r#"token: "tok-\"quoted<\/script>""#));
    assert!(PICKER_READ_SCRIPT.contains("picker.pick"));
}

#[test]
fn broker_script_is_world_local_and_gates_on_trusted_events() {
    assert!(!writes_page_global(TRUSTED_BROKER_SCRIPT));
    assert!(TRUSTED_BROKER_SCRIPT.contains("event.isTrusted === true"));
    assert!(TRUSTED_BROKER_SCRIPT.contains("if (!isTrusted(event)) return;"));
    // The jsdom test hook stays inert in the shipped script.
    assert!(TRUSTED_BROKER_SCRIPT.contains("const hooks = null;"));
    assert!(TRUSTED_BROKER_SCRIPT.contains("const ACTIVATION_WINDOW_MS = 1000;"));
    assert!(TRUSTED_BROKER_SCRIPT.contains("ferryx-intent"));
    assert!(TRUSTED_BROKER_SCRIPT.contains("webkit.messageHandlers.ferryxTrusted"));
    assert!(TRUSTED_BROKER_SCRIPT.contains("__ferryxTrusted(body)"));
    assert!(PICKER_ARM_SCRIPT.contains("detach();\n      state.armed = false;"));
    assert!(!TRUSTED_BROKER_SCRIPT.contains(".ferryx.invalid"));
    assert!(!TRUSTED_BROKER_SCRIPT.contains("nonce"));
    for kind in ["'download'", "'link'", "'popupOpen'", "'popupSelfClose'"] {
        assert!(TRUSTED_BROKER_SCRIPT.contains(kind), "{kind}");
    }
    // The Now Playing report rides the same channel and is forwarded as its own kind.
    assert!(TRUSTED_BROKER_SCRIPT.contains("intent.op === 'media'"));
    assert!(TRUSTED_BROKER_SCRIPT.contains("post({ v: 1, kind: 'media', report })"));
}

/// The URI WebView2 `IsUserInitiated` records must equal
/// what the new-window check and admit() compare, which is tauri::Url's form.
#[test]
fn user_initiated_uris_are_normalized_like_admit() {
    assert_eq!(
        normalize_user_initiated_uri("https://Example.com").as_deref(),
        Some("https://example.com/")
    );
    assert_eq!(
        normalize_user_initiated_uri("http://e.com/a?b=1").as_deref(),
        Some("http://e.com/a?b=1")
    );
    assert_eq!(normalize_user_initiated_uri("about:blank"), None);
    assert_eq!(normalize_user_initiated_uri("javascript:alert(1)"), None);
    assert_eq!(normalize_user_initiated_uri("not a url"), None);
}

#[test]
fn new_window_policy_table_kind_attested_scheme() {
    let web = [
        "https://accounts.example.com/o/oauth2",
        "http://example.com/",
    ];
    let other = [
        "about:blank",
        "file:///tmp/x.html",
        "javascript:alert(1)",
        "mailto:a@example.com",
        "not a url",
    ];
    for kind in KINDS {
        for url in web {
            // A platform-proven gesture (iframe _blank, context menu) becomes a Ferryx tab.
            assert_eq!(
                new_window_policy(kind, url, true),
                NewWindowDecision::OfferTab,
                "{kind:?} {url}"
            );
        }
        for url in other {
            // Attestation never opens a non-web URL as a tab.
            for attested in [false, true] {
                assert_eq!(
                    new_window_policy(kind, url, attested),
                    NewWindowDecision::Deny,
                    "{kind:?} {url}"
                );
            }
        }
    }
    for url in web {
        // Isolated: the broker owns window.open, so an unattested native request is denied silently.
        assert_eq!(
            new_window_policy(TrustedBridgeKind::Isolated, url, false),
            NewWindowDecision::Deny
        );
        // Unavailable: denied with a visible warning, never auto-opened as a tab.
        assert_eq!(
            new_window_policy(TrustedBridgeKind::Unavailable, url, false),
            NewWindowDecision::DenyWithWarning(DENY_NEW_WINDOW_UNATTESTED)
        );
    }
}

#[test]
fn parse_envelope_keeps_blank_and_background_apart_from_modifier() {
    // A plain _blank click is not a modifier click (todo 1 used to fold them together).
    assert_eq!(
        parse_envelope(
            r#"{"v":1,"kind":"link","url":"https://e.com/","modifier":false,"blank":true,"background":false}"#
        ),
        Ok(TrustedAction::Link {
            url: "https://e.com/".into(),
            modifier: false,
            blank: true,
            background: false
        })
    );
    // Middle-click.
    assert_eq!(
        parse_envelope(
            r#"{"v":1,"kind":"link","url":"https://e.com/","modifier":true,"blank":false,"background":true}"#
        ),
        Ok(TrustedAction::Link {
            url: "https://e.com/".into(),
            modifier: true,
            blank: false,
            background: true
        })
    );
    let now = Instant::now();
    let decision = admit(
        parse_envelope(
            r#"{"v":1,"kind":"link","url":"https://e.com/","modifier":false,"blank":true}"#,
        )
        .unwrap(),
        Attestation::IsolatedWorld,
        TrustedBridgeKind::Isolated,
        &ctx(false, None, &[], now),
    );
    assert_eq!(
        decision,
        Decision::Emit(BridgeEmit::Link {
            url: "https://e.com/".into(),
            modifier: false,
            blank: true,
            background: false
        })
    );
    // The downgrade path is unchanged: an unattested _blank link navigates the tab itself.
    assert_eq!(
        admit(
            TrustedAction::Link {
                url: "https://e.com/".into(),
                modifier: false,
                blank: true,
                background: true
            },
            Attestation::None,
            TrustedBridgeKind::Unavailable,
            &ctx(false, None, &[], now),
        ),
        Decision::Downgrade(BridgeEmit::NavigateInTab {
            url: "https://e.com/".into()
        })
    );
}

#[test]
fn external_scheme_validator_accepts_app_links_and_rejects_script_and_internal_schemes() {
    for (raw, normalized) in [
        ("mailto:a@example.com", "mailto:a@example.com"),
        ("tel:+15551234", "tel:+15551234"),
        ("sms:+15551234", "sms:+15551234"),
        ("slack://open?team=T1", "slack://open?team=T1"),
        (
            "zoommtg://zoom.us/join?confno=1",
            "zoommtg://zoom.us/join?confno=1",
        ),
    ] {
        assert_eq!(
            validate_external_scheme_url(raw),
            Ok(normalized.to_string()),
            "{raw}"
        );
    }
    for raw in [
        "javascript:alert(1)",
        "JavaScript:alert(1)",
        "data:text/html,x",
        "file:///etc/passwd",
        "vbscript:msgbox",
        "blob:https://e.com/1",
        "about:blank",
        "ferryx://internal",
        "tauri://localhost",
        "asset://localhost/x",
        "ipc://localhost",
        "http://e.com/",
        "https://e.com/",
        "view-source:https://e.com/",
        "chrome://settings",
        "not a url",
        "",
        // Windows drive paths parse as one-letter schemes and would reach ShellExecute.
        "c:/x.exe",
        "C:\\x.exe",
        "c:/Windows/System32/calc.exe",
        // Windows shell handlers with known exploits, and WebView2's internal pages.
        "ms-msdt:/id",
        "shell:startup",
        "search-ms:query=x",
        "search:query=x",
        "ms-officecmd:{}",
        "edge://settings",
        // Handlers that install packages, fetch remote documents, open CHM help or settings.
        "ms-appinstaller:?source=https://e.com/x.appx",
        "microsoft-edge:https://e.com/",
        "ms-word:ofe|u|https://e.com/a.docx",
        "ms-excel:ofe|u|https://e.com/a.xlsx",
        "ms-powerpoint:ofe|u|https://e.com/a.pptx",
        "hcp://system/x",
        "ms-its:c:/x.chm::/a.htm",
        "its:c:/x.chm::/a.htm",
        "mk:@MSITStore:c:/x.chm::/a.htm",
        "ms-cxh://x",
        "ms-cxh-full://x",
        "ms-settings:privacy",
        // The rest of the Office ofe|u| family fetches and opens remote documents too.
        "ms-visio:ofe|u|https://e.com/a.vsdx",
        "ms-access:ofe|u|https://e.com/a.accdb",
        "ms-project:ofe|u|https://e.com/a.mpp",
        "ms-publisher:ofe|u|https://e.com/a.pub",
        "ms-spd:ofe|u|https://e.com/",
        "ms-infopath:ofe|u|https://e.com/a.xsn",
        "onenote:https://e.com/a.one",
    ] {
        assert!(
            validate_external_scheme_url(raw).is_err(),
            "{raw} must be rejected"
        );
    }
    assert_eq!(
        validate_external_scheme_url(&format!("mailto:{}", "a".repeat(MAX_ENVELOPE_BYTES))),
        Err(EnvelopeError::TooLarge)
    );
}

#[test]
fn admit_external_scheme_asks_the_user_only_from_the_isolated_world() {
    let now = Instant::now();
    let url = "mailto:a@example.com";
    assert_eq!(
        parse_envelope(r#"{"v":1,"kind":"externalScheme","url":"mailto:a@example.com"}"#),
        Ok(TrustedAction::ExternalScheme { url: url.into() })
    );
    for kind in KINDS {
        for attestation in ATTESTATIONS {
            let decision = admit(
                TrustedAction::ExternalScheme { url: url.into() },
                attestation,
                kind,
                &ctx(false, None, &[(url.to_string(), now)], now),
            );
            if trusted(kind, attestation) {
                assert_eq!(
                    decision,
                    Decision::NeedsConfirmation(BridgeEmit::ExternalScheme { url: url.into() })
                );
            } else {
                assert_eq!(
                    decision,
                    Decision::Deny(DENY_EXTERNAL_SCHEME_UNATTESTED),
                    "{kind:?}/{attestation:?}"
                );
            }
        }
    }
}

#[test]
fn fallback_reports_unavailable_without_platform_api() {
    let app = tauri::test::mock_app();
    let webview = tauri::WebviewWindowBuilder::new(&app, "bridge-fallback", Default::default())
        .build()
        .expect("mock webview");
    let ctx = BridgeInstallCtx {
        browser_id: "b1".into(),
        manager: Arc::new(BrowserManager::new()),
        sink: Arc::new(|_: &str, _: &str, _: Attestation| {}),
    };
    assert_eq!(
        fallback::install(webview.as_ref(), &ctx),
        TrustedBridgeKind::Unavailable
    );
    let error = tauri::async_runtime::block_on(fallback::eval_in_world(
        webview.as_ref().clone(),
        "1".into(),
    ))
    .expect_err("no world");
    assert!(matches!(error, BrowserError::PlatformUnsupported(_)));
    let error = fallback::add_page_document_start_script(
        webview.as_ref(),
        "1".into(),
        Box::new(|_| panic!("the fallback never answers through the callback")),
    )
    .expect_err("no document-start API");
    assert!(matches!(error, BrowserError::PlatformUnsupported(_)));
}

/// r6 B: the seam reports what the platform callback answered, not that it was queued. tauri's
/// mock webview accepts `with_webview` and never runs the closure, so an engine that never ran
/// the callback must come back as a failure (the old seam said Ok), and the dialog policy then
/// falls back to being applied after each load.
#[test]
fn a_document_start_script_whose_callback_never_ran_is_a_failure() {
    let app = tauri::test::mock_app();
    let webview =
        tauri::WebviewWindowBuilder::new(&app, "bridge-document-start", Default::default())
            .build()
            .expect("mock webview");
    let result = tauri::async_runtime::block_on(add_page_document_start_script(
        webview.as_ref(),
        "1".into(),
    ));
    assert!(result.is_err(), "{result:?}");
}

/// r6 B: an engine that answers inside its callback decides the result.
#[test]
fn a_document_start_answer_is_the_result() {
    tauri::async_runtime::block_on(async {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        sender.send(Ok(())).unwrap();
        assert_eq!(document_start_result(receiver).await, Ok(()));
        let (sender, receiver) = tokio::sync::oneshot::channel();
        sender
            .send(Err(BrowserError::AutomationFailed("rejected".into())))
            .unwrap();
        assert_eq!(
            document_start_result(receiver).await,
            Err(BrowserError::AutomationFailed("rejected".into()))
        );
    });
}
