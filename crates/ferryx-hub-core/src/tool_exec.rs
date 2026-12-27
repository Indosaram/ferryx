//! Command execution and skill-directory discovery helpers shared by autonomy, slash commands,
//! tools, and HTTP routes.
use std::path::PathBuf;

use serde_json::Value;

use crate::effect::{classify_command, requires_always_ask, Effect};
use crate::error::{HubError, Result};

pub async fn run_allowed(command: &str, approved: bool) -> Result<String> {
    let class = classify_command(command, None);
    if !approved && (requires_always_ask(class.effect, false) || !effect_may_run(class.effect)) {
        return Err(HubError::message(format!(
            "effect {} needs owner approval before it runs",
            class.effect.as_str()
        )));
    }
    run_command(command).await
}

fn effect_may_run(effect: Effect) -> bool {
    matches!(effect, Effect::Read | Effect::Draft)
}

pub async fn run_command(command: &str) -> Result<String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        crate::child_env::command("sh")
            .arg("-c")
            .arg(command)
            .output(),
    )
    .await
    .map_err(|_| HubError::message("tool command timed out"))?
    .map_err(|error| HubError::message(error.to_string()))?;
    if !output.status.success() {
        return Err(HubError::message(format!(
            "tool command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn skills_root(args: &Value) -> Option<PathBuf> {
    args.get("root")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| {
            crate::hub_env::var_os("HERMES_HOME").map(|root| PathBuf::from(root).join("skills"))
        })
        .or_else(|| {
            crate::hub_env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".hermes").join("skills"))
        })
}

pub fn list_skills(root: Option<PathBuf>) -> Vec<String> {
    let Some(root) = root else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            if let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) {
                names.push(name.to_owned());
            }
        } else if path.join("SKILL.md").is_file() {
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                names.push(name.to_owned());
            }
        }
    }
    names.sort();
    names
}
