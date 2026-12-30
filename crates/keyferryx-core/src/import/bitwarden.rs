//! Bitwarden JSON export adapter.
//!
//! Supports plain exports and the legacy AES-256-CBC + HMAC-SHA256 encrypted
//! export format (`kdfType = 0`). Only the documented PBKDF2-SHA256 key chain is
//! implemented; unknown KDF types and malformed MACs fail closed.

use std::collections::BTreeMap;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use base32::Alphabet;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use hmac::{Hmac, Mac as _};
use pbkdf2::pbkdf2_hmac;
use serde::Deserialize;
use sha2::Sha256;
use zeroize::Zeroizing;

use super::{new_item_id, ImportError, ImportedItem};
use crate::store::{Item, ItemKind, SecretString};

type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

const TYPE_LOGIN: u64 = 1;
const TYPE_NOTE: u64 = 2;
const TYPE_SSH_KEY: u64 = 3;
const TYPE_CARD: u64 = 4;

#[derive(Debug, Deserialize)]
struct Export {
    #[serde(default)]
    encrypted: bool,
    #[serde(default)]
    salt: Option<String>,
    #[serde(default)]
    kdf_iterations: Option<u32>,
    #[serde(rename = "kdfIterations", default)]
    kdf_iterations_camel: Option<u32>,
    #[serde(default)]
    kdf_type: Option<u32>,
    #[serde(rename = "kdfType", default)]
    kdf_type_camel: Option<u32>,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    folders: Vec<Folder>,
    #[serde(default)]
    items: Vec<ExternalItem>,
}

#[derive(Debug, Deserialize)]
struct Folder {
    id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct ExternalItem {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    folder_id: Option<String>,
    #[serde(rename = "folderId", default)]
    folder_id_camel: Option<String>,
    #[serde(default)]
    kind: Option<u64>,
    #[serde(rename = "type", default)]
    kind_camel: Option<u64>,
    #[serde(default)]
    login: Option<Login>,
    #[serde(default)]
    identity: Option<serde_json::Value>,
    #[serde(default)]
    card: Option<serde_json::Value>,
    #[serde(default)]
    fields: Vec<ItemField>,
}

#[derive(Debug, Deserialize)]
struct Login {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    totp: Option<String>,
    #[serde(default)]
    uris: Vec<Uri>,
}

#[derive(Debug, Deserialize)]
struct Uri {
    #[serde(default)]
    uri: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ItemField {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    value: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Value {
    #[serde(default)]
    #[allow(dead_code)]
    kind: Option<u64>,
}

/// Parses a Bitwarden JSON export, using `password` for encrypted exports.
///
/// # Errors
/// Returns invalid-format, decryption, MAC or JSON errors.
pub fn parse_bitwarden_json(data: &[u8], password: &str) -> Result<Vec<ImportedItem>, ImportError> {
    let export: Export = serde_json::from_slice(data)?;
    let folder_names: BTreeMap<&str, &str> = export
        .folders
        .iter()
        .map(|folder| (folder.id.as_str(), folder.name.as_str()))
        .collect();
    let mut items = Vec::new();
    for item in export.items {
        items.push(convert_item(&item, &folder_names)?);
    }
    if !export.encrypted {
        return Ok(items);
    }
    let payload = export
        .data
        .as_deref()
        .ok_or_else(|| ImportError::Invalid("encrypted export has no data".to_owned()))?;
    let salt = export
        .salt
        .as_deref()
        .ok_or_else(|| ImportError::Invalid("encrypted export has no salt".to_owned()))?;
    let iterations = export
        .kdf_iterations
        .or(export.kdf_iterations_camel)
        .ok_or_else(|| ImportError::Invalid("encrypted export has no KDF iterations".to_owned()))?;
    let kdf_type = export
        .kdf_type
        .or(export.kdf_type_camel)
        .ok_or_else(|| ImportError::Invalid("encrypted export has no KDF type".to_owned()))?;
    if kdf_type != 0 {
        return Err(ImportError::Invalid(format!(
            "unsupported Bitwarden KDF type {kdf_type}"
        )));
    }
    let decrypted = decrypt_payload(payload, salt, password, iterations)?;
    let plain: Export = serde_json::from_slice(&decrypted)?;
    let folders: BTreeMap<&str, &str> = plain
        .folders
        .iter()
        .map(|folder| (folder.id.as_str(), folder.name.as_str()))
        .collect();
    let mut items = Vec::new();
    for item in plain.items {
        items.push(convert_item(&item, &folders)?);
    }
    Ok(items)
}

fn decrypt_payload(
    payload: &str,
    salt: &str,
    password: &str,
    iterations: u32,
) -> Result<Vec<u8>, ImportError> {
    let mut parts = payload.split('|');
    let header = parts
        .next()
        .ok_or_else(|| ImportError::Invalid("missing encrypted header".to_owned()))?;
    let ciphertext = parts
        .next()
        .ok_or_else(|| ImportError::Invalid("missing ciphertext".to_owned()))?;
    let mac = parts
        .next()
        .ok_or_else(|| ImportError::Invalid("missing MAC".to_owned()))?;
    if parts.next().is_some() {
        return Err(ImportError::Invalid(
            "malformed encrypted payload".to_owned(),
        ));
    }
    let (version, iv_text) = header
        .split_once('.')
        .ok_or_else(|| ImportError::Invalid("malformed encrypted header".to_owned()))?;
    if version != "2" {
        return Err(ImportError::Invalid(format!(
            "unsupported encrypted payload version {version}"
        )));
    }
    let iv = BASE64
        .decode(iv_text)
        .map_err(|error| ImportError::Decrypt(error.to_string()))?;
    let expected = BASE64
        .decode(mac)
        .map_err(|error| ImportError::Decrypt(error.to_string()))?;
    let master = Zeroizing::new(pbkdf2_sha256(
        password.as_bytes(),
        salt.as_bytes(),
        iterations,
        32,
    ));
    let stretched = Zeroizing::new(pbkdf2_sha256(&master, &iv, 1, 64));
    let (enc_key, mac_key) = stretched.split_at(32);
    if expected.len() != 32 {
        return Err(ImportError::Decrypt("invalid MAC length".to_owned()));
    }
    let expected_key = <[u8; 32]>::try_from(expected.as_slice())
        .map_err(|_| ImportError::Decrypt("invalid MAC length".to_owned()))?;
    let mut verifier = Hmac::<Sha256>::new_from_slice(mac_key)
        .map_err(|error| ImportError::Decrypt(error.to_string()))?;
    verifier.update(format!("{header}|{ciphertext}").as_bytes());
    let verified = verifier.verify_slice(&expected_key).is_ok();
    if !verified {
        return Err(ImportError::Decrypt("MAC verification failed".to_owned()));
    }
    let bytes = BASE64
        .decode(ciphertext)
        .map_err(|error| ImportError::Decrypt(error.to_string()))?;
    if bytes.len() % 16 != 0 {
        return Err(ImportError::Decrypt(
            "ciphertext is not block aligned".to_owned(),
        ));
    }
    let iv_array = <[u8; 16]>::try_from(iv.as_slice())
        .map_err(|_| ImportError::Decrypt("invalid IV length".to_owned()))?;
    let cipher = Aes256CbcDec::new_from_slices(enc_key, &iv_array)
        .map_err(|error| ImportError::Decrypt(error.to_string()))?;
    let mut buffer = bytes;
    let plain = cipher
        .decrypt_padded_mut::<Pkcs7>(&mut buffer)
        .map_err(|error| ImportError::Decrypt(error.to_string()))?;
    Ok(plain.to_vec())
}

fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32, len: usize) -> Vec<u8> {
    let mut output = vec![0_u8; len];
    pbkdf2_hmac::<Sha256>(password, salt, iterations, &mut output);
    output
}

fn convert_item(
    item: &ExternalItem,
    folders: &BTreeMap<&str, &str>,
) -> Result<ImportedItem, ImportError> {
    let kind_value = item.kind.or(item.kind_camel).unwrap_or(TYPE_LOGIN);
    let kind = match kind_value {
        TYPE_NOTE => ItemKind::Note,
        TYPE_SSH_KEY => ItemKind::SshKey,
        TYPE_CARD | TYPE_LOGIN | 0 => ItemKind::Login,
        _ => ItemKind::Login,
    };
    let title = item.name.clone().unwrap_or_else(|| "Untitled".to_owned());
    let notes = item.notes.clone();
    let login = item.login.as_ref();
    let username = login.and_then(|login| login.username.clone());
    let password = login
        .and_then(|login| login.password.clone())
        .or_else(|| notes.clone())
        .unwrap_or_default();
    let totp = login
        .and_then(|login| login.totp.as_deref())
        .and_then(|value| {
            let secret = value
                .split("secret=")
                .nth(1)
                .and_then(|rest| rest.split('&').next())?;
            base32::decode(Alphabet::Rfc4648 { padding: false }, secret)
                .or_else(|| base32::decode(Alphabet::Rfc4648 { padding: true }, secret))
        })
        .map(|bytes| BASE64.encode(bytes));
    let origin = login
        .and_then(|login| login.uris.first())
        .and_then(|uri| uri.uri.clone());
    let mut fields = BTreeMap::new();
    for field in &item.fields {
        if let (Some(name), Some(value)) = (&field.name, &field.value) {
            fields.insert(
                name.clone(),
                SecretString::new(match value {
                    serde_json::Value::String(text) => text.clone(),
                    other => other.to_string(),
                }),
            );
        }
    }
    if let Some(identity) = &item.identity {
        fields.insert(
            "identity".to_owned(),
            SecretString::new(identity.to_string()),
        );
    }
    if let Some(card) = &item.card {
        fields.insert("card".to_owned(), SecretString::new(card.to_string()));
    }
    let folder_id = item
        .folder_id
        .as_deref()
        .or(item.folder_id_camel.as_deref());
    let tags = folder_id
        .and_then(|id| folders.get(id))
        .map(|name| vec![(*name).to_owned()])
        .unwrap_or_default();
    let id = new_item_id()?;
    Ok(ImportedItem {
        id: id.clone(),
        item: Item {
            id,
            kind,
            title,
            username: username.map(SecretString::new),
            secret: SecretString::new(password),
            origin,
            fields,
            tags,
            totp: totp.map(SecretString::new),
        },
    })
}
