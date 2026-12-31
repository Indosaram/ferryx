use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("Database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Not found: {0}")]
    NotFound(String),

    #[error("Validation error: {0}")]
    Validation(String),

    #[error("Auth error: {0}")]
    Auth(String),

    #[error("Network error: {0}")]
    Network(String),

    /// The server was reached and failed to carry out this request.
    #[error("Server error: {0}")]
    Server(String),

    #[error("Delivery uncertain: {0}")]
    DeliveryUncertain(String),

    #[error("Not supported by this account: {0}")]
    Unsupported(crate::mailbox::MailboxOperation),

    #[error("AI error: {0}")]
    Ai(String),

    #[error("Keyring error: {0}")]
    Keyring(String),

    #[error("Internal error: {0}")]
    Internal(String),

    /// A newer build wrote this mail store. It was left exactly as it is.
    #[error("the mail store has schema {found}, this version of Ferryx knows up to {known}")]
    SchemaTooNew { found: i64, known: i64 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_display() {
        let err = AppError::NotFound("test item".to_string());
        assert_eq!(err.to_string(), "Not found: test item");
    }

    #[test]
    fn test_io_error_conversion() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file missing");
        let app_err: AppError = io_err.into();
        assert!(app_err.to_string().contains("IO error"));
    }
}
