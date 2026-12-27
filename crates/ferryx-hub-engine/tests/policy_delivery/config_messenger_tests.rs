use ferryx_hub_engine::config::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use serde::Deserialize;
use ferryx_hub_engine::chat::adapter::{adapter_for, adapters, default_home};
use ferryx_hub_engine::chat::router::ProfileRoute;
use ferryx_hub_engine::error::{HubError, Result};

#[test]
fn slack_home_channel_takes_the_first_id_and_a_blank_override_keeps_the_file() {
    assert_eq!(
        normalize_slack_home(" #C0C9XG5FP8W , COTHER ").as_deref(),
        Some("C0C9XG5FP8W")
    );
    assert_eq!(normalize_slack_home(" , ").as_deref(), None);
    let parsed: HubConfig =
        serde_json::from_str(r#"{"slackHomeChannel":" from-file "}"#).unwrap();
    assert_eq!(parsed.setting("slackHomeChannel"), Some(" from-file "));
    let mut config = parsed;
    config.apply_env_overrides(|key| (key == "SLACK_HOME_CHANNEL").then(|| "  ".to_owned()));
    assert_eq!(config.setting("slackHomeChannel"), Some(" from-file "));
    config.apply_env_overrides(|key| {
        (key == "SLACK_HOME_CHANNEL").then(|| "CHOME,COTHER".to_owned())
    });
    assert_eq!(config.setting("slackHomeChannel"), Some("CHOME"));
}

#[test]
fn a_hub_secret_file_is_used_when_the_environment_is_empty() {
    let dir = std::env::temp_dir().join(format!("ferryx-hub-secret-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".ferryx/hub/secrets")).unwrap();
    std::fs::write(
        dir.join(".ferryx/hub/secrets/slack-bot-token"),
        "xoxb-from-file\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".ferryx/hub/secrets/slack-app-token"),
        "not-an-app-token\n",
    )
    .unwrap();
    let bot = secret_from_lookup(
        "SLACK_BOT_TOKEN",
        |_| None,
        |path| std::fs::read_to_string(path).ok(),
        Some(&dir),
    );
    assert_eq!(bot.as_deref(), Some("xoxb-from-file"));
    let app = secret_from_lookup(
        "SLACK_APP_TOKEN",
        |_| None,
        |path| std::fs::read_to_string(path).ok(),
        Some(&dir),
    );
    assert!(app.is_none());
    let env = secret_from_lookup(
        "SLACK_BOT_TOKEN",
        |key| (key == "SLACK_BOT_TOKEN").then(|| "xoxb-from-env".into()),
        |_| None,
        Some(&dir),
    );
    assert_eq!(env.as_deref(), Some("xoxb-from-env"));
}

#[test]
fn a_stored_telegram_token_is_read_back_from_a_private_file() {
    let dir =
        std::env::temp_dir().join(format!("ferryx-hub-telegram-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(store_secret_at("FERRYX_HUB_TELEGRAM_TOKEN", "  ", &dir).is_err());
    assert!(store_secret_at("NOT_A_SECRET", "x", &dir).is_err());
    let path = store_secret_at("FERRYX_HUB_TELEGRAM_TOKEN", " 123:stored \n", &dir).unwrap();
    assert_eq!(path, dir.join(".ferryx/hub/secrets/telegram-bot-token"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    assert_eq!(
        secret_from_lookup("FERRYX_HUB_TELEGRAM_TOKEN", |_| None, read, Some(&dir)).as_deref(),
        Some("123:stored")
    );
    assert!(remove_secret_at("FERRYX_HUB_TELEGRAM_TOKEN", &dir).unwrap());
    assert!(!remove_secret_at("FERRYX_HUB_TELEGRAM_TOKEN", &dir).unwrap());
    assert_eq!(
        secret_from_lookup("FERRYX_HUB_TELEGRAM_TOKEN", |_| None, read, Some(&dir)),
        None
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_telegram_token_reads_its_hub_secret_file_and_the_environment() {
    let dir = std::env::temp_dir().join(format!("ferryx-hub-telegram-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".ferryx/hub/secrets")).unwrap();
    std::fs::write(
        dir.join(".ferryx/hub/secrets/telegram-bot-token"),
        "123:from-file\n",
    )
    .unwrap();
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    assert_eq!(
        secret_from_lookup("FERRYX_HUB_TELEGRAM_TOKEN", |_| None, read, Some(&dir)).as_deref(),
        Some("123:from-file")
    );
    let env =
        |key: &str| (key == "FERRYX_HUB_TELEGRAM_TOKEN").then(|| " 123:from-env ".to_owned());
    assert_eq!(
        secret_from_lookup("FERRYX_HUB_TELEGRAM_TOKEN", env, read, Some(&dir)).as_deref(),
        Some("123:from-env")
    );
    let _ = std::fs::remove_dir_all(&dir);
}
