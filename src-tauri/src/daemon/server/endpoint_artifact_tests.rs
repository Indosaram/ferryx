use super::*;

fn publish(path: &Path, contents: &str) {
    #[cfg(unix)]
    {
        let _ = contents;
        // A replaced socket is renamed aside, not unlinked, so its inode stays allocated and
        // the new bind cannot reuse it: the replacement has a different identity for sure.
        if path.exists() {
            fs::rename(path, path.with_extension("replaced")).unwrap();
        }
        // A bound socket nobody listens on: the path stays, as after a retire.
        crate::test_support::stale_unix_socket(path);
    }
    #[cfg(not(unix))]
    fs::write(path, contents).unwrap();
}

/// A clean exit removes the endpoint file this owner published (run-r6d: a daemon.port
/// left behind kept every later GUI from starting an owner) and never one a later owner
/// replaced at the same path.
#[test]
fn only_endpoint_files_that_still_name_this_owner_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let own = dir.path().join("daemon.endpoint");
    let replaced = dir.path().join("control.endpoint");
    publish(&own, "51970");
    publish(&replaced, "51971");
    let recorded: Vec<EndpointArtifact> = [&own, &replaced]
        .iter()
        .map(|path| EndpointArtifact {
            path: path.to_path_buf(),
            identity: endpoint_artifact_identity(path).unwrap(),
        })
        .collect();
    // A later owner publishes its own endpoint at the second path.
    publish(&replaced, "53058");
    assert_eq!(
        remove_owned_endpoint_artifacts(&recorded),
        vec![own.clone()]
    );
    assert!(!own.exists(), "this owner's endpoint must be gone");
    assert!(replaced.exists(), "a later owner's endpoint must survive");
}
