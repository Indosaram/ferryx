//! `ferryx-cli calendar connect <provider> | list | disconnect <id>`, independent of any
//! terminal: [`parse`] reads the words after `calendar`, [`execute`] performs the command on
//! a [`Registry`] and talks to the owner through a [`ConnectIo`] (prompts, the device code, the
//! sign-in URL). [`run`] is the whole command for a binary, on the terminal ([`TerminalIo`]).
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{Duration, Utc};

use crate::model::{CalendarError, ProviderKind, Result, TimeWindow};
use crate::oauth::{self, OAuthSecret};
use crate::provider::CalendarProvider;
use crate::providers::{caldav, eventkit, ics};
use crate::registry::{Connection, Registry};
use crate::secrets::{secret_account, MemorySecretStore, SecretStore};

pub const USAGE: &str = "usage: ferryx-cli calendar connect <google|outlook|icloud|fastmail|nextcloud|caldav|ics|macos> \
[--url <url>] [--user <name>] [--label <text>] [--calendar <id>]...
       ferryx-cli calendar list
       ferryx-cli calendar disconnect <id>";

const BROWSER_SIGN_IN: StdDuration = StdDuration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectArgs {
    pub kind: ProviderKind,
    /// The word the owner typed (`icloud`), which picks a CalDAV server.
    pub provider_word: String,
    pub url: Option<String>,
    pub username: Option<String>,
    pub label: Option<String>,
    pub calendars: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Connect(ConnectArgs),
    List,
    Disconnect { id: String },
}

/// The owner's side of a command.
pub trait ConnectIo: Send {
    /// Shows one line to the owner.
    fn say(&mut self, line: &str);
    /// Asks for a secret without echoing it (a CalDAV app-specific password).
    fn secret(&mut self, prompt: &str) -> Result<String>;
    /// An environment value (the OAuth client ids). Never a token.
    fn env(&self, name: &str) -> Option<String>;
}

/// The owner at a terminal: lines on stderr, the password read without echo, the process
/// environment.
pub struct TerminalIo;

impl ConnectIo for TerminalIo {
    fn say(&mut self, line: &str) {
        eprintln!("{line}");
    }

    fn secret(&mut self, prompt: &str) -> Result<String> {
        rpassword::prompt_password(prompt).map_err(CalendarError::from)
    }

    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

/// `ferryx-cli calendar <args>` on the terminal: parses `args` (the words after `calendar`) and
/// executes them; the text to print on success.
pub async fn run(registry: &Registry, args: &[String]) -> Result<String> {
    execute(registry, parse(args)?, &mut TerminalIo).await
}

/// The command in `args`, the words after `calendar`.
pub fn parse(args: &[String]) -> Result<Command> {
    let usage = || CalendarError::Invalid(USAGE.into());
    let (verb, rest) = args.split_first().ok_or_else(usage)?;
    match verb.as_str() {
        "list" if rest.is_empty() => Ok(Command::List),
        "disconnect" => match rest {
            [id] => Ok(Command::Disconnect { id: id.clone() }),
            _ => Err(usage()),
        },
        "connect" => {
            let (word, flags) = rest.split_first().ok_or_else(usage)?;
            let kind = ProviderKind::parse(word).ok_or_else(|| {
                CalendarError::Invalid(format!("unknown calendar provider `{word}`\n{USAGE}"))
            })?;
            let mut connect = ConnectArgs {
                kind,
                provider_word: word.to_ascii_lowercase(),
                url: None,
                username: None,
                label: None,
                calendars: Vec::new(),
            };
            let mut flags = flags.iter();
            while let Some(flag) = flags.next() {
                let value = flags.next().ok_or_else(usage)?.clone();
                match flag.as_str() {
                    "--url" => connect.url = Some(value),
                    "--user" => connect.username = Some(value),
                    "--label" => connect.label = Some(value),
                    "--calendar" => connect.calendars.push(value),
                    _ => return Err(usage()),
                }
            }
            Ok(Command::Connect(connect))
        }
        _ => Err(usage()),
    }
}

/// Performs `command`; the text to print on success.
pub async fn execute(
    registry: &Registry,
    command: Command,
    io: &mut dyn ConnectIo,
) -> Result<String> {
    match command {
        Command::List => list(registry),
        Command::Disconnect { id } => {
            if registry.remove(&id)? {
                Ok(format!("Disconnected {id}."))
            } else {
                Err(CalendarError::NotConnected(format!(
                    "no calendar connection {id}"
                )))
            }
        }
        Command::Connect(args) => {
            let connection = connect(registry, &args, io).await?;
            Ok(format!(
                "Connected {} ({}).",
                connection.id, connection.label
            ))
        }
    }
}

fn list(registry: &Registry) -> Result<String> {
    let connections = registry.connections()?;
    if connections.is_empty() {
        return Ok("No calendars are connected.".into());
    }
    Ok(connections
        .iter()
        .map(|connection| {
            let mut line = format!(
                "{}  {}  {}",
                connection.id, connection.provider, connection.label
            );
            if let Some(url) = &connection.url {
                line.push_str(&format!("  {url}"));
            }
            if !connection.calendars.is_empty() {
                line.push_str(&format!("  [{}]", connection.calendars.join(", ")));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn caldav_url(args: &ConnectArgs) -> Result<String> {
    if let Some(url) = &args.url {
        return Ok(url.clone());
    }
    match args.provider_word.as_str() {
        "icloud" => Ok(caldav::ICLOUD_URL.into()),
        "fastmail" => Ok(caldav::FASTMAIL_URL.into()),
        _ => Err(CalendarError::Invalid(
            "this CalDAV server needs --url (Nextcloud: https://<host>/remote.php/dav/)".into(),
        )),
    }
}

fn required_env(io: &dyn ConnectIo, name: &str) -> Result<String> {
    io.env(name)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            CalendarError::Unavailable(format!(
                "set {name} to your own OAuth app's client id first"
            ))
        })
}

/// Signs in to `args.kind`, checks the connection reads, and adds it to `registry`.
pub async fn connect(
    registry: &Registry,
    args: &ConnectArgs,
    io: &mut dyn ConnectIo,
) -> Result<Connection> {
    let id = registry.next_id(args.kind)?;
    let default_label = match args.kind {
        ProviderKind::Google => "Google Calendar",
        ProviderKind::Microsoft => "Microsoft 365",
        ProviderKind::Caldav => "CalDAV",
        ProviderKind::Ics => "ICS subscription",
        ProviderKind::Eventkit => "macOS Calendar",
    };
    let mut connection = Connection {
        id: id.clone(),
        provider: args.kind,
        label: args
            .label
            .clone()
            .unwrap_or_else(|| default_label.to_owned()),
        url: None,
        username: None,
        calendars: args.calendars.clone(),
        created_at: Utc::now(),
    };
    let secret: Option<Vec<u8>> =
        match args.kind {
            ProviderKind::Google => {
                let client_id = required_env(io, oauth::GOOGLE_CLIENT_ID_ENV)?;
                let client_secret = io.env(oauth::GOOGLE_CLIENT_SECRET_ENV).unwrap_or_default();
                let (verifier, challenge) = oauth::pkce_pair();
                let state = oauth::random_state();
                let mut redirect_uri = String::new();
                let code = oauth::loopback_code(BROWSER_SIGN_IN, |redirect| {
                    redirect_uri = redirect.to_owned();
                    let url = oauth::google_authorize_url(&client_id, redirect, &challenge, &state);
                    io.say(&format!(
                        "Open this address in a browser on this machine to sign in:\n{url}"
                    ));
                    url
                })
                .await?;
                let tokens = oauth::google_exchange(
                    registry.http().as_ref(),
                    &client_id,
                    &client_secret,
                    &code,
                    &verifier,
                    &redirect_uri,
                )
                .await?;
                let secret = OAuthSecret {
                    client_id,
                    client_secret: Some(client_secret).filter(|value| !value.is_empty()),
                    tokens,
                };
                Some(serde_json::to_vec(&secret)?)
            }
            ProviderKind::Microsoft => {
                let client_id = required_env(io, oauth::MS_CLIENT_ID_ENV)?;
                let http = registry.http();
                let device = oauth::ms_start_device(http.as_ref(), &client_id).await?;
                io.say(&format!(
                    "Open {} on any device and enter the code {}.",
                    device.verification_uri, device.user_code
                ));
                let tokens = oauth::ms_poll_device(http.as_ref(), &client_id, &device).await?;
                Some(serde_json::to_vec(&OAuthSecret {
                    client_id,
                    client_secret: None,
                    tokens,
                })?)
            }
            ProviderKind::Caldav => {
                let url = caldav_url(args)?;
                let username = args.username.clone().ok_or_else(|| {
                    CalendarError::Invalid("a CalDAV connection needs --user".into())
                })?;
                let password = io.secret("App-specific password: ")?;
                let trial_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
                trial_store.store(&secret_account(&id), password.as_bytes())?;
                let trial = caldav::CaldavCalendar::new(
                    &id,
                    &url,
                    &username,
                    args.calendars.clone(),
                    trial_store,
                    registry.http(),
                );
                let found = trial.collections().await?;
                if found.is_empty() {
                    return Err(CalendarError::NotConnected(
                        "the CalDAV account has no event calendar".into(),
                    ));
                }
                io.say(&format!("Found {} calendar(s).", found.len()));
                connection.url = Some(url);
                connection.username = Some(username);
                Some(password.into_bytes())
            }
            ProviderKind::Ics => {
                let raw = args.url.clone().ok_or_else(|| {
                    CalendarError::Invalid("an ICS subscription needs --url".into())
                })?;
                let trial = ics::IcsSubscription::new(&id, &raw, registry.http())?;
                let now = Utc::now();
                trial
                    .list_events(&TimeWindow::new(now, now + Duration::days(1)))
                    .await?;
                connection.url = Some(ics::feed_url(&raw)?);
                None
            }
            ProviderKind::Eventkit => {
                eventkit::request_access().await?;
                None
            }
        };
    registry.add(connection.clone(), secret.as_deref())?;
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{FixtureHttp, HttpClient};
    use crate::registry::tests::Scratch;
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeIo {
        said: Vec<String>,
        password: Option<String>,
        env: HashMap<String, String>,
    }

    impl ConnectIo for FakeIo {
        fn say(&mut self, line: &str) {
            self.said.push(line.to_owned());
        }

        fn secret(&mut self, _prompt: &str) -> Result<String> {
            self.password
                .clone()
                .ok_or_else(|| CalendarError::Invalid("no password".into()))
        }

        fn env(&self, name: &str) -> Option<String> {
            self.env.get(name).cloned()
        }
    }

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn registry(scratch: &Scratch, http: FixtureHttp) -> (Registry, Arc<dyn SecretStore>) {
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let http: Arc<dyn HttpClient> = Arc::new(http);
        (
            Registry::new(scratch.file(), secrets.clone(), http),
            secrets,
        )
    }

    #[test]
    fn commands_parse() {
        assert_eq!(parse(&words("list")).unwrap(), Command::List);
        assert_eq!(
            parse(&words("disconnect ics-1")).unwrap(),
            Command::Disconnect { id: "ics-1".into() }
        );
        let Command::Connect(args) = parse(&words(
            "connect iCloud --user me@icloud.com --calendar a --calendar b",
        ))
        .unwrap() else {
            panic!("not a connect");
        };
        assert_eq!(args.kind, ProviderKind::Caldav);
        assert_eq!(args.provider_word, "icloud");
        assert_eq!(args.username.as_deref(), Some("me@icloud.com"));
        assert_eq!(args.calendars, vec!["a", "b"]);
        for bad in [
            "",
            "connect",
            "connect yahoo",
            "connect ics --url",
            "connect ics --bogus x",
            "list extra",
            "disconnect",
        ] {
            assert!(parse(&words(bad)).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn connects_lists_and_disconnects_an_ics_feed() {
        let scratch = Scratch::new("cli-ics");
        let http = FixtureHttp::new().on(
            "GET",
            "https://example.com/team.ics",
            200,
            include_str!("../tests/fixtures/feed.ics"),
        );
        let (registry, _) = registry(&scratch, http);
        let mut io = FakeIo::default();
        let command = parse(&words(
            "connect webcal --url webcal://example.com/team.ics --label Team",
        ))
        .unwrap();
        assert_eq!(
            execute(&registry, command, &mut io).await.unwrap(),
            "Connected ics-1 (Team)."
        );
        let listed = execute(&registry, Command::List, &mut io).await.unwrap();
        assert_eq!(listed, "ics-1  ics  Team  https://example.com/team.ics");
        assert_eq!(
            execute(
                &registry,
                Command::Disconnect { id: "ics-1".into() },
                &mut io
            )
            .await
            .unwrap(),
            "Disconnected ics-1."
        );
        assert_eq!(
            execute(&registry, Command::List, &mut io).await.unwrap(),
            "No calendars are connected."
        );
        assert!(execute(
            &registry,
            Command::Disconnect { id: "ics-1".into() },
            &mut io
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn a_caldav_connection_is_checked_before_it_is_kept() {
        let scratch = Scratch::new("cli-caldav");
        let http = FixtureHttp::new()
            .once(
                "PROPFIND",
                "https://caldav.example.com/",
                207,
                include_str!("../tests/fixtures/caldav_principal.xml"),
            )
            .once(
                "PROPFIND",
                "https://caldav.example.com/123/principal/",
                207,
                include_str!("../tests/fixtures/caldav_home.xml"),
            )
            .once(
                "PROPFIND",
                "https://caldav.example.com/123/calendars/",
                207,
                include_str!("../tests/fixtures/caldav_calendars.xml"),
            );
        let (registry, secrets) = registry(&scratch, http);
        let mut io = FakeIo {
            password: Some("app-pw".into()),
            ..FakeIo::default()
        };
        let command = parse(&words(
            "connect nextcloud --url https://caldav.example.com/ --user me",
        ))
        .unwrap();
        execute(&registry, command, &mut io).await.unwrap();
        let kept = registry.get("caldav-1").unwrap().unwrap();
        assert_eq!(kept.username.as_deref(), Some("me"));
        assert_eq!(
            secrets
                .load(&secret_account("caldav-1"))
                .unwrap()
                .as_deref(),
            Some(&b"app-pw"[..])
        );
        assert_eq!(io.said, vec!["Found 1 calendar(s)."]);

        let mut no_url = FakeIo {
            password: Some("pw".into()),
            ..FakeIo::default()
        };
        let command = parse(&words("connect nextcloud --user me")).unwrap();
        assert!(matches!(
            execute(&registry, command, &mut no_url).await,
            Err(CalendarError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn a_refused_caldav_sign_in_keeps_nothing() {
        let scratch = Scratch::new("cli-caldav-refused");
        let (registry, secrets) = registry(
            &scratch,
            FixtureHttp::new().on("PROPFIND", caldav::ICLOUD_URL, 401, ""),
        );
        let mut io = FakeIo {
            password: Some("wrong".into()),
            ..FakeIo::default()
        };
        let command = parse(&words("connect icloud --user me@icloud.com")).unwrap();
        assert!(matches!(
            execute(&registry, command, &mut io).await,
            Err(CalendarError::Auth(_))
        ));
        assert!(registry.connections().unwrap().is_empty());
        assert_eq!(secrets.load(&secret_account("caldav-1")).unwrap(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn microsoft_connects_with_the_device_code() {
        let scratch = Scratch::new("cli-ms");
        let http = FixtureHttp::new()
            .on(
                "POST",
                oauth::MS_DEVICE_URL,
                200,
                include_str!("../tests/fixtures/ms_device.json"),
            )
            .on(
                "POST",
                oauth::MS_TOKEN_URL,
                200,
                r#"{"access_token":"eyJ.ms","refresh_token":"M.r","expires_in":3600}"#,
            );
        let (registry, secrets) = registry(&scratch, http);
        let mut io = FakeIo::default();
        let missing = execute(
            &registry,
            parse(&words("connect outlook")).unwrap(),
            &mut io,
        )
        .await;
        assert!(
            matches!(missing, Err(CalendarError::Unavailable(_))),
            "no client id, no sign-in"
        );

        io.env
            .insert(oauth::MS_CLIENT_ID_ENV.into(), "ms-cid".into());
        execute(
            &registry,
            parse(&words("connect outlook")).unwrap(),
            &mut io,
        )
        .await
        .unwrap();
        assert!(io.said[0].contains("ABCD-EFGH"), "{:?}", io.said);
        let stored: OAuthSecret = serde_json::from_slice(
            &secrets
                .load(&secret_account("microsoft-1"))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(stored.client_id, "ms-cid");
        assert_eq!(stored.tokens.refresh_token.as_deref(), Some("M.r"));
        let file = std::fs::read_to_string(scratch.file()).unwrap();
        assert!(
            !file.contains("eyJ.ms") && !file.contains("M.r"),
            "no token in the registry file"
        );
    }
}
