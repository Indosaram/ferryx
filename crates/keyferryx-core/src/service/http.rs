//! Brokered HTTP delivery: one secret header, literal payloads, no automatic redirects.
//!
//! The agent never sees the secret. The broker verifies a lease, injects the
//! value into the single header named by that lease, and redacts every encoding
//! of it from the response before returning the result.

use std::collections::BTreeMap;
use std::sync::Arc;

use reqwest::header::{HeaderName, LOCATION};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use url::Url;

use crate::lease::{verify as verify_lease, Lease, LeaseStateStore, Purpose};
use crate::store::ItemId;

use super::broker::{now_secs, Broker, BrokerError};
use super::http_error::{deny, HttpError};
use super::http_policy::{
    check_headers, decode_lease_payload, header_value, is_redirect, origin, parse_method,
    secret_header_value, validate_target,
};
use super::http_response::finish;

/// Maximum response body accepted from one HTTP request.
pub const RESPONSE_LIMIT: usize = 10 * 1024 * 1024;
/// Maximum number of manual redirect hops.
pub const MAX_REDIRECTS: usize = 5;
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Executes one `http_request` agent method.
///
/// # Errors
/// Returns a lease, validation, network or audit failure. Every refusal is
/// appended to the audit chain as [`crate::audit::Event::LeaseDenied`].
pub(crate) async fn execute(
    broker: &Arc<Broker>,
    principal: &str,
    params: &Value,
) -> Result<Value, BrokerError> {
    let token = required_str(params, "lease_token")?;
    let method_text = required_str(params, "method")?;
    let url_text = required_str(params, "url")?;
    let headers: BTreeMap<String, String> = match params.get("headers") {
        None => BTreeMap::new(),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| HttpError::InvalidRequest("headers must be a string map".into()))?,
    };
    let body = match params.get("body") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(deny(
                broker,
                principal,
                None,
                None,
                HttpError::InvalidRequest("body must be a string".into()),
            )?)
        }
    };
    let method = parse_method(method_text)?;
    let mut target = Url::parse(url_text)
        .map_err(|_| HttpError::InvalidRequest("url is not absolute".into()))?;

    let lease = verified_lease(broker, token, principal)?;
    let item_id = ItemId::try_from(lease.item_id.to_string())
        .map_err(|_| HttpError::InvalidRequest("lease item id is invalid".into()))?;
    let (host_allow, header_name, scheme_prefix) = match &lease.purpose {
        Purpose::Http {
            host_allow,
            header_name,
            scheme_prefix,
        } => (
            host_allow.clone(),
            header_name.clone(),
            scheme_prefix.clone(),
        ),
        _ => {
            return Err(deny(
                broker,
                principal,
                Some(item_id),
                Some(lease.lease_id),
                HttpError::WrongPurpose,
            )?)
        }
    };
    if let Err(error) = check_headers(&headers, &header_name) {
        return Err(deny(
            broker,
            principal,
            Some(item_id.clone()),
            Some(lease.lease_id),
            error,
        )?);
    }
    check_target(broker, principal, &item_id, &lease, &target, &host_allow)?;

    let stored = broker.store()?.get(&item_id)?;
    let title = stored.item.title.clone();
    let secret = broker.resolve_secret(stored.item).await?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|error| HttpError::Exchange(error.to_string()))?;
    let mut current_method = method;
    let mut current_body = body;
    let mut send_secret = true;

    for hop in 0..=MAX_REDIRECTS {
        check_target(broker, principal, &item_id, &lease, &target, &host_allow)?;
        let mut request = client.request(current_method.clone(), target.clone());
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        if send_secret {
            let value = secret_header_value(scheme_prefix.as_deref(), secret.as_str());
            request = request.header(
                HeaderName::try_from(header_name.as_str()).map_err(|_| {
                    HttpError::InvalidRequest("lease header name is invalid".into())
                })?,
                header_value(&value)?,
            );
        }
        if let Some(text) = &current_body {
            request = request.body(text.clone());
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                return Err(deny(
                    broker,
                    principal,
                    Some(item_id.clone()),
                    Some(lease.lease_id),
                    HttpError::Exchange(error.to_string()),
                )?)
            }
        };
        if is_redirect(response.status()) {
            if hop == MAX_REDIRECTS {
                return Err(deny(
                    broker,
                    principal,
                    Some(item_id),
                    Some(lease.lease_id),
                    HttpError::TooManyRedirects,
                )?);
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
                .ok_or_else(|| HttpError::Exchange("redirect has no Location".to_owned()))?;
            let next = match target.join(&location) {
                Ok(url) => url,
                Err(_) => {
                    return Err(deny(
                        broker,
                        principal,
                        Some(item_id.clone()),
                        Some(lease.lease_id),
                        HttpError::Exchange("redirect Location is invalid".into()),
                    )?)
                }
            };
            check_target(broker, principal, &item_id, &lease, &next, &host_allow)?;
            if origin(&target) != origin(&next) {
                send_secret = false;
            }
            if redirects_to_get(response.status(), &current_method) {
                current_method = reqwest::Method::GET;
                current_body = None;
            }
            target = next;
            continue;
        }
        return finish(
            broker,
            principal,
            &item_id,
            &lease,
            response,
            secret.as_str(),
            &title,
        )
        .await;
    }
    Err(deny(
        broker,
        principal,
        Some(item_id),
        Some(lease.lease_id),
        HttpError::TooManyRedirects,
    )?)
}

fn required_str<'a>(params: &'a Value, name: &str) -> Result<&'a str, BrokerError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| HttpError::InvalidRequest(format!("{name} is required")).into())
}

fn check_target(
    broker: &Broker,
    principal: &str,
    item_id: &ItemId,
    lease: &Lease,
    target: &Url,
    host_allow: &[String],
) -> Result<(), BrokerError> {
    if let Err(error) = validate_target(target, host_allow) {
        return Err(deny(
            broker,
            principal,
            Some(item_id.clone()),
            Some(lease.lease_id),
            error,
        )?);
    }
    Ok(())
}

fn redirects_to_get(status: StatusCode, method: &reqwest::Method) -> bool {
    status == StatusCode::SEE_OTHER
        || ((status == StatusCode::MOVED_PERMANENTLY || status == StatusCode::FOUND)
            && method == reqwest::Method::POST)
}

fn verified_lease(broker: &Broker, token: &str, principal: &str) -> Result<Lease, BrokerError> {
    let mut store = broker.store()?;
    let mut leases: LeaseStateStore<'_> = broker.lease_state(&store)?;
    verify_lease(
        token,
        now_secs(),
        broker.config.bound_machine_id(),
        principal,
        &mut leases,
    )
    .map_err(BrokerError::Lease)?;
    let epoch = leases.state_epoch();
    crate::lease::sync_epoch_anchor(&mut store, epoch)?;
    let (payload, _) = token
        .split_once('.')
        .ok_or(HttpError::InvalidLease)
        .map_err(BrokerError::Http)?;
    let bytes = decode_lease_payload(payload).ok_or(HttpError::InvalidLease)?;
    postcard::from_bytes(&bytes).map_err(|_| BrokerError::Http(HttpError::InvalidLease))
}
