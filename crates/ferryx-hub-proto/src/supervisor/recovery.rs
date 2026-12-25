//! Pure recovery-card wire constants and error enum.

/// Prefix of a recovery card's prompt id; the rest is the incident key.
pub const CARD_PREFIX: &str = "recovery:";

/// Why an owner's tap on a recovery card did nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardError {
    /// No open recovery card has that id (answered, resolved, or from before a restart).
    NotOpen,
    /// The card has no such option.
    BadOption,
    /// The option needed a session operation that failed; the card stays open.
    Failed(String),
}

impl std::fmt::Display for CardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotOpen => write!(f, "that recovery card is no longer open"),
            Self::BadOption => write!(f, "the recovery card has no such option"),
            Self::Failed(why) => write!(f, "the choice could not be carried out: {why}"),
        }
    }
}

impl std::error::Error for CardError {}
