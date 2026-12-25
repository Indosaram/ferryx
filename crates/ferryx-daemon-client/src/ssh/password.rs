//! Transient OpenSSH askpass credentials. Only a random capability crosses into
//! child environment; passwords never enter argv, environment, or files.

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Password(String);

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Password {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    /// The plaintext, for the askpass channel and its validation only.
    pub fn expose(&self) -> &str {
        &self.0
    }
}
