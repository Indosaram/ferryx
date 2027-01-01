//! The route catalog must match what the router mounts, and both self-description endpoints
//! must answer without credentials.
use super::*;
use crate::remote::state::RemoteGatewayState;
use crate::terminal::TerminalService;
use crate::worktree::WorkspaceRegistry;
use std::collections::BTreeSet;
use std::sync::Arc;

const SERVER_RS: &str =
    include_str!("../../../../crates/ferryx-remote-gateway/src/remote/server.rs");
const ATTACH_ROUTER_RS: &str =
    include_str!("../../../../crates/ferryx-remote-gateway/src/remote/attach_router.rs");
const HUB_BRIDGE_RS: &str =
    include_str!("../../../../crates/ferryx-hub-runtime/src/hub_runtime/gateway_bridge.rs");
#[cfg(feature = "remote-desktop")]
const REMOTE_DESKTOP_RS: &str =
    include_str!("../../../../crates/ferryx-remote-rd-gateway/src/lib.rs");

/// Routers `create_remote_router` merges; each one's `.route(` calls are read from its source.
const MERGED_ROUTERS: [&str; 2] = [
    "super::remote_desktop::router",
    "crate::remote::attach_router::attach_router",
];

/// Removed git writes: mounted only to answer 410 to an older phone, so not advertised.
const REMOVED_ROUTES: [&str; 6] = [
    "/api/v1/worktrees/commit",
    "/api/v1/worktrees/push",
    "/api/v1/worktrees/land",
    "/api/v1/github/pr/create",
    "/api/v1/github/pr/merge",
    "/api/v1/approvals/issue",
];

type RouteSet = BTreeSet<(String, String)>;

/// The body of `create_remote_router` without its `//` comment lines, so a comment that
/// mentions `.merge(...)` or `.nest(` is not read as a call.
fn create_remote_router_body() -> String {
    let start = SERVER_RS
        .find("pub fn create_remote_router(")
        .expect("create_remote_router is defined in server.rs");
    let rest = &SERVER_RS[start..];
    rest[..rest
        .find("\n}\n")
        .expect("create_remote_router has a closing brace")]
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The text inside the parentheses that open at `open`, skipping string literals and `//`
/// comments, so a `(` inside either does not unbalance the scan.
fn call_arguments(source: &str, open: usize) -> &str {
    let bytes = source.as_bytes();
    let (mut depth, mut index, mut in_string) = (1usize, open + 1, false);
    while depth > 0 {
        match bytes[index] {
            b'\\' if in_string => index += 1,
            b'"' => in_string = !in_string,
            b'/' if !in_string && bytes[index + 1] == b'/' => {
                while bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'(' if !in_string => depth += 1,
            b')' if !in_string => depth -= 1,
            _ => {}
        }
        index += 1;
    }
    &source[open + 1..index - 1]
}

fn without_line_comments(text: &str) -> String {
    text.lines()
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

fn resolve_path(argument: &str) -> String {
    if let Some(literal) = argument
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return literal.to_string();
    }
    let constants: &[(&str, &str)] = &[
        ("super::api_catalog::LLMS_TXT_PATH", LLMS_TXT_PATH),
        ("super::api_catalog::API_HELP_PATH", API_HELP_PATH),
        (
            "super::device_logs::DEVICE_LOGS_PATH",
            crate::remote::device_logs::DEVICE_LOGS_PATH,
        ),
        #[cfg(feature = "remote-desktop")]
        ("PAIR_ROUTE", crate::remote::remote_desktop::PAIR_ROUTE),
        #[cfg(feature = "remote-desktop")]
        ("STREAM_ROUTE", crate::remote::remote_desktop::STREAM_ROUTE),
        #[cfg(feature = "remote-desktop")]
        ("AGENT_ROUTE", crate::remote::remote_desktop::AGENT_ROUTE),
        #[cfg(feature = "remote-desktop")]
        (
            "HANDOFF_RESOLVE_ROUTE",
            crate::remote::remote_desktop::HANDOFF_RESOLVE_ROUTE,
        ),
        #[cfg(feature = "remote-desktop")]
        (
            "SHARE_ISSUE_ROUTE",
            crate::remote::remote_desktop::SHARE_ISSUE_ROUTE,
        ),
        #[cfg(feature = "remote-desktop")]
        (
            "SHARE_REDEEM_ROUTE",
            crate::remote::remote_desktop::SHARE_REDEEM_ROUTE,
        ),
        #[cfg(feature = "remote-desktop")]
        (
            "SHARE_LIST_ROUTE",
            crate::remote::remote_desktop::SHARE_LIST_ROUTE,
        ),
        #[cfg(feature = "remote-desktop")]
        (
            "SHARE_REVOKE_ROUTE",
            crate::remote::remote_desktop::SHARE_REVOKE_ROUTE,
        ),
    ];
    constants
        .iter()
        .find(|(name, _)| *name == argument)
        .map(|(_, path)| path.to_string())
        .unwrap_or_else(|| {
            panic!("route path `{argument}` is not a literal; add its constant to resolve_path")
        })
}

/// Every `(METHOD, path)` a `.route(path, method_router)` call in `source` mounts.
fn mounted_routes(source: &str) -> RouteSet {
    let mut routes = RouteSet::new();
    for (start, _) in source.match_indices(".route(") {
        let line_start = source[..start].rfind('\n').map_or(0, |index| index + 1);
        if source[line_start..start].trim_start().starts_with("//") {
            continue;
        }
        let arguments = without_line_comments(call_arguments(source, start + ".route".len()));
        let (path, method_router) = arguments
            .split_once(',')
            .expect("route takes two arguments");
        let path = resolve_path(path.trim());
        let bytes = method_router.as_bytes();
        let mut methods = 0;
        for method in [
            "get", "post", "put", "delete", "patch", "head", "options", "any",
        ] {
            for (at, _) in method_router.match_indices(&format!("{method}(")) {
                let preceded_by_ident =
                    at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
                if !preceded_by_ident {
                    routes.insert((method.to_ascii_uppercase(), path.clone()));
                    methods += 1;
                }
            }
        }
        assert!(methods > 0, "no method router found for {path}");
    }
    routes
}

fn catalog_routes() -> RouteSet {
    routes()
        .map(|route| (route.method.to_string(), route.path.to_string()))
        .collect()
}

#[test]
fn router_and_catalog_mount_the_same_routes() {
    let body = create_remote_router_body();
    for unsupported in [".nest(", ".nest_service(", ".route_service("] {
        assert!(
            !body.contains(unsupported),
            "{unsupported} is not read by this test; catalog it"
        );
    }
    let merged: Vec<&str> = body
        .match_indices(".merge(")
        .map(|(at, _)| {
            let callee = &body[at + ".merge(".len()..];
            callee[..callee.find('(').unwrap()].trim()
        })
        .collect();
    assert_eq!(
        merged, MERGED_ROUTERS,
        "a merged router changed; read its routes here"
    );

    let mut mounted = mounted_routes(&body);
    mounted.extend(mounted_routes(HUB_BRIDGE_RS));
    mounted.extend(mounted_routes(ATTACH_ROUTER_RS));
    #[cfg(feature = "remote-desktop")]
    mounted.extend(mounted_routes(REMOTE_DESKTOP_RS));

    for path in REMOVED_ROUTES {
        assert!(
            mounted.remove(&("POST".to_string(), path.to_string())),
            "{path} no longer answers an older phone"
        );
    }

    let catalog = catalog_routes();
    assert_eq!(
        catalog.len(),
        routes().count(),
        "the catalog lists a route twice"
    );
    let uncatalogued: Vec<_> = mounted.difference(&catalog).collect();
    let unmounted: Vec<_> = catalog.difference(&mounted).collect();
    assert!(
        uncatalogued.is_empty() && unmounted.is_empty(),
        "mounted but not in api_catalog: {uncatalogued:?}; in api_catalog but not mounted: {unmounted:?}"
    );
}

#[test]
fn route_scanner_sees_every_method_of_a_route() {
    let source = r#"Router::new()
        .route("/a", get(list).post(create).layer(limit(1)))
        // .route("/commented", get(gone))
        .route(super::api_catalog::API_HELP_PATH, axum::routing::delete(handler_get))"#;
    let expected: RouteSet = [("GET", "/a"), ("POST", "/a"), ("DELETE", API_HELP_PATH)]
        .into_iter()
        .map(|(method, path)| (method.to_string(), path.to_string()))
        .collect();
    assert_eq!(mounted_routes(source), expected);
}

async fn serve_gateway() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, crate::remote::server::create_remote_router(state))
            .await
            .unwrap();
    });
    (addr, server)
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap()
}

#[tokio::test]
async fn self_description_endpoints_answer_without_credentials() {
    let (addr, server) = serve_gateway().await;
    let http = http_client();

    let llms = http
        .get(format!("http://{addr}{LLMS_TXT_PATH}"))
        .send()
        .await
        .unwrap();
    assert_eq!(llms.status(), reqwest::StatusCode::OK);
    assert_eq!(
        llms.headers()[reqwest::header::CONTENT_TYPE],
        "text/markdown; charset=utf-8"
    );
    assert_eq!(llms.text().await.unwrap(), LLMS_TXT);

    let marker = "echo-probe-7f3a";
    let help = http
        .get(format!("http://{addr}{API_HELP_PATH}?q={marker}"))
        .send()
        .await
        .unwrap();
    assert_eq!(help.status(), reqwest::StatusCode::OK);
    assert_eq!(
        help.headers()[reqwest::header::CONTENT_TYPE],
        "application/json"
    );
    let body = help.text().await.unwrap();
    assert!(
        !body.contains(marker),
        "/api/help must not echo the request"
    );
    let document: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(document["version"], GATEWAY_API_VERSION);
    let listed = document["routes"].as_array().unwrap();
    assert_eq!(listed.len(), routes().count());
    for route in listed {
        for field in ["method", "path", "auth", "description"] {
            assert!(route[field].is_string(), "{field} missing in {route}");
        }
    }
    assert!(listed
        .iter()
        .any(|route| route["path"] == API_HELP_PATH && route["auth"] == "none"));

    let post = http
        .post(format!("http://{addr}{API_HELP_PATH}"))
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
    server.abort();
}
