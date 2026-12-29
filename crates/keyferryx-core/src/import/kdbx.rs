//! KeePass KDBX import adapter.
//!
//! Uses `keepass` 0.8 with `save_kdbx4` enabled so the same dependency can
//! build a small KDBX4 fixture for tests. Imported entries become store items
//! with group names copied into tags; secrets are never logged.

use keepass::db::{Database, Entry, NodeRef, Value};
use keepass::{config::KdfConfig, DatabaseKey};

use super::{new_item_id, ImportError, ImportedItem};
use crate::store::{Item, ItemKind, SecretString};

const KDBX_PASSWORD: &str = "kfx-kdbx-password";

/// Parses one KDBX database, returning one item per KeePass entry.
///
/// # Errors
/// Returns an error for unsupported versions, wrong passwords or malformed XML.
pub fn parse_kdbx(
    data: &[u8],
    password: &str,
    keyfile: Option<&[u8]>,
) -> Result<Vec<ImportedItem>, ImportError> {
    let key = DatabaseKey::new().with_password(password);
    let key = match keyfile {
        Some(bytes) => key
            .with_keyfile(&mut std::io::Cursor::new(bytes))
            .map_err(|error| ImportError::Kdbx(error.to_string()))?,
        None => key,
    };
    let database =
        Database::parse(data, key).map_err(|error| ImportError::Kdbx(error.to_string()))?;
    let mut items = Vec::new();
    for node in database.root.children.iter() {
        collect_nodes(node.into(), &[], &mut items)?;
    }
    Ok(items)
}

/// Writes a minimal KDBX4 database for fixture generation.
///
/// # Errors
/// Returns an error when the in-memory database cannot be serialized.
pub fn build_kdbx_fixture(
    entries: &[(String, String, String, String)],
    keyfile: Option<&[u8]>,
) -> Result<Vec<u8>, ImportError> {
    let config = keepass::config::DatabaseConfig {
        kdf_config: KdfConfig::Aes { rounds: 10 },
        ..keepass::config::DatabaseConfig::default()
    };
    let mut database = Database::new(config);
    for (title, username, password, group_name) in entries {
        let mut group = keepass::db::Group::new(group_name);
        let mut entry = Entry::new();
        entry
            .fields
            .insert("Title".to_owned(), Value::Unprotected(title.clone()));
        entry
            .fields
            .insert("UserName".to_owned(), Value::Unprotected(username.clone()));
        entry.fields.insert(
            "Password".to_owned(),
            Value::Protected(password.as_bytes().into()),
        );
        entry.fields.insert(
            "URL".to_owned(),
            Value::Unprotected("https://example.test".to_owned()),
        );
        group.add_child(entry);
        database.root.add_child(group);
    }
    let mut bytes = Vec::new();
    let key = DatabaseKey::new().with_password(KDBX_PASSWORD);
    let key = match keyfile {
        Some(keyfile_bytes) => key
            .with_keyfile(&mut std::io::Cursor::new(keyfile_bytes))
            .map_err(|error| ImportError::Kdbx(error.to_string()))?,
        None => key,
    };
    database
        .save(&mut bytes, key)
        .map_err(|error| ImportError::Kdbx(error.to_string()))?;
    Ok(bytes)
}

fn collect_nodes<'a>(
    node: NodeRef<'a>,
    parents: &[String],
    items: &mut Vec<ImportedItem>,
) -> Result<(), ImportError> {
    match node {
        NodeRef::Group(group) => {
            let mut path = parents.to_vec();
            let name = group.name.trim();
            if !name.is_empty() {
                path.push(name.to_owned());
            }
            for child in &group.children {
                collect_nodes(child.into(), &path, items)?;
            }
        }
        NodeRef::Entry(entry) => items.push(convert_entry(entry, parents)?),
    }
    Ok(())
}

fn convert_entry(entry: &Entry, groups: &[String]) -> Result<ImportedItem, ImportError> {
    let title = entry.get("Title").unwrap_or("Untitled");
    let username = entry.get("UserName").map(str::to_owned);
    let password = entry.get("Password").unwrap_or_default().to_owned();
    let url = entry.get("URL").map(str::to_owned);
    let notes = entry
        .get("otp")
        .or_else(|| entry.get("Notes"))
        .map(str::to_owned);
    let mut fields = std::collections::BTreeMap::new();
    for (key, value) in &entry.fields {
        if matches!(key.as_str(), "Title" | "UserName" | "Password") {
            continue;
        }
        if let Some(text) = value_to_text(value) {
            fields.insert(key.clone(), SecretString::new(text.to_owned()));
        }
    }
    let mut tags = entry.tags.clone();
    tags.extend(groups.iter().cloned());
    tags.sort();
    tags.dedup();
    let id = new_item_id()?;
    Ok(ImportedItem {
        id: id.clone(),
        item: Item {
            id,
            kind: ItemKind::Login,
            title: title.to_owned(),
            username: username.map(SecretString::new),
            secret: SecretString::new(password),
            origin: url,
            fields,
            tags,
            totp: notes.map(SecretString::new),
        },
    })
}

fn value_to_text(value: &Value) -> Option<&str> {
    match value {
        Value::Bytes(_) => None,
        Value::Protected(secret) => std::str::from_utf8(secret.unsecure()).ok(),
        Value::Unprotected(text) => Some(text),
    }
}
