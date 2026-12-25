//! The models each built-in harness kind can run (offered by the composer's model picker) and the
//! flags that carry a turn's model, reasoning effort and images to that kind's CLI.
//!
//! The lists follow each CLI's own catalog, checked 2026-12-18: Claude Code 2.1.348 (`claude
//! --help`: `--model`, `--effort low|medium|high|xhigh|max`, `--add-dir`) with the Claude models
//! overview, and codex-cli 0.169.0 (`codex exec --help`: `-m`, `-c key=value`, `-i <FILE>`) with
//! its `models_cache.json`. A kind without a list (mhc, OpenCode, Cursor, ACP, custom) offers its
//! profile's default model, and takes no effort or images except through its own arg templates.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{HarnessKind, PermissionMode};

/// One model a harness can run, as the composer's model picker shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessModel {
    /// Sent back as `modelOverride` and passed to the CLI as its model.
    pub id: String,
    pub name: String,
    pub context_tokens: u64,
    /// Accepts image input.
    pub images: bool,
    /// Reasoning effort levels, lowest first, spelled as the CLI takes them (`effortOverride`).
    /// Empty when the CLI has no effort control for this model.
    pub efforts: Vec<String>,
    /// The level the model runs at when a turn names none.
    pub default_effort: Option<String>,
}

struct ModelSpec {
    id: &'static str,
    name: &'static str,
    context_tokens: u64,
    images: bool,
    efforts: &'static [&'static str],
    default_effort: Option<&'static str>,
}

/// `claude --effort`: every current Claude model takes all five levels.
const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// Codex `model_reasoning_effort`, per `supported_reasoning_levels` in its model catalog.
const CODEX_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const CODEX_EFFORTS_ULTRA: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

const CLAUDE_CODE_MODELS: &[ModelSpec] = &[
    ModelSpec {
        id: "claude-opus-5-5",
        name: "Opus 5.5",
        context_tokens: 1_000_000,
        images: true,
        efforts: CLAUDE_EFFORTS,
        default_effort: Some("medium"),
    },
    ModelSpec {
        id: "claude-fable-5-2",
        name: "Fable 5.2",
        context_tokens: 1_000_000,
        images: true,
        efforts: CLAUDE_EFFORTS,
        default_effort: Some("high"),
    },
    ModelSpec {
        id: "claude-sonnet-5-5",
        name: "Sonnet 5.5",
        context_tokens: 1_000_000,
        images: true,
        efforts: CLAUDE_EFFORTS,
        default_effort: Some("high"),
    },
    ModelSpec {
        id: "claude-haiku-5-5",
        name: "Haiku 5.5",
        context_tokens: 1_000_000,
        images: true,
        efforts: CLAUDE_EFFORTS,
        default_effort: Some("medium"),
    },
];

const CODEX_MODELS: &[ModelSpec] = &[
    ModelSpec {
        id: "gpt-6-luna",
        name: "GPT-6-Luna",
        context_tokens: 272_000,
        images: true,
        efforts: CODEX_EFFORTS,
        default_effort: Some("medium"),
    },
    ModelSpec {
        id: "gpt-5.6-terra",
        name: "GPT-5.6-Terra",
        context_tokens: 272_000,
        images: true,
        efforts: CODEX_EFFORTS_ULTRA,
        default_effort: Some("medium"),
    },
    ModelSpec {
        id: "gpt-5.6-luna",
        name: "GPT-5.6-Luna",
        context_tokens: 272_000,
        images: true,
        efforts: CODEX_EFFORTS,
        default_effort: Some("medium"),
    },
];

fn specs(kind: HarnessKind) -> &'static [ModelSpec] {
    match kind {
        HarnessKind::ClaudeCode => CLAUDE_CODE_MODELS,
        HarnessKind::Codex => CODEX_MODELS,
        HarnessKind::Mhc
        | HarnessKind::OpenCode
        | HarnessKind::Cursor
        | HarnessKind::Acp
        | HarnessKind::Custom => &[],
    }
}

impl ModelSpec {
    fn to_model(&self) -> HarnessModel {
        HarnessModel {
            id: self.id.to_owned(),
            name: self.name.to_owned(),
            context_tokens: self.context_tokens,
            images: self.images,
            efforts: self.efforts.iter().map(|e| (*e).to_owned()).collect(),
            default_effort: self.default_effort.map(str::to_owned),
        }
    }
}

/// The models `kind` offers; empty for a kind whose CLI has no catalog here.
pub fn models_for(kind: HarnessKind) -> Vec<HarnessModel> {
    specs(kind).iter().map(ModelSpec::to_model).collect()
}

/// The catalog entry for `model` on `kind`, if the kind lists it.
pub fn find_model(kind: HarnessKind, model: &str) -> Option<HarnessModel> {
    specs(kind)
        .iter()
        .find(|spec| spec.id == model)
        .map(ModelSpec::to_model)
}

/// Whether the profile's own arguments already contain one of `markers` (a placeholder, or a
/// config key such as `model_reasoning_effort=`) or one of `flags` (alone or as `flag=value`),
/// so the built-in flag must not be added a second time.
fn profile_sets(args: &[String], markers: &[&str], flags: &[&str]) -> bool {
    args.iter().any(|arg| {
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        markers.iter().any(|marker| arg.contains(marker)) || flags.contains(&flag)
    })
}

/// What a turn hands a built-in kind's CLI beyond the profile's own arguments.
pub(super) struct KindTurn<'a> {
    pub model: Option<&'a str>,
    /// An effort the model's catalog entry lists.
    pub effort: Option<&'a str>,
    /// The turn's effective access mode.
    pub permission: PermissionMode,
    pub images: &'a [PathBuf],
    pub image_dir: Option<&'a Path>,
}

/// The flags appended after the profile's arguments for a built-in kind: Claude Code gets
/// `--model`, `--effort`, `--permission-mode` and `--add-dir <image dir>` (its images are named
/// in the prompt, see [`prompt_with_images`]); Codex gets `-m`,
/// `-c model_reasoning_effort=<effort>`, its sandbox flag and `--image=<path>` per image. A flag
/// the profile already sets is not added again. Variadic options (`--add-dir`, `--image`) come
/// last so they swallow no positional.
pub(super) fn kind_args(
    kind: HarnessKind,
    profile_args: &[String],
    turn: &KindTurn<'_>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let (model_flags, effort_flags, effort_markers): (&[&str], &[&str], &[&str]) = match kind {
        HarnessKind::ClaudeCode => (&["--model"][..], &["--effort"][..], &["{effort}"][..]),
        HarnessKind::Codex => (
            &["-m", "--model"][..],
            &[][..],
            &["{effort}", "model_reasoning_effort="][..],
        ),
        HarnessKind::Mhc
        | HarnessKind::OpenCode
        | HarnessKind::Cursor
        | HarnessKind::Acp
        | HarnessKind::Custom => return out,
    };
    if let Some(model) = turn.model {
        if !profile_sets(profile_args, &["{model}"], model_flags) {
            out.push(model_flags[0].to_owned());
            out.push(model.to_owned());
        }
    }
    if let Some(effort) = turn.effort {
        if !profile_sets(profile_args, effort_markers, effort_flags) {
            if kind == HarnessKind::Codex {
                out.push("-c".to_owned());
                out.push(format!("model_reasoning_effort={effort}"));
            } else {
                out.push("--effort".to_owned());
                out.push(effort.to_owned());
            }
        }
    }
    if !profile_sets(profile_args, &[], permission_flags(kind)) {
        let flags = permission_args(kind, turn.permission);
        out.extend(flags.iter().map(|flag| (*flag).to_owned()));
    }
    if kind == HarnessKind::Codex {
        // One `--image=<path>` token per file. Codex splits the value on commas, so the caller
        // refuses a path holding one (`check_image_args`).
        for image in turn.images {
            out.push(format!("--image={}", image.to_string_lossy()));
        }
    } else if let Some(dir) = turn.image_dir {
        out.push("--add-dir".to_owned());
        out.push(dir.to_string_lossy().into_owned());
    }
    out
}

/// The flags that already pick a built-in kind's access mode when a profile sets one.
fn permission_flags(kind: HarnessKind) -> &'static [&'static str] {
    if kind == HarnessKind::Codex {
        &[
            "-s",
            "--sandbox",
            "--dangerously-bypass-approvals-and-sandbox",
            "--yolo",
            "--full-auto",
        ]
    } else {
        &["--permission-mode", "--dangerously-skip-permissions"]
    }
}

/// Whether [`kind_args`] is certain to hold a supervised turn to supervised access: a kind with an
/// access-mode flag whose profile neither sets one nor pre-approves tools, also not inside a
/// longer argument such as a `sh -c` script.
pub(super) fn enforces_supervised(kind: HarnessKind, profile_args: &[String]) -> bool {
    if !matches!(kind, HarnessKind::ClaudeCode | HarnessKind::Codex) {
        return false;
    }
    let flags = permission_flags(kind);
    let mut markers: Vec<&str> = flags
        .iter()
        .copied()
        .filter(|flag| flag.starts_with("--"))
        .collect();
    if kind == HarnessKind::ClaudeCode {
        // A settings file or object can pre-approve tools too, with `permissions.allow`.
        markers.extend(["--allowedTools", "--allowed-tools", "--settings"]);
    }
    !profile_sets(profile_args, &markers, flags)
}

/// The CLI flags that put a built-in kind in an access mode. Every mode is non-interactive: a
/// supervised Claude Code turn denies unapproved tools (`dontAsk`) instead of waiting on a prompt,
/// and a supervised or plan Codex turn runs read-only.
fn permission_args(kind: HarnessKind, mode: PermissionMode) -> &'static [&'static str] {
    match (kind, mode) {
        (HarnessKind::ClaudeCode, PermissionMode::Supervised) => &["--permission-mode", "dontAsk"],
        (HarnessKind::ClaudeCode, PermissionMode::Auto) => &["--permission-mode", "auto"],
        (HarnessKind::ClaudeCode, PermissionMode::Plan) => &["--permission-mode", "plan"],
        (HarnessKind::ClaudeCode, PermissionMode::FullAccess) => {
            &["--permission-mode", "bypassPermissions"]
        }
        (HarnessKind::Codex, PermissionMode::Supervised | PermissionMode::Plan) => {
            &["-s", "read-only"]
        }
        (HarnessKind::Codex, PermissionMode::Auto) => &["-s", "workspace-write"],
        (HarnessKind::Codex, PermissionMode::FullAccess) => {
            &["--dangerously-bypass-approvals-and-sandbox"]
        }
        _ => &[],
    }
}

/// The prompt a kind's CLI receives. Claude Code has no image flag in print mode: it reads image
/// files named in the prompt with its Read tool, from the directory `--add-dir` grants it.
pub(super) fn prompt_with_images(kind: HarnessKind, prompt: &str, images: &[PathBuf]) -> String {
    if kind != HarnessKind::ClaudeCode || images.is_empty() {
        return prompt.to_owned();
    }
    let mut out = format!("{prompt}\n\nAttached images (read each file to see it):");
    for image in images {
        out.push_str("\n- ");
        out.push_str(&image.to_string_lossy());
    }
    out
}
