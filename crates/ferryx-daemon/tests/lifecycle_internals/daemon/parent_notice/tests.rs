use super::*;

#[tokio::test]
async fn parked_parent_notice_exits_when_gateway_drops() {
    let server = crate::daemon::server::DaemonServer::new();
    let handle = spawn(server.remote_state()).expect("gateway with machine services");
    tokio::task::yield_now().await;
    assert!(
        !handle.is_finished(),
        "watcher stays parked while gateway is alive"
    );
    drop(server);
    tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("parked watcher exits promptly on drop")
        .expect("watcher task finishes cleanly");
}
