//! `ferryx-cli calendar connect <provider> | list | disconnect <id>` and
//! `ferryx-cli secretary settings | jobs | cancel | approve | decline`.
//!
//! Calendar connections live in `<data dir>/calendar/connections.json` (no secrets); every token
//! and password goes to the OS keystore the browser vault and mail already use (Keychain,
//! DPAPI, Secret Service). The hub daemon opens the same registry ([`open_registry`]) for the
//! secretary's calendar reads.

#[cfg(all(feature = "hub", feature = "calendar"))]
pub use ferryx_hub_runtime::calendar_store::{open_registry, KeystoreSecrets};

#[cfg(all(not(feature = "hub"), feature = "calendar"))]
mod standalone {
    use std::path::PathBuf;
    use std::sync::Arc;

    use ferryx_calendar::{CalendarError, Registry};

    use crate::browser::vault::keystore::{self, KeyStore, KeystoreError};

    fn calendar_dir() -> Option<PathBuf> {
        crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
            .map(|dir| dir.join("calendar"))
    }

    pub struct KeystoreSecrets(pub Box<dyn KeyStore>);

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
        let http = ferryx_calendar::ReqwestHttp::try_new().map_err(|error| error.to_string())?;
        Ok(Registry::new(
            dir.join("connections.json"),
            Arc::new(secrets),
            Arc::new(http),
        ))
    }
}

#[cfg(all(not(feature = "hub"), feature = "calendar"))]
pub use standalone::{open_registry, KeystoreSecrets};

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
pub use ferryx_hub_runtime::calendar_store::run_secretary_cli;

#[cfg(not(all(feature = "hub", feature = "calendar")))]
pub fn run_secretary_cli(_args: &[String]) -> i32 {
    eprintln!("HUB_FEATURE_NOT_COMPILED: secretary requires the hub and calendar features");
    2
}
