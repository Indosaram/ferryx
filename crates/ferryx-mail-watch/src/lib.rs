//! Watches the IMAP and POP3 mailboxes of users who turned on fast alerts and asks the relay to
//! signal their phones. It never fetches headers or bodies, and it keeps each mailbox password
//! only encrypted on disk and only in memory while it connects.

pub mod engine;
pub mod http;
pub mod imap;
pub mod keys;
pub mod limits;
pub mod line;
pub mod net;
pub mod policy;
pub mod pop3;
pub mod providers;
pub mod relay;
pub mod store;
