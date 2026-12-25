#![allow(dead_code)]

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

pub struct IssuedGrant {
    pub pairing_token: String,
    pub machine_attach_public_key: String,
    pub enrollment_epoch: String,
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
    bearer: Option<&str>,
) -> Result<(u16, Value), String> {
    let mut request = client.post(url).json(body);
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("POST {url} failed: {error}"))?;
    let status = response.status().as_u16();
    let text = response
        .text()
        .await
        .map_err(|error| format!("reading body from POST {url} failed: {error}"))?;
    let value = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    Ok((status, value))
}

pub async fn wait_until_ready(
    client: &reqwest::Client,
    base_url: &str,
    timeout: Duration,
) -> Result<(), String> {
    let health_url = format!("{}/api/account/v1/health", base_url.trim_end_matches('/'));
    tokio::time::timeout(timeout, async {
        let mut retry = tokio::time::interval(Duration::from_millis(50));
        loop {
            retry.tick().await;
            if let Ok(resp) = client.get(&health_url).send().await {
                if resp.status().is_success() {
                    return;
                }
            }
        }
    })
    .await
    .map_err(|_| format!("account service at {health_url} was not ready within {timeout:?}"))
}

fn clear_mail_dir(mail_dir: &Path) {
    for entry in std::fs::read_dir(mail_dir).into_iter().flatten().flatten() {
        let _ = std::fs::remove_file(entry.path());
    }
}

fn read_magic_link_code(mail_dir: &Path) -> Result<String, String> {
    let entry = std::fs::read_dir(mail_dir)
        .map_err(|error| format!("cannot read mail dir {}: {error}", mail_dir.display()))?
        .filter_map(Result::ok)
        .find(|entry| entry.path().is_file())
        .ok_or_else(|| format!("no magic-link mail found in {}", mail_dir.display()))?;
    let body = std::fs::read_to_string(entry.path())
        .map_err(|error| format!("cannot read mail file {}: {error}", entry.path().display()))?;
    body.split("code=")
        .nth(1)
        .map(|code| code.trim().to_string())
        .filter(|code| !code.is_empty())
        .ok_or_else(|| format!("magic-link mail had no code= parameter: {body:?}"))
}

pub async fn sign_in(
    client: &reqwest::Client,
    base_url: &str,
    mail_dir: &Path,
    email: &str,
) -> Result<String, String> {
    let base = base_url.trim_end_matches('/');
    clear_mail_dir(mail_dir);
    let (status, body) = post_json(
        client,
        &format!("{base}/api/account/v1/login/request"),
        &json!({ "email": email }),
        None,
    )
    .await?;
    if status != 202 {
        return Err(format!("login/request returned {status}: {body}"));
    }
    let code = read_magic_link_code(mail_dir)?;
    let (status, body) = post_json(
        client,
        &format!("{base}/api/account/v1/login/consume"),
        &json!({ "code": code }),
        None,
    )
    .await?;
    if status != 200 {
        return Err(format!("login/consume returned {status}: {body}"));
    }
    body["token"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("login/consume returned no token: {body}"))
}

pub async fn issue_enrollment_code(
    client: &reqwest::Client,
    base_url: &str,
    session_token: &str,
) -> Result<String, String> {
    let base = base_url.trim_end_matches('/');
    let (status, body) = post_json(
        client,
        &format!("{base}/api/account/v1/enrollment-codes"),
        &json!({}),
        Some(session_token),
    )
    .await?;
    if status != 200 {
        return Err(format!("enrollment-codes returned {status}: {body}"));
    }
    body["code"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("enrollment-codes returned no code: {body}"))
}

/// Issues a Machine-scope account grant bound to `attach_public_key`, retrying while the
/// machine's control channel is not yet accepted at the relay (`MACHINE_OFFLINE`).
#[allow(clippy::too_many_arguments)]
pub async fn issue_machine_grant(
    client: &reqwest::Client,
    base_url: &str,
    session_token: &str,
    machine_record_id: &str,
    enrollment_epoch: &str,
    device_label: &str,
    installation_id: &str,
    attach_public_key: &str,
    timeout: Duration,
) -> Result<IssuedGrant, String> {
    let url = format!(
        "{}/api/account/v1/machines/{machine_record_id}/grants",
        base_url.trim_end_matches('/')
    );
    let payload = json!({
        "machineRecordId": machine_record_id,
        "enrollmentEpoch": enrollment_epoch,
        "deviceLabel": device_label,
        "installationId": installation_id,
        "grantScope": "machine",
        "attachPublicKey": attach_public_key,
    });
    let mut last_status = 0u16;
    let mut last_body = Value::Null;
    let result = tokio::time::timeout(timeout, async {
        let mut retry = tokio::time::interval(Duration::from_millis(200));
        loop {
            retry.tick().await;
            let (status, body) = post_json(client, &url, &payload, Some(session_token)).await?;
            if status == 200 {
                return Ok::<Value, String>(body);
            }
            let code = body["code"].as_str().unwrap_or("");
            if status == 503 && (code == "MACHINE_OFFLINE" || code == "GRANT_DELIVERY_FAILED") {
                last_status = status;
                last_body = body;
                continue;
            }
            return Err(format!("grant issuance failed with {status}: {body}"));
        }
    })
    .await;
    let body = match result {
        Ok(Ok(body)) => body,
        Ok(Err(error)) => return Err(error),
        Err(_) => {
            return Err(format!(
                "timed out waiting for host control channel to accept grant (last {last_status}: {last_body})"
            ));
        }
    };
    if body["grantScope"].as_str() != Some("machine") {
        return Err(format!(
            "expected machine grantScope, got {:?}",
            body["grantScope"]
        ));
    }
    let pairing_token = body["pairingToken"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("grant response missing pairingToken: {body}"))?;
    let machine_attach_public_key = body["machineAttachPublicKey"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("grant response missing machineAttachPublicKey: {body}"))?;
    let enrollment_epoch = body["enrollmentEpoch"]
        .as_str()
        .or_else(|| body["sealedOffer"]["enrollmentEpoch"].as_str())
        .unwrap_or(enrollment_epoch)
        .to_owned();
    Ok(IssuedGrant {
        pairing_token,
        machine_attach_public_key,
        enrollment_epoch,
    })
}
