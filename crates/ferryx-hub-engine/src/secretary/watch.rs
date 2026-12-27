//! Watch evaluation. Every probe is a plain read (a `gh` query, an HTTP GET, a file stat, a
//! program run without a shell, the inbox table, the calendar) driven by the daemon timer; no
//! model is involved until a watch fires, and firing is a deterministic message.
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::tools::{PrUntil, WatchCondition};

/// How long one probe may take before it counts as an error.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// Most bytes of a URL body a watch reads.
pub const MAX_BODY: usize = 256 * 1024;
/// Consecutive probe errors after which a watch fails and the owner is told.
pub const MAX_ERRORS: i64 = 5;

/// The CI state of a pull request's checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiState {
    None,
    Pending,
    Passed,
    Failed,
    /// The token may read the pull request but not its checks.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSnapshot {
    /// `OPEN`, `MERGED` or `CLOSED`, as `gh` reports it.
    pub state: String,
    pub ci: CiState,
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub len: u64,
    pub modified_ms: i64,
}

/// The reads a watch makes. Production is [`SystemProbe`]; tests script one.
#[async_trait]
pub trait Probe: Send + Sync {
    async fn pull_request(&self, repo: &str, number: u64) -> Result<PrSnapshot, String>;
    /// Status and (at most [`MAX_BODY`] bytes of) the body of a GET.
    async fn url(&self, url: &str) -> Result<(u16, String), String>;
    /// `None` when the file does not exist.
    async fn file(&self, path: &Path) -> Result<Option<FileStamp>, String>;
    /// The exit code of `argv` run without a shell; a signal-killed run is an error.
    async fn command(&self, argv: &[String], cwd: Option<&str>) -> Result<i32, String>;
    /// Open pull requests that ask the owner for a review (`title (repo#n)` lines).
    async fn review_requests(&self) -> Result<Vec<String>, String>;
}

/// The production probe: `gh` with the owner's sign-in, reqwest through the calendar crate's
/// HTTP client, tokio's file and process APIs (never blocking a runtime thread).
pub struct SystemProbe {
    http: std::sync::Arc<dyn ferryx_calendar::HttpClient>,
}

impl Default for SystemProbe {
    fn default() -> Self {
        Self {
            http: std::sync::Arc::new(ferryx_calendar::ReqwestHttp::new()),
        }
    }
}

impl SystemProbe {
    pub fn with_http(http: std::sync::Arc<dyn ferryx_calendar::HttpClient>) -> Self {
        Self { http }
    }
}

async fn run(argv: &[String], cwd: Option<&str>) -> Result<std::process::Output, String> {
    let (program, args) = argv.split_first().ok_or("empty command")?;
    let mut command = tokio::process::Command::new(program);
    crate::child_env::bot_env(command.as_std_mut());
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    match tokio::time::timeout(PROBE_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(format!("{program}: {error}")),
        Err(_) => Err(format!(
            "{program} did not finish within {}s",
            PROBE_TIMEOUT.as_secs()
        )),
    }
}

/// The CI state of a `statusCheckRollup` array.
pub fn ci_of(rollup: &serde_json::Value) -> CiState {
    let Some(checks) = rollup.as_array().filter(|checks| !checks.is_empty()) else {
        return CiState::None;
    };
    let mut pending = false;
    for check in checks {
        let word = |key: &str| {
            check
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase()
        };
        // A check run has status + conclusion; a commit status context has state.
        let conclusion = word("conclusion");
        let state = word("state");
        let status = word("status");
        let verdict = if !conclusion.is_empty() {
            conclusion
        } else {
            state.clone()
        };
        match verdict.as_str() {
            "FAILURE" | "ERROR" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED"
            | "STARTUP_FAILURE" => return CiState::Failed,
            "SUCCESS" | "NEUTRAL" | "SKIPPED" => {}
            _ => pending = true,
        }
        if !status.is_empty() && status != "COMPLETED" {
            pending = true;
        }
    }
    if pending {
        CiState::Pending
    } else {
        CiState::Passed
    }
}

/// Reads one pull request through `gh` (the program and any leading arguments). `gh` fails the
/// whole read when the token may not see the checks, so that refusal is read once more without
/// them.
async fn read_pull_request(gh: &[&str], repo: &str, number: u64) -> Result<PrSnapshot, String> {
    let number = number.to_string();
    let view = |fields: &str| -> Vec<String> {
        gh.iter()
            .copied()
            .chain(["pr", "view", &number, "--repo", repo, "--json", fields])
            .map(str::to_owned)
            .collect()
    };
    let mut output = run(&view("state,title,statusCheckRollup"), None).await?;
    let checks_refused = !output.status.success()
        && String::from_utf8_lossy(&output.stderr)
            .to_ascii_lowercase()
            .contains("resource not accessible");
    if checks_refused {
        output = run(&view("state,title"), None).await?;
    }
    if !output.status.success() {
        return Err(format!(
            "gh pr view failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("gh pr view printed no JSON: {error}"))?;
    Ok(PrSnapshot {
        state: value["state"].as_str().unwrap_or("").to_owned(),
        ci: if checks_refused {
            CiState::Unreadable
        } else {
            ci_of(&value["statusCheckRollup"])
        },
        title: value["title"].as_str().unwrap_or("").to_owned(),
    })
}

#[async_trait]
impl Probe for SystemProbe {
    async fn pull_request(&self, repo: &str, number: u64) -> Result<PrSnapshot, String> {
        read_pull_request(&["gh"], repo, number).await
    }

    async fn url(&self, url: &str) -> Result<(u16, String), String> {
        let response = self
            .http
            .send(ferryx_calendar::HttpRequest {
                method: "GET".into(),
                url: url.to_owned(),
                headers: vec![("User-Agent".into(), "ferryx-hub-watch".into())],
                body: None,
            })
            .await
            .map_err(|error| error.to_string())?;
        let mut body = response.body;
        body.truncate(MAX_BODY);
        Ok((response.status, String::from_utf8_lossy(&body).into_owned()))
    }

    async fn file(&self, path: &Path) -> Result<Option<FileStamp>, String> {
        match tokio::fs::metadata(path).await {
            Ok(meta) => {
                let modified_ms = meta
                    .modified()
                    .ok()
                    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |since| {
                        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
                    });
                Ok(Some(FileStamp {
                    len: meta.len(),
                    modified_ms,
                }))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn command(&self, argv: &[String], cwd: Option<&str>) -> Result<i32, String> {
        let output = run(argv, cwd).await?;
        output
            .status
            .code()
            .ok_or_else(|| "the command was ended by a signal".to_owned())
    }

    async fn review_requests(&self) -> Result<Vec<String>, String> {
        let argv: Vec<String> = [
            "gh",
            "search",
            "prs",
            "--review-requested=@me",
            "--state=open",
            "--json",
            "title,number,repository",
            "--limit",
            "20",
        ]
        .iter()
        .map(|word| (*word).to_owned())
        .collect();
        let output = run(&argv, None).await?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
        Ok(value
            .as_array()
            .map(|prs| {
                prs.iter()
                    .map(|pr| {
                        format!(
                            "{} ({}#{})",
                            pr["title"].as_str().unwrap_or(""),
                            pr["repository"]["nameWithOwner"].as_str().unwrap_or("?"),
                            pr["number"].as_u64().unwrap_or(0)
                        )
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}

/// What one look at a watch found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The condition holds: tell the owner `message`. `new_state` is kept for a repeating watch.
    Fire {
        message: String,
        new_state: Option<String>,
    },
    /// Not yet; keep `new_state` (a file baseline, the events already announced).
    Wait { new_state: Option<String> },
    /// The probe failed; counted toward [`MAX_ERRORS`].
    Error(String),
}

/// What a calendar watch keeps: the events it announced, by id and start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Announced(Vec<(String, DateTime<Utc>)>);

/// Looks once at `condition`. `state` is what the previous look kept; `created_at` bounds the
/// mail watch to mail that arrived after the owner asked.
pub async fn evaluate(
    condition: &WatchCondition,
    state: Option<&str>,
    created_at: DateTime<Utc>,
    now: DateTime<Utc>,
    probe: &dyn Probe,
    pool: &SqlitePool,
    calendar: Option<&ferryx_calendar::Registry>,
) -> Verdict {
    let say = |ko: &str, en: &str| crate::locale::text(ko, en);
    match condition {
        WatchCondition::Pr {
            repo,
            number,
            until,
        } => match probe.pull_request(repo, *number).await {
            Err(error) => Verdict::Error(error),
            // A watch on the checks could only wait forever.
            Ok(pr)
                if pr.ci == CiState::Unreadable
                    && !matches!(until, PrUntil::Merged | PrUntil::Closed) =>
            {
                Verdict::Error("the GitHub token cannot read the pull request's checks".into())
            }
            Ok(pr) => {
                let merged = pr.state.eq_ignore_ascii_case("MERGED");
                let closed = merged || pr.state.eq_ignore_ascii_case("CLOSED");
                let hit = match until {
                    PrUntil::Merged => merged.then(|| say("머지됐어요", "was merged")),
                    PrUntil::Closed => closed.then(|| {
                        if merged {
                            say("머지됐어요", "was merged")
                        } else {
                            say("닫혔어요", "was closed")
                        }
                    }),
                    PrUntil::CiPassed => {
                        (pr.ci == CiState::Passed).then(|| say("CI가 통과했어요", "passed CI"))
                    }
                    PrUntil::CiFailed => {
                        (pr.ci == CiState::Failed).then(|| say("CI가 실패했어요", "failed CI"))
                    }
                    PrUntil::CiFinished => match pr.ci {
                        CiState::Passed => Some(say("CI가 통과했어요", "passed CI")),
                        CiState::Failed => Some(say("CI가 실패했어요", "failed CI")),
                        _ => None,
                    },
                };
                match hit {
                    Some(what) => Verdict::Fire {
                        message: format!("{repo}#{number} {} {what}", pr.title.trim()),
                        new_state: None,
                    },
                    None => Verdict::Wait { new_state: None },
                }
            }
        },
        WatchCondition::Url {
            url,
            status,
            body_contains,
        } => match probe.url(url).await {
            Err(error) => Verdict::Error(error),
            Ok((code, body)) => {
                let status_ok = status.is_none_or(|wanted| wanted == code);
                let body_ok = body_contains
                    .as_deref()
                    .is_none_or(|needle| body.contains(needle));
                if status_ok && body_ok {
                    Verdict::Fire {
                        message: format!(
                            "{url} {} (HTTP {code})",
                            say("조건을 만족했어요", "matched")
                        ),
                        new_state: None,
                    }
                } else {
                    Verdict::Wait { new_state: None }
                }
            }
        },
        WatchCondition::File { path } => match probe.file(Path::new(path)).await {
            Err(error) => Verdict::Error(error),
            Ok(stamp) => {
                let observed = serde_json::to_string(&stamp).unwrap_or_default();
                match state {
                    // The first look is the baseline.
                    None => Verdict::Wait {
                        new_state: Some(observed),
                    },
                    Some(previous) if previous == observed => Verdict::Wait {
                        new_state: Some(observed),
                    },
                    Some(_) => Verdict::Fire {
                        message: match stamp {
                            None => format!("{path} {}", say("파일이 사라졌어요", "was removed")),
                            Some(_) => format!("{path} {}", say("파일이 바뀌었어요", "changed")),
                        },
                        new_state: Some(observed),
                    },
                }
            }
        },
        WatchCondition::Command {
            argv,
            exit_code,
            cwd,
        } => match probe.command(argv, cwd.as_deref()).await {
            Err(error) => Verdict::Error(error),
            Ok(code) if code == *exit_code => Verdict::Fire {
                message: format!(
                    "`{}` {} {code}",
                    argv.join(" "),
                    say("종료 코드", "exited with")
                ),
                new_state: None,
            },
            Ok(_) => Verdict::Wait { new_state: None },
        },
        WatchCondition::Mail { from } => {
            let needle = format!("%{}%", from.to_lowercase());
            type Row = (Option<String>, Option<String>);
            let rows: Result<Vec<Row>, sqlx::Error> = sqlx::query_as(
                "SELECT author, title FROM inbox_items
                  WHERE source = 'mail' AND collected_at > ? AND LOWER(COALESCE(author,'')) LIKE ?
                  ORDER BY received_at LIMIT 5",
            )
            .bind(created_at.to_rfc3339())
            .bind(&needle)
            .fetch_all(pool)
            .await;
            match rows {
                Err(error) => Verdict::Error(error.to_string()),
                Ok(rows) if rows.is_empty() => Verdict::Wait { new_state: None },
                Ok(rows) => {
                    let lines: Vec<String> = rows
                        .into_iter()
                        .map(|(author, title)| {
                            format!(
                                "{} — {}",
                                author.unwrap_or_default(),
                                title.unwrap_or_default()
                            )
                        })
                        .collect();
                    Verdict::Fire {
                        message: format!(
                            "{}: {}",
                            say("메일이 왔어요", "mail arrived"),
                            lines.join("; ")
                        ),
                        new_state: None,
                    }
                }
            }
        }
        WatchCondition::Calendar {
            within_minutes,
            title_contains,
        } => {
            let Some(calendar) = calendar else {
                return Verdict::Error("no calendar is connected".into());
            };
            let window = ferryx_calendar::TimeWindow {
                start: now,
                end: now + TimeDelta::minutes(i64::from(*within_minutes)),
            };
            let read = calendar.events_in(&window).await;
            if read.events.is_empty() && !read.failures.is_empty() {
                return Verdict::Error(
                    read.failures
                        .iter()
                        .map(|(connection_id, error)| format!("{connection_id}: {error}"))
                        .collect::<Vec<_>>()
                        .join("; "),
                );
            }
            let mut announced: Announced = state
                .and_then(|state| serde_json::from_str(state).ok())
                .unwrap_or_default();
            // Forget events that already started: the list stays small.
            announced.0.retain(|(_, start)| *start > now);
            let filter = title_contains.as_deref().map(str::to_lowercase);
            let fresh: Vec<&ferryx_calendar::CalendarEvent> = read
                .events
                .iter()
                .filter(|event| !event.all_day && event.start > now && event.start <= window.end)
                .filter(|event| {
                    filter
                        .as_deref()
                        .is_none_or(|needle| event.title.to_lowercase().contains(needle))
                })
                .filter(|event| !announced.0.iter().any(|(id, _)| *id == event.event_id))
                .collect();
            for event in &fresh {
                announced.0.push((event.event_id.clone(), event.start));
            }
            let new_state = serde_json::to_string(&announced).ok();
            if fresh.is_empty() {
                return Verdict::Wait { new_state };
            }
            let tz = super::owner_timezone();
            let lines: Vec<String> = fresh
                .iter()
                .map(|event| {
                    let minutes = (event.start - now).num_minutes().max(0);
                    let when = event.start.with_timezone(&tz).format("%H:%M");
                    crate::locale::text(
                        &format!("{when} {} ({minutes}분 후)", event.title),
                        &format!("{when} {} (in {minutes} min)", event.title),
                    )
                })
                .collect();
            Verdict::Fire {
                message: lines.join("\n"),
                new_state,
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A scripted probe: each read answers from its field.
    #[derive(Default)]
    pub struct FakeProbe {
        pub pr: Mutex<Option<Result<PrSnapshot, String>>>,
        pub url: Mutex<Option<Result<(u16, String), String>>>,
        pub file: Mutex<Option<Result<Option<FileStamp>, String>>>,
        pub command: Mutex<Option<Result<i32, String>>>,
        pub reviews: Mutex<Vec<String>>,
        pub calls: Mutex<Vec<String>>,
    }

    fn take<T: Clone>(slot: &Mutex<Option<Result<T, String>>>) -> Result<T, String> {
        slot.lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| Err("not scripted".into()))
    }

    #[async_trait]
    impl Probe for FakeProbe {
        async fn pull_request(&self, repo: &str, number: u64) -> Result<PrSnapshot, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("pr {repo}#{number}"));
            take(&self.pr)
        }
        async fn url(&self, url: &str) -> Result<(u16, String), String> {
            self.calls.lock().unwrap().push(format!("url {url}"));
            take(&self.url)
        }
        async fn file(&self, path: &Path) -> Result<Option<FileStamp>, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("file {}", path.display()));
            take(&self.file)
        }
        async fn command(&self, argv: &[String], _cwd: Option<&str>) -> Result<i32, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("command {}", argv.join(" ")));
            take(&self.command)
        }
        async fn review_requests(&self) -> Result<Vec<String>, String> {
            Ok(self.reviews.lock().unwrap().clone())
        }
    }

    #[cfg(test)]
    mod cases {
        use super::super::*;
        use super::*;

        fn now() -> DateTime<Utc> {
            crate::secretary::tools::unstamp("2026-12-10T00:00:00Z").unwrap()
        }

        async fn look(
            condition: &WatchCondition,
            state: Option<&str>,
            probe: &FakeProbe,
        ) -> Verdict {
            let pool = crate::storage::memory().await.unwrap();
            evaluate(condition, state, now(), now(), probe, &pool, None).await
        }

        fn pr(state: &str, ci: CiState) -> Option<Result<PrSnapshot, String>> {
            Some(Ok(PrSnapshot {
                state: state.into(),
                ci,
                title: "Fix it".into(),
            }))
        }

        #[test]
        fn ci_rollups_are_read_as_one_state() {
            use serde_json::json;
            assert_eq!(ci_of(&json!([])), CiState::None);
            assert_eq!(
                ci_of(
                    &json!([{"status": "COMPLETED", "conclusion": "SUCCESS"}, {"state": "SUCCESS"}])
                ),
                CiState::Passed
            );
            assert_eq!(
                ci_of(&json!([{"status": "IN_PROGRESS", "conclusion": ""}])),
                CiState::Pending
            );
            assert_eq!(
                ci_of(
                    &json!([{"status": "COMPLETED", "conclusion": "FAILURE"}, {"status": "QUEUED"}])
                ),
                CiState::Failed
            );
            assert_eq!(ci_of(&json!([{"state": "PENDING"}])), CiState::Pending);
        }

        #[tokio::test]
        async fn a_pr_watch_fires_on_its_state() {
            let probe = FakeProbe::default();
            let merged = WatchCondition::Pr {
                repo: "a/b".into(),
                number: 7,
                until: PrUntil::Merged,
            };
            *probe.pr.lock().unwrap() = pr("OPEN", CiState::Passed);
            assert_eq!(
                look(&merged, None, &probe).await,
                Verdict::Wait { new_state: None }
            );
            *probe.pr.lock().unwrap() = pr("MERGED", CiState::Passed);
            assert!(matches!(
                look(&merged, None, &probe).await,
                Verdict::Fire { .. }
            ));
            let finished = WatchCondition::Pr {
                repo: "a/b".into(),
                number: 7,
                until: PrUntil::CiFinished,
            };
            *probe.pr.lock().unwrap() = pr("OPEN", CiState::Pending);
            assert!(matches!(
                look(&finished, None, &probe).await,
                Verdict::Wait { .. }
            ));
            *probe.pr.lock().unwrap() = pr("OPEN", CiState::Failed);
            assert!(matches!(
                look(&finished, None, &probe).await,
                Verdict::Fire { .. }
            ));
            *probe.pr.lock().unwrap() = Some(Err("gh: not logged in".into()));
            assert_eq!(
                look(&finished, None, &probe).await,
                Verdict::Error("gh: not logged in".into())
            );
        }

        /// A token without the checks permission still sees the merge; a watch on the checks
        /// themselves reports that it cannot read them.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_token_that_cannot_read_checks_still_sees_the_merge() {
            let gh = r#"case "$*" in *statusCheckRollup*)
            echo 'GraphQL: Resource not accessible by personal access token' >&2; exit 1;;
        esac
        echo '{"state":"MERGED","title":"Fix it"}'"#;
            let seen = read_pull_request(&["sh", "-c", gh, "gh"], "a/b", 7).await;
            assert_eq!(
                seen,
                Ok(PrSnapshot {
                    state: "MERGED".into(),
                    ci: CiState::Unreadable,
                    title: "Fix it".into(),
                })
            );
            let probe = FakeProbe::default();
            *probe.pr.lock().unwrap() = Some(seen);
            let watch = |until| WatchCondition::Pr {
                repo: "a/b".into(),
                number: 7,
                until,
            };
            assert!(matches!(
                look(&watch(PrUntil::Merged), None, &probe).await,
                Verdict::Fire { .. }
            ));
            assert!(matches!(
                look(&watch(PrUntil::CiFinished), None, &probe).await,
                Verdict::Error(_)
            ));
        }

        #[tokio::test]
        async fn a_url_watch_needs_every_given_condition() {
            let probe = FakeProbe::default();
            let both = WatchCondition::Url {
                url: "https://example.com/".into(),
                status: Some(200),
                body_contains: Some("ready".into()),
            };
            *probe.url.lock().unwrap() = Some(Ok((200, "starting".into())));
            assert!(matches!(
                look(&both, None, &probe).await,
                Verdict::Wait { .. }
            ));
            *probe.url.lock().unwrap() = Some(Ok((503, "ready".into())));
            assert!(matches!(
                look(&both, None, &probe).await,
                Verdict::Wait { .. }
            ));
            *probe.url.lock().unwrap() = Some(Ok((200, "all ready".into())));
            assert!(matches!(
                look(&both, None, &probe).await,
                Verdict::Fire { .. }
            ));
        }

        #[tokio::test]
        async fn a_file_watch_takes_a_baseline_then_fires_on_change() {
            let probe = FakeProbe::default();
            let file = WatchCondition::File {
                path: "/tmp/report.csv".into(),
            };
            let first = FileStamp {
                len: 10,
                modified_ms: 1,
            };
            *probe.file.lock().unwrap() = Some(Ok(Some(first)));
            let Verdict::Wait {
                new_state: Some(baseline),
            } = look(&file, None, &probe).await
            else {
                panic!("the first look is a baseline");
            };
            assert!(matches!(
                look(&file, Some(&baseline), &probe).await,
                Verdict::Wait { .. }
            ));
            *probe.file.lock().unwrap() = Some(Ok(Some(FileStamp {
                len: 12,
                modified_ms: 2,
            })));
            assert!(matches!(
                look(&file, Some(&baseline), &probe).await,
                Verdict::Fire { .. }
            ));
            *probe.file.lock().unwrap() = Some(Ok(None));
            let Verdict::Fire { message, .. } = look(&file, Some(&baseline), &probe).await else {
                panic!("a removed file fires");
            };
            assert!(message.contains("/tmp/report.csv"));
        }

        #[tokio::test]
        async fn a_command_watch_fires_on_its_exit_code() {
            let probe = FakeProbe::default();
            let command = WatchCondition::Command {
                argv: vec!["test".into(), "-f".into(), "/tmp/done".into()],
                exit_code: 0,
                cwd: None,
            };
            *probe.command.lock().unwrap() = Some(Ok(1));
            assert!(matches!(
                look(&command, None, &probe).await,
                Verdict::Wait { .. }
            ));
            *probe.command.lock().unwrap() = Some(Ok(0));
            assert!(matches!(
                look(&command, None, &probe).await,
                Verdict::Fire { .. }
            ));
            assert_eq!(
                probe.calls.lock().unwrap().last().unwrap(),
                "command test -f /tmp/done"
            );
        }

        #[tokio::test]
        async fn a_mail_watch_fires_only_for_mail_after_it_was_set() {
            let pool = crate::storage::memory().await.unwrap();
            let probe = FakeProbe::default();
            let insert = |id: &'static str, author: &'static str, collected: &'static str| {
                let pool = pool.clone();
                async move {
                    sqlx::query(
                        "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet,
                            received_at, raw_hash, collected_at)
                     VALUES(?, 'mail', ?, ?, 'Quarterly numbers', 's', ?, 'h', ?)",
                    )
                    .bind(id)
                    .bind(id)
                    .bind(author)
                    .bind(collected)
                    .bind(collected)
                    .execute(&pool)
                    .await
                    .unwrap();
                }
            };
            insert(
                "old",
                "Boss <boss@example.com>",
                "2026-12-09T00:00:00+00:00",
            )
            .await;
            let mail = WatchCondition::Mail {
                from: "BOSS@example.com".into(),
            };
            let verdict = evaluate(&mail, None, now(), now(), &probe, &pool, None).await;
            assert_eq!(verdict, Verdict::Wait { new_state: None });
            insert(
                "new",
                "Boss <boss@example.com>",
                "2026-12-10T01:00:00+00:00",
            )
            .await;
            let verdict = evaluate(&mail, None, now(), now(), &probe, &pool, None).await;
            let Verdict::Fire { message, .. } = verdict else {
                panic!("new mail from the sender fires");
            };
            assert!(message.contains("Quarterly numbers"), "{message}");
        }

        #[tokio::test]
        async fn a_calendar_watch_without_a_calendar_is_an_error() {
            let probe = FakeProbe::default();
            let calendar = WatchCondition::Calendar {
                within_minutes: 15,
                title_contains: None,
            };
            assert!(matches!(
                look(&calendar, None, &probe).await,
                Verdict::Error(_)
            ));
        }

        #[tokio::test]
        async fn a_calendar_watch_announces_each_upcoming_event_once() {
            let pool = crate::storage::memory().await.unwrap();
            let probe = FakeProbe::default();
            let registry = crate::secretary::tests_support::ics_registry(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:standup\r\nSUMMARY:Standup\r\nDTSTART:20261210T001000Z\r\nDTEND:20261210T003000Z\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:lunch\r\nSUMMARY:Lunch\r\nDTSTART:20261210T030000Z\r\nDTEND:20261210T040000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        );
            let calendar = WatchCondition::Calendar {
                within_minutes: 15,
                title_contains: None,
            };
            let verdict = evaluate(
                &calendar,
                None,
                now(),
                now(),
                &probe,
                &pool,
                Some(&registry.0),
            )
            .await;
            let Verdict::Fire { message, new_state } = verdict else {
                panic!("the standup starts within 15 minutes");
            };
            assert!(
                message.contains("Standup") && !message.contains("Lunch"),
                "{message}"
            );
            let again = evaluate(
                &calendar,
                new_state.as_deref(),
                now(),
                now(),
                &probe,
                &pool,
                Some(&registry.0),
            )
            .await;
            assert!(matches!(again, Verdict::Wait { .. }), "{again:?}");
        }
    }
}
