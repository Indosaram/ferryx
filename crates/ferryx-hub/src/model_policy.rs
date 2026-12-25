//! Where the hub's model comes from: mhc's own configuration, nothing else.
//!
//! The hub names a model only where something explicit pins one: a cron job's
//! `model_override`, or a model the owner set on a session with `/model`. Every other turn launches mhc
//! without `--model`, so mhc's configured default model runs it, and mhc's configured retry
//! fallback (`retry.modelFallback` and `retry.fallbackChains` in its agent settings) is the only
//! fallback a turn gets. The hub keeps no default model, background model, fallback chain or
//! model availability breaker of its own.
//!
//! [`probe`] asks mhc which model it resolves to (an RPC `get_state`, no model call) and reads
//! the fallback chain mhc walks for it. Hub setup records the answer ([`record`]) so the setup
//! status reports it ([`recorded`]). [`default_model`] serves the few paths that need a concrete
//! model id without running a turn (summary pricing, the mail brief's direct completion).
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

/// Hub env keys that used to choose the hub's models. Nothing reads them any more; setup
/// reports the ones still present so the owner can delete them, and env import never writes
/// them.
pub const RETIRED_MODEL_KEYS: &[&str] = &[
    "OMON_DEFAULT_MODEL",
    "DEFAULT_MODEL",
    "OMON_BACKGROUND_MODEL",
    "OMON_MODEL_SMALL",
    "OMON_OMO_FALLBACK_MODEL",
    "FERRYX_HUB_MHC_PROVIDER",
    "FERRYX_HUB_MHC_MODEL",
    "FERRYX_HUB_MHC_BACKGROUND_PROVIDER",
    "FERRYX_HUB_MHC_BACKGROUND_MODEL",
];

/// `hub_meta` key of the last [`probe`] hub setup ran ([`ModelProbe`] as JSON).
pub const PROBE_KEY: &str = "supervisor_mhc_models";
/// `engineFault.code` when mhc resolved no default model, or could not be asked.
pub const MHC_MODEL_UNRESOLVED: &str = "MHC_MODEL_UNRESOLVED";

const PROBE_ID: &str = "ferryx-model-probe";
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long [`default_model`] reuses one probe answer.
const DEFAULT_MODEL_TTL: Duration = Duration::from_secs(600);
/// When [`default_model`] last probed, and what it found.
type CachedModel = (Instant, Option<String>);

/// The retired model keys `env` still holds, in key order.
pub fn retired_keys_in(env: &BTreeMap<String, String>) -> Vec<String> {
    env.keys()
        .filter(|key| RETIRED_MODEL_KEYS.contains(&key.as_str()))
        .cloned()
        .collect()
}

/// mhc's model configuration as the hub reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MhcModels {
    /// `provider/model` mhc resolves its default model to.
    pub default_model: String,
    /// `retry.modelFallback` of mhc's agent settings (mhc's default: on).
    pub model_fallback: bool,
    /// `retry.fallbackChains[<default model>]` of mhc's agent settings. Empty: mhc's built-in
    /// chain for that model, if any.
    pub fallback_chain: Vec<String>,
}

/// What the last probe found: mhc's models, or why they could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProbe {
    pub checked_at: String,
    pub models: Option<MhcModels>,
    pub error: Option<String>,
}

fn non_empty(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// `provider/model` of a `model` object in mhc's session state.
pub fn model_name(model: &Value) -> Option<String> {
    Some(format!(
        "{}/{}",
        non_empty(&model["provider"])?,
        non_empty(&model["id"])?
    ))
}

/// The (provider, model) mhc's agent settings file at `path` names as the default. `None` when
/// the file is missing, unreadable or names none.
pub async fn configured_default(path: &std::path::Path) -> Option<(String, String)> {
    let settings: Value = serde_json::from_slice(&tokio::fs::read(path).await.ok()?).ok()?;
    Some((
        non_empty(&settings["defaultProvider"])?,
        non_empty(&settings["defaultModel"])?,
    ))
}

/// Reads mhc's `get_state` answer (`state`) and its agent settings (`settings`).
pub fn models_from(state: &Value, settings: &Value) -> Result<MhcModels, String> {
    let default_model = model_name(&state["model"]).ok_or(
        "mhc resolved no default model; set defaultProvider and defaultModel in its settings",
    )?;
    let retry = &settings["retry"];
    let fallback_chain = retry["fallbackChains"][default_model.as_str()]
        .as_array()
        .map(|chain| {
            chain
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(MhcModels {
        model_fallback: retry["modelFallback"].as_bool().unwrap_or(true),
        default_model,
        fallback_chain,
    })
}

/// Asks the mhc the hub launches which model it resolves to, and reads the fallback chain it
/// walks for that model. Launches mhc once; no model call is made.
pub async fn probe() -> Result<MhcModels, String> {
    let (binary, settings) = crate::running_bot::spawn_blocking(|| {
        let settings = crate::meta::supervisor::agent_dir()
            .and_then(|dir| std::fs::read(dir.join("settings.json")).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or(Value::Null);
        (crate::meta::supervisor::mhc_bin(), settings)
    })
    .await
    .map_err(|error| format!("mhc probe preparation failed: {error}"))?;
    let state = tokio::time::timeout(PROBE_TIMEOUT, get_state(&binary))
        .await
        .map_err(|_| {
            format!(
                "{binary} did not answer get_state within {}s",
                PROBE_TIMEOUT.as_secs()
            )
        })??;
    models_from(&state, &settings)
}

async fn get_state(binary: &str) -> Result<Value, String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut command = crate::child_env::command(binary);
    command
        .args(["--mode", "rpc", "--no-session"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(dir) = crate::meta::supervisor::agent_dir() {
        command.env("MAHO_CODING_AGENT_DIR", dir);
    }
    if let Some(home) = crate::hub_env::home() {
        command.current_dir(home);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("spawn {binary}: {error}"))?;
    let mut stdin = child.stdin.take().ok_or("mhc stdin was not piped")?;
    let request = format!("{}\n", json!({"type": "get_state", "id": PROBE_ID}));
    stdin
        .write_all(request.as_bytes())
        .await
        .map_err(|error| format!("write get_state: {error}"))?;
    stdin
        .flush()
        .await
        .map_err(|error| format!("write get_state: {error}"))?;
    let stdout = child.stdout.take().ok_or("mhc stdout was not piped")?;
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|error| format!("read get_state: {error}"))?
    {
        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if frame["id"] != PROBE_ID || frame["type"] != "response" {
            continue;
        }
        drop(stdin);
        let _ = child.kill().await;
        return if frame["success"] == true {
            Ok(frame["data"].clone())
        } else {
            Err(format!(
                "mhc get_state failed: {}",
                frame["error"].as_str().unwrap_or("unknown error")
            ))
        };
    }
    Err(format!("{binary} exited before answering get_state"))
}

/// Stores the outcome of a [`probe`] for the setup status.
pub async fn record(pool: &SqlitePool, outcome: &Result<MhcModels, String>) -> sqlx::Result<()> {
    let probe = ModelProbe {
        checked_at: chrono::Utc::now().to_rfc3339(),
        models: outcome.as_ref().ok().cloned(),
        error: outcome.as_ref().err().cloned(),
    };
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(PROBE_KEY)
    .bind(serde_json::to_string(&probe).unwrap_or_default())
    .execute(pool)
    .await?;
    Ok(())
}

/// The last probe hub setup recorded, if any.
pub async fn recorded(pool: &SqlitePool) -> sqlx::Result<Option<ModelProbe>> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(PROBE_KEY)
        .fetch_optional(pool)
        .await?;
    Ok(value.and_then(|value| serde_json::from_str(&value).ok()))
}

/// mhc's default model (`provider/model`), probed at most once per [`DEFAULT_MODEL_TTL`].
/// `None` when mhc could not be asked; the failure is logged.
pub async fn default_model() -> Option<String> {
    static CACHE: crate::running_bot::BotSlot<CachedModel> = crate::running_bot::BotSlot::new();
    if let Some((at, model)) = CACHE.get() {
        if at.elapsed() < DEFAULT_MODEL_TTL {
            return model;
        }
    }
    let model = match probe().await {
        Ok(models) => Some(models.default_model),
        Err(error) => {
            tracing::warn!(%error, "mhc's default model was not resolved");
            None
        }
    };
    CACHE.set((Instant::now(), model.clone()));
    model
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_model_and_its_chain_come_from_mhc() {
        let state = json!({"model": {"provider": "hms", "id": "deepseek-v4.1-flash-free"}});
        let settings = json!({"retry": {"modelFallback": true, "fallbackChains": {
            "hms/deepseek-v4.1-flash-free": ["mahoquot/gemini-4-neon-xhigh"],
            "mahoquot/gpt-6-luna": ["hms/deepseek-v4.1-flash-free"]
        }}});
        assert_eq!(
            models_from(&state, &settings),
            Ok(MhcModels {
                default_model: "hms/deepseek-v4.1-flash-free".into(),
                model_fallback: true,
                fallback_chain: vec!["mahoquot/gemini-4-neon-xhigh".into()],
            })
        );
        // mhc turns model fallback on unless its settings turn it off.
        let bare = models_from(&state, &Value::Null).unwrap();
        assert!(bare.model_fallback);
        assert!(bare.fallback_chain.is_empty());
        let off = json!({"retry": {"modelFallback": false}});
        assert!(!models_from(&state, &off).unwrap().model_fallback);
    }

    #[test]
    fn a_state_without_a_model_is_unresolved() {
        assert!(models_from(&json!({"model": null}), &Value::Null).is_err());
        assert!(models_from(
            &json!({"model": {"provider": "hms", "id": " "}}),
            &Value::Null
        )
        .is_err());
    }

    #[test]
    fn only_retired_model_keys_are_reported() {
        let env: BTreeMap<String, String> = [
            ("OMON_BACKGROUND_MODEL", "mahoquot/gpt-6-luna"),
            ("FERRYX_HUB_MHC_MODEL", "claude-opus-5-5"),
            ("FERRYX_HUB_MHC_BIN", "/opt/mhc"),
            ("OMON_WHISPER_MODEL", "/models/ggml.bin"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
        assert_eq!(
            retired_keys_in(&env),
            ["FERRYX_HUB_MHC_MODEL", "OMON_BACKGROUND_MODEL"]
        );
    }

    #[tokio::test]
    async fn a_probe_outcome_is_recorded_and_read_back() {
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(recorded(&pool).await.unwrap(), None);
        let models = MhcModels {
            default_model: "hms/deepseek-v4.1-flash-free".into(),
            model_fallback: true,
            fallback_chain: Vec::new(),
        };
        record(&pool, &Ok(models.clone())).await.unwrap();
        let probe = recorded(&pool).await.unwrap().unwrap();
        assert_eq!((probe.models, probe.error), (Some(models), None));
        record(&pool, &Err("spawn mhc: not found".into()))
            .await
            .unwrap();
        let probe = recorded(&pool).await.unwrap().unwrap();
        assert_eq!(
            (probe.models, probe.error.as_deref()),
            (None, Some("spawn mhc: not found"))
        );
    }
}
