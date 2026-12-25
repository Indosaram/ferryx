//! `ferryx-cli calendar connect <provider> | list | disconnect <id>` and
//! `ferryx-cli secretary settings | jobs | cancel | approve | decline`.
//!
//! Calendar connections live in `<data dir>/calendar/connections.json` (no secrets); every token
//! and password goes to the OS keystore the browser vault and mail already use (Keychain,
//! DPAPI, Secret Service). The hub daemon opens the same registry ([`open_registry`]) for the
//! secretary's calendar reads.
#[cfg(feature = "calendar")]
use std::path::PathBuf;
#[cfg(feature = "calendar")]
use std::sync::Arc;

#[cfg(feature = "calendar")]
use ferryx_calendar::{CalendarError, Registry};

#[cfg(feature = "calendar")]
use crate::browser::vault::keystore::{self, KeyStore, KeystoreError};

#[cfg(feature = "calendar")]
fn calendar_dir() -> Option<PathBuf> {
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|dir| dir.join("calendar"))
}

/// The calendar crate's secret store over the OS keystore. The keystore names a DPAPI key
/// file after the account on Windows, so the account's `:` becomes `-`.
#[cfg(feature = "calendar")]
struct KeystoreSecrets(Box<dyn KeyStore>);

#[cfg(feature = "calendar")]
fn slot(account: &str) -> String {
    account.replace(':', "-")
}

#[cfg(feature = "calendar")]
fn keystore_error(error: KeystoreError) -> CalendarError {
    match error {
        KeystoreError::Unavailable(reason) => CalendarError::Unavailable(reason),
        KeystoreError::Failed(reason) => CalendarError::Io(reason),
    }
}

#[cfg(feature = "calendar")]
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
#[cfg(feature = "calendar")]
pub fn open_registry() -> Result<Registry, String> {
    let dir = calendar_dir().ok_or("no Ferryx data directory")?;
    let secrets = KeystoreSecrets(keystore::platform(&dir));
    let http = ferryx_calendar::ReqwestHttp::try_new().map_err(|error| error.to_string())?;
    Ok(Registry::new(
        dir.join("connections.json"),
        Arc::new(secrets),
        Arc::new(http),
    ))
}

#[cfg(feature = "calendar")]
fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("runtime: {error}"))
}

#[cfg(feature = "calendar")]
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
    match runtime.block_on(ferryx_calendar::cli::execute(
        &registry,
        command,
        &mut ferryx_calendar::cli::TerminalIo,
    )) {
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

#[cfg(not(feature = "calendar"))]
pub fn run_calendar_cli(_args: &[String]) -> i32 {
    eprintln!("CALENDAR_FEATURE_NOT_COMPILED: calendar requires the calendar feature");
    2
}

#[cfg(all(feature = "hub", feature = "calendar"))]
pub fn run_secretary_cli(args: &[String]) -> i32 {
    // It reads the hub database of the bot this machine hosts.
    let args = match super::supervisor_bots::take_hosted_bot(args) {
        Ok(args) => args,
        Err(code) => return code,
    };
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
        let (_, path) = match super::supervisor_bots::hosted_database().await {
            Ok(database) => database,
            Err(refusal) => {
                eprintln!("{}: {}", refusal.code, refusal.message);
                return 1;
            }
        };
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

#[cfg(not(all(feature = "hub", feature = "calendar")))]
pub fn run_secretary_cli(_args: &[String]) -> i32 {
    eprintln!("HUB_FEATURE_NOT_COMPILED: secretary requires the hub and calendar features");
    2
}

#[cfg(all(test, feature = "calendar"))]
mod tests {
    use super::*;

    #[test]
    fn keystore_slots_are_file_name_safe() {
        assert_eq!(
            slot(&ferryx_calendar::secret_account("google-1")),
            "calendar-google-1"
        );
    }

    #[test]
    fn the_calendar_secret_store_round_trips_through_a_keystore() {
        use ferryx_calendar::SecretStore;
        let secrets = KeystoreSecrets(Box::new(keystore::MemoryKeyStore::default()));
        secrets.store("calendar:ics-1", b"token").unwrap();
        assert_eq!(
            secrets.load("calendar:ics-1").unwrap(),
            Some(b"token".to_vec())
        );
        secrets.delete("calendar:ics-1").unwrap();
        assert_eq!(secrets.load("calendar:ics-1").unwrap(), None);
    }
}
