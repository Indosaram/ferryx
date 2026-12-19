use super::*;
use crate::paired_host::inventory::AuthStatus;

fn host(machine_id: &str, label: &str, scope: GrantScope) -> HostView {
    HostView {
        host_id: format!("https://relay.example/host/{machine_id}"),
        relay_origin: "https://relay.example".into(),
        machine_id: machine_id.into(),
        display_label: label.into(),
        grant_scope: scope,
        generation: crate::scoped_contracts::Epoch(1),
        auth_status: AuthStatus::Paired,
        online: true,
        ssh_host_id: None,
        device_id: None,
        unavailable_reason: None,
        published_origins: Vec::new(),
    }
}

#[test]
fn aliases_are_lowercased_labels_and_skip_mirror_hosts() {
    let hosts = [
        host("36b219b4-88e1", "CQFQ4P2LXK", GrantScope::Machine),
        host("aaaa", "My  Box!", GrantScope::Machine),
        host("bbbb", "mirror-only", GrantScope::Mirror),
    ];
    let aliases: Vec<String> = entries(&hosts).into_iter().map(|e| e.alias).collect();
    assert_eq!(aliases, ["ferryx-cqfq4p2lxk", "ferryx-my-box"]);
}

#[test]
fn colliding_labels_get_machine_suffixes_in_any_order() {
    let a = host("11112222-x", "Dev", GrantScope::Machine);
    let b = host("33334444-y", "dev", GrantScope::Machine);
    let forward = entries(&[a.clone(), b.clone()]);
    let reverse = entries(&[b, a]);
    assert_eq!(forward, reverse);
    let aliases: Vec<&str> = forward.iter().map(|e| e.alias.as_str()).collect();
    assert_eq!(aliases, ["ferryx-dev-11112222", "ferryx-dev-33334444"]);
}

#[test]
fn render_names_proxy_alias_and_host_key_settings() {
    let hosts = [host("m-1", "Box", GrantScope::Machine)];
    let text = render(&entries(&hosts), Path::new("/opt/100%/ferryx-cli"));
    assert!(text.contains("Host ferryx-box\n"));
    assert!(text.contains("    User ferryx\n"));
    assert!(text.contains("    ProxyCommand \"/opt/100%%/ferryx-cli\" ssh-proxy --host m-1\n"));
    assert!(text.contains("    HostKeyAlias ferryx-m-1\n"));
    assert!(text.contains("    StrictHostKeyChecking accept-new\n"));
    assert!(text.contains("    ServerAliveInterval 15\n"));
}

#[test]
fn sync_keeps_the_recorded_cli_and_skips_identical_writes() {
    let home = tempfile::tempdir().unwrap();
    let cli = home.path().join("ferryx-cli");
    std::fs::write(&cli, b"").unwrap();
    let hosts = [host("m-1", "Box", GrantScope::Machine)];
    let (path, _, changed) = sync(home.path(), &hosts, Some(cli.clone())).unwrap();
    assert!(changed);
    let (_, _, changed) = sync(home.path(), &hosts, None).unwrap();
    assert!(
        !changed,
        "a refresh without a cli path keeps the recorded one"
    );
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(&format!("ProxyCommand \"{}\"", cli.display())));
}

#[test]
fn ensure_include_prepends_once_and_keeps_user_settings() {
    let home = tempfile::tempdir().unwrap();
    let config = user_ssh_config_path(home.path());
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let original = "Host work\n    User me\n";
    std::fs::write(&config, original).unwrap();
    assert!(ensure_include(home.path()).unwrap());
    assert!(!ensure_include(home.path()).unwrap());
    let text = std::fs::read_to_string(&config).unwrap();
    assert_eq!(text, format!("{INCLUDE_LINE}\n\n{original}"));
}

#[test]
fn ensure_include_creates_a_missing_config() {
    let home = tempfile::tempdir().unwrap();
    assert!(ensure_include(home.path()).unwrap());
    let text = std::fs::read_to_string(user_ssh_config_path(home.path())).unwrap();
    assert_eq!(text, format!("{INCLUDE_LINE}\n"));
}

#[test]
fn an_existing_include_in_any_spelling_is_respected() {
    assert!(includes_ferryx(
        "include \"/Users/me/.ferryx/ssh_config\"\n"
    ));
    assert!(includes_ferryx("Host a\nInclude ~/.ferryx/ssh_config\n"));
    assert!(!includes_ferryx("Include ~/.ssh/other\n"));
}
