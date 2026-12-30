//! A bounded POP3 client: RFC 1939, CAPA (RFC 2449) and STLS (RFC 2595).
//!
//! Every line and multi-line response has a size limit, every socket a timeout, and no
//! credential is sent before the channel is encrypted. Calls block.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::error::AppError;
use crate::models::account::Encryption;

const TIMEOUT: Duration = Duration::from_secs(15);
/// Longest accepted line. RFC 5322 allows 998 octets; real mail sometimes ignores that.
const MAX_LINE: usize = 1 << 20;
/// Largest message `RETR` accepts.
pub const MAX_MESSAGE_BYTES: usize = 64 << 20;
/// Largest `UIDL`, `CAPA` or `TOP` response.
const MAX_LISTING_BYTES: usize = 8 << 20;

trait Transport: Read + Write + Send {}
impl<T: Read + Write + Send> Transport for T {}

/// Refused before any connection: a password must never cross an unencrypted channel.
fn require_encryption(encryption: &Encryption) -> Result<(), AppError> {
    match encryption {
        Encryption::Tls | Encryption::StartTls => Ok(()),
        Encryption::None => Err(AppError::Validation(
            "Plaintext POP3 connections are not supported. Use TLS or STARTTLS.".to_string(),
        )),
    }
}

fn io_error(error: std::io::Error) -> AppError {
    crate::tls::network_error(&error)
}

/// Time one socket operation may take before `deadline`; an error once it has passed.
fn time_left(deadline: Option<Instant>) -> std::io::Result<Duration> {
    let Some(deadline) = deadline else {
        return Ok(TIMEOUT);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "POP3 deadline reached",
        ));
    }
    Ok(left.min(TIMEOUT).max(Duration::from_millis(1)))
}

/// A socket whose every read and write, the TLS handshake's included, ends by the deadline.
struct DeadlineStream {
    tcp: TcpStream,
    deadline: Option<Instant>,
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.tcp.set_read_timeout(Some(time_left(self.deadline)?))?;
        self.tcp.read(buffer)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.tcp
            .set_write_timeout(Some(time_left(self.deadline)?))?;
        self.tcp.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tcp.flush()
    }
}

fn open_socket(host: &str, port: u16, pinned: bool) -> Result<DeadlineStream, AppError> {
    let deadline = crate::imap_client::socket_deadline();
    let addresses: Vec<_> = if pinned {
        crate::tls::loopback_addresses(host, port)?
    } else {
        (host, port)
            .to_socket_addrs()
            .map_err(|e| {
                AppError::Network(format!("DNS resolution failed for {host}:{port}: {e}"))
            })?
            .collect()
    };
    let mut last = "no addresses found".to_string();
    for address in addresses {
        match TcpStream::connect_timeout(&address, time_left(deadline).map_err(io_error)?) {
            Ok(tcp) => return Ok(DeadlineStream { tcp, deadline }),
            Err(e) => last = e.to_string(),
        }
    }
    Err(AppError::Network(format!(
        "Failed to connect to {host}:{port}: {last}"
    )))
}

/// Reads one line without its CRLF, keeping what follows it in `buffer`.
fn read_line(stream: &mut dyn Read, buffer: &mut ReadBuffer) -> Result<Vec<u8>, AppError> {
    let mut line = Vec::new();
    loop {
        if buffer.start == buffer.data.len() {
            buffer.data.resize(buffer.chunk, 0);
            buffer.start = 0;
            let read = stream.read(&mut buffer.data).map_err(io_error)?;
            buffer.data.truncate(read);
            if read == 0 {
                return Err(AppError::Network("POP3 connection closed".to_string()));
            }
        }
        let rest = &buffer.data[buffer.start..];
        let newline = rest.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(rest.len(), |at| at + 1);
        if line.len() + take > MAX_LINE {
            return Err(AppError::Validation("POP3 line is too long".to_string()));
        }
        line.extend_from_slice(&rest[..take]);
        buffer.start += take;
        if newline.is_some() {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(line);
        }
    }
}

struct ReadBuffer {
    data: Vec<u8>,
    start: usize,
    chunk: usize,
}

impl ReadBuffer {
    fn new(chunk: usize) -> Self {
        Self {
            data: Vec::new(),
            start: 0,
            chunk,
        }
    }
}

/// `+OK text` gives `text`; `-ERR text` is returned as the error string.
fn status(line: &[u8]) -> Result<Result<String, String>, AppError> {
    let text = String::from_utf8_lossy(line);
    if let Some(rest) = text.strip_prefix("+OK") {
        Ok(Ok(rest.trim().to_string()))
    } else if let Some(rest) = text.strip_prefix("-ERR") {
        Ok(Err(rest.trim().to_string()))
    } else {
        Err(AppError::Network("Unexpected POP3 response".to_string()))
    }
}

fn refused(command: &str, reason: &str) -> AppError {
    AppError::Network(format!("POP3 {command} refused: {reason}"))
}

/// Whether a refused sign-in says nothing about the password: the maildrop is locked by
/// another session or the server asks to come back later (RFC 2449, RFC 3206).
fn is_temporary(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    [
        "[in-use]",
        "[login-delay]",
        "[sys/temp]",
        "lock",
        "in use",
        "busy",
    ]
    .iter()
    .any(|sign| reason.contains(sign))
}

/// The plaintext `STLS` exchange, leaving the socket ready for the TLS handshake.
/// Refuses anything the server (or an attacker) sent after its reply.
fn request_stls(stream: &mut dyn Transport) -> Result<(), AppError> {
    let mut buffer = ReadBuffer::new(4096);
    status(&read_line(stream, &mut buffer)?)?.map_err(|reason| refused("greeting", &reason))?;
    stream.write_all(b"STLS\r\n").map_err(io_error)?;
    stream.flush().map_err(io_error)?;
    status(&read_line(stream, &mut buffer)?)?.map_err(|reason| refused("STLS", &reason))?;
    if buffer.start != buffer.data.len() {
        return Err(AppError::Network(
            "POP3 server sent data before the TLS handshake".to_string(),
        ));
    }
    Ok(())
}

pub struct Pop3Client {
    stream: Box<dyn Transport>,
    buffer: ReadBuffer,
    /// Set once the channel dropped or lost its framing; no further command can succeed.
    broken: bool,
}

impl Pop3Client {
    /// Opens an encrypted session and authenticates with `USER`/`PASS`.
    pub fn connect(
        host: &str,
        port: u16,
        encryption: &Encryption,
        username: &str,
        password: &str,
        pin: Option<&str>,
    ) -> Result<Self, AppError> {
        require_encryption(encryption)?;
        let mut tcp = open_socket(host, port, pin.is_some())?;
        if matches!(encryption, Encryption::StartTls) {
            request_stls(&mut tcp)?;
        }
        let name = host.trim_start_matches('[').trim_end_matches(']');
        let tls = crate::tls::imap_connector_for(host, pin)?
            .connect(name, tcp)
            .map_err(|e| crate::tls::network_error(&e))?;
        let mut client = Self::over(Box::new(tls));
        // After STLS the server sends no second greeting.
        if matches!(encryption, Encryption::Tls) {
            client.read_status("greeting")?;
        }
        client.login(username, password)?;
        Ok(client)
    }

    fn over(stream: Box<dyn Transport>) -> Self {
        Self {
            stream,
            buffer: ReadBuffer::new(16 * 1024),
            broken: false,
        }
    }

    pub fn is_broken(&self) -> bool {
        self.broken
    }

    fn line(&mut self) -> Result<Vec<u8>, AppError> {
        let line = read_line(&mut *self.stream, &mut self.buffer);
        self.broken |= line.is_err();
        line
    }

    fn read_status(&mut self, command: &str) -> Result<String, AppError> {
        let line = self.line()?;
        status(&line)
            .inspect_err(|_| self.broken = true)?
            .map_err(|reason| refused(command, &reason))
    }

    fn send(&mut self, command: &str) -> Result<(), AppError> {
        if self.broken {
            return Err(AppError::Network("POP3 connection closed".to_string()));
        }
        let sent = self
            .stream
            .write_all(format!("{command}\r\n").as_bytes())
            .and_then(|()| self.stream.flush());
        self.broken |= sent.is_err();
        sent.map_err(io_error)
    }

    /// Sends `line`; `name` is what an error reports, never the arguments.
    fn command(&mut self, name: &str, line: &str) -> Result<String, AppError> {
        if line.contains(['\r', '\n']) {
            return Err(AppError::Validation(format!(
                "POP3 {name} argument contains a line break"
            )));
        }
        self.send(line)?;
        self.read_status(name)
    }

    /// The body of a multi-line response, dot-unstuffed, with CRLF line ends. A response
    /// cut before its terminator is an error, never a short result.
    fn multiline(&mut self, limit: usize) -> Result<Vec<u8>, AppError> {
        let mut body = Vec::new();
        loop {
            let line = self.line()?;
            if line == b"." {
                return Ok(body);
            }
            let line = line.strip_prefix(b".").unwrap_or(&line);
            if body.len() + line.len() + 2 > limit {
                // The rest is unread, so the session cannot be reused.
                self.broken = true;
                return Err(AppError::Validation(
                    "POP3 response exceeds the size limit".to_string(),
                ));
            }
            body.extend_from_slice(line);
            body.extend_from_slice(b"\r\n");
        }
    }

    fn login(&mut self, username: &str, password: &str) -> Result<(), AppError> {
        for (name, line) in [
            ("USER", format!("USER {username}")),
            ("PASS", format!("PASS {password}")),
        ] {
            self.command(name, &line).map_err(|e| match e {
                AppError::Network(message) if !self.broken && !is_temporary(&message) => {
                    AppError::Auth(message)
                }
                other => other,
            })?;
        }
        Ok(())
    }

    /// The server's capability lines; empty for a server without `CAPA`.
    pub fn capa(&mut self) -> Result<Vec<String>, AppError> {
        match self.command("CAPA", "CAPA") {
            Ok(_) => Ok(String::from_utf8_lossy(&self.multiline(MAX_LISTING_BYTES)?)
                .lines()
                .map(str::to_string)
                .collect()),
            Err(_) if !self.broken => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Returns true if the server's `CAPA` response advertises RFC 2449 `PIPELINING`.
    pub fn has_pipelining(caps: &[String]) -> bool {
        caps.iter().any(|line| {
            line.split_ascii_whitespace()
                .next()
                .is_some_and(|tok| tok.eq_ignore_ascii_case("PIPELINING"))
        })
    }

    /// `(message number, unique id)` for every message. Numbers hold for this session only.
    pub fn uidl(&mut self) -> Result<Vec<(u32, String)>, AppError> {
        self.command("UIDL", "UIDL")?;
        let body = self.multiline(MAX_LISTING_BYTES)?;
        String::from_utf8_lossy(&body)
            .lines()
            .map(|line| {
                let mut parts = line.split_ascii_whitespace();
                parts
                    .next()
                    .and_then(|number| number.parse().ok())
                    .zip(parts.next().map(str::to_string))
                    .ok_or_else(|| AppError::Network("Invalid POP3 UIDL line".to_string()))
            })
            .collect()
    }

    /// The headers and the first `lines` body lines.
    pub fn top(&mut self, number: u32, lines: u32) -> Result<Vec<u8>, AppError> {
        self.command("TOP", &format!("TOP {number} {lines}"))?;
        self.multiline(MAX_LISTING_BYTES)
    }

    pub fn retr(&mut self, number: u32) -> Result<Vec<u8>, AppError> {
        self.command("RETR", &format!("RETR {number}"))?;
        self.multiline(MAX_MESSAGE_BYTES)
    }

    /// Retrieves multiple messages, using RFC 2449 `PIPELINING` (in bounded batches) when
    /// `pipelining` is true and falling back to sequential `RETR` otherwise.
    pub fn retr_batch(
        &mut self,
        numbers: &[u32],
        pipelining: bool,
    ) -> Result<Vec<Vec<u8>>, AppError> {
        const RETR_PIPELINE_BATCH: usize = 8;
        let mut results = Vec::with_capacity(numbers.len());
        if !pipelining || numbers.len() <= 1 {
            for &number in numbers {
                results.push(self.retr(number)?);
            }
            return Ok(results);
        }
        for chunk in numbers.chunks(RETR_PIPELINE_BATCH) {
            if self.broken {
                return Err(AppError::Network("POP3 connection closed".to_string()));
            }
            let mut wire = String::with_capacity(chunk.len() * 14);
            for &number in chunk {
                use std::fmt::Write as _;
                let _ = write!(wire, "RETR {number}\r\n");
            }
            let sent = self
                .stream
                .write_all(wire.as_bytes())
                .and_then(|()| self.stream.flush());
            self.broken |= sent.is_err();
            sent.map_err(io_error)?;

            let mut first_err: Option<AppError> = None;
            for _ in chunk {
                match self.read_status("RETR") {
                    Ok(_) => match self.multiline(MAX_MESSAGE_BYTES) {
                        Ok(body) => {
                            if first_err.is_none() {
                                results.push(body);
                            }
                        }
                        Err(e) => {
                            // `multiline` already sets `self.broken = true` on size limit / IO err.
                            return Err(first_err.unwrap_or(e));
                        }
                    },
                    Err(e) => {
                        if self.broken {
                            return Err(first_err.unwrap_or(e));
                        }
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
        }
        Ok(results)
    }

    /// Marks a message deleted. The server removes it only when `quit` succeeds.
    pub fn dele(&mut self, number: u32) -> Result<(), AppError> {
        self.command("DELE", &format!("DELE {number}")).map(drop)
    }

    /// Marks multiple messages deleted, using RFC 2449 `PIPELINING` (up to 64 commands per flush)
    /// when `pipelining` is true and falling back to sequential `DELE` otherwise.
    pub fn dele_batch(&mut self, numbers: &[u32], pipelining: bool) -> Result<(), AppError> {
        const DELE_PIPELINE_BATCH: usize = 64;
        if !pipelining || numbers.len() <= 1 {
            for &number in numbers {
                self.dele(number)?;
            }
            return Ok(());
        }
        for chunk in numbers.chunks(DELE_PIPELINE_BATCH) {
            if self.broken {
                return Err(AppError::Network("POP3 connection closed".to_string()));
            }
            let mut wire = String::with_capacity(chunk.len() * 14);
            for &number in chunk {
                use std::fmt::Write as _;
                let _ = write!(wire, "DELE {number}\r\n");
            }
            let sent = self
                .stream
                .write_all(wire.as_bytes())
                .and_then(|()| self.stream.flush());
            self.broken |= sent.is_err();
            sent.map_err(io_error)?;

            let mut first_err: Option<AppError> = None;
            for _ in chunk {
                if let Err(e) = self.read_status("DELE") {
                    if self.broken {
                        return Err(first_err.unwrap_or(e));
                    }
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
        }
        Ok(())
    }

    /// Ends the session, committing deletions.
    pub fn quit(&mut self) -> Result<(), AppError> {
        let result = self.command("QUIT", "QUIT").map(drop);
        self.broken = true;
        result
    }
}

/// Protocol fakes shared with the adapter's tests: the server's replies are scripted and
/// the client's commands recorded.
#[cfg(test)]
pub(crate) mod fake {
    use std::io::{Cursor, Read, Write};
    use std::sync::{Arc, Mutex};

    use super::Pop3Client;

    pub(crate) struct Script {
        pub(crate) replies: Cursor<Vec<u8>>,
        pub(crate) sent: Arc<Mutex<Vec<u8>>>,
    }

    impl Read for Script {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.replies.read(buffer)
        }
    }

    impl Write for Script {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.sent.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub(crate) fn client(replies: &str) -> (Pop3Client, Arc<Mutex<Vec<u8>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let script = Script {
            replies: Cursor::new(replies.as_bytes().to_vec()),
            sent: sent.clone(),
        };
        (Pop3Client::over(Box::new(script)), sent)
    }

    pub(crate) fn commands(sent: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8(sent.lock().unwrap().clone()).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{client, commands, Script};
    use super::*;

    #[test]
    fn retr_removes_dot_stuffing() {
        let (mut pop, _) = client("+OK\r\n..hidden\r\n.\u{20}\r\n...\r\nplain\r\n.\r\n");
        assert_eq!(pop.retr(1).unwrap(), b".hidden\r\n \r\n..\r\nplain\r\n");
    }

    #[test]
    fn an_interrupted_retr_is_an_error_and_ends_the_session() {
        let (mut pop, _) = client("+OK\r\nSubject: cut\r\n\r\nhalf a bo");
        assert!(matches!(pop.retr(1), Err(AppError::Network(_))));
        assert!(pop.is_broken());
        assert!(pop.dele(1).is_err());
    }

    #[test]
    fn a_large_message_arrives_whole() {
        let line = "x".repeat(998);
        let body = format!("{line}\r\n").repeat(8_000);
        let (mut pop, _) = client(&format!("+OK\r\n{body}.\r\n"));
        assert_eq!(pop.retr(1).unwrap(), body.as_bytes());
    }

    #[test]
    fn a_response_over_the_limit_is_refused() {
        let (mut pop, _) = client("+OK\r\n0123456789\r\n.\r\n");
        pop.command("RETR", "RETR 1").unwrap();
        assert!(matches!(pop.multiline(8), Err(AppError::Validation(_))));
        assert!(pop.is_broken());
    }

    #[test]
    fn uidl_capa_and_quit_are_parsed() {
        let (mut pop, sent) =
            client("+OK\r\nUIDL\r\nTOP\r\n.\r\n+OK\r\n1 aaa\r\n2 bbb\r\n.\r\n+OK\r\n");
        assert_eq!(pop.capa().unwrap(), ["UIDL", "TOP"]);
        assert_eq!(
            pop.uidl().unwrap(),
            [(1, "aaa".to_string()), (2, "bbb".to_string())]
        );
        pop.quit().unwrap();
        assert_eq!(commands(&sent), "CAPA\r\nUIDL\r\nQUIT\r\n");
    }

    #[test]
    fn a_rejected_password_is_an_auth_error_without_the_password() {
        let (mut pop, _) = client("+OK\r\n-ERR invalid credentials\r\n");
        match pop.login("user", "s3cret") {
            Err(AppError::Auth(message)) => assert!(!message.contains("s3cret")),
            other => panic!("expected an auth error, got {other:?}"),
        }
    }

    #[test]
    fn a_password_is_refused_without_encryption() {
        let result = Pop3Client::connect("invalid.invalid", 110, &Encryption::None, "u", "p", None);
        assert!(matches!(result, Err(AppError::Validation(_))));
    }

    #[test]
    fn a_busy_maildrop_is_not_a_wrong_password() {
        for reply in [
            "[IN-USE] try later",
            "unable to lock maildrop",
            "[LOGIN-DELAY] wait",
        ] {
            let (mut pop, _) = client(&format!("+OK\r\n-ERR {reply}\r\n"));
            assert!(
                matches!(pop.login("u", "p"), Err(AppError::Network(_))),
                "{reply}"
            );
        }
    }

    #[test]
    fn a_passed_deadline_stops_a_socket_read_before_it_blocks() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut stream = DeadlineStream {
            tcp,
            deadline: Some(Instant::now()),
        };
        let error = stream.read(&mut [0; 1]).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    fn script(replies: &str) -> Script {
        let sent = Default::default();
        Script {
            replies: std::io::Cursor::new(replies.as_bytes().to_vec()),
            sent,
        }
    }

    #[test]
    fn a_refused_stls_stops_before_any_credential() {
        let result = request_stls(&mut script("+OK ready\r\n-ERR not available\r\n"));
        assert!(matches!(result, Err(AppError::Network(message)) if message.contains("STLS")));
    }

    #[test]
    fn data_injected_after_the_stls_reply_is_refused() {
        let result = request_stls(&mut script("+OK ready\r\n+OK go\r\n+OK injected\r\n"));
        assert!(result.is_err());
    }
}
