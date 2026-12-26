// allow: SIZE_OK — Daemon wire protocol framing, request/response models, and stream encoding
pub use ferryx_daemon_client::daemon::protocol::*;

#[cfg(test)]
mod tests {
    #[test]
    fn local_split_reliability_dto_qa_feature_is_nondefault() {
        let manifest: toml::Value =
            toml::from_str(include_str!("../../Cargo.toml")).expect("manifest");
        let features = manifest["features"].as_table().expect("features");
        // It only forwards to the crates that hold the QA seams, which must not default to it.
        let local_split_qa: Vec<&str> = features["local-split-qa"]
            .as_array()
            .expect("local-split-qa feature array")
            .iter()
            .map(|v| v.as_str().expect("feature string"))
            .collect();
        assert!(
            !local_split_qa.is_empty()
                && local_split_qa
                    .iter()
                    .all(|entry| entry.ends_with("/local-split-qa")),
            "local-split-qa must only forward /local-split-qa to split crates: {local_split_qa:?}"
        );
        for required in [
            "ferryx-foundation/local-split-qa",
            "ferryx-terminal/local-split-qa",
            "ferryx-daemon-client/local-split-qa",
            "ferryx-daemon/local-split-qa",
            "ferryx-native-terminal?/local-split-qa",
        ] {
            assert!(
                local_split_qa.contains(&required),
                "missing required local-split-qa forward {required}: {local_split_qa:?}"
            );
        }
        let foundation: toml::Value =
            toml::from_str(include_str!("../../../crates/ferryx-foundation/Cargo.toml"))
                .expect("foundation manifest");
        assert_eq!(
            foundation["features"]["default"],
            toml::Value::Array(vec![])
        );
        assert_eq!(
            foundation["features"]["local-split-qa"],
            toml::Value::Array(vec![])
        );
        assert!(!features["default"]
            .as_array()
            .expect("defaults")
            .iter()
            .any(|value| value.as_str() == Some("local-split-qa")));
        assert!(manifest["dev-dependencies"]["tokio"]["features"]
            .as_array()
            .expect("test features")
            .iter()
            .any(|value| value.as_str() == Some("test-util")));
    }
}
