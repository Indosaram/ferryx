//! The model a hub turn runs on when the hub starts it itself.
//!
//! Only the owner's own conversations (the owner DM and the Slack threads they talk in) run on
//! the session's model. Every turn the hub starts by itself runs on [`background_model`]: cron
//! agent jobs, lane events outside the owner DM, judge and kibitzer turns, and the retry after a
//! failed turn. A job payload or a session row that names another model does not change that,
//! so background work cannot drift onto the owner's model through stored data.
//!
//! There is no built-in background model: with `OMON_BACKGROUND_MODEL` unset, background turns
//! run on the session's (or the engine's) default model.

/// `OMON_BACKGROUND_MODEL` (`provider/model`) from the daemon environment or the hub env file.
/// `None` (unset or blank) means "use the session/default model".
pub fn background_model() -> Option<String> {
    background_model_from(crate::hub_env::var("OMON_BACKGROUND_MODEL").ok().as_deref())
}

fn background_model_from(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The owner's default model: `OMON_DEFAULT_MODEL`, then `DEFAULT_MODEL` (as Slack turns
/// resolve it). `None` when neither is set.
pub fn default_model() -> Option<String> {
    ["OMON_DEFAULT_MODEL", "DEFAULT_MODEL"]
        .into_iter()
        .find_map(|key| background_model_from(crate::hub_env::var(key).ok().as_deref()))
}

/// `OMON_OMO_FALLBACK_MODEL`: comma-separated `provider/model` values, blanks dropped.
pub fn configured_fallback_models() -> Vec<String> {
    configured_fallback_models_from(
        crate::hub_env::var("OMON_OMO_FALLBACK_MODEL")
            .ok()
            .as_deref(),
    )
}

fn configured_fallback_models_from(raw: Option<&str>) -> Vec<String> {
    raw.map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

/// True when fallbacks are configured and every one of them is the primary (default) model or
/// the background model: such a fallback is the same account pool, so it cannot answer when
/// that pool is exhausted. With nothing configured this is `false` (there is no configured
/// fallback to be the same). Readiness reports it as `MODEL_FALLBACK_SAME_AS_PRIMARY`.
pub fn fallback_is_degenerate() -> bool {
    fallback_is_degenerate_from(
        default_model().as_deref(),
        background_model().as_deref(),
        &configured_fallback_models(),
    )
}

fn fallback_is_degenerate_from(
    primary: Option<&str>,
    background: Option<&str>,
    configured: &[String],
) -> bool {
    let same =
        |a: &str, b: Option<&str>| b.is_some_and(|b| a.trim().eq_ignore_ascii_case(b.trim()));
    !configured.is_empty()
        && configured
            .iter()
            .all(|fallback| same(fallback, primary) || same(fallback, background))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unset_background_model_means_the_default_model() {
        assert_eq!(background_model_from(None), None);
        assert_eq!(background_model_from(Some("  ")), None);
        assert_eq!(
            background_model_from(Some(" provider/small ")).as_deref(),
            Some("provider/small")
        );
    }

    #[test]
    fn configured_fallbacks_split_on_commas_and_drop_blanks() {
        assert!(configured_fallback_models_from(None).is_empty());
        assert_eq!(
            configured_fallback_models_from(Some(" a/x , ,b/y,")),
            vec!["a/x".to_owned(), "b/y".to_owned()]
        );
    }

    #[test]
    fn a_fallback_that_is_the_background_or_primary_model_is_degenerate() {
        // The live combination: the fallback is the background model.
        assert!(fallback_is_degenerate_from(
            Some("mahoquot/claude-opus-5-5"),
            Some("mahoquot/gpt-6-luna"),
            &["mahoquot/gpt-6-luna".to_owned()],
        ));
        assert!(fallback_is_degenerate_from(
            Some("mahoquot/claude-opus-5-5"),
            None,
            &[
                "mahoquot/claude-opus-5-5".to_owned(),
                " MAHOQUOT/claude-opus-5-5".to_owned()
            ],
        ));
        // One fallback on another pool is enough.
        assert!(!fallback_is_degenerate_from(
            Some("mahoquot/claude-opus-5-5"),
            Some("mahoquot/gpt-6-luna"),
            &[
                "mahoquot/gpt-6-luna".to_owned(),
                "other/gemini-4-neon-xhigh".to_owned()
            ],
        ));
        // Nothing configured is not "the same as the primary".
        assert!(!fallback_is_degenerate_from(Some("a/x"), Some("a/y"), &[]));
        assert!(!fallback_is_degenerate_from(
            None,
            None,
            &["a/x".to_owned()]
        ));
    }
}
