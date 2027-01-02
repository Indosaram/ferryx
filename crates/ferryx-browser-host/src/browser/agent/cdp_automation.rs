//! Frames, the network log, drags and viewport emulation for Chromium (CEF) engine tabs, over
//! the engine's private DevTools pipe (`cef_engine::devtools_in`).
//!
//! Frames: the main frame's observe (`observe.js`) enters every same-origin frame itself. A
//! frame of another origin than its parent is out of that script's reach, so the host enters it
//! here: in-process frames through the tab's own session, out-of-process iframes (OOPIFs)
//! through the flattened child session `Target.setAutoAttach {flatten: true}` attached for them.
//! Each such frame gets an isolated world of its own, its refs are prefixed with its frame key
//! (`f<n>:`), and it is entered only when its own origin holds a grant
//! ([`super::runtime::frame_origin_granted`]); the tab's grant never covers an embedded origin.
//! A trusted click inside it lands at its point in the frame plus the frame's offset in the
//! page, read from the owner element's content box (`DOM.getFrameOwner`, `DOM.getBoxModel`).
//!
//! The network log, drag interception and child sessions need an engine that forwards CDP
//! events and routes session calls (`FEATURE_CDP_EVENTS`, `FEATURE_CDP_SESSIONS`); an older
//! engine gets the typed `engine_update_required` limit, never a silent partial result.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine as _;
use ferryx_browser_engine_protocol::{FEATURE_CDP_EVENTS, FEATURE_CDP_SESSIONS};
use futures_util::stream::{self, StreamExt};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Map, Value};

use super::catalog::GrantScope;
use super::limits::AutomationLimit;
use super::runtime::{frame_origin_granted, recheck_act};
pub use super::runtime::{DragEnd, ViewportOverride};
use super::{cdp, observe, redact};
use crate::browser::cef_engine;
use crate::browser::model::{BrowserAutomationAction, BrowserAutomationFrame};
use crate::browser::BrowserError;

/// One DevTools call; matches the agent backend's.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// The isolated world agent scripts run in, in every frame.
const WORLD_NAME: &str = "ferryx-agent";
/// Most child sessions and frames one inventory walks.
const MAX_SESSIONS: usize = 32;
const MAX_FRAMES: usize = 64;
/// Most frames up the owner chain an offset adds.
const MAX_FRAME_DEPTH: usize = 16;
/// Maximum concurrent in-flight CDP requests when fanning out across OOPIF sessions/frames.
const FRAME_CDP_CONCURRENCY: usize = 16;

async fn call_in(
    tab: &str,
    session: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value, BrowserError> {
    cef_engine::devtools_in(tab, session, method, params, CALL_TIMEOUT).await
}

fn supports(tab: &str, feature: &str) -> bool {
    cef_engine::tab_engine_supports(tab, feature)
}

/// Whether the tab's engine runs child sessions and forwards their attach events, which is
/// what entering out-of-process frames takes.
pub fn frames_supported(tab: &str) -> bool {
    supports(tab, FEATURE_CDP_SESSIONS) && supports(tab, FEATURE_CDP_EVENTS)
}

fn require(tab: &str, feature: &str) -> Result<(), BrowserError> {
    if supports(tab, feature) {
        Ok(())
    } else {
        Err(BrowserError::AutomationUnsupported(
            AutomationLimit::EngineUpdateRequired,
        ))
    }
}

/// A flattened child session (an out-of-process iframe) and the session it was attached on.
#[derive(Debug, Clone)]
struct ChildSession {
    target_id: String,
    url: String,
    parent: Option<String>,
}

/// Where a frame the host entered lives.
#[derive(Debug, Clone, PartialEq)]
struct FrameRoute {
    frame_id: String,
    /// The session the frame is local to (`None`: the tab's own).
    session: Option<String>,
    /// The session holding the frame's owner element (its parent frame's session).
    owner_session: Option<String>,
    origin: String,
    url: String,
}

#[derive(Default)]
struct TabState {
    sessions: HashMap<String, ChildSession>,
    auto_attached: HashSet<Option<String>>,
    /// Frame id to its key number; stable for the tab, so a ref keeps naming its frame.
    keys: HashMap<String, u32>,
    next_key: u32,
    routes: HashMap<String, FrameRoute>,
    /// Frame id to the isolated world made in it, and the session it was made through.
    worlds: HashMap<String, (Option<String>, i64)>,
    network: NetworkLog,
    drag: Option<Value>,
    user_agent_overridden: bool,
}

static TABS: LazyLock<Mutex<HashMap<String, TabState>>> = LazyLock::new(Default::default);

/// Drops everything kept for the tab (closed, or its engine is gone).
pub fn forget(tab: &str) {
    TABS.lock().remove(tab);
}

/// A CDP event the engine forwarded for `tab` (see `FORWARDED_CDP_EVENTS`).
pub fn on_devtools_event(tab: &str, session: Option<&str>, method: &str, params: &Value) {
    let mut tabs = TABS.lock();
    let Some(state) = tabs.get_mut(tab) else {
        return;
    };
    match method {
        "Target.attachedToTarget" => {
            let Some(child) = params.get("sessionId").and_then(Value::as_str) else {
                return;
            };
            let info = &params["targetInfo"];
            // Workers and other targets are not frames.
            if info.get("type").and_then(Value::as_str) != Some("iframe") {
                return;
            }
            if state.sessions.len() >= MAX_SESSIONS {
                return;
            }
            state.sessions.insert(
                child.to_string(),
                ChildSession {
                    target_id: info
                        .get("targetId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    url: info
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    parent: session.map(str::to_string),
                },
            );
        }
        "Target.detachedFromTarget" => {
            let Some(child) = params.get("sessionId").and_then(Value::as_str) else {
                return;
            };
            let mut gone = vec![child.to_string()];
            while let Some(session) = gone.pop() {
                state.sessions.remove(&session);
                state.auto_attached.remove(&Some(session.clone()));
                state.network.enabled.remove(&Some(session.clone()));
                state.worlds.retain(|_, (world_session, _)| {
                    world_session.as_deref() != Some(session.as_str())
                });
                gone.extend(
                    state
                        .sessions
                        .iter()
                        .filter(|(_, child)| child.parent.as_deref() == Some(session.as_str()))
                        .map(|(id, _)| id.clone()),
                );
            }
        }
        "Input.dragIntercepted" => {
            state.drag = Some(params.get("data").cloned().unwrap_or(Value::Null))
        }
        method if method.starts_with("Network.") => state.network.record(session, method, params),
        _ => {}
    }
}

/// Auto-attaches the out-of-process iframes of `session` (flattened), once per session.
async fn ensure_auto_attach(tab: &str, session: Option<&str>) -> Result<(), BrowserError> {
    let key = session.map(str::to_string);
    if TABS
        .lock()
        .entry(tab.to_string())
        .or_default()
        .auto_attached
        .contains(&key)
    {
        return Ok(());
    }
    call_in(
        tab,
        session,
        "Target.setAutoAttach",
        json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }),
    )
    .await?;
    if let Some(state) = TABS.lock().get_mut(tab) {
        state.auto_attached.insert(key);
    }
    Ok(())
}

/// One frame of the page as the engine reports it.
#[derive(Debug, Clone)]
struct FrameInfo {
    id: String,
    parent_id: Option<String>,
    url: String,
    origin: String,
    session: Option<String>,
    owner_session: Option<String>,
    /// The root frame of a child session (an OOPIF).
    session_root: bool,
}

fn frame_origin(frame: &Value) -> String {
    frame
        .get("securityOrigin")
        .and_then(Value::as_str)
        .filter(|origin| !origin.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let url = frame.get("url").and_then(Value::as_str).unwrap_or_default();
            url::Url::parse(url)
                .map(|url| url.origin().ascii_serialization())
                .unwrap_or_default()
        })
}

fn collect_tree(
    node: &Value,
    session: Option<&str>,
    owner: Option<&str>,
    root: bool,
    out: &mut Vec<FrameInfo>,
) {
    if out.len() >= MAX_FRAMES {
        return;
    }
    let frame = &node["frame"];
    let Some(id) = frame.get("id").and_then(Value::as_str) else {
        return;
    };
    out.push(FrameInfo {
        id: id.to_string(),
        parent_id: frame
            .get("parentId")
            .and_then(Value::as_str)
            .map(str::to_string),
        url: frame
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        origin: frame_origin(frame),
        session: session.map(str::to_string),
        owner_session: if root {
            owner.map(str::to_string)
        } else {
            session.map(str::to_string)
        },
        session_root: root && session.is_some(),
    });
    for child in node
        .get("childFrames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect_tree(child, session, owner, false, out);
    }
}

/// Every frame of the page: the tab's own frame tree, then each child session's (walked as
/// they attach in bounded parallel BFS frontiers). The main frame comes first.
async fn frame_inventory(tab: &str) -> Result<Vec<FrameInfo>, BrowserError> {
    TABS.lock().entry(tab.to_string()).or_default();
    ensure_auto_attach(tab, None).await?;
    let mut frames: Vec<FrameInfo> = Vec::new();
    let mut seen: HashSet<Option<String>> = HashSet::from([None]);
    let mut frontier: Vec<Option<String>> = vec![None];
    let mut walked = 0usize;
    while !frontier.is_empty() && walked < MAX_SESSIONS {
        let take = frontier.len().min(MAX_SESSIONS - walked);
        let batch: Vec<Option<String>> = frontier.drain(..take).collect();
        walked += batch.len();
        let mut results: Vec<(
            usize,
            Option<String>,
            Option<String>,
            Result<Value, BrowserError>,
        )> = stream::iter(batch.into_iter().enumerate())
            .map(|(idx, session)| async move {
                let owner = session
                    .as_ref()
                    .and_then(|session| {
                        TABS.lock()
                            .get(tab)?
                            .sessions
                            .get(session)
                            .map(|child| child.parent.clone())
                    })
                    .flatten();
                if session.is_some() {
                    // A child session that cannot be walked (it detached meanwhile) is skipped.
                    if let Err(error) = ensure_auto_attach(tab, session.as_deref()).await {
                        return (idx, session, owner, Err(error));
                    }
                }
                let tree = call_in(tab, session.as_deref(), "Page.getFrameTree", json!({})).await;
                (idx, session, owner, tree)
            })
            .buffer_unordered(FRAME_CDP_CONCURRENCY)
            .collect()
            .await;
        results.sort_by_key(|(idx, _, _, _)| *idx);
        let mut next_frontier: Vec<Option<String>> = Vec::new();
        for (_, session, owner, tree) in results {
            let tree = match tree {
                Ok(tree) => tree,
                Err(error) if session.is_none() => return Err(error),
                Err(_) => continue,
            };
            collect_tree(
                &tree["frameTree"],
                session.as_deref(),
                owner.as_deref(),
                true,
                &mut frames,
            );
            let mut children: Vec<String> = TABS
                .lock()
                .get(tab)
                .map(|state| {
                    state
                        .sessions
                        .iter()
                        .filter(|(_, child)| child.parent == session)
                        .map(|(id, _)| id.clone())
                        .collect()
                })
                .unwrap_or_default();
            children.sort();
            for child in children {
                let key = Some(child);
                if seen.insert(key.clone()) {
                    next_frontier.push(key);
                }
            }
        }
        frontier = next_frontier;
    }
    // A frame listed by its parent's process and by its own session is kept once, as the root
    // of its own session (where scripts can run in it), with the parent the other listing named.
    let mut chosen: Vec<FrameInfo> = Vec::with_capacity(frames.len());
    for frame in frames {
        match chosen.iter_mut().find(|known| known.id == frame.id) {
            Some(known) if frame.session_root && !known.session_root => {
                let parent = known.parent_id.take();
                *known = frame;
                if known.parent_id.is_none() {
                    known.parent_id = parent;
                }
            }
            Some(known) => {
                if known.parent_id.is_none() {
                    known.parent_id = frame.parent_id;
                }
            }
            None => chosen.push(frame),
        }
    }
    Ok(chosen)
}

/// The URL a grant for this frame is checked against: its origin when the engine reported one.
fn grant_url(origin: &str, url: &str) -> String {
    if origin.contains("://") {
        format!("{origin}/")
    } else {
        url.to_string()
    }
}

fn key_name(number: u32) -> String {
    format!("f{number}")
}

/// The frame key of `frame_id`, assigned on first sight and kept for the tab.
fn key_for(state: &mut TabState, frame_id: &str) -> String {
    if let Some(number) = state.keys.get(frame_id) {
        return key_name(*number);
    }
    state.next_key += 1;
    state.keys.insert(frame_id.to_string(), state.next_key);
    key_name(state.next_key)
}

/// What the host's frame pass adds to an observe.
#[derive(Debug, Default)]
pub struct FrameObservation {
    /// Elements of the frames entered here, refs frame-qualified.
    pub elements: Vec<observe::ObservedElement>,
    /// Every frame of another origin than its parent: entered, or the typed reason it was not.
    pub frames: Vec<BrowserAutomationFrame>,
    /// Text-mode sections, one per entered frame.
    pub text: Vec<String>,
    pub truncated: bool,
}

/// Enters each frame of another origin than its parent and observes it in its own isolated
/// world (fanning out frame evaluations with bounded concurrency while assembling results in
/// deterministic inventory order). `max` bounds the elements added; `text` runs the text-mode
/// observe with that budget.
pub async fn observe_frames(
    tab: &str,
    max: u32,
    text: Option<u32>,
) -> Result<FrameObservation, BrowserError> {
    let inventory = frame_inventory(tab).await?;
    let origins: HashMap<&str, &str> = inventory
        .iter()
        .map(|frame| (frame.id.as_str(), frame.origin.as_str()))
        .collect();
    let main_id = inventory.first().map(|frame| frame.id.clone());
    let script = match text {
        Some(chars) => observe::observe_text_script(true, Some(chars)),
        None => observe::observe_script(true),
    };
    struct PendingFrame {
        key: String,
        entry: BrowserAutomationFrame,
        needs_eval: bool,
    }
    let mut pending: Vec<PendingFrame> = Vec::new();
    let mut eval_tasks: Vec<(usize, String, FrameRoute)> = Vec::new();
    for frame in &inventory {
        if Some(&frame.id) == main_id.as_ref() {
            continue;
        }
        // A frame of its parent's origin was entered by its parent's observe.
        let parent_origin = frame
            .parent_id
            .as_deref()
            .and_then(|parent| origins.get(parent).copied());
        if !frame.session_root
            && parent_origin == Some(frame.origin.as_str())
            && frame.origin != "null"
        {
            continue;
        }
        let key = {
            let mut tabs = TABS.lock();
            let state = tabs.entry(tab.to_string()).or_default();
            state.routes.insert(
                frame.id.clone(),
                FrameRoute {
                    frame_id: frame.id.clone(),
                    session: frame.session.clone(),
                    owner_session: frame.owner_session.clone(),
                    origin: frame.origin.clone(),
                    url: frame.url.clone(),
                },
            );
            key_for(state, &frame.id)
        };
        let mut entry = BrowserAutomationFrame {
            kind: "iframe".into(),
            title: String::new(),
            src: frame.url.clone(),
            entered: false,
            frame: None,
            origin: Some(frame.origin.clone()),
            reason: None,
        };
        if !frame_origin_granted(&grant_url(&frame.origin, &frame.url), GrantScope::Read) {
            entry.reason = Some(AutomationLimit::FrameGrantRequired);
            pending.push(PendingFrame {
                key,
                entry,
                needs_eval: false,
            });
            continue;
        }
        if max == 0 {
            pending.push(PendingFrame {
                key,
                entry,
                needs_eval: true,
            });
            continue;
        }
        let route = route_by_id(tab, &frame.id)?;
        let idx = pending.len();
        pending.push(PendingFrame {
            key,
            entry,
            needs_eval: true,
        });
        eval_tasks.push((idx, frame.id.clone(), route));
    }
    let eval_results = stream::iter(eval_tasks.into_iter())
        .map(|(idx, frame_id, route)| {
            let script = script.clone();
            async move {
                let res = eval_in_frame(tab, &route, &script)
                    .await
                    .and_then(|raw| observe::parse_observation(&raw));
                (idx, frame_id, res)
            }
        })
        .buffer_unordered(FRAME_CDP_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    let mut results_by_idx: HashMap<usize, _> = eval_results
        .into_iter()
        .map(|(idx, frame_id, res)| (idx, (frame_id, res)))
        .collect();
    let mut out = FrameObservation::default();
    let mut remaining = max;
    for (idx, mut item) in pending.into_iter().enumerate() {
        if !item.needs_eval {
            out.frames.push(item.entry);
            continue;
        }
        if remaining == 0 {
            out.truncated = true;
            out.frames.push(item.entry);
            continue;
        }
        let Some((frame_id, result)) = results_by_idx.remove(&idx) else {
            out.frames.push(item.entry);
            continue;
        };
        let observation = match result {
            Ok(observation) => observation,
            Err(error) => {
                tracing::debug!(%tab, frame = %frame_id, %error, "a cross-origin frame could not be observed");
                item.entry.reason = Some(AutomationLimit::FrameUnsupported);
                out.frames.push(item.entry);
                continue;
            }
        };
        item.entry.entered = true;
        item.entry.frame = Some(item.key.clone());
        out.truncated |= observation.truncated;
        for mut element in observation.elements {
            if remaining == 0 {
                out.truncated = true;
                break;
            }
            remaining -= 1;
            element.reference = observe::frame_ref(&item.key, &element.reference);
            out.elements.push(element);
        }
        if text.is_some() && !observation.text.is_empty() {
            out.text.push(format!(
                "[frame {}]\n{}\n[/frame]",
                item.key,
                prefix_text_refs(&observation.text, &item.key)
            ));
        }
        out.frames.push(item.entry);
        // Same-origin frames inside it that its observe entered.
        out.frames.extend(
            observation
                .frames
                .into_iter()
                .filter(|inner| inner.entered)
                .map(observe::PageFrame::into_frame),
        );
    }
    Ok(out)
}

/// Text-mode lines name refs as `[<ref>] role "name"`; in a frame's section they carry the
/// frame key, so they can be acted on.
fn prefix_text_refs(text: &str, key: &str) -> String {
    text.lines()
        .map(|line| {
            match line
                .strip_prefix('[')
                .and_then(|rest| rest.split_once("] "))
            {
                Some((reference, rest)) if reference.contains('.') => {
                    format!("[{}] {rest}", observe::frame_ref(key, reference))
                }
                _ => line.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn route_by_id(tab: &str, frame_id: &str) -> Result<FrameRoute, BrowserError> {
    TABS.lock()
        .get(tab)
        .and_then(|state| state.routes.get(frame_id).cloned())
        .ok_or(BrowserError::AutomationUnsupported(
            AutomationLimit::FrameGone,
        ))
}

fn route_by_key(tab: &str, key: &str) -> Result<FrameRoute, BrowserError> {
    let tabs = TABS.lock();
    let state = tabs.get(tab).ok_or(BrowserError::AutomationSnapshotStale)?;
    let frame_id = state
        .keys
        .iter()
        .find(|(_, number)| key_name(**number) == key)
        .map(|(id, _)| id.clone())
        .ok_or_else(|| BrowserError::AutomationTargetNotFound(format!("no frame {key}")))?;
    state
        .routes
        .get(&frame_id)
        .cloned()
        .ok_or(BrowserError::AutomationUnsupported(
            AutomationLimit::FrameGone,
        ))
}

/// The frame's isolated world, made once per document.
async fn frame_context(tab: &str, route: &FrameRoute) -> Result<i64, BrowserError> {
    if let Some((_, context)) = TABS
        .lock()
        .get(tab)
        .and_then(|state| state.worlds.get(&route.frame_id).cloned())
    {
        return Ok(context);
    }
    let world = call_in(
        tab,
        route.session.as_deref(),
        "Page.createIsolatedWorld",
        json!({ "frameId": route.frame_id, "worldName": WORLD_NAME }),
    )
    .await
    .map_err(|error| match error {
        // The frame navigated away or was removed since the observe.
        BrowserError::AutomationFailed(message) if message.contains("No frame") => {
            BrowserError::AutomationUnsupported(AutomationLimit::FrameGone)
        }
        other => other,
    })?;
    let context = world
        .get("executionContextId")
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            BrowserError::AutomationFailed("Page.createIsolatedWorld returned no context".into())
        })?;
    if let Some(state) = TABS.lock().get_mut(tab) {
        state
            .worlds
            .insert(route.frame_id.clone(), (route.session.clone(), context));
    }
    Ok(context)
}

/// Evaluates an agent script in the frame's isolated world; a world the frame's last
/// navigation destroyed is replaced once, anything else is returned (an act never runs twice).
async fn eval_in_frame(
    tab: &str,
    route: &FrameRoute,
    script: &str,
) -> Result<String, BrowserError> {
    let mut replaced = false;
    loop {
        let context = frame_context(tab, route).await?;
        let mut params = cdp::evaluate_params(script);
        params["contextId"] = json!(context);
        match call_in(tab, route.session.as_deref(), "Runtime.evaluate", params).await {
            Ok(result) => return cdp::evaluate_result(&result),
            Err(BrowserError::AutomationFailed(message))
                if !replaced && cdp::is_lost_context(&message) =>
            {
                if let Some(state) = TABS.lock().get_mut(tab) {
                    state.worlds.remove(&route.frame_id);
                }
                replaced = true;
            }
            Err(error) => return Err(error),
        }
    }
}

/// The top-left of the frame's viewport in the page's (main frame's) viewport: its owner
/// element's content box, plus the same for each out-of-process ancestor.
async fn frame_offset(tab: &str, route: &FrameRoute) -> Result<(f64, f64), BrowserError> {
    let mut offset = (0.0, 0.0);
    let mut current = route.clone();
    for _ in 0..MAX_FRAME_DEPTH {
        let owner = call_in(
            tab,
            current.owner_session.as_deref(),
            "DOM.getFrameOwner",
            json!({ "frameId": current.frame_id }),
        )
        .await?;
        let node = owner
            .get("backendNodeId")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                BrowserError::AutomationFailed("the frame has no owner element".into())
            })?;
        let model = call_in(
            tab,
            current.owner_session.as_deref(),
            "DOM.getBoxModel",
            json!({ "backendNodeId": node }),
        )
        .await?;
        let content = model.pointer("/model/content").and_then(Value::as_array);
        let (Some(x), Some(y)) = (
            content
                .and_then(|quad| quad.first())
                .and_then(Value::as_f64),
            content.and_then(|quad| quad.get(1)).and_then(Value::as_f64),
        ) else {
            return Err(BrowserError::AutomationFailed(
                "the frame's owner element has no box".into(),
            ));
        };
        offset.0 += x;
        offset.1 += y;
        // Box coordinates are relative to the owner session's root frame; an out-of-process
        // root adds its own offset.
        let Some(owner_session) = current.owner_session.clone() else {
            return Ok(offset);
        };
        let root_id = TABS
            .lock()
            .get(tab)
            .and_then(|state| {
                state
                    .sessions
                    .get(&owner_session)
                    .map(|child| child.target_id.clone())
            })
            .ok_or(BrowserError::AutomationUnsupported(
                AutomationLimit::FrameGone,
            ))?;
        current = route_by_id(tab, &root_id)?;
    }
    Err(BrowserError::AutomationFailed(
        "frames nest too deep".into(),
    ))
}

/// The frame a frame-qualified ref names, checked against the frame origin's own grant.
fn frame_for_act(tab: &str, key: &str, scope: GrantScope) -> Result<FrameRoute, BrowserError> {
    let route = route_by_key(tab, key)?;
    if !frame_origin_granted(&grant_url(&route.origin, &route.url), scope) {
        return Err(BrowserError::AutomationUnsupported(
            AutomationLimit::FrameGrantRequired,
        ));
    }
    Ok(route)
}

/// The page viewport point a trusted click on `reference` lands on (`None` when its element
/// has no box or something covers it), for a main-frame or frame-qualified ref.
pub async fn point_for_ref(
    tab: &str,
    reference: &str,
    expect: &str,
) -> Result<Option<(f64, f64)>, BrowserError> {
    match observe::split_frame_ref(reference) {
        (Some(key), inner) => {
            let route = frame_for_act(tab, key, GrantScope::Interact)?;
            let raw =
                eval_in_frame(tab, &route, &observe::point_script(inner, expect, true)).await?;
            let Some((x, y)) = observe::parse_point(&raw)? else {
                return Ok(None);
            };
            let (dx, dy) = frame_offset(tab, &route).await?;
            Ok(Some((x + dx, y + dy)))
        }
        (None, _) => {
            let raw = super::cef_backend::eval_isolated(
                tab,
                &observe::point_script(reference, expect, true),
            )
            .await?;
            observe::parse_point(&raw)
        }
    }
}

/// The bounding rect of `reference` in the page's coordinates (translating through any
/// out-of-process ancestor frame offsets), checking frame grants and element fingerprint.
pub async fn rect_for_ref(
    tab: &str,
    reference: &str,
    expect: Option<&str>,
) -> Result<observe::ObservedRect, BrowserError> {
    match observe::split_frame_ref(reference) {
        (Some(key), inner) => {
            let route = frame_for_act(tab, key, GrantScope::Read)?;
            let raw = eval_in_frame(
                tab,
                &route,
                &observe::rect_script(inner, expect, true),
            )
            .await?;
            let mut rect = observe::parse_rect(&raw)?;
            let (dx, dy) = frame_offset(tab, &route).await?;
            rect.x += dx;
            rect.y += dy;
            rect.page_x += dx;
            rect.page_y += dy;
            Ok(rect)
        }
        (None, _) => {
            let raw = super::cef_backend::eval_isolated(
                tab,
                &observe::rect_script(reference, expect, true),
            )
            .await?;
            observe::parse_rect(&raw)
        }
    }
}

/// Fills or types a RAM-only secret into an element inside a cross-origin frame's isolated world.
pub async fn secret_fill_in_frame(
    tab: &str,
    key: &str,
    inner: &str,
    expect: &str,
    mode: crate::browser_cli::SecretFillMode,
    secret_value: &str,
) -> Result<(), BrowserError> {
    let route = frame_for_act(tab, key, GrantScope::Interact)?;
    // Enforce `eval_blocks_vault` against the target iframe's own origin before any secret
    // reaches its isolated world (even if the top frame had no eval grant).
    if super::runtime::check_eval_blocks_secret(&grant_url(&route.origin, &route.url)).is_err() {
        return Err(BrowserError::Authority(
            super::protocol::AuthorityError::CredentialBlocked,
        ));
    }
    let script = match mode {
        crate::browser_cli::SecretFillMode::Fill => {
            observe::secret_fill_script(inner, expect, secret_value)
        }
        crate::browser_cli::SecretFillMode::Type => {
            observe::secret_type_script(inner, expect, secret_value)
        }
    };
    recheck_act(tab)?;
    let raw = eval_in_frame(tab, &route, script.as_str())
        .await
        .map_err(|err| super::secrets::scrub_browser_error(err, secret_value))?;
    observe::parse_act(&raw).map_err(|err| super::secrets::scrub_browser_error(err, secret_value))
}

/// An element action on a ref of a frame the host entered: trusted clicks at the translated
/// point, trusted text into the element once it holds the focus, the page-side action for the
/// rest. Mouse and key input go to the tab's own session, which routes them to the frame.
pub async fn act_in_frame(
    tab: &str,
    key: &str,
    inner: &str,
    action: &BrowserAutomationAction,
    expect: &str,
) -> Result<(), BrowserError> {
    let route = frame_for_act(tab, key, GrantScope::Interact)?;
    let clicks = match action {
        BrowserAutomationAction::Click { .. } => Some(1),
        BrowserAutomationAction::Dblclick { .. } => Some(2),
        _ => None,
    };
    if let Some(clicks) = clicks {
        recheck_act(tab)?;
        let raw = eval_in_frame(tab, &route, &observe::point_script(inner, expect, true)).await?;
        if let Some((x, y)) = observe::parse_point(&raw)? {
            let (dx, dy) = frame_offset(tab, &route).await?;
            recheck_act(tab)?;
            let hidden = super::cef_backend::trusted_input_gate(tab).await?;
            for event in cdp::click_events(x + dx, y + dy, clicks, hidden) {
                recheck_act(tab)?;
                call_in(tab, None, "Input.dispatchMouseEvent", event).await?;
            }
            return Ok(());
        }
    }
    if let BrowserAutomationAction::Type { text, .. } = action {
        recheck_act(tab)?;
        observe::parse_act(
            &eval_in_frame(
                tab,
                &route,
                &observe::credential_check_script(inner, expect),
            )
            .await?,
        )?;
        recheck_act(tab)?;
        observe::parse_act(
            &eval_in_frame(tab, &route, &observe::focus_bind_script(inner, expect)).await?,
        )?;
        recheck_act(tab)?;
        call_in(tab, None, "Input.insertText", json!({ "text": text })).await?;
        return Ok(());
    }
    let inner_action = observe::with_reference(action, inner)
        .ok_or_else(|| BrowserError::AutomationFailed("the action addresses no element".into()))?;
    let script = observe::act_script(&inner_action, expect, true)
        .ok_or_else(|| BrowserError::AutomationFailed("the action addresses no element".into()))?;
    recheck_act(tab)?;
    observe::parse_act(&eval_in_frame(tab, &route, &script).await?)
}

// ---------------------------------------------------------------------------------------------
// Network log
// ---------------------------------------------------------------------------------------------

/// Requests kept per tab; the oldest go first.
pub const NETWORK_CAPACITY: usize = 500;
/// Entries `network list` returns when the caller names no limit.
pub const DEFAULT_NETWORK_LIST: usize = 100;
/// Body bytes `network body` returns by default, and the most it ever returns.
pub const DEFAULT_BODY_BYTES: usize = 64 * 1024;
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// One request as the log keeps it (unredacted; redacted when listed).
#[derive(Debug, Clone, Default)]
struct RequestRecord {
    session: Option<String>,
    id: String,
    url: String,
    method: String,
    resource_type: Option<String>,
    status: Option<u16>,
    mime_type: Option<String>,
    wall_ms: Option<f64>,
    started: Option<f64>,
    duration_ms: Option<f64>,
    encoded_bytes: Option<u64>,
    failed: Option<String>,
    finished: bool,
    request_headers: Map<String, Value>,
    response_headers: Map<String, Value>,
}

#[derive(Default)]
struct NetworkLog {
    enabled: HashSet<Option<String>>,
    records: VecDeque<RequestRecord>,
    /// Maps `(session, request_id)` to sequence number (`base_seq + ring_index`) for O(1) lookup.
    index: HashMap<(Option<String>, String), u64>,
    base_seq: u64,
    dropped: u64,
    generation: u64,
}

fn headers(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

impl NetworkLog {
    fn find(&mut self, session: Option<&str>, id: &str) -> Option<&mut RequestRecord> {
        let key = (session.map(str::to_string), id.to_string());
        let seq = *self.index.get(&key)?;
        let idx = usize::try_from(seq.checked_sub(self.base_seq)?).ok()?;
        let record = self.records.get_mut(idx)?;
        if record.id == id && record.session.as_deref() == session {
            Some(record)
        } else {
            None
        }
    }

    fn record(&mut self, session: Option<&str>, method: &str, params: &Value) {
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return;
        };
        match method {
            "Network.requestWillBeSent" => {
                // A redirect reuses the id: the hop it ends is completed with its response.
                if let Some(redirect) = params.get("redirectResponse") {
                    if let Some(previous) = self.find(session, id) {
                        previous.status = redirect
                            .get("status")
                            .and_then(Value::as_u64)
                            .and_then(|s| u16::try_from(s).ok());
                        previous.response_headers = headers(&redirect["headers"]);
                        previous.finished = true;
                    }
                }
                let request = &params["request"];
                if self.records.len() >= NETWORK_CAPACITY {
                    if let Some(evicted) = self.records.pop_front() {
                        let evicted_seq = self.base_seq;
                        let evicted_key = (evicted.session, evicted.id);
                        if self.index.get(&evicted_key) == Some(&evicted_seq) {
                            self.index.remove(&evicted_key);
                        }
                        self.base_seq = self.base_seq.wrapping_add(1);
                    }
                    self.dropped += 1;
                }
                let seq = self.base_seq.wrapping_add(self.records.len() as u64);
                let session_owned = session.map(str::to_string);
                self.index
                    .insert((session_owned.clone(), id.to_string()), seq);
                self.records.push_back(RequestRecord {
                    session: session_owned,
                    id: id.to_string(),
                    url: request
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    method: request
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("GET")
                        .to_string(),
                    resource_type: params
                        .get("type")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    wall_ms: params
                        .get("wallTime")
                        .and_then(Value::as_f64)
                        .map(|seconds| seconds * 1000.0),
                    started: params.get("timestamp").and_then(Value::as_f64),
                    request_headers: headers(&request["headers"]),
                    ..RequestRecord::default()
                });
                self.generation = self.generation.wrapping_add(1);
            }
            "Network.responseReceived" => {
                if let Some(record) = self.find(session, id) {
                    let response = &params["response"];
                    record.status = response
                        .get("status")
                        .and_then(Value::as_u64)
                        .and_then(|s| u16::try_from(s).ok());
                    record.mime_type = response
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    record.response_headers = headers(&response["headers"]);
                    if let Some(kind) = params.get("type").and_then(Value::as_str) {
                        record.resource_type = Some(kind.to_string());
                    }
                    self.generation = self.generation.wrapping_add(1);
                }
            }
            "Network.loadingFinished" | "Network.loadingFailed" => {
                if let Some(record) = self.find(session, id) {
                    record.finished = true;
                    if let (Some(start), Some(end)) = (
                        record.started,
                        params.get("timestamp").and_then(Value::as_f64),
                    ) {
                        record.duration_ms = Some(((end - start) * 1000.0).max(0.0));
                    }
                    record.encoded_bytes = params
                        .get("encodedDataLength")
                        .and_then(Value::as_f64)
                        .map(|bytes| bytes as u64);
                    if method == "Network.loadingFailed" {
                        let error = params
                            .get("errorText")
                            .and_then(Value::as_str)
                            .unwrap_or("failed");
                        let canceled = params
                            .get("canceled")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        record.failed = Some(if canceled {
                            "canceled".to_string()
                        } else {
                            error.to_string()
                        });
                    }
                    self.generation = self.generation.wrapping_add(1);
                }
            }
            _ => {}
        }
    }
}

/// Returns a monotonic counter incremented on every network ring mutation for `tab`.
/// Callers polling `network_list` can skip redundant ring clones and redaction when unchanged.
pub fn network_generation(tab: &str) -> u64 {
    TABS.lock()
        .get(tab)
        .map(|state| state.network.generation)
        .unwrap_or(0)
}

/// One request as `network list` reports it: URL and headers redacted (credentials, cookies and
/// secret-named parameters never leave the host).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkEntry {
    pub id: String,
    pub url: String,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Wall-clock start, milliseconds since the Unix epoch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    /// Bytes received over the wire (encoded).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    pub finished: bool,
    /// Made by a frame in another process (its frame's origin was granted).
    pub from_frame: bool,
    pub request_headers: Map<String, Value>,
    pub response_headers: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkListing {
    pub entries: Vec<NetworkEntry>,
    /// Requests the ring dropped since recording started.
    pub dropped: u64,
    /// Requests of frames whose origin has no read grant, left out.
    pub withheld: usize,
    /// Recording started with this call (the log holds nothing from before it).
    pub started_now: bool,
}

/// Starts recording in the tab and every child session not yet recording (fanning out child
/// `Network.enable` calls with bounded concurrency). Returns whether the tab's own session
/// started now.
async fn ensure_network(tab: &str) -> Result<bool, BrowserError> {
    require(tab, FEATURE_CDP_EVENTS)?;
    TABS.lock().entry(tab.to_string()).or_default();
    let mut sessions: Vec<Option<String>> = vec![None];
    if supports(tab, FEATURE_CDP_SESSIONS) {
        ensure_auto_attach(tab, None).await?;
        if let Some(state) = TABS.lock().get(tab) {
            sessions.extend(state.sessions.keys().cloned().map(Some));
        }
    }
    let to_enable: Vec<Option<String>> = {
        let tabs = TABS.lock();
        let state = tabs.get(tab);
        sessions
            .into_iter()
            .filter(|session| !state.is_some_and(|state| state.network.enabled.contains(session)))
            .collect()
    };
    if to_enable.is_empty() {
        return Ok(false);
    }
    let results: Vec<(Option<String>, Result<Value, BrowserError>)> =
        stream::iter(to_enable.into_iter())
            .map(|session| async move {
                let res = call_in(tab, session.as_deref(), "Network.enable", json!({})).await;
                (session, res)
            })
            .buffer_unordered(FRAME_CDP_CONCURRENCY)
            .collect()
            .await;
    let mut started_now = false;
    let mut main_err: Option<BrowserError> = None;
    let mut tabs = TABS.lock();
    let mut state = tabs.get_mut(tab);
    for (session, result) in results {
        match result {
            Ok(_) => {
                started_now |= session.is_none();
                if let Some(state) = state.as_mut() {
                    state.network.enabled.insert(session);
                }
            }
            Err(error) if session.is_none() => main_err = Some(error),
            // A child session that went away meanwhile.
            Err(_) => {}
        }
    }
    drop(tabs);
    if let Some(error) = main_err {
        return Err(error);
    }
    Ok(started_now)
}

/// The origin of the child session a request came from, for its grant check.
fn session_grant_url(state: &TabState, session: &str) -> Option<String> {
    let child = state.sessions.get(session)?;
    let origin = url::Url::parse(&child.url)
        .ok()?
        .origin()
        .ascii_serialization();
    Some(grant_url(&origin, &child.url))
}

/// The most recent requests (`limit`, at most [`NETWORK_CAPACITY`]), oldest first. Recording
/// starts with the first call on a tab; `clear` empties the log after reading it.
///
/// Slices to at most `limit` raw records while holding `TABS` and runs all secret redaction
/// outside the global mutex so other tabs' CDP event ingestion is never blocked.
pub async fn network_list(
    tab: &str,
    limit: Option<usize>,
    clear: bool,
) -> Result<NetworkListing, BrowserError> {
    let started_now = ensure_network(tab).await?;
    let limit = limit
        .unwrap_or(DEFAULT_NETWORK_LIST)
        .clamp(1, NETWORK_CAPACITY);
    let (raw_newest_first, dropped, withheld) = {
        let mut tabs = TABS.lock();
        let state = tabs
            .get_mut(tab)
            .ok_or_else(|| BrowserError::NotFound(tab.to_string()))?;
        let mut withheld = 0usize;
        let mut granted: HashMap<String, bool> = HashMap::new();
        let mut selected: Vec<RequestRecord> = Vec::with_capacity(limit);
        for record in state.network.records.iter().rev() {
            if let Some(session) = record.session.as_deref() {
                let allowed = *granted.entry(session.to_string()).or_insert_with(|| {
                    session_grant_url(state, session)
                        .is_some_and(|url| frame_origin_granted(&url, GrantScope::Read))
                });
                if !allowed {
                    withheld += 1;
                    continue;
                }
            }
            if selected.len() < limit {
                selected.push(record.clone());
            }
        }
        let dropped = state.network.dropped;
        if clear {
            state.network.records.clear();
            state.network.index.clear();
            state.network.base_seq = 0;
            state.network.dropped = 0;
            state.network.generation = state.network.generation.wrapping_add(1);
        }
        (selected, dropped, withheld)
    };
    let entries: Vec<NetworkEntry> = raw_newest_first
        .into_iter()
        .rev()
        .map(|record| NetworkEntry {
            id: record.id,
            url: redact::redact_url(&record.url),
            method: record.method,
            resource_type: record.resource_type,
            status: record.status,
            mime_type: record.mime_type,
            started_ms: record.wall_ms,
            duration_ms: record.duration_ms,
            size: record.encoded_bytes,
            failed: record.failed,
            finished: record.finished,
            from_frame: record.session.is_some(),
            request_headers: redact::redact_headers(&record.request_headers),
            response_headers: redact::redact_headers(&record.response_headers),
        })
        .collect();
    Ok(NetworkListing {
        entries,
        dropped,
        withheld,
        started_now,
    })
}

/// A response body `network body` returns, cut at the byte cap.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkBody {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// `body` is base64 (a binary response).
    pub base64: bool,
    pub body: String,
    /// Bytes of the whole body.
    pub size: usize,
    pub truncated: bool,
}

/// The body of a logged response, at most `max_bytes` (default [`DEFAULT_BODY_BYTES`], at most
/// [`MAX_BODY_BYTES`]). A text body is redacted like observed text. A request of a frame in
/// another process needs an eval grant on that frame's origin too.
pub async fn network_body(
    tab: &str,
    request_id: &str,
    max_bytes: Option<usize>,
) -> Result<NetworkBody, BrowserError> {
    require(tab, FEATURE_CDP_EVENTS)?;
    let max = max_bytes
        .unwrap_or(DEFAULT_BODY_BYTES)
        .clamp(1, MAX_BODY_BYTES);
    let (session, mime_type) = {
        let tabs = TABS.lock();
        let state = tabs
            .get(tab)
            .ok_or_else(|| BrowserError::AutomationTargetNotFound(request_id.to_string()))?;
        let record = state
            .network
            .records
            .iter()
            .rev()
            .find(|record| record.id == request_id)
            .ok_or_else(|| BrowserError::AutomationTargetNotFound(request_id.to_string()))?;
        if let Some(session) = record.session.as_deref() {
            let granted = session_grant_url(state, session)
                .is_some_and(|url| frame_origin_granted(&url, GrantScope::Eval));
            if !granted {
                return Err(BrowserError::AutomationUnsupported(
                    AutomationLimit::FrameGrantRequired,
                ));
            }
        }
        (record.session.clone(), record.mime_type.clone())
    };
    let result = call_in(
        tab,
        session.as_deref(),
        "Network.getResponseBody",
        json!({ "requestId": request_id }),
    )
    .await?;
    let body = result
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let base64 = result
        .get("base64Encoded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if base64 {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(body)
            .map_err(|error| BrowserError::AutomationFailed(format!("response body: {error}")))?;
        let size = bytes.len();
        let kept = &bytes[..size.min(max)];
        return Ok(NetworkBody {
            id: request_id.to_string(),
            mime_type,
            base64: true,
            body: base64::engine::general_purpose::STANDARD.encode(kept),
            size,
            truncated: size > max,
        });
    }
    let size = body.len();
    let mut end = size.min(max);
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    Ok(NetworkBody {
        id: request_id.to_string(),
        mime_type,
        base64: false,
        body: redact::redact_text(&body[..end]).into_owned(),
        size,
        truncated: size > max,
    })
}

// ---------------------------------------------------------------------------------------------
// Drag
// ---------------------------------------------------------------------------------------------

/// Pointer moves between the press and the release, so a page sees a drag and not a jump.
const DRAG_STEPS: u32 = 8;
/// How long the engine may take to report a drag it intercepted after the last move.
const DRAG_INTERCEPT_WAIT: Duration = Duration::from_millis(150);

async fn resolve_end(tab: &str, end: &DragEnd) -> Result<(f64, f64), BrowserError> {
    match end {
        DragEnd::Point { x, y } => {
            if !x.is_finite() || !y.is_finite() || *x < 0.0 || *y < 0.0 {
                return Err(BrowserError::AutomationFailed(
                    "drag points must be finite and non-negative".into(),
                ));
            }
            Ok((*x, *y))
        }
        DragEnd::Element { reference, expect } => {
            point_for_ref(tab, reference, expect).await?.ok_or_else(|| {
                BrowserError::AutomationFailed(format!(
                    "{reference} has no visible point to drag to or from"
                ))
            })
        }
    }
}

fn mouse(kind: &str, (x, y): (f64, f64), buttons: u32) -> Value {
    let mut event = json!({ "type": kind, "x": x, "y": y, "button": "left", "buttons": buttons });
    if kind != "mouseMoved" {
        event["clickCount"] = json!(1);
    } else if buttons == 0 {
        event["button"] = json!("none");
    }
    event
}

/// The trusted input of a drag from `from` to `to`: press, moves, release, with HTML5
/// drag-and-drop delivered through `Input.dispatchDragEvent` when the page started one (the
/// engine intercepts it instead of running a native drag loop). Returns whether the page
/// started an HTML5 drag.
pub async fn drag(tab: &str, from: &DragEnd, to: &DragEnd) -> Result<bool, BrowserError> {
    require(tab, FEATURE_CDP_EVENTS)?;
    // The target first: resolving the source last leaves it scrolled into view for the press.
    let end = resolve_end(tab, to).await?;
    let start = resolve_end(tab, from).await?;
    TABS.lock().entry(tab.to_string()).or_default().drag = None;
    recheck_act(tab)?;
    call_in(
        tab,
        None,
        "Input.setInterceptDrags",
        json!({ "enabled": true }),
    )
    .await?;
    let outcome = drag_input(tab, start, end).await;
    // Interception goes off whatever happened, so the person's own drags work again.
    let restored = call_in(
        tab,
        None,
        "Input.setInterceptDrags",
        json!({ "enabled": false }),
    )
    .await;
    let html5 = outcome?;
    restored?;
    Ok(html5)
}

async fn drag_input(tab: &str, start: (f64, f64), end: (f64, f64)) -> Result<bool, BrowserError> {
    let mut events = vec![
        mouse("mouseMoved", start, 0),
        mouse("mousePressed", start, 1),
    ];
    for step in 1..=DRAG_STEPS {
        let t = f64::from(step) / f64::from(DRAG_STEPS);
        events.push(mouse(
            "mouseMoved",
            (
                start.0 + (end.0 - start.0) * t,
                start.1 + (end.1 - start.1) * t,
            ),
            1,
        ));
    }
    for event in events {
        recheck_act(tab)?;
        call_in(tab, None, "Input.dispatchMouseEvent", event).await?;
    }
    let deadline = tokio::time::Instant::now() + DRAG_INTERCEPT_WAIT;
    let data = loop {
        let data = TABS.lock().get_mut(tab).and_then(|state| state.drag.take());
        if data.is_some() || tokio::time::Instant::now() >= deadline {
            break data;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let html5 = data.is_some();
    if let Some(data) = data {
        for kind in ["dragEnter", "dragOver", "drop"] {
            recheck_act(tab)?;
            call_in(
                tab,
                None,
                "Input.dispatchDragEvent",
                json!({ "type": kind, "x": end.0, "y": end.1, "data": data }),
            )
            .await?;
        }
    }
    recheck_act(tab)?;
    call_in(
        tab,
        None,
        "Input.dispatchMouseEvent",
        mouse("mouseReleased", end, 0),
    )
    .await?;
    Ok(html5)
}

// ---------------------------------------------------------------------------------------------
// Viewport and device emulation
// ---------------------------------------------------------------------------------------------

/// Largest emulated width or height, CSS pixels.
pub const MAX_VIEWPORT_SIDE: u32 = 10_000;

/// Refuses an override Chromium would reject or misapply, before anything is sent.
pub fn validate_viewport(viewport: &ViewportOverride) -> Result<(), BrowserError> {
    let side = 1..=MAX_VIEWPORT_SIDE;
    if !side.contains(&viewport.width) || !side.contains(&viewport.height) {
        return Err(BrowserError::AutomationFailed(format!(
            "viewport width and height must be 1 to {MAX_VIEWPORT_SIDE}"
        )));
    }
    if let Some(scale) = viewport.device_scale_factor {
        if !(scale.is_finite() && scale > 0.0 && scale <= 10.0) {
            return Err(BrowserError::AutomationFailed(
                "device scale factor must be above 0 and at most 10".into(),
            ));
        }
    }
    if let Some(agent) = &viewport.user_agent {
        if agent.trim().is_empty() || agent.len() > 512 || agent.chars().any(char::is_control) {
            return Err(BrowserError::AutomationFailed(
                "user agent must be 1 to 512 characters without control characters".into(),
            ));
        }
    }
    Ok(())
}

/// Emulates a device in the tab until [`viewport_reset`] (or the engine restarts): its viewport,
/// pixel ratio, mobile layout, touch input and optionally user agent. The page relays out; the
/// pane keeps its size.
pub async fn viewport_set(tab: &str, viewport: &ViewportOverride) -> Result<(), BrowserError> {
    validate_viewport(viewport)?;
    recheck_act(tab)?;
    call_in(
        tab,
        None,
        "Emulation.setDeviceMetricsOverride",
        json!({
            "width": viewport.width,
            "height": viewport.height,
            "deviceScaleFactor": viewport.device_scale_factor.unwrap_or(0.0),
            "mobile": viewport.mobile,
        }),
    )
    .await?;
    recheck_act(tab)?;
    call_in(
        tab,
        None,
        "Emulation.setTouchEmulationEnabled",
        json!({ "enabled": viewport.touch, "maxTouchPoints": if viewport.touch { 5 } else { 1 } }),
    )
    .await?;
    if let Some(agent) = &viewport.user_agent {
        recheck_act(tab)?;
        call_in(
            tab,
            None,
            "Emulation.setUserAgentOverride",
            json!({ "userAgent": agent }),
        )
        .await?;
        TABS.lock()
            .entry(tab.to_string())
            .or_default()
            .user_agent_overridden = true;
    }
    Ok(())
}

/// Ends the tab's device emulation: the pane's own viewport, no touch emulation, and the
/// engine's own user agent (an empty override clears it).
pub async fn viewport_reset(tab: &str) -> Result<(), BrowserError> {
    recheck_act(tab)?;
    call_in(tab, None, "Emulation.clearDeviceMetricsOverride", json!({})).await?;
    recheck_act(tab)?;
    call_in(
        tab,
        None,
        "Emulation.setTouchEmulationEnabled",
        json!({ "enabled": false }),
    )
    .await?;
    let overridden = TABS
        .lock()
        .get(tab)
        .is_some_and(|state| state.user_agent_overridden);
    if overridden {
        recheck_act(tab)?;
        call_in(
            tab,
            None,
            "Emulation.setUserAgentOverride",
            json!({ "userAgent": "" }),
        )
        .await?;
        if let Some(state) = TABS.lock().get_mut(tab) {
            state.user_agent_overridden = false;
        }
    }
    Ok(())
}

/// Emulates CSS media type and media features (`prefers-color-scheme`, `prefers-reduced-motion`)
/// on `tab` via CDP `Emulation.setEmulatedMedia`. `reset: true` clears all overrides.
pub async fn emulate_media(
    tab: &str,
    media: Option<&str>,
    color_scheme: Option<&str>,
    reduced_motion: Option<&str>,
    reset: bool,
) -> Result<(), BrowserError> {
    let params = cdp::emulate_media_params(media, color_scheme, reduced_motion, reset)?;
    recheck_act(tab)?;
    call_in(tab, None, "Emulation.setEmulatedMedia", params).await?;
    Ok(())
}

#[cfg(test)]
mod secret_fill_frame_tests {
    use super::super::fake_cdp::{FakeCdp, Reply};
    use super::super::runtime::{with_state_for_test, ADMITTED_CONTROLLER};
    use super::super::{ApprovalResolution, ControllerId};
    use super::*;
    use std::time::Instant;

    #[tokio::test]
    async fn secret_fill_in_frame_blocks_when_iframe_origin_has_eval_grant() {
        const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
        const IFRAME_ORIGIN: &str = "https://iframe-eval.test";

        let cdp = FakeCdp::start("secret-fill-frame-eval-block", |_, _| Reply::Ok(json!({})));
        {
            let mut tabs = TABS.lock();
            let state = tabs.entry(cdp.tab.clone()).or_default();
            state.keys.insert("F2".into(), 1);
            state.routes.insert(
                "F2".into(),
                FrameRoute {
                    frame_id: "F2".into(),
                    session: Some("S1".into()),
                    owner_session: None,
                    url: "https://iframe-eval.test/login".into(),
                    origin: IFRAME_ORIGIN.into(),
                },
            );
        }

        let controller = with_state_for_test(|state| {
            let now = Instant::now();
            let id = ControllerId::generate();
            let pairing = state.request_pairing(id, "iframe-eval-qa", SECRET, now).unwrap();
            state
                .resolve(pairing, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            let grant = state
                .request_origin_grant(
                    id,
                    IFRAME_ORIGIN,
                    &[GrantScope::Interact, GrantScope::Eval],
                    now,
                )
                .unwrap();
            state
                .resolve(grant, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            id
        });

        let result = ADMITTED_CONTROLLER
            .scope(
                controller,
                secret_fill_in_frame(
                    &cdp.tab,
                    "f1",
                    "d.1",
                    "input\ntextbox\n",
                    crate::browser_cli::SecretFillMode::Fill,
                    "super-secret-value",
                ),
            )
            .await;

        assert!(
            matches!(
                result,
                Err(BrowserError::Authority(
                    super::protocol::AuthorityError::CredentialBlocked
                ))
            ),
            "expected CredentialBlocked when iframe origin holds eval grant, got {result:?}"
        );
        assert!(
            cdp.methods().is_empty(),
            "secret must never be dispatched to CDP when blocked by eval_blocks_vault"
        );
    }
}

#[cfg(test)]
mod tests;
