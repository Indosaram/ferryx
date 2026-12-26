//! A scripted DevTools endpoint for unit tests: a stand-in Chromium engine (see
//! `cef_engine::fake`) that records every CDP call Ferryx sends to one tab and answers it from
//! a test-supplied function, so the CEF observe/act path runs on every OS without an engine.

use std::sync::Arc;

use ferryx_browser_engine_protocol::{Command as EngineCommand, Event};
use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::browser::cef_engine;

/// How the stand-in engine answers one call.
pub enum Reply {
    /// The CDP result object.
    Ok(Value),
    /// A CDP error with this message.
    Fail(&'static str),
    /// A success answer whose result text is sent as is.
    Raw(&'static str),
    /// No answer at all.
    Silent,
    /// The engine exits after reading the call.
    Exit,
    /// CDP events the engine forwards (session, method, params), then the reply. The events are
    /// read before the answer, as from a real engine that printed them first.
    Events(Vec<(Option<String>, String, Value)>, Box<Reply>),
}

/// One recorded call: the child session it went to (`None` for the tab's own), method, params.
type Call = (Option<String>, String, Value);
type Calls = Arc<Mutex<Vec<Call>>>;

/// One stand-in engine serving one tab. Dropping it stops the engine and forgets the tab.
pub struct FakeCdp {
    pub tab: String,
    profile: String,
    calls: Calls,
}

impl FakeCdp {
    /// Starts an engine for the tab `name` (unique per test: engine state is process wide).
    pub fn start(
        name: &str,
        respond: impl Fn(&str, &Value) -> Reply + Send + Sync + 'static,
    ) -> Self {
        Self::start_in_sessions(name, move |_, method, params| respond(method, params))
    }

    /// [`FakeCdp::start`] whose responder also sees the child session a call went to.
    pub fn start_in_sessions(
        name: &str,
        respond: impl Fn(Option<&str>, &str, &Value) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let tab = format!("fake-cdp-{name}");
        let profile = format!("fake-cdp-profile-{name}");
        let calls: Calls = Arc::default();
        let recorded = Arc::clone(&calls);
        cef_engine::fake::install(
            &profile,
            &[tab.as_str()],
            Arc::new(move |line: &str| {
                let (tab, id, session, method, params) = match EngineCommand::parse(line) {
                    Some(EngineCommand::Devtools {
                        tab,
                        id,
                        method,
                        params,
                    }) => (tab, id, None, method, params),
                    Some(EngineCommand::SessionDevtools {
                        tab,
                        id,
                        session,
                        method,
                        params,
                    }) => (tab, id, Some(session), method, params),
                    _ => return Some(Vec::new()),
                };
                let params: Value = serde_json::from_str(&params).expect("CDP params are JSON");
                recorded
                    .lock()
                    .push((session.clone(), method.clone(), params.clone()));
                let mut lines = Vec::new();
                let mut reply = respond(session.as_deref(), &method, &params);
                while let Reply::Events(events, next) = reply {
                    for (session, method, params) in events {
                        lines.push(
                            Event::DevtoolsEvent {
                                tab: tab.clone(),
                                session,
                                method,
                                params: params.to_string(),
                            }
                            .to_line(),
                        );
                    }
                    reply = *next;
                }
                let (ok, result) = match reply {
                    Reply::Ok(result) => (true, result.to_string()),
                    Reply::Fail(message) => (
                        false,
                        json!({ "code": -32000, "message": message }).to_string(),
                    ),
                    Reply::Raw(text) => (true, text.to_string()),
                    Reply::Silent => return Some(lines),
                    Reply::Exit => return None,
                    Reply::Events(..) => unreachable!("unwrapped above"),
                };
                lines.push(
                    Event::Devtools {
                        tab,
                        id,
                        ok,
                        result,
                    }
                    .to_line(),
                );
                Some(lines)
            }),
        );
        Self {
            tab,
            profile,
            calls,
        }
    }

    /// Every call so far: method and params.
    pub fn calls(&self) -> Vec<(String, Value)> {
        self.calls
            .lock()
            .iter()
            .map(|(_, method, params)| (method.clone(), params.clone()))
            .collect()
    }

    /// Every call so far with the child session it went to.
    pub fn calls_in_sessions(&self) -> Vec<(Option<String>, String, Value)> {
        self.calls.lock().clone()
    }

    /// The methods called so far, in order.
    pub fn methods(&self) -> Vec<String> {
        self.calls
            .lock()
            .iter()
            .map(|(_, method, _)| method.clone())
            .collect()
    }

    /// Makes this stand-in announce `features` only, as an engine build that predates the rest.
    pub fn set_features(&self, features: &[&str]) {
        cef_engine::fake::set_features(&self.profile, features);
    }

    /// The `Runtime.evaluate` expressions sent so far, in order.
    pub fn expressions(&self) -> Vec<String> {
        self.calls
            .lock()
            .iter()
            .filter(|(_, method, _)| method == "Runtime.evaluate")
            .map(|(_, _, params)| {
                params["expression"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }
}

impl Drop for FakeCdp {
    fn drop(&mut self) {
        cef_engine::fake::remove(&self.profile);
        super::cef_backend::forget(&self.tab);
    }
}

/// A `Runtime.evaluate` result carrying `value` by value, as CDP returns a page object.
pub fn evaluated(value: Value) -> Reply {
    Reply::Ok(json!({ "result": { "type": "object", "value": value } }))
}

/// The answer to the paint probe (`cdp::PAINT_PROBE`) a hidden tab's trusted click or key reads
/// first: a document with `entries` paint timing entries. `None` for any other call.
pub fn paint_probe(params: &Value, entries: u64) -> Option<Reply> {
    if params["expression"] != super::cdp::PAINT_PROBE {
        return None;
    }
    Some(Reply::Ok(
        json!({ "result": { "type": "number", "value": entries } }),
    ))
}

/// The main-frame and isolated-world answers every agent script in an engine tab needs first;
/// `None` for any other method.
pub fn world(method: &str, context: i64) -> Option<Reply> {
    match method {
        "Page.getFrameTree" => Some(Reply::Ok(
            json!({ "frameTree": { "frame": { "id": "main-frame" } } }),
        )),
        "Page.createIsolatedWorld" => Some(Reply::Ok(json!({ "executionContextId": context }))),
        // The frame pass of an observe; a page with no out-of-process frames attaches nothing.
        "Target.setAutoAttach" => Some(Reply::Ok(json!({}))),
        _ => None,
    }
}

/// Which observe.js op an evaluation runs (`observe`, `check`, `point`, `act`), or `page` for a
/// plain page script.
pub fn op_of(params: &Value) -> &'static str {
    let expression = params["expression"].as_str().unwrap_or_default();
    if expression.contains(r#""op":"observe""#) {
        "observe"
    } else if expression.contains(r#""op":"check""#) {
        "check"
    } else if expression.contains(r#""type":"point""#) {
        "point"
    } else if expression.contains(r#""op":"act""#) {
        "act"
    } else {
        "page"
    }
}
