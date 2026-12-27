//! The little of POP3 a watcher needs: log in and list unique IDs. It never sends RETR, TOP or
//! DELE.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use ferryx_mail_seal::Credentials;
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::line::Lines;
use crate::net::{dial, CheckError, Login, Net, Security};
use crate::policy::Position;

const MAX_MESSAGES: usize = 100_000;

/// A locked or busy maildrop, a login delay and server faults are not a wrong password.
fn login_failure(reply: &str) -> CheckError {
    let upper = reply.to_ascii_uppercase();
    // RFC 3206: `[AUTH]` is about the credentials, whatever else the text says.
    let judged = upper.contains("[AUTH]");
    let coded = ["[IN-USE]", "[LOGIN-DELAY]", "[SYS/TEMP]"]
        .iter()
        .any(|code| upper.contains(code));
    let locked_maildrop =
        upper.contains("LOCK") && (upper.contains("MAILDROP") || upper.contains("MAILBOX"));
    let busy = ["IN USE", "IN-USE", "TRY AGAIN", "TOO MANY"]
        .iter()
        .any(|mark| upper.contains(mark))
        && !upper.contains("FAIL")
        && !upper.contains("PASSWORD");
    if !judged && (coded || locked_maildrop || busy) {
        CheckError::Refused
    } else {
        CheckError::Rejected
    }
}

async fn expect_ok(lines: &mut Lines) -> Result<(), CheckError> {
    if lines.line().await?.starts_with("+OK") {
        Ok(())
    } else {
        Err(CheckError::Refused)
    }
}

/// One whole session. POP3 shows a fixed snapshot per login, so every check logs in again.
pub async fn check(
    net: &dyn Net,
    credentials: &Credentials,
    security: Security,
    login: &mut Login,
) -> Result<Position, CheckError> {
    let has_line_break = |value: &str| value.contains(['\r', '\n', '\0']);
    if has_line_break(&credentials.username) || has_line_break(&credentials.password) {
        return Err(CheckError::Rejected);
    }
    let stream = dial(net, &credentials.host, credentials.port).await?;
    let stream = match security {
        Security::Tls => net.tls(stream, &credentials.host).await?,
        Security::StartTls => stream,
    };
    let mut lines = Lines::new(stream);
    expect_ok(&mut lines).await?;
    if security == Security::StartTls {
        lines.send(b"STLS\r\n").await?;
        expect_ok(&mut lines).await?;
        let plain = lines.into_stream()?;
        lines = Lines::new(net.tls(plain, &credentials.host).await?);
    }
    for (verb, value) in [
        ("USER", &credentials.username),
        ("PASS", &credentials.password),
    ] {
        let command = Zeroizing::new(format!("{verb} {value}\r\n"));
        if verb == "PASS" {
            // From here a broken connection or silence may be the server's verdict.
            *login = Login::Unanswered;
        }
        lines.send(command.as_bytes()).await?;
        let reply = lines.line().await?;
        if !reply.starts_with("+OK") {
            *login = Login::NotSent;
            return Err(login_failure(&reply));
        }
    }
    *login = Login::Accepted;
    lines.send(b"UIDL\r\n").await?;
    expect_ok(&mut lines).await?;
    let mut seen = BTreeSet::new();
    // Counts lines, not distinct IDs, so repeated ones cannot keep the listing going.
    for read in 0.. {
        let line = lines.line().await?;
        if line == "." {
            break;
        }
        let Some(id) = line.split_ascii_whitespace().nth(1) else {
            return Err(CheckError::Refused);
        };
        if read >= MAX_MESSAGES {
            return Err(CheckError::Refused);
        }
        let mut hash = String::with_capacity(32);
        for byte in &Sha256::digest(id.as_bytes())[..16] {
            let _ = write!(hash, "{byte:02x}");
        }
        seen.insert(hash);
    }
    lines.send(b"QUIT\r\n").await?;
    Ok(Position::Pop3 { seen })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_busy_maildrop_is_retried() {
        for reply in [
            "-ERR [IN-USE] locked",
            "-ERR unable to lock maildrop",
            "-ERR [SYS/TEMP] later",
        ] {
            assert_eq!(login_failure(reply), CheckError::Refused, "{reply}");
        }
        for reply in [
            "-ERR [AUTH] account locked, try again",
            "-ERR account locked",
            "-ERR too many failed logins",
            "-ERR invalid password",
        ] {
            assert_eq!(login_failure(reply), CheckError::Rejected, "{reply}");
        }
    }
}
