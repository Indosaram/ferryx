//! Import adapters that convert external vault formats into store items.
//!
//! Parsing is pure: adapters never touch the store or the broker. The owner
//! API persists returned items only after its own presence confirmation.

use crate::store::{Item, ItemId};

pub mod bitwarden;
pub mod kdbx;

/// One parsed external record, ready for encrypted storage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportedItem {
    pub id: ItemId,
    pub item: Item,
}

/// Result of one owner import operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportReport {
    /// Number of records persisted during this import.
    pub imported: usize,
    /// Number of records skipped because an identical live item exists.
    pub skipped_duplicates: usize,
    /// Identifiers of the persisted records, in import order.
    pub ids: Vec<ItemId>,
    /// Owner-facing guidance, including secure deletion of the source export.
    pub warnings: Vec<String>,
}

impl ImportReport {
    /// Warning returned with every import result.
    pub fn delete_export_warning() -> String {
        "Securely delete the source export file after verifying the imported items.".to_owned()
    }
}

/// Failures while reading an external export.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// Input is not a supported export or has an invalid field.
    #[error("invalid import data: {0}")]
    Invalid(String),
    /// An encrypted export could not be unlocked.
    #[error("could not decrypt import data: {0}")]
    Decrypt(String),
    /// A KeePass database could not be opened.
    #[error("could not open KDBX database: {0}")]
    Kdbx(String),
    /// A Bitwarden JSON export could not be parsed.
    #[error("could not parse Bitwarden JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// Random identifier generation failed.
    #[error("identifier generation failed: {0}")]
    Random(String),
}

/// Source format selected by the owner-side import call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportFormat {
    Kdbx,
    Bitwarden,
}

impl ImportFormat {
    /// Parses a format name from a wire request.
    pub fn parse(value: &str) -> Result<Self, ImportError> {
        match value.to_ascii_lowercase().as_str() {
            "kdbx" => Ok(Self::Kdbx),
            "bitwarden" | "bitwarden_json" => Ok(Self::Bitwarden),
            other => Err(ImportError::Invalid(format!(
                "unknown import format {other}"
            ))),
        }
    }
}

/// Parses an export in the requested format.
///
/// # Errors
/// Returns format-specific parse, decryption or KDF errors.
pub fn parse_import(
    format: ImportFormat,
    data: &[u8],
    password: &str,
    keyfile: Option<&[u8]>,
) -> Result<Vec<ImportedItem>, ImportError> {
    match format {
        ImportFormat::Kdbx => kdbx::parse_kdbx(data, password, keyfile),
        ImportFormat::Bitwarden => bitwarden::parse_bitwarden_json(data, password),
    }
}

fn new_item_id() -> Result<ItemId, ImportError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| ImportError::Random(error.to_string()))?;
    let uuid = uuid::Uuid::from_bytes(bytes);
    ItemId::try_from(uuid.to_string()).map_err(|error| ImportError::Random(error.to_string()))
}
