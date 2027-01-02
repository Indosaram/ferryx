//! `ferryx browser repl`: an interactive, human-facing client of the same local browser socket
//! the pipe uses. Every command becomes the `BrowserCliRequest` the pipe would send, so the app
//! admits it on the one CLI authority path (`admit_cli`); the REPL holds no policy.
//!
//! Unlike a REPL that follows the focused tab, this one has no implicit target: a tab command is
//! refused locally, before anything is sent, until `lease <id>` claimed the tab's agent lease
//! (the explicit `TabLease` request the pipe's `lease` op sends), and the prompt always names
//! the leased tab. Each REPL is its own process and shares no state with a running pipe.

mod command;
mod format;
mod input;
mod stdio;
#[cfg(all(test, feature = "desktop"))]
mod tests;
#[cfg(all(test, feature = "desktop"))]
mod tests_command;
#[cfg(all(test, feature = "desktop"))]
mod tests_support;

use serde_json::Value;

use self::command::{Command, WaitKind, HELP};
use self::input::Input;
use super::pipe::{execute, Call, CallError, Transport};

pub use self::stdio::{run_stdio, run_stdio_with_host};
use crate::browser::model::{
    BrowserAutomationAction, BrowserAutomationRequest, BrowserAutomationSnapshot,
    BrowserWaitCondition,
};
use crate::browser_cli::BrowserCliRequest as R;

const LEASE_FIRST: &str = "run `tabs`, then `lease <id>`";

/// The tab lease the app granted this session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lease {
    tab: String,
    epoch: u64,
}

fn error(code: &str, message: impl Into<String>) -> CallError {
    CallError {
        code: code.to_string(),
        message: message.into(),
        details: None,
    }
}

fn invalid_answer(message: &str) -> CallError {
    error("BROWSER_CLI_RESPONSE_INVALID", message)
}

pub(crate) struct Session<'t, T> {
    transport: &'t T,
    input: Input,
    lease: Option<Lease>,
    observation: Option<BrowserAutomationSnapshot>,
}

impl<'t, T: Transport> Session<'t, T> {
    pub(crate) fn new(transport: &'t T, input: Input) -> Self {
        Self {
            transport,
            input,
            lease: None,
            observation: None,
        }
    }

    fn holds_lease(&self) -> bool {
        self.lease.is_some()
    }

    fn prompt(&self) -> String {
        match &self.lease {
            Some(lease) => format!("browser[{}]> ", lease.tab),
            None => "browser[no lease]> ".to_string(),
        }
    }

    /// The leased tab, the only tab any command may name.
    fn target(&self, command: &str) -> Result<String, CallError> {
        match &self.lease {
            Some(lease) => Ok(lease.tab.clone()),
            None => Err(error(
                "REPL_LEASE_REQUIRED",
                format!(
                    "`{command}` needs a leased tab and never uses the focused one: {LEASE_FIRST}"
                ),
            )),
        }
    }

    fn observed(&self) -> Result<&BrowserAutomationSnapshot, CallError> {
        self.observation.as_ref().ok_or_else(|| {
            error(
                "REPL_OBSERVE_REQUIRED",
                "no current observe of the leased tab: run `observe` first",
            )
        })
    }

    async fn send(&self, request: R) -> Result<Value, CallError> {
        execute(self.transport, Call::Browser(request)).await
    }

    async fn act(
        &self,
        command: &str,
        action: BrowserAutomationAction,
    ) -> Result<String, CallError> {
        let browser_id = self.target(command)?;
        let generation = self.observed()?.generation;
        let result = self
            .send(R::Act {
                request: BrowserAutomationRequest {
                    browser_id,
                    generation,
                    action,
                    postcondition: None,
                },
            })
            .await?;
        Ok(format!(
            "dispatched={} applied={}",
            result["dispatched"],
            result.get("applied").unwrap_or(&Value::Null)
        ))
    }

    /// Only the app's grant records a lease here; a refusal (another controller holds the tab,
    /// the desktop user reclaimed it, no paired controller) leaves the previous lease as it was.
    async fn lease(&mut self, tab: String) -> Result<String, CallError> {
        let result = self
            .send(R::TabLease {
                browser_id: tab.clone(),
                action: "acquire".into(),
                lease_epoch: None,
            })
            .await?;
        let epoch = result["leaseEpoch"]
            .as_u64()
            .ok_or_else(|| invalid_answer("the lease answer carries no epoch"))?;
        let ttl_secs = result["expiresInMs"].as_u64().unwrap_or_default() / 1000;
        let text =
            format!("leased {tab} (epoch {epoch}, lapses {ttl_secs}s after the last action)");
        self.lease = Some(Lease { tab, epoch });
        self.observation = None;
        Ok(text)
    }

    /// Releases the lease, fenced on its epoch. A refused release keeps the lease recorded, so
    /// the prompt never claims less than the app may still hold.
    async fn release(&mut self) -> Result<String, CallError> {
        let Some(lease) = self.lease.clone() else {
            return Err(error("REPL_LEASE_REQUIRED", "no tab is leased"));
        };
        self.send(R::TabLease {
            browser_id: lease.tab.clone(),
            action: "release".into(),
            lease_epoch: Some(lease.epoch),
        })
        .await?;
        self.lease = None;
        self.observation = None;
        Ok(format!("released {}", lease.tab))
    }

    async fn run_command(&mut self, command: Command) -> Result<String, CallError> {
        match command {
            Command::Help => Ok(HELP.to_string()),
            Command::Quit => self.release().await,
            Command::Status => Ok(match &self.lease {
                Some(lease) => format!("leased tab: {} (epoch {})", lease.tab, lease.epoch),
                None => "no tab leased".to_string(),
            }),
            Command::Tabs => {
                let leased = self.lease.as_ref().map(|lease| lease.tab.as_str());
                Ok(format::tabs(&self.send(R::List).await?, leased))
            }
            Command::Lease { tab_id } => self.lease(tab_id).await,
            Command::Release => self.release().await,
            Command::Navigate { url } => {
                let browser_id = self.target("navigate")?;
                self.send(R::Navigate {
                    browser_id: browser_id.clone(),
                    url: url.clone(),
                })
                .await?;
                self.observation = None;
                Ok(format!("navigated {browser_id} to {url}"))
            }
            Command::Observe { mode } => {
                let browser_id = self.target("observe")?;
                let result = self
                    .send(R::Snapshot {
                        browser_id,
                        diff: false,
                        selector: None,
                        reference: None,
                        show_hidden: false,
                    })
                    .await?;
                let snapshot: BrowserAutomationSnapshot =
                    serde_json::from_value(result["snapshot"].clone())
                        .map_err(|_| invalid_answer("the observe answer is not a snapshot"))?;
                let text = format::observation(&snapshot, mode);
                self.observation = Some(snapshot);
                Ok(text)
            }
            Command::Refs { filter } => Ok(format::refs(self.observed()?, filter.as_deref())),
            Command::Click { reference } => {
                self.act("click", BrowserAutomationAction::Click { reference })
                    .await
            }
            Command::Type { reference, text } => {
                let action = BrowserAutomationAction::Type {
                    reference: Some(reference),
                    text,
                };
                self.act("type", action).await
            }
            Command::Eval { script } => {
                let browser_id = self.target("eval")?;
                let result = self.send(R::Eval { browser_id, script }).await?;
                let value = result["result"].as_str().unwrap_or("(no result)");
                Ok(format::with_truncation(value, &result))
            }
            Command::Read { format } => {
                let browser_id = self.target("read")?;
                let result = self
                    .send(R::Read {
                        browser_id,
                        format: Some(format),
                        max_chars: None,
                    })
                    .await?;
                let content = result["content"].as_str().unwrap_or_default();
                let content = format::with_truncation(content, &result);
                Ok(match result["note"].as_str() {
                    Some(note) => format!("{content}\n({note})"),
                    None => content,
                })
            }
            Command::Screenshot => {
                let browser_id = self.target("screenshot")?;
                let call = Call::Screenshot {
                    browser_id,
                    out_path: None,
                };
                let result = execute(self.transport, call).await?;
                Ok(result["path"].as_str().unwrap_or_default().to_string())
            }
            Command::Wait { kind, pattern } => {
                let browser_id = self.target("wait")?;
                let condition = match kind {
                    WaitKind::Url => BrowserWaitCondition::UrlContains { fragment: pattern },
                    WaitKind::Selector => BrowserWaitCondition::Selector { selector: pattern },
                };
                self.send(R::Wait {
                    browser_id,
                    condition,
                })
                .await?;
                Ok("waited".to_string())
            }
        }
    }
}
