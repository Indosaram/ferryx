//! Response reading, redaction and auditing for brokered HTTP delivery.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::audit::Event;
use crate::lease::Lease;
use crate::store::ItemId;

use super::broker::{Broker, BrokerError};
use super::http::RESPONSE_LIMIT;
use super::http_error::{deny, HttpError};
use super::http_redaction::{redact, redact_headers};

/// Reads one response under the body limit, redacts it and audits the use.
pub(crate) async fn finish(
    broker: &Broker,
    principal: &str,
    item_id: &ItemId,
    lease: &Lease,
    mut response: reqwest::Response,
    secret: &str,
    title: &str,
) -> Result<Value, BrokerError> {
    if over_limit(&response) {
        return Err(deny(
            broker,
            principal,
            Some(item_id.clone()),
            Some(lease.lease_id),
            HttpError::ResponseTooLarge,
        )?);
    }
    let bytes = match read_limited(&mut response, RESPONSE_LIMIT).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(deny(
                broker,
                principal,
                Some(item_id.clone()),
                Some(lease.lease_id),
                error,
            )?)
        }
    };
    let status = response.status().as_u16();
    redact_headers(response.headers_mut(), secret, title);
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let body = redact(&String::from_utf8_lossy(&bytes), secret, title);
    broker.record(
        Event::LeaseUsed,
        principal,
        Some(item_id.clone()),
        Some(lease.lease_id),
        Some("http".to_owned()),
        None,
    )?;
    Ok(json!({ "status": status, "headers": headers, "body": body }))
}

fn over_limit(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<usize>().ok())
        .is_some_and(|length| length > RESPONSE_LIMIT)
}

async fn read_limited(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, HttpError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| HttpError::Exchange(error.to_string()))?
    {
        let next = bytes
            .len()
            .checked_add(chunk.len())
            .ok_or(HttpError::ResponseTooLarge)?;
        if next > limit {
            return Err(HttpError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
