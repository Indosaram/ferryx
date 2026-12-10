//! `ferryx-cli calendar connect <provider> | list | disconnect <id>` and
//! `ferryx-cli secretary settings | jobs | cancel | approve | decline`.
//!
//! Calendar connections live in `<data dir>/calendar/connections.json` (no secrets); every token
//! and password goes to the OS keystore the browser vault and mail already use (Keychain,
//! DPAPI, Secret Service). The hub daemon opens the same registry ([`open_registry`]) for the
//! secretary's calendar reads.
use std::io::BufRead;
use std::path::PathBuf;
use std::sync::Arc;

use ferryx_calendar::{CalendarError, Registry};
use ferryx_hub::HubConfig;

use crate::browser::vault::keystore::{self, KeyStore, KeystoreError};

fn calendar_dir() -> Option<PathBuf> {
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key)).map(|dir| dir.join("calendar"))
}

/// The calendar crate's secret store over the OS keystore. The keystore names a DPAPI key
/// file after the account on Windows, so the account's `:` becomes `-`.
struct KeystoreSecrets(Box<dyn KeyStore>);

fn slot(account: &str) -> String {
    account.replace(':', "-")
}

fn keystore_error(error: KeystoreError) -> CalendarError {
    match error {
        KeystoreError::Unavailable(reason) => CalendarError::Unavailable(reason),
        KeystoreError::Failed(reason) => CalendarError::Io(reason),
    }
}

impl ferryx_calendar::SecretStore for KeystoreSecrets {
    fn load(&self, account: &str) -> ferryx_calendar::Result<Option<Vec<u8>>> {
        self.0.load(&slot(account)).map_err(keystore_error)
    }

    fn store(&self, account: &str, secret: &[u8]) -> ferryx_calendar::Result<()> {
        self.0.store(&slot(account), secret).map_err(keystore_error)
    }

    fn delete(&self, account: &str) -> ferryx_calendar::Result<()> {
        self.0.delete(&slot(account)).map_err(keystore_error)
    }
}

/// The owner's calendar registry. Blocking (reads the registry file): call it off the async
/// runtime threads.
pub fn open_registry() -> Result<Registry, String> {
    let dir = calendar_dir().ok_or("no Ferryx data directory")?;
    let secrets = KeystoreSecrets(keystore::platform(&dir));
    Registry::open(
        dir.join("connections.json"),
        Arc::new(secrets),
        Arc::new(ferryx_calendar::ReqwestHttp::new()),
    )
    .map_err(|error| error.to_string())
}

/// Talks to the owner on this terminal.
struct TerminalIo;

impl ferryx_calendar::cli::ConnectIo for TerminalIo {
    fn say(&mut self, line: &str) {
        println!("{line}");
    }

    fn secret(&mut self, prompt: &str) -> ferryx_calendar::Result<String> {
        eprintln!("{prompt} (read from stdin; pipe it in to keep it off the screen)");
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    }

    fn env(&self, name: &str) -> Option<String> {
        ferryx_hub::hub_env::var(name).ok()
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("runtime: {error}"))
}

pub fn run_calendar_cli(args: &[String]) -> i32 {
    let command = match ferryx_calendar::cli::parse(args.get(2..).unwrap_or_default()) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("{}", error.to_string().trim_start_matches("invalid: "));
            return 2;
        }
    };
    let registry = match open_registry() {
        Ok(registry) => registry,
        Err(error) => {
            eprintln!("calendar: {error}");
            return 1;
        }
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    match runtime.block_on(ferryx_calendar::cli::run(&registry, command, &mut TerminalIo)) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(error) => {
            eprintln!("calendar: {error}");
            1
        }
    }
}

pub fn run_secretary_cli(args: &[String]) -> i32 {
    let Some(command) = ferryx_hub::secretary::cli::parse(args.get(2..).unwrap_or_default()) else {
        eprintln!("{}", ferryx_hub::secretary::cli::USAGE);
        return 2;
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let config = HubConfig::load().unwrap_or_default();
        let path = config
            .database_path
            .clone()
            .unwrap_or_else(ferryx_hub::hub::default_database_path);
        if !path.exists() {
            eprintln!("hub database not found at {}", path.display());
            return 1;
        }
        let pool = match ferryx_hub::storage::connect(&path).await {
            Ok(pool) => pool,
            Err(error) => {
                eprintln!("hub database: {error}");
                return 1;
            }
        };
        match ferryx_hub::secretary::cli::run(&pool, command, open_registry).await {
            Ok(text) => {
                println!("{text}");
                0
            }
            Err(error) => {
                eprintln!("secretary: {error}");
                1
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keystore_slots_are_file_name_safe() {
        assert_eq!(slot(&ferryx_calendar::secret_account("google-1")), "calendar-google-1");
    }

    #[test]
    fn the_calendar_secret_store_round_trips_through_a_keystore() {
        use ferryx_calendar::SecretStore;
        let secrets = KeystoreSecrets(Box::new(keystore::MemoryKeyStore::default()));
        secrets.store("calendar:ics-1", b"token").unwrap();
        assert_eq!(secrets.load("calendar:ics-1").unwrap(), Some(b"token".to_vec()));
        secrets.delete("calendar:ics-1").unwrap();
        assert_eq!(secrets.load("calendar:ics-1").unwrap(), None);
    }
}
