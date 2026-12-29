//! Signed, scoped leases. Tokens carry metadata only, never secret values.
//!
//! A lease is bound to an item, a principal, a machine, a purpose and a validity
//! window. The broker keeps signed use/revocation state in `<home>/leases.json`;
//! a corrupt state file fails closed by revoking every token ever issued.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod purpose;
mod state;
mod token;

pub use purpose::{hash_executable, is_interpreter, render_argv};
pub use state::{
    anchored_min_epoch, open_anchored, revoke_all, revoke_item, revoke_lease, revoke_principal,
    sync_epoch_anchor, LeaseStateStore, LeaseStoreError, EPOCH_META_KEY,
};
pub use token::{decode_verified, issue, verify, verify_readonly};

/// Default lease lifetime in seconds.
pub const DEFAULT_TTL: i64 = 3600;
/// Maximum lease lifetime in seconds.
pub const MAX_TTL: i64 = 86_400;
/// Future issuance accepted up to this many seconds of clock skew.
pub const CLOCK_SKEW: i64 = 60;
/// Maximum byte length of a rendered parameter value.
pub const MAX_PARAM_BYTES: usize = 256;

/// Shells and interpreters that can turn an argument into arbitrary code.
pub const INTERPRETERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "pwsh",
    "powershell",
    "cmd",
    "python",
    "python3",
    "node",
    "bun",
    "deno",
    "perl",
    "ruby",
    "php",
    "lua",
    "osascript",
    "env",
    "xargs",
    "busybox",
];

/// One placeholder in an exec argv template. Parameters never carry secrets.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ArgSlot {
    /// Fixed argument passed exactly as stored.
    Literal(String),
    /// Agent-supplied argument, validated at render time.
    Param {
        /// Name the agent supplies.
        name: String,
        /// Anchored regular expression the runtime dispatches on.
        pattern: String,
    },
}

/// Inputs to a pinned exec lease, grouped so construction has one argument.
#[derive(Clone, Debug)]
pub struct ExecLeaseInput {
    /// Program path; must canonicalize to an absolute path.
    pub program_path: PathBuf,
    /// Fixed and parameterized arguments.
    pub argv_template: Vec<ArgSlot>,
    /// Environment variable the broker uses to deliver the secret.
    pub env_name: String,
    /// Set only after an explicitly warned owner approval.
    pub interpreter_approved: bool,
}

/// One-header HTTP delivery rule. Construct only through [`HttpPurpose::new`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HttpPurpose {
    /// Exact hosts (or `*.suffix` wildcards) where the header may be sent.
    pub host_allow: Vec<String>,
    /// The single header the broker may inject.
    pub header_name: String,
    /// Optional literal prefix prepended inside that one header.
    pub scheme_prefix: Option<String>,
}

impl HttpPurpose {
    /// Validates the allowlist, header name and optional scheme prefix.
    ///
    /// # Errors
    /// Returns [`LeaseError::EmptyHostAllowlist`], [`LeaseError::InvalidHeaderName`]
    /// or [`LeaseError::InvalidSchemePrefix`].
    pub fn new(
        host_allow: Vec<String>,
        header_name: &str,
        scheme_prefix: Option<String>,
    ) -> Result<Self, LeaseError> {
        validate_http(host_allow.as_slice(), header_name, scheme_prefix.as_deref())?;
        Ok(Self {
            host_allow,
            header_name: header_name.to_owned(),
            scheme_prefix,
        })
    }
}

fn validate_env_name(name: &str) -> Result<(), LeaseError> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(LeaseError::InvalidEnvName(name.to_owned()));
    }
    Ok(())
}

/// Validates one HTTP delivery rule without allocating.
pub(super) fn validate_http(
    host_allow: &[String],
    header_name: &str,
    scheme_prefix: Option<&str>,
) -> Result<(), LeaseError> {
    if host_allow.is_empty()
        || host_allow
            .iter()
            .any(|host| host.is_empty() || host.bytes().any(|byte| byte <= 0x20 || byte == 0x7f))
    {
        return Err(LeaseError::EmptyHostAllowlist);
    }
    if header_name.is_empty()
        || !header_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(LeaseError::InvalidHeaderName);
    }
    if scheme_prefix.is_some_and(|prefix| {
        prefix
            .bytes()
            .any(|byte| byte < 0x20 || byte == 0x7f || !byte.is_ascii())
    }) {
        return Err(LeaseError::InvalidSchemePrefix);
    }
    Ok(())
}

/// Everything a lease authorizes. The secret is never part of this type.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Purpose {
    /// Run one pinned program with a validated argv template.
    Exec {
        /// Canonical path to the pinned program.
        program_path: PathBuf,
        /// SHA-256 digest of the pinned program bytes at issuance.
        program_sha256: [u8; 32],
        /// Fixed and parameterized arguments.
        argv_template: Vec<ArgSlot>,
        /// Environment variable the broker uses to deliver the secret.
        env_name: String,
        /// Set only after an explicitly warned owner approval.
        interpreter_approved: bool,
    },
    /// Inject the secret into one HTTP header for allowed hosts.
    Http {
        /// Exact hosts or wildcard suffixes.
        host_allow: Vec<String>,
        /// The one header the broker may inject.
        header_name: String,
        /// Optional literal prefix.
        scheme_prefix: Option<String>,
    },
    /// Fill one exact browser origin.
    BrowserFill {
        /// Exact origin, including scheme and port.
        origin: String,
    },
    /// Supply a password to an SSH askpass helper.
    SshAskpass {
        /// Host the password may be sent to.
        host: String,
    },
}

/// Namespace for validated purpose constructors.
#[derive(Debug)]
pub struct LeasePurpose;

impl LeasePurpose {
    /// Canonicalizes the program, hashes its bytes and validates every slot.
    ///
    /// # Errors
    /// Returns a path, interpreter, regex, I/O or hash error.
    pub fn exec(input: ExecLeaseInput) -> Result<Purpose, LeaseError> {
        let canonical =
            std::fs::canonicalize(&input.program_path).map_err(|_| LeaseError::NonCanonicalPath)?;
        if !canonical.is_absolute()
            || canonical.components().any(|part| {
                matches!(
                    part,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            })
        {
            return Err(LeaseError::NonCanonicalPath);
        }
        if is_interpreter(&canonical) && !input.interpreter_approved {
            return Err(LeaseError::InterpreterNotApproved);
        }
        for slot in &input.argv_template {
            if let ArgSlot::Param { name, pattern } = slot {
                if name.is_empty() || name.len() > MAX_PARAM_BYTES {
                    return Err(LeaseError::InvalidParamName(name.clone()));
                }
                let anchored = format!("^(?:{pattern})$");
                regex::Regex::new(&anchored)
                    .map_err(|_| LeaseError::InvalidPattern(pattern.clone()))?;
            }
        }
        validate_env_name(&input.env_name)?;
        Ok(Purpose::Exec {
            program_path: canonical.clone(),
            program_sha256: hash_executable(&canonical)?,
            argv_template: input.argv_template,
            env_name: input.env_name,
            interpreter_approved: input.interpreter_approved,
        })
    }

    /// Describes a program on another machine, which hashed it itself. That machine checks the
    /// digest again before it runs the program.
    ///
    /// # Errors
    /// Returns [`LeaseError::NonCanonicalPath`] or [`LeaseError::InvalidEnvName`].
    pub fn remote_exec(
        program_path: PathBuf,
        program_sha256: [u8; 32],
        args: Vec<String>,
        env_name: String,
    ) -> Result<Purpose, LeaseError> {
        if program_path.as_os_str().is_empty() {
            return Err(LeaseError::NonCanonicalPath);
        }
        validate_env_name(&env_name)?;
        Ok(Purpose::Exec {
            program_path,
            program_sha256,
            argv_template: args.into_iter().map(ArgSlot::Literal).collect(),
            env_name,
            interpreter_approved: false,
        })
    }

    /// Builds a validated single-header HTTP purpose.
    ///
    /// # Errors
    /// Returns [`LeaseError::EmptyHostAllowlist`], [`LeaseError::InvalidHeaderName`]
    /// or [`LeaseError::InvalidSchemePrefix`].
    pub fn http(http: HttpPurpose) -> Result<Purpose, LeaseError> {
        validate_http(
            &http.host_allow,
            &http.header_name,
            http.scheme_prefix.as_deref(),
        )?;
        Ok(Purpose::Http {
            host_allow: http.host_allow,
            header_name: http.header_name,
            scheme_prefix: http.scheme_prefix,
        })
    }
}

/// Inputs for one signed lease, grouped to keep constructors small.
#[derive(Clone, Debug)]
pub struct LeaseInput {
    /// Unique lease identifier.
    pub lease_id: Uuid,
    /// Item whose value the broker may use.
    pub item_id: Uuid,
    /// Principal the lease was issued to.
    pub principal: String,
    /// Machine allowed to use the lease.
    pub machine_id: String,
    /// Authorized operation and its pinned inputs.
    pub purpose: Purpose,
    /// Issuance time, in whole Unix seconds.
    pub issued_at: i64,
    /// Expiry time, in whole Unix seconds.
    pub expires_at: i64,
    /// Maximum successful uses.
    pub max_uses: u32,
    /// Random token nonce, preventing payload reuse.
    pub nonce: [u8; 16],
}

impl Lease {
    /// Builds a lease after checking its TTL.
    ///
    /// # Errors
    /// Returns [`LeaseError::InvalidTtl`] for a zero or overlong window.
    pub fn new(input: LeaseInput) -> Result<Self, LeaseError> {
        Self::validate_ttl(input.expires_at.saturating_sub(input.issued_at))?;
        Ok(Self {
            lease_id: input.lease_id,
            item_id: input.item_id,
            principal: input.principal,
            machine_id: input.machine_id,
            purpose: input.purpose,
            issued_at: input.issued_at,
            expires_at: input.expires_at,
            max_uses: input.max_uses,
            nonce: input.nonce,
        })
    }
}

/// Signed lease metadata. This is the entire token payload.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    /// Unique lease identifier.
    pub lease_id: Uuid,
    /// Item whose value the broker may use.
    pub item_id: Uuid,
    /// Principal the lease was issued to.
    pub principal: String,
    /// Machine allowed to use the lease.
    pub machine_id: String,
    /// Authorized operation and its pinned inputs.
    pub purpose: Purpose,
    /// Issuance time, in whole Unix seconds.
    pub issued_at: i64,
    /// Expiry time, in whole Unix seconds.
    pub expires_at: i64,
    /// Maximum successful uses.
    pub max_uses: u32,
    /// Random token nonce, preventing payload reuse.
    pub nonce: [u8; 16],
}

impl Lease {
    /// Rejects zero-length and overlong validity windows at issue time.
    ///
    /// # Errors
    /// Returns [`LeaseError::InvalidTtl`] outside `1..=MAX_TTL`.
    pub fn validate_ttl(ttl: i64) -> Result<(), LeaseError> {
        if ttl <= 0 || ttl > MAX_TTL {
            Err(LeaseError::InvalidTtl(ttl))
        } else {
            Ok(())
        }
    }
}

/// Every failure is metadata-only; no token or secret is included.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LeaseError {
    /// Token is malformed or not base64url.
    #[error("malformed lease token")]
    MalformedToken,
    /// The Ed25519 signature did not verify.
    #[error("lease signature is invalid")]
    BadSignature,
    /// The lease has expired.
    #[error("lease has expired")]
    Expired,
    /// Issued too far in the future.
    #[error("lease issuance is ahead of the verifier clock")]
    ClockSkew,
    /// All permitted uses were consumed.
    #[error("lease maximum uses exceeded")]
    MaxUsesExceeded,
    /// Lease, principal, item or all leases were revoked.
    #[error("lease is revoked")]
    Revoked,
    /// Token machine does not match the caller.
    #[error("lease machine mismatch")]
    MachineMismatch,
    /// Token principal does not match the caller.
    #[error("lease principal mismatch")]
    PrincipalMismatch,
    /// Validity window is zero or longer than 24 hours.
    #[error("invalid lease TTL: {0}")]
    InvalidTtl(i64),
    /// Program path could not be canonicalized.
    #[error("program path is not canonical")]
    NonCanonicalPath,
    /// Shell/interpreter use was not specifically approved.
    #[error("interpreter execution was not approved")]
    InterpreterNotApproved,
    /// Regex for a parameter is invalid.
    #[error("invalid parameter pattern: {0}")]
    InvalidPattern(String),
    /// Parameter name is invalid.
    #[error("invalid parameter name: {0}")]
    InvalidParamName(String),
    /// Environment variable name is invalid.
    #[error("invalid environment variable name: {0}")]
    InvalidEnvName(String),
    /// HTTP lease has no host allowlist.
    #[error("HTTP lease needs at least one allowed host")]
    EmptyHostAllowlist,
    /// HTTP header name is not valid.
    #[error("invalid HTTP header name")]
    InvalidHeaderName,
    /// HTTP scheme prefix contains a control or non-ASCII byte.
    #[error("invalid HTTP scheme prefix")]
    InvalidSchemePrefix,
    /// Lease requires at least one successful use.
    #[error("lease max_uses must be at least one")]
    InvalidMaxUses,
    /// An agent did not supply a required parameter.
    #[error("missing lease parameter: {0}")]
    MissingParam(String),
    /// An agent supplied an undeclared parameter.
    #[error("unexpected lease parameter: {0}")]
    UnexpectedParam(String),
    /// A parameter value did not match its anchored regex.
    #[error("parameter failed its pattern: {0}")]
    PatternMismatch(String),
    /// A parameter value exceeded 256 bytes.
    #[error("lease parameter exceeds 256 bytes")]
    ParamTooLong,
    /// A parameter value contained a NUL byte.
    #[error("lease parameter contains a NUL byte")]
    NulByte,
    /// Could not hash the pinned executable.
    #[error("executable hashing failed")]
    Hash(String),
}

impl From<LeaseStoreError> for LeaseError {
    fn from(error: LeaseStoreError) -> Self {
        match error {
            LeaseStoreError::IntegrityFailed => Self::Revoked,
            other => Self::Hash(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpreter_list_is_closed_and_case_insensitive() {
        assert!(INTERPRETERS.contains(&"busybox"));
        assert!(is_interpreter(std::path::Path::new("PYTHON3.EXE")));
        assert!(!is_interpreter(std::path::Path::new("git")));
    }

    #[test]
    fn http_purpose_rejects_empty_allowlist_and_bad_header() {
        assert!(HttpPurpose::new(vec![], "Authorization", None).is_err());
        assert!(HttpPurpose::new(vec!["h".into()], "Bad Header", None).is_err());
        assert!(HttpPurpose::new(vec!["h".into()], "X-Key", None).is_ok());
    }

    #[test]
    fn http_purpose_rejects_control_bytes_in_scheme_prefix() {
        assert!(HttpPurpose::new(
            vec!["h".into()],
            "Authorization",
            Some("Bearer \r\nX-Injected: 1".into()),
        )
        .is_err());
        assert!(
            HttpPurpose::new(vec!["h".into()], "Authorization", Some("Bearer\0".into()),).is_err()
        );
        assert!(
            HttpPurpose::new(vec!["h".into()], "Authorization", Some("Bearer ".into()),).is_ok()
        );
    }
}
