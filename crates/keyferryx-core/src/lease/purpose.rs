//! Program/interpreter classification, argv rendering and executable hashing.

use std::{collections::BTreeSet, fs, path::Path};

use regex::Regex;
use sha2::{Digest, Sha256};

use super::{ArgSlot, LeaseError, INTERPRETERS, MAX_PARAM_BYTES};

/// Returns true when the canonical file name names a shell or interpreter.
pub fn is_interpreter(path: &Path) -> bool {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // Split on both separators: the path may name a program on a machine with another OS.
    let name = resolved
        .to_str()
        .and_then(|value| value.rsplit(['/', '\\']).next())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let stem = name
        .strip_suffix(".exe")
        .unwrap_or(&name)
        .split('.')
        .next()
        .unwrap_or_default();
    INTERPRETERS.contains(&stem)
}

/// Renders an argv template after validating every parameter value.
///
/// # Errors
/// Returns an error for missing, extra, overlong, NUL-bearing or mismatched values.
pub fn render_argv(
    slots: &[ArgSlot],
    params: &std::collections::HashMap<String, String>,
) -> Result<Vec<String>, LeaseError> {
    let mut expected = BTreeSet::new();
    let mut rendered = Vec::with_capacity(slots.len());
    for slot in slots {
        match slot {
            ArgSlot::Literal(value) => rendered.push(value.clone()),
            ArgSlot::Param { name, pattern } => {
                expected.insert(name.clone());
                let value = params
                    .get(name)
                    .ok_or_else(|| LeaseError::MissingParam(name.clone()))?;
                if value.len() > MAX_PARAM_BYTES {
                    return Err(LeaseError::ParamTooLong);
                }
                if value.as_bytes().contains(&0) {
                    return Err(LeaseError::NulByte);
                }
                let anchored = format!("^(?:{pattern})$");
                let regex = Regex::new(&anchored)
                    .map_err(|_| LeaseError::InvalidPattern(pattern.clone()))?;
                if !regex.is_match(value) {
                    return Err(LeaseError::PatternMismatch(name.clone()));
                }
                rendered.push(value.clone());
            }
        }
    }
    for supplied in params.keys() {
        if !expected.contains(supplied) {
            return Err(LeaseError::UnexpectedParam(supplied.clone()));
        }
    }
    Ok(rendered)
}

/// SHA-256 digest of an executable file's bytes.
///
/// # Errors
/// Returns an I/O error when the file cannot be read.
pub fn hash_executable(canonical_path: &Path) -> Result<[u8; 32], LeaseError> {
    let bytes = fs::read(canonical_path).map_err(|error| LeaseError::Hash(error.to_string()))?;
    Ok(Sha256::digest(bytes).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_argv_accepts_valid_values_and_rejects_extra_params() {
        let slots = vec![ArgSlot::Param {
            name: "tag".into(),
            pattern: "[a-z]+".into(),
        }];
        let valid = std::collections::HashMap::from([("tag".to_owned(), "ok".to_owned())]);
        let extra = std::collections::HashMap::from([
            ("tag".to_owned(), "ok".to_owned()),
            ("evil".to_owned(), "x".to_owned()),
        ]);
        assert_eq!(render_argv(&slots, &valid).unwrap(), vec!["ok"]);
        assert!(matches!(
            render_argv(&slots, &extra),
            Err(LeaseError::UnexpectedParam(_))
        ));
    }
}
