//! The scripted-app fixture the REPL tests share: a transport that answers like the app, plus
//! helpers to run a session to EOF and to read its transcript and the requests it sent.

use std::cell::RefCell;

use super::*;
use crate::browser::agent::wire::{AgentRequest, AgentResponse};
use crate::browser::model::{
    BrowserActOutcome, BrowserAutomationElement, BrowserProfileId, BrowserSessionSummary,
};
use crate::ipc::browser_cli::{BrowserCliResponse, BrowserReadFormat};

/// Two visible tabs, `b1` and `b2`; `busy` is leased by another controller, `held` grants a
/// lease but refuses every release, and every granted lease has epoch 7. A navigate to a URL
/// containing `hang` never answers, like a stalled load.
#[derive(Default)]
pub(crate) struct AppTransport {
    pub(crate) seen: RefCell<Vec<R>>,
}

fn tab(id: &str) -> BrowserSessionSummary {
    BrowserSessionSummary {
        browser_id: id.into(),
        webview_label: format!("label-{id}"),
        workspace_id: None,
        profile_id: BrowserProfileId::Default,
        url: format!("https://{id}.example.test/"),
        title: Some(format!("Tab {id}")),
        visible: true,
        engine: crate::browser::BrowserEngine::Chromium,
        zoom_factor: 1.0,
        suspended: false,
    }
}

fn element(reference: &str, role: &str, name: &str, disabled: bool) -> BrowserAutomationElement {
    BrowserAutomationElement {
        reference: reference.into(),
        role: role.into(),
        name: name.into(),
        tag_name: "div".into(),
        disabled,
        checked: None,
    }
}

fn snapshot(browser_id: String) -> BrowserAutomationSnapshot {
    BrowserAutomationSnapshot {
        url: format!("https://{browser_id}.example.test/"),
        browser_id,
        generation: 4,
        title: "Form".into(),
        elements: vec![
            element("d1.1", "button", "Save", false),
            element("d1.2", "textbox", "Name", false),
            element("d1.3", "button", "Delete", true),
        ],
        truncated: false,
        frames: Vec::new(),
        isolated: true,
    }
}

impl Transport for AppTransport {
    async fn browser(&self, request: R) -> Result<BrowserCliResponse, String> {
        self.seen.borrow_mut().push(request.clone());
        Ok(match request {
            R::List => BrowserCliResponse::List {
                sessions: vec![tab("b1"), tab("b2")],
            },
            R::TabLease {
                browser_id, action, ..
            } if browser_id == "held" && action == "release" => BrowserCliResponse::Error {
                code: "BROWSER_DRIVER_BUSY".into(),
                message: "the tab is mid-action and cannot be released yet".into(),
                details: None,
            },
            R::TabLease { browser_id, .. } if browser_id == "busy" => BrowserCliResponse::Error {
                code: "BROWSER_DRIVER_BUSY".into(),
                message: "another controller holds this tab".into(),
                details: None,
            },
            R::TabLease {
                browser_id, action, ..
            } if action == "acquire" => BrowserCliResponse::TabLeaseAcquired {
                browser_id,
                lease_epoch: 7,
                expires_in_ms: 15_000,
            },
            R::TabLease { browser_id, .. } => BrowserCliResponse::TabLeaseReleased { browser_id },
            R::Navigate { url, .. } if url.contains("hang") => {
                std::future::pending::<()>().await;
                unreachable!("a pending future never resolves")
            }
            R::Navigate { .. } => BrowserCliResponse::Navigated,
            R::Snapshot { browser_id } => BrowserCliResponse::Snapshot {
                snapshot: snapshot(browser_id),
            },
            R::Act { .. } => BrowserCliResponse::Acted {
                outcome: BrowserActOutcome {
                    dispatched: true,
                    applied: None,
                },
            },
            R::Wait { .. } => BrowserCliResponse::Waited,
            R::Eval { .. } => BrowserCliResponse::Evaluated {
                result: Some("42".into()),
                truncated: false,
            },
            R::Read {
                browser_id, format, ..
            } => BrowserCliResponse::ReadContent {
                url: format!("https://{browser_id}.example.test/"),
                browser_id,
                title: "Form".into(),
                format: format.unwrap_or(BrowserReadFormat::Text),
                content: "# Form".into(),
                truncated: false,
                byline: None,
                distilled: true,
                note: None,
            },
            R::Screenshot { out_path, .. } => {
                BrowserCliResponse::ScreenshotSaved { path: out_path }
            }
            other => BrowserCliResponse::Error {
                code: "UNEXPECTED".into(),
                message: format!("{other:?}"),
                details: None,
            },
        })
    }

    async fn agent(&self, request: AgentRequest) -> Result<AgentResponse, String> {
        Err(format!(
            "the repl sends no controller request, got {request:?}"
        ))
    }

    fn screenshot_path(&self) -> Result<String, String> {
        Ok("/agent-screenshots/local/fresh.png".into())
    }
}

/// Runs `input` to EOF. `interrupt` is always ready, but the selects are biased: reads from a
/// byte slice and the fake's immediate answers win, so it fires only on a pending command.
pub(crate) async fn transcript(
    transport: &AppTransport,
    input_kind: Input,
    input: &[u8],
) -> String {
    let mut output = Vec::new();
    Session::new(transport, input_kind)
        .run(input, &mut output, || std::future::ready(()))
        .await
        .expect("the repl runs to EOF");
    String::from_utf8(output).expect("utf-8 transcript")
}

pub(crate) fn lease_request(browser_id: &str, action: &str, lease_epoch: Option<u64>) -> R {
    R::TabLease {
        browser_id: browser_id.into(),
        action: action.into(),
        lease_epoch,
    }
}

pub(crate) fn count(output: &str, code: &str) -> usize {
    output.matches(&format!("error {code}:")).count()
}
