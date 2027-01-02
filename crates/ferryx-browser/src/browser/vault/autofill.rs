//! Engine-neutral autofill: the capture envelope the isolated-world script posts, the save
//! prompts it turns into, and the fill script. Both engines feed the same functions: the system
//! webview through the trusted bridge, the Chromium engine through `Event::FormSubmitted`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::origin::{credential_origin_matches, origin_of_page, CredentialOrigin};
use super::store::{SaveKind, VaultCredential, VaultError, VaultItemSummary, VaultStore};

/// Envelope kind the capture script posts.
pub const FORM_SUBMITTED_KIND: &str = "formSubmitted";
/// Tauri event carrying a [`VaultSavePrompt`].
pub const BROWSER_VAULT_SAVE_PROMPT_EVENT: &str = "browser_vault_save_prompt";
const MAX_ENVELOPE_BYTES: usize = 8 * 1024;
const PROMPT_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_PENDING: usize = 16;

/// What the capture script posted. Every field is re-validated here.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CaptureEnvelope {
    v: u32,
    kind: String,
    origin: String,
    #[serde(default)]
    username: String,
    password: String,
}

/// A submitted login, after validation.
pub struct SubmittedLogin {
    pub origin: CredentialOrigin,
    pub username: Zeroizing<String>,
    pub password: Zeroizing<String>,
}

/// Whether `raw` is a capture envelope at all (cheap pre-check before the full parse).
pub fn is_capture_envelope(raw: &str) -> bool {
    raw.len() <= MAX_ENVELOPE_BYTES && raw.contains("\"formSubmitted\"")
}

/// Parses a capture envelope and binds it to the tab: the origin the script saw must be the
/// origin of the page the host believes the tab shows. Anything else is dropped.
pub fn parse_submission(raw: &str, page_url: &str) -> Option<SubmittedLogin> {
    if raw.len() > MAX_ENVELOPE_BYTES {
        return None;
    }
    let envelope: CaptureEnvelope = serde_json::from_str(raw).ok()?;
    if envelope.v != 1 || envelope.kind != FORM_SUBMITTED_KIND || envelope.password.is_empty() {
        return None;
    }
    let page = origin_of_page(page_url).ok()?;
    let claimed = origin_of_page(&envelope.origin).ok()?;
    if page != claimed {
        return None;
    }
    Some(SubmittedLogin {
        origin: page,
        username: Zeroizing::new(envelope.username.trim().to_string()),
        password: Zeroizing::new(envelope.password),
    })
}

/// Shown to the user: never the password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultSavePrompt {
    pub browser_id: String,
    pub prompt_id: String,
    pub origin: String,
    pub username: String,
    pub update: bool,
}

struct Pending {
    browser_id: String,
    login: SubmittedLogin,
    created: Instant,
    /// A Save is running for this prompt (waiting on the broker's presence check).
    saving: bool,
}

/// Submitted logins waiting for the user's Save / Not now.
///
/// The entries lock is a leaf held only for map updates, never across a store or broker call:
/// a Save waiting on the OS presence sheet must not stop a tab close, a new offer or a dismiss.
#[derive(Default)]
pub struct PendingPrompts {
    entries: Mutex<HashMap<String, Pending>>,
}

/// Whether Save may be tried again after `error`: the user refused or cancelled the presence
/// check, so nothing was written. An unreachable broker is not retried: the reply can be lost
/// after the broker applied the write, and a retry would then ask for presence a second time.
const fn is_retryable(error: &VaultError) -> bool {
    matches!(error, VaultError::PresenceRefused(_))
}

impl PendingPrompts {
    /// Turns a submission into a prompt, or `None` when the vault already has exactly this login.
    pub fn offer(
        &self,
        store: &VaultStore,
        browser_id: &str,
        login: SubmittedLogin,
        now: Instant,
    ) -> Result<Option<VaultSavePrompt>, VaultError> {
        let update = match store.classify(&login.origin, &login.username, &login.password)? {
            SaveKind::Unchanged => return Ok(None),
            SaveKind::New => false,
            SaveKind::Update { .. } => true,
        };
        let mut entries = self.entries.lock();
        entries.retain(|_, pending| now.duration_since(pending.created) < PROMPT_TTL);
        // One open prompt per tab: a newer submission replaces the older one.
        entries.retain(|_, pending| pending.browser_id != browser_id);
        while entries.len() >= MAX_PENDING {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, pending)| pending.created)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            entries.remove(&oldest);
        }
        let prompt = VaultSavePrompt {
            browser_id: browser_id.to_string(),
            prompt_id: uuid::Uuid::new_v4().to_string(),
            origin: login.origin.as_str().to_string(),
            username: login.username.to_string(),
            update,
        };
        entries.insert(
            prompt.prompt_id.clone(),
            Pending {
                browser_id: browser_id.to_string(),
                login,
                created: now,
                saving: false,
            },
        );
        Ok(Some(prompt))
    }

    /// Saves a prompt's login. The login is copied out and the save runs without the entries
    /// lock. A saved prompt is used up. A save the user refused at the presence check wrote
    /// nothing and keeps the prompt open so Save can be tried again until it expires; any other
    /// failure, or a failed read-back after the write, uses it up. A second Save while one is
    /// running, and an unknown or expired id, are errors.
    pub fn accept(
        &self,
        store: &VaultStore,
        prompt_id: &str,
        now: Instant,
    ) -> Result<VaultItemSummary, VaultError> {
        let (origin, username, password) = {
            let mut entries = self.entries.lock();
            let pending = open_prompt(&mut entries, prompt_id, now)?;
            if pending.saving {
                return Err(VaultError::InvalidArgument(
                    "this password is already being saved".into(),
                ));
            }
            pending.saving = true;
            let login = &pending.login;
            (
                login.origin.as_str().to_string(),
                login.username.clone(),
                login.password.clone(),
            )
        };
        let written = store.write_login(&origin, &username, &password);
        {
            let mut entries = self.entries.lock();
            match &written {
                // Only the same prompt is touched: a dismiss or tab close meanwhile removed it.
                Err(error) if is_retryable(error) => {
                    if let Some(pending) = entries.get_mut(prompt_id) {
                        pending.saving = false;
                    }
                }
                _ => {
                    entries.remove(prompt_id);
                }
            }
        }
        store.saved_summary(&written?)
    }

    pub fn dismiss(&self, prompt_id: &str, now: Instant) -> Result<(), VaultError> {
        let mut entries = self.entries.lock();
        open_prompt(&mut entries, prompt_id, now)?;
        entries.remove(prompt_id);
        Ok(())
    }

    /// Drops a closed tab's prompt.
    pub fn forget_browser(&self, browser_id: &str) {
        self.entries
            .lock()
            .retain(|_, pending| pending.browser_id != browser_id);
    }
}

/// The prompt, if it is still open. An expired one is dropped.
fn open_prompt<'a>(
    entries: &'a mut HashMap<String, Pending>,
    prompt_id: &str,
    now: Instant,
) -> Result<&'a mut Pending, VaultError> {
    if entries
        .get(prompt_id)
        .is_some_and(|pending| now.duration_since(pending.created) >= PROMPT_TTL)
    {
        entries.remove(prompt_id);
    }
    entries.get_mut(prompt_id).ok_or(VaultError::PromptExpired)
}

const FILL_PLACEHOLDER: &str = "__FERRYX_FILL__";

/// Fills a login form in the top frame of the page it runs in (an isolated world): nothing
/// unless the frame is the top frame and its origin is exactly `origin`, and only fields the user
/// can see (`fill.js`).
const FILL_SCRIPT: &str = include_str!("fill.js");

const FILL_TOTP_PLACEHOLDER: &str = "__FERRYX_TOTP_FILL__";

/// Isolated-world script that fills a single OTP input (`autocomplete="one-time-code"`, OTP-named
/// fields) or split N-digit OTP boxes without ever returning the code. Block comments only so it
/// survives the single-line Chromium engine protocol.
const FILL_TOTP_SCRIPT: &str = r#"/* TOTP autofill for one site, run in an isolated world. Never returns the code. */
(() => {
  const fill = __FERRYX_TOTP_FILL__;
  let topFrame = false;
  try { topFrame = window.top === window; } catch (error) { topFrame = false; }
  if (!topFrame) return 'not-top';
  if (location.origin !== fill.origin) return 'origin-mismatch';
  const code = String(fill.code || '');
  if (!code) return 'no-fields';
  const usable = (input) => !input.disabled && !input.readOnly && input.type !== 'hidden';
  const shown = (input) => {
    if (!input.isConnected) return false;
    if (typeof input.checkVisibility === 'function') {
      if (!input.checkVisibility({ opacityProperty: true, visibilityProperty: true })) return false;
      const box = input.getBoundingClientRect();
      if (box.width < 1 || box.height < 1) return false;
      if (box.right + window.scrollX <= 0 || box.bottom + window.scrollY <= 0) return false;
    }
    for (let node = input; node; node = node.parentElement) {
      if (node.hidden || node.inert || node.hasAttribute('inert')) return false;
      const style = getComputedStyle(node);
      if (style.display === 'none') return false;
      if (style.opacity !== '' && Number(style.opacity) === 0) return false;
    }
    const visibility = getComputedStyle(input).visibility;
    return visibility !== 'hidden' && visibility !== 'collapse';
  };
  const otpTypes = new Set(['text', 'tel', 'number', 'search', 'password', '']);
  const visibleInputs = Array.from(document.querySelectorAll('input'))
    .filter((input) => usable(input) && shown(input) && otpTypes.has((input.type || '').toLowerCase()));
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
  const put = (input, value) => {
    input.focus();
    setter.call(input, value);
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.dispatchEvent(new Event('change', { bubbles: true }));
  };
  const isSingleCharBox = (input) => input.maxLength === 1 || input.getAttribute('maxlength') === '1';
  const otpAttrRe = /(^|[^a-z])(otp|totp|2fa|mfa|passcode|one[-_ ]?time|auth[-_ ]?code|verif[a-z]*[-_ ]?code|security[-_ ]?code|code)([^a-z]|$)/i;
  const excludeAttrRe = /(zip|postal|country|promo|coupon|discount|gift|referral|invite|currency|lang|color|cvv|cvc)/i;
  const attrText = (input) => [
    input.autocomplete || '',
    input.name || '',
    input.id || '',
    input.placeholder || '',
    input.getAttribute('aria-label') || '',
  ].join(' ');
  const isOtpNamed = (input) => {
    const ac = (input.autocomplete || '').toLowerCase();
    if (ac === 'one-time-code') return true;
    const text = attrText(input);
    if (excludeAttrRe.test(text)) return false;
    if ((input.type || '').toLowerCase() === 'password' && !(input.maxLength > 0 && input.maxLength <= 8)) {
      return false;
    }
    return otpAttrRe.test(text);
  };
  const singleField = visibleInputs.find((input) => !isSingleCharBox(input) && (input.autocomplete || '').toLowerCase() === 'one-time-code')
    || visibleInputs.find((input) => !isSingleCharBox(input) && isOtpNamed(input));
  if (singleField) {
    put(singleField, code);
    return 'filled';
  }
  const boxes = visibleInputs.filter(isSingleCharBox);
  if (boxes.length >= code.length) {
    const startIdx = boxes.findIndex((input) => isOtpNamed(input));
    let group = null;
    if (startIdx >= 0 && startIdx + code.length <= boxes.length) {
      group = boxes.slice(startIdx, startIdx + code.length);
    } else {
      const byContainer = new Map();
      for (const box of boxes) {
        const key = box.form || box.parentElement || document;
        if (!byContainer.has(key)) byContainer.set(key, []);
        byContainer.get(key).push(box);
      }
      for (const candidates of byContainer.values()) {
        if (candidates.length === code.length) {
          group = candidates;
          break;
        }
        if (!group && candidates.length > code.length) {
          group = candidates.slice(0, code.length);
        }
      }
      if (!group) group = boxes.slice(0, code.length);
    }
    if (group && group.length === code.length) {
      for (let i = 0; i < code.length; i += 1) {
        put(group[i], code[i]);
        group[i].dispatchEvent(new KeyboardEvent('keyup', { key: code[i], bubbles: true }));
      }
      return 'filled';
    }
  }
  return 'no-fields';
})()"#;

/// The fill script for one login, with its values embedded as escaped JSON.
pub fn fill_script(origin: &CredentialOrigin, username: &str, password: &str) -> Zeroizing<String> {
    let value = serde_json::json!({ "origin": origin.as_str(), "username": username, "password": password });
    let literal = Zeroizing::new(crate::browser::popup::embed_value(&value));
    Zeroizing::new(FILL_SCRIPT.replace(FILL_PLACEHOLDER, &literal))
}

/// The fill script for a one-time TOTP code, bound to `origin`. Never returns the code.
pub fn fill_totp_script(origin: &CredentialOrigin, code: &Zeroizing<String>) -> Zeroizing<String> {
    let value = serde_json::json!({ "origin": origin.as_str(), "code": code.as_str() });
    let literal = Zeroizing::new(crate::browser::popup::embed_value(&value));
    Zeroizing::new(FILL_TOTP_SCRIPT.replace(FILL_TOTP_PLACEHOLDER, &literal))
}

/// Builds an isolated-world script that fills a TOTP code on the exact origin of `page_url`,
/// targeting `autocomplete="one-time-code"`, OTP-named inputs, or split N-digit OTP boxes.
/// The script never returns the code (only a closed status token).
pub fn fill_totp_for_page(
    code: &Zeroizing<String>,
    page_url: &str,
) -> Result<Zeroizing<String>, VaultError> {
    let trimmed = code.trim();
    if !(4..=10).contains(&trimmed.len()) || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(VaultError::InvalidArgument(
            "invalid TOTP code format".into(),
        ));
    }
    let origin = origin_of_page(page_url)
        .map_err(|error| VaultError::InvalidArgument(error.to_string()))?;
    let clean = Zeroizing::new(trimmed.to_string());
    Ok(fill_totp_script(&origin, &clean))
}

/// The fill script for a saved credential on the tab showing `page_url`, or an error when the
/// page is not exactly the credential's origin (another scheme, host or port). An https login
/// is never sent to an http page. The page re-checks its own origin before it fills.
pub fn fill_for_page(
    credential: &VaultCredential,
    page_url: &str,
) -> Result<Zeroizing<String>, VaultError> {
    if !credential_origin_matches(credential.origin.as_str(), page_url) {
        return Err(VaultError::InvalidArgument(
            "this login is for another site".into(),
        ));
    }
    Ok(fill_script(
        &credential.origin,
        &credential.username,
        &credential.password,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::vault::keystore::MemoryKeyStore;

    fn envelope(origin: &str, username: &str, password: &str) -> String {
        serde_json::json!({ "v": 1, "kind": "formSubmitted", "origin": origin, "username": username, "password": password }).to_string()
    }

    #[test]
    fn a_submission_is_bound_to_the_tabs_exact_origin() {
        let raw = envelope("https://example.com", " alice ", "pw");
        let login = parse_submission(&raw, "https://example.com/login?next=1").unwrap();
        assert_eq!(login.origin.as_str(), "https://example.com");
        assert_eq!(login.username.as_str(), "alice");
        assert!(parse_submission(&raw, "http://example.com/login").is_none());
        assert!(parse_submission(&raw, "https://sub.example.com/").is_none());
        assert!(parse_submission(
            &envelope("https://evil.test", "a", "pw"),
            "https://example.com/"
        )
        .is_none());
        assert!(parse_submission(
            &envelope("https://example.com", "a", ""),
            "https://example.com/"
        )
        .is_none());
        assert!(parse_submission(
            r#"{"v":2,"kind":"formSubmitted","origin":"https://example.com","password":"x"}"#,
            "https://example.com/"
        )
        .is_none());
        assert!(parse_submission(r#"{"v":1,"kind":"formSubmitted","origin":"https://example.com","password":"x","extra":1}"#, "https://example.com/").is_none());
        assert!(
            parse_submission(&"x".repeat(MAX_ENVELOPE_BYTES + 1), "https://example.com/").is_none()
        );
        assert!(is_capture_envelope(&raw));
        assert!(!is_capture_envelope(
            r#"{"v":1,"kind":"link","url":"https://a.test/"}"#
        ));
    }

    #[test]
    fn prompts_offer_new_and_update_skip_unchanged_and_are_single_use() {
        let dir = tempfile::tempdir().unwrap();
        let keystore = MemoryKeyStore::default();
        let store = VaultStore::open(dir.path(), &keystore).unwrap();
        let prompts = PendingPrompts::default();
        let now = Instant::now();
        let submit = |password: &str| {
            parse_submission(
                &envelope("https://example.com", "alice", password),
                "https://example.com/",
            )
            .unwrap()
        };

        let prompt = prompts
            .offer(&store, "b1", submit("pw-1"), now)
            .unwrap()
            .unwrap();
        assert!(!prompt.update);
        assert_eq!(prompt.username, "alice");
        let saved = prompts.accept(&store, &prompt.prompt_id, now).unwrap();
        assert!(matches!(
            prompts.accept(&store, &prompt.prompt_id, now),
            Err(VaultError::PromptExpired)
        ));

        assert!(prompts
            .offer(&store, "b1", submit("pw-1"), now)
            .unwrap()
            .is_none());
        let update = prompts
            .offer(&store, "b1", submit("pw-2"), now)
            .unwrap()
            .unwrap();
        assert!(update.update);
        assert_eq!(
            prompts.accept(&store, &update.prompt_id, now).unwrap().id,
            saved.id
        );

        let dismissed = prompts
            .offer(&store, "b1", submit("pw-3"), now)
            .unwrap()
            .unwrap();
        prompts.dismiss(&dismissed.prompt_id, now).unwrap();
        assert_eq!(
            store.credential(&saved.id).unwrap().password.as_str(),
            "pw-2"
        );
    }

    #[test]
    fn a_refused_presence_check_keeps_the_prompt_open_for_a_retry() {
        use keyferryx_core::presence::{PresenceError, PresenceMethod};

        let home = tempfile::tempdir().unwrap();
        let broker = crate::browser::vault::test_broker::TestBroker::start_with(
            home.path(),
            vec![
                Err(PresenceError::Denied),
                Ok(PresenceMethod::Scripted),
                Err(PresenceError::Denied),
                Err(PresenceError::Denied),
            ],
        );
        let store = broker.store();
        let prompts = PendingPrompts::default();
        let now = Instant::now();
        let submit = |user: &str| {
            parse_submission(
                &envelope("https://example.com", user, "pw"),
                "https://example.com/",
            )
            .unwrap()
        };

        // Refused, then Save again: the same prompt saves, and only then is it used up.
        let prompt = prompts
            .offer(&store, "b1", submit("alice"), now)
            .unwrap()
            .unwrap();
        assert!(matches!(
            prompts.accept(&store, &prompt.prompt_id, now),
            Err(VaultError::PresenceRefused(_))
        ));
        let saved = prompts.accept(&store, &prompt.prompt_id, now).unwrap();
        assert_eq!(saved.username, "alice");
        assert!(matches!(
            prompts.accept(&store, &prompt.prompt_id, now),
            Err(VaultError::PromptExpired)
        ));

        // A refused prompt still expires.
        let expiring = prompts
            .offer(&store, "b1", submit("bob"), now)
            .unwrap()
            .unwrap();
        assert!(matches!(
            prompts.accept(&store, &expiring.prompt_id, now),
            Err(VaultError::PresenceRefused(_))
        ));
        let calls = broker.presence_calls();
        assert!(matches!(
            prompts.accept(&store, &expiring.prompt_id, now + PROMPT_TTL),
            Err(VaultError::PromptExpired)
        ));
        assert!(matches!(
            prompts.dismiss(&expiring.prompt_id, now),
            Err(VaultError::PromptExpired)
        ));

        // A refused prompt can be dismissed, which uses it up.
        let dismissed = prompts
            .offer(&store, "b1", submit("carol"), now)
            .unwrap()
            .unwrap();
        assert!(matches!(
            prompts.accept(&store, &dismissed.prompt_id, now),
            Err(VaultError::PresenceRefused(_))
        ));
        prompts.dismiss(&dismissed.prompt_id, now).unwrap();
        assert!(matches!(
            prompts.accept(&store, &dismissed.prompt_id, now),
            Err(VaultError::PromptExpired)
        ));
        assert_eq!(
            broker.presence_calls(),
            calls + 1,
            "an expired or dismissed prompt never asks for presence"
        );
        assert_eq!(store.list(None).len(), 1, "refused saves write nothing");
    }

    /// Fails chosen owner methods with `error` and forwards everything else to the broker.
    struct Faulty {
        broker: std::sync::Arc<crate::browser::vault::test_broker::TestBroker>,
        /// `(method, only after a write)`: fail `method`, optionally only once a write succeeded.
        fail: (&'static str, bool),
        /// Forward the failing call first, then fail it: the broker applied it but the reply was lost.
        lose_reply: bool,
        error: fn() -> VaultError,
        wrote: std::sync::atomic::AtomicBool,
    }

    use super::super::owner_client::OwnerTransport;

    impl OwnerTransport for Faulty {
        fn call(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<serde_json::Value, VaultError> {
            use std::sync::atomic::Ordering;
            let (failing, after_write) = self.fail;
            if method == failing && (!after_write || self.wrote.load(Ordering::SeqCst)) {
                if self.lose_reply {
                    self.broker.call(method, params)?;
                }
                return Err((self.error)());
            }
            let reply = self.broker.call(method, params)?;
            if method.starts_with("item.") {
                self.wrote.store(true, Ordering::SeqCst);
            }
            Ok(reply)
        }
    }

    fn faulty_store(
        broker: &std::sync::Arc<crate::browser::vault::test_broker::TestBroker>,
        fail: (&'static str, bool),
        error: fn() -> VaultError,
    ) -> VaultStore {
        faulty_store_with(broker, fail, false, error)
    }

    fn faulty_store_with(
        broker: &std::sync::Arc<crate::browser::vault::test_broker::TestBroker>,
        fail: (&'static str, bool),
        lose_reply: bool,
        error: fn() -> VaultError,
    ) -> VaultStore {
        VaultStore::connect(Box::new(Faulty {
            broker: std::sync::Arc::clone(broker),
            fail,
            lose_reply,
            error,
            wrote: std::sync::atomic::AtomicBool::new(false),
        }))
        .unwrap()
    }

    #[test]
    fn a_save_that_wrote_or_can_never_succeed_uses_the_prompt_up() {
        let home = tempfile::tempdir().unwrap();
        let broker = crate::browser::vault::test_broker::TestBroker::start(home.path());
        let prompts = PendingPrompts::default();
        let now = Instant::now();
        let submit = |user: &str, password: &str| {
            parse_submission(
                &envelope("https://example.com", user, password),
                "https://example.com/",
            )
            .unwrap()
        };

        // The login was written, then reading it back failed: a retry must not ask again.
        let store = faulty_store(&broker, ("items.list", true), || {
            VaultError::Corrupted("list failed".into())
        });
        let prompt = prompts
            .offer(&store, "b1", submit("alice", "pw"), now)
            .unwrap()
            .unwrap();
        let calls = broker.presence_calls();
        assert!(matches!(
            prompts.accept(&store, &prompt.prompt_id, now),
            Err(VaultError::Corrupted(_))
        ));
        assert!(matches!(
            prompts.accept(&store, &prompt.prompt_id, now),
            Err(VaultError::PromptExpired)
        ));
        assert_eq!(
            broker.presence_calls(),
            calls + 1,
            "the written login is not saved twice"
        );
        assert_eq!(broker.store().list(None).len(), 1);

        // A login the store rejects outright never saves.
        let store = broker.store();
        let too_long = "x".repeat(2000);
        let rejected = prompts
            .offer(&store, "b1", submit("bob", &too_long), now)
            .unwrap()
            .unwrap();
        assert!(matches!(
            prompts.accept(&store, &rejected.prompt_id, now),
            Err(VaultError::InvalidArgument(_))
        ));
        assert!(matches!(
            prompts.dismiss(&rejected.prompt_id, now),
            Err(VaultError::PromptExpired)
        ));

        // A broken store write is not retried either.
        let store = faulty_store(&broker, ("item.add", false), || {
            VaultError::Corrupted("store failed".into())
        });
        let broken = prompts
            .offer(&store, "b1", submit("carol", "pw"), now)
            .unwrap()
            .unwrap();
        assert!(matches!(
            prompts.accept(&store, &broken.prompt_id, now),
            Err(VaultError::Corrupted(_))
        ));
        assert!(matches!(
            prompts.dismiss(&broken.prompt_id, now),
            Err(VaultError::PromptExpired)
        ));

        // A broker that went away may already have applied the write, so the prompt is used up
        // rather than asking for presence again.
        let store = faulty_store_with(&broker, ("item.add", false), true, || {
            VaultError::Unavailable("daemon gone".into())
        });
        let unreachable = prompts
            .offer(&store, "b1", submit("dave", "pw"), now)
            .unwrap()
            .unwrap();
        let calls = broker.presence_calls();
        assert!(matches!(
            prompts.accept(&store, &unreachable.prompt_id, now),
            Err(VaultError::Unavailable(_))
        ));
        assert!(matches!(
            prompts.accept(&broker.store(), &unreachable.prompt_id, now),
            Err(VaultError::PromptExpired)
        ));
        assert_eq!(
            broker.presence_calls(),
            calls + 1,
            "a lost reply never asks for presence twice"
        );
    }

    #[test]
    fn a_newer_prompt_replaces_the_tabs_older_one_and_old_prompts_expire() {
        let dir = tempfile::tempdir().unwrap();
        let keystore = MemoryKeyStore::default();
        let store = VaultStore::open(dir.path(), &keystore).unwrap();
        let prompts = PendingPrompts::default();
        let now = Instant::now();
        let submit = |user: &str| {
            parse_submission(
                &envelope("https://example.com", user, "pw"),
                "https://example.com/",
            )
            .unwrap()
        };
        let first = prompts
            .offer(&store, "b1", submit("a"), now)
            .unwrap()
            .unwrap();
        let second = prompts
            .offer(&store, "b1", submit("b"), now)
            .unwrap()
            .unwrap();
        assert!(matches!(
            prompts.dismiss(&first.prompt_id, now),
            Err(VaultError::PromptExpired)
        ));
        assert!(matches!(
            prompts.accept(&store, &second.prompt_id, now + PROMPT_TTL),
            Err(VaultError::PromptExpired)
        ));
        let third = prompts
            .offer(&store, "b2", submit("c"), now)
            .unwrap()
            .unwrap();
        prompts.forget_browser("b2");
        assert!(matches!(
            prompts.dismiss(&third.prompt_id, now),
            Err(VaultError::PromptExpired)
        ));
    }

    #[test]
    fn the_fill_script_embeds_escaped_values_and_checks_top_frame_and_origin() {
        let origin = origin_of_page("https://example.com/").unwrap();
        let script = fill_script(&origin, "a\"b", "</script><img onerror=x>");
        assert!(!script.contains(FILL_PLACEHOLDER));
        assert!(!script.contains("</script>"));
        assert!(script.contains(r#""origin":"https://example.com""#));
        assert!(script.contains("window.top === window"));
        assert!(script.contains("location.origin !== fill.origin"));
    }

    fn credential(origin: &str) -> VaultCredential {
        VaultCredential {
            origin: super::super::origin::canonicalize_origin(origin).unwrap(),
            username: Zeroizing::new("ada".into()),
            password: Zeroizing::new("pw-7f3c".into()),
        }
    }

    #[test]
    fn a_login_fills_only_on_its_exact_origin() {
        let saved = credential("https://example.com");
        let script = fill_for_page(&saved, "https://example.com/login?next=/").unwrap();
        assert!(script.contains(r#""origin":"https://example.com""#));
        assert!(script.contains("pw-7f3c"));
        for page in [
            "http://example.com/login",
            "https://example.com:8443/login",
            "https://login.example.com/",
            "https://example.com.evil.test/",
            "https://evil.test/?u=https://example.com",
            "about:blank",
            "data:text/html,<form><input type=password></form>",
            "file:///tmp/login.html",
        ] {
            assert!(
                matches!(
                    fill_for_page(&saved, page),
                    Err(VaultError::InvalidArgument(_))
                ),
                "{page} must not receive the https://example.com login"
            );
        }
        let insecure = credential("http://intranet.test");
        assert!(fill_for_page(&insecure, "http://intranet.test/").is_ok());
        assert!(fill_for_page(&insecure, "https://intranet.test/").is_err());
    }

    #[test]
    fn the_fill_script_survives_the_engine_line_protocol() {
        // The Chromium engine joins a command onto one line, so a `//` comment would swallow
        // the rest of the script there.
        assert!(!FILL_SCRIPT
            .lines()
            .any(|line| line.trim_start().starts_with("//")));
        let origin = origin_of_page("https://example.com/").unwrap();
        let script = fill_script(&origin, "ada", "line\nbreak");
        let fill = ferryx_browser_engine_protocol::Command::Fill {
            tab: "b1".into(),
            script: script.to_string(),
        };
        let ferryx_browser_engine_protocol::Command::Fill { script: sent, .. } =
            ferryx_browser_engine_protocol::Command::parse(&fill.to_line()).unwrap()
        else {
            panic!("a fill line parses back as a fill");
        };
        assert_eq!(sent.matches("__FERRYX_FILL__").count(), 0);
        assert!(sent.trim_end().ends_with("})()"));
        assert!(sent.contains(r#""password":"line\nbreak""#));
    }

    #[test]
    fn totp_fill_script_checks_origin_targets_otp_and_split_boxes_and_survives_wire_protocol() {
        assert!(!FILL_TOTP_SCRIPT
            .lines()
            .any(|line| line.trim_start().starts_with("//")));
        let code = Zeroizing::new("942870".to_string());
        let script = fill_totp_for_page(&code, "https://accounts.example.com/2fa").unwrap();
        assert!(!script.contains(FILL_TOTP_PLACEHOLDER));
        assert!(script.contains(r#""origin":"https://accounts.example.com""#));
        assert!(script.contains("window.top === window"));
        assert!(script.contains("location.origin !== fill.origin"));
        assert!(script.contains("one-time-code"));
        assert!(script.contains("isSingleCharBox"));
        assert!(!script.contains("return code"));

        // Survives the single-line engine Fill command.
        let fill = ferryx_browser_engine_protocol::Command::Fill {
            tab: "b1".into(),
            script: script.to_string(),
        };
        let ferryx_browser_engine_protocol::Command::Fill { script: sent, .. } =
            ferryx_browser_engine_protocol::Command::parse(&fill.to_line()).unwrap()
        else {
            panic!("a totp fill line parses back as a fill");
        };
        assert!(sent.trim_end().ends_with("})()"));

        // Rejects non-http(s) URLs and non-digit codes.
        assert!(fill_totp_for_page(&code, "about:blank").is_err());
        assert!(fill_totp_for_page(&Zeroizing::new("abc123".into()), "https://example.com/").is_err());
        assert!(fill_totp_for_page(&Zeroizing::new("12".into()), "https://example.com/").is_err());
    }
}
