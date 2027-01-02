//! 24/7 Cloud Browser Host Preset (`--profile browser` on `ferryx-cli cloud create`).
//!
//! Configures a persistent-profile headless CEF cloud host with:
//! - Persistent browser profile directory under `~/.ferryx-cloud/browser-profiles/<name>`
//! - Validated headless CEF daemon flags
//! - Idle keep-alive policy for 24/7 persistent browser sessions
//! - Shell-safe `FX_CLOUD_BROWSER_*` environment variables passed into `bootstrap.env`

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// CLI `--profile` token selecting the 24/7 persistent browser cloud preset.
pub const BROWSER_PROFILE_TOKEN: &str = "browser";
/// Relative directory under `$HOME` where persistent cloud browser profiles live.
pub const BROWSER_PROFILES_REL_DIR: &str = ".ferryx-cloud/browser-profiles";
/// Default keep-alive duration for 24/7 cloud browser hosts (24 hours).
pub const DEFAULT_KEEP_ALIVE_SECS: u64 = 86_400;
/// Minimum allowed keep-alive window (60 seconds).
pub const MIN_KEEP_ALIVE_SECS: u64 = 60;
/// Maximum allowed keep-alive window (30 days).
pub const MAX_KEEP_ALIVE_SECS: u64 = 30 * 86_400;
/// Default daemon keep-alive heartbeat interval (30 seconds).
pub const DEFAULT_HEARTBEAT_INTERVAL_SECS: u64 = 30;
/// Default virtual viewport width for headless CEF.
pub const DEFAULT_VIEWPORT_WIDTH: u32 = 1440;
/// Default virtual viewport height for headless CEF.
pub const DEFAULT_VIEWPORT_HEIGHT: u32 = 900;

/// Environment variable naming the cloud browser profile (`<name>`).
pub const ENV_CLOUD_BROWSER_PROFILE: &str = "FX_CLOUD_BROWSER_PROFILE";
/// Environment variable carrying the persistent browser profile directory path.
pub const ENV_CLOUD_BROWSER_PROFILE_DIR: &str = "FX_CLOUD_BROWSER_PROFILE_DIR";
/// Environment variable enabling headless CEF daemon mode (`1` or `0`).
pub const ENV_CLOUD_BROWSER_HEADLESS: &str = "FX_CLOUD_BROWSER_HEADLESS";
/// Environment variable carrying space-separated validated headless CEF flags.
pub const ENV_CLOUD_BROWSER_CEF_FLAGS: &str = "FX_CLOUD_BROWSER_CEF_FLAGS";
/// Environment variable carrying the idle keep-alive policy (`always-on`, `keep-warm`, `idle-stop`).
pub const ENV_CLOUD_BROWSER_IDLE_POLICY: &str = "FX_CLOUD_BROWSER_IDLE_POLICY";
/// Environment variable carrying the keep-alive window in seconds.
pub const ENV_CLOUD_BROWSER_KEEP_ALIVE_SECS: &str = "FX_CLOUD_BROWSER_KEEP_ALIVE_SECS";
/// Environment variable carrying the heartbeat interval in seconds.
pub const ENV_CLOUD_BROWSER_HEARTBEAT_SECS: &str = "FX_CLOUD_BROWSER_HEARTBEAT_SECS";
/// Environment variable carrying the virtual viewport dimensions (`<width>x<height>`).
pub const ENV_CLOUD_BROWSER_VIEWPORT: &str = "FX_CLOUD_BROWSER_VIEWPORT";

/// Default headless CEF daemon flags for persistent cloud browser hosts.
pub const DEFAULT_HEADLESS_CEF_FLAGS: &[&str] = &[
    "--headless=new",
    "--disable-gpu",
    "--disable-dev-shm-usage",
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-background-networking",
    "--disable-renderer-backgrounding",
];

/// Flags explicitly forbidden in cloud browser CEF launch arguments for security hygiene
/// (checked case-insensitively on the flag name before `=`).
const FORBIDDEN_CEF_FLAGS: &[&str] = &[
    "--disable-web-security",
    "--allow-running-insecure-content",
    "--ignore-certificate-errors",
    "--user-data-dir",
    "--no-sandbox",
];

/// Idle keep-alive strategy for a 24/7 cloud browser host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BrowserIdleKeepAlivePolicy {
    /// Keep the headless CEF daemon warm 24/7 with periodic heartbeats until hard deadline or stop.
    #[default]
    AlwaysOn,
    /// Keep the profile warm for `keep_alive_secs` after last activity, then park browser tabs.
    KeepWarm,
    /// Allow standard idle shutdown once `keep_alive_secs` elapses without activity.
    IdleStop,
}

impl BrowserIdleKeepAlivePolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AlwaysOn => "always-on",
            Self::KeepWarm => "keep-warm",
            Self::IdleStop => "idle-stop",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "always-on" | "always_on" => Ok(Self::AlwaysOn),
            "keep-warm" | "keep_warm" => Ok(Self::KeepWarm),
            "idle-stop" | "idle_stop" => Ok(Self::IdleStop),
            other => Err(format!(
                "invalid browser idle policy `{other}`: expected always-on, keep-warm, or idle-stop"
            )),
        }
    }
}

/// Configuration for a persistent-profile headless CEF cloud browser host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCloudProfileConfig {
    /// Logical profile / machine name (`<name>`).
    pub profile_name: String,
    /// Persistent profile directory (`~/.ferryx-cloud/browser-profiles/<name>` by default).
    pub profile_dir: String,
    /// Launch CEF in headless daemon mode (default `true`).
    #[serde(default = "default_true")]
    pub headless: bool,
    /// Additional/default headless CEF CLI flags (validated, no shell metacharacters).
    #[serde(default = "default_headless_cef_flags")]
    pub cef_flags: Vec<String>,
    /// Idle keep-alive behavior.
    #[serde(default)]
    pub idle_policy: BrowserIdleKeepAlivePolicy,
    /// Keep-alive duration in seconds.
    #[serde(default = "default_keep_alive_secs")]
    pub keep_alive_secs: u64,
    /// Heartbeat interval in seconds for 24/7 liveness tracking.
    #[serde(default = "default_heartbeat_secs")]
    pub heartbeat_interval_secs: u64,
    /// Headless virtual viewport width in pixels.
    #[serde(default = "default_viewport_width")]
    pub viewport_width: u32,
    /// Headless virtual viewport height in pixels.
    #[serde(default = "default_viewport_height")]
    pub viewport_height: u32,
    /// Preserve cookies and storage in `profile_dir` across restarts.
    #[serde(default = "default_true")]
    pub persist_cookies: bool,
}

const fn default_true() -> bool {
    true
}

fn default_headless_cef_flags() -> Vec<String> {
    DEFAULT_HEADLESS_CEF_FLAGS
        .iter()
        .map(|flag| (*flag).to_owned())
        .collect()
}

const fn default_keep_alive_secs() -> u64 {
    DEFAULT_KEEP_ALIVE_SECS
}

const fn default_heartbeat_secs() -> u64 {
    DEFAULT_HEARTBEAT_INTERVAL_SECS
}

const fn default_viewport_width() -> u32 {
    DEFAULT_VIEWPORT_WIDTH
}

const fn default_viewport_height() -> u32 {
    DEFAULT_VIEWPORT_HEIGHT
}

impl BrowserCloudProfileConfig {
    /// Builds the default 24/7 persistent-profile headless CEF configuration for host `name`.
    pub fn for_profile(name: &str) -> Result<Self, String> {
        validate_profile_name(name)?;
        let config = Self {
            profile_name: name.to_owned(),
            profile_dir: default_profile_dir(name),
            headless: true,
            cef_flags: default_headless_cef_flags(),
            idle_policy: BrowserIdleKeepAlivePolicy::AlwaysOn,
            keep_alive_secs: DEFAULT_KEEP_ALIVE_SECS,
            heartbeat_interval_secs: DEFAULT_HEARTBEAT_INTERVAL_SECS,
            viewport_width: DEFAULT_VIEWPORT_WIDTH,
            viewport_height: DEFAULT_VIEWPORT_HEIGHT,
            persist_cookies: true,
        };
        config.validate()?;
        Ok(config)
    }

    /// Validates profile naming, path safety, CEF flags, viewport bounds, and keep-alive timing.
    pub fn validate(&self) -> Result<(), String> {
        validate_profile_name(&self.profile_name)?;
        validate_profile_dir(&self.profile_dir)?;
        if self.keep_alive_secs < MIN_KEEP_ALIVE_SECS || self.keep_alive_secs > MAX_KEEP_ALIVE_SECS
        {
            return Err(format!(
                "browser preset keep_alive_secs ({}) must be within {MIN_KEEP_ALIVE_SECS}..={MAX_KEEP_ALIVE_SECS}",
                self.keep_alive_secs
            ));
        }
        if self.heartbeat_interval_secs < 5 || self.heartbeat_interval_secs > self.keep_alive_secs {
            return Err(format!(
                "browser preset heartbeat_interval_secs ({}) must be within 5..={}",
                self.heartbeat_interval_secs, self.keep_alive_secs
            ));
        }
        if !(320..=7680).contains(&self.viewport_width)
            || !(240..=4320).contains(&self.viewport_height)
        {
            return Err(format!(
                "browser preset viewport {}x{} is out of bounds (width 320..=7680, height 240..=4320)",
                self.viewport_width, self.viewport_height
            ));
        }
        for flag in &self.cef_flags {
            validate_cef_flag(flag)?;
        }
        Ok(())
    }

    /// Expands a leading `~/` to the box's resolved `$HOME` directory.
    pub fn resolve_profile_dir(&self, home: &str) -> String {
        let trimmed_home = home.trim_end_matches('/');
        if let Some(rest) = self.profile_dir.strip_prefix("~/") {
            format!("{trimmed_home}/{rest}")
        } else {
            self.profile_dir.clone()
        }
    }

    /// Builds the full validated CEF daemon argument list for launching on a box with `home`.
    pub fn cef_daemon_args(&self, home: &str) -> Result<Vec<String>, String> {
        self.validate()?;
        let mut args = self.cef_flags.clone();
        if self.headless && !args.iter().any(|f| f.starts_with("--headless")) {
            args.insert(0, "--headless=new".to_owned());
        }
        let resolved_dir = self.resolve_profile_dir(home);
        args.push(format!("--user-data-dir={resolved_dir}"));
        args.push(format!(
            "--window-size={},{}",
            self.viewport_width, self.viewport_height
        ));
        Ok(args)
    }
}

/// Validated 24/7 Cloud Browser Host preset wrapping [`BrowserCloudProfileConfig`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudBrowserPreset {
    pub config: BrowserCloudProfileConfig,
}

impl CloudBrowserPreset {
    /// Creates the default persistent-profile headless CEF cloud preset for machine `name`.
    pub fn for_host(name: &str) -> Result<Self, String> {
        Ok(Self {
            config: BrowserCloudProfileConfig::for_profile(name)?,
        })
    }

    /// Wraps and validates a custom [`BrowserCloudProfileConfig`].
    pub fn with_config(config: BrowserCloudProfileConfig) -> Result<Self, String> {
        config.validate()?;
        Ok(Self { config })
    }

    /// Validates this preset.
    pub fn validate(&self) -> Result<(), String> {
        self.config.validate()
    }

    /// Resolves the persistent profile directory for box home `home`.
    pub fn resolve_profile_dir(&self, home: &str) -> String {
        self.config.resolve_profile_dir(home)
    }

    /// Returns the full headless CEF daemon argv for box home `home`.
    pub fn cef_daemon_args(&self, home: &str) -> Result<Vec<String>, String> {
        self.config.cef_daemon_args(home)
    }

    /// Produces shell-safe `FX_CLOUD_BROWSER_*` environment variables for `bootstrap::env_for`.
    pub fn bootstrap_env(&self, home: Option<&str>) -> Result<BTreeMap<String, String>, String> {
        self.validate()?;
        let profile_dir = match home {
            Some(h) if !h.trim().is_empty() => {
                if h.contains(['\'', '\n', '\r', '\0']) {
                    return Err("home directory contains shell-unsafe characters".to_owned());
                }
                self.resolve_profile_dir(h)
            }
            _ => self.config.profile_dir.clone(),
        };

        let mut env = BTreeMap::new();
        env.insert(
            ENV_CLOUD_BROWSER_PROFILE.to_owned(),
            self.config.profile_name.clone(),
        );
        env.insert(ENV_CLOUD_BROWSER_PROFILE_DIR.to_owned(), profile_dir);
        env.insert(
            ENV_CLOUD_BROWSER_HEADLESS.to_owned(),
            if self.config.headless { "1" } else { "0" }.to_owned(),
        );
        env.insert(
            ENV_CLOUD_BROWSER_CEF_FLAGS.to_owned(),
            self.config.cef_flags.join(" "),
        );
        env.insert(
            ENV_CLOUD_BROWSER_IDLE_POLICY.to_owned(),
            self.config.idle_policy.as_str().to_owned(),
        );
        env.insert(
            ENV_CLOUD_BROWSER_KEEP_ALIVE_SECS.to_owned(),
            self.config.keep_alive_secs.to_string(),
        );
        env.insert(
            ENV_CLOUD_BROWSER_HEARTBEAT_SECS.to_owned(),
            self.config.heartbeat_interval_secs.to_string(),
        );
        env.insert(
            ENV_CLOUD_BROWSER_VIEWPORT.to_owned(),
            format!(
                "{}x{}",
                self.config.viewport_width, self.config.viewport_height
            ),
        );
        Ok(env)
    }
}

/// Canonical persistent profile path (`~/.ferryx-cloud/browser-profiles/<name>`).
pub fn default_profile_dir(name: &str) -> String {
    format!("~/{BROWSER_PROFILES_REL_DIR}/{name}")
}

/// Validates a cloud browser profile/machine slug.
pub fn validate_profile_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid browser profile name `{name}`: expected 1..=64 ASCII alphanumeric, '.', '_', or '-' characters"
        ))
    }
}

fn is_valid_home_prefix(prefix: &str) -> bool {
    if prefix == "/root" {
        return true;
    }
    let user_rest = prefix
        .strip_prefix("/home/")
        .or_else(|| prefix.strip_prefix("/Users/"))
        .or_else(|| prefix.strip_prefix("/var/home/"));
    let Some(user) = user_rest else {
        return false;
    };
    !user.is_empty()
        && !user.contains('/')
        && !user.starts_with('.')
        && !user.starts_with('-')
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn validate_profile_dir(dir: &str) -> Result<(), String> {
    if dir.is_empty() {
        return Err("browser preset profile_dir must not be empty".to_owned());
    }
    if dir.chars().any(|c| {
        c.is_whitespace()
            || matches!(c, '\'' | '"' | ';' | '&' | '|' | '`' | '$' | '\\' | '\0')
    }) {
        return Err(format!(
            "browser preset profile_dir `{dir}` contains unsafe characters"
        ));
    }
    if dir.split('/').any(|part| part == ".." || part == ".") {
        return Err(format!(
            "browser preset profile_dir `{dir}` must not contain path traversal"
        ));
    }
    let tilde_prefix = format!("~/{BROWSER_PROFILES_REL_DIR}/");
    if let Some(slug) = dir.strip_prefix(&tilde_prefix) {
        if slug.contains('/') {
            return Err(format!(
                "browser preset profile_dir `{dir}` must target a single profile directory under ~/{BROWSER_PROFILES_REL_DIR}/<slug>"
            ));
        }
        return validate_profile_name(slug).map_err(|_| {
            format!(
                "browser preset profile_dir `{dir}` has an invalid profile slug `{slug}`"
            )
        });
    }
    let marker = format!("/{BROWSER_PROFILES_REL_DIR}/");
    if let Some((home_prefix, slug)) = dir.split_once(&marker) {
        if !is_valid_home_prefix(home_prefix) || slug.contains('/') {
            return Err(format!(
                "browser preset profile_dir `{dir}` must reside under ~/{BROWSER_PROFILES_REL_DIR}/<slug> or a valid home directory"
            ));
        }
        return validate_profile_name(slug).map_err(|_| {
            format!(
                "browser preset profile_dir `{dir}` has an invalid profile slug `{slug}`"
            )
        });
    }
    Err(format!(
        "browser preset profile_dir `{dir}` must reside under ~/{BROWSER_PROFILES_REL_DIR}/<slug>"
    ))
}

fn validate_cef_flag(flag: &str) -> Result<(), String> {
    if !flag.starts_with("--") || flag.len() <= 2 {
        return Err(format!(
            "invalid CEF flag `{flag}`: flags must start with `--`"
        ));
    }
    if flag.chars().any(|c| {
        c.is_whitespace() || matches!(c, '\'' | '"' | ';' | '&' | '|' | '`' | '$' | '\n' | '\r' | '\0')
    }) {
        return Err(format!(
            "invalid CEF flag `{flag}`: contains whitespace or shell metacharacters"
        ));
    }
    let flag_name = flag.split('=').next().unwrap_or(flag).to_ascii_lowercase();
    if FORBIDDEN_CEF_FLAGS.contains(&flag_name.as_str()) {
        return Err(format!(
            "refusing insecure CEF flag `{flag_name}` in cloud browser preset"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_preset_uses_persistent_profile_dir_and_headless_cef_flags() {
        let preset = CloudBrowserPreset::for_host("browser-prod-1").unwrap();
        assert_eq!(preset.config.profile_name, "browser-prod-1");
        assert_eq!(
            preset.config.profile_dir,
            "~/.ferryx-cloud/browser-profiles/browser-prod-1"
        );
        assert!(preset.config.headless);
        assert_eq!(
            preset.config.idle_policy,
            BrowserIdleKeepAlivePolicy::AlwaysOn
        );
        assert_eq!(preset.config.keep_alive_secs, DEFAULT_KEEP_ALIVE_SECS);
        assert_eq!(
            preset.resolve_profile_dir("/home/ferryx/"),
            "/home/ferryx/.ferryx-cloud/browser-profiles/browser-prod-1"
        );

        let args = preset.cef_daemon_args("/home/ferryx").unwrap();
        assert!(args.iter().any(|a| a == "--headless=new"));
        assert!(args.iter().any(|a| a == "--disable-gpu"));
        assert!(args
            .iter()
            .any(|a| a == "--user-data-dir=/home/ferryx/.ferryx-cloud/browser-profiles/browser-prod-1"));
        assert!(args.iter().any(|a| a == "--window-size=1440,900"));
    }

    #[test]
    fn bootstrap_env_emits_expected_fx_cloud_browser_vars() {
        let preset = CloudBrowserPreset::for_host("ops-browser").unwrap();
        let env = preset.bootstrap_env(Some("/home/ubuntu")).unwrap();
        assert_eq!(env[ENV_CLOUD_BROWSER_PROFILE], "ops-browser");
        assert_eq!(
            env[ENV_CLOUD_BROWSER_PROFILE_DIR],
            "/home/ubuntu/.ferryx-cloud/browser-profiles/ops-browser"
        );
        assert_eq!(env[ENV_CLOUD_BROWSER_HEADLESS], "1");
        assert_eq!(env[ENV_CLOUD_BROWSER_IDLE_POLICY], "always-on");
        assert_eq!(
            env[ENV_CLOUD_BROWSER_KEEP_ALIVE_SECS],
            DEFAULT_KEEP_ALIVE_SECS.to_string()
        );
        assert_eq!(
            env[ENV_CLOUD_BROWSER_HEARTBEAT_SECS],
            DEFAULT_HEARTBEAT_INTERVAL_SECS.to_string()
        );
        assert_eq!(env[ENV_CLOUD_BROWSER_VIEWPORT], "1440x900");
        assert!(env[ENV_CLOUD_BROWSER_CEF_FLAGS].contains("--headless=new"));
    }

    #[test]
    fn validation_rejects_traversal_shell_injection_and_insecure_flags() {
        assert!(CloudBrowserPreset::for_host("../escape").is_err());
        assert!(CloudBrowserPreset::for_host("-bad").is_err());
        assert!(CloudBrowserPreset::for_host("bad name").is_err());

        let mut bad_dir = BrowserCloudProfileConfig::for_profile("ok").unwrap();
        bad_dir.profile_dir = "/tmp/arbitrary".to_owned();
        assert!(bad_dir.validate().is_err());

        for bad_path in [
            "/tmp/evil/.ferryx-cloud/browser-profiles/ok",
            "relative/.ferryx-cloud/browser-profiles/ok",
            "~/.ferryx-cloud/browser-profiles/",
            "~/.ferryx-cloud/browser-profiles/ok/nested",
            "~/.ferryx-cloud/browser-profiles/ok\tbad",
            "~/.ferryx-cloud/browser-profiles/../ssh",
        ] {
            let mut cfg = BrowserCloudProfileConfig::for_profile("ok").unwrap();
            cfg.profile_dir = bad_path.to_owned();
            assert!(cfg.validate().is_err(), "`{bad_path}` must be rejected");
        }
        for good_path in [
            "~/.ferryx-cloud/browser-profiles/ok",
            "/home/ubuntu/.ferryx-cloud/browser-profiles/ok",
            "/Users/alice/.ferryx-cloud/browser-profiles/ok",
            "/root/.ferryx-cloud/browser-profiles/ok",
        ] {
            let mut cfg = BrowserCloudProfileConfig::for_profile("ok").unwrap();
            cfg.profile_dir = good_path.to_owned();
            assert!(cfg.validate().is_ok(), "`{good_path}` should be accepted");
        }

        for forbidden in [
            "--disable-web-security",
            "--DISABLE-WEB-SECURITY",
            "--Ignore-Certificate-Errors",
            "--user-data-dir=/tmp/hijack",
            "--USER-DATA-DIR=/tmp/hijack",
            "--no-sandbox",
            "--No-Sandbox",
        ] {
            let mut bad_flag = BrowserCloudProfileConfig::for_profile("ok").unwrap();
            bad_flag.cef_flags.push(forbidden.to_owned());
            assert!(
                bad_flag.validate().is_err(),
                "`{forbidden}` must be rejected"
            );
        }

        let mut shell_flag = BrowserCloudProfileConfig::for_profile("ok").unwrap();
        shell_flag.cef_flags.push("--flag;rm -rf ~".to_owned());
        assert!(shell_flag.validate().is_err());

        let mut bad_keep_alive = BrowserCloudProfileConfig::for_profile("ok").unwrap();
        bad_keep_alive.keep_alive_secs = 10;
        assert!(bad_keep_alive.validate().is_err());

        let mut bad_viewport = BrowserCloudProfileConfig::for_profile("ok").unwrap();
        bad_viewport.viewport_width = 100;
        assert!(bad_viewport.validate().is_err());
    }

    #[test]
    fn idle_policy_parser_accepts_known_policies_and_rejects_unknown() {
        assert_eq!(
            BrowserIdleKeepAlivePolicy::parse("always-on").unwrap(),
            BrowserIdleKeepAlivePolicy::AlwaysOn
        );
        assert_eq!(
            BrowserIdleKeepAlivePolicy::parse("keep-warm").unwrap(),
            BrowserIdleKeepAlivePolicy::KeepWarm
        );
        assert_eq!(
            BrowserIdleKeepAlivePolicy::parse("idle-stop").unwrap(),
            BrowserIdleKeepAlivePolicy::IdleStop
        );
        assert!(BrowserIdleKeepAlivePolicy::parse("never").is_err());
    }
}
