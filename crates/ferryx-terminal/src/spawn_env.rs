use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountHomeEnv {
    Claude(PathBuf),
    Codex(PathBuf),
}

impl AccountHomeEnv {
    /// The variable the provider's CLI reads its home from, and that home.
    pub fn variable(&self) -> (&'static str, &Path) {
        match self {
            Self::Claude(path) => ("CLAUDE_CONFIG_DIR", path),
            Self::Codex(path) => ("CODEX_HOME", path),
        }
    }
}

/// Trusted paths resolved by the spawning daemon (or by the remote staging layer).
#[derive(Debug, Clone, Default)]
pub struct PaneEnvInputs {
    pub agent_integration_enabled: bool,
    pub resolved_account_home: Option<AccountHomeEnv>,
    pub guard_snapshot_path: Option<PathBuf>,
    pub git_shim_dir: Option<PathBuf>,
    pub real_git_path: Option<PathBuf>,
    pub git_hooks_dir: Option<PathBuf>,
    pub attribution_bin: Option<PathBuf>,
    /// A folder put first on `PATH`, in front of every other: the hub's command guard.
    pub path_prefix: Option<PathBuf>,
}

/// Names removed even when no replacement integration is enabled.
pub const STALE_PANE_ENV: &[&str] = &[
    "FERRYX_GIT_HOOK_ACTIVE",
    "FERRYX_GIT_SHIM_DEPTH",
    "FERRYX_GIT_CONFIG_START",
    "FERRYX_GIT_CONFIG_LEN",
    "FERRYX_GUARD_SNAPSHOT",
    "FERRYX_REAL_GIT",
    "FERRYX_GIT_SHIM_DIR",
    "FERRYX_ATTRIBUTION_BIN",
    ferryx_foundation::constants::AGENT_INTEGRATION_ENV,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedPaneEnv {
    pub env: Vec<(String, String)>,
    pub shim_rejected_self_referential: bool,
}

/// Pure environment composition. No process environment, filesystem, or PATH discovery is read.
/// A malformed Git config vector is preserved untouched; hooks are omitted for that invocation.
pub fn compose_pane_env(
    inherited: &[(String, String)],
    inputs: &PaneEnvInputs,
    windows_path_sep: bool,
) -> ComposedPaneEnv {
    let mut env: BTreeMap<String, String> = inherited
        .iter()
        .map(|(key, value)| {
            let key = if windows_path_sep
                && (key.eq_ignore_ascii_case("GIT_CONFIG_COUNT")
                    || key.to_ascii_uppercase().starts_with("GIT_CONFIG_KEY_")
                    || key.to_ascii_uppercase().starts_with("GIT_CONFIG_VALUE_"))
            {
                key.to_ascii_uppercase()
            } else {
                key.clone()
            };
            (key, value.clone())
        })
        .collect();
    // Windows environment names are case insensitive, including stale inherited markers.
    if windows_path_sep {
        env.retain(|key, _| {
            !STALE_PANE_ENV
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name))
        });
    } else {
        for key in STALE_PANE_ENV {
            env.remove(*key);
        }
    }
    let mut shim_rejected_self_referential = false;
    if inputs.agent_integration_enabled {
        if let Some(shim) = &inputs.git_shim_dir {
            shim_rejected_self_referential = inputs.real_git_path.as_ref().is_some_and(|git| {
                let normalize = |path: &Path| {
                    let text = path.to_string_lossy().replace('\\', "/");
                    let text = if windows_path_sep {
                        text.to_ascii_lowercase()
                    } else {
                        text
                    };
                    let mut parts = Vec::new();
                    for part in text.split('/') {
                        match part {
                            "" | "." => {}
                            ".." => {
                                parts.pop();
                            }
                            _ => parts.push(part),
                        }
                    }
                    parts.join("/")
                };
                let dir = normalize(shim);
                let git = normalize(git);
                git == dir || git.starts_with(&format!("{dir}/"))
            });
            if !shim_rejected_self_referential {
                if prepend_path(&mut env, shim, windows_path_sep) {
                    env.insert(
                        "FERRYX_GIT_SHIM_DIR".into(),
                        shim.to_string_lossy().into_owned(),
                    );
                }
                if env.contains_key("FERRYX_GIT_SHIM_DIR") {
                    if let Some(git) = &inputs.real_git_path {
                        // Relative paths and paths with parent traversal are not resolved executables.
                        let text = git.to_string_lossy();
                        let absolute = if windows_path_sep {
                            text.starts_with("\\\\")
                                || text
                                    .as_bytes()
                                    .get(1..3)
                                    .is_some_and(|s| s == b":\\" || s == b":/")
                        } else {
                            text.starts_with('/')
                        };
                        let has_parent = text
                            .split(if windows_path_sep {
                                &['/', '\\'][..]
                            } else {
                                &['/'][..]
                            })
                            .any(|part| part == "..");
                        if absolute && !has_parent {
                            env.insert(
                                "FERRYX_REAL_GIT".into(),
                                git.to_string_lossy().into_owned(),
                            );
                        }
                    }
                }
            }
        }
    }
    if let Some(hooks) = &inputs.git_hooks_dir {
        let base = match env.get("GIT_CONFIG_COUNT") {
            None => Some(0usize),
            Some(value) => value.parse::<usize>().ok(),
        };
        if let Some((base, total)) =
            base.and_then(|base| base.checked_add(2).map(|total| (base, total)))
        {
            // Do not overwrite orphaned keys, even outside the advertised vector.
            let vacant = (base..total).all(|i| {
                !env.contains_key(&format!("GIT_CONFIG_KEY_{i}"))
                    && !env.contains_key(&format!("GIT_CONFIG_VALUE_{i}"))
            });
            // Checking the number of supplied keys first keeps a hostile count bounded by input size.
            let valid = base <= env.len() / 2
                && (0..base).all(|i| {
                    env.contains_key(&format!("GIT_CONFIG_KEY_{i}"))
                        && env.contains_key(&format!("GIT_CONFIG_VALUE_{i}"))
                });
            if vacant && valid {
                env.insert(format!("GIT_CONFIG_KEY_{base}"), "core.hooksPath".into());
                env.insert(
                    format!("GIT_CONFIG_VALUE_{base}"),
                    hooks.to_string_lossy().into_owned(),
                );
                env.insert(
                    format!("GIT_CONFIG_KEY_{}", base + 1),
                    "notes.rewriteRef".into(),
                );
                env.insert(
                    format!("GIT_CONFIG_VALUE_{}", base + 1),
                    "refs/notes/ferryx".into(),
                );
                env.insert("GIT_CONFIG_COUNT".into(), total.to_string());
                env.insert("FERRYX_GIT_CONFIG_START".into(), base.to_string());
                env.insert("FERRYX_GIT_CONFIG_LEN".into(), "2".into());
                if let Some(bin) = &inputs.attribution_bin {
                    env.insert(
                        "FERRYX_ATTRIBUTION_BIN".into(),
                        bin.to_string_lossy().into_owned(),
                    );
                }
            }
        }
    }
    if let Some(home) = &inputs.resolved_account_home {
        let (key, path) = home.variable();
        if windows_path_sep {
            env.retain(|name, _| !name.eq_ignore_ascii_case(key));
        }
        env.insert(key.into(), path.to_string_lossy().into_owned());
    }
    if let Some(snapshot) = &inputs.guard_snapshot_path {
        env.insert(
            "FERRYX_GUARD_SNAPSHOT".into(),
            snapshot.to_string_lossy().into_owned(),
        );
    }
    // Last, so that it stays in front of every other folder, the Git shim's included.
    if let Some(prefix) = &inputs.path_prefix {
        prepend_path(&mut env, prefix, windows_path_sep);
    }
    ComposedPaneEnv {
        env: env.into_iter().collect(),
        shim_rejected_self_referential,
    }
}

/// Puts `dir` in front of `env`'s `PATH` (its name as `env` spells it). Returns whether it did:
/// a folder that cannot be joined into a path list leaves `PATH` as it was.
fn prepend_path(env: &mut BTreeMap<String, String>, dir: &Path, windows_path_sep: bool) -> bool {
    let path_key = env
        .keys()
        .find(|key| {
            if windows_path_sep {
                key.eq_ignore_ascii_case("PATH")
            } else {
                *key == "PATH"
            }
        })
        .cloned()
        .unwrap_or_else(|| "PATH".into());
    let inherited_path = env.remove(&path_key).unwrap_or_default();
    let dir_text = dir.to_string_lossy();
    let path = if inherited_path.is_empty() {
        Some(dir_text.into_owned())
    } else if windows_path_sep == cfg!(windows) {
        std::env::join_paths(
            std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&inherited_path)),
        )
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
    } else {
        Some(format!(
            "{dir_text}{}{inherited_path}",
            if windows_path_sep { ';' } else { ':' }
        ))
    };
    match path {
        Some(path) => {
            env.insert(path_key, path);
            true
        }
        None => {
            env.insert(path_key, inherited_path);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hub's guard folder stays first, in front of the Git shim the agent integration adds.
    #[test]
    fn the_path_prefix_stays_in_front_of_the_git_shim() {
        let inputs = PaneEnvInputs {
            agent_integration_enabled: true,
            git_shim_dir: Some("/shim".into()),
            real_git_path: Some("/usr/bin/git".into()),
            path_prefix: Some("/guards".into()),
            ..Default::default()
        };
        let result: BTreeMap<_, _> =
            compose_pane_env(&pairs(&[("PATH", "/chosen")]), &inputs, false)
                .env
                .into_iter()
                .collect();
        assert_eq!(result["PATH"], "/guards:/shim:/chosen");
        let alone = PaneEnvInputs {
            path_prefix: Some("/guards".into()),
            ..Default::default()
        };
        let result: BTreeMap<_, _> = compose_pane_env(&[], &alone, false)
            .env
            .into_iter()
            .collect();
        assert_eq!(result["PATH"], "/guards");
    }

    fn pairs(values: &[(&str, &str)]) -> Vec<(String, String)> {
        values
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect()
    }

    fn hooks() -> PaneEnvInputs {
        PaneEnvInputs {
            git_hooks_dir: Some("/hooks".into()),
            attribution_bin: Some("/helper".into()),
            ..Default::default()
        }
    }

    #[test]
    fn hooks_append_when_count_is_absent() {
        // Given / When
        let result: BTreeMap<_, _> = compose_pane_env(&[], &hooks(), false)
            .env
            .into_iter()
            .collect();
        // Then
        assert_eq!(result["GIT_CONFIG_COUNT"], "2");
        assert_eq!(result["GIT_CONFIG_KEY_0"], "core.hooksPath");
        assert_eq!(result["GIT_CONFIG_VALUE_0"], "/hooks");
        assert_eq!(result["GIT_CONFIG_VALUE_1"], "refs/notes/ferryx");
        assert_eq!(result["FERRYX_GIT_CONFIG_START"], "0");
        assert_eq!(result["FERRYX_GIT_CONFIG_LEN"], "2");
        assert_eq!(result["FERRYX_ATTRIBUTION_BIN"], "/helper");
    }

    #[test]
    fn hooks_preserve_two_existing_entries() {
        // Given
        let inherited = pairs(&[
            ("GIT_CONFIG_COUNT", "2"),
            ("GIT_CONFIG_KEY_0", "core.hooksPath"),
            ("GIT_CONFIG_VALUE_0", "/user hooks"),
            ("GIT_CONFIG_KEY_1", "other.key"),
            ("GIT_CONFIG_VALUE_1", "exact value"),
        ]);
        // When
        let result: BTreeMap<_, _> = compose_pane_env(&inherited, &hooks(), false)
            .env
            .into_iter()
            .collect();
        // Then
        for (key, value) in inherited.iter().filter(|(k, _)| k != "GIT_CONFIG_COUNT") {
            assert_eq!(&result[key], value);
        }
        assert_eq!(result["GIT_CONFIG_COUNT"], "4");
        assert_eq!(result["FERRYX_GIT_CONFIG_START"], "2");
        assert_eq!(result["GIT_CONFIG_KEY_2"], "core.hooksPath");
        assert_eq!(result["GIT_CONFIG_KEY_3"], "notes.rewriteRef");
    }

    #[test]
    fn malformed_counts_and_orphaned_keys_are_preserved() {
        // Given
        for count in ["abc", "", "18446744073709551615", "0", "2"] {
            let inherited = pairs(&[
                ("GIT_CONFIG_COUNT", count),
                ("GIT_CONFIG_KEY_0", "user.key"),
                ("GIT_CONFIG_VALUE_0", "user value"),
            ]);
            // When
            let result: BTreeMap<_, _> = compose_pane_env(&inherited, &hooks(), false)
                .env
                .into_iter()
                .collect();
            // Then
            assert_eq!(result, inherited.into_iter().collect());
        }
    }

    #[test]
    fn stale_markers_are_scrubbed_and_identity_and_path_survive() {
        // Given
        let mut inherited = pairs(&[
            ("PATH", "/chosen/path"),
            ("FERRYX_SESSION_ID", "session"),
            ("FERRYX_WORKTREE_PATH", "/repo"),
            ("FERRYX_WORKSPACE_ID", "workspace"),
            ("FERRYX_PTY_INCARNATION", "incarnation"),
        ]);
        let expected: BTreeMap<_, _> = inherited.iter().cloned().collect();
        inherited.extend(
            STALE_PANE_ENV
                .iter()
                .map(|key| (String::from(*key), "stale".into())),
        );
        // When
        let result: BTreeMap<_, _> = compose_pane_env(&inherited, &PaneEnvInputs::default(), false)
            .env
            .into_iter()
            .collect();
        // Then
        assert_eq!(result, expected);
    }

    #[test]
    fn self_referential_git_skips_shim_prepend() {
        // Given
        for git in ["/shim/git", "/shim/sub/../git", "/real/../shim/git"] {
            let inputs = PaneEnvInputs {
                agent_integration_enabled: true,
                git_shim_dir: Some("/shim".into()),
                real_git_path: Some(git.into()),
                ..Default::default()
            };
            // When
            let result = compose_pane_env(&pairs(&[("PATH", "/bin")]), &inputs, false);
            // Then
            assert!(result.shim_rejected_self_referential);
            assert_eq!(result.env, pairs(&[("PATH", "/bin")]));
        }
    }

    #[test]
    fn shim_uses_windows_separator_and_case_insensitive_path() {
        // Given
        let inputs = PaneEnvInputs {
            agent_integration_enabled: true,
            git_shim_dir: Some(r"C:\shim".into()),
            real_git_path: Some(r"C:\Git\git.exe".into()),
            ..Default::default()
        };
        // When
        let result: BTreeMap<_, _> =
            compose_pane_env(&pairs(&[("Path", r"C:\Windows;C:\tools")]), &inputs, true)
                .env
                .into_iter()
                .collect();
        // Then
        assert_eq!(result["Path"], r"C:\shim;C:\Windows;C:\tools");
        assert_eq!(result["FERRYX_REAL_GIT"], r"C:\Git\git.exe");
        assert_eq!(result["FERRYX_GIT_SHIM_DIR"], r"C:\shim");
    }

    #[test]
    fn disabled_integration_preserves_selected_path() {
        // Given
        let inputs = PaneEnvInputs {
            git_shim_dir: Some("/shim".into()),
            ..Default::default()
        };
        // When
        let result = compose_pane_env(&pairs(&[("PATH", "/shell/policy")]), &inputs, false);
        // Then
        assert_eq!(result.env, pairs(&[("PATH", "/shell/policy")]));
    }

    #[test]
    fn enabled_shim_prepends_without_discovering_paths() {
        let inputs = PaneEnvInputs {
            agent_integration_enabled: true,
            git_shim_dir: Some("/shim".into()),
            real_git_path: Some("/usr/bin/git".into()),
            ..Default::default()
        };
        let result: BTreeMap<_, _> =
            compose_pane_env(&pairs(&[("PATH", "/chosen")]), &inputs, false)
                .env
                .into_iter()
                .collect();
        assert_eq!(result["PATH"], "/shim:/chosen");
        assert_eq!(result["FERRYX_REAL_GIT"], "/usr/bin/git");
    }

    #[test]
    fn explicit_zero_count_appends_hooks() {
        let result: BTreeMap<_, _> =
            compose_pane_env(&pairs(&[("GIT_CONFIG_COUNT", "0")]), &hooks(), false)
                .env
                .into_iter()
                .collect();
        assert_eq!(result["GIT_CONFIG_COUNT"], "2");
        assert_eq!(result["FERRYX_GIT_CONFIG_START"], "0");
    }

    #[test]
    fn windows_self_reference_and_provider_case_overrides_are_handled() {
        let inputs = PaneEnvInputs {
            agent_integration_enabled: true,
            git_shim_dir: Some(r"C:\SHIM".into()),
            real_git_path: Some(r"c:\shim\git.exe".into()),
            resolved_account_home: Some(AccountHomeEnv::Codex(r"C:\account".into())),
            ..Default::default()
        };
        let result = compose_pane_env(
            &pairs(&[
                ("Path", r"C:\Windows"),
                ("codex_home", "stale"),
                ("ferryx_git_shim_depth", "3"),
            ]),
            &inputs,
            true,
        );
        assert!(result.shim_rejected_self_referential);
        let env: BTreeMap<_, _> = result.env.into_iter().collect();
        assert_eq!(env["Path"], r"C:\Windows");
        assert_eq!(env["CODEX_HOME"], r"C:\account");
        assert!(!env.contains_key("codex_home"));
        assert!(!env.contains_key("ferryx_git_shim_depth"));
    }

    #[test]
    fn account_override_changes_only_matching_provider_and_exports_guard() {
        // Given
        for (home, key, other) in [
            (
                AccountHomeEnv::Claude("/account".into()),
                "CLAUDE_CONFIG_DIR",
                "CODEX_HOME",
            ),
            (
                AccountHomeEnv::Codex("/account".into()),
                "CODEX_HOME",
                "CLAUDE_CONFIG_DIR",
            ),
        ] {
            let inputs = PaneEnvInputs {
                resolved_account_home: Some(home),
                guard_snapshot_path: Some("/guard".into()),
                ..Default::default()
            };
            // When
            let result: BTreeMap<_, _> = compose_pane_env(
                &pairs(&[(key, "/stale"), (other, "/untouched")]),
                &inputs,
                false,
            )
            .env
            .into_iter()
            .collect();
            // Then
            assert_eq!(result[key], "/account");
            assert_eq!(result[other], "/untouched");
            assert_eq!(result["FERRYX_GUARD_SNAPSHOT"], "/guard");
        }
    }
}
