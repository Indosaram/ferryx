//! The little of IMAP a watcher needs: log in, EXAMINE the inbox, and wait with IDLE. Nothing
//! here fetches a header or a body.

use std::time::Duration;

use ferryx_mail_seal::Credentials;

use crate::line::Lines;
use crate::net::{dial, CheckError, Login, Net, Security};
use crate::policy::Position;

/// What one reply may hold before the server is given up on.
const MAX_REPLY_LINES: usize = 1000;
const MAX_REPLY_BYTES: usize = 256 * 1024;

pub struct Imap {
    lines: Lines,
    tag: u32,
    idle: bool,
}

enum Status {
    Ok,
    No(String),
}

/// Response codes and wording with which a server declines for a reason other than the password.
fn is_temporary(reply: &str) -> bool {
    let upper = reply.to_ascii_uppercase();
    if upper.contains("[AUTHENTICATIONFAILED]") {
        return false;
    }
    if [
        "[UNAVAILABLE]",
        "[LIMIT]",
        "[INUSE]",
        "[CONTACTADMIN]",
        "[SERVERBUG]",
    ]
    .iter()
    .any(|code| upper.contains(code))
    {
        return true;
    }
    // Wording alone does not excuse a reply that speaks of a failed password.
    (upper.contains("TOO MANY") || upper.contains("TRY AGAIN"))
        && !upper.contains("FAIL")
        && !upper.contains("PASSWORD")
}

impl Imap {
    pub async fn connect(
        net: &dyn Net,
        credentials: &Credentials,
        security: Security,
        login: &mut Login,
    ) -> Result<Self, CheckError> {
        let stream = dial(net, &credentials.host, credentials.port).await?;
        let stream = match security {
            Security::Tls => net.tls(stream, &credentials.host).await?,
            Security::StartTls => stream,
        };
        let mut session = Self {
            lines: Lines::new(stream),
            tag: 0,
            idle: false,
        };
        let greeting = session.lines.line().await?;
        if !greeting.to_ascii_uppercase().starts_with("* OK") {
            return Err(CheckError::Refused);
        }
        if security == Security::StartTls {
            let (status, _) = session.command("STARTTLS").await?;
            if !matches!(status, Status::Ok) {
                return Err(CheckError::Refused);
            }
            let plain = session.lines.into_stream()?;
            session.lines = Lines::new(net.tls(plain, &credentials.host).await?);
        }
        session.login(credentials, login).await?;
        let (status, lines) = session.command("CAPABILITY").await?;
        session.idle = matches!(status, Status::Ok)
            && lines.iter().any(|line| {
                line.to_ascii_uppercase().starts_with("* CAPABILITY")
                    && line
                        .split_ascii_whitespace()
                        .any(|word| word.eq_ignore_ascii_case("IDLE"))
            });
        Ok(session)
    }

    pub fn can_idle(&self) -> bool {
        self.idle
    }

    fn next_tag(&mut self) -> String {
        self.tag += 1;
        format!("a{}", self.tag)
    }

    /// Reads up to the tagged completion of `tag`; returns it with the untagged lines.
    async fn completion(&mut self, tag: &str) -> Result<(Status, Vec<String>), CheckError> {
        let mut untagged = Vec::new();
        let mut bytes = 0;
        loop {
            let line = self.lines.line().await?;
            if let Some(rest) = line.strip_prefix(tag).and_then(|r| r.strip_prefix(' ')) {
                let upper = rest.to_ascii_uppercase();
                return if upper.starts_with("OK") {
                    Ok((Status::Ok, untagged))
                } else if upper.starts_with("NO") {
                    Ok((Status::No(rest.to_string()), untagged))
                } else {
                    Err(CheckError::Refused)
                };
            }
            bytes += line.len();
            if line.to_ascii_uppercase().starts_with("* BYE")
                || untagged.len() >= MAX_REPLY_LINES
                || bytes > MAX_REPLY_BYTES
            {
                return Err(CheckError::Refused);
            }
            untagged.push(line);
        }
    }

    async fn command(&mut self, command: &str) -> Result<(Status, Vec<String>), CheckError> {
        let tag = self.next_tag();
        self.lines
            .send(format!("{tag} {command}\r\n").as_bytes())
            .await?;
        self.completion(&tag).await
    }

    /// Sends the name and password as literals, so no character in them needs quoting.
    async fn login(
        &mut self,
        credentials: &Credentials,
        login: &mut Login,
    ) -> Result<(), CheckError> {
        let tag = self.next_tag();
        let (user, password) = (
            credentials.username.as_bytes(),
            credentials.password.as_bytes(),
        );
        self.lines
            .send(format!("{tag} LOGIN {{{}}}\r\n", user.len()).as_bytes())
            .await?;
        self.continuation(&tag).await?;
        self.lines.send(user).await?;
        self.lines
            .send(format!(" {{{}}}\r\n", password.len()).as_bytes())
            .await?;
        self.continuation(&tag).await?;
        // From here a BYE, a broken connection or silence may be the server's verdict.
        *login = Login::Unanswered;
        self.lines.send(password).await?;
        self.lines.send(b"\r\n").await?;
        let status = self.completion(&tag).await?.0;
        *login = Login::NotSent;
        match status {
            Status::Ok => {
                *login = Login::Accepted;
                Ok(())
            }
            Status::No(reply) if is_temporary(&reply) => Err(CheckError::Refused),
            Status::No(_) => Err(CheckError::Rejected),
        }
    }

    async fn continuation(&mut self, tag: &str) -> Result<(), CheckError> {
        loop {
            let line = self.lines.line().await?;
            if line.starts_with('+') {
                return Ok(());
            }
            // Refused before the password was complete: a limit, not a verdict on it.
            if line.starts_with(tag) {
                return Err(CheckError::Refused);
            }
            if line.to_ascii_uppercase().starts_with("* BYE") {
                return Err(CheckError::Refused);
            }
        }
    }

    /// Opens the inbox read-only and returns where it stands.
    pub async fn examine(&mut self) -> Result<Position, CheckError> {
        let (status, lines) = self.command("EXAMINE INBOX").await?;
        if !matches!(status, Status::Ok) {
            return Err(CheckError::Refused);
        }
        let code = |name: &str| {
            lines.iter().find_map(|line| {
                let upper = line.to_ascii_uppercase();
                let start = upper.find(name)? + name.len();
                upper[start..].split(']').next()?.trim().parse::<u32>().ok()
            })
        };
        match (code("[UIDVALIDITY "), code("[UIDNEXT ")) {
            (Some(uid_validity), Some(uid_next)) => Ok(Position::Imap {
                uid_validity,
                uid_next,
            }),
            _ => Err(CheckError::Refused),
        }
    }

    /// Waits in IDLE until the mailbox grows or `limit` passes.
    pub async fn idle(&mut self, limit: Duration) -> Result<(), CheckError> {
        let tag = self.next_tag();
        self.lines
            .send(format!("{tag} IDLE\r\n").as_bytes())
            .await?;
        let exists =
            |line: &str| line.starts_with("* ") && line.to_ascii_uppercase().ends_with(" EXISTS");
        let mut grew = false;
        for read in 0.. {
            if read >= MAX_REPLY_LINES {
                return Err(CheckError::Refused);
            }
            let line = self.lines.line().await?;
            if line.starts_with('+') {
                break;
            }
            if line.starts_with(&tag) || line.to_ascii_uppercase().starts_with("* BYE") {
                return Err(CheckError::Refused);
            }
            grew |= exists(&line);
        }
        let until = tokio::time::Instant::now() + limit;
        // A flood of lines is always ready, which alone would never let the timeout fire.
        while !grew && tokio::time::Instant::now() < until {
            match tokio::time::timeout_at(until, self.lines.read()).await {
                Err(_) => break,
                Ok(line) => {
                    let line = line?;
                    if line.to_ascii_uppercase().starts_with("* BYE") {
                        return Err(CheckError::Refused);
                    }
                    grew = exists(&line);
                }
            }
        }
        self.lines.send(b"DONE\r\n").await?;
        match self.completion(&tag).await?.0 {
            Status::Ok => Ok(()),
            Status::No(_) => Err(CheckError::Refused),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_reply_that_does_not_judge_the_password_is_temporary() {
        for reply in [
            "NO [UNAVAILABLE] Temporary authentication failure",
            "NO [LIMIT] slow down",
            "NO Too many simultaneous connections",
        ] {
            assert!(is_temporary(reply), "{reply}");
        }
        for reply in [
            "NO [AUTHENTICATIONFAILED] Too many attempts, try again",
            "NO Too many login failures",
            "NO wrong password, try again",
        ] {
            assert!(!is_temporary(reply), "{reply}");
        }
    }
}
