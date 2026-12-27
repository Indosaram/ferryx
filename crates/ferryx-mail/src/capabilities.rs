//! What the UI may offer for an account, so it can hide the rest.

use ferryx_mail_core::mailbox::{Capabilities, MailProtocol};
use rusqlite::{Connection, OptionalExtension as _};
use serde::Serialize;

use crate::error::{MailFfiError, Result};

#[derive(Debug, Serialize)]
pub struct AccountCapabilities {
    pub account_id: String,
    pub protocol: MailProtocol,
    #[serde(flatten)]
    pub capabilities: Capabilities,
}

/// Known from the account row alone; nothing is connected.
pub fn account_capabilities(conn: &Connection, account_id: &str) -> Result<AccountCapabilities> {
    let protocol: String = conn
        .query_row(
            "SELECT protocol FROM accounts WHERE id = ?1",
            [account_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| MailFfiError::AccountNotFound(account_id.to_string()))?;
    let protocol = MailProtocol::parse(&protocol);
    Ok(AccountCapabilities {
        account_id: account_id.to_string(),
        protocol,
        capabilities: protocol.capabilities(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_follow_the_account_protocol() {
        let conn = Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, email, display_name, imap_host, smtp_host, username, protocol)
                 VALUES ('a', 'a@example.com', 'A', 'h', 'h', 'a', 'pop3');",
        )
        .unwrap();

        let value = serde_json::to_value(account_capabilities(&conn, "a").unwrap()).unwrap();

        assert_eq!(value["protocol"], "pop3");
        assert_eq!(value["flags"], false);
        assert_eq!(value["send"], true);
        assert!(matches!(
            account_capabilities(&conn, "missing"),
            Err(MailFfiError::AccountNotFound(_))
        ));
    }
}
