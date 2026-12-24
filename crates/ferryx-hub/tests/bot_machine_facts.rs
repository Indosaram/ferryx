//! What a bot other than `default` reads in a daemon whose process also carries the settings of
//! `default`. A test binary of its own, with one test, because it sets the process environment and
//! the active bot.

use std::path::{Path, PathBuf};

use ferryx_hub::hub_env::{set_active_bot, var, var_os};
use ferryx_hub::supervisor_home::{supervisor_home, supervisor_home_in, SupervisorId};

/// Settings and secrets of `default`, in its process environment.
const OF_DEFAULT: &[&str] = &[
    "SLACK_BOT_TOKEN",
    "SLACK_APP_TOKEN",
    "SLACK_HOME_CHANNEL",
    "SLACK_ALLOWED_USERS",
    "FERRYX_HUB_SLACK_OWNER",
    "DISCORD_BOT_TOKEN",
    "TELEGRAM_BOT_TOKEN",
    "FERRYX_HUB_TELEGRAM_OWNER",
    "FERRYX_HUB_ACCOUNT_CHAIN_OPENAI",
    "FERRYX_HUB_WEBHOOK_KEY_FILE",
    "FERRYX_HUB_PII_LITERALS",
    "FERRYX_HUB_OWNER_LANGUAGE",
    "FERRYX_HUB_MHC_THINKING",
    "TYPESAFE_API_KEY",
    "OPENAI_API_KEY",
    "OMON_DEFAULT_EFFORT",
];

/// Facts of the machine, in the process environment alone.
const OF_MACHINE: &[&str] = &[
    "USERPROFILE",
    "TMPDIR",
    "LOCALAPPDATA",
    "LANG",
    "TZ",
    "HTTPS_PROXY",
    "FERRYX_RUNTIME_DIR",
    "FERRYX_DATA_DIR",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
];

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn a_bot_other_than_default_sees_the_machine_and_nothing_of_default() {
    let home = std::env::temp_dir().join(format!("ferryx-hub-facts-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let mhc = home.join("bin").join("mhc");
    // Before any thread of this process reads the environment.
    std::env::set_var("HOME", &home);
    std::env::set_var("FERRYX_HUB_ISOLATED_HOME", &home);
    std::env::set_var("FERRYX_HUB_MHC_BIN", &mhc);
    for key in OF_MACHINE {
        std::env::set_var(key, home.join(key));
    }
    for key in OF_DEFAULT {
        std::env::set_var(key, "of-default");
    }
    let default = SupervisorId::default();
    let work = SupervisorId::parse("work").unwrap();
    write(
        &supervisor_home_in(&home, &default).join("env"),
        "SLACK_HOME_CHANNEL=of-default\nOMON_INBOX_KAKAO_ROOMS=of-default\n",
    );
    write(
        &supervisor_home_in(&home, &work).join("env"),
        "HOME=/not/this/home\nSLACK_APP_TOKEN=of-work\nCODEX_HOME=/of/work\nFERRYX_HUB_MHC_SUPERVISOR=1\n",
    );
    let machine_path = var_os("PATH");

    // The daemon starts as `default`, then hosts `work`.
    assert_eq!(var("SLACK_HOME_CHANNEL").as_deref(), Ok("of-default"));
    set_active_bot(work.clone());

    // The runtime install finds its folder and the program the process names.
    assert_eq!(
        ferryx_hub::meta::supervisor::installed_mhc_dir(),
        supervisor_home(&default).map(|home| home.join("runtime").join("mhc"))
    );
    assert_eq!(
        supervisor_home(&work),
        Some(supervisor_home_in(&home, &work))
    );
    let mhc = mhc.to_string_lossy().into_owned();
    assert_eq!(
        ferryx_hub::meta::supervisor::local_mhc_bin(),
        Some(mhc.clone())
    );
    let engine = ferryx_hub::meta::mhc_profile::MhcProfileConfig::from_env().unwrap();
    assert_eq!(engine.binary, mhc);
    assert_eq!(engine.thinking_level, None, "a setting of default");

    assert_eq!(var_os("HOME").map(PathBuf::from), Some(home.clone()));
    assert_eq!(var_os("PATH"), machine_path);
    for key in OF_MACHINE.iter().filter(|key| **key != "CODEX_HOME") {
        assert_eq!(
            var_os(key).map(PathBuf::from),
            Some(home.join(key)),
            "{key}"
        );
    }
    assert_eq!(
        var("CODEX_HOME").as_deref(),
        Ok("/of/work"),
        "its own choice wins"
    );

    for key in OF_DEFAULT.iter().chain(&["OMON_INBOX_KAKAO_ROOMS"]) {
        let own = (*key == "SLACK_APP_TOKEN").then(|| "of-work".to_owned());
        assert_eq!(var(key).ok(), own, "{key}");
        assert_eq!(var_os(key), own.map(Into::into), "{key}");
    }
    let of_work = supervisor_home_in(&home, &work);
    assert_eq!(
        ferryx_hub::webhooks::default_key_path(),
        Some(of_work.join("secrets").join("webhook.key"))
    );
    assert_eq!(
        ferryx_hub::inbox_prefilter::rules_path(),
        Some(of_work.join("inbox-filters.json"))
    );
    assert_eq!(
        ferryx_hub::chat::buttons::button_actions_path(),
        of_work.join("button-actions.json")
    );
    #[cfg(unix)]
    a_child_of_the_bot_gets_the_facts(&home);

    set_active_bot(default);
    assert_eq!(var("SLACK_BOT_TOKEN").as_deref(), Ok("of-default"));
    std::fs::remove_dir_all(&home).unwrap();
}

/// A button action starts from an empty environment, so it has only what the hub reads for it.
#[cfg(unix)]
fn a_child_of_the_bot_gets_the_facts(home: &Path) {
    let action = ferryx_hub::chat::buttons::ButtonActionConfig {
        command: vec![
            "sh".into(),
            "-c".into(),
            r#"printf '%s|%s|%s' "$HOME" "$TMPDIR" "$SLACK_BOT_TOKEN""#.into(),
        ],
        cwd: None,
        timeout_secs: None,
    };
    let click = ferryx_hub::chat::buttons::ButtonClick {
        namespace: "n".into(),
        action: "a".into(),
        arg: "x".into(),
        token: None,
    };
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(ferryx_hub::chat::buttons::run_button_action(
            &action,
            &click,
            &[],
        ))
        .unwrap();
    let expected = format!("{}|{}|", home.display(), home.join("TMPDIR").display());
    assert_eq!(outcome.stdout, expected);
}
