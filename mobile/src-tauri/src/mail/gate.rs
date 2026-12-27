//! The per-launch token every mail command requires. Dev-server previews run in an iframe of
//! the same webview, so a Tauri capability alone does not keep them away from the mail commands.
//! The token is served by the `ferryx-mail` custom protocol, whose CORS header names only the
//! bundled app origin: a preview's request carries its own origin and is refused.

use rand::rngs::OsRng;
use rand::RngCore;
use tauri::http::{header, Method, Request, Response, StatusCode};

pub const SCHEME: &str = "ferryx-mail";

/// The origin of the bundled app: where the webview loads `frontendDist` from.
pub const APP_ORIGIN: &str = if cfg!(target_os = "android") {
    "http://tauri.localhost"
} else {
    "tauri://localhost"
};

pub struct LaunchToken(String);

impl LaunchToken {
    pub fn generate() -> Result<Self, rand::Error> {
        let mut bytes = [0u8; 32];
        OsRng.try_fill_bytes(&mut bytes)?;
        Ok(Self(
            bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        ))
    }

    /// Compares without stopping at the first different byte.
    pub fn matches(&self, provided: &str) -> bool {
        provided.len() == self.0.len()
            && provided
                .bytes()
                .zip(self.0.bytes())
                .fold(0u8, |difference, (a, b)| difference | (a ^ b))
                == 0
    }

    /// Answers `GET /token` from one of `allowed` with the token and a CORS header naming that
    /// origin. Everything else, including a request without an `Origin`, gets an empty 403.
    pub fn respond(&self, request: &Request<Vec<u8>>, allowed: &[String]) -> Response<Vec<u8>> {
        let origin = request
            .headers()
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            .filter(|origin| allowed.iter().any(|known| known == origin));
        let response = match origin {
            Some(origin) if request.method() == Method::GET && request.uri().path() == "/token" => {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin)
                    .header(header::VARY, "Origin")
                    .header(header::CACHE_CONTROL, "no-store")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(format!("{{\"token\":\"{}\"}}", self.0).into_bytes())
            }
            _ => Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Vec::new()),
        };
        // The builder only fails on an invalid header value, and `origin` was one already.
        response.unwrap_or_else(|_| Response::new(Vec::new()))
    }

    #[cfg(test)]
    pub(crate) fn value(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: Method, uri: &str, origin: Option<&str>) -> Request<Vec<u8>> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        builder.body(Vec::new()).expect("request")
    }

    #[test]
    fn only_the_app_origin_reads_the_token() {
        let token = LaunchToken::generate().expect("token");
        let allowed = vec![APP_ORIGIN.to_string()];
        let url = "ferryx-mail://localhost/token";
        let ok = token.respond(&request(Method::GET, url, Some(APP_ORIGIN)), &allowed);
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(
            ok.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            APP_ORIGIN
        );
        assert!(String::from_utf8_lossy(ok.body()).contains(token.value()));

        for (method, url, origin) in [
            (Method::GET, url, Some("http://127.0.0.1:41000")),
            (Method::GET, url, Some("null")),
            (Method::GET, url, None),
            (Method::POST, url, Some(APP_ORIGIN)),
            (
                Method::GET,
                "ferryx-mail://localhost/other",
                Some(APP_ORIGIN),
            ),
        ] {
            let denied = token.respond(&request(method, url, origin), &allowed);
            assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{origin:?} {url}");
            assert!(denied.body().is_empty());
            assert!(!denied
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        }
    }

    #[test]
    fn tokens_differ_per_launch_and_match_only_exactly() {
        let token = LaunchToken::generate().expect("token");
        let other = LaunchToken::generate().expect("token");
        assert!(token.matches(token.value()));
        assert!(!token.matches(other.value()));
        assert!(!token.matches(""));
        assert!(!token.matches(&token.value()[1..]));
    }
}
