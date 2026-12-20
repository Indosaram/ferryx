//! Parses one `ferryx browser repl` input line into a typed [`Command`]. Malformed lines are
//! refused here with a usage message; nothing reaches the app until a line parses.

use crate::ipc::browser_cli::BrowserReadFormat;

/// How much of an element observe `observe` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObserveMode {
    /// Enabled elements, one line each.
    Interactive,
    /// Only `ref:role` pairs on one line.
    Compact,
    /// Every element, disabled and checked state included, plus frame boundaries.
    Full,
}

/// What `wait` waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitKind {
    /// The page URL contains the pattern.
    Url,
    /// An element matches the CSS selector.
    Selector,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    Help,
    Status,
    Quit,
    Tabs,
    Lease { tab_id: String },
    Release,
    Navigate { url: String },
    Observe { mode: ObserveMode },
    Refs { filter: Option<String> },
    Click { reference: String },
    Type { reference: String, text: String },
    Eval { script: String },
    Read { format: BrowserReadFormat },
    Screenshot,
    Wait { kind: WaitKind, pattern: String },
}

pub(crate) const HELP: &str = "\
commands (every tab command acts only on the tab you leased, never on the focused tab):
  tabs                                list the tabs this controller may see
  lease <tab-id>                      take this tab's agent lease; later commands act on it
  release                             give the lease back (quit and end of input also do)
  status                              show the leased tab
  navigate <url>                      load a URL in the leased tab
  observe [interactive|compact|full]  list the leased tab's elements and their refs
  refs [filter]                       list refs from the last observe, filtered by text
  click <ref>                         click an observed element
  type <ref> <text>                   type text (the rest of the line) into an element
  eval <js>                           run JavaScript (the rest of the line) in the page
  read [--format text|markdown]       extract the page content
  screenshot                          save a screenshot and print its path
  wait url|selector <pattern>         wait until the URL contains it or an element matches it
  help | quit";

fn usage(form: &str) -> String {
    format!("usage: {form}")
}

/// The one argument a command takes: present and without spaces.
fn single(rest: &str, form: &str) -> Result<String, String> {
    if rest.is_empty() || rest.contains(char::is_whitespace) {
        return Err(usage(form));
    }
    Ok(rest.to_string())
}

fn bare(rest: &str, command: Command, form: &str) -> Result<Command, String> {
    if rest.is_empty() {
        Ok(command)
    } else {
        Err(usage(form))
    }
}

/// `Ok(None)` for a blank line or a `#` comment.
pub(crate) fn parse(line: &str) -> Result<Option<Command>, String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let (word, rest) = line
        .split_once(char::is_whitespace)
        .map_or((line, ""), |(word, rest)| (word, rest.trim()));
    let command = match word {
        "help" | "?" => bare(rest, Command::Help, "help")?,
        "status" => bare(rest, Command::Status, "status")?,
        "quit" | "exit" => bare(rest, Command::Quit, "quit")?,
        "tabs" => bare(rest, Command::Tabs, "tabs")?,
        "screenshot" => bare(rest, Command::Screenshot, "screenshot")?,
        "release" => bare(rest, Command::Release, "release")?,
        "lease" => Command::Lease {
            tab_id: single(rest, "lease <tab-id>")?,
        },
        "navigate" | "goto" => Command::Navigate {
            url: single(rest, "navigate <url>")?,
        },
        "observe" => Command::Observe {
            mode: match rest {
                "" | "interactive" => ObserveMode::Interactive,
                "compact" => ObserveMode::Compact,
                "full" => ObserveMode::Full,
                _ => return Err(usage("observe [interactive|compact|full]")),
            },
        },
        "refs" => Command::Refs {
            filter: (!rest.is_empty()).then(|| rest.to_string()),
        },
        "click" => Command::Click {
            reference: single(rest, "click <ref>")?,
        },
        "type" => {
            let (reference, text) = rest
                .split_once(char::is_whitespace)
                .ok_or_else(|| usage("type <ref> <text>"))?;
            Command::Type {
                reference: reference.to_string(),
                text: text.trim_start().to_string(),
            }
        }
        "eval" if !rest.is_empty() => Command::Eval {
            script: rest.to_string(),
        },
        "eval" => return Err(usage("eval <js>")),
        "read" => Command::Read {
            format: match rest.split_whitespace().collect::<Vec<_>>().as_slice() {
                [] | ["--format", "text"] => BrowserReadFormat::Text,
                ["--format", "markdown"] => BrowserReadFormat::Markdown,
                _ => return Err(usage("read [--format text|markdown]")),
            },
        },
        "wait" => {
            let (kind, pattern) = rest
                .split_once(char::is_whitespace)
                .ok_or_else(|| usage("wait url|selector <pattern>"))?;
            let kind = match kind {
                "url" => WaitKind::Url,
                "selector" => WaitKind::Selector,
                _ => return Err(usage("wait url|selector <pattern>")),
            };
            Command::Wait {
                kind,
                pattern: pattern.trim_start().to_string(),
            }
        }
        other => return Err(format!("unknown command `{other}`; type `help`")),
    };
    Ok(Some(command))
}
