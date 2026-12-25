//! The daemon wire shape of the route list, beside the backend's request and response types.
use crate::paired_host::route_view::{HostRoute, HostRouteState, PAIRED_HOST_ROUTE_CHANGED_EVENT};
use serde_json::json;

#[test]
fn route_list_request_and_response_round_trip() {
    use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
    assert_eq!(
        serde_json::to_value(DaemonRequest::PairedHostRouteList).unwrap(),
        json!({"type": "pairedHostRouteList"})
    );
    let response: DaemonResponse = serde_json::from_value(json!({
        "type": "pairedHostRouteListOk", "entries": [{"hostId": "h", "state": "attempting"}]
    }))
    .unwrap();
    match response {
        DaemonResponse::PairedHostRouteListOk { entries } => assert_eq!(
            entries,
            vec![HostRoute {
                host_id: "h".into(),
                state: HostRouteState::Attempting
            }]
        ),
        other => panic!("unexpected response {other:?}"),
    }
    assert_ne!(
        PAIRED_HOST_ROUTE_CHANGED_EVENT,
        crate::ipc::paired_host::PAIRED_HOST_INVENTORY_CHANGED_EVENT
    );
    assert_ne!(
        PAIRED_HOST_ROUTE_CHANGED_EVENT,
        crate::paired_host::reachability::PAIRED_HOST_REACHABILITY_CHANGED_EVENT
    );
}
