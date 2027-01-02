//! Drives the REPL with scripted input against a transport that answers like the app, and
//! checks what is sent: nothing before a lease, and only the leased tab after it.

use super::input::MAX_LINE_BYTES;
use super::tests_support::{count, lease_request, transcript, AppTransport};
use super::*;
use crate::browser_cli::BrowserReadFormat;

#[tokio::test]
async fn scripted_session_refuses_tab_commands_until_a_lease_and_then_acts_on_the_leased_tab() {
    let transport = AppTransport::default();
    let output = transcript(
        &transport,
        Input::Script,
        concat!(
            "tabs\n",
            "navigate https://b1.example.test/next\n",
            "click d1.1\n",
            "lease b1\n",
            "navigate https://b1.example.test/next\n",
            "observe\n",
            "click d1.1\n",
            "type d1.2 Ferryx QA\n",
            "read --format markdown\n",
        )
        .as_bytes(),
    )
    .await;

    assert_eq!(count(&output, "REPL_LEASE_REQUIRED"), 2, "{output}");
    assert!(output.contains("browser[no lease]> tabs\n"), "{output}");
    assert!(
        output.contains("  b1  chromium  https://b1.example.test/"),
        "{output}"
    );
    assert!(
        output.contains("leased b1 (epoch 7, lapses 15s"),
        "{output}"
    );
    assert!(output.contains("browser[b1]> click d1.1\n"), "{output}");
    assert!(
        !output.contains("d1.3"),
        "interactive observe hides disabled elements: {output}"
    );
    assert!(
        output.ends_with("released b1\n"),
        "end of input gives the lease back: {output}"
    );
    let act = |action| R::Act {
        request: BrowserAutomationRequest {
            browser_id: "b1".into(),
            generation: 4,
            action,
            postcondition: None,
        },
    };
    assert_eq!(
        *transport.seen.borrow(),
        vec![
            R::List,
            lease_request("b1", "acquire", None),
            R::Navigate {
                browser_id: "b1".into(),
                url: "https://b1.example.test/next".into(),
            },
            R::Snapshot {
                browser_id: "b1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            },
            act(BrowserAutomationAction::Click {
                reference: "d1.1".into()
            }),
            act(BrowserAutomationAction::Type {
                reference: Some("d1.2".into()),
                text: "Ferryx QA".into(),
            }),
            R::Read {
                browser_id: "b1".into(),
                format: Some(BrowserReadFormat::Markdown),
                max_chars: None,
            },
            lease_request("b1", "release", Some(7)),
        ],
        "nothing is sent before the lease and every later request names only b1"
    );
}

#[tokio::test]
async fn every_tab_command_without_a_lease_is_refused_locally_and_sends_nothing() {
    let transport = AppTransport::default();
    let output = transcript(
        &transport,
        Input::Script,
        concat!(
            "navigate https://example.test/\n",
            "observe full\n",
            "click d1.1\n",
            "type d1.2 x\n",
            "eval 1+1\n",
            "read\n",
            "screenshot\n",
            "wait url /done\n",
            "release\n",
        )
        .as_bytes(),
    )
    .await;
    assert_eq!(count(&output, "REPL_LEASE_REQUIRED"), 9, "{output}");
    assert!(transport.seen.borrow().is_empty());
}

#[tokio::test]
async fn a_refused_lease_records_no_lease_and_keeps_the_previous_one() {
    let transport = AppTransport::default();
    let output = transcript(
        &transport,
        Input::Script,
        b"lease busy\nnavigate https://x.test/\nlease b2\nlease busy\nnavigate https://x.test/\n",
    )
    .await;
    assert_eq!(count(&output, "BROWSER_DRIVER_BUSY"), 2, "{output}");
    assert!(!output.contains("leased busy"), "{output}");
    assert_eq!(count(&output, "REPL_LEASE_REQUIRED"), 1, "{output}");
    let seen = transport.seen.borrow();
    assert_eq!(
        seen[seen.len() - 2..],
        [
            R::Navigate {
                browser_id: "b2".into(),
                url: "https://x.test/".into(),
            },
            lease_request("b2", "release", Some(7)),
        ],
        "the refused lease of `busy` did not move the target off b2"
    );
}

#[tokio::test]
async fn a_refused_release_keeps_the_lease_and_the_prompt_still_names_the_tab() {
    let transport = AppTransport::default();
    let output = transcript(
        &transport,
        Input::Script,
        b"lease held\nrelease\nstatus\nnavigate https://x.test/\n",
    )
    .await;
    // The explicit release and the EOF retry are both refused.
    assert_eq!(count(&output, "BROWSER_DRIVER_BUSY"), 2, "{output}");
    assert!(output.contains("leased held"), "{output}");
    assert!(!output.contains("released held"), "{output}");
    assert!(
        output.contains("browser[held]> status\n"),
        "the prompt still names the tab the refused release left leased: {output}"
    );
    assert!(output.contains("leased tab: held (epoch 7)"), "{output}");
    assert!(
        output.contains("browser[held]> navigate https://x.test/\n"),
        "{output}"
    );
    assert_eq!(
        *transport.seen.borrow(),
        vec![
            lease_request("held", "acquire", None),
            lease_request("held", "release", Some(7)),
            R::Navigate {
                browser_id: "held".into(),
                url: "https://x.test/".into(),
            },
            lease_request("held", "release", Some(7)),
        ],
        "the refused release keeps the lease, so later commands still act on it and EOF retries the release"
    );
}

#[tokio::test]
async fn release_ends_the_lease_and_later_tab_commands_are_refused() {
    let transport = AppTransport::default();
    let output = transcript(
        &transport,
        Input::Script,
        b"lease b1\nrelease\nnavigate https://b1.example.test/\nquit\n",
    )
    .await;
    assert!(output.contains("released b1\n"), "{output}");
    assert!(output.contains("browser[no lease]> navigate"), "{output}");
    assert_eq!(count(&output, "REPL_LEASE_REQUIRED"), 1, "{output}");
    assert_eq!(
        *transport.seen.borrow(),
        vec![
            lease_request("b1", "acquire", None),
            lease_request("b1", "release", Some(7)),
        ],
        "quit with no lease held sends no second release"
    );
}

#[tokio::test]
async fn acting_needs_an_observe_of_the_current_page() {
    let transport = AppTransport::default();
    let output = transcript(
        &transport,
        Input::Script,
        b"lease b1\nclick d1.1\nobserve\nnavigate https://b1.example.test/2\nclick d1.1\n",
    )
    .await;
    assert_eq!(count(&output, "REPL_OBSERVE_REQUIRED"), 2, "{output}");
    assert!(
        !transport
            .seen
            .borrow()
            .iter()
            .any(|request| matches!(request, R::Act { .. })),
        "a click is never sent with a guessed or stale generation"
    );
}

#[tokio::test]
async fn an_interrupt_cancels_the_pending_command_and_keeps_the_session_and_lease() {
    let transport = AppTransport::default();
    let output = transcript(
        &transport,
        Input::Script,
        b"lease b1\nnavigate https://hang.test/\nstatus\nwait url /done\n",
    )
    .await;
    assert_eq!(count(&output, "REPL_CANCELLED"), 1, "{output}");
    assert!(output.contains("leased tab: b1 (epoch 7)"), "{output}");
    assert!(output.contains("waited\n"), "{output}");
    assert!(output.ends_with("released b1\n"), "{output}");
}

#[tokio::test]
async fn malformed_oversized_and_non_utf8_lines_are_refused_and_the_next_line_is_served() {
    let transport = AppTransport::default();
    let mut input = b"lease\nlease b1 b2\nfly away\nobserve sideways\n\xff\xfe\n".to_vec();
    input.extend(std::iter::repeat_n(b'a', MAX_LINE_BYTES + 1));
    input.extend_from_slice(b"\n# a comment\n\ntabs\nquit\ntabs\n");
    let output = transcript(&transport, Input::Script, &input).await;
    assert_eq!(count(&output, "REPL_COMMAND_INVALID"), 4, "{output}");
    assert_eq!(count(&output, "REPL_INPUT_INVALID"), 1, "{output}");
    assert_eq!(count(&output, "REPL_LINE_TOO_LONG"), 1, "{output}");
    assert_eq!(
        *transport.seen.borrow(),
        vec![R::List],
        "only the well-formed `tabs` before `quit` is sent"
    );
}

#[tokio::test]
async fn a_terminal_prompt_names_the_leased_tab() {
    let transport = AppTransport::default();
    let output = transcript(&transport, Input::Terminal, b"lease b2\n").await;
    assert!(output.starts_with("browser[no lease]> "), "{output}");
    assert!(output.contains("\nbrowser[b2]> "), "{output}");
}
